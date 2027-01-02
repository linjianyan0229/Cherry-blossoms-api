//! Codex-only routes for work performed independently of the conversation.
//! Keep a short-lived provider ID per turn, never the provider or its key.

use super::{map_proxy_error_to_status, AppType, ProxyError, ProxyState, Value};
use crate::mode::stack::StackTarget;
use axum::{http::HeaderMap, response::Response};
use futures::StreamExt;
use indexmap::IndexMap;
use sha2::{Digest, Sha256};
#[cfg(not(test))]
use std::time::Instant;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
// Windows' monotonic clock may be younger than the TTL on a fresh runner.
// In tests advance virtual time instead of subtracting from the system clock.
#[cfg(test)]
use tokio::time::Instant;

const LIMIT: usize = 4096;
const TURN_TTL: Duration = Duration::from_secs(3600);
const HOLD: Duration = Duration::from_secs(300);

type Caller = [u8; 32];
type RouteKey = (Caller, bool, String);
type TurnBinding = (Instant, String, Option<String>);
type CompactKey = (Caller, String, String, String);

#[derive(Default)]
pub(crate) struct TaskState {
    pub(super) image_previews: super::codex_tool_images::PreviewCache,
    turns: Mutex<IndexMap<RouteKey, TurnBinding>>,
    failures: Mutex<IndexMap<CompactKey, (Instant, u8)>>,
}

pub(super) struct Identity {
    caller: Caller,
    turn: Option<String>,
    session: Option<String>,
    pub(super) compaction: bool,
}

fn identifier(value: &str) -> Option<String> {
    let id = value.trim();
    (!id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)).then(|| id.to_owned())
}

impl Identity {
    pub(super) fn from_request(headers: &HeaderMap, body: &Value) -> Self {
        let header = |name: &str| headers.get(name)?.to_str().ok();
        let mut caller = Sha256::new();
        for name in ["authorization", "chatgpt-account-id", "x-api-key"] {
            let value = headers.get(name).map(|v| v.as_bytes()).unwrap_or_default();
            caller.update((value.len() as u64).to_le_bytes());
            caller.update(value);
        }
        let meta: Option<Value> = body
            .pointer("/client_metadata/x-codex-turn-metadata")
            .and_then(Value::as_str)
            .or_else(|| header("x-codex-turn-metadata"))
            .and_then(|raw| serde_json::from_str(raw).ok());
        let field = |name: &str| meta.as_ref()?.get(name)?.as_str().and_then(identifier);
        let turn = header("x-codex-image-turn-id")
            .and_then(identifier)
            .or_else(|| field("turn_id"));
        let session = [
            "session_id",
            "x-session-id",
            "session-id",
            "thread-id",
            "conversation_id",
        ]
        .into_iter()
        .find_map(|name| header(name).and_then(identifier))
        .or_else(|| field("thread_id"))
        .or_else(|| {
            body.pointer("/metadata/session_id")?
                .as_str()
                .and_then(identifier)
        })
        .or_else(|| body.get("prompt_cache_key")?.as_str().and_then(identifier));
        Self {
            caller: caller.finalize().into(),
            turn,
            session,
            compaction: meta
                .as_ref()
                .is_some_and(|v| v["request_kind"] == "compaction"),
        }
    }
}

impl TaskState {
    pub(super) fn remember(&self, who: Identity, provider: String) {
        if who.turn.is_none() && who.session.is_none() {
            return;
        }
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        for (by_turn, id) in [(false, who.session.as_ref()), (true, who.turn.as_ref())] {
            let Some(id) = id else { continue };
            let key = (who.caller, by_turn, id.clone());
            turns.shift_remove(&key);
            if turns.len() >= LIMIT {
                turns.shift_remove_index(0);
            }
            turns.insert(key, (Instant::now(), provider.clone(), who.session.clone()));
        }
    }

    fn provider(&self, who: &Identity) -> Option<String> {
        // Never substitute the last session turn for a different explicit turn.
        let id = who.turn.as_ref().or(who.session.as_ref())?;
        let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let (at, provider, session) = turns.get(&(who.caller, who.turn.is_some(), id.clone()))?;
        if at.elapsed() >= TURN_TTL
            || who
                .session
                .as_ref()
                .zip(session.as_ref())
                .is_some_and(|(a, b)| a != b)
        {
            return None;
        }
        Some(provider.clone())
    }

