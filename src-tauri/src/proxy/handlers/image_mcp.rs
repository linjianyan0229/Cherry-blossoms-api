//! Stateless, local MCP transport for Codex clients without a native image tool.
//! Only the prompt and explicit image options enter the existing Images route.
use super::{dispatch_codex_standalone, AppType, ProxyState};
use crate::proxy::browser_guard::ConnectionAddrs;
use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{io::Write, path::PathBuf};

const MAX_IMAGE: usize = 32 * 1024 * 1024;
const PROMPT_LIMIT: usize = 32_000;
const SIZES: &[&str] = &["auto", "1024x1024", "1536x1024", "1024x1536"];
const QUALITIES: &[&str] = &["auto", "low", "medium", "high"];
const HELP: &str = "For user-requested image generation, use generate_image with the image provider selected in CC Switch, including when native imagegen is unavailable. No OPENAI_API_KEY or CLI is needed. This may incur provider charges. Returns a local file path. Do not submit a second generation for the same request.";

fn fixed_route() -> Option<crate::settings::CodexImageRoute> {
    let mode = crate::mode::current::mode_state(&AppType::Codex);
    if !mode.is_proxy() || !mode.attached {
        return None;
    }
    let mut route = crate::settings::codex_image_route()?;
    route
        .provider_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())?;
    // MCP has no native Codex turn ID. Never infer a session or send the
    // prompt to a different provider, even if an old client cached the tool.
    route.fallback_to_default = false;
    Some(route)
}

fn tool() -> Value {
    json!({
        "name": "generate_image",
        "description": HELP,
        "inputSchema": {
            "type": "object", "additionalProperties": false, "required": ["prompt"],
            "properties": {
                "prompt": {"type":"string","minLength":1,"maxLength":PROMPT_LIMIT},
                "size": {"type":"string","enum":SIZES,"description":"Omit to use the configured size."},
                "quality": {"type":"string","enum":QUALITIES}
            }
        }
    })
}

fn image_body(args: &Value) -> Option<Value> {
    let args = args.as_object()?;
    let prompt = args.get("prompt")?.as_str()?.trim();
    if prompt.is_empty()
        || prompt.chars().count() > PROMPT_LIMIT
        || args
            .keys()
            .any(|k| !matches!(k.as_str(), "prompt" | "size" | "quality"))
    {
        return None;
    }
    let mut body = json!({"model":"gpt-image-2", "prompt":prompt, "n":1});
    for (key, allowed) in [("size", SIZES), ("quality", QUALITIES)] {
        if let Some(option) = args.get(key) {
            if !allowed.contains(&option.as_str()?) {
                return None;
            }
            body[key] = option.clone();
        }
    }
    Some(body)
}

fn save_image(bytes: &[u8]) -> Option<PathBuf> {
    let data: Value = serde_json::from_slice(bytes).ok()?;
    let encoded = data.pointer("/data/0/b64_json")?.as_str()?;
    let image = STANDARD.decode(encoded).ok()?;
    if image.len() > MAX_IMAGE {
        return None;
    }
    let suffix = if image.starts_with(b"\x89PNG\r\n\x1a\n") {
        ".png"
    } else if image.starts_with(b"\xff\xd8\xff") {
        ".jpg"
    } else if image.starts_with(b"RIFF") && image.get(8..12) == Some(b"WEBP") {
        ".webp"
    } else {
        return None;
    };
    let dir = crate::codex_config::get_codex_config_dir()
        .join("generated_images")
        .join("cc-switch");
    std::fs::create_dir_all(&dir).ok()?;
    let mut file = tempfile::Builder::new()
        .prefix("image-")
        .suffix(suffix)
        .tempfile_in(dir)
        .ok()?;
    file.write_all(&image).ok()?;
    file.keep().ok().map(|(_, path)| path)
}

async fn generate(state: ProxyState, body: Value) -> Result<PathBuf, String> {
    let route = fixed_route()
        .ok_or("Select a fixed image provider and enable local routing in CC Switch.")?;
    // Build a fresh request: no MCP/session headers, path or credentials are forwarded.
    let request = Request::post("/v1/images/generations")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("static image request");
    let failed = "Image generation failed. Check the selected provider and CC Switch logs before retrying. The request may already be billed.";
    let response = dispatch_codex_standalone(state, request, "/images/generations", Some(route))
        .await
        .map_err(|_| failed)?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}. {failed}", response.status().as_u16()));
    }
    let bytes = to_bytes(response.into_body(), MAX_IMAGE * 2)
        .await
        .map_err(|_| failed)?;
    tokio::task::spawn_blocking(move || save_image(&bytes))
        .await.ok().flatten()
        .ok_or_else(|| "No usable PNG, JPEG or WebP could be saved. The provider may have billed this request. Do not automatically retry.".to_string())
}

pub(in crate::proxy) async fn handle(
    State(state): State<ProxyState>,
    Extension(peer): Extension<ConnectionAddrs>,
    Json(rpc): Json<Value>,
) -> Response {
    if !peer.remote.ip().to_canonical().is_loopback() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let id = &rpc["id"];
    let error = |code: i32, message: &str| {
        Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}))
            .into_response()
    };
    if rpc["jsonrpc"] != "2.0" || !rpc["method"].is_string() {
        return error(-32600, "Invalid Request");
    }
    // Notifications must never trigger generation.
    if rpc.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    if !id.is_string() && !id.is_i64() && !id.is_u64() {
        return error(-32600, "Invalid Request");
    }
    let params = &rpc["params"];
    let result = match rpc["method"].as_str().unwrap_or_default() {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|v| ["2025-03-26", "2025-06-18", "2025-11-25"].contains(v))
                .unwrap_or("2025-11-25");
            json!({"protocolVersion":version, "capabilities":{"tools":{}},
                "serverInfo":{"name":crate::codex_config::IMAGE_MCP_NAME, "version":env!("CARGO_PKG_VERSION")},
                "instructions":HELP})
        }
        "ping" => json!({}),
        "tools/list" => {
            if fixed_route().is_some() {
                json!({"tools":[tool()]})
            } else {
                json!({"tools":[]})
            }
        }
        "tools/call" => {
            if params["name"] != "generate_image" {
                return error(-32602, "Unknown tool");
            }
            let Some(body) = image_body(&params["arguments"]) else {
                return error(-32602, "Invalid image prompt, size or quality");
            };
            let (is_error, text) = match generate(state, body).await {
                Ok(path) => (false, format!("Saved image: {}", path.display())),
                Err(message) => (true, message),
            };
            json!({"content":[{"type":"text","text":text}], "isError":is_error})
        }
        _ => return error(-32601, "Method not found"),
    };
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}
