//! Actual transport regressions for the in-memory upstream activity list.

use super::*;
use crate::proxy::upstream_request_log::{snapshot, UpstreamRequestLog, UpstreamRequestStatus};

const FIRST: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"live-winner\"}}\n\n";
const LAST: &str = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
const ERROR: &str = "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"private upstream response\"}}\n\n";

pub(super) fn logs_for(provider_id: &str) -> Vec<UpstreamRequestLog> {
    snapshot()
        .logs
        .into_iter()
        .filter(|row| row.provider_id == provider_id)
        .collect()
}

async fn wait_logs(
    provider_id: &str,
    count: usize,
    ready: impl Fn(&[UpstreamRequestLog]) -> bool,
) -> Vec<UpstreamRequestLog> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let rows = logs_for(provider_id);
            if rows.len() == count && ready(&rows) {
                break rows;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("activity rows did not settle: {:?}", logs_for(provider_id)))
}

fn terminal(row: &UpstreamRequestLog) -> bool {
    matches!(
        row.status,
        UpstreamRequestStatus::Success
            | UpstreamRequestStatus::Failed
            | UpstreamRequestStatus::Cancelled
    )
}

#[tokio::test]
async fn upstream_logs_keep_original_session_across_turns_and_rotated_replicas() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let upstream = upstream(3, |_| Reply::Json(200, valid_body("ok"), 5)).await;
    let mut provider = provider(&upstream.url, 3);
    provider.meta.as_mut().unwrap().session_id_rotation = Some(SessionIdRotation {
        enabled: true,
        max_calls: NonZeroU32::new(1).unwrap(),
    });
    for _ in 0..2 {
        let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
        forwarder.session_id = "original-session".into();
        forwarder.session_client_provided = true;
        let app = AppType::Claude;
        let method = http::Method::POST;
        let adapter = get_adapter(&app).unwrap();
        let headers = HeaderMap::new();
        let extensions = Extensions::new();
        let attempt = Attempt {
            app_type: &app,
            method: &method,
            provider: &provider,
            provider_proxy: provider.proxy_url(&app),
            endpoint: "/v1/messages",
            headers: &headers,
            extensions: &extensions,
            adapter: adapter.as_ref(),
        };
        let mut steps = crate::proxy::forwarder::session_rotation::SessionRotationSteps::default();
        let mut format = None;
        let (response, _, _) = forwarder.forward(
            &attempt,
            json!({"model": "test-model", "max_tokens": 128, "messages": [{"role": "user", "content": "hello"}], "metadata": {"session_id": "original-session"}}),
            None, &mut steps, &mut format,
        ).await.unwrap();
        assert!(body(response).await.contains("ok"));
    }
    let rows = wait_logs(&provider.id, 6, |rows| rows.iter().all(terminal)).await;
    assert!(rows
        .iter()
        .all(|row| row.session_id.as_deref() == Some("original-session")));
    let turns: std::collections::HashSet<_> =
        rows.iter().map(|row| &row.request_group_id).collect();
    assert_eq!(turns.len(), 2);
    let wire = upstream.seen.lock().await;
    assert!(wire
        .iter()
        .any(|request| request.body["metadata"]["session_id"] != "original-session"));
}

