//! In-memory upstream-attempt activity. This is independent of billed usage.
//! Only bounded metadata and counters are retained; response inspection is local
//! to the body stream and never stores response content in the activity rows.

use super::hyper_client::ProxyResponse;
use super::sse::{strip_sse_field, SseBuffer};
use super::ProxyError;
use bytes::Bytes;
use futures::Stream;
use serde::Serialize;
use serde_json::Value;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use tauri::{AppHandle, Emitter};

pub const EVENT_UPSTREAM_REQUEST_LOG_UPDATED: &str = "upstream-request-log-updated";
const CAPACITY: usize = 1000;
const MAX_INSPECTION_BYTES: usize = 1024 * 1024;
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
static EMIT_SCHEDULED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum UpstreamRequestStatus {
    Sending,
    Receiving,
    Success,
    Failed,
    Cancelled,
}

impl UpstreamRequestStatus {
    fn terminal(self) -> bool {
        matches!(self, Self::Success | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamRequestLog {
    pub id: String,
    pub request_group_id: String,
    pub session_id: Option<String>,
    pub batch_id: String,
    pub app_type: String,
    pub provider_id: String,
    pub provider_name: String,
    pub api_key_name: Option<String>,
    pub model: String,
    pub method: String,
    pub endpoint: String,
    pub target: String,
    pub replica_index: usize,
    pub replica_count: usize,
    pub started_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
    pub status: UpstreamRequestStatus,
    pub status_code: Option<u16>,
    pub request_bytes: u64,
    pub response_bytes: u64,
    pub selected: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamRequestSnapshot {
    pub revision: u64,
    pub capacity: usize,
    pub logs: Vec<UpstreamRequestLog>,
}

pub struct UpstreamRequestContext {
    pub request_group_id: String,
    pub session_id: Option<String>,
    pub batch_id: String,
    pub app_type: String,
    pub provider_id: String,
    pub provider_name: String,
    pub api_key_name: Option<String>,
    pub model: String,
    pub method: String,
    pub endpoint: String,
    pub target: String,
    pub replica_count: usize,
}

struct LogStore {
    revision: u64,
    capacity: usize,
    logs: VecDeque<UpstreamRequestLog>,
}

impl LogStore {
    fn new(capacity: usize) -> Self {
        Self {
            revision: 0,
            capacity,
            logs: VecDeque::new(),
        }
    }

    fn insert(&mut self, row: UpstreamRequestLog) {
        if self.logs.len() >= self.capacity {
            // Prefer retaining live attempts. Even when all rows are active,
            // the hard capacity bounds memory and old guards cannot reinsert.
            let old = self
                .logs
                .iter()
                .position(|row| row.status.terminal())
                .unwrap_or(0);
            self.logs.remove(old);
        }
        self.logs.push_back(row);
        self.revision = self.revision.saturating_add(1);
    }

    fn update(&mut self, id: &str, change: impl FnOnce(&mut UpstreamRequestLog)) {
        let Some(row) = self.logs.iter_mut().find(|row| row.id == id) else {
            return;
        };
        change(row);
        row.updated_at = chrono::Utc::now().timestamp_millis();
        self.revision = self.revision.saturating_add(1);
    }

    fn snapshot(&self) -> UpstreamRequestSnapshot {
        UpstreamRequestSnapshot {
            revision: self.revision,
            capacity: self.capacity,
            logs: self.logs.iter().rev().cloned().collect(),
        }
    }
}

fn store() -> &'static Arc<Mutex<LogStore>> {
    static STORE: OnceLock<Arc<Mutex<LogStore>>> = OnceLock::new();
    STORE.get_or_init(|| Arc::new(Mutex::new(LogStore::new(CAPACITY))))
}

pub fn init(handle: AppHandle) {
    let _ = APP_HANDLE.set(handle);
}

pub fn snapshot() -> UpstreamRequestSnapshot {
    store()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .snapshot()
}

fn notify() {
    let Some(handle) = APP_HANDLE.get() else {
        return;
    };
    if EMIT_SCHEDULED.swap(true, Ordering::AcqRel) {
        return;
    }
    let handle = handle.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        EMIT_SCHEDULED.store(false, Ordering::Release);
        if let Err(error) = handle.emit(EVENT_UPSTREAM_REQUEST_LOG_UPDATED, ()) {
            log::warn!("emit {EVENT_UPSTREAM_REQUEST_LOG_UPDATED} failed: {error}");
        }
    });
}

fn bounded(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

pub fn start(
    context: &UpstreamRequestContext,
    replica_index: usize,
    request_bytes: usize,
) -> AttemptGuard {
    start_in(store().clone(), context, replica_index, request_bytes)
}

fn start_in(
    store: Arc<Mutex<LogStore>>,
    context: &UpstreamRequestContext,
    replica_index: usize,
    request_bytes: usize,
) -> AttemptGuard {
    let now = chrono::Utc::now().timestamp_millis();
    let id = uuid::Uuid::new_v4().to_string();
    let row = UpstreamRequestLog {
        id: id.clone(),
        request_group_id: bounded(&context.request_group_id, 128),
        session_id: context
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| bounded(id, 512)),
        batch_id: bounded(&context.batch_id, 128),
        app_type: bounded(&context.app_type, 40),
        provider_id: bounded(&context.provider_id, 128),
        provider_name: bounded(&context.provider_name, 200),
        api_key_name: context
            .api_key_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| bounded(name, 200)),
        model: bounded(&context.model, 200),
        method: bounded(&context.method, 16),
        // The integration passes an endpoint path and an origin-only target.
        // Strip query/userinfo/path again rather than relying on caller hygiene.
        endpoint: bounded(context.endpoint.split('?').next().unwrap_or(""), 256),
        target: bounded(&crate::redact_url_origin_for_log(&context.target), 256),
        replica_index,
        replica_count: context.replica_count,
        started_at: now,
        updated_at: now,
        finished_at: None,
        status: UpstreamRequestStatus::Sending,
        status_code: None,
        request_bytes: request_bytes as u64,
        response_bytes: 0,
        selected: false,
        error: None,
    };
    store
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(row);
    notify();
    AttemptGuard {
        state: Arc::new(AttemptState {
            store,
            id,
            replica_count: context.replica_count as u32,
            selected: AtomicBool::new(false),
            body_completed: AtomicBool::new(false),
        }),
    }
}

