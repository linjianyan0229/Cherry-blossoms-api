//! Exercise the real forwarder against a local upstream, inspecting wire headers and bodies.

use super::*;
use crate::provider::{
    ClaudeDesktopModelRoute, ProviderMeta, RequestConcurrency, SessionIdRotation,
};
use std::collections::HashMap;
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
                // Multiple SSE events still belong to one model step.
                let chunks = [
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\"}}\n\n",
                    "data: [DONE]\n\n",
                ];
                let stream = futures::stream::iter(chunks.into_iter().map(|chunk| Ok::<_, std::io::Error>(Bytes::from_static(chunk.as_bytes()))));
                ([(http::header::CONTENT_TYPE, "text/event-stream")], axum::body::Body::from_stream(stream)).into_response()
            } else {
                // Two returned tools still belong to one model step.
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
        AppType::Gemini | AppType::Agy => {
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
async fn session_rotation_agy_labels_preserve_local_usage_and_other_fields() {
    let upstream = upstream().await;
    let app = AppType::Agy;
    let endpoint = "/v1beta/models/test-model:generateContent";
    for limit in [None, Some(2)] {
        let provider = provider(&upstream, &app, "gemini_native", limit);
        let session = uuid::Uuid::new_v4().to_string();
        for step in [0, 3, 6] {
            let body = json!({
                "labels": {"cascade_id": session, "last_step_index": step, "custom": "kept"},
                "contents": [{"role": "user", "parts": [{"text": "hello"}]}]
            });
            // Match handle_agy's ordering: capture the local usage key before forwarding.
            let usage_id = crate::proxy::providers::agy::session_usage_id(endpoint, &body);
            let mut incoming = HeaderMap::new();
            incoming.insert(
                "session_id",
                HeaderValue::from_static("shared-gateway-session"),
            );
            dispatch(&app, &provider, incoming, body.clone(), endpoint).await;
            assert_eq!(usage_id, Some(format!("agy:{session}:{}", step + 1)));
            assert_eq!(body["labels"]["cascade_id"], session);
        }
        let mut requests = upstream.requests.lock().await;
        assert_eq!(requests.len(), 3);
        for (request, step) in requests.iter().zip([0, 3, 6]) {
            assert_eq!(request.body["labels"]["last_step_index"], step);
            assert_eq!(request.body["labels"]["custom"], "kept");
            assert_eq!(request.body["contents"][0]["parts"][0]["text"], "hello");
            if limit.is_some() {
                assert_eq!(
                    request.body["labels"]["cascade_id"].as_str(),
                    request.headers["session_id"].to_str().ok()
                );
            } else {
                assert_eq!(request.headers["session_id"], "shared-gateway-session");
                assert_eq!(request.body["labels"]["cascade_id"], session);
            }
        }
        if limit.is_some() {
            assert_eq!(requests[0].body["labels"]["cascade_id"], session);
            assert_eq!(requests[1].body["labels"]["cascade_id"], session);
            assert_ne!(requests[2].body["labels"]["cascade_id"], session);
        }
        requests.clear();
    }
}

#[tokio::test]
async fn session_rotation_agy_key_pool_binds_cascades_and_rotates_each_key_independently() {
    let upstream = upstream().await;
    let app = AppType::Agy;
    let mut provider = provider(&upstream, &app, "gemini_native", Some(2));
    provider.meta.as_mut().unwrap().api_key_pool = Some(
        serde_json::from_value(json!({
            "enabled": true, "strategy": "session", "primarySteps": 1,
            "keys": [{"id": "secondary", "name": "Second", "apiKey": "second", "steps": 1}]
        }))
        .unwrap(),
    );
    let sessions = [
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    ];
    for step in [0, 3, 6] {
        for session in &sessions {
            dispatch(
                &app,
                &provider,
                HeaderMap::new(),
                json!({
                    "labels": {"cascade_id": session, "last_step_index": step},
                    "contents": [{"role": "user", "parts": [{"text": "hello"}]}]
                }),
                "/v1beta/models/test-model:generateContent",
            )
            .await;
        }
    }
    let requests = upstream.requests.lock().await;
    assert_eq!(requests.len(), 6);
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(
            request.headers["x-goog-api-key"],
            if index % 2 == 0 { "test" } else { "second" }
        );
        assert_eq!(
            request.body["labels"]["cascade_id"].as_str(),
            request.headers["session_id"].to_str().ok()
        );
        assert_ne!(request.body["labels"]["cascade_id"], sessions[index % 2]);
    }
    assert_ne!(
        requests[0].headers["session_id"],
        requests[1].headers["session_id"]
    );
    for index in 0..2 {
        assert_eq!(
            requests[index].headers["session_id"],
            requests[index + 2].headers["session_id"]
        );
        assert_ne!(
            requests[index].headers["session_id"],
            requests[index + 4].headers["session_id"]
        );
    }
}

#[tokio::test]
async fn session_turn_limit_retries_once_with_a_fresh_id_under_concurrency() {
    use axum::response::IntoResponse;

    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let session = uuid::Uuid::new_v4().to_string();
    let limited_session = session.clone();
    let app = axum::Router::new().fallback(move |headers: HeaderMap, bytes: Bytes| {
        let captured = captured.clone();
        let limited_session = limited_session.clone();
        async move {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let session_id = headers
                .get("session_id")
                .or_else(|| headers.get("session-id"))
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            captured.lock().await.push(Seen { headers, body });

            if session_id == limited_session {
                (
                    http::StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error": {
                        "code": "session_turn_limit_exceeded",
                        "message": "Current session has reached its 100-turn limit"
                    }})),
                )
                    .into_response()
            } else {
                axum::Json(json!({
                    "id": "resp_fresh_session",
                    "object": "response",
                    "status": "completed",
                    "output": []
                }))
                .into_response()
            }
        }
    });
    let upstream = Upstream {
        url: serve_upstream(app).await,
        requests,
    };
    let app = AppType::Codex;
    let mut provider = provider(&upstream, &app, "openai_responses", Some(10));
    provider.meta.as_mut().unwrap().request_concurrency = Some(RequestConcurrency {
        enabled: true,
        count: 10,
    });

    dispatch(
        &app,
        &provider,
        headers(&app, &session),
        json!({"model": "test-model", "input": [{"role": "user", "content": "hello"}]}),
        "/v1/responses",
    )
    .await;

    let requests = upstream.requests.lock().await;
    assert_eq!(
        requests.len(),
        20,
        "one rejected fanout and one retry fanout"
    );
    let mut counts = HashMap::new();
    for request in requests.iter() {
        let session_id = request
            .headers
            .get("session_id")
            .or_else(|| request.headers.get("session-id"))
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        *counts.entry(session_id).or_insert(0usize) += 1;
    }
    assert_eq!(counts.len(), 2);
    assert_eq!(counts.get(&session), Some(&10));
    let fresh_id = counts.keys().find(|id| **id != session).unwrap();
    assert_eq!(counts.get(fresh_id), Some(&10));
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
                "{format}: each request, including tool continuation and SSE, is one step"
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
async fn session_rotation_wire_failures_and_tool_replies_each_count_one_step() {
    use axum::response::IntoResponse;
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let app = axum::Router::new().fallback(move |headers: HeaderMap, bytes: Bytes| {
        let captured = captured.clone();
        async move {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let case = body["input"][0]["content"].as_str().unwrap().to_owned();
            captured.lock().await.push(Seen { headers, body });
            match case.as_str() {
                "http-rejection" => (http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": {"message": "invalid request"}}))).into_response(),
                "json-rejection" => axum::Json(json!({"error": {"message": "rejected before generation"}})).into_response(),
                "created-only" => ([(http::header::CONTENT_TYPE, "text/event-stream")], "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\ndata: [DONE]\n\n").into_response(),
                "stream-rejection" => ([(http::header::CONTENT_TYPE, "text/event-stream")], "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"message\":\"rejected\"}}}\n\n").into_response(),
                "tools" => axum::Json(json!({"object": "response", "status": "completed", "output": [
                    {"type": "function_call", "call_id": "one", "name": "lookup", "arguments": "{}"},
                    {"type": "function_call", "call_id": "two", "name": "lookup", "arguments": "{}"}
                ]})).into_response(),
                "output-then-failure" => ([(http::header::CONTENT_TYPE, "text/event-stream")], "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial reply\"}\n\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\"}}\n\n").into_response(),
                _ => axum::Json(json!({"object": "response", "status": "completed", "output": []})).into_response(),
            }
        }
    });
    let upstream = Upstream {
        url: serve_upstream(app).await,
        requests,
    };
    let app = AppType::Codex;
    let provider = provider(&upstream, &app, "openai_responses", Some(2));
    let session = uuid::Uuid::new_v4().to_string();
    let _ = rustls::crypto::ring::default_provider().install_default();
    for (case, streaming) in [
        ("http-rejection", false),
        ("json-rejection", false),
        ("created-only", true),
        ("stream-rejection", true),
        ("tools", false),
        ("output-then-failure", true),
        ("completed", false),
    ] {
        let headers = headers(&app, &session);
        let body = json!({"model": "test-model", "stream": streaming, "input": [{"role": "user", "content": case}]});
        let identity = crate::proxy::session::extract_session_id(&headers, &body, app.as_str());
        let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
        forwarder.session_id = identity.session_id;
        forwarder.session_client_provided = identity.client_provided;
        let result = forwarder
            .forward_with_retry(
                &app,
                http::Method::POST,
                "/v1/responses",
                wire_body(body),
                headers,
                Extensions::new(),
                std::slice::from_ref(&provider),
            )
            .await;
        if case == "http-rejection" {
            assert!(result.is_err());
        }
        if let Ok(result) = result {
            result
                .response
                .bytes_with_limit(64 * 1024)
                .await
                .expect("read test response");
        } else {
            assert!(matches!(
                case,
                "http-rejection" | "json-rejection" | "stream-rejection"
            ));
        }
    }
    let requests = upstream.requests.lock().await;
    assert_eq!(requests.len(), 7);
    let ids: Vec<_> = requests
        .iter()
        .map(|request| request.headers["session_id"].clone())
        .collect();
    assert_eq!(
        ids[0], ids[1],
        "HTTP and semantic failures each consume one step"
    );
    assert_ne!(ids[1], ids[2], "rotate after two failed steps");
    assert_eq!(ids[2], ids[3], "empty and rejected streams still count");
    assert_ne!(ids[3], ids[4]);
    assert_eq!(
        ids[4], ids[5],
        "multiple tools and partial output each count once"
    );
    assert_ne!(ids[5], ids[6]);
}

#[tokio::test]
async fn session_rotation_wire_rectifier_retry_reuses_the_same_step_and_id() {
    use axum::response::IntoResponse;
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let app = axum::Router::new().fallback(move |headers: HeaderMap, bytes: Bytes| {
        let captured = captured.clone();
        async move {
            let body = serde_json::from_slice(&bytes).unwrap();
            let mut requests = captured.lock().await;
            requests.push(Seen { headers, body });
            if requests.len() == 1 {
                (
                    http::StatusCode::BAD_REQUEST,
                    axum::Json(json!({
                        "error": {"message": "This model does not support image input"}
                    })),
                )
                    .into_response()
            } else {
                axum::Json(json!({
                    "type": "message", "role": "assistant",
                    "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"
                }))
                .into_response()
            }
        }
    });
    let upstream = Upstream {
        url: serve_upstream(app).await,
        requests,
    };
    let app = AppType::Claude;
    let provider = provider(&upstream, &app, "anthropic", Some(1));
    let session = uuid::Uuid::new_v4().to_string();
    dispatch(
        &app,
        &provider,
        headers(&app, &session),
        body_with_image("test-model"),
        "/v1/messages",
    )
    .await;
    dispatch(
        &app,
        &provider,
        headers(&app, &session),
        claude_body(&session, false, false),
        "/v1/messages",
    )
    .await;
    let requests = upstream.requests.lock().await;
    assert_eq!(requests.len(), 3, "first client request retries once");
    assert_eq!(
        requests[0].headers["session_id"], requests[1].headers["session_id"],
        "internal retry must keep its original step ID"
    );
    assert_ne!(
        requests[1].headers["session_id"], requests[2].headers["session_id"],
        "next model step rotates at threshold one"
    );
    assert!(super::super::super::media_sanitizer::contains_image_blocks(
        &requests[0].body
    ));
    assert!(!super::super::super::media_sanitizer::contains_image_blocks(&requests[1].body));
}

#[tokio::test]
async fn session_rotation_wire_canceled_request_still_consumes_a_step() {
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let received = Arc::new(tokio::sync::Notify::new());
    let captured = requests.clone();
    let signal = received.clone();
    let app = axum::Router::new().fallback(move |headers: HeaderMap, bytes: Bytes| {
        let captured = captured.clone();
        let signal = signal.clone();
        async move {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let cancel = body["input"][0]["content"] == "cancel";
            captured.lock().await.push(Seen { headers, body });
            if cancel {
                signal.notify_one();
                std::future::pending::<()>().await;
            }
            axum::Json(json!({"object": "response", "status": "completed", "output": []}))
        }
    });
    let upstream = Upstream {
        url: serve_upstream(app).await,
        requests,
    };
    let app = AppType::Codex;
    let provider = provider(&upstream, &app, "openai_responses", Some(2));
    let session = uuid::Uuid::new_v4().to_string();
    let pending =
        tokio::spawn({
            let provider = provider.clone();
            let session = session.clone();
            async move {
                dispatch(&AppType::Codex, &provider, headers(&AppType::Codex, &session),
                json!({"model": "test-model", "input": [{"role": "user", "content": "cancel"}]}),
                "/v1/responses").await;
            }
        });
    tokio::time::timeout(Duration::from_secs(5), received.notified())
        .await
        .expect("first step reached upstream");
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    for _ in 0..2 {
        dispatch(
            &app,
            &provider,
            headers(&app, &session),
            json!({"model": "test-model", "input": [{"role": "user", "content": "continue"}]}),
            "/v1/responses",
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
        requests[1].headers["session_id"], requests[2].headers["session_id"],
        "canceled step must not be refunded"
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

#[tokio::test]
async fn session_rotation_wire_codex_stack_rotates_session_aliases_and_preserves_request_ids() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let upstream = upstream().await;
    let app = AppType::Codex;
    let aliases = [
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
    for format in ["openai_responses", "openai_chat"] {
        for request_id_matches_session in [true, false] {
            let provider = provider(&upstream, &app, format, Some(2));
            let session = uuid::Uuid::new_v4().to_string();
            let mut client_request_ids = Vec::new();
            for step in 0..3 {
                let mut incoming = HeaderMap::new();
                for name in aliases {
                    incoming.insert(name, HeaderValue::from_str(&session).unwrap());
                }
                let request_id = if request_id_matches_session {
                    session.clone()
                } else {
                    format!("request-{step}-{}", uuid::Uuid::new_v4())
                };
                incoming.insert(
                    "x-client-request-id",
                    HeaderValue::from_str(&request_id).unwrap(),
                );
                client_request_ids.push(request_id);
                incoming.insert(
                    "x-codex-window-id",
                    HeaderValue::from_str(&format!("{session}:0")).unwrap(),
                );
                incoming.insert("originator", HeaderValue::from_static("codex_cli_rs"));
                incoming.insert("chatgpt-account-id", HeaderValue::from_static("account-id"));
                let request = json!({
                    "model": "test-model",
                    "input": [{"role": "user", "content": "continue"}]
                });
                let identity =
                    crate::proxy::session::extract_session_id(&incoming, &request, app.as_str());
                let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
                forwarder.session_id = identity.session_id.clone();
                forwarder.session_client_provided = identity.client_provided;
                forwarder.stack_request = true;
                let result = forwarder
                    .forward_with_retry(
                        &app,
                        http::Method::POST,
                        "/v1/responses",
                        wire_body(request),
                        incoming,
                        Extensions::new(),
                        std::slice::from_ref(&provider),
                    )
                    .await
                    .unwrap_or_else(|error| panic!("forward failed: {}", error.error));
                result
                    .response
                    .bytes_with_limit(64 * 1024)
                    .await
                    .expect("consume complete response");
                assert_eq!(forwarder.session_id, identity.session_id);
            }

            let mut requests = upstream.requests.lock().await;
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[0].headers["session_id"], session);
            assert_eq!(
                requests[0].headers["session_id"], requests[1].headers["session_id"],
                "{format}: requests within the threshold share one identity"
            );
            assert_ne!(
                requests[1].headers["session_id"], requests[2].headers["session_id"],
                "{format}: stack request rotates after the second model step"
            );
            for (step, request) in requests.iter().enumerate() {
                let wire_session = request.headers["session_id"].to_str().unwrap();
                for name in aliases {
                    assert_eq!(
                        request.headers[name], wire_session,
                        "{format}: {name} must follow the same upstream identity"
                    );
                }
                assert_eq!(
                    request.headers["x-codex-window-id"],
                    format!("{wire_session}:0")
                );
                assert_eq!(
                    request.headers["x-client-request-id"].to_str().unwrap(),
                    if request_id_matches_session {
                        wire_session
                    } else {
                        client_request_ids[step].as_str()
                    },
                    "{format}: independent request IDs must retain their client values"
                );
                assert_eq!(request.headers["originator"], "codex_cli_rs");
                assert!(!request.headers.contains_key("chatgpt-account-id"));
            }
            requests.clear();
        }
    }
}