#[tokio::test]
async fn upstream_logs_wire_visible_before_headers_with_one_row_per_replica() {
    for format in ["anthropic", "openai_chat"] {
        let arrived = Arc::new(AtomicUsize::new(0));
        let release_headers = Arc::new(tokio::sync::Semaphore::new(0));
        let app = axum::Router::new().fallback({
            let arrived = arrived.clone();
            let release_headers = release_headers.clone();
            move |request: axum::extract::Request| {
                let arrived = arrived.clone();
                let release_headers = release_headers.clone();
                async move {
                    axum::body::to_bytes(request.into_body(), 1024 * 1024)
                        .await
                        .unwrap();
                    arrived.fetch_add(1, Ordering::SeqCst);
                    let _permit = release_headers.acquire().await.unwrap();
                    (
                        [(http::header::CONTENT_TYPE, "application/json")],
                        valid_body("headers-released"),
                    )
                        .into_response()
                }
            }
        });
        let url = serve_upstream(app).await;
        let mut provider = provider(&url, 3);
        provider.meta.as_mut().unwrap().api_format = Some(format.into());
        provider.meta.as_mut().unwrap().api_key_pool = Some(
            serde_json::from_value(json!({
                "enabled": true, "primaryName": "Pending key remark", "keys": []
            }))
            .unwrap(),
        );
        let provider_id = provider.id.clone();
        let task = tokio::spawn(async move {
            dispatch(&provider, "/v1/messages?api_key=primary-key", false, false).await
        });
        wait_count(&arrived, 3).await;
        let pending = wait_logs(&provider_id, 3, |rows| {
            rows.iter()
                .all(|row| row.status == UpstreamRequestStatus::Sending)
        })
        .await;
        let group_ids: std::collections::HashSet<_> =
            pending.iter().map(|row| &row.request_group_id).collect();
        let batch_ids: std::collections::HashSet<_> =
            pending.iter().map(|row| &row.batch_id).collect();
        let ids: std::collections::HashSet<_> = pending.iter().map(|row| &row.id).collect();
        let mut indices: Vec<_> = pending.iter().map(|row| row.replica_index).collect();
        indices.sort_unstable();
        assert_eq!(group_ids.len(), 1);
        assert_eq!(batch_ids.len(), 1);
        assert_eq!(ids.len(), 3);
        assert_eq!(indices, [1, 2, 3]);
        for row in &pending {
            assert_eq!(row.api_key_name.as_deref(), Some("Pending key remark"));
            assert_eq!(row.replica_count, 3);
            assert_eq!(row.model, "test-model");
            assert_eq!(row.endpoint, "/messages");
            assert_eq!(row.target, url);
            assert_eq!(row.status_code, None);
            assert!(row.request_bytes > 0);
            assert_eq!(row.response_bytes, 0);
            assert!(!row.selected);
            assert_eq!(row.finished_at, None);
            assert_eq!(row.error, None);
        }
        let serialized = serde_json::to_string(&pending).unwrap();
        for private in ["primary-key", "client-model-session", "previous-response"] {
            assert!(!serialized.contains(private), "activity leaked {private}");
        }
        release_headers.add_permits(3);
        let response = task.await.unwrap().unwrap();
        assert!(body(response).await.contains("headers-released"));
        let complete = wait_logs(&provider_id, 3, |rows| rows.iter().all(terminal)).await;
        assert!(complete
            .iter()
            .all(|row| row.api_key_name.as_deref() == Some("Pending key remark")));
        assert_eq!(complete.iter().filter(|row| row.selected).count(), 1);
        assert_eq!(
            complete.iter().find(|row| row.selected).unwrap().status,
            UpstreamRequestStatus::Success
        );
    }
}

#[tokio::test]
async fn upstream_logs_wire_receiving_then_success_counts_primed_bytes_once() {
    for format in ["anthropic", "openai_chat"] {
        let upstream = upstream(3, |index| {
            if index == 0 {
                Reply::Sse(vec![FIRST, LAST], 40)
            } else {
                Reply::Held
            }
        })
        .await;
        let mut provider = provider(&upstream.url, 3);
        provider.meta.as_mut().unwrap().api_format = Some(format.into());
        let response = dispatch(&provider, "/v1/messages", true, false)
            .await
            .unwrap();
        let before_read = logs_for(&provider.id);
        let winner = before_read.iter().find(|row| row.selected).unwrap();
        assert_eq!(winner.status, UpstreamRequestStatus::Receiving);
        assert_eq!(winner.status_code, Some(200));
        assert_eq!(winner.response_bytes, FIRST.len() as u64);
        assert_eq!(winner.finished_at, None);
        assert_eq!(body(response).await, format!("{FIRST}{LAST}"));
        let complete = wait_logs(&provider.id, 3, |rows| rows.iter().all(terminal)).await;
        let winner = complete.iter().find(|row| row.selected).unwrap();
        assert_eq!(winner.status, UpstreamRequestStatus::Success);
        assert_eq!(winner.response_bytes, (FIRST.len() + LAST.len()) as u64);
        assert!(winner.finished_at.is_some());
        assert!(winner.error.is_none());
        assert_eq!(
            complete
                .iter()
                .filter(|row| row.status == UpstreamRequestStatus::Cancelled && !row.selected)
                .count(),
            2
        );
        wait_count(&upstream.dropped, 2).await;
    }
}

