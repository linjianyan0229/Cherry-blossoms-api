//! Scoped races between prepared replicas of one model request.

use super::*;
use futures::{future::BoxFuture, stream::FuturesUnordered, FutureExt};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone)]
pub(super) struct PreparedReplica {
    pub(super) headers: http::HeaderMap,
    pub(super) body: Bytes,
    pub(super) opaque_state_request: Option<Value>,
    pub(super) api_key_failure: Option<super::api_key_pool::FailureContext>,
}

/// Poll all candidates once before selecting a winner. No task is detached:
/// dropping this future, or returning a winner, drops every remaining send and
/// response body as well. Subsequent readiness is handled by FuturesUnordered.
async fn first_valid_response<'a>(
    candidates: Vec<BoxFuture<'a, Result<ProxyResponse, ProxyError>>>,
    prefer_key_failure: bool,
) -> Result<ProxyResponse, ProxyError> {
    let mut candidates: Vec<_> = candidates.into_iter().map(Some).collect();
    let mut pending = FuturesUnordered::new();
    let mut selected_error = None;
    let mut retain_error = |error| {
        // A failed replica can expose a credential rejection even when a
        // different replica fails first. Keep it in case no replica succeeds.
        if selected_error.as_ref().is_none_or(|previous| {
            prefer_key_failure
                && super::api_key_pool::should_retry_on_next_key(&error)
                && !super::api_key_pool::should_retry_on_next_key(previous)
        }) {
            selected_error = Some(error);
        }
    };
    let mut winner = None;
    std::future::poll_fn(|cx| {
        for slot in &mut candidates {
            let candidate = slot.as_mut().expect("candidate has not been polled yet");
            match candidate.as_mut().poll(cx) {
                std::task::Poll::Ready(Ok(response)) => {
                    *slot = None;
                    if winner.is_none() {
                        winner = Some(response);
                    }
                }
                std::task::Poll::Ready(Err(error)) => {
                    *slot = None;
                    retain_error(error);
                }
                std::task::Poll::Pending => {}
            }
        }
        std::task::Poll::Ready(())
    })
    .await;

    if let Some(response) = winner {
        return Ok(response);
    }
    for candidate in candidates.into_iter().flatten() {
        pending.push(candidate);
    }
    while let Some(result) = pending.next().await {
        match result {
            Ok(response) => return Ok(response),
            Err(error) => retain_error(error),
        }
    }
    Err(selected_error.unwrap_or_else(|| {
        ProxyError::Internal("No concurrent request candidates were prepared".into())
    }))
}

fn observe_replica_failure(
    error: &ProxyError,
    has_api_key_failure: bool,
    observations: &std::sync::Mutex<Vec<(u16, Option<String>)>>,
    unauthorized: &AtomicBool,
) {
    let ProxyError::UpstreamError { status, .. } = error else {
        return;
    };
    if *status == http::StatusCode::UNAUTHORIZED.as_u16() {
        unauthorized.store(true, Ordering::Relaxed);
    }
    if !has_api_key_failure {
        return;
    }
    let mut observations = observations
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !observations
        .iter()
        .any(|(observed_status, _)| observed_status == status)
    {
        observations.push((*status, None));
    }
}

