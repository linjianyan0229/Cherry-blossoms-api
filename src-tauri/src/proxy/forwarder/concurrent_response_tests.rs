//! Keep response selection independent of how transports group SSE frames.

use super::*;

fn one_chunk(body: &str) -> ProxyResponse {
    let headers = HeaderMap::from_iter([(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    )]);
    ProxyResponse::streamed(
        StatusCode::OK,
        headers,
        futures::stream::iter([Ok(Bytes::copy_from_slice(body.as_bytes()))]),
    )
}

#[tokio::test]
async fn concurrent_response_output_and_done_in_one_chunk_remain_valid() {
    let forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\ndata: [DONE]\n\n";
    let response = forwarder
        .validate_concurrent_success_response(one_chunk(body), true)
        .await
        .expect("a terminal after valid output must not invalidate that output");
    assert_eq!(
        response.bytes_with_limit(4096).await.unwrap().as_ref(),
        body.as_bytes()
    );
}

#[tokio::test]
async fn concurrent_response_done_without_output_cannot_win() {
    let forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    for body in [
        "data: [DONE]\n\n",
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\ndata: [DONE]\n\n",
    ] {
        assert!(forwarder
            .validate_concurrent_success_response(one_chunk(body), true)
            .await
            .is_err());
    }
}

#[tokio::test]
async fn concurrent_response_buffered_failure_wins_over_output_and_done() {
    let forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\ndata: {\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"retry later\"}}\n\ndata: [DONE]\n\n";
    assert!(matches!(
        forwarder
            .validate_concurrent_success_response(one_chunk(body), true)
            .await,
        Err(ProxyError::UpstreamError { status: 429, .. })
    ));
}

#[tokio::test]
async fn concurrent_response_gemini_tool_output_commits_before_eof() {
    let forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    let body = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"lookup\",\"args\":{}}}]}}]}\n\n";
    let response = ProxyResponse::streamed(
        StatusCode::OK,
        HeaderMap::from_iter([(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        )]),
        futures::StreamExt::chain(
            futures::stream::iter([Ok(Bytes::from_static(body.as_bytes()))]),
            futures::stream::pending(),
        ),
    );
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        forwarder.validate_concurrent_success_response(response, true),
    )
    .await
    .expect("a Gemini tool call is productive output before stream completion");
    assert!(result.is_ok());
}
