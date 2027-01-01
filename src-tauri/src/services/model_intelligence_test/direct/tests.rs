use super::*;
use axum::{body::Body, extract::State, routing::post, Json, Router};
use bytes::Bytes;
use std::sync::{Arc, Mutex};

fn provider(config: &str) -> Provider {
    Provider::with_id(
        "p".into(),
        "provider".into(),
        json!({"config":config}),
        None,
    )
}

fn snapshot(url: String) -> TestSnapshot {
    TestSnapshot {
        config: crate::provider::ModelIntelligenceTest {
            enabled: true,
            models: vec!["selected-model".into()],
            interval_hours: 1.0,
            reasoning_effort: Some("high".into()),
        },
        url,
        proxy_url: None,
        headers: provider_headers(&provider("")).unwrap(),
        primary_key: "primary-candy-secret".into(),
        keys: vec![crate::provider::ApiKeyCandidate {
            id: "secondary".into(),
            name: Some("linuxdo".into()),
            api_key: "secondary-candy-secret".into(),
            steps: 1,
            weight_tenths: 10,
        }],
        secrets: vec![
            "primary-candy-secret".into(),
            "secondary-candy-secret".into(),
        ],
        fingerprint: "test".into(),
    }
}

fn output(text: &str, phase: Option<&str>) -> Value {
    let mut item =
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]});
    if let Some(phase) = phase {
        item["phase"] = json!(phase);
    }
    item
}

fn completed(items: Vec<Value>) -> Value {
    json!({"type":"response.completed","response":{"status":"completed","output":items,"usage":{"input_tokens":18,"output_tokens":5}}})
}

fn frame(value: Value) -> String {
    format!("data: {value}\r\n\r\n")
}

#[derive(Clone)]
struct Server {
    seen: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
    status: http::StatusCode,
    chunks: Vec<Vec<u8>>,
    delay: Duration,
    location: Option<String>,
}

impl Server {
    fn body(body: String) -> Self {
        Self {
            seen: Default::default(),
            status: http::StatusCode::OK,
            chunks: vec![body.into_bytes()],
            delay: Duration::ZERO,
            location: None,
        }
    }
}

async fn respond(
    State(server): State<Server>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> http::Response<Body> {
    server.seen.lock().unwrap().push((headers, body));
    let mut response = http::Response::builder()
        .status(server.status)
        .header(CONTENT_TYPE, "text/event-stream");
    if let Some(location) = server.location {
        response = response.header("location", location);
    }
    let chunks = futures::stream::iter(server.chunks).then(move |chunk| async move {
        if !server.delay.is_zero() {
            tokio::time::sleep(server.delay).await;
        }
        Ok::<_, std::io::Error>(Bytes::from(chunk))
    });
    response.body(Body::from_stream(chunks)).unwrap()
}

async fn serve(server: Server) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/v1/responses", post(respond))
        .with_state(server);
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}/v1/responses"), handle)
}

#[test]
fn headers_use_only_selected_provider_and_preserve_custom_identity() {
    let p = provider(
        r#"model_provider = "chosen"
[model_providers.other.http_headers]
x-other-secret = "never"
[model_providers.chosen.http_headers]
x-vendor-key = "primary-candy-secret"
User-Agent = "custom-codex-app"
authorization = "Bearer unrelated"
content-type = "application/not-json"
"#,
    );
    let headers = provider_headers(&p).unwrap();
    assert_eq!(headers["originator"], "codex_desktop");
    assert_eq!(headers["version"], CODEX_OAUTH_CLIENT_VERSION);
    assert_eq!(headers[USER_AGENT], "custom-codex-app");
    assert_eq!(headers["x-vendor-key"], "primary-candy-secret");
    assert_eq!(headers[CONTENT_TYPE], "application/json");
    assert_eq!(headers[ACCEPT], "text/event-stream");
    assert_eq!(headers[ACCEPT_ENCODING], "identity");
    assert!(!headers.contains_key("x-other-secret"));
    assert!(!headers.contains_key("authorization"));
}

#[test]
fn env_header_resolves_only_explicit_variable_and_errors_do_not_include_values() {
    let name = "CC_SWITCH_TEST_CANDY_ENV_HEADER_20261205";
    let value = "process-test-value";
    let _environment = crate::test_support::EnvVars::new().set(name, value);
    let config = format!(
        "model_provider = 'chosen'\n[model_providers.chosen.env_http_headers]\nx-env = {}\n",
        serde_json::to_string(name).unwrap()
    );
    assert_eq!(
        provider_headers(&provider(&config)).unwrap()["x-env"],
        value
    );
    let bad = provider("model_provider = 'chosen'\n[model_providers.chosen.env_http_headers]\nx-env = 'CC_SWITCH_TEST_NONEXISTENT_CANDY_HEADER_163729'\n");
    assert_eq!(
        provider_headers(&bad).unwrap_err(),
        "供应商请求头引用的环境变量不可用"
    );
    let mut local = provider(&config);
    local.settings_config["env"] = json!({(name): "provider-local-value"});
    assert_eq!(
        provider_headers(&local).unwrap()["x-env"],
        "provider-local-value"
    );
}