struct AttemptState {
    store: Arc<Mutex<LogStore>>,
    id: String,
    replica_count: u32,
    selected: AtomicBool,
    body_completed: AtomicBool,
}

impl AttemptState {
    fn update(&self, change: impl FnOnce(&mut UpstreamRequestLog)) {
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .update(&self.id, change);
        notify();
    }

    fn fail(&self, message: &'static str) {
        self.update(|row| {
            // A later explicit body limit can invalidate a fully buffered row.
            row.status = UpstreamRequestStatus::Failed;
            row.error = Some(message.into());
            row.finished_at = Some(chrono::Utc::now().timestamp_millis());
        });
    }

    fn complete(&self) {
        self.body_completed.store(true, Ordering::Release);
        if self.selected.load(Ordering::Acquire) {
            self.update(|row| {
                if !row.status.terminal() {
                    row.status = UpstreamRequestStatus::Success;
                    row.finished_at = Some(chrono::Utc::now().timestamp_millis());
                }
            });
        }
    }
}

/// The only cancellation owner. Observational byte streams share state without
/// owning this guard, so priming/rebuffering cannot cancel a valid candidate.
pub struct AttemptGuard {
    state: Arc<AttemptState>,
}

impl AttemptGuard {
    pub(crate) fn replica_count(&self) -> u32 {
        self.state.replica_count.max(1)
    }
}

/// A report-only handle for errors produced by response processing. It owns no
/// cancellation guard and introduces no independent timeout or byte accounting.
#[derive(Clone)]
pub(crate) struct UpstreamRequestReporter {
    state: Arc<AttemptState>,
}

impl UpstreamRequestReporter {
    /// A converter consumed the protocol terminal and will stop reading upstream.
    pub(crate) fn protocol_completed(&self) {
        self.state.complete();
    }

    pub(crate) fn timeout(&self) {
        self.state.fail("Upstream response timed out");
    }

