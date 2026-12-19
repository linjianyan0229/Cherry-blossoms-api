//! Retry advice for the local proxy. Preserve the upstream deadline even when
//! it exceeds the amount of time we are willing to hold a client request open.
use super::error::{ProxyError, UpstreamErrorHeaders};
use chrono::{DateTime, Utc};
use http::HeaderValue;
use serde_json::Value;
use std::time::Duration;

const MAX_WAIT: Duration = Duration::from_secs(30);
pub(super) const DEFAULT_RETRIES: u32 = 2;
pub(super) const MAX_RETRIES: u32 = 5;

pub(super) fn retry_after_duration(value: Option<&str>, now: DateTime<Utc>) -> Option<Duration> {
    let value = value?.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse::<u64>().ok().map(Duration::from_secs);
    }
    let until = DateTime::parse_from_rfc2822(value).ok()?;
    Some(Duration::from_secs(
        (until.timestamp() - now.timestamp()).max(0) as u64,
    ))
}

pub(super) fn retry_after_header(error: &ProxyError) -> Option<HeaderValue> {
    let ProxyError::UpstreamError {
        status: 429,
        headers: Some(UpstreamErrorHeaders {
            retry_after: Some(value),
        }),
        ..
    } = error
    else {
        return None;
    };
    retry_after_duration(Some(value), Utc::now())?;
    HeaderValue::from_str(value.trim()).ok()
}

// A 429 can also mean the subscription or funds are exhausted. Positive
// evidence of a temporary limit is required before resending a generation.
fn temporary(body: Option<&str>, has_hint: bool) -> bool {
    let body = body.unwrap_or_default();
    if body.len() > 64 * 1024 {
        return false;
    }
    let parsed = serde_json::from_str::<Value>(body).ok();
    let error = parsed.as_ref().map(|v| v.get("error").unwrap_or(v));
    let field = |name: &str| error.and_then(|e| e.get(name)?.as_str());
    let kinds = [field("type"), field("code")];
    let message = field("message").unwrap_or(body).to_ascii_lowercase();
    if kinds.iter().flatten().any(|kind| {
        matches!(
            *kind,
            "insufficient_quota"
                | "quota_exceeded"
                | "usage_limit_reached"
                | "usage_not_included"
                | "spend_limit_reached"
                | "credit_balance_exhausted"
                | "organization_usage_limit_exceeded"
                | "billing_hard_limit_reached"
                | "insufficient_balance"
                | "session_turn_limit_exceeded"
        )
    }) || [
        "insufficient quota",
        "exceeded your current quota",
        "quota exhausted",
        "quota exceeded",
        "insufficient balance",
        "insufficient credits",
        "credit balance",
        "spend limit",
        "usage limit",
        "billing hard limit",
        "余额不足",
        "额度已用尽",
        "配额已耗尽",
    ]
    .iter()
    .any(|s| message.contains(s))
    {
        return false;
    }
    has_hint
        || kinds.iter().flatten().any(|kind| {
            matches!(
                *kind,
                "rate_limit_error"
                    | "rate_limit_exceeded"
                    | "gateway_queue_full"
                    | "gateway_concurrency_limit"
                    | "too_many_requests"
                    | "route_rate_limit_exceeded"
                    | "overloaded_error"
            )
        })
        || [
            "rate limit",
            "rate-limit",
            "too many requests",
            "too many pending requests",
            "requests per minute",
            "requests-per-minute",
            "tokens per minute",
            "queue full",
            "限流",
            "请求过于频繁",
        ]
        .iter()
        .any(|s| message.contains(s))
}

#[derive(Default)]
pub(super) struct Retries {
    pub(super) sent: u32,
    waited: Duration,
}

impl Retries {
    pub(super) fn next_delay(&mut self, error: &ProxyError, limit: u32) -> Option<Duration> {
        if self.sent >= limit.min(MAX_RETRIES) {
            return None;
        }
        let ProxyError::UpstreamError {
            status: 429,
            body,
            headers: Some(UpstreamErrorHeaders { retry_after }),
        } = error
        else {
            return None;
        };
        let hint = retry_after_duration(retry_after.as_deref(), Utc::now());
        if !temporary(body.as_deref(), hint.is_some()) {
            return None;
        }
        let delay = hint
            .filter(|d| !d.is_zero())
            .unwrap_or_else(|| Duration::from_secs((1 << self.sent).min(10)));
        if delay > MAX_WAIT.saturating_sub(self.waited) {
            return None;
        }
        self.waited += delay;
        self.sent += 1;
        Some(delay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limited(body: &str, hint: Option<&str>) -> ProxyError {
        ProxyError::UpstreamError {
            status: 429,
            body: Some(body.into()),
            headers: Some(UpstreamErrorHeaders {
                retry_after: hint.map(str::to_owned),
            }),
        }
    }

    #[test]
    fn backoff_is_bounded_and_independent_of_failover() {
        let mut state = Retries::default();
        let error = limited(
            r#"{"error":{"type":"rate_limit_exceeded","message":"user requests-per-minute limit exceeded"}}"#,
            None,
        );
        assert_eq!(state.next_delay(&error, 0), None);
        for seconds in [1, 2, 4, 8, 10] {
            assert_eq!(
                state.next_delay(&error, u32::MAX),
                Some(Duration::from_secs(seconds))
            );
        }
        assert_eq!(state.next_delay(&error, u32::MAX), None);
        assert_eq!(retry_after_header(&error), None);
    }

    #[test]
    fn header_precedes_backoff_and_the_proxy_never_shortens_a_long_wait() {
        let mut state = Retries::default();
        let error = limited("", Some("17"));
        assert_eq!(state.next_delay(&error, 2), Some(Duration::from_secs(17)));
        assert_eq!(state.next_delay(&error, 2), None);
        assert_eq!(retry_after_header(&error).unwrap(), "17");
        let long = limited("queue full", Some("7200"));
        assert_eq!(Retries::default().next_delay(&long, 5), None);
        assert_eq!(retry_after_header(&long).unwrap(), "7200");
        for bad in ["bad header", "-2", "2.5", "0\r\nInjected: value"] {
            let invalid = limited("rate limited", Some(bad));
            assert_eq!(retry_after_header(&invalid), None);
            assert_eq!(
                Retries::default().next_delay(&invalid, 2),
                Some(Duration::from_secs(1))
            );
        }
        let date = "Wed, 21 Oct 2037 07:28:00 GMT";
        assert_eq!(retry_after_header(&limited("", Some(date))).unwrap(), date);
    }

    #[test]
    fn permanent_quota_and_unrecognized_errors_do_not_start_backoff() {
        for body in [
            r#"{"error":{"code":"insufficient_quota","type":"rate_limit_error"}}"#,
            r#"{"error":{"type":"usage_limit_reached"}}"#,
            r#"{"error":{"message":"You exceeded your current quota"}}"#,
            r#"{"error":{"code":"credit_balance_exhausted"}}"#,
            "insufficient balance",
            "额度已用尽",
        ] {
            assert_eq!(
                Retries::default().next_delay(&limited(body, Some("1")), 2),
                None
            );
        }
        assert_eq!(
            Retries::default().next_delay(&limited("unknown", None), 2),
            None
        );
        let semantic = ProxyError::UpstreamError {
            status: 429,
            body: Some("rate limited".into()),
            headers: None,
        };
        assert_eq!(Retries::default().next_delay(&semantic, 2), None);
    }
}
