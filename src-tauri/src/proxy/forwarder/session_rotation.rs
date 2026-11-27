//! Provider-scoped upstream identity rotation. Never mutate the client session or replay stores.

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

type SessionKey = (String, String, String);

struct Segment {
    id: String,
    calls: u32,
    limit: u32,
    touched: Instant,
}

#[derive(Default)]
struct RotationStore {
    sessions: HashMap<SessionKey, Segment>,
}

impl RotationStore {
    /// Reserve one outbound attempt atomically, before either transport starts.
    /// The first N attempts share an ID; attempt N+1 starts the next segment.
    fn reserve(&mut self, key: SessionKey, initial_id: &str, limit: Option<u32>) -> Option<String> {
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
        let segment = self.sessions.entry(key).or_insert_with(|| Segment {
            id: if !initial_id.trim().is_empty() && http::HeaderValue::from_str(initial_id).is_ok()
            {
                initial_id.to_owned()
            } else {
                uuid::Uuid::new_v4().to_string()
            },
            calls: 0,
            limit,
            touched: now,
        });
        if segment.limit != limit
            || now.duration_since(segment.touched) >= IDLE_TTL
            || segment.calls >= limit
        {
            segment.id = uuid::Uuid::new_v4().to_string();
            segment.calls = 0;
            segment.limit = limit;
        }
        segment.calls += 1;
        segment.touched = now;
        Some(segment.id.clone())
    }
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

/// Token counting and model discovery do not invoke the model.
pub(super) fn counts_as_model_call(method: &http::Method, endpoint: &str) -> bool {
    let path = endpoint
        .split('?')
        .next()
        .unwrap_or(endpoint)
        .trim_end_matches('/');
    *method == http::Method::POST
        && !path.ends_with(":countTokens")
        && !path.ends_with("/count_tokens")
}

impl RequestForwarder {
    pub(super) fn rotate_upstream_session(
        &self,
        app_type: &AppType,
        provider: &Provider,
        client_identity: Option<&str>,
        headers: &mut http::HeaderMap,
        body: &mut Value,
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
        );
        // Keep the existing wire ID in the first segment (Codex's local ID has
        // an app prefix). Later requests may omit it, so the store owns the ID.
        let initial_id = SESSION_HEADERS
            .iter()
            .find_map(|name| headers.get(*name)?.to_str().ok().filter(|s| !s.is_empty()))
            .unwrap_or(client_identity);
        let id = store()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .reserve(key, initial_id, limit);
        if let Some(id) = id {
            rewrite_identity(headers, body, &id);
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
        (app.into(), provider.into(), session.into())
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
}
