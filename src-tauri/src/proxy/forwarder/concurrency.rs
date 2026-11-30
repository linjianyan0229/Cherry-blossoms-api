//! Scoped races between prepared replicas of one model request.

use super::*;
use futures::{future::BoxFuture, stream::FuturesUnordered, FutureExt};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct PreparedReplica {
    pub(super) headers: http::HeaderMap,
    pub(super) body: Bytes,
    pub(super) opaque_state_request: Option<Value>,
}

/// Poll all candidates once before selecting a winner. No task is detached:
/// dropping this future, or returning a winner, drops every remaining send and
/// response body as well. Subsequent readiness is handled by FuturesUnordered.
async fn first_valid_response<'a>(
    candidates: Vec<BoxFuture<'a, Result<ProxyResponse, ProxyError>>>,
) -> Result<ProxyResponse, ProxyError> {
    let mut candidates: Vec<_> = candidates.into_iter().map(Some).collect();
    let mut pending = FuturesUnordered::new();
    let mut first_error = None;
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
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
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
            Err(error) if first_error.is_none() => first_error = Some(error),
            Err(_) => {}
        }
    }
    Err(first_error.unwrap_or_else(|| {
        ProxyError::Internal("No concurrent request candidates were prepared".into())
    }))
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
        let candidates = replicas
            .into_iter()
            .enumerate()
            .map(|(replica_index, replica)| {
                async move {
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
                                response.headers(),
                            );
                        }
                        if response.status() == http::StatusCode::UNAUTHORIZED {
                            unauthorized.store(true, Ordering::Relaxed);
                        }
                        if !response.status().is_success() {
                            return Err(upstream_error(response).await?);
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
                            guard.fail(&error);
                            Err(error)
                        }
                    }
                }
                .boxed()
            })
            .collect();
        let response = first_valid_response(candidates).await?;
        response.mark_upstream_selected();
        Ok(response)
    }
}