    pub(crate) fn body_failed(&self) {
        self.state.fail("Upstream response processing failed");
    }
}

impl AttemptGuard {
    pub(crate) fn reporter(&self) -> UpstreamRequestReporter {
        UpstreamRequestReporter {
            state: self.state.clone(),
        }
    }

    pub fn observe_response(&self, response: ProxyResponse) -> ProxyResponse {
        let status = response.status();
        let headers = response.headers().clone();
        self.state.update(|row| {
            if !row.status.terminal() {
                row.status = UpstreamRequestStatus::Receiving;
            }
            row.status_code = Some(status.as_u16());
        });
        let (response, hook) = response.take_success_terminal_hook();
        let inspector = BodyInspector::new(&headers);
        let observed = ProxyResponse::streamed(
            status,
            headers,
            ObservedStream {
                stream: response.bytes_stream(),
                state: self.state.clone(),
                inspector,
            },
        );
        match hook {
            Some(hook) => observed.with_success_terminal_hook(hook),
            None => observed,
        }
    }

    pub fn fail(&self, error: &ProxyError) {
        let message = match error {
            ProxyError::UpstreamError { status, .. } => {
                // Semantic failures can arrive inside HTTP 200. Keep the actual
                // wire status even when the retry loop classifies them as 5xx/429.
                self.state.update(|row| {
                    row.status_code.get_or_insert(*status);
                });
                "Upstream returned an error response"
            }
            ProxyError::Timeout(_) => "Upstream request timed out",
            ProxyError::ResponseBodyTooLarge(_) => "Upstream response exceeded the size limit",
            ProxyError::TransformError(_) => "Upstream response failed validation",
            ProxyError::AuthError(_) => "Upstream authentication failed",
            _ => "Upstream request failed",
        };
        self.state.fail(message);
    }

    pub fn accept(self, response: ProxyResponse) -> ProxyResponse {
        // Validation only makes a candidate eligible. Several replicas can be
        // ready in one poll, but only the selected one may finish as success.
        ProxyResponse::WithUpstreamRequestLog {
            response: Box::new(response),
            guard: self,
        }
    }

    pub(crate) fn mark_selected(&self) {
        self.state.update(|row| row.selected = true);
        self.state.selected.store(true, Ordering::Release);
        if self.state.body_completed.load(Ordering::Acquire) {
            self.state.complete();
        }
    }

    pub(crate) fn response_consumed(&self) {
        self.state.complete();
    }

    pub(crate) fn keep_alive_stream(
        self,
        stream: Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>,
    ) -> Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>> {
        Box::pin(LifecycleStream {
            stream,
            guard: self,
        })
    }
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        self.state.update(|row| {
            if !row.status.terminal() {
                row.status = UpstreamRequestStatus::Cancelled;
                row.finished_at = Some(chrono::Utc::now().timestamp_millis());
                row.error = None;
            }
        });
    }
}

struct LifecycleStream {
    stream: Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>,
    guard: AttemptGuard,
}

impl Stream for LifecycleStream {
    type Item = Result<Bytes, std::io::Error>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.stream.as_mut().poll_next(cx) {
            Poll::Ready(None) => {
                this.guard.response_consumed();
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(error))) => {
                this.guard.state.fail("Upstream response body failed");
                Poll::Ready(Some(Err(error)))
            }
            other => other,
        }
    }
}

struct ObservedStream {
    stream: Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>,
    state: Arc<AttemptState>,
    inspector: BodyInspector,
}

impl Stream for ObservedStream {
    type Item = Result<Bytes, std::io::Error>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.stream.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                this.state.update(|row| {
                    row.response_bytes = row.response_bytes.saturating_add(bytes.len() as u64)
                });
                if this.inspector.push(&bytes) {
                    this.state.fail("Upstream returned an error response");
                }
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.state.fail("Upstream response body failed");
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                if this.inspector.finish() {
                    this.state
                        .fail("Upstream response was invalid or incomplete");
                }
                this.state.complete();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Bounded detection only. It never changes or suppresses upstream bytes.
struct BodyInspector {
    buffer: Vec<u8>,
    sse: SseBuffer,
    is_sse: bool,
    json_declared: bool,
    overflowed: bool,
    terminal: bool,
    failed: bool,
    encoding: Option<String>,
}

impl BodyInspector {
    fn new(headers: &http::HeaderMap) -> Self {
        let content_type = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        Self {
            buffer: Vec::new(),
            sse: SseBuffer::with_max_pending_bytes(MAX_INSPECTION_BYTES),
            is_sse: content_type.contains("text/event-stream"),
            json_declared: content_type.contains("json"),
            overflowed: false,
            terminal: false,
            failed: false,
            encoding: super::content_encoding::get_content_encoding(headers),
        }
    }

