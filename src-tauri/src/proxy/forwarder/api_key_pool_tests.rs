use super::*;
use crate::provider::{ApiKeyPool, ProviderMeta, SessionIdRotation};
use axum::response::IntoResponse;
use std::num::NonZeroU32;

struct Seen {
    headers: HeaderMap,
    body: Value,
    uri: String,
}

struct Upstream {
    url: String,
    requests: Arc<tokio::sync::Mutex<Vec<Seen>>>,
}

async fn upstream() -> Upstream {
    upstream_with_status(|_, _| http::StatusCode::OK).await
}

async fn upstream_with_status(status: fn(&Seen, usize) -> http::StatusCode) -> Upstream {
    upstream_with_error(status, json!({"error": {"message": "rejected"}}), None).await
}

async fn upstream_with_error(
    status: fn(&Seen, usize) -> http::StatusCode,
    error: Value,
    retry_after: Option<&'static str>,
) -> Upstream {
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let captured = captured.clone();
        let error = error.clone();
        async move {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
            let seen = Seen {
                headers: parts.headers,
                body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                uri: parts.uri.to_string(),
            };
            let code = {
                let mut rows = captured.lock().await;
                let code = status(&seen, rows.len());
                rows.push(seen);
                code
            };
            if !code.is_success() {
                let mut response = (code, axum::Json(error)).into_response();
                if let Some(value) = retry_after {
                    response
                        .headers_mut()
                        .insert(http::header::RETRY_AFTER, HeaderValue::from_static(value));
                }
                return response;
            }
            axum::Json(json!({
                "id": "resp_test", "object": "response", "status": "completed", "output": [],
                "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                "type": "message", "role": "assistant",
                "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"
            }))
            .into_response()
        }
    });
    Upstream {
        url: serve_upstream(app).await,
        requests,
    }
}

fn pool(strategy: &str) -> ApiKeyPool {
    serde_json::from_value(json!({
        "enabled": true, "strategy": strategy, "primarySteps": 1,
        "keys": [{"id": "secondary", "name": "Second key", "apiKey": "secondary-key", "steps": 2}]
    }))
    .unwrap()
}

fn provider(url: &str, app: &AppType, format: &str, strategy: &str) -> Provider {
    let settings = match app {
        AppType::Codex => json!({
            "auth": {"OPENAI_API_KEY": "primary-key"},
            "config": format!("model_provider = \"custom\"\nmodel = \"test-model\"\n[model_providers.custom]\nname = \"custom\"\nbase_url = \"{url}/v1\"\nwire_api = \"responses\"\n")
        }),
        AppType::Gemini | AppType::Agy => json!({
            "env": {"GEMINI_API_KEY": "primary-key", "GOOGLE_GEMINI_BASE_URL": url}
        }),
        _ => json!({
            "env": {"ANTHROPIC_AUTH_TOKEN": "primary-key", "ANTHROPIC_BASE_URL": url}
        }),
    };
    let mut provider = Provider::with_id(
        uuid::Uuid::new_v4().to_string(),
        "Key pool test relay".into(),
        settings,
        None,
    );
    provider.meta = Some(ProviderMeta {
        api_format: Some(format.into()),
        api_key_pool: Some(pool(strategy)),
        ..Default::default()
    });
    provider
}

fn request_headers(session: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Some(session) = session {
        headers.insert("session_id", HeaderValue::from_str(session).unwrap());
    }
    headers
}

fn body(app: &AppType, text: &str) -> Value {
    match app {
        AppType::Claude => json!({
            "model": "test-model", "messages": [{"role": "user", "content": text}], "max_tokens": 128
        }),
        AppType::Gemini => json!({
            "model": "test-model", "contents": [{"role": "user", "parts": [{"text": text}]}]
        }),
        _ => json!({"model": "test-model", "input": [{"role": "user", "content": text}]}),
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    app: &AppType,
    provider: &Provider,
    session: Option<&str>,
    method: http::Method,
    endpoint: &str,
    body: Value,
    stack: bool,
) -> Result<(), ProxyError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let headers = request_headers(session);
    let identity = crate::proxy::session::extract_session_id(&headers, &body, app.as_str());
    let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    forwarder.session_id = identity.session_id;
    forwarder.session_client_provided = identity.client_provided;
    forwarder.stack_request = stack;
    let result = forwarder
        .forward_with_retry(
            app,
            method,
            endpoint,
            wire_body(body),
            headers,
            Extensions::new(),
            std::slice::from_ref(provider),
        )
        .await
        .map_err(|error| error.error)?;
    result.response.bytes_with_limit(64 * 1024).await.unwrap();
    Ok(())
}

fn outbound_key(request: &Seen, header: &str) -> String {
    request.headers[header]
        .to_str()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap_or_else(|| request.headers[header].to_str().unwrap())
        .to_owned()
}

#[tokio::test]
async fn api_key_pool_wire_binds_sessions_in_stack_and_preserves_response_cursors() {
    let upstream = upstream().await;
    let app = AppType::Codex;
    let provider = provider(&upstream.url, &app, "openai_responses", "session");
    for session in ["a", "b", "c", "a"] {
        let mut request = body(&app, "hello");
        request["previous_response_id"] = json!("resp_previous");
        dispatch(
            &app,
            &provider,
            Some(session),
            http::Method::POST,
            "/v1/responses",
            request,
            true,
        )
        .await
        .unwrap();
    }
    let requests = upstream.requests.lock().await;
    let keys: Vec<_> = requests
        .iter()
        .map(|request| outbound_key(request, "authorization"))
        .collect();
    assert_eq!(
        keys,
        ["primary-key", "secondary-key", "primary-key", "primary-key"]
    );
    for request in requests.iter() {
        assert_eq!(request.body["previous_response_id"], "resp_previous");
    }
}