#[tokio::test]
async fn refuses_to_send_benchmark_back_to_own_proxy_listener() {
    let server = Server::body(frame(completed(vec![output("21", None)])));
    let seen = server.seen.clone();
    let (url, handle) = serve(server).await;
    let port = url::Url::parse(&url).unwrap().port().unwrap();
    let _registration =
        crate::proxy::http_client::register_active_proxy_listener("127.0.0.1", port);
    let error = ApiClient::production(&url, None)
        .unwrap()
        .test(&snapshot(url), 0, "s", "challenge")
        .await
        .unwrap_err();
    handle.abort();
    assert!(error.contains("自身代理"));
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn completed_output_supersedes_all_preceding_text_and_content_parts() {
    let mut collector = Collector::default();
    collector.item(
        0,
        &json!({"type":"message","role":"assistant","content":[
            {"type":"output_text","text":"2"},
            {"type":"output_text","text":"1"}
        ]}),
    );
    collector.item(1, &output("21", Some("final_answer")));
    let answer = collector
        .complete(&completed(vec![output("22", None)])["response"], true)
        .unwrap();
    assert_eq!(answer.text, "22");

    let mut collector = Collector::default();
    collector.item(
        0,
        &json!({"type":"message","role":"assistant","content":[
            {"type":"output_text","text":"2"},
            {"type":"output_text","text":"1"}
        ]}),
    );
    collector.item(0, &output("22", None));
    assert_eq!(
        collector
            .complete(&json!({"status":"completed"}), true)
            .unwrap()
            .text,
        "22"
    );
}

#[test]
fn separate_assistant_messages_cannot_merge_into_a_correct_answer() {
    for phase in [None, Some("final_answer")] {
        let mut collector = Collector::default();
        let answer = collector
            .complete(
                &completed(vec![output("2", phase), output("1", phase)])["response"],
                true,
            )
            .unwrap();
        assert_eq!(answer.text, "2\n1");
        assert!(answer.text.trim().parse::<u64>().is_err());
    }
}

#[test]
fn terminal_empty_refusal_and_commentary_never_accept_prior_correct_deltas() {
    for items in [
        vec![],
        vec![json!({"type":"reasoning","summary":[{"text":"21"}]})],
        vec![
            json!({"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"cannot answer"}]}),
        ],
        vec![output("21", Some("commentary"))],
        vec![output("21", Some("analysis"))],
    ] {
        let mut collector = Collector::default();
        collector
            .event(&frame(
                json!({"type":"response.output_text.delta","delta":"21"}),
            ))
            .unwrap();
        assert!(collector
            .complete(&completed(items)["response"], true)
            .is_err());
    }
    let mut collector = Collector::default();
    collector.item(0, &output("21", Some("commentary")));
    assert!(collector
        .complete(&json!({"status":"completed"}), true)
        .is_err());
}

#[tokio::test]
async fn wire_request_uses_selected_key_and_codex_body_without_answer_leak() {
    let server = Server::body(frame(completed(vec![output("21", Some("final_answer"))])));
    let seen = server.seen.clone();
    let (url, handle) = serve(server).await;
    let mut snapshot = snapshot(url.clone());
    snapshot.headers.insert(
        "x-vendor-key",
        HeaderValue::from_static("primary-candy-secret"),
    );
    snapshot.headers.insert(
        "x-vendor-token",
        HeaderValue::from_static("Token primary-candy-secret"),
    );
    snapshot.headers.insert(
        "x-tenant",
        HeaderValue::from_static("prefix-primary-candy-secret"),
    );
    let answer = ApiClient::production(&url, None)
        .unwrap()
        .test(
            &snapshot,
            0,
            "test-session-1",
            "independent Dubias challenge",
        )
        .await
        .unwrap();
    handle.abort();
    assert_eq!(answer.text, "21");
    assert_eq!(answer.input_tokens, Some(18));
    assert_eq!(answer.output_tokens, Some(5));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let (headers, body) = &seen[0];
    assert_eq!(headers["authorization"], "Bearer secondary-candy-secret");
    assert_eq!(headers["x-vendor-key"], "secondary-candy-secret");
    assert_eq!(headers["x-vendor-token"], "Token secondary-candy-secret");
    assert_eq!(headers["x-tenant"], "prefix-primary-candy-secret");
    for header in [
        "session_id",
        "session-id",
        "thread-id",
        "x-client-request-id",
    ] {
        assert_eq!(headers[header], "test-session-1");
    }
    assert_eq!(headers["x-codex-window-id"], "test-session-1:0");
    assert_eq!(body["model"], "selected-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["tools"], json!([]));
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["parallel_tool_calls"], true);
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(body["prompt_cache_key"], "test-session-1");
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    let question = body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert_eq!(question, "independent Dubias challenge");
    assert!(!body.to_string().contains("candy-secret"));
}

#[tokio::test]
async fn split_utf8_sse_deduplicates_text_and_prefers_final_answer() {
    let body = [
        frame(json!({"type":"response.reasoning_text.delta","delta":"21"})),
        frame(json!({"type":"response.output_item.added","output_index":0,"item":output("先计算", Some("commentary"))})),
        frame(json!({"type":"response.output_item.added","output_index":1,"item":output("", Some("final_answer"))})),
        frame(json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"2"})),
        frame(json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"1"})),
        frame(json!({"type":"response.output_text.done","output_index":1,"content_index":0,"text":"21"})),
        frame(json!({"type":"response.output_item.done","output_index":1,"item":output("21", Some("final_answer"))})),
        format!("data:{}", json!({"type":"response.completed","response":{"status":"completed"}})),
    ].concat();
    let mut server = Server::body(String::new());
    server.chunks = body.as_bytes().chunks(1).map(<[u8]>::to_vec).collect();
    let (url, handle) = serve(server).await;
    let answer = ApiClient::production(&url, None)
        .unwrap()
        .test(&snapshot(url), 0, "s", "challenge")
        .await
        .unwrap();
    handle.abort();
    assert_eq!(answer.text, "21");
}

