//! Exercise the real forwarder against a local upstream, inspecting wire headers and bodies.

use super::*;
use crate::provider::{ClaudeDesktopModelRoute, ProviderMeta, SessionIdRotation};
use std::num::NonZeroU32;

struct Seen {
    headers: HeaderMap,
    body: Value,
}

struct Upstream {
    url: String,
    requests: Arc<tokio::sync::Mutex<Vec<Seen>>>,
}

async fn upstream() -> Upstream {
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let app = axum::Router::new().fallback(move |headers: HeaderMap, body: Bytes| {
        let captured = captured.clone();
        async move {
            use axum::response::IntoResponse;
            let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
            captured.lock().await.push(Seen { headers, body });
            if streaming {
                // Multiple SSE events must still consume exactly one reservation.
                let chunks = [
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\"}}\n\n",
                    "data: [DONE]\n\n",
                ];
                let stream = futures::stream::iter(chunks.into_iter().map(|chunk| Ok::<_, std::io::Error>(Bytes::from_static(chunk.as_bytes()))));
                ([(http::header::CONTENT_TYPE, "text/event-stream")], axum::body::Body::from_stream(stream)).into_response()
            } else {
                // Two returned tools are one model call, not two extra calls.
                axum::Json(json!({"id": "r1", "object": "response", "output": [], "choices": [{"message": {"role": "assistant", "tool_calls": [
                    {"id": "call_one", "type": "function", "function": {"name": "lookup", "arguments": "{}"}},
                    {"id": "call_two", "type": "function", "function": {"name": "lookup", "arguments": "{}"}}
                ]}}]})).into_response()
            }
        }
    });
    Upstream {
        url: serve_upstream(app).await,
        requests,
    }
}

fn provider(upstream: &Upstream, app: &AppType, format: &str, limit: Option<u32>) -> Provider {
    let settings = match app {
        AppType::Codex | AppType::GrokBuild => json!({
            "auth": {"OPENAI_API_KEY": "test"},
            "config": format!("model_provider = \"custom\"\nmodel = \"test-model\"\n[model_providers.custom]\nname = \"custom\"\nbase_url = \"{}/v1\"\nwire_api = \"responses\"\n", upstream.url)
        }),
        AppType::Gemini => {
            json!({"env": {"GEMINI_API_KEY": "test", "GOOGLE_GEMINI_BASE_URL": upstream.url}})
        }
        _ => json!({"env": {"ANTHROPIC_AUTH_TOKEN": "test", "ANTHROPIC_BASE_URL": upstream.url}}),
    };
    let mut provider = Provider::with_id(
        uuid::Uuid::new_v4().to_string(),
        "Test relay".into(),
        settings,
        None,
    );
    provider.meta = Some(ProviderMeta {
        api_format: Some(format.into()),
        claude_desktop_model_routes: if matches!(app, AppType::ClaudeDesktop) {
            HashMap::from([(
                "claude-sonnet-4-6".into(),
                ClaudeDesktopModelRoute {
                    model: "test-model".into(),
                    label_override: None,
                    supports_1m: None,
                },
            )])
        } else {
            HashMap::new()
        },
        session_id_rotation: limit.map(|max_calls| SessionIdRotation {
            enabled: true,
            max_calls: NonZeroU32::new(max_calls).unwrap(),
        }),
        ..Default::default()
    });
    provider
}

fn headers(app: &AppType, session: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let name = if matches!(app, AppType::Claude | AppType::ClaudeDesktop) {
        "x-claude-code-session-id"
    } else {
        "session_id"
    };
    headers.insert(name, HeaderValue::from_str(session).unwrap());
    headers
}