#[tokio::test]
async fn api_key_pool_retries_a_limited_key_and_keeps_the_session_on_the_winner() {
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let captured = captured.clone();
        async move {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
            let authorization = parts
                .headers
                .get(http::header::AUTHORIZATION)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            captured.lock().await.push(Seen {
                headers: parts.headers,
                body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                uri: parts.uri.to_string(),
            });
            if authorization == "Bearer primary-key" {
                (
                    http::StatusCode::TOO_MANY_REQUESTS,
                    [(http::header::RETRY_AFTER, "120")],
                    axum::Json(json!({"error": {"message": "rate limited"}})),
                )
                    .into_response()
            } else {
                axum::Json(json!({
                    "id": "resp_test", "object": "response", "status": "completed", "output": [],
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                    "type": "message", "role": "assistant",
                    "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"
                }))
                .into_response()
            }
        }
    });
    let app_type = AppType::Codex;
    let upstream = Upstream {
        url: serve_upstream(app).await,
        requests,
    };
    let provider = provider(&upstream.url, &app_type, "openai_responses", "session");

    for text in ["first request", "continue session"] {
        dispatch(
            &app_type,
            &provider,
            Some("limited-session"),
            http::Method::POST,
            "/v1/responses",
            body(&app_type, text),
            false,
        )
        .await
        .unwrap();
    }

    let requests = upstream.requests.lock().await;
    let keys: Vec<_> = requests
        .iter()
        .map(|request| outbound_key(request, "authorization"))
        .collect();
    assert_eq!(keys, ["primary-key", "secondary-key", "secondary-key"]);
}

#[tokio::test]
async fn api_key_pool_claude_tries_all_five_keys_once_per_client_request() {
    for strategy in ["session", "roundRobin"] {
        for replica_count in [1, 3] {
            let upstream = upstream_with_status(|seen, _| {
                if outbound_key(seen, "authorization") == "primary-key" {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    StatusCode::UNAUTHORIZED
                }
            })
            .await;
            let app = AppType::Claude;
            let mut provider = provider(&upstream.url, &app, "anthropic", strategy);
            let meta = provider.meta.as_mut().unwrap();
            meta.api_key_pool = Some(
                serde_json::from_value(json!({
                    "enabled": true, "strategy": strategy,
                    "keys": (2..=5).map(|index| json!({
                        "id": format!("key-{index}"),
                        "apiKey": format!("key-{index}"),
                    })).collect::<Vec<_>>()
                }))
                .unwrap(),
            );
            meta.request_concurrency = Some(
                serde_json::from_value(json!({
                    "enabled": true, "count": replica_count
                }))
                .unwrap(),
            );

            // A client retry has a fresh attempted-key set. Even if every key
            // is cooling down, each request must exhaust all five distinct keys.
            for _ in 0..2 {
                let result = dispatch(
                    &app,
                    &provider,
                    Some("five-key-session"),
                    http::Method::POST,
                    "/v1/messages",
                    body(&app, "hello"),
                    false,
                )
                .await;
                assert!(matches!(
                    result,
                    Err(ProxyError::UpstreamError { status: 401, .. })
                ));
            }

            let requests = upstream.requests.lock().await;
            let keys: Vec<_> = requests
                .iter()
                .map(|request| outbound_key(request, "authorization"))
                .collect();
            let expected: Vec<_> = ["primary-key", "key-2", "key-3", "key-4", "key-5"]
                .into_iter()
                .flat_map(|key| std::iter::repeat_n(key, replica_count))
                .cycle()
                .take(10 * replica_count)
                .collect();
            assert_eq!(keys, expected, "{strategy}, replicas={replica_count}");
        }
    }
}