    pub(super) fn guard(
        self: &Arc<Self>,
        who: Option<&Identity>,
        provider: &str,
        body: &Value,
    ) -> Result<Option<CompactGuard>, ProxyError> {
        let Some(who) = who else { return Ok(None) };
        let Some(session) = &who.session else {
            return Ok(None);
        };
        let Some(model) = body
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 512)
        else {
            return Ok(None);
        };
        let key = (
            who.caller,
            session.clone(),
            provider.to_owned(),
            model.to_owned(),
        );
        let failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, count)) = failures.get(&key) {
            if *count >= 3 && at.elapsed() < HOLD {
                let left = HOLD.saturating_sub(at.elapsed()).as_secs() + 1;
                return Err(ProxyError::InvalidRequest(format!("Codex compaction failed 3 times for this conversation. Retry in {left}s or change the compaction model.")));
            }
        }
        Ok(Some(CompactGuard {
            state: self.clone(),
            key,
        }))
    }
}

pub(super) struct CompactGuard {
    state: Arc<TaskState>,
    key: CompactKey,
}

impl CompactGuard {
    fn record(&self, status: u16) {
        if matches!(status, 401 | 403) {
            return;
        }
        let mut failures = self
            .state
            .failures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let previous = failures.shift_remove(&self.key);
        if (200..300).contains(&status) {
            return;
        }
        let count = previous
            .filter(|(at, _)| at.elapsed() < HOLD)
            .map_or(0, |(_, n)| n);
        if failures.len() >= LIMIT {
            failures.shift_remove_index(0);
        }
        failures.insert(self.key.clone(), (Instant::now(), count.saturating_add(1)));
    }

    // A 200 with response.failed or a broken stream still paid for the full input.
    // Observe terminal events without buffering the entire summary or changing it.
    pub(super) fn observe(
        self,
        response: Result<Response, ProxyError>,
    ) -> Result<Response, ProxyError> {
        let response = response.inspect_err(|e| self.record(map_proxy_error_to_status(e)))?;
        if !response.status().is_success() || !is_stream(&response) {
            self.record(response.status().as_u16());
            return Ok(response);
        }
        let (parts, body) = response.into_parts();
        let stream = async_stream::stream! {
            let mut input = body.into_data_stream();
            let mut events = crate::proxy::sse::SseBuffer::with_max_pending_bytes(crate::proxy::sse::MAX_SSE_EVENT_BYTES);
            let mut terminal = false;
            while let Some(chunk) = input.next().await {
                if !terminal {
                    if let Ok(bytes) = &chunk {
                        events.push_bytes(bytes);
                        while let Some(block) = events.next_block() {
                            if let Some(status) = summary_status(block) {
                                self.record(status);
                                terminal = true;
                                break;
                            }
                        }
                    } else {
                        self.record(502);
                        terminal = true;
                    }
                }
                yield chunk;
            }
            if !terminal { self.record(summary_status(events.pending()).unwrap_or(502)); }
        };
        Ok(Response::from_parts(
            parts,
            axum::body::Body::from_stream(stream),
        ))
    }
}

fn summary_status(block: &str) -> Option<u16> {
    let lines = crate::proxy::sse::split_sse_lines(block);
    let event = lines
        .iter()
        .find_map(|line| super::strip_sse_field(line, "event"));
    let data = lines
        .iter()
        .filter_map(|line| super::strip_sse_field(line, "data"))
        .collect::<Vec<_>>()
        .join("\n");
    let value = serde_json::from_str::<Value>(&data).ok()?;
    match value.get("type").and_then(Value::as_str).or(event)? {
        "response.completed"
            if value
                .pointer("/response/status")
                .is_none_or(|s| s == "completed")
                && value["response"]["error"].is_null() =>
        {
            Some(200)
        }
        "response.completed" | "response.failed" | "response.incomplete" | "error" => {
            let status = value
                .pointer("/response/error/status")
                .or_else(|| value.pointer("/error/status"))
                .and_then(Value::as_u64);
            Some(match status {
                Some(401) => 401,
                Some(403) => 403,
                _ => 502,
            })
        }
        _ => None,
    }
}

fn is_stream(response: &Response) -> bool {
    response
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
        })
}

/// The request future ends at the headers for SSE. Keep the same deadline
/// while the client consumes the body, including time spent waiting for data.
pub(super) fn limit_stream(response: Response, deadline: tokio::time::Instant) -> Response {
    if !is_stream(&response) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let stream = async_stream::stream! {
        let mut input = body.into_data_stream();
        loop {
            match tokio::time::timeout_at(deadline, input.next()).await {
                Ok(Some(chunk)) => yield chunk,
                Ok(None) => break,
                Err(error) => {
                    yield Err(axum::Error::new(error));
                    break;
                }
            }
        }
    };
    Response::from_parts(parts, axum::body::Body::from_stream(stream))
}

