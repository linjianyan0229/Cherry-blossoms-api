//! Reduce replayed Codex tool results on the outgoing request only. Local files,
//! attachments, and the first inspection of a tool result retain full detail.

use super::ProxyError;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bytes::Bytes;
use image::{
    codecs::{jpeg::JpegDecoder, jpeg::JpegEncoder, png::PngDecoder, webp::WebPDecoder},
    DynamicImage, ImageDecoder, ImageFormat, Limits,
};
use indexmap::IndexMap;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{io::Cursor, sync::Arc};
use tokio::sync::Mutex;

const MAX_EDGE: u32 = 1280;
const PREVIEW_BYTES: usize = 256 * 1024;
const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
// At most ~22 MiB of encoded previews per proxy. Never store the original or log a URL.
const MAX_ENTRIES: usize = 64;
type Entries = IndexMap<[u8; 32], Option<String>>;

#[derive(Default)]
pub(super) struct PreviewCache(Arc<Mutex<Entries>>);

/// Several parallel tool outputs can be at the tail of one request. They should
/// all reach the model unchanged until it has had a chance to inspect them.
fn candidates(body: &Value, compact: bool) -> Vec<(usize, usize)> {
    let Some(input) = body["input"].as_array() else {
        return Vec::new();
    };
    let end = if compact {
        input.len()
    } else {
        input
            .iter()
            .rposition(|item| {
                matches!(item["role"].as_str(), Some("assistant" | "user"))
                    || matches!(
                        item["type"].as_str(),
                        Some("function_call" | "custom_tool_call")
                    )
            })
            .unwrap_or(0)
    };
    let mut found = Vec::new();
    for (i, item) in input[..end].iter().enumerate() {
        if !matches!(
            item["type"].as_str(),
            Some("function_call_output" | "custom_tool_call_output")
        ) {
            continue;
        }
        let Some(parts) = item["output"].as_array() else {
            continue;
        };
        for (j, part) in parts.iter().enumerate() {
            if part["type"] == "input_image"
                && part["detail"] != "original"
                && part["image_url"].as_str().is_some_and(|s| {
                    s.starts_with("data:image/")
                        && s.len() > PREVIEW_BYTES * 4 / 3
                        && s.len() <= MAX_SOURCE_BYTES.div_ceil(3) * 4 + 32
                })
            {
                found.push((i, j));
            }
        }
    }
    found
}

impl PreviewCache {
    pub(super) async fn prepare(
        &self,
        mut body: Value,
        bytes: Bytes,
        compact: bool,
    ) -> Result<(Value, Bytes), ProxyError> {
        if bytes.len() <= PREVIEW_BYTES * 4 / 3 {
            return Ok((body, bytes));
        }
        let selected = candidates(&body, compact);
        if selected.is_empty() {
            return Ok((body, bytes));
        }
        // Serialize memory-intensive decoding per proxy and leave the async worker free.
        let mut cache = self.0.clone().lock_owned().await;
        let work = tokio::task::spawn_blocking(move || {
            let mut saved = 0;
            let mut count = 0;
            for (i, j) in selected {
                let field = &mut body["input"][i]["output"][j]["image_url"];
                let Some(url) = field.as_str() else { continue };
                let key: [u8; 32] = Sha256::digest(url.as_bytes()).into();
                if !cache.contains_key(&key) {
                    if cache.len() >= MAX_ENTRIES {
                        cache.shift_remove_index(0);
                    }
                    cache.insert(key, preview(url));
                }
                if let Some(Some(replacement)) = cache.get(&key) {
                    saved += url.len() - replacement.len();
                    count += 1;
                    *field = Value::String(replacement.clone());
                }
            }
            drop(cache);
            if count > 0 {
                log::debug!("[Codex] Tool image previews: count={count}, saved_bytes={saved}");
            }
            let updated = (count > 0).then(|| serde_json::to_vec(&body)).transpose();
            (body, updated)
        })
        .await;
        match work {
            Ok((body, Ok(updated))) => Ok((body, updated.map(Bytes::from).unwrap_or(bytes))),
            _ => {
                // A codec or worker failure must not break the original request.
                log::warn!("[Codex] Tool image preview unavailable, forwarding originals");
                let original = serde_json::from_slice(&bytes)
                    .map_err(|e| ProxyError::InvalidRequest(e.to_string()))?;
                Ok((original, bytes))
            }
        }
    }
}

fn preview(url: &str) -> Option<String> {
    let (header, data) = url.split_once(',')?;
    let raw = STANDARD.decode(data).ok()?;
    if raw.len() <= PREVIEW_BYTES || raw.len() > MAX_SOURCE_BYTES {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 * 1024 * 1024);
    let source = Cursor::new(&raw);
    let mut decoder: Box<dyn ImageDecoder + '_> = match header {
        "data:image/png;base64" => {
            let png = PngDecoder::with_limits(source, limits.clone()).ok()?;
            if png.is_apng().ok()? {
                return None;
            }
            Box::new(png)
        }
        "data:image/jpeg;base64" | "data:image/jpg;base64" => {
            Box::new(JpegDecoder::new(source).ok()?)
        }
        "data:image/webp;base64" => {
            let webp = WebPDecoder::new(source).ok()?;
            if webp.has_animation() {
                return None;
            }
            Box::new(webp)
        }
        _ => return None,
    };
    decoder.set_limits(limits).ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0
        || h == 0
        || u64::from(w) * u64::from(h) > 16_777_216
        || decoder.total_bytes() > 96 * 1024 * 1024
    {
        return None;
    }
    let orientation = decoder.orientation().ok()?;
    let mut img = DynamicImage::from_decoder(decoder).ok()?;
    img.apply_orientation(orientation);
    if w.max(h) > MAX_EDGE {
        img = img.thumbnail(MAX_EDGE, MAX_EDGE);
    }
    let encoded = encode_preview(img)?;
    (encoded.len() < url.len()).then_some(encoded)
}