#[tokio::test]
async fn api_key_pool_auxiliary_401_does_not_rotate_and_keeps_the_model_binding() {
    let app = AppType::Codex;
    let upstream = upstream_with_status(|_, index| {
        if index == 1 {
            http::StatusCode::UNAUTHORIZED
        } else {
            http::StatusCode::OK
        }
    })
    .await;
    let provider = provider(&upstream.url, &app, "openai_responses", "session");
    let session = Some("auxiliary-rejection-session");
    for endpoint in ["/v1/responses", "/v1/responses/compact", "/v1/responses"] {
        let result = dispatch(
            &app,
            &provider,
            session,
            http::Method::POST,
            endpoint,
            body(&app, "hello"),
            false,
        )
        .await;
        result.unwrap();
    }
    let requests = upstream.requests.lock().await;
    let sent: Vec<_> = requests
        .iter()
        .map(|request| {
            (
                request.uri.as_str(),
                request.headers["authorization"].to_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        sent,
        [
            ("/v1/responses", "Bearer primary-key"),
            ("/v1/responses/compact", "Bearer primary-key"),
            ("/v1/responses/compact", "Bearer primary-key"),
            ("/v1/responses", "Bearer primary-key"),
        ]
    );
}

#[tokio::test]
async fn api_key_pool_genai_cooldown_uses_the_model_in_the_url() {
    const MODEL_A: &str = "/v1beta/models/model-a:generateContent";
    const MODEL_B: &str = "/v1beta/models/model-b:generateContent";
    for app in [AppType::Gemini, AppType::Agy] {
        let upstream = upstream_with_status(|seen, _| {
            if seen.uri == MODEL_A && seen.headers["x-goog-api-key"] == "primary-key" {
                http::StatusCode::TOO_MANY_REQUESTS
            } else {
                http::StatusCode::OK
            }
        })
        .await;
        let provider = provider(&upstream.url, &app, "gemini_native", "session");
        for (session, endpoint) in [("first", MODEL_A), ("second", MODEL_A), ("third", MODEL_B)] {
            dispatch(
                &app,
                &provider,
                Some(session),
                http::Method::POST,
                endpoint,
                json!({"contents": [{"role": "user", "parts": [{"text": "hello"}]}]}),
                false,
            )
            .await
            .unwrap();
        }
        let requests = upstream.requests.lock().await;
        let sent: Vec<_> = requests
            .iter()
            .map(|request| {
                (
                    request.uri.as_str(),
                    request.headers["x-goog-api-key"].to_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                (MODEL_A, "primary-key"),
                (MODEL_A, "secondary-key"),
                (MODEL_A, "secondary-key"),
                (MODEL_B, "primary-key"),
            ],
            "{app:?}: cooling one model must not block the same key on another model"
        );
    }
}

#[tokio::test]
async fn api_key_pool_agy_custom_auth_header_rotates_only_an_exact_primary_key() {
    for custom_key in ["primary-key", "independent-key", "prefix-primary-key"] {
        let upstream = upstream().await;
        let app = AppType::Agy;
        let mut provider = provider(&upstream.url, &app, "gemini_native", "roundRobin");
        provider.settings_config["gateway"] = json!({
            "wireProtocol": "genai",
            "customHeaders": {
                "X-Goog-Api-Key": custom_key,
                "x-team": "primary-key",
                "authorization": "Bearer unrelated-key"
            }
        });
        for _ in 0..4 {
            dispatch(
                &app,
                &provider,
                Some("session"),
                http::Method::POST,
                "/v1beta/models/test-model:generateContent",
                json!({"contents": [{"role": "user", "parts": [{"text": "hello"}]}]}),
                false,
            )
            .await
            .unwrap();
        }
        let requests = upstream.requests.lock().await;
        assert_eq!(requests.len(), 4);
        for (request, selected) in requests.iter().zip([
            "primary-key",
            "secondary-key",
            "secondary-key",
            "primary-key",
        ]) {
            assert_eq!(outbound_key(request, "authorization"), selected);
            assert_eq!(
                request.headers["x-goog-api-key"],
                if custom_key == "primary-key" {
                    selected
                } else {
                    custom_key
                }
            );
            assert_eq!(request.headers["x-team"], "primary-key");
        }
    }
}

#[tokio::test]
async fn api_key_pool_does_not_retry_a_session_turn_limit_error() {
    let requests = Arc::new(tokio::sync::Mutex::new(0usize));
    let counted = requests.clone();
    let app = axum::Router::new().fallback(move |_request: axum::extract::Request| {
        let counted = counted.clone();
        async move {
            *counted.lock().await += 1;
            (
                http::StatusCode::BAD_REQUEST,
                axum::Json(json!({
                    "error": {"message": "Current session has reached its 100-turn limit"}
                })),
            )
        }
    });
    let app_type = AppType::Codex;
    let upstream_url = serve_upstream(app).await;
    let provider = provider(&upstream_url, &app_type, "openai_responses", "session");

    let result = dispatch(
        &app_type,
        &provider,
        Some("turn-limited-session"),
        http::Method::POST,
        "/v1/responses",
        body(&app_type, "hello"),
        false,
    )
    .await;

    assert!(matches!(
        result,
        Err(ProxyError::UpstreamError { status: 400, .. })
    ));
    assert_eq!(*requests.lock().await, 1);
}

#[tokio::test]
async fn api_key_pool_wire_weighted_steps_use_each_adapters_auth_strategy() {
    for (app, format, header) in [
        (AppType::Claude, "anthropic", "authorization"),
        (AppType::Claude, "anthropic", "x-api-key"),
        (AppType::Claude, "openai_chat", "authorization"),
        (AppType::Claude, "openai_responses", "authorization"),
        (AppType::Codex, "openai_responses", "authorization"),
        (AppType::Codex, "openai_chat", "authorization"),
        (AppType::Codex, "anthropic", "x-api-key"),
        (AppType::Gemini, "gemini_native", "x-goog-api-key"),
    ] {
        let upstream = upstream().await;
        let mut provider = provider(&upstream.url, &app, format, "roundRobin");
        if app == AppType::Claude && header == "x-api-key" {
            provider.settings_config["env"] = json!({
                "ANTHROPIC_API_KEY": "primary-key", "ANTHROPIC_BASE_URL": upstream.url
            });
        }
        if app == AppType::Codex && header == "x-api-key" {
            provider.meta.as_mut().unwrap().api_key_field = Some("ANTHROPIC_API_KEY".into());
        }
        let endpoint = match app {
            AppType::Claude => "/v1/messages",
            AppType::Gemini => "/v1beta/models/test-model:generateContent",
            _ => "/v1/responses",
        };
        for _ in 0..4 {
            dispatch(
                &app,
                &provider,
                Some("session"),
                http::Method::POST,
                endpoint,
                body(&app, "hello"),
                false,
            )
            .await
            .unwrap();
        }
        let requests = upstream.requests.lock().await;
        let keys: Vec<_> = requests
            .iter()
            .map(|request| outbound_key(request, header))
            .collect();
        assert_eq!(
            keys,
            [
                "primary-key",
                "secondary-key",
                "secondary-key",
                "primary-key"
            ],
            "{app:?} {format} {header}"
        );
    }
}

#[tokio::test]
async fn api_key_pool_wire_discovery_and_counting_do_not_advance_and_disabled_resets() {
    let upstream = upstream().await;
    let app = AppType::Claude;
    let mut provider = provider(&upstream.url, &app, "anthropic", "roundRobin");
    for (method, endpoint) in [
        (http::Method::POST, "/v1/messages"),
        (http::Method::POST, "/v1/messages/count_tokens"),
        (http::Method::GET, "/v1/models"),
        (http::Method::POST, "/v1/messages"),
    ] {
        dispatch(
            &app,
            &provider,
            Some("session"),
            method,
            endpoint,
            body(&app, "hello"),
            false,
        )
        .await
        .unwrap();
    }
    provider
        .meta
        .as_mut()
        .unwrap()
        .api_key_pool
        .as_mut()
        .unwrap()
        .enabled = false;
    dispatch(
        &app,
        &provider,
        Some("session"),
        http::Method::POST,
        "/v1/messages",
        body(&app, "hello"),
        false,
    )
    .await
    .unwrap();
    provider
        .meta
        .as_mut()
        .unwrap()
        .api_key_pool
        .as_mut()
        .unwrap()
        .enabled = true;
    dispatch(
        &app,
        &provider,
        Some("session"),
        http::Method::POST,
        "/v1/messages",
        body(&app, "hello"),
        false,
    )
    .await
    .unwrap();
    let requests = upstream.requests.lock().await;
    let keys: Vec<_> = requests
        .iter()
        .map(|request| outbound_key(request, "authorization"))
        .collect();
    assert_eq!(
        keys,
        [
            "primary-key",
            "primary-key",
            "primary-key",
            "secondary-key",
            "primary-key",
            "primary-key"
        ]
    );
}

#[tokio::test]
async fn api_key_pool_wire_auxiliary_requests_preserve_key_and_session_rotation_steps() {
    let upstream = upstream().await;
    let app = AppType::Codex;
    let mut provider = provider(&upstream.url, &app, "openai_responses", "roundRobin");
    provider.meta.as_mut().unwrap().session_id_rotation = Some(SessionIdRotation {
        enabled: true,
        max_calls: NonZeroU32::new(2).unwrap(),
    });
    for (endpoint, session) in [
        ("/alpha/search", Some("session")),
        ("/v1/responses", Some("session")),
        ("/v1/responses/?beta=true", Some("session")),
        ("/alpha/search/?query=test", Some("session")),
        ("/v1/responses/compact/?beta=true", Some("session")),
        ("/v1/responses", Some("session")),
        // Anonymous auxiliary work uses the default even while this provider's
        // stable conversation is bound to the secondary credential.
        ("/alpha/search", None),
        ("/v1/responses", Some("session")),
    ] {
        let mut request = body(&app, "hello");
        request["previous_response_id"] = json!("resp_previous");
        dispatch(
            &app,
            &provider,
            session,
            http::Method::POST,
            endpoint,
            request,
            false,
        )
        .await
        .unwrap();
    }
    let requests = upstream.requests.lock().await;
    let keys: Vec<_> = requests
        .iter()
        .map(|request| outbound_key(request, "authorization"))
        .collect();
    assert_eq!(
        keys,
        [
            "primary-key",
            "primary-key",
            "secondary-key",
            "secondary-key",
            "secondary-key",
            "secondary-key",
            "primary-key",
            "primary-key"
        ]
    );
    for index in [0, 3, 4] {
        assert_eq!(
            requests[index].headers["session_id"], "session",
            "auxiliary identity stays client-owned"
        );
    }
    assert_eq!(
        requests[1].headers["session_id"],
        requests[7].headers["session_id"]
    );
    assert_eq!(
        requests[2].headers["session_id"],
        requests[5].headers["session_id"]
    );
    assert_ne!(
        requests[1].headers["session_id"],
        requests[2].headers["session_id"]
    );
    for request in requests.iter() {
        assert_eq!(request.body["previous_response_id"], "resp_previous");
    }
}

#[tokio::test]
async fn api_key_pool_auxiliary_late_retry_keeps_bound_or_default_key() {
    let app = AppType::Codex;
    let provider = provider(
        "https://example.invalid",
        &app,
        "openai_responses",
        "roundRobin",
    );
    let forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    let mut auxiliary_steps = super::super::api_key_pool::ApiKeyPoolSteps::default();
    let mut auxiliary_auth = AuthInfo::new("primary-key".into(), AuthStrategy::Bearer);
    assert!(forwarder
        .reuse_api_key_pool_binding(
            &app,
            &provider,
            Some("session"),
            &mut auxiliary_steps,
            &mut auxiliary_auth,
            false
        )
        .is_none());
    for _ in 0..2 {
        let mut steps = super::super::api_key_pool::ApiKeyPoolSteps::default();
        let mut auth = AuthInfo::new("primary-key".into(), AuthStrategy::Bearer);
        forwarder
            .select_api_key_pool(
                &app,
                &provider,
                Some("session"),
                &mut steps,
                &mut auth,
                false,
            )
            .await
            .unwrap();
    }
    assert!(forwarder
        .reuse_api_key_pool_binding(
            &app,
            &provider,
            Some("session"),
            &mut auxiliary_steps,
            &mut auxiliary_auth,
            false
        )
        .is_none());
    assert_eq!(auxiliary_auth.api_key, "primary-key");
    let mut bound_steps = super::super::api_key_pool::ApiKeyPoolSteps::default();
    let mut bound_auth = AuthInfo::new("primary-key".into(), AuthStrategy::Bearer);
    let bound = forwarder
        .reuse_api_key_pool_binding(
            &app,
            &provider,
            Some("session"),
            &mut bound_steps,
            &mut bound_auth,
            false,
        )
        .unwrap();
    assert_eq!(bound.id, "secondary");
    for _ in 0..2 {
        let mut steps = super::super::api_key_pool::ApiKeyPoolSteps::default();
        let mut auth = AuthInfo::new("primary-key".into(), AuthStrategy::Bearer);
        forwarder
            .select_api_key_pool(
                &app,
                &provider,
                Some("session"),
                &mut steps,
                &mut auth,
                false,
            )
            .await
            .unwrap();
    }
    let retry = forwarder
        .reuse_api_key_pool_binding(
            &app,
            &provider,
            Some("session"),
            &mut bound_steps,
            &mut bound_auth,
            false,
        )
        .unwrap();
    assert_eq!(retry.api_key, bound.api_key);
}

#[tokio::test]
async fn api_key_pool_wire_failures_and_cancellations_keep_their_model_step() {
    use axum::response::IntoResponse;
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let received = Arc::new(tokio::sync::Notify::new());
    let captured = requests.clone();
    let signal = received.clone();
    let app = axum::Router::new().fallback(move |headers: HeaderMap, bytes: Bytes| {
        let captured = captured.clone();
        let signal = signal.clone();
        async move {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let action = body["input"][0]["content"].as_str().unwrap().to_owned();
            captured.lock().await.push(Seen {
                headers,
                body,
                uri: String::new(),
            });
            if action == "cancel" {
                signal.notify_one();
                std::future::pending::<()>().await;
            }
            if action == "fail" {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({"error": {"message": "test failure"}})),
                )
                    .into_response()
            } else {
                axum::Json(json!({"object": "response", "status": "completed", "output": []}))
                    .into_response()
            }
        }
    });
    let url = serve_upstream(app).await;
    let app = AppType::Codex;
    let provider = provider(&url, &app, "openai_responses", "roundRobin");
    assert!(dispatch(
        &app,
        &provider,
        Some("session"),
        http::Method::POST,
        "/v1/responses",
        body(&app, "fail"),
        false
    )
    .await
    .is_err());
    let pending = tokio::spawn({
        let provider = provider.clone();
        async move {
            let _ = dispatch(
                &AppType::Codex,
                &provider,
                Some("session"),
                http::Method::POST,
                "/v1/responses",
                body(&AppType::Codex, "cancel"),
                false,
            )
            .await;
        }
    });
    tokio::time::timeout(Duration::from_secs(5), received.notified())
        .await
        .unwrap();
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    for _ in 0..2 {
        dispatch(
            &app,
            &provider,
            Some("session"),
            http::Method::POST,
            "/v1/responses",
            body(&app, "continue"),
            false,
        )
        .await
        .unwrap();
    }
    let requests = requests.lock().await;
    let keys: Vec<_> = requests
        .iter()
        .map(|request| outbound_key(request, "authorization"))
        .collect();
    assert_eq!(
        keys,
        [
            "primary-key",
            "secondary-key",
            "secondary-key",
            "primary-key"
        ]
    );
}

#[tokio::test]
async fn api_key_pool_wire_internal_retry_reuses_key_and_key_scopes_isolate_id_rotation() {
    use axum::response::IntoResponse;
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let server = axum::Router::new().fallback(move |headers: HeaderMap, bytes: Bytes| {
        let captured = captured.clone();
        async move {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let mut requests = captured.lock().await;
            requests.push(Seen { headers, body, uri: String::new() });
            if requests.len() == 1 {
                (StatusCode::BAD_REQUEST, axum::Json(json!({"error": {"message": "This model does not support image input"}}))).into_response()
            } else {
                axum::Json(json!({"type": "message", "role": "assistant", "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"})).into_response()
            }
        }
    });
    let url = serve_upstream(server).await;
    let app = AppType::Claude;
    let mut provider = provider(&url, &app, "anthropic", "roundRobin");
    provider.meta.as_mut().unwrap().session_id_rotation = Some(SessionIdRotation {
        enabled: true,
        max_calls: NonZeroU32::new(2).unwrap(),
    });
    dispatch(
        &app,
        &provider,
        Some("session"),
        http::Method::POST,
        "/v1/messages",
        body_with_image("test-model"),
        false,
    )
    .await
    .unwrap();
    for _ in 0..3 {
        dispatch(
            &app,
            &provider,
            Some("session"),
            http::Method::POST,
            "/v1/messages",
            body(&app, "hello"),
            false,
        )
        .await
        .unwrap();
    }
    let requests = requests.lock().await;
    let keys: Vec<_> = requests
        .iter()
        .map(|request| outbound_key(request, "authorization"))
        .collect();
    assert_eq!(
        keys,
        [
            "primary-key",
            "primary-key",
            "secondary-key",
            "secondary-key",
            "primary-key"
        ]
    );
    assert_eq!(
        requests[0].headers["session_id"],
        requests[1].headers["session_id"]
    );
    assert_eq!(
        requests[0].headers["session_id"], requests[4].headers["session_id"],
        "other key steps must not advance this key's ID counter"
    );
    assert_ne!(
        requests[0].headers["session_id"],
        requests[2].headers["session_id"]
    );
    assert_eq!(
        requests[2].headers["session_id"],
        requests[3].headers["session_id"]
    );
    assert!(super::super::super::media_sanitizer::contains_image_blocks(
        &requests[0].body
    ));
    assert!(!super::super::super::media_sanitizer::contains_image_blocks(&requests[1].body));
}

#[tokio::test]
async fn api_key_pool_wire_distinct_key_ids_resume_without_changing_tools_or_response_cursors() {
    let upstream = upstream().await;
    let app = AppType::Codex;
    let mut provider = provider(&upstream.url, &app, "openai_responses", "roundRobin");
    provider.meta.as_mut().unwrap().session_id_rotation = Some(SessionIdRotation {
        enabled: true,
        max_calls: NonZeroU32::new(2).unwrap(),
    });
    let request = json!({
        "model": "test-model", "previous_response_id": "resp_previous", "prompt_cache_key": "original",
        "input": [
            {"type": "function_call", "call_id": "call_original", "name": "lookup", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_original", "output": "unchanged"}
        ],
        "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {}}}]
    });
    for _ in 0..7 {
        dispatch(
            &app,
            &provider,
            Some("client-session"),
            http::Method::POST,
            "/v1/responses",
            request.clone(),
            false,
        )
        .await
        .unwrap();
    }
    let requests = upstream.requests.lock().await;
    let ids: Vec<_> = requests
        .iter()
        .map(|request| request.headers["session_id"].clone())
        .collect();
    assert_ne!(ids[0], "client-session");
    assert_ne!(ids[1], "client-session");
    assert_ne!(ids[0], ids[1]);
    assert_eq!(ids[1], ids[2]);
    assert_eq!(ids[0], ids[3]);
    assert_ne!(ids[1], ids[4]);
    assert_eq!(ids[4], ids[5]);
    assert_ne!(ids[0], ids[6]);
    for captured in requests.iter() {
        assert_eq!(captured.body["input"], request["input"]);
        assert_eq!(captured.body["tools"], request["tools"]);
        assert_eq!(
            captured.body["previous_response_id"],
            request["previous_response_id"]
        );
        assert_eq!(
            captured.body["prompt_cache_key"].as_str().unwrap(),
            captured.headers["session_id"].to_str().unwrap()
        );
    }
}

#[tokio::test]
async fn api_key_pool_wire_updates_inline_url_and_custom_header_credentials() {
    let upstream = upstream().await;
    let app = AppType::Claude;
    let mut provider = provider(
        &format!("{}/gateway/primary-key", upstream.url),
        &app,
        "anthropic",
        "roundRobin",
    );
    provider
        .meta
        .as_mut()
        .unwrap()
        .local_proxy_request_overrides = Some(LocalProxyRequestOverrides {
        headers: HashMap::from([("x-custom-api-token".into(), "Token primary-key".into())]),
        body: None,
    });
    for _ in 0..2 {
        dispatch(
            &app,
            &provider,
            Some("session"),
            http::Method::POST,
            "/v1/messages",
            body(&app, "hello"),
            false,
        )
        .await
        .unwrap();
    }
    let requests = upstream.requests.lock().await;
    assert!(requests[0].uri.contains("/primary-key/"));
    assert!(requests[1].uri.contains("/secondary-key/"));
    assert_eq!(
        requests[0].headers["x-custom-api-token"],
        "Token primary-key"
    );
    assert_eq!(
        requests[1].headers["x-custom-api-token"],
        "Token secondary-key"
    );
}

#[tokio::test]
async fn api_key_pool_late_retry_reuses_its_exact_key_after_concurrent_steps() {
    let app = AppType::Codex;
    let provider = provider(
        "https://example.invalid",
        &app,
        "openai_responses",
        "roundRobin",
    );
    let forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    let mut first_steps = super::super::api_key_pool::ApiKeyPoolSteps::default();
    let mut first_auth = AuthInfo::new("primary-key".into(), AuthStrategy::Bearer);
    let first = forwarder
        .select_api_key_pool(
            &app,
            &provider,
            Some("session"),
            &mut first_steps,
            &mut first_auth,
            false,
        )
        .await
        .unwrap()
        .unwrap();
    let mut later_steps = super::super::api_key_pool::ApiKeyPoolSteps::default();
    let mut later_auth = AuthInfo::new("primary-key".into(), AuthStrategy::Bearer);
    let later = forwarder
        .select_api_key_pool(
            &app,
            &provider,
            Some("session"),
            &mut later_steps,
            &mut later_auth,
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.id, "primary");
    assert_eq!(later.id, "secondary");
    let retry = forwarder
        .select_api_key_pool(
            &app,
            &provider,
            Some("session"),
            &mut first_steps,
            &mut first_auth,
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retry.api_key, first.api_key);
    assert_eq!(retry.rotation_scope, first.rotation_scope);
}

#[tokio::test]
async fn api_key_pool_does_not_replace_oauth_or_official_passthrough_auth() {
    let app = AppType::Codex;
    let provider = provider(
        "https://example.invalid",
        &app,
        "openai_responses",
        "roundRobin",
    );
    let forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    for (strategy, passthrough) in [
        (AuthStrategy::GoogleOAuth, false),
        (AuthStrategy::GitHubCopilot, false),
        (AuthStrategy::CodexOAuth, false),
        (AuthStrategy::XaiOAuth, false),
        (AuthStrategy::Bearer, true),
    ] {
        let mut steps = super::super::api_key_pool::ApiKeyPoolSteps::default();
        let mut auth = AuthInfo::new("original-token".into(), strategy);
        assert!(forwarder
            .select_api_key_pool(
                &app,
                &provider,
                Some("session"),
                &mut steps,
                &mut auth,
                passthrough
            )
            .await
            .unwrap()
            .is_none());
        assert_eq!(auth.api_key, "original-token");
    }
}

async fn dispatch_named(
    providers: &[Provider],
    stack: bool,
    endpoint: &str,
) -> Result<ForwardResult, ForwardError> {
    dispatch_named_session(providers, stack, endpoint, "key-remark-session").await
}

async fn dispatch_named_session(
    providers: &[Provider],
    stack: bool,
    endpoint: &str,
    session: &str,
) -> Result<ForwardResult, ForwardError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    forwarder.session_id = session.into();
    forwarder.session_client_provided = true;
    forwarder.stack_request = stack;
    forwarder.max_attempts = providers.len();
    forwarder
        .forward_with_retry(
            &AppType::Codex,
            http::Method::POST,
            endpoint,
            wire_body(body(&AppType::Codex, "named key request")),
            request_headers(Some(session)),
            Extensions::new(),
            providers,
        )
        .await
}

#[tokio::test]
async fn api_key_name_wire_independent_concurrent_requests_keep_their_own_key() {
    let arrived = Arc::new(tokio::sync::Barrier::new(2));
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let arrived = arrived.clone();
        async move {
            let key = request.headers()[http::header::AUTHORIZATION]
                .to_str()
                .unwrap()
                .to_owned();
            axum::body::to_bytes(request.into_body(), 1024 * 1024)
                .await
                .unwrap();
            arrived.wait().await;
            axum::Json(
                json!({"id": key, "object": "response", "status": "completed", "output": []}),
            )
        }
    });
    let url = serve_upstream(app).await;
    let mut provider = provider(&url, &AppType::Codex, "openai_responses", "session");
    let pool = provider
        .meta
        .as_mut()
        .unwrap()
        .api_key_pool
        .as_mut()
        .unwrap();
    pool.primary_name = Some("Concurrent primary".into());
    pool.keys[0].name = Some("Concurrent secondary".into());
    let (first, second) = tokio::join!(
        dispatch_named_session(
            std::slice::from_ref(&provider),
            true,
            "/v1/responses",
            "first"
        ),
        dispatch_named_session(
            std::slice::from_ref(&provider),
            true,
            "/v1/responses",
            "second"
        ),
    );
    let mut names = Vec::new();
    for result in [first, second] {
        let result = result.unwrap_or_else(|error| panic!("{}", error.error));
        let bytes = result.response.bytes_with_limit(64 * 1024).await.unwrap();
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        let expected = match response["id"].as_str().unwrap() {
            "Bearer primary-key" => "Concurrent primary",
            "Bearer secondary-key" => "Concurrent secondary",
            key => panic!("unexpected wire key: {key}"),
        };
        assert_eq!(result.api_key_name.as_deref(), Some(expected));
        names.push(result.api_key_name.unwrap());
    }
    names.sort();
    assert_eq!(names, ["Concurrent primary", "Concurrent secondary"]);
    let mut logged_names: Vec<_> = crate::proxy::upstream_request_log::snapshot()
        .logs
        .into_iter()
        .filter(|row| row.provider_id == provider.id)
        .map(|row| row.api_key_name.unwrap())
        .collect();
    logged_names.sort();
    assert_eq!(logged_names, names);
}