pub(super) async fn target(
    state: &ProxyState,
    id: String,
    model: String,
    body: &Value,
) -> Result<StackTarget, ProxyError> {
    if id.trim().is_empty() || model.trim().is_empty() {
        return Err(ProxyError::ConfigError(
            "Missing Codex task provider or model".into(),
        ));
    }
    let provider = state
        .db
        .run_blocking(move |db| db.get_provider_by_id(&id, &AppType::Codex))
        .await
        .map_err(|e| ProxyError::DatabaseError(e.to_string()))?
        .ok_or_else(|| {
            ProxyError::ConfigError("The selected Codex task provider was removed".into())
        })?;
    if crate::proxy::providers::is_codex_official_provider(&provider)
        && crate::settings::codex_proxy_without_official_login()
    {
        return Err(ProxyError::CodexOfficialLoginPaused);
    }
    Ok(StackTarget {
        provider,
        original_model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&model)
            .to_owned(),
        upstream_model: model,
    })
}

pub(super) async fn image_target(
    state: &ProxyState,
    headers: &HeaderMap,
    body: &mut Value,
    route: &crate::settings::CodexImageRoute,
) -> Result<Option<StackTarget>, ProxyError> {
    if !body.is_object() {
        return Err(ProxyError::InvalidRequest(
            "Expected a JSON image request".into(),
        ));
    }
    let id = route.provider_id.clone().or_else(|| {
        if headers
            .get("x-codex-image-turn-id")
            .is_some_and(|v| v.to_str().ok().and_then(identifier).is_none())
        {
            return None;
        }
        state
            .codex_tasks
            .provider(&Identity::from_request(headers, body))
    });
    let model = route
        .model
        .as_deref()
        .or_else(|| body["model"].as_str())
        .unwrap_or("gpt-image-2");
    let selected = match id {
        Some(id) => target(state, id, model.to_owned(), body).await,
        None => Err(ProxyError::ConfigError("No matching Codex conversation for this image. Select an image provider or start a new turn.".into())),
    };
    let target = match selected {
        Ok(target) => target,
        Err(ProxyError::ConfigError(_) | ProxyError::CodexOfficialLoginPaused)
            if route.fallback_to_default =>
        {
            log::warn!("[Codex] Image target unavailable, using the default route before dispatch");
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    body["model"] = Value::String(target.upstream_model.clone());
    if let Some(size) = &route.size {
        if body["size"].is_null() || body["size"] == "auto" {
            body["size"] = Value::String(size.clone());
        }
    }
    Ok(Some(target))
}

const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_INLINE_BYTES: usize = 64 * 1024 * 1024;

async fn download_image(raw: &str, limit: usize) -> Option<Vec<u8>> {
    // Follow no redirects and use no cookies, API key, user proxy or ambient
    // credentials. Pin the connection to the public addresses we validated.
    let url = crate::deeplink::parse_icon_url(raw)?;
    let (domain, addrs) = crate::deeplink::resolve_public(&url).await.ok()?;
    if addrs.iter().any(|a| {
        matches!(a.ip().to_canonical(), std::net::IpAddr::V4(ip)
        if matches!(ip.octets(), [198, 18 | 19, _, _]))
    }) {
        return None;
    }
    let client = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(&domain, &addrs)
        .timeout(Duration::from_secs(45))
        .build()
        .ok()?;
    let mut response = client.get(url).send().await.ok()?;
    if !response.status().is_success()
        || !response
            .headers()
            .get(http::header::CONTENT_TYPE)?
            .to_str()
            .ok()?
            .starts_with("image/")
        || response.content_length().is_some_and(|n| n > limit as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > limit {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    (!bytes.is_empty()).then_some(bytes)
}

pub(super) async fn inline_images(response: Response) -> Result<Response, ProxyError> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    if !response.status().is_success() || is_stream(&response) {
        return Ok(response);
    }
    let (mut parts, body) = response.into_parts();
    let max = crate::proxy::hyper_client::MAX_RESPONSE_BODY_BYTES;
    let bytes = axum::body::to_bytes(body, max)
        .await
        .map_err(|_| ProxyError::ResponseBodyTooLarge(max))?;
    if !bytes.windows(5).any(|w| w == b"\"url\"") {
        return Ok(Response::from_parts(parts, bytes.into()));
    }
    let mut result = serde_json::from_slice::<Value>(&bytes)
        .map_err(|_| ProxyError::TransformError("Invalid image response".into()))?;
    let mut budget = MAX_INLINE_BYTES.min(max.saturating_sub(bytes.len()) / 4 * 3);
    let mut changed = false;
    if let Some(data) = result.get_mut("data").and_then(Value::as_array_mut) {
        if data.len() > 16 {
            return Err(ProxyError::TransformError(
                "Too many image URLs to inline".into(),
            ));
        }
        for image in data {
            if image["b64_json"].as_str().is_some_and(|s| !s.is_empty()) {
                continue;
            }
            let Some(url) = image.get("url").and_then(Value::as_str) else {
                continue;
            };
            let limit = MAX_IMAGE_BYTES.min(budget);
            let raw = if let Some(src) = url.strip_prefix("data:image/") {
                src.split_once(";base64,")
                    .filter(|(_, encoded)| encoded.len() <= limit.div_ceil(3) * 4)
                    .and_then(|(_, encoded)| STANDARD.decode(encoded).ok())
            } else {
                download_image(url, limit).await
            };
            let Some(raw) = raw.filter(|v| !v.is_empty() && v.len() <= limit) else {
                // Never issue a second generation request on a download failure.
                return Err(ProxyError::TransformError("The provider returned an image URL that could not be inlined. The image may already be billed.".into()));
            };
            budget -= raw.len();
            image["b64_json"] = Value::String(STANDARD.encode(raw));
            if let Some(obj) = image.as_object_mut() {
                obj.remove("url");
            }
            changed = true;
        }
    }
    if !changed {
        return Ok(Response::from_parts(parts, bytes.into()));
    }
    super::strip_entity_headers_for_rebuilt_body(&mut parts.headers);
    parts.headers.remove(http::header::ETAG);
    for name in ["content-md5", "digest", "content-digest", "repr-digest"] {
        parts.headers.remove(name);
    }
    let encoded = serde_json::to_vec(&result).map_err(|e| ProxyError::Internal(e.to_string()))?;
    Ok(Response::from_parts(parts, encoded.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        response::IntoResponse,
    };
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn compact_guard_reads_split_terminal_events_and_isolates_models() {
        let state = Arc::new(TaskState::default());
        let body = json!({"model":"m","prompt_cache_key":"thread-1"});
        let id = Identity::from_request(&HeaderMap::new(), &body);
        let guard = || state.guard(Some(&id), "p", &body).unwrap().unwrap();
        let observe = |s: &'static str| async move {
            let chunks = futures::stream::iter(s.as_bytes().chunks(7).map(Ok::<_, std::io::Error>));
            let response = Response::builder()
                .header("content-type", "text/event-stream; charset=utf-8")
                .body(Body::from_stream(chunks))
                .unwrap();
            let r = guard().observe(Ok(response)).unwrap();
            assert_eq!(to_bytes(r.into_body(), 4096).await.unwrap(), s);
        };
        guard().record(502);
        guard().record(502);
        observe("data: {\"type\":\"response.completed\"}\r\n\r\n").await;
        for _ in 0..4 {
            guard().record(401);
        }
        observe("event: response.failed\ndata: {\"response\":{\"status\":\"failed\"}}\n\n").await;
        observe("data: {\"type\":\"response.incomplete\"}\n\n").await;
        observe("data: {\"type\":\"response.created\"}\n\n").await;
        assert!(state.guard(Some(&id), "p", &body).is_err());
        assert!(state
            .guard(Some(&id), "p", &json!({"model":"other"}))
            .is_ok());
        assert!(state.guard(Some(&id), "other", &body).is_ok());
        tokio::time::advance(HOLD).await;
        guard().record(200);
        assert!(state.failures.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn inline_images_rebuilds_entity_headers_and_rejects_local_urls() {
        let response = |url: &str| {
            (
                [
                    ("etag", "old"),
                    ("content-length", "1"),
                    ("x-trace-id", "abc"),
                ],
                axum::Json(json!({"data":[{"url":url}]})),
            )
                .into_response()
        };
        let r = inline_images(response("data:image/png;base64,YQ=="))
            .await
            .unwrap();
        assert_eq!(r.headers()["x-trace-id"], "abc");
        assert!(!r.headers().contains_key("etag") && !r.headers().contains_key("content-length"));
        for url in [
            "http://127.0.0.1/x",
            "https://localhost/x",
            "https://[::1]/x",
            "data:text/plain;base64,YQ==",
        ] {
            assert!(inline_images(response(url)).await.is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn turn_bindings_are_scoped_to_the_caller_and_expire() {
        let state = TaskState::default();
        let mut headers = HeaderMap::new();
        headers.insert("session-id", "s".parse().unwrap());
        let body = json!({"client_metadata":{"x-codex-turn-metadata":"{\"turn_id\":\"turn\"}"}});
        state.remember(Identity::from_request(&headers, &body), "art".to_owned());
        headers.insert("x-codex-image-turn-id", "turn".parse().unwrap());
        let lookup = |h: &HeaderMap| state.provider(&Identity::from_request(h, &Value::Null));
        assert_eq!(lookup(&headers).as_deref(), Some("art"));
        headers.insert("authorization", "Bearer test".parse().unwrap());
        assert!(lookup(&headers).is_none());
        headers.remove("authorization");
        tokio::time::advance(TURN_TTL - Duration::from_secs(1)).await;
        assert_eq!(lookup(&headers).as_deref(), Some("art"));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(lookup(&headers).is_none());
    }
}
