//! Provider/key-scoped upstream identity rotation. Never mutate the client session or replay stores.

use super::*;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_SESSIONS: usize = 8192;
const IDLE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const SESSION_HEADERS: &[&str] = &[
    "session_id",
    "session-id",
    "x-session-id",
    "thread-id",
    "conversation_id",
    "x-claude-code-session-id",
    "claude-code-session-id",
    "x-opencode-session",
    "x-grok-conv-id",
    "x-grok-session-id",
];

type SessionKey = (String, String, String, String);

struct Segment {
    id: String,
    steps: u32,
    limit: u32,
    touched: Instant,
}

/// Per-client-request model-step IDs. Internal retries reuse the same upstream
/// session ID and API key; each provider/key keeps its own ID and counter.
#[derive(Default)]
pub(super) struct SessionRotationSteps {
    ids: HashMap<(SessionKey, usize), String>,
    force_new_segment: bool,
    pub(super) api_keys: super::api_key_pool::ApiKeyPoolSteps,
}

impl SessionRotationSteps {
    /// A compatibility retry is another upstream model step for every replica.
    /// Keep its selected credential, but reserve fresh session steps and rotate
    /// the outbound identity when that credential reaches its configured limit.
    pub(super) fn begin_retry_batch(&mut self) {
        self.ids.clear();
    }

    /// An upstream turn-limit response proves that its session counter has
    /// advanced beyond our local estimate. Retry once with a fresh identity.
    pub(super) fn begin_session_limit_retry(&mut self) {
        self.ids.clear();
        self.force_new_segment = true;
    }

    #[cfg(test)]
    fn get_or_reserve(
        &mut self,
        key: SessionKey,
        initial_id: &str,
        limit: Option<u32>,
    ) -> Option<String> {
        self.get_or_reserve_replica(key, initial_id, limit, 0)
    }

    fn get_or_reserve_replica(
        &mut self,
        key: SessionKey,
        initial_id: &str,
        limit: Option<u32>,
        replica_index: usize,
    ) -> Option<String> {
        let request_key = (key.clone(), replica_index);
        if let Some(id) = self.ids.get(&request_key) {
            return Some(id.clone());
        }
        let force_new_segment = std::mem::take(&mut self.force_new_segment);
        let id = store()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .reserve_with_forced_rotation(key.clone(), initial_id, limit, force_new_segment)?;
        self.ids.insert(request_key, id.clone());
        Some(id)
    }
}

#[derive(Default)]
struct RotationStore {
    sessions: HashMap<SessionKey, Segment>,
}

impl RotationStore {
    /// Count one model step at dispatch, including failures and cancellations.
    #[cfg(test)]
    fn reserve(&mut self, key: SessionKey, initial_id: &str, limit: Option<u32>) -> Option<String> {
        self.reserve_with_forced_rotation(key, initial_id, limit, false)
    }

    fn reserve_with_forced_rotation(
        &mut self,
        key: SessionKey,
        initial_id: &str,
        limit: Option<u32>,
        force_new_segment: bool,
    ) -> Option<String> {
        let Some(limit) = limit.filter(|limit| *limit > 0) else {
            self.sessions.remove(&key);
            return None;
        };
        let now = Instant::now();
        if self.sessions.len() >= MAX_SESSIONS && !self.sessions.contains_key(&key) {
            self.sessions
                .retain(|_, value| now.duration_since(value.touched) < IDLE_TTL);
            if self.sessions.len() >= MAX_SESSIONS {
                if let Some(oldest) = self
                    .sessions
                    .iter()
                    .min_by_key(|(_, v)| v.touched)
                    .map(|(k, _)| k.clone())
                {
                    self.sessions.remove(&oldest);
                }
            }
        }
        if force_new_segment {
            if let Some(segment) = self.sessions.get_mut(&key) {
                segment.steps = limit;
            }
        }
        // Different credentials must not initially share one wire identity:
        // some upstreams count by session ID alone, even across API keys.
        let isolated_key = !key.3.is_empty();
        let segment = self.sessions.entry(key).or_insert_with(|| Segment {
            id: if isolated_key {
                uuid::Uuid::new_v4().to_string()
            } else if !initial_id.trim().is_empty()
                && http::HeaderValue::from_str(initial_id).is_ok()
            {
                initial_id.to_owned()
            } else {
                uuid::Uuid::new_v4().to_string()
            },
            steps: 0,
            limit,
            touched: now,
        });
        if segment.limit != limit
            || now.duration_since(segment.touched) >= IDLE_TTL
            || segment.steps >= limit
        {
            segment.id = uuid::Uuid::new_v4().to_string();
            segment.steps = 0;
            segment.limit = limit;
        }
        segment.steps += 1;
        segment.touched = now;
        Some(segment.id.clone())
    }
}