    fn push(&mut self, bytes: &[u8]) -> bool {
        if self.encoding.is_some() {
            self.buffer_bytes(bytes);
            return false;
        }
        if self.is_sse {
            self.sse.push_bytes(bytes);
        } else {
            self.buffer_bytes(bytes);
            let trimmed = self.buffer.trim_ascii_start();
            if trimmed.starts_with(b"data:")
                || trimmed.starts_with(b"event:")
                || trimmed.starts_with(b":")
            {
                self.is_sse = true;
                self.sse.push_bytes(&self.buffer);
                self.buffer.clear();
            }
        }
        if self.is_sse {
            while let Some(block) = self.sse.next_block() {
                let (terminal, failed) = inspect_sse(block);
                self.terminal |= terminal;
                self.failed |= failed;
            }
        }
        self.failed
    }

    fn buffer_bytes(&mut self, bytes: &[u8]) {
        if bytes.len() > MAX_INSPECTION_BYTES.saturating_sub(self.buffer.len()) {
            self.overflowed = true;
            self.buffer.clear();
        } else if !self.overflowed {
            self.buffer.extend_from_slice(bytes);
        }
    }

    fn finish(&mut self) -> bool {
        if let Some(encoding) = self.encoding.take() {
            if self.overflowed {
                return self.failed;
            }
            // Inspect decoded content only at EOF, without changing the wire
            // stream or counting these decoded bytes a second time. Skipping
            // inspection is not evidence of a missing SSE terminal.
            match super::content_encoding::decompress_body_with_limit(
                &encoding,
                &self.buffer,
                MAX_INSPECTION_BYTES,
            ) {
                Ok(Some(decoded)) => {
                    self.buffer.clear();
                    self.push(&decoded);
                }
                Ok(None) | Err(super::content_encoding::DecompressError::TooLarge { .. }) => {
                    return self.failed;
                }
                Err(super::content_encoding::DecompressError::Io(_)) => return true,
            }
        }
        if self.is_sse {
            let (terminal, failed) = inspect_sse(&self.sse.take_tail());
            self.terminal |= terminal;
            self.failed |= failed;
            // A clean transport EOF without the protocol terminal is truncated.
            return self.failed || !self.terminal;
        }
        if self.overflowed {
            return self.failed;
        }
        let bytes = &self.buffer;
        match serde_json::from_slice::<Value>(bytes) {
            Ok(value) => {
                json_failed(&value)
                    || matches!(
                        value.get("status").and_then(Value::as_str),
                        Some("in_progress" | "queued")
                    )
                    || value.is_null()
                    || value.as_object().is_some_and(serde_json::Map::is_empty)
                    || value.as_array().is_some_and(Vec::is_empty)
            }
            Err(_) => {
                self.json_declared
                    || bytes.iter().all(u8::is_ascii_whitespace)
                    || matches!(bytes.trim_ascii_start().first(), Some(b'{' | b'[' | b'<'))
            }
        }
    }
}

fn json_failed(value: &Value) -> bool {
    value.get("error").is_some_and(|error| !error.is_null())
        || value.get("type").and_then(Value::as_str) == Some("error")
        || matches!(
            value.get("status").and_then(Value::as_str),
            Some("failed" | "cancelled" | "incomplete")
        )
        || value.get("response").is_some_and(json_failed)
        || value
            .pointer("/promptFeedback/blockReason")
            .is_some_and(|v| !v.is_null())
}

fn inspect_sse(block: &str) -> (bool, bool) {
    let event = block
        .lines()
        .find_map(|line| strip_sse_field(line, "event"))
        .map(str::trim);
    let data = block
        .lines()
        .filter_map(|line| strip_sse_field(line, "data"))
        .collect::<Vec<_>>()
        .join("\n");
    if data.trim() == "[DONE]" {
        return (true, false);
    }
    let Ok(value) = serde_json::from_str::<Value>(&data) else {
        return (false, false);
    };
    let event = event.or_else(|| value.get("type").and_then(Value::as_str));
    let failed = json_failed(&value)
        || matches!(
            event,
            Some("error" | "response.failed" | "response.incomplete" | "response.cancelled")
        );
    let terminal = matches!(
        event,
        Some("response.completed" | "message_stop" | "response.compaction")
    ) || value
        .get("choices")
        .and_then(Value::as_array)
        .is_some_and(|choices| {
            !choices.is_empty()
                && choices.iter().all(|choice| {
                    choice
                        .get("finish_reason")
                        .is_some_and(|reason| !reason.is_null())
                })
        })
        || value
            .get("candidates")
            .and_then(Value::as_array)
            .is_some_and(|candidates| {
                !candidates.is_empty()
                    && candidates.iter().all(|candidate| {
                        candidate
                            .get("finishReason")
                            .is_some_and(|reason| !reason.is_null())
                    })
            });
    (terminal, failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    fn context() -> UpstreamRequestContext {
        UpstreamRequestContext {
            request_group_id: "group".into(),
            session_id: Some("codex_session-123".into()),
            batch_id: "batch".into(),
            app_type: "codex".into(),
            provider_id: "provider".into(),
            provider_name: "Test".into(),
            api_key_name: Some("Primary remark".into()),
            model: "model".into(),
            method: "POST".into(),
            endpoint: "/responses?api_key=private".into(),
            target: "https://user:secret@example.com/private/key".into(),
            replica_count: 2,
        }
    }
    fn local_start() -> (Arc<Mutex<LogStore>>, AttemptGuard) {
        let store = Arc::new(Mutex::new(LogStore::new(1000)));
        let guard = start_in(store.clone(), &context(), 1, 20);
        (store, guard)
    }
    fn row(store: &Arc<Mutex<LogStore>>) -> UpstreamRequestLog {
        store.lock().unwrap().snapshot().logs[0].clone()
    }
    fn response(body: &'static str, sse: bool) -> ProxyResponse {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "content-type",
            http::HeaderValue::from_static(if sse {
                "text/event-stream"
            } else {
                "application/json"
            }),
        );
        ProxyResponse::buffered(
            http::StatusCode::OK,
            headers,
            Bytes::from_static(body.as_bytes()),
        )
    }

    fn gzip(payload: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, payload).unwrap();
        encoder.finish().unwrap()
    }