#[tokio::test]
async fn api_key_name_wire_snapshots_retry_winner_and_terminal_failure() {
    use crate::proxy::upstream_request_log::{snapshot, UpstreamRequestStatus};
    for stack in [false, true] {
        for fail_all in [false, true] {
            let upstream = if fail_all {
                upstream_with_status(|_, _| StatusCode::UNAUTHORIZED).await
            } else {
                upstream_with_status(|seen, _| {
                    if outbound_key(seen, "authorization") == "primary-key" {
                        StatusCode::TOO_MANY_REQUESTS
                    } else {
                        StatusCode::OK
                    }
                })
                .await
            };
            let mut provider = provider(
                &upstream.url,
                &AppType::Codex,
                "openai_responses",
                "session",
            );
            let pool = provider
                .meta
                .as_mut()
                .unwrap()
                .api_key_pool
                .as_mut()
                .unwrap();
            pool.primary_name = Some("  First remark  ".into());
            pool.keys[0].name = Some("  Selected remark  ".into());
            let result =
                dispatch_named(std::slice::from_ref(&provider), stack, "/v1/responses").await;
            let key_name = match result {
                Ok(result) => {
                    assert!(!fail_all);
                    assert_eq!(result.provider.name, provider.name);
                    result.response.bytes_with_limit(64 * 1024).await.unwrap();
                    result.api_key_name
                }
                Err(error) => {
                    assert!(fail_all, "{}", error.error);
                    assert_eq!(error.provider.as_ref().unwrap().id, provider.id);
                    error.api_key_name
                }
            };
            assert_eq!(key_name.as_deref(), Some("Selected remark"));
            let requests = upstream.requests.lock().await;
            assert_eq!(requests.len(), 2);
            assert_eq!(outbound_key(&requests[0], "authorization"), "primary-key");
            assert_eq!(outbound_key(&requests[1], "authorization"), "secondary-key");
            drop(requests);
            // Editing/removing a remark after completion must not rewrite history.
            provider
                .meta
                .as_mut()
                .unwrap()
                .api_key_pool
                .as_mut()
                .unwrap()
                .keys[0]
                .name = None;
            let rows: Vec<_> = snapshot()
                .logs
                .into_iter()
                .filter(|row| row.provider_id == provider.id)
                .collect();
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().all(|row| row.provider_name == provider.name));
            let primary = rows
                .iter()
                .find(|row| row.api_key_name.as_deref() == Some("First remark"))
                .unwrap();
            let secondary = rows
                .iter()
                .find(|row| row.api_key_name.as_deref() == Some("Selected remark"))
                .unwrap();
            assert_eq!(primary.status, UpstreamRequestStatus::Failed);
            assert_eq!(
                secondary.status,
                if fail_all {
                    UpstreamRequestStatus::Failed
                } else {
                    UpstreamRequestStatus::Success
                }
            );
            assert_eq!(secondary.selected, !fail_all);
            let json = serde_json::to_string(&rows).unwrap();
            assert!(!json.contains("primary-key") && !json.contains("secondary-key"));
            assert!(json.contains("apiKeyName"));
        }
    }
}

