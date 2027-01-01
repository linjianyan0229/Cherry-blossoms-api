//! Codex Responses regressions against concurrent, real upstream connections.

use super::*;

const CREATED: &str = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"not-output\",\"status\":\"in_progress\"}}\n\n";
const ITEM: &str = "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n";
const OUTPUT: &str = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"healthy-winner\"}\n\n";
const COMPLETED: &str = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"healthy-winner\",\"status\":\"completed\",\"output\":[]}}\n\n";
const FAILED: &str = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"upstream_error\",\"message\":\"Upstream service temporarily unavailable\"}}}\n\n";

fn codex_provider(url: &str, count: u32) -> Provider {
    let mut provider = provider(url, count);
    provider.settings_config = json!({
        "auth": {"OPENAI_API_KEY": "primary-key"},
        "config": format!("model_provider = \"custom\"\n[model_providers.custom]\nname = \"custom\"\nbase_url = \"{url}/v1\"\nwire_api = \"responses\"\n")
    });
    provider.meta.as_mut().unwrap().api_format = Some("openai_responses".into());
    provider
}

async fn codex_dispatch(provider: &Provider) -> Result<ProxyResponse, ProxyError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    forwarder.session_id = "codex-original-session".into();
    forwarder.session_client_provided = true;
    let app = AppType::Codex;
    let method = http::Method::POST;
    let headers = HeaderMap::from_iter([(
        http::HeaderName::from_static("session_id"),
        HeaderValue::from_static("codex-original-session"),
    )]);
    let adapter = get_adapter(&app).unwrap();
    let attempt = Attempt {
        app_type: &app,
        method: &method,
        provider,
        provider_proxy: provider.proxy_url(&app),
        endpoint: "/v1/responses",
        headers: &headers,
        extensions: &Extensions::new(),
        adapter: adapter.as_ref(),
    };
    forwarder
        .forward(
            &attempt,
            json!({"model": "test-model", "stream": true, "input": "hello"}),
            None,
            &mut super::super::super::session_rotation::SessionRotationSteps::default(),
            &mut None,
        )
        .await
        .map(|result| result.0)
}

#[tokio::test]
async fn concurrent_regression_codex_empty_output_item_cannot_beat_healthy_replica() {
    let upstream = upstream(2, |index| {
        if index == 0 {
            Reply::Sse(vec![CREATED, ITEM, FAILED], 5)
        } else {
            Reply::Sse(vec![CREATED, OUTPUT, COMPLETED], 30)
        }
    })
    .await;
    let provider = codex_provider(&upstream.url, 2);
    let response = codex_dispatch(&provider).await.unwrap();
    assert_eq!(
        body(response).await,
        format!("{CREATED}{OUTPUT}{COMPLETED}")
    );
}

#[tokio::test]
async fn concurrent_regression_codex_error_in_buffered_output_chunk_cannot_win() {
    let rejected = Bytes::from(format!("{OUTPUT}{FAILED}"));
    let upstream = upstream(2, move |index| {
        if index == 0 {
            Reply::Bytes(vec![rejected.clone()], None, 0)
        } else {
            Reply::Sse(vec![OUTPUT, COMPLETED], 30)
        }
    })
    .await;
    let provider = codex_provider(&upstream.url, 2);
    let response = codex_dispatch(&provider).await.unwrap();
    assert_eq!(body(response).await, format!("{OUTPUT}{COMPLETED}"));
}

#[tokio::test]
async fn concurrent_regression_codex_service_errors_keep_upstream_classification() {
    for (code, status) in [("upstream_error", 502), ("gateway_concurrency_limit", 429)] {
        let failure = Bytes::from(format!(
            "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"status\":\"failed\",\"error\":{{\"code\":\"{code}\",\"message\":\"Upstream service temporarily unavailable\"}}}}}}\n\n"
        ));
        let upstream = upstream(5, move |_| Reply::Bytes(vec![failure.clone()], None, 0)).await;
        let provider = codex_provider(&upstream.url, 5);
        let error = match codex_dispatch(&provider).await {
            Ok(_) => panic!("an upstream failure cannot win"),
            Err(error) => error,
        };
        assert_eq!(
            crate::proxy::error_mapper::map_proxy_error_to_status(&error),
            status
        );
        assert!(
            matches!(error, ProxyError::UpstreamError { body: Some(body), .. }
            if body.contains(code) && body.contains("Upstream service temporarily unavailable"))
        );
        assert_eq!(upstream.seen.lock().await.len(), 5);
    }
}

#[tokio::test]
async fn concurrent_regression_codex_complete_chunk_with_done_replays_exact_bytes() {
    let wire = format!("{CREATED}{OUTPUT}{COMPLETED}data: [DONE]\n\n");
    let payload = Bytes::from(wire.clone());
    let upstream = upstream(3, move |_| Reply::Bytes(vec![payload.clone()], None, 0)).await;
    let provider = codex_provider(&upstream.url, 3);
    let response = codex_dispatch(&provider).await.unwrap();
    assert_eq!(body(response).await, wire);
    let rows = super::upstream_logs::logs_for(&provider.id);
    assert_eq!(rows.iter().filter(|row| row.selected).count(), 1);
    assert_eq!(
        rows.iter()
            .filter(|row| row.status
                == crate::proxy::upstream_request_log::UpstreamRequestStatus::Success)
            .count(),
        1
    );
}

#[tokio::test]
async fn concurrent_regression_codex_tools_reasoning_and_empty_completed_can_win() {
    for output in [
        r#"{"type":"response.function_call_arguments.delta","delta":"{\"path\":"}"#,
        r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"call_1","name":"read_file","arguments":""}}"#,
        r#"{"type":"response.reasoning_summary_text.delta","delta":"thinking"}"#,
    ] {
        let wire = format!("data: {output}\n\n{COMPLETED}");
        let payload = Bytes::from(wire.clone());
        let upstream = upstream(2, move |index| {
            if index == 0 {
                Reply::Bytes(vec![payload.clone()], None, 5)
            } else {
                Reply::Held
            }
        })
        .await;
        let provider = codex_provider(&upstream.url, 2);
        let response = codex_dispatch(&provider).await.unwrap();
        assert_eq!(body(response).await, wire);
        wait_count(&upstream.dropped, 1).await;
    }
    let upstream = upstream(2, |index| {
        if index == 0 {
            Reply::Sse(vec![CREATED, COMPLETED], 5)
        } else {
            Reply::Held
        }
    })
    .await;
    let provider = codex_provider(&upstream.url, 2);
    assert_eq!(
        body(codex_dispatch(&provider).await.unwrap()).await,
        format!("{CREATED}{COMPLETED}")
    );
}

#[tokio::test]
async fn concurrent_regression_codex_committed_stream_never_splices_other_replica() {
    let upstream = upstream(2, |index| {
        if index == 0 {
            Reply::Sse(vec![OUTPUT, FAILED], 5)
        } else {
            Reply::Sse(vec![CREATED, COMPLETED], 100)
        }
    })
    .await;
    let provider = codex_provider(&upstream.url, 2);
    let response = codex_dispatch(&provider).await.unwrap();
    // Failure after actual output remains the selected stream's failure. A
    // different response ID cannot safely replace an already visible response.
    assert_eq!(body(response).await, format!("{OUTPUT}{FAILED}"));
    let rows = super::upstream_logs::logs_for(&provider.id);
    assert_eq!(rows.iter().filter(|row| row.selected).count(), 1);
    assert_eq!(
        rows.iter()
            .filter(|row| row.selected
                && row.status == crate::proxy::upstream_request_log::UpstreamRequestStatus::Failed)
            .count(),
        1
    );
}