    fn encoded_sse(body: &[u8], encoding: &'static str) -> ProxyResponse {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "content-type",
            http::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert("content-encoding", http::HeaderValue::from_static(encoding));
        let chunks: Vec<Result<Bytes, std::io::Error>> = body
            .chunks(7.max(body.len() / 128))
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        ProxyResponse::streamed(http::StatusCode::OK, headers, futures::stream::iter(chunks))
    }

    #[tokio::test]
    async fn upstream_request_gzip_sse_success_and_semantic_error_preserve_wire_bytes() {
        for (wire, expected) in [
            (
                concat!(
                    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"status\":\"in_progress\"}}\n\n",
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                ),
                UpstreamRequestStatus::Success,
            ),
            (
                "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"private gzip error\"}}\n\n",
                UpstreamRequestStatus::Failed,
            ),
        ] {
            let (store, guard) = local_start();
            let compressed = gzip(wire.as_bytes());
            let observed = guard.observe_response(encoded_sse(&compressed, "gzip"));
            let accepted = guard.accept(observed);
            accepted.mark_upstream_selected();
            assert_eq!(accepted.headers()["content-encoding"], "gzip");
            let returned = accepted.bytes_with_limit(4096).await.unwrap();
            assert_eq!(returned.as_ref(), compressed);
            let activity = row(&store);
            assert_eq!(activity.status, expected);
            assert_eq!(activity.response_bytes, compressed.len() as u64);
            assert!(!serde_json::to_string(&activity)
                .unwrap()
                .contains("private gzip error"));
        }
    }