#[tokio::test]
async fn accepts_completed_json_and_omits_unconfigured_reasoning() {
    let server = Server::body(completed(vec![output("21", None)])["response"].to_string());
    let seen = server.seen.clone();
    let (url, handle) = serve(server).await;
    let mut snapshot = snapshot(url.clone());
    snapshot.config.reasoning_effort = None;
    let answer = ApiClient::production(&url, None)
        .unwrap()
        .test(&snapshot, 0, "s", "challenge")
        .await
        .unwrap();
    handle.abort();
    assert_eq!(answer.text, "21");
    assert!(seen.lock().unwrap()[0].1.get("reasoning").is_none());
}

#[tokio::test]
async fn errors_and_incomplete_streams_never_accept_partial_correct_text_or_retry() {
    for tail in [
        String::new(),
        frame(json!({"type":"response.incomplete","response":{"status":"incomplete"}})),
        frame(
            json!({"type":"response.failed","response":{"error":{"message":"secondary-candy-secret rejected"}}}),
        ),
        frame(json!({"type":"error","message":"primary-candy-secret rejected"})),
        frame(json!({"type":"response.completed","response":{"status":"failed"}})),
        frame(
            json!({"type":"response.completed","error":{"message":"primary-candy-secret rejected"},"response":{"status":"completed","output":[output("21", None)]}}),
        ),
    ] {
        let server = Server::body(format!(
            "{}{}",
            frame(json!({"type":"response.output_text.delta","delta":"21"})),
            tail
        ));
        let seen = server.seen.clone();
        let (url, handle) = serve(server).await;
        let error = ApiClient::production(&url, None)
            .unwrap()
            .test(&snapshot(url), 0, "s", "challenge")
            .await
            .unwrap_err();
        handle.abort();
        assert!(!error.contains("candy-secret"));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn response_timeout_limits_body_reads_without_retry() {
    let mut server = Server::body(frame(completed(vec![output("21", None)])));
    server.delay = Duration::from_millis(200);
    let seen = server.seen.clone();
    let (url, handle) = serve(server).await;
    let mut api = ApiClient::production(&url, None).unwrap();
    api.request_timeout = Duration::from_millis(30);
    let error = api
        .test(&snapshot(url), 0, "s", "challenge")
        .await
        .unwrap_err();
    handle.abort();
    assert!(error.contains("超时"));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn redirects_are_not_followed_and_error_body_is_redacted() {
    let destination = Server::body(frame(completed(vec![output("21", None)])));
    let destination_seen = destination.seen.clone();
    let (destination_url, destination_handle) = serve(destination).await;
    let mut source =
        Server::body(json!({"error":{"message":"secondary-candy-secret move"}}).to_string());
    source.status = http::StatusCode::TEMPORARY_REDIRECT;
    source.location = Some(destination_url);
    let (url, handle) = serve(source).await;
    let error = ApiClient::production(&url, None)
        .unwrap()
        .test(&snapshot(url), 0, "s", "challenge")
        .await
        .unwrap_err();
    handle.abort();
    destination_handle.abort();
    assert!(error.contains("HTTP 307"));
    assert!(error.contains("[REDACTED]"));
    assert!(destination_seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejects_oversized_responses_and_reasoning_only_completion() {
    for body in [
        "x".repeat(MAX_RESPONSE_BYTES + 1),
        frame(completed(vec![
            json!({"type":"reasoning","summary":[{"type":"summary_text","text":"21"}]}),
        ])),
    ] {
        let (url, handle) = serve(Server::body(body)).await;
        assert!(ApiClient::production(&url, None)
            .unwrap()
            .test(&snapshot(url), 0, "s", "challenge")
            .await
            .is_err());
        handle.abort();
    }
}
