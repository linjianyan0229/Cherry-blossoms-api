use super::*;
use crate::provider::{ApiKeyPool, ProviderMeta, RequestConcurrency, SessionIdRotation};
use axum::response::IntoResponse;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicUsize, Ordering};

#[path = "upstream_log_tests.rs"]
mod upstream_logs;

#[path = "concurrency_regression_tests.rs"]
mod regressions;

struct Seen {
    headers: HeaderMap,
    body: Value,
    path: String,
}

enum Reply {
    Json(u16, String, u64),
    Sse(Vec<&'static str>, u64),
    Untyped(Vec<&'static str>, u64),
    Bytes(Vec<Bytes>, Option<&'static str>, u64),
    Held,
}

struct DropCounter(Arc<AtomicUsize>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct Upstream {
    url: String,
    seen: Arc<tokio::sync::Mutex<Vec<Seen>>>,
    held: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
}

fn valid_body(marker: &str) -> String {
    json!({
        "id": marker, "object": "response", "status": "completed", "output": [],
        "choices": [{"message": {"role": "assistant", "content": marker}}],
        "type": "message", "role": "assistant", "model": "test-model",
        "content": [{"type": "text", "text": marker}], "stop_reason": "end_turn"
    })
    .to_string()
}

async fn upstream(
    count: usize,
    reply: impl Fn(usize) -> Reply + Send + Sync + 'static,
) -> Upstream {
    let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let barrier = Arc::new(tokio::sync::Barrier::new(count));
    let indices = Arc::new(AtomicUsize::new(0));
    let held = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let reply = Arc::new(reply);
    let app = axum::Router::new().fallback({
        let seen = seen.clone();
        let held = held.clone();
        let dropped = dropped.clone();
        move |request: axum::extract::Request| {
            let seen = seen.clone();
            let indices = indices.clone();
            let barrier = barrier.clone();
            let reply = reply.clone();
            let held = held.clone();
            let dropped = dropped.clone();
            async move {
                let (parts, body) = request.into_parts();
                let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                let index = indices.fetch_add(1, Ordering::SeqCst);
                seen.lock().await.push(Seen {
                    headers: parts.headers,
                    body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                    path: parts.uri.to_string(),
                });
                // A serial implementation cannot pass this barrier. Every
                // replica must reach the actual mock upstream before any wins.
                barrier.wait().await;
                let reply = reply(index);
                let declared_sse = matches!(&reply, Reply::Sse(..));
                match reply {
                    Reply::Json(status, body, delay) => {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        (
                            StatusCode::from_u16(status).unwrap(),
                            [(http::header::CONTENT_TYPE, "application/json")],
                            body,
                        )
                            .into_response()
                    }
                    Reply::Sse(chunks, delay) | Reply::Untyped(chunks, delay) => {
                        let stream = futures::stream::iter(chunks).then(move |chunk| async move {
                            tokio::time::sleep(Duration::from_millis(delay)).await;
                            Ok::<_, std::io::Error>(Bytes::from_static(chunk.as_bytes()))
                        });
                        let mut response = axum::body::Body::from_stream(stream).into_response();
                        if declared_sse {
                            response.headers_mut().insert(
                                http::header::CONTENT_TYPE,
                                HeaderValue::from_static("text/event-stream"),
                            );
                        }
                        response
                    }
                    Reply::Bytes(chunks, encoding, delay) => {
                        let stream = futures::stream::iter(chunks).then(move |chunk| async move {
                            tokio::time::sleep(Duration::from_millis(delay)).await;
                            Ok::<_, std::io::Error>(chunk)
                        });
                        let mut response = axum::body::Body::from_stream(stream).into_response();
                        response.headers_mut().insert(
                            http::header::CONTENT_TYPE,
                            HeaderValue::from_static("text/event-stream"),
                        );
                        if let Some(encoding) = encoding {
                            response.headers_mut().insert(
                                http::header::CONTENT_ENCODING,
                                HeaderValue::from_static(encoding),
                            );
                        }
                        response
                    }
                    Reply::Held => {
                        held.fetch_add(1, Ordering::SeqCst);
                        let guard = DropCounter(dropped);
                        let stream = futures::stream::unfold(guard, |guard| async move {
                            futures::future::pending::<()>().await;
                            Some((Ok::<_, std::io::Error>(Bytes::new()), guard))
                        });
                        (
                            [(http::header::CONTENT_TYPE, "text/event-stream")],
                            axum::body::Body::from_stream(stream),
                        )
                            .into_response()
                    }
                }
            }
        }
    });
    Upstream {
        url: serve_upstream(app).await,
        seen,
        held,
        dropped,
    }
}

fn provider(url: &str, count: u32) -> Provider {
    let mut provider = Provider::with_id(
        uuid::Uuid::new_v4().to_string(),
        "Concurrent relay".into(),
        json!({"env": {
            "ANTHROPIC_AUTH_TOKEN": "primary-key", "ANTHROPIC_BASE_URL": url
        }}),
        None,
    );
    provider.meta = Some(ProviderMeta {
        api_format: Some("anthropic".into()),
        request_concurrency: Some(RequestConcurrency {
            enabled: true,
            count,
        }),
        ..Default::default()
    });
    provider
}

async fn dispatch(
    provider: &Provider,
    endpoint: &str,
    streaming: bool,
    stack: bool,
) -> Result<ProxyResponse, ProxyError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    forwarder.stack_request = stack;
    let headers = HeaderMap::from_iter([(
        http::HeaderName::from_static("session_id"),
        HeaderValue::from_static("client-model-session"),
    )]);
    let body = json!({
        "model": "test-model", "stream": streaming, "max_tokens": 128,
        "messages": [{"role": "user", "content": "hello"}],
        "session_id": "client-model-session", "previous_response_id": "previous-response"
    });
    let app = AppType::Claude;
    let method = http::Method::POST;
    let adapter = get_adapter(&app).unwrap();
    let attempt = Attempt {
        app_type: &app,
        method: &method,
        provider,
        provider_proxy: provider.proxy_url(&app),
        endpoint,
        headers: &headers,
        extensions: &Extensions::new(),
        adapter: adapter.as_ref(),
    };
    let mut steps = super::super::session_rotation::SessionRotationSteps::default();
    let mut format = None;
    forwarder
        .forward(&attempt, body, None, &mut steps, &mut format)
        .await
        .map(|result| result.0)
}

async fn body(response: ProxyResponse) -> String {
    String::from_utf8(
        response
            .bytes_with_limit(1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

#[tokio::test]
async fn concurrent_wire_copies_one_prepared_key_and_counts_independent_id_segments() {
    for stack in [false, true] {
        let upstream = upstream(10, |_| Reply::Json(200, valid_body("ok"), 10)).await;
        let mut provider = provider(&upstream.url, 10);
        let meta = provider.meta.as_mut().unwrap();
        meta.session_id_rotation = Some(SessionIdRotation {
            enabled: true,
            max_calls: NonZeroU32::new(3).unwrap(),
        });
        meta.api_key_pool = Some(
            serde_json::from_value::<ApiKeyPool>(json!({
                "enabled": true, "strategy": "roundRobin", "primarySteps": 1,
                "keys": [{"id": "secondary", "apiKey": "secondary-key", "steps": 1}]
            }))
            .unwrap(),
        );
        for _ in 0..2 {
            assert!(body(
                dispatch(&provider, "/v1/messages", false, stack)
                    .await
                    .unwrap()
            )
            .await
            .contains("ok"));
        }
        let seen = upstream.seen.lock().await;
        assert_eq!(seen.len(), 20);
        for (batch, credential) in [(0, "Bearer primary-key"), (1, "Bearer secondary-key")] {
            let batch = &seen[batch * 10..(batch + 1) * 10];
            let mut segment_counts = HashMap::<String, usize>::new();
            for request in batch {
                assert_eq!(request.headers["authorization"], credential);
                assert_eq!(request.body["previous_response_id"], "previous-response");
                assert_eq!(request.body["messages"][0]["content"], "hello");
                assert_eq!(request.body["model"], "test-model");
                assert_eq!(
                    request.body["session_id"],
                    request.headers["session_id"].to_str().unwrap()
                );
                *segment_counts
                    .entry(request.headers["session_id"].to_str().unwrap().into())
                    .or_default() += 1;
            }
            let mut counts: Vec<_> = segment_counts.into_values().collect();
            counts.sort();
            assert_eq!(counts, [1, 3, 3, 3]);
        }
    }
}

#[tokio::test]
async fn concurrent_wire_disabled_one_and_auxiliary_endpoints_send_only_once() {
    for endpoint in [
        "/v1/messages",
        "/v1/alpha/search",
        "/v1/responses/compact",
        "/v1/messages/count_tokens",
    ] {
        for configured in [
            None,
            Some(RequestConcurrency {
                enabled: false,
                count: 10,
            }),
            Some(RequestConcurrency {
                enabled: true,
                count: 1,
            }),
        ] {
            let upstream = upstream(1, |_| Reply::Json(200, valid_body("ok"), 0)).await;
            let mut provider = provider(&upstream.url, 10);
            provider.meta.as_mut().unwrap().request_concurrency = if endpoint == "/v1/messages" {
                configured.clone()
            } else {
                Some(RequestConcurrency {
                    enabled: true,
                    count: 10,
                })
            };
            dispatch(&provider, endpoint, false, false).await.unwrap();
            let seen = upstream.seen.lock().await;
            assert_eq!(seen.len(), 1, "{endpoint}");
            assert_eq!(seen[0].path, endpoint);
        }
    }
}

#[tokio::test]
async fn concurrent_usage_replica_count_matches_actual_model_fanout() {
    for (enabled, count, expected) in [(true, 4, 4), (false, 4, 1), (true, 1, 1)] {
        let upstream = upstream(expected as usize, |_| Reply::Json(200, valid_body("ok"), 0)).await;
        let mut provider = provider(&upstream.url, count);
        provider
            .meta
            .as_mut()
            .unwrap()
            .request_concurrency
            .as_mut()
            .unwrap()
            .enabled = enabled;

        let response = dispatch(&provider, "/v1/messages", false, false)
            .await
            .unwrap();
        assert_eq!(response.upstream_replica_count(), expected);
        let _ = body(response).await;
        assert_eq!(upstream.seen.lock().await.len(), expected as usize);
    }
}

#[tokio::test]
async fn concurrent_wire_fast_http_failure_waits_for_valid_success() {
    let upstream = upstream(3, |index| match index {
        0 => Reply::Json(503, "temporarily unavailable".into(), 0),
        1 => Reply::Json(200, valid_body("winner"), 30),
        _ => Reply::Json(200, valid_body("slow"), 200),
    })
    .await;
    let provider = provider(&upstream.url, 3);
    let response = dispatch(&provider, "/v1/messages", false, false)
        .await
        .unwrap();
    assert!(body(response).await.contains("winner"));
    assert_eq!(upstream.seen.lock().await.len(), 3);
}

#[tokio::test]
async fn concurrent_wire_invalid_fast_200_cannot_beat_valid_json() {
    for invalid in [
        r#"{"error":{"message":"failed"}}"#,
        "<html>gateway error</html>",
        "{broken",
        "null",
        "{}",
        "[]",
        "",
    ] {
        let invalid = invalid.to_owned();
        let upstream = upstream(2, move |index| {
            if index == 0 {
                Reply::Json(200, invalid.clone(), 0)
            } else {
                Reply::Json(200, valid_body("valid-winner"), 20)
            }
        })
        .await;
        let provider = provider(&upstream.url, 2);
        let response = dispatch(&provider, "/v1/messages", false, false)
            .await
            .unwrap();
        assert!(body(response).await.contains("valid-winner"));
    }
}

#[tokio::test]
async fn concurrent_wire_errors_and_empty_streams_lose_without_losing_first_chunk() {
    const ERROR: &str =
        "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"bad\"}}\n\n";
    const FIRST: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"winner\"}}\n\n";
    const LAST: &str = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let upstream = upstream(3, |index| match index {
        0 => Reply::Sse(vec![ERROR], 0),
        1 => Reply::Sse(vec![], 0),
        _ => Reply::Sse(vec![FIRST, LAST], 20),
    })
    .await;
    let provider = provider(&upstream.url, 3);
    let response = dispatch(&provider, "/v1/messages", true, false)
        .await
        .unwrap();
    assert_eq!(body(response).await, format!("{FIRST}{LAST}"));
}

#[tokio::test]
async fn concurrent_wire_responses_failure_preserves_upstream_error_details() {
    const FAILED: &str = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_error\",\"message\":\"provider queue timeout\"}}}\n\n";
    for chunks in [
        vec![FAILED],
        vec![
            "da",
            "ta: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\",\"message\":\"provider queue timeout\"}}}\n\n",
        ],
    ] {
        let upstream = upstream(2, move |_| Reply::Sse(chunks.clone(), 0)).await;
        let provider = provider(&upstream.url, 2);
        let error = match dispatch(&provider, "/v1/messages", true, false).await {
            Err(error) => error,
            Ok(_) => panic!("a failed Responses event cannot win"),
        };
        assert!(matches!(
            &error,
            ProxyError::UpstreamError { status: 502, body: Some(body), .. }
                if body.contains("server_error") && body.contains("provider queue timeout")
        ), "{error}");
        assert_eq!(crate::proxy::error_mapper::map_proxy_error_to_status(&error), 502);
        assert!(!super::super::api_key_pool::should_retry_on_next_key(&error));
    }
}

#[tokio::test]
async fn concurrent_wire_responses_failure_keeps_opaque_rejection_classification() {
    const FAILED: &str = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"invalid_encrypted_content\",\"message\":\"bad encrypted content\"}}}\n\n";
    let upstream = upstream(2, |_| Reply::Sse(vec![FAILED], 0)).await;
    let provider = provider(&upstream.url, 2);
    assert!(matches!(
        dispatch(&provider, "/v1/messages", true, false).await,
        Err(ProxyError::UpstreamError { status: 400, body: Some(body), .. })
            if body.contains("invalid_encrypted_content") && body.contains("bad encrypted content")
    ));
}

#[tokio::test]
async fn concurrent_wire_untyped_html_and_fragmented_error_streams_cannot_win() {
    const WINNER: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"valid-winner\"}}\n\n";
    for chunks in [
        vec!["<html>gateway error</html>"],
        vec![
            "ev",
            "ent: error\nda",
            "ta: {\"type\":\"error\",\"error\":{\"message\":\"bad\"}}\n\n",
        ],
        vec!["da", "ta: {\"error\":{\"message\":\"bad\"}}\n\n"],
    ] {
        let upstream = upstream(2, move |index| {
            if index == 0 {
                Reply::Untyped(chunks.clone(), 5)
            } else {
                Reply::Sse(vec![WINNER], 50)
            }
        })
        .await;
        let provider = provider(&upstream.url, 2);
        let response = dispatch(&provider, "/v1/messages", true, false)
            .await
            .unwrap();
        assert_eq!(body(response).await, WINNER);
    }
}

#[tokio::test]
async fn concurrent_wire_keepalive_then_error_waits_for_valid_stream() {
    const ERROR: &str =
        "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"bad\"}}\n\n";
    const WINNER: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"valid-winner\"}}\n\n";
    for keepalive in [
        "event: ping\ndata: {}\n\n",
        "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        "data: {\"type\":\"ping\"}\n\n",
        "event: heartbeat\ndata: {\"type\":\"heartbeat\"}\n\n",
        ": keepalive\n\n",
    ] {
        let failing = upstream(2, move |index| {
            if index == 0 {
                Reply::Sse(vec![keepalive, ERROR], 5)
            } else {
                Reply::Sse(vec![WINNER], 50)
            }
        })
        .await;
        let failing_provider = provider(&failing.url, 2);
        let response = dispatch(&failing_provider, "/v1/messages", true, false)
            .await
            .unwrap();
        assert_eq!(body(response).await, WINNER);

        let healthy = upstream(2, move |index| {
            if index == 0 {
                Reply::Sse(vec![keepalive, WINNER], 5)
            } else {
                // Keep the other replica pending so scheduling cannot decide
                // whether we get to check the winning stream's keepalive prefix.
                Reply::Held
            }
        })
        .await;
        let healthy_provider = provider(&healthy.url, 2);
        let response = dispatch(&healthy_provider, "/v1/messages", true, false)
            .await
            .unwrap();
        assert_eq!(body(response).await, format!("{keepalive}{WINNER}"));
    }
}

#[tokio::test]
async fn concurrent_wire_oversized_complete_success_block_cannot_win() {
    const PRIME_LIMIT: usize = 256 * 1024;
    const WINNER: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"valid-winner\"}}\n\n";
    let mut prefix = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"oversized\",\"padding\":\"".to_owned();
    prefix.extend(std::iter::repeat_n('x', PRIME_LIMIT - 64 - prefix.len()));
    let suffix = format!("{}\"}}}}\n\n", "x".repeat(128));
    assert!(prefix.len() < PRIME_LIMIT);
    assert!(prefix.len() + suffix.len() > PRIME_LIMIT);
    let mut chunks: Vec<_> = prefix
        .as_bytes()
        .chunks(8192)
        .map(Bytes::copy_from_slice)
        .collect();
    chunks.push(Bytes::from(suffix));
    for format in ["anthropic", "openai_chat"] {
        let chunks = chunks.clone();
        let upstream = upstream(2, move |index| {
            if index == 0 {
                Reply::Bytes(chunks.clone(), None, 2)
            } else {
                Reply::Sse(vec![WINNER], 200)
            }
        })
        .await;
        let mut provider = provider(&upstream.url, 2);
        provider.meta.as_mut().unwrap().api_format = Some(format.into());
        let response = dispatch(&provider, "/v1/messages", true, false)
            .await
            .unwrap();
        assert_eq!(body(response).await, WINNER);
    }
}

#[tokio::test]
async fn concurrent_wire_compressed_sse_is_not_automatically_decoded() {
    use std::io::Write;
    const WINNER: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"plain-winner\"}}\n\n";
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(WINNER.as_bytes()).unwrap();
    let compressed = Bytes::from(encoder.finish().unwrap());
    for format in ["anthropic", "openai_chat"] {
        // Count one keeps the existing serial path. It proves both transports
        // expose compressed bytes and Content-Encoding without auto-decoding.
        {
            let compressed = compressed.clone();
            let sent = compressed.clone();
            let upstream = upstream(1, move |_| {
                Reply::Bytes(vec![sent.clone()], Some("gzip"), 0)
            })
            .await;
            let mut provider = provider(&upstream.url, 1);
            provider.meta.as_mut().unwrap().api_format = Some(format.into());
            let response = dispatch(&provider, "/v1/messages", true, false)
                .await
                .unwrap();
            assert_eq!(
                response
                    .headers()
                    .get(http::header::CONTENT_ENCODING)
                    .unwrap(),
                "gzip"
            );
            assert_eq!(
                response.bytes_with_limit(1024 * 1024).await.unwrap(),
                compressed
            );
            assert_eq!(
                upstream.seen.lock().await[0]
                    .headers
                    .get(http::header::ACCEPT_ENCODING)
                    .unwrap(),
                "identity"
            );
        }
        {
            let compressed = compressed.clone();
            let upstream = upstream(2, move |index| {
                if index == 0 {
                    Reply::Bytes(vec![compressed.clone()], Some("gzip"), 0)
                } else {
                    Reply::Sse(vec![WINNER], 20)
                }
            })
            .await;
            let mut provider = provider(&upstream.url, 2);
            provider.meta.as_mut().unwrap().api_format = Some(format.into());
            let response = dispatch(&provider, "/v1/messages", true, false)
                .await
                .unwrap();
            assert_eq!(body(response).await, WINNER);
        }
    }
}

#[tokio::test]
async fn concurrent_wire_all_failed_preserves_upstream_error() {
    let upstream = upstream(2, |index| match index {
        0 => Reply::Json(503, "upstream unavailable".into(), 0),
        _ => Reply::Json(429, "rate limited".into(), 50),
    })
    .await;
    let provider = provider(&upstream.url, 2);
    match dispatch(&provider, "/v1/messages", false, false).await {
        Err(ProxyError::UpstreamError { status, body, .. }) => {
            assert_eq!(status, 503);
            assert_eq!(body.as_deref(), Some("upstream unavailable"));
        }
        _ => panic!("all failed replicas must return the original upstream error"),
    }
}

#[tokio::test]
async fn concurrent_wire_all_failed_retries_on_the_key_error_after_a_503() {
    for status in [401, 402, 403, 429] {
        let upstream = upstream(2, move |index| match index {
            0 => Reply::Json(503, "upstream unavailable".into(), 0),
            1 => Reply::Json(status, "key rejected".into(), 50),
            _ => Reply::Json(200, valid_body("secondary-key-winner"), 0),
        })
        .await;
        let mut provider = provider(&upstream.url, 2);
        provider.meta.as_mut().unwrap().api_key_pool = Some(
            serde_json::from_value(json!({
                "enabled": true, "strategy": "session",
                "keys": [{"id": "secondary", "apiKey": "secondary-key", "steps": 1}]
            }))
            .unwrap(),
        );

        let response = dispatch(&provider, "/v1/messages", false, false)
            .await
            .unwrap_or_else(|error| panic!("expected key retry after HTTP {status}: {error}"));
        assert!(body(response).await.contains("secondary-key-winner"));
        let seen = upstream.seen.lock().await;
        let keys: Vec<_> = seen
            .iter()
            .map(|request| request.headers["authorization"].to_str().unwrap())
            .collect();
        assert_eq!(
            keys,
            [
                "Bearer primary-key",
                "Bearer primary-key",
                "Bearer secondary-key",
                "Bearer secondary-key",
            ]
        );
    }
}

async fn wait_count(counter: &AtomicUsize, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while counter.load(Ordering::SeqCst) != count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn concurrent_wire_winner_cancels_pending_upstream_bodies() {
    for format in ["anthropic", "openai_chat"] {
        let upstream = upstream(3, |index| {
            if index == 2 {
                Reply::Json(200, valid_body("winner"), 50)
            } else {
                Reply::Held
            }
        })
        .await;
        let mut provider = provider(&upstream.url, 3);
        provider.meta.as_mut().unwrap().api_format = Some(format.into());
        dispatch(&provider, "/v1/messages", true, false)
            .await
            .unwrap();
        wait_count(&upstream.held, 2).await;
        wait_count(&upstream.dropped, 2).await;
    }
}

#[tokio::test]
async fn concurrent_wire_client_cancellation_cancels_every_upstream_body() {
    for format in ["anthropic", "openai_chat"] {
        let upstream = upstream(3, |_| Reply::Held).await;
        let mut provider = provider(&upstream.url, 3);
        provider.meta.as_mut().unwrap().api_format = Some(format.into());
        let request =
            tokio::spawn(async move { dispatch(&provider, "/v1/messages", true, false).await });
        wait_count(&upstream.held, 3).await;
        request.abort();
        assert!(request.await.err().unwrap().is_cancelled());
        wait_count(&upstream.dropped, 3).await;
    }
}