    #[tokio::test]
    async fn upstream_request_uninspectable_encoded_sse_does_not_invent_missing_terminal_failure() {
        let over_budget = vec![b'x'; MAX_INSPECTION_BYTES + 1];
        let compressed = gzip(&over_budget);
        assert!(compressed.len() < MAX_INSPECTION_BYTES);
        for (body, encoding) in [
            (compressed.as_slice(), "gzip"),
            (over_budget.as_slice(), "gzip"),
            (b"opaque encoded bytes".as_slice(), "snappy"),
        ] {
            let (store, guard) = local_start();
            let observed = guard.observe_response(encoded_sse(body, encoding));
            let accepted = guard.accept(observed);
            accepted.mark_upstream_selected();
            let returned = accepted
                .bytes_with_limit(MAX_INSPECTION_BYTES + 1)
                .await
                .unwrap();
            assert_eq!(returned.as_ref(), body);
            assert_eq!(row(&store).status, UpstreamRequestStatus::Success);
            assert!(row(&store).error.is_none());
        }
    }

    #[test]
    fn upstream_request_start_visible_bounded_metadata_and_cancelled_guard() {
        let (store, guard) = local_start();
        let first = row(&store);
        assert_eq!(first.session_id.as_deref(), Some("codex_session-123"));
        assert_eq!(first.status, UpstreamRequestStatus::Sending);
        assert_eq!(first.api_key_name.as_deref(), Some("Primary remark"));
        assert_eq!(
            serde_json::to_value(&first).unwrap()["apiKeyName"],
            "Primary remark"
        );
        assert_eq!(first.endpoint, "/responses");
        assert_eq!(first.target, "https://example.com");
        assert!(first.finished_at.is_none());
        drop(guard);
        assert_eq!(row(&store).status, UpstreamRequestStatus::Cancelled);
        assert_eq!(row(&store).api_key_name.as_deref(), Some("Primary remark"));
    }

    #[tokio::test]
    async fn upstream_request_validation_eof_does_not_succeed_until_acceptance_or_recount_replay() {
        let (store, guard) = local_start();
        let raw = guard.observe_response(response(
            "{\"id\":\"response\",\"status\":\"completed\"}",
            false,
        ));
        let status = raw.status();
        let headers = raw.headers().clone();
        let bytes = raw.bytes_with_limit(1024).await.unwrap();
        assert_eq!(row(&store).status, UpstreamRequestStatus::Receiving);
        assert_eq!(row(&store).response_bytes, bytes.len() as u64);
        let accepted = guard.accept(ProxyResponse::buffered(status, headers, bytes.clone()));
        accepted.mark_upstream_selected();
        assert_eq!(row(&store).status, UpstreamRequestStatus::Success);
        accepted.bytes_with_limit(1024).await.unwrap();
        assert_eq!(row(&store).response_bytes, bytes.len() as u64);
        assert!(row(&store).selected);
    }

    #[tokio::test]
    async fn upstream_request_semantic_error_and_validation_error_cannot_succeed() {
        let (store, guard) = local_start();
        let raw = guard.observe_response(response(
            "{\"error\":{\"message\":\"private secret\"}}",
            false,
        ));
        let bytes = raw.bytes_with_limit(1024).await.unwrap();
        let accepted = guard.accept(response("{}", false));
        drop(accepted);
        assert_eq!(row(&store).status, UpstreamRequestStatus::Failed);
        assert!(!serde_json::to_string(&row(&store))
            .unwrap()
            .contains("private secret"));
        assert!(!bytes.is_empty());
        let (store, guard) = local_start();
        let raw = guard.observe_response(response("{\"id\":\"ok\"}", false));
        raw.bytes_with_limit(1024).await.unwrap();
        guard.fail(&ProxyError::TransformError("token=secret".into()));
        drop(guard);
        assert_eq!(row(&store).status, UpstreamRequestStatus::Failed);
        assert!(!serde_json::to_string(&row(&store))
            .unwrap()
            .contains("token=secret"));
    }