#[tokio::test]
async fn api_key_name_wire_failover_uses_winner_and_never_unattempted_fallback() {
    let failing = upstream_with_status(|_, _| StatusCode::INTERNAL_SERVER_ERROR).await;
    let winning = upstream().await;
    let mut first = provider(&failing.url, &AppType::Codex, "openai_responses", "session");
    first
        .meta
        .as_mut()
        .unwrap()
        .api_key_pool
        .as_mut()
        .unwrap()
        .primary_name = Some("First provider key".into());
    let mut second = provider(&winning.url, &AppType::Codex, "openai_responses", "session");
    second
        .meta
        .as_mut()
        .unwrap()
        .api_key_pool
        .as_mut()
        .unwrap()
        .primary_name = Some("Winning provider key".into());
    let result = dispatch_named(&[first.clone(), second.clone()], false, "/v1/responses")
        .await
        .unwrap_or_else(|error| panic!("{}", error.error));
    assert_eq!(result.provider.id, second.id);
    assert_eq!(result.api_key_name.as_deref(), Some("Winning provider key"));
    result.response.bytes_with_limit(64 * 1024).await.unwrap();

    second.settings_config = json!({});
    let error = match dispatch_named(&[first, second.clone()], false, "/v1/responses").await {
        Ok(_) => panic!("invalid provider unexpectedly sent"),
        Err(error) => error,
    };
    assert_eq!(error.provider.as_ref().unwrap().id, second.id);
    assert_eq!(error.api_key_name, None);
    assert_eq!(winning.requests.lock().await.len(), 1);
}