async fn dispatch(
    app: &AppType,
    provider: &Provider,
    headers: HeaderMap,
    body: Value,
    endpoint: &str,
) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // A fresh forwarder for every request, as in HandlerContext::forwarder().
    let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    let session = crate::proxy::session::extract_session_id(&headers, &body, app.as_str());
    forwarder.session_id = session.session_id.clone();
    forwarder.session_client_provided = session.client_provided;
    let result = forwarder
        .forward_with_retry(
            app,
            http::Method::POST,
            endpoint,
            wire_body(body),
            headers,
            Extensions::new(),
            std::slice::from_ref(provider),
        )
        .await
        .unwrap_or_else(|error| panic!("forward failed: {}", error.error));
    result
        .response
        .bytes_with_limit(64 * 1024)
        .await
        .expect("consume complete response");
    assert_eq!(
        forwarder.session_id, session.session_id,
        "local session must stay unchanged"
    );
}

fn claude_body(session: &str, streaming: bool, tools: bool) -> Value {
    let mut body = json!({"model": "claude-sonnet-4-6", "max_tokens": 64, "stream": streaming,
        "metadata": {"session_id": session, "user_id": format!("user_test_session_{session}")},
        "messages": [{"role": "user", "content": "look up both entries"}]
    });
    if tools {
        body["tools"] = json!([{ "name": "lookup", "description": "Look up an entry", "input_schema": {"type": "object", "properties": {}} }]);
        let messages = body["messages"].as_array_mut().unwrap();
        messages.push(json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": "call_one", "name": "lookup", "input": {}},
            {"type": "tool_use", "id": "call_two", "name": "lookup", "input": {}}
        ]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_one", "content": "first result"},
            {"type": "tool_result", "tool_use_id": "call_two", "content": "second result"}
        ]}));
    }
    body
}

#[tokio::test]
async fn session_rotation_wire_ids_cover_claude_conversions_streams_and_tools() {
    let upstream = upstream().await;
    for app in [AppType::Claude, AppType::ClaudeDesktop] {
        for format in [
            "anthropic",
            "openai_chat",
            "openai_responses",
            "gemini_native",
        ] {
            let provider = provider(&upstream, &app, format, Some(2));
            let session = uuid::Uuid::new_v4().to_string();
            for (streaming, tools) in [
                (false, false),
                (true, true),
                (false, true),
                (true, true),
                (false, false),
            ] {
                dispatch(
                    &app,
                    &provider,
                    headers(&app, &session),
                    claude_body(&session, streaming, tools),
                    "/v1/messages",
                )
                .await;
            }
            let mut requests = upstream.requests.lock().await;
            assert_eq!(requests.len(), 5, "one actual send per model request");
            let ids: Vec<_> = requests
                .iter()
                .map(|request| request.headers["session_id"].to_str().unwrap().to_string())
                .collect();
            assert_eq!(
                ids[0], ids[1],
                "{format}: tool continuation and SSE must count once"
            );
            assert_ne!(ids[1], ids[2], "{format}: rotate on request N+1");
            assert_eq!(ids[2], ids[3]);
            assert_ne!(ids[3], ids[4]);
            for request in requests.iter().skip(1).take(3) {
                let sent = request.body.to_string();
                assert!(
                    sent.contains("first result") && sent.contains("second result"),
                    "tool results must reach upstream"
                );
                if format != "gemini_native" {
                    assert!(
                        sent.contains("call_one") && sent.contains("call_two"),
                        "tool links must survive"
                    );
                }
                if format == "anthropic" {
                    assert_eq!(
                        request.body["metadata"]["session_id"].as_str(),
                        request.headers["session_id"].to_str().ok()
                    );
                }
                if let Some(cache_key) =
                    request.body.get("prompt_cache_key").and_then(Value::as_str)
                {
                    assert_eq!(cache_key, request.headers["session_id"].to_str().unwrap());
                }
            }
            requests.clear();
        }
    }
}