    #[tokio::test]
    async fn upstream_request_body_pending_cancel_io_error_and_sse_error() {
        let (store, guard) = local_start();
        let pending = ProxyResponse::streamed(
            http::StatusCode::OK,
            http::HeaderMap::new(),
            futures::stream::pending(),
        );
        let observed = guard.observe_response(pending);
        let accepted = guard.accept(observed);
        drop(accepted);
        assert_eq!(row(&store).status, UpstreamRequestStatus::Cancelled);
        let (store, guard) = local_start();
        let upstream = ProxyResponse::streamed(
            http::StatusCode::OK,
            http::HeaderMap::new(),
            futures::stream::once(async { Err(std::io::Error::other("private")) }),
        );
        let observed = guard.observe_response(upstream);
        let accepted = guard.accept(observed);
        assert!(accepted.bytes_with_limit(1024).await.is_err());
        assert_eq!(row(&store).status, UpstreamRequestStatus::Failed);
        let (store, guard) = local_start();
        let observed = guard.observe_response(response("event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"secret\"}}\n\n", true));
        let accepted = guard.accept(observed);
        accepted.bytes_with_limit(1024).await.unwrap();
        assert_eq!(row(&store).status, UpstreamRequestStatus::Failed);
    }

    #[tokio::test]
    async fn upstream_request_terminal_tools_success_truncation_and_late_buffer_limit_failure() {
        for (wire, expected) in [
            (
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                UpstreamRequestStatus::Success,
            ),
            (
                "data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n\n",
                UpstreamRequestStatus::Success,
            ),
            (
                "event: response.created\ndata: {\"type\":\"response.created\"}\n\n",
                UpstreamRequestStatus::Failed,
            ),
        ] {
            let (store, guard) = local_start();
            let observed = guard.observe_response(response(wire, true));
            let accepted = guard.accept(observed);
            accepted.mark_upstream_selected();
            accepted.bytes_with_limit(1024).await.unwrap();
            assert_eq!(row(&store).status, expected);
        }
        let (store, guard) = local_start();
        let observed = guard.observe_response(response("{\"id\":\"ok\"}", false));
        let bytes = observed.bytes_with_limit(1024).await.unwrap();
        let accepted = guard.accept(ProxyResponse::buffered(
            http::StatusCode::OK,
            http::HeaderMap::new(),
            bytes,
        ));
        assert!(accepted.bytes_with_limit(1).await.is_err());
        assert_eq!(row(&store).status, UpstreamRequestStatus::Failed);
    }

    #[tokio::test]
    async fn upstream_request_untyped_fragmented_sse_and_success_hook_remain_intact() {
        let (store, guard) = local_start();
        let stream = futures::stream::iter([
            Ok(Bytes::from_static(b"da")),
            Ok(Bytes::from_static(
                b"ta: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n\n",
            )),
        ]);
        let original =
            ProxyResponse::streamed(http::StatusCode::OK, http::HeaderMap::new(), stream);
        let observed = guard.observe_response(original);
        let called = Arc::new(AtomicBool::new(false));
        let hook_called = called.clone();
        let accepted = guard.accept(observed.with_success_terminal_hook(Box::new(move || {
            Box::pin(async move {
                hook_called.store(true, Ordering::Release);
            })
        })));
        let (accepted, hook) = accepted.take_success_terminal_hook();
        assert!(hook.is_some());
        accepted.mark_upstream_selected();
        let bytes = accepted.bytes_with_limit(1024).await.unwrap();
        hook.unwrap()().await;
        assert!(called.load(Ordering::Acquire));
        assert_eq!(row(&store).status, UpstreamRequestStatus::Success);
        assert_eq!(row(&store).response_bytes, bytes.len() as u64);
        assert!(row(&store).selected);
    }