#[tokio::test]
async fn api_key_name_wire_disabled_unnamed_and_unbound_auxiliary_are_absent() {
    for scenario in ["disabled", "unnamed", "unbound-auxiliary"] {
        let upstream = upstream().await;
        let mut provider = provider(
            &upstream.url,
            &AppType::Codex,
            "openai_responses",
            "session",
        );
        let pool = provider
            .meta
            .as_mut()
            .unwrap()
            .api_key_pool
            .as_mut()
            .unwrap();
        pool.primary_name = Some(
            if scenario == "unnamed" {
                "   "
            } else {
                "Configured remark"
            }
            .into(),
        );
        pool.enabled = scenario != "disabled";
        let endpoint = if scenario == "unbound-auxiliary" {
            "/v1/responses/compact"
        } else {
            "/v1/responses"
        };
        let result = dispatch_named(std::slice::from_ref(&provider), true, endpoint)
            .await
            .unwrap_or_else(|error| panic!("{}", error.error));
        assert_eq!(result.api_key_name, None, "{scenario}");
        result.response.bytes_with_limit(64 * 1024).await.unwrap();
        let rows: Vec<_> = crate::proxy::upstream_request_log::snapshot()
            .logs
            .into_iter()
            .filter(|row| row.provider_id == provider.id)
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].api_key_name, None, "{scenario}");
    }
}