impl RequestForwarder {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_prepared_replicas(
        &self,
        url: &str,
        target_for_log: &str,
        method: &http::Method,
        extensions: &Extensions,
        replicas: Vec<PreparedReplica>,
        request_is_streaming: bool,
        preserve_exact_header_case: bool,
        codex_responses_to_anthropic: bool,
        resolved_claude_api_format: Option<&str>,
        deadline: Option<tokio::time::Instant>,
        quota_token: Option<&str>,
        quota_request_model: Option<&str>,
        client_headers: &http::HeaderMap,
        unauthorized: &AtomicBool,
        log_context: &super::super::upstream_request_log::UpstreamRequestContext,
    ) -> Result<ProxyResponse, ProxyError> {
        let concurrent = replicas.len() > 1;
        let budget = if request_is_streaming && !self.streaming_first_byte_timeout.is_zero() {
            self.streaming_first_byte_timeout
        } else if !self.non_streaming_timeout.is_zero() {
            self.non_streaming_timeout
        } else {
            std::time::Duration::from_secs(600)
        };
        let race_deadline = concurrent.then(|| {
            let configured = tokio::time::Instant::now() + budget;
            deadline.map(|at| at.min(configured)).unwrap_or(configured)
        });
        let api_key_failure = replicas
            .first()
            .and_then(|replica| replica.api_key_failure.clone());
        let failure_observations =
            Arc::new(std::sync::Mutex::new(Vec::<(u16, Option<String>)>::new()));
        let candidates = replicas
            .into_iter()
            .enumerate()
            .map(|(replica_index, replica)| {
                let failure_observations = failure_observations.clone();
                let has_api_key_failure = replica.api_key_failure.is_some();
                async move {
                    self.note_sent_api_key(
                        &log_context.provider_id,
                        log_context.api_key_name.as_deref(),
                    );
                    // Create the row when this actual upstream attempt starts,
                    // before waiting for a connection or response headers.
                    let guard = super::super::upstream_request_log::start(
                        log_context,
                        replica_index + 1,
                        replica.body.len(),
                    );
                    let candidate = async {
                        let response = self
                            .send_upstream(
                                url,
                                target_for_log,
                                method,
                                replica.headers,
                                extensions,
                                replica.body,
                                request_is_streaming,
                                preserve_exact_header_case,
                                deadline,
                            )
                            .await?;
                        let response = guard.observe_response(response);
                        if let Some(token) = quota_token {
                            super::super::codex_quota_protection::observe_response(
                                token,
                                client_headers,
                                quota_request_model,
                                response.headers(),
                            );
                        }
                        if response.status() == http::StatusCode::UNAUTHORIZED {
                            unauthorized.store(true, Ordering::Relaxed);
                        }
                        if !response.status().is_success() {
                            if replica.api_key_failure.is_some() {
                                let retry_after = response
                                    .headers()
                                    .get(http::header::RETRY_AFTER)
                                    .and_then(|value| value.to_str().ok())
                                    .map(str::to_owned);
                                failure_observations
                                    .lock()
                                    .unwrap_or_else(|error| error.into_inner())
                                    .push((response.status().as_u16(), retry_after));
                            }
                            return Err(upstream_error(response, race_deadline.or(deadline)).await?);
                        }
                        let response = self
                            .validate_success_response(
                                response,
                                request_is_streaming,
                                codex_responses_to_anthropic,
                                resolved_claude_api_format,
                                replica.opaque_state_request.as_ref(),
                                race_deadline.or(deadline),
                            )
                            .await?;
                        if concurrent {
                            self.validate_concurrent_success_response(
                                response,
                                request_is_streaming,
                            )
                            .await
                        } else {
                            Ok(response)
                        }
                    };
                    let result = if let Some(at) = race_deadline {
                        match tokio::time::timeout_at(at, candidate).await {
                            Ok(result) => result,
                            Err(_) => Err(ProxyError::Timeout(
                                "Concurrent upstream response deadline elapsed".into(),
                            )),
                        }
                    } else {
                        candidate.await
                    };
                    match result {
                        Ok(response) => Ok(guard.accept(response)),
                        Err(error) => {
                            observe_replica_failure(
                                &error,
                                has_api_key_failure,
                                failure_observations.as_ref(),
                                unauthorized,
                            );
                            guard.fail(&error);
                            Err(error)
                        }
                    }
                }
                .boxed()
            })
            .collect();
        let response = match first_valid_response(candidates, api_key_failure.is_some()).await {
            Ok(response) => {
                if let Some(context) = api_key_failure {
                    super::api_key_pool::observe_upstream_success(&context);
                }
                response
            }
            Err(error) => {
                if let (Some(context), ProxyError::UpstreamError { status, .. }) =
                    (api_key_failure.as_ref(), &error)
                {
                    let retry_after = failure_observations
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .iter()
                        .find(|(observed_status, _)| observed_status == status)
                        .and_then(|(_, retry_after)| retry_after.clone());
                    super::api_key_pool::observe_upstream_failure(
                        context,
                        *status,
                        retry_after.as_deref(),
                    );
                }
                return Err(error);
            }
        };
        response.mark_upstream_selected();
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::upstream_request_log::{self, UpstreamRequestContext, UpstreamRequestStatus};

    #[test]
    fn semantic_auth_failure_is_observed_by_the_key_pool() {
        let observations = std::sync::Mutex::new(Vec::new());
        let unauthorized = AtomicBool::new(false);
        let error = ProxyError::UpstreamError {
            status: http::StatusCode::UNAUTHORIZED.as_u16(),
            body: Some(r#"{"error":{"code":"invalid_api_key"}}"#.into()),
        };

        observe_replica_failure(&error, true, &observations, &unauthorized);

        assert!(unauthorized.load(Ordering::Relaxed));
        assert_eq!(
            *observations.lock().unwrap(),
            vec![(http::StatusCode::UNAUTHORIZED.as_u16(), None)]
        );
    }

    #[test]
    fn semantic_rate_limit_failure_is_observed_by_the_key_pool() {
        let observations = std::sync::Mutex::new(Vec::new());
        let unauthorized = AtomicBool::new(false);
        let error = ProxyError::UpstreamError {
            status: http::StatusCode::TOO_MANY_REQUESTS.as_u16(),
            body: Some(r#"{"error":{"code":"rate_limit_exceeded"}}"#.into()),
        };

        observe_replica_failure(&error, true, &observations, &unauthorized);

        assert!(!unauthorized.load(Ordering::Relaxed));
        assert_eq!(
            *observations.lock().unwrap(),
            vec![(http::StatusCode::TOO_MANY_REQUESTS.as_u16(), None)]
        );
    }

    #[tokio::test]
    async fn concurrent_regression_simultaneously_ready_replicas_only_complete_selected_winner() {
        let group = uuid::Uuid::new_v4().to_string();
        let context = UpstreamRequestContext {
            request_group_id: group.clone(),
            session_id: None,
            batch_id: group.clone(),
            app_type: "codex".into(),
            provider_id: group.clone(),
            provider_name: "test".into(),
            api_key_name: None,
            model: "test".into(),
            method: "POST".into(),
            endpoint: "/responses".into(),
            target: "http://localhost".into(),
            replica_count: 3,
        };
        let candidates = (1..=3)
            .map(|index| {
                let context = &context;
                async move {
                    let guard = upstream_request_log::start(context, index, 0);
                    let response = guard.observe_response(ProxyResponse::buffered(
                        http::StatusCode::OK,
                        http::HeaderMap::new(),
                        Bytes::from_static(br#"{"status":"completed","output":[]}"#),
                    ));
                    let bytes = response.bytes_with_limit(1024).await?;
                    Ok(guard.accept(ProxyResponse::buffered(
                        http::StatusCode::OK,
                        http::HeaderMap::new(),
                        bytes,
                    )))
                }
                .boxed()
            })
            .collect();
        let response = first_valid_response(candidates, false).await.unwrap();
        let rows = || {
            upstream_request_log::snapshot()
                .logs
                .into_iter()
                .filter(|row| row.request_group_id == group)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rows()
                .iter()
                .filter(|row| row.status == UpstreamRequestStatus::Success)
                .count(),
            0
        );
        response.mark_upstream_selected();
        response.bytes_with_limit(1024).await.unwrap();
        let rows = rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows.iter()
                .filter(|row| row.selected && row.status == UpstreamRequestStatus::Success)
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|row| !row.selected && row.status == UpstreamRequestStatus::Cancelled)
                .count(),
            2
        );
    }
}