pub(super) fn is_enabled(provider: &Provider) -> bool {
    provider
        .meta
        .as_ref()
        .and_then(|meta| meta.session_id_rotation.as_ref())
        .is_some_and(|config| config.enabled)
}

pub(super) fn is_session_turn_limit_error(error: &ProxyError) -> bool {
    let ProxyError::UpstreamError {
        status: 400, body, ..
    } = error
    else {
        return false;
    };
    body.as_deref()
        .and_then(|body| serde_json::from_str::<Value>(body).ok())
        .and_then(|body| {
            body.pointer("/error/code")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .is_some_and(|code| code == "session_turn_limit_exceeded")
}

fn store() -> &'static Mutex<RotationStore> {
    static STORE: OnceLock<Mutex<RotationStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(RotationStore::default()))
}

/// Use actual client identity only. A generated per-request UUID cannot group
/// conversations, and hashing content would merge independent identical chats.
pub(super) fn client_identity(
    session_id: &str,
    client_provided: bool,
    headers: &http::HeaderMap,
    body: &Value,
) -> Option<String> {
    if client_provided {
        return Some(session_id.to_owned());
    }
    SESSION_HEADERS
        .iter()
        .find_map(|name| {
            headers
                .get(*name)?
                .to_str()
                .ok()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            ["session_id", "sessionId"].iter().find_map(|name| {
                body.get(*name)?
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
        })
}

/// Only model generation endpoints consume a step. Auxiliary POST requests
/// (search, compaction, token counting, etc.) do not invoke the model here.
pub(super) fn counts_as_model_call(method: &http::Method, endpoint: &str) -> bool {
    let path = endpoint
        .split('?')
        .next()
        .unwrap_or(endpoint)
        .trim_end_matches('/');
    *method == http::Method::POST
        && [
            "/messages",
            "/responses",
            "/chat/completions",
            "/completions",
            ":generateContent",
            ":streamGenerateContent",
        ]
        .iter()
        .any(|suffix| path.ends_with(suffix))
}

impl RequestForwarder {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn rotate_upstream_session_replica(
        &self,
        app_type: &AppType,
        provider: &Provider,
        client_identity: Option<&str>,
        api_key_scope: Option<&str>,
        rotation_steps: &mut SessionRotationSteps,
        headers: &mut http::HeaderMap,
        body: &mut Value,
        replica_index: usize,
    ) {
        let Some(client_identity) = client_identity else {
            return;
        };
        let limit = provider
            .meta
            .as_ref()
            .and_then(|meta| meta.session_id_rotation.as_ref())
            .filter(|config| config.enabled)
            .map(|config| config.max_calls.get());
        let key = (
            app_type.as_str().to_string(),
            provider.id.clone(),
            client_identity.to_owned(),
            api_key_scope.unwrap_or_default().to_owned(),
        );
        // Without a pool, keep the existing wire ID in the first segment
        // (Codex's local ID has an app prefix). Pool scopes start independently.
        // Later requests may omit the header, so the store owns the wire ID.
        // Match extraction precedence: Agy's cascade is authoritative even if
        // a gateway also supplies a shared session header for different chats.
        let initial_id = matches!(app_type, AppType::Agy)
            .then(|| crate::proxy::session::agy_cascade_id(body))
            .flatten()
            .or_else(|| {
                SESSION_HEADERS
                    .iter()
                    .find_map(|name| headers.get(*name)?.to_str().ok().filter(|s| !s.is_empty()))
            })
            .unwrap_or(client_identity);
        let Some(id) = rotation_steps.get_or_reserve_replica(key, initial_id, limit, replica_index)
        else {
            return;
        };
        rewrite_identity(headers, body, &id);
        if matches!(app_type, AppType::Agy) {
            // Only the outbound copy changes. The handler already captured the
            // original cascade/step for local usage deduplication and history.
            if let Some(cascade) = body
                .get_mut("labels")
                .and_then(|labels| labels.get_mut("cascade_id"))
                .filter(|value| value.is_string())
            {
                *cascade = Value::String(id);
            }
        }
    }
}

/// Only known identity carriers are rewritten. Response cursors, tool IDs,
/// arguments/results, messages and server-issued Copilot session tokens stay intact.
fn rewrite_identity(headers: &mut http::HeaderMap, body: &mut Value, id: &str) {
    let value = http::HeaderValue::from_str(id).expect("client or generated session header");
    let previous_id = headers.get("session_id").cloned();
    for name in SESSION_HEADERS {
        if headers.contains_key(*name) {
            headers.insert(*name, value.clone());
        }
    }
    // Conversions can remove metadata and client session headers. Still send
    // the rotated identity through the established upstream session header.
    headers.insert("session_id", value.clone());
    if previous_id.is_some() && headers.get("x-client-request-id") == previous_id.as_ref() {
        headers.insert("x-client-request-id", value);
    }
    if headers.contains_key("x-codex-window-id") {
        headers.insert(
            "x-codex-window-id",
            http::HeaderValue::from_str(&format!("{id}:0")).unwrap(),
        );
    }
    if headers.contains_key("x-interaction-id") {
        if let Some(interaction) = super::super::copilot_optimizer::deterministic_interaction_id(id)
        {
            headers.insert(
                "x-interaction-id",
                http::HeaderValue::from_str(&interaction).unwrap(),
            );
        }
    }
    for name in [
        "session_id",
        "sessionId",
        "conversation_id",
        "prompt_cache_key",
    ] {
        if let Some(field) = body.get_mut(name).filter(|value| value.is_string()) {
            *field = Value::String(id.to_owned());
        }
    }
    if let Some(metadata) = body.get_mut("metadata") {
        if let Some(field) = metadata.get_mut("session_id").filter(|v| v.is_string()) {
            *field = Value::String(id.to_owned());
        }
        if let Some(field) = metadata.get_mut("user_id") {
            if let Some(user) = field.as_str() {
                if let Ok(mut encoded) = serde_json::from_str::<Value>(user) {
                    if encoded.get("session_id").is_some_and(Value::is_string) {
                        encoded["session_id"] = Value::String(id.to_owned());
                        *field = Value::String(encoded.to_string());
                    }
                } else if !user.trim_start().starts_with('{') {
                    if let Some((prefix, _)) = user.split_once("_session_") {
                        *field = Value::String(format!("{prefix}_session_{id}"));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(app: &str, provider: &str, session: &str) -> SessionKey {
        (app.into(), provider.into(), session.into(), String::new())
    }

    #[test]
    fn concurrent_replicas_split_at_the_session_limit_and_retries_reuse_each_slot() {
        let key = key("codex", "p", &uuid::Uuid::new_v4().to_string());
        let mut batch = SessionRotationSteps::default();
        let ids: Vec<_> = (0..6)
            .map(|index| {
                batch
                    .get_or_reserve_replica(key.clone(), "original", Some(2), index)
                    .unwrap()
            })
            .collect();
        assert_eq!(ids[0], ids[1]);
        assert_eq!(ids[2], ids[3]);
        assert_eq!(ids[4], ids[5]);
        assert_ne!(ids[0], ids[2]);
        assert_ne!(ids[2], ids[4]);
        let mut later = SessionRotationSteps::default();
        let next = later
            .get_or_reserve(key.clone(), "original", Some(2))
            .unwrap();
        assert_ne!(next, ids[4]);
        for (index, expected) in ids.iter().enumerate() {
            assert_eq!(
                batch
                    .get_or_reserve_replica(key.clone(), "original", Some(2), index)
                    .as_ref(),
                Some(expected)
            );
        }
        assert_eq!(store().lock().unwrap().sessions[&key].steps, 1);
    }

    #[test]
    fn threshold_one_and_provider_session_app_isolation() {
        let mut store = RotationStore::default();
        let a = key("claude", "a", "session-1");
        assert_eq!(
            store.reserve(a.clone(), "original", Some(2)).as_deref(),
            Some("original")
        );
        assert_eq!(
            store.reserve(a.clone(), "original", Some(2)).as_deref(),
            Some("original")
        );
        for other in [
            key("claude", "b", "session-1"),
            key("claude", "a", "session-2"),
            key("codex", "a", "session-1"),
        ] {
            assert_eq!(
                store.reserve(other, "original", Some(2)).as_deref(),
                Some("original")
            );
        }
        let next = store.reserve(a.clone(), "original", Some(2)).unwrap();
        assert_ne!(next, "original");
        assert_eq!(
            store.reserve(a.clone(), "original", Some(2)).as_deref(),
            Some(next.as_str())
        );
        assert_ne!(store.reserve(a.clone(), "original", Some(2)).unwrap(), next);

        let one = key("claude", "one", "session");
        let ids: Vec<_> = (0..3)
            .map(|_| store.reserve(one.clone(), "original", Some(1)).unwrap())
            .collect();
        assert_eq!(
            ids.iter().collect::<std::collections::HashSet<_>>().len(),
            3
        );
    }

    #[test]
    fn disabled_requests_do_not_rotate_and_reset_the_observed_session() {
        let mut store = RotationStore::default();
        let key = key("claude", "provider", "session");
        for _ in 0..3 {
            assert!(store.reserve(key.clone(), "original", None).is_none());
        }
        assert_eq!(
            store.reserve(key.clone(), "original", Some(1)).as_deref(),
            Some("original")
        );
        assert_ne!(
            store.reserve(key.clone(), "original", Some(1)).unwrap(),
            "original"
        );
        assert!(store.reserve(key.clone(), "original", None).is_none());
        assert_eq!(
            store.reserve(key, "original", Some(1)).as_deref(),
            Some("original")
        );
    }

    #[test]
    fn key_scopes_start_with_independent_ids_and_resume_their_own_segments() {
        let mut store = RotationStore::default();
        let mut primary = key("codex", "provider", "session");
        primary.3 = "api-key:primary".into();
        let mut secondary = primary.clone();
        secondary.3 = "api-key:secondary".into();
        let a = store
            .reserve(primary.clone(), "client-session", Some(2))
            .unwrap();
        let b = store
            .reserve(secondary.clone(), "client-session", Some(2))
            .unwrap();
        assert_ne!(a, "client-session");
        assert_ne!(b, "client-session");
        assert_ne!(a, b);
        assert_eq!(
            store
                .reserve(primary.clone(), "client-session", Some(2))
                .unwrap(),
            a
        );
        assert_eq!(
            store
                .reserve(secondary.clone(), "client-session", Some(2))
                .unwrap(),
            b
        );
        assert_ne!(
            store.reserve(primary, "client-session", Some(2)).unwrap(),
            a
        );
        assert!(store.reserve(secondary, "client-session", None).is_none());
    }

    #[test]
    fn concurrent_reservations_never_exceed_the_threshold() {
        let store = Arc::new(Mutex::new(RotationStore::default()));
        let barrier = Arc::new(std::sync::Barrier::new(64));
        let threads: Vec<_> = (0..64)
            .map(|_| {
                let store = store.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    store
                        .lock()
                        .unwrap()
                        .reserve(key("claude", "provider", "session"), "original", Some(4))
                        .unwrap()
                })
            })
            .collect();
        let mut counts = HashMap::new();
        for thread in threads {
            *counts.entry(thread.join().unwrap()).or_insert(0) += 1;
        }
        assert_eq!(counts.len(), 16);
        assert!(counts.values().all(|count| *count == 4));
    }

    #[test]
    fn rewrite_preserves_account_metadata_and_tool_chain() {
        let original = json!({
            "metadata": {"session_id": "original", "user_id": "{\"session_id\":\"original\",\"account_id\":\"test-account\"}"},
            "prompt_cache_key": "original", "previous_response_id": "resp_original",
            "input": [{"type": "function_call_output", "call_id": "call_original", "output": "session_id=original"}],
            "tools": [{"name": "original"}]
        });
        let mut body = original.clone();
        let mut headers = http::HeaderMap::new();
        headers.insert("session_id", http::HeaderValue::from_static("original"));
        headers.insert(
            "x-client-request-id",
            http::HeaderValue::from_static("original"),
        );
        headers.insert(
            "x-codex-window-id",
            http::HeaderValue::from_static("original:0"),
        );
        headers.insert(
            "copilot-session-token",
            http::HeaderValue::from_static("issued-token"),
        );
        rewrite_identity(&mut headers, &mut body, "next");
        assert_eq!(headers["session_id"], "next");
        assert_eq!(headers["x-client-request-id"], "next");
        assert_eq!(headers["x-codex-window-id"], "next:0");
        assert_eq!(headers["copilot-session-token"], "issued-token");
        let user: Value =
            serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(
            user,
            json!({"session_id": "next", "account_id": "test-account"})
        );
        assert_eq!(body["metadata"]["session_id"], "next");
        assert_eq!(body["prompt_cache_key"], "next");
        for field in ["input", "tools", "previous_response_id"] {
            assert_eq!(body[field], original[field]);
        }
        body["metadata"]["user_id"] = json!("user_test_session_original");
        rewrite_identity(&mut headers, &mut body, "last");
        assert_eq!(body["metadata"]["user_id"], "user_test_session_last");
    }

    #[test]
    fn generated_request_ids_do_not_merge_conversations_by_content() {
        assert!(client_identity(
            "generated",
            false,
            &http::HeaderMap::new(),
            &json!({"messages": [{"role": "user", "content": "same text"}]})
        )
        .is_none());
    }

    #[test]
    fn internal_retries_reuse_one_step_but_new_requests_count_again() {
        let key = key("codex", "provider", &uuid::Uuid::new_v4().to_string());
        let mut step = SessionRotationSteps::default();
        for _ in 0..10 {
            assert_eq!(
                step.get_or_reserve(key.clone(), "original", Some(1))
                    .as_deref(),
                Some("original")
            );
        }
        // Failure or cancellation drops this request without refunding its step.
        drop(step);
        let mut next_step = SessionRotationSteps::default();
        let next = next_step
            .get_or_reserve(key.clone(), "original", Some(1))
            .unwrap();
        assert_ne!(next, "original");
        assert_eq!(
            next_step
                .get_or_reserve(key, "original", Some(1))
                .as_deref(),
            Some(next.as_str())
        );
    }

    #[test]
    fn a_request_counts_once_for_each_attempted_provider() {
        let session = uuid::Uuid::new_v4().to_string();
        let a = key("codex", "a", &session);
        let b = key("codex", "b", &session);
        let mut step = SessionRotationSteps::default();
        for provider in [a.clone(), b.clone(), a.clone(), b.clone()] {
            assert_eq!(
                step.get_or_reserve(provider, "original", Some(2))
                    .as_deref(),
                Some("original")
            );
        }
        let mut next_step = SessionRotationSteps::default();
        for provider in [a.clone(), b.clone()] {
            assert_eq!(
                next_step
                    .get_or_reserve(provider, "original", Some(2))
                    .as_deref(),
                Some("original")
            );
        }
        let mut third_step = SessionRotationSteps::default();
        let next_a = third_step.get_or_reserve(a, "original", Some(2)).unwrap();
        let next_b = third_step.get_or_reserve(b, "original", Some(2)).unwrap();
        assert_ne!(next_a, "original");
        assert_ne!(next_b, "original");
        assert_ne!(next_a, next_b);
    }

    #[test]
    fn late_retry_keeps_its_id_after_another_request_rotates_the_session() {
        let key = key("codex", "provider", &uuid::Uuid::new_v4().to_string());
        let mut first_step = SessionRotationSteps::default();
        let first = first_step
            .get_or_reserve(key.clone(), "original", Some(1))
            .unwrap();
        let mut next_step = SessionRotationSteps::default();
        let next = next_step
            .get_or_reserve(key.clone(), "original", Some(1))
            .unwrap();
        assert_ne!(first, next);
        assert_eq!(
            first_step
                .get_or_reserve(key.clone(), "original", Some(1))
                .unwrap(),
            first
        );
        assert_eq!(
            next_step.get_or_reserve(key, "original", Some(1)).unwrap(),
            next
        );
    }

    #[test]
    fn changed_limit_and_maximum_threshold_start_safe_segments() {
        let mut store = RotationStore::default();
        let key = key("codex", "provider", "session");
        let first = store.reserve(key.clone(), "original", Some(2)).unwrap();
        let changed = store
            .reserve(key.clone(), "original", Some(u32::MAX))
            .unwrap();
        assert_ne!(first, changed);
        store.sessions.get_mut(&key).unwrap().steps = u32::MAX - 1;
        assert_eq!(
            store
                .reserve(key.clone(), "original", Some(u32::MAX))
                .unwrap(),
            changed
        );
        assert_ne!(
            store.reserve(key, "original", Some(u32::MAX)).unwrap(),
            changed
        );
    }

    #[test]
    fn discovery_and_token_counting_do_not_consume_model_steps() {
        for endpoint in [
            "/v1/messages/count_tokens",
            "/v1/messages/count_tokens/?x=1",
            "/v1/models/model:countTokens?key=test",
        ] {
            assert!(!counts_as_model_call(&http::Method::POST, endpoint));
        }
        assert!(!counts_as_model_call(&http::Method::GET, "/v1/models"));
        assert!(counts_as_model_call(&http::Method::POST, "/v1/responses"));
    }

    #[test]
    fn only_generation_endpoints_consume_model_steps() {
        for endpoint in [
            "/v1/messages",
            "/v1/messages/?beta=true",
            "/responses",
            "/v1/responses/?stream=true",
            "/v1/chat/completions",
            "/v1/completions/",
            "/v1beta/models/gemini-2.5-pro:generateContent?key=test",
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent/?alt=sse",
        ] {
            assert!(
                counts_as_model_call(&http::Method::POST, endpoint),
                "{endpoint}"
            );
            for method in [http::Method::GET, http::Method::PUT, http::Method::DELETE] {
                assert!(
                    !counts_as_model_call(&method, endpoint),
                    "{method} {endpoint}"
                );
            }
        }
        for endpoint in [
            "/alpha/search",
            "/alpha/search/?query=test",
            "/responses/compact",
            "/v1/responses/compact/?beta=true",
            "/v1/messages/count_tokens",
            "/v1beta/models/gemini-2.5-pro:countTokens",
            "/v1/models",
            "/v1/embeddings",
            "/v1/files",
            "/v1/batches",
            "/v1/chat/completions/extra",
            "/v1/not-responses",
        ] {
            assert!(
                !counts_as_model_call(&http::Method::POST, endpoint),
                "{endpoint}"
            );
        }
    }
}