#[tokio::test]
async fn upstream_logs_wire_fast_failure_cannot_overwrite_selected_success() {
    for format in ["anthropic", "openai_chat"] {
        let private_error = "private request prompt primary-key client-model-session";
        let upstream = upstream(3, move |index| match index {
            0 => Reply::Json(503, private_error.into(), 0),
            1 => Reply::Json(200, valid_body("live-winner"), 35),
            _ => Reply::Held,
        })
        .await;
        let mut provider = provider(&upstream.url, 3);
        provider.meta.as_mut().unwrap().api_format = Some(format.into());
        provider.meta.as_mut().unwrap().api_key_pool = Some(
            serde_json::from_value(json!({
                "enabled": true, "primaryName": "Race key remark", "keys": []
            }))
            .unwrap(),
        );
        let response = dispatch(&provider, "/v1/messages", false, false)
            .await
            .unwrap();
        assert!(body(response).await.contains("live-winner"));
        let rows = wait_logs(&provider.id, 3, |rows| rows.iter().all(terminal)).await;
        assert!(rows
            .iter()
            .all(|row| row.api_key_name.as_deref() == Some("Race key remark")));
        assert_eq!(rows.iter().filter(|row| row.selected).count(), 1);
        assert!(rows
            .iter()
            .any(|row| row.status == UpstreamRequestStatus::Failed
                && row.status_code == Some(503)
                && !row.selected));
        assert!(rows
            .iter()
            .any(|row| row.status == UpstreamRequestStatus::Success
                && row.status_code == Some(200)
                && row.selected));
        assert!(rows
            .iter()
            .any(|row| row.status == UpstreamRequestStatus::Cancelled && !row.selected));
        let serialized = serde_json::to_string(&rows).unwrap();
        assert!(!serialized.contains(private_error));
        assert!(!serialized.contains("primary-key"));
        assert!(!serialized.contains("client-model-session"));
    }
}

#[tokio::test]
async fn upstream_logs_wire_client_abort_finishes_every_replica_as_cancelled() {
    for format in ["anthropic", "openai_chat"] {
        let upstream = upstream(3, |_| Reply::Held).await;
        let mut provider = provider(&upstream.url, 3);
        provider.meta.as_mut().unwrap().api_format = Some(format.into());
        let provider_id = provider.id.clone();
        let task =
            tokio::spawn(async move { dispatch(&provider, "/v1/messages", true, false).await });
        wait_count(&upstream.held, 3).await;
        let waiting = wait_logs(&provider_id, 3, |rows| {
            rows.iter().all(|row| {
                row.status == UpstreamRequestStatus::Receiving && row.status_code == Some(200)
            })
        })
        .await;
        assert!(waiting.iter().all(|row| !row.selected));
        task.abort();
        assert!(task.await.err().unwrap().is_cancelled());
        let cancelled = wait_logs(&provider_id, 3, |rows| {
            rows.iter()
                .all(|row| row.status == UpstreamRequestStatus::Cancelled)
        })
        .await;
        assert!(cancelled
            .iter()
            .all(|row| row.finished_at.is_some() && !row.selected));
        wait_count(&upstream.dropped, 3).await;
    }
}