#[tokio::test]
async fn session_rotation_wire_ids_cover_responses_protocols_and_threshold_one() {
    let upstream = upstream().await;
    for app in [AppType::Codex, AppType::GrokBuild] {
        for format in ["openai_responses", "openai_chat", "anthropic"] {
            let provider = provider(&upstream, &app, format, Some(1));
            let session = uuid::Uuid::new_v4().to_string();
            for streaming in [false, true, false] {
                let body = json!({"model": "test-model", "stream": streaming, "input": [
                    {"role": "user", "content": "look up an entry"},
                    {"type": "function_call", "call_id": "call_one", "name": "lookup", "arguments": "{}"},
                    {"type": "function_call_output", "call_id": "call_one", "output": "first result"}
                ], "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {}}}]});
                dispatch(
                    &app,
                    &provider,
                    headers(&app, &session),
                    body,
                    "/v1/responses",
                )
                .await;
            }
            let mut requests = upstream.requests.lock().await;
            assert_eq!(requests.len(), 3);
            let ids: std::collections::HashSet<_> = requests
                .iter()
                .map(|r| r.headers["session_id"].clone())
                .collect();
            assert_eq!(
                ids.len(),
                3,
                "{format}: threshold 1 rotates every subsequent send"
            );
            for request in requests.iter() {
                assert!(request.body.to_string().contains("call_one"));
                assert!(request.body.to_string().contains("first result"));
            }
            requests.clear();
        }
    }
}

#[tokio::test]
async fn session_rotation_wire_default_off_and_provider_session_isolation() {
    let upstream = upstream().await;
    let app = AppType::Claude;
    let mut enabled = provider(&upstream, &app, "anthropic", Some(1));
    let disabled = provider(&upstream, &app, "anthropic", None);
    let session = uuid::Uuid::new_v4().to_string();
    let other_session = uuid::Uuid::new_v4().to_string();
    for (provider, identity) in [
        (&enabled, &session),
        (&enabled, &session),
        (&disabled, &session),
        (&disabled, &session),
        (&enabled, &other_session),
    ] {
        dispatch(
            &app,
            provider,
            headers(&app, identity),
            claude_body(identity, false, true),
            "/v1/messages",
        )
        .await;
    }
    enabled
        .meta
        .as_mut()
        .unwrap()
        .session_id_rotation
        .as_mut()
        .unwrap()
        .enabled = false;
    dispatch(
        &app,
        &enabled,
        headers(&app, &session),
        claude_body(&session, false, false),
        "/v1/messages",
    )
    .await;
    let requests = upstream.requests.lock().await;
    assert_ne!(
        requests[0].headers["session_id"],
        requests[1].headers["session_id"]
    );
    for index in [2, 3, 5] {
        assert!(
            !requests[index].headers.contains_key("session_id"),
            "disabled feature must not inject headers"
        );
        assert_eq!(
            requests[index].headers["x-claude-code-session-id"]
                .to_str()
                .unwrap(),
            session
        );
        assert_eq!(requests[index].body["metadata"]["session_id"], session);
    }
    assert_eq!(
        requests[4].headers["session_id"].to_str().unwrap(),
        other_session
    );
}

#[tokio::test]
async fn session_rotation_wire_gemini_native_uses_stable_client_header() {
    let upstream = upstream().await;
    let app = AppType::Gemini;
    let provider = provider(&upstream, &app, "gemini_native", Some(2));
    let session = uuid::Uuid::new_v4().to_string();
    for tools in [false, true, true] {
        let mut body =
            json!({"contents": [{"role": "user", "parts": [{"text": "look up an entry"}]}]});
        if tools {
            body["contents"].as_array_mut().unwrap().extend([
                json!({"role": "model", "parts": [{"functionCall": {"name": "lookup", "args": {}}}]}),
                json!({"role": "user", "parts": [{"functionResponse": {"name": "lookup", "response": {"result": "first result"}}}]})
            ]);
        }
        dispatch(
            &app,
            &provider,
            headers(&app, &session),
            body,
            "/v1beta/models/test-model:generateContent",
        )
        .await;
    }
    let requests = upstream.requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].headers["session_id"],
        requests[1].headers["session_id"]
    );
    assert_ne!(
        requests[1].headers["session_id"],
        requests[2].headers["session_id"]
    );
    assert!(requests[2].body.to_string().contains("first result"));
}