    #[tokio::test]
    async fn upstream_request_healthy_responses_lifecycle_and_empty_ping_wait_for_terminal() {
        let (store, guard) = local_start();
        let wire = concat!(
            "event: response.queued\ndata: {\"type\":\"response.queued\",\"response\":{\"status\":\"queued\"}}\n\n",
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"status\":\"in_progress\"}}\n\n",
            "event: response.in_progress\ndata: {\"type\":\"response.in_progress\",\"response\":{\"status\":\"in_progress\"}}\n\n",
            "event: ping\ndata: {}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        );
        let observed = guard.observe_response(response(wire, true));
        let accepted = guard.accept(observed);
        accepted.mark_upstream_selected();
        let result = accepted.bytes_with_limit(4096).await.unwrap();
        assert_eq!(row(&store).status, UpstreamRequestStatus::Success);
        assert_eq!(row(&store).response_bytes, result.len() as u64);
    }

    #[tokio::test]
    async fn upstream_request_actual_processor_first_chunk_and_idle_timeouts_are_failed_without_connection_counts(
    ) {
        use crate::proxy::forwarder::ActiveConnectionGuard;
        use crate::proxy::handler_context::StreamingTimeoutConfig;
        use crate::proxy::response_processor::create_logged_passthrough_stream_with_terminal_hook;
        use crate::proxy::types::ProxyStatus;

        for first_chunk in [true, false] {
            let (store, guard) = local_start();
            let prefix: Vec<Result<Bytes, std::io::Error>> = if first_chunk {
                vec![]
            } else {
                vec![Ok(Bytes::from_static(b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"status\":\"in_progress\"}}\n\n"))]
            };
            let raw = ProxyResponse::streamed(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                futures::stream::iter(prefix).chain(futures::stream::pending()),
            );
            let observed = guard.observe_response(raw);
            let accepted = guard.accept(observed);
            accepted.mark_upstream_selected();
            let status = Arc::new(tokio::sync::RwLock::new(ProxyStatus::default()));
            let connection_guard = ActiveConnectionGuard::for_upstream_log(
                status.clone(),
                accepted.upstream_reporter().unwrap(),
            );
            let processed = create_logged_passthrough_stream_with_terminal_hook(
                accepted.bytes_stream(),
                "test",
                None,
                StreamingTimeoutConfig {
                    first_byte_timeout: 1,
                    idle_timeout: 1,
                },
                Some(connection_guard),
                None,
            );
            let chunks = processed.collect::<Vec<_>>().await;
            assert!(chunks
                .last()
                .unwrap()
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("超时"));
            let activity = row(&store);
            assert_eq!(activity.status, UpstreamRequestStatus::Failed);
            assert_eq!(
                activity.error.as_deref(),
                Some("Upstream response timed out")
            );
            assert!(activity.selected);
            assert_eq!(status.read().await.active_connections, 0);
            assert_eq!(status.read().await.total_requests, 0);
        }
    }

    #[tokio::test]
    async fn upstream_request_actual_non_streaming_body_timeout_is_failed() {
        let (store, guard) = local_start();
        let raw = ProxyResponse::streamed(
            http::StatusCode::OK,
            http::HeaderMap::new(),
            futures::stream::pending(),
        );
        let observed = guard.observe_response(raw);
        let accepted = guard.accept(observed);
        accepted.mark_upstream_selected();
        let result = crate::proxy::response_processor::read_decoded_body(
            accepted,
            "test",
            std::time::Duration::from_millis(20),
        )
        .await;
        assert!(matches!(result, Err(ProxyError::Timeout(_))));
        assert_eq!(row(&store).status, UpstreamRequestStatus::Failed);
        assert_eq!(
            row(&store).error.as_deref(),
            Some("Upstream response timed out")
        );
    }

    #[test]
    fn upstream_request_capacity_prefers_finished_rows_and_evicted_guards_do_not_reinsert() {
        let store = Arc::new(Mutex::new(LogStore::new(2)));
        let active = start_in(store.clone(), &context(), 1, 1);
        let old = start_in(store.clone(), &context(), 2, 1);
        let old_id = old.state.id.clone();
        drop(old);
        let newer = start_in(store.clone(), &context(), 1, 1);
        assert!(store
            .lock()
            .unwrap()
            .logs
            .iter()
            .all(|row| row.id != old_id));
        assert!(store
            .lock()
            .unwrap()
            .logs
            .iter()
            .any(|row| row.id == active.state.id));
        let last = start_in(store.clone(), &context(), 1, 1);
        drop(active);
        drop(newer);
        drop(last);
        assert_eq!(store.lock().unwrap().snapshot().logs.len(), 2);
    }
}