#[tokio::test]
async fn upstream_logs_wire_dropping_selected_stream_is_cancelled_until_eof() {
    for format in ["anthropic", "openai_chat"] {
        let upstream = upstream(1, |_| Reply::Sse(vec![FIRST, LAST], 100)).await;
        let mut provider = provider(&upstream.url, 1);
        provider.meta.as_mut().unwrap().api_format = Some(format.into());
        let response = dispatch(&provider, "/v1/messages", true, false)
            .await
            .unwrap();
        assert_eq!(
            logs_for(&provider.id)[0].status,
            UpstreamRequestStatus::Receiving
        );
        assert!(logs_for(&provider.id)[0].selected);
        drop(response);
        let rows = wait_logs(&provider.id, 1, |rows| {
            rows[0].status == UpstreamRequestStatus::Cancelled
        })
        .await;
        assert!(rows[0].selected);
        assert!(rows[0].finished_at.is_some());
        assert_eq!(rows[0].response_bytes, FIRST.len() as u64);
    }
}

#[tokio::test]
async fn upstream_logs_wire_http_200_validation_error_is_failed_not_success() {
    for format in ["anthropic", "openai_chat"] {
        let upstream = upstream(2, |index| {
            if index == 0 {
                Reply::Json(
                    200,
                    r#"{"error":{"message":"primary-key secret"}}"#.into(),
                    0,
                )
            } else {
                Reply::Json(200, valid_body("valid-response"), 35)
            }
        })
        .await;
        let mut provider = provider(&upstream.url, 2);
        provider.meta.as_mut().unwrap().api_format = Some(format.into());
        let response = dispatch(&provider, "/v1/messages", false, false)
            .await
            .unwrap();
        assert!(body(response).await.contains("valid-response"));
        let rows = wait_logs(&provider.id, 2, |rows| rows.iter().all(terminal)).await;
        let invalid = rows.iter().find(|row| !row.selected).unwrap();
        assert_eq!(invalid.status, UpstreamRequestStatus::Failed);
        assert_eq!(invalid.status_code, Some(200));
        assert!(invalid.error.is_some());
        let selected = rows.iter().find(|row| row.selected).unwrap();
        assert_eq!(selected.status, UpstreamRequestStatus::Success);
        assert!(!serde_json::to_string(&rows)
            .unwrap()
            .contains("primary-key"));
    }
}

#[tokio::test]
async fn upstream_logs_wire_error_after_stream_commit_remains_failed() {
    for format in ["anthropic", "openai_chat"] {
        let upstream = upstream(1, |_| Reply::Sse(vec![FIRST, ERROR], 20)).await;
        let mut provider = provider(&upstream.url, 1);
        provider.meta.as_mut().unwrap().api_format = Some(format.into());
        provider.meta.as_mut().unwrap().api_key_pool = Some(
            serde_json::from_value(json!({
                "enabled": true, "primaryName": "Failed stream key", "keys": []
            }))
            .unwrap(),
        );
        let response = dispatch(&provider, "/v1/messages", true, false)
            .await
            .unwrap();
        assert_eq!(body(response).await, format!("{FIRST}{ERROR}"));
        let rows = wait_logs(&provider.id, 1, |rows| {
            rows[0].status == UpstreamRequestStatus::Failed
        })
        .await;
        assert!(rows[0].selected);
        assert_eq!(rows[0].api_key_name.as_deref(), Some("Failed stream key"));
        assert_eq!(rows[0].status_code, Some(200));
        assert_eq!(rows[0].response_bytes, (FIRST.len() + ERROR.len()) as u64);
        assert!(rows[0].finished_at.is_some());
        assert!(!serde_json::to_string(&rows)
            .unwrap()
            .contains("private upstream response"));
    }
}