fn encode_preview(mut img: DynamicImage) -> Option<String> {
    // Screenshots often have an opaque alpha channel. Preserve genuine transparency.
    let transparent = img.has_alpha() && img.to_rgba8().pixels().any(|p| p[3] != 255);
    loop {
        if transparent {
            let mut png = Cursor::new(Vec::new());
            img.write_to(&mut png, ImageFormat::Png).ok()?;
            if png.get_ref().len() <= PREVIEW_BYTES {
                return Some(format!(
                    "data:image/png;base64,{}",
                    STANDARD.encode(png.get_ref())
                ));
            }
        } else {
            let rgb = img.to_rgb8();
            for quality in [84, 70, 55] {
                let mut jpeg = Vec::new();
                JpegEncoder::new_with_quality(&mut jpeg, quality)
                    .encode_image(&rgb)
                    .ok()?;
                if jpeg.len() <= PREVIEW_BYTES {
                    return Some(format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg)));
                }
            }
        }
        let edge = img.width().max(img.height()) * 3 / 4;
        if edge < 64 {
            return None;
        }
        img = img.thumbnail(edge, edge);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::{ExtendedColorType, ImageEncoder};
    use serde_json::json;

    fn rgba_url(alpha: u8) -> String {
        let mut bytes = Vec::new();
        let pixels = [70, 120, 180, alpha].repeat(1600 * 64);
        PngEncoder::new_with_quality(
            &mut bytes,
            CompressionType::Uncompressed,
            FilterType::NoFilter,
        )
        .write_image(&pixels, 1600, 64, ExtendedColorType::Rgba8)
        .unwrap();
        assert!(bytes.len() > PREVIEW_BYTES);
        format!("data:image/png;base64,{}", STANDARD.encode(bytes))
    }

    #[tokio::test]
    async fn replays_only_old_tool_images_and_preserves_retry_bytes() {
        let url = rgba_url(255);
        let pic = json!({"type":"input_image","image_url":url});
        let body = json!({"input":[
            {"type":"message","role":"user","content":[pic]},
            {"type":"custom_tool_call_output","call_id":"old","output":[
                {"type":"input_text","text":"keep"},pic,pic,
                {"type":"input_image","image_url":url,"detail":"original"}
            ]},
            {"type":"function_call","name":"inspect","call_id":"recent"},
            {"type":"function_call_output","call_id":"recent","output":[pic]},
            {"type":"custom_tool_call_output","call_id":"other","output":[pic]},
            {"type":"message","role":"developer","content":"notice"}
        ]});
        let bytes = Bytes::from(serde_json::to_vec(&body).unwrap());
        let cache = PreviewCache::default();
        let (chat, replay) = cache
            .prepare(body.clone(), bytes.clone(), false)
            .await
            .unwrap();
        let preview = chat["input"][1]["output"][1]["image_url"].as_str().unwrap();
        assert!(preview.starts_with("data:image/jpeg;base64,"));
        let jpeg = STANDARD.decode(preview.split_once(',').unwrap().1).unwrap();
        assert!(jpeg.len() <= PREVIEW_BYTES);
        assert_eq!(image::load_from_memory(&jpeg).unwrap().width(), MAX_EDGE);
        assert!(replay.len() < bytes.len());
        assert!(serde_json::from_slice::<Value>(&replay).unwrap() == chat);
        let mut expected = body.clone();
        for idx in [1, 2] {
            expected["input"][1]["output"][idx]["image_url"] = json!(preview);
        }
        assert!(chat == expected);
        let (summary, _) = cache.prepare(body, bytes, true).await.unwrap();
        for idx in [3, 4] {
            expected["input"][idx]["output"][0]["image_url"] = json!(preview);
        }
        assert!(summary == expected);
        assert_eq!(cache.0.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn invalid_small_remote_and_non_image_data_pass_through_verbatim() {
        let bad = format!("data:image/png;base64,{}", "A".repeat(360_000));
        let body = json!({"input":[{"type":"function_call_output","output":[
            {"type":"input_image","image_url":bad},
            {"type":"input_image","image_url":"https://example.invalid/image.png"},
            {"type":"input_image","image_url":"data:image/png;base64,AAAA"},
            {"type":"input_text","image_url":rgba_url(255)}
        ]}]});
        let bytes = Bytes::from(serde_json::to_vec_pretty(&body).unwrap());
        let (unchanged, replay) = PreviewCache::default()
            .prepare(body.clone(), bytes.clone(), true)
            .await
            .unwrap();
        assert!(unchanged == body);
        assert!(replay == bytes);
    }

    #[test]
    fn transparent_pixels_survive_the_preview() {
        let url = preview(&rgba_url(80)).unwrap();
        let data = STANDARD
            .decode(url.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        let img = image::load_from_memory(&data).unwrap().into_rgba8();
        assert_eq!(img.get_pixel(0, 0)[3], 80);
        assert!(data.len() <= PREVIEW_BYTES);
    }
}