#[tokio::test]
async fn rate_limit_two_keys_then_single_retries_keep_the_session_and_cursor() {
    for stack in [true, false] {
        let up = upstream_with_error(|_, n| if n < 7 { StatusCode::TOO_MANY_REQUESTS } else {StatusCode::OK},
            json!({"error":{"type":"rate_limit_error","code":"gateway_queue_full","message":"Too many pending requests, please retry later"}}),None).await;
        let app = AppType::Codex;
        let mut relay = provider(&up.url, &app, "openai_responses", "session");
        relay.meta.as_mut().unwrap().request_concurrency =
            Some(crate::provider::RequestConcurrency {
                enabled: true,
                count: 3,
            });
        let mut request = body(&app, "keep this turn");
        request["previous_response_id"] = json!("resp_before_limit");
        let started = tokio::time::Instant::now();
        dispatch(
            &app,
            &relay,
            Some("same-turn"),
            http::Method::POST,
            "/v1/responses",
            request,
            stack,
        )
        .await
        .unwrap();
        assert!(started.elapsed() >= Duration::from_secs(3));
        let seen = up.requests.lock().await;
        assert_eq!(seen.len(), 8);
        for (i, row) in seen.iter().enumerate() {
            assert_eq!(
                outbound_key(row, "authorization"),
                if i < 3 {
                    "primary-key"
                } else {
                    "secondary-key"
                }
            );
            assert_eq!(row.body["previous_response_id"], "resp_before_limit");
            assert_eq!(row.headers["session_id"], "same-turn");
        }
    }
}