#[tokio::test]
async fn upstream_logs_wire_body_io_failure_after_commit_is_failed() {
    for format in ["anthropic", "openai_chat"] {
        let app = axum::Router::new().fallback(|| async {
            let chunks = futures::stream::once(async {
                Ok::<_, std::io::Error>(Bytes::from_static(FIRST.as_bytes()))
            })
            .chain(futures::stream::once(async {
                tokio::time::sleep(Duration::from_millis(40)).await;
                Err::<Bytes, _>(std::io::Error::other("private upstream connection error"))
            }));
            (
                [(http::header::CONTENT_TYPE, "text/event-stream")],
                axum::body::Body::from_stream(chunks),
            )
                .into_response()
        });
        let url = serve_upstream(app).await;
        let mut provider = provider(&url, 1);
        provider.meta.as_mut().unwrap().api_format = Some(format.into());
        provider.meta.as_mut().unwrap().api_key_pool = Some(
            serde_json::from_value(json!({
                "enabled": true, "primaryName": "Disconnected stream key", "keys": []
            }))
            .unwrap(),
        );
        let response = dispatch(&provider, "/v1/messages", true, false)
            .await
            .unwrap();
        assert!(response.bytes_with_limit(1024 * 1024).await.is_err());
        let rows = wait_logs(&provider.id, 1, |rows| {
            rows[0].status == UpstreamRequestStatus::Failed
        })
        .await;
        assert!(rows[0].selected);
        assert_eq!(
            rows[0].api_key_name.as_deref(),
            Some("Disconnected stream key")
        );
        assert_eq!(rows[0].status_code, Some(200));
        assert!(rows[0].finished_at.is_some());
        assert!(!serde_json::to_string(&rows)
            .unwrap()
            .contains("private upstream connection error"));
    }
}

#[tokio::test]
async fn upstream_logs_wire_retries_keep_group_but_create_distinct_batches() {
    let upstream = upstream(1, |_| Reply::Json(200, valid_body("retry-result"), 0)).await;
    let provider = provider(&upstream.url, 1);
    let _ = rustls::crypto::ring::default_provider().install_default();
    let forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    let group_id = forwarder.upstream_request_group_id.clone();
    let app = AppType::Claude;
    let method = http::Method::POST;
    let headers = HeaderMap::new();
    let extensions = Extensions::new();
    let adapter = get_adapter(&app).unwrap();
    let attempt = Attempt {
        app_type: &app,
        method: &method,
        provider: &provider,
        provider_proxy: provider.proxy_url(&app),
        endpoint: "/v1/messages",
        headers: &headers,
        extensions: &extensions,
        adapter: adapter.as_ref(),
    };
    let request = json!({
        "model": "test-model", "stream": false,
        "messages": [{"role": "user", "content": "hello"}]
    });
    let mut steps = super::super::super::session_rotation::SessionRotationSteps::default();
    let mut format = None;
    for _ in 0..2 {
        let response = forwarder
            .forward(&attempt, request.clone(), None, &mut steps, &mut format)
            .await
            .unwrap()
            .0;
        assert!(body(response).await.contains("retry-result"));
    }
    let same_request = wait_logs(&provider.id, 2, |rows| rows.iter().all(terminal)).await;
    assert!(same_request
        .iter()
        .all(|row| row.request_group_id == group_id));
    assert_ne!(same_request[0].id, same_request[1].id);
    assert_ne!(same_request[0].batch_id, same_request[1].batch_id);
    let resent_response = dispatch(&provider, "/v1/messages", false, false)
        .await
        .unwrap();
    body(resent_response).await;
    let resent = wait_logs(&provider.id, 3, |rows| rows.iter().all(terminal)).await;
    assert_eq!(
        resent
            .iter()
            .filter(|row| row.request_group_id == group_id)
            .count(),
        2
    );
    assert_eq!(upstream.seen.lock().await.len(), 3);
}