#[tokio::test]
async fn rate_limit_single_key_obeys_explicit_budget_and_preserves_final_error() {
    for limit in [0, 1] {
        let up = upstream_with_error(|_, _| StatusCode::TOO_MANY_REQUESTS,
            json!({"error":{"type":"rate_limit_exceeded","message":"user requests-per-minute limit exceeded"}}), Some("1")).await;
        let mut relay = provider(&up.url, &AppType::Codex, "openai_responses", "session");
        let meta = relay.meta.as_mut().unwrap();
        meta.api_key_pool = None;
        meta.rate_limit_retries = Some(limit);
        let Err(failure) = dispatch_named(&[relay], true, "/responses").await else {
            panic!("expected 429")
        };
        assert_eq!(rate_limit::retry_after_header(&failure.error).unwrap(), "1");
        assert_eq!(up.requests.lock().await.len(), 1 + limit as usize);
    }
}

#[tokio::test]
async fn rate_limit_long_wait_permanent_quota_and_auxiliary_calls_are_not_replayed() {
    for (code, hint, endpoint) in [
        ("rate_limit_exceeded", Some("90"), "/responses"),
        ("insufficient_quota", Some("1"), "/responses"),
        ("rate_limit_exceeded", None, "/responses/compact"),
    ] {
        let up = upstream_with_error(
            |_, _| StatusCode::TOO_MANY_REQUESTS,
            json!({"error":{"type":"rate_limit_error","code":code}}),
            hint,
        )
        .await;
        let mut relay = provider(&up.url, &AppType::Codex, "openai_responses", "session");
        relay.meta.as_mut().unwrap().api_key_pool = None;
        let Err(failure) = dispatch_named(&[relay], false, endpoint).await else {
            panic!("expected 429")
        };
        assert_eq!(
            rate_limit::retry_after_header(&failure.error)
                .as_ref()
                .map(|h| h.to_str().unwrap()),
            hint
        );
        assert_eq!(up.requests.lock().await.len(), 1);
    }
}

#[tokio::test]
async fn rate_limit_cancelling_backoff_drops_the_retry() {
    let up = upstream_with_error(
        |_, _| StatusCode::TOO_MANY_REQUESTS,
        json!({"error":{"type":"rate_limit_error"}}),
        Some("1"),
    )
    .await;
    let mut relay = provider(&up.url, &AppType::Codex, "openai_responses", "session");
    relay.meta.as_mut().unwrap().api_key_pool = None;
    let timed = tokio::time::timeout(
        Duration::from_millis(500),
        dispatch_named(&[relay], true, "/responses"),
    )
    .await;
    assert!(timed.is_err());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(up.requests.lock().await.len(), 1);
}
