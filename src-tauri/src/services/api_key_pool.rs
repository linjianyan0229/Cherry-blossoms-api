//! Per-key quota queries for static API-key pools.
//!
//! This cache is separate from the provider-level display cache: changing a
//! key, endpoint, or script must never reuse another credential's quota.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::{future::BoxFuture, stream, StreamExt};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;

use crate::app_config::AppType;
use crate::provider::{ApiKeyCandidate, Provider, UsageData, UsageResult, UsageScript};
use crate::proxy::providers::get_adapter;
use crate::services::subscription::{CredentialStatus, SubscriptionQuota};

const SUCCESS_TTL: Duration = Duration::from_secs(60);
const FAILURE_TTL: Duration = Duration::from_secs(15);
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PARALLEL_QUERIES: usize = 4;
const MAX_CACHE_ENTRIES: usize = 1024;
// Usage-template names are account query types, not provider identities.
const ACCOUNT_USAGE_QUERY_TEMPLATES: &[&str] =
    &["github_copilot", "official_subscription", "newapi"];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyPoolUsage {
    pub key_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// False for account-level queries. A failed request for one key still supports per-key usage.
    pub per_key_supported: bool,
    pub result: UsageResult,
}

#[derive(Debug, Default)]
pub(crate) struct QuotaSelection {
    /// All equally best keys. The caller applies its configured scheduling
    /// strategy within this set so equal quotas do not pin the first key.
    pub preferred: Vec<String>,
    /// Only positively known invalid credentials or exhausted quotas.
    pub unavailable: Vec<String>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum QueryKind {
    Balance,
    CodingPlan,
    Script,
}

// Deliberately no Debug: a saved script can contain authentication material.
#[derive(Clone, Serialize)]
struct QueryConfig {
    kind: QueryKind,
    base_url: String,
    proxy_url: Option<String>,
    script: UsageScript,
}

/// Use exactly the credential that the proxy adapter would send, rather than
/// the usage resolver's different fallback order (notably for Claude).
pub(crate) fn primary_api_key(app: &AppType, provider: &Provider) -> Option<String> {
    if (!app.spec().local_proxy && !matches!(app, AppType::ClaudeDesktop))
        || provider.has_official_category()
        || provider.uses_managed_account_auth()
        || provider
            .meta
            .as_ref()
            .and_then(|meta| meta.auth_binding.as_ref())
            .is_some_and(|binding| {
                binding.source == crate::provider::AuthBindingSource::ManagedAccount
            })
    {
        return None;
    }
    let auth = get_adapter(app)?.extract_auth(provider)?;
    let key = auth.api_key.trim();
    (auth.is_static_api_key() && !key.is_empty()).then_some(auth.api_key)
}

fn failure(message: impl Into<String>) -> UsageResult {
    UsageResult {
        success: false,
        data: None,
        error: Some(message.into()),
    }
}

fn has_value(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.trim().is_empty())
}

fn resolve_query(app: &AppType, provider: &Provider) -> Result<QueryConfig, &'static str> {
    let script = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.usage_script.as_ref())
        .filter(|script| script.enabled)
        .ok_or("Enable and configure the provider usage query to compare API-key quotas.")?;

    // These credentials belong to an account or a separate usage key. Merely
    // changing {{apiKey}} would otherwise label the same account quota as each
    // inference key's quota. Keep the existing provider-level query untouched.
    let separate_usage_key = script
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .is_some_and(|key| primary_api_key(app, provider).as_deref().map(str::trim) != Some(key));
    if separate_usage_key
        || has_value(script.access_token.as_deref())
        || has_value(script.user_id.as_deref())
        || has_value(script.access_key_id.as_deref())
        || has_value(script.secret_access_key.as_deref())
    {
        return Err("This usage query has separate account credentials and cannot compare individual API keys.");
    }

    let template = script.template_type.as_deref().unwrap_or("");
    if ACCOUNT_USAGE_QUERY_TEMPLATES.contains(&template) {
        return Err("This account-level usage query cannot compare individual API keys.");
    }
    let kind = match template {
        "balance" => QueryKind::Balance,
        "token_plan" => QueryKind::CodingPlan,
        _ if script.code.contains("{{apiKey}}") => QueryKind::Script,
        _ => {
            return Err("The usage script must authenticate with {{apiKey}} to compare individual API keys.");
        }
    };

    let provider_base_url = get_adapter(app)
        .and_then(|adapter| adapter.extract_base_url(provider).ok())
        .unwrap_or_else(|| provider.resolve_usage_credentials(app).0);
    let base_url = match kind {
        QueryKind::Script => script
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&provider_base_url),
        _ => &provider_base_url,
    }
    .trim()
    .trim_end_matches('/')
    .to_string();

    if matches!(kind, QueryKind::Balance) && crate::services::balance::is_minimax(&base_url) {
        return Err("MiniMax balances belong to the account, not individual inference API keys.");
    }
    if matches!(kind, QueryKind::CodingPlan)
        && crate::services::coding_plan::detect_provider_id(&base_url) == Some("volcengine")
    {
        return Err("Volcengine quotas belong to account AccessKey credentials, not individual inference API keys.");
    }

    Ok(QueryConfig {
        kind,
        base_url,
        proxy_url: provider.proxy_url(app).map(str::to_owned),
        script: script.clone(),
    })
}

impl QueryConfig {
    async fn query(&self, api_key: &str) -> UsageResult {
        crate::proxy::http_client::scope_provider_proxy(
            self.proxy_url.as_deref(),
            self.query_with_proxy(api_key),
        )
        .await
    }

    async fn query_with_proxy(&self, api_key: &str) -> UsageResult {
        let outcome = match self.kind {
            QueryKind::Balance => {
                crate::services::balance::get_balance(&self.base_url, api_key).await
            }
            QueryKind::CodingPlan => {
                match crate::services::coding_plan::query_coding_plan(
                    &self.base_url,
                    api_key,
                    None,
                    None,
                    self.script.coding_plan_provider.as_deref(),
                    self.script.team_organization_id.as_deref(),
                    self.script.team_project_id.as_deref(),
                )
                .await
                {
                    Ok(crate::services::coding_plan::CodingPlanOutcome::Quota(quota)) => {
                        Ok(subscription_usage(quota))
                    }
                    Ok(crate::services::coding_plan::CodingPlanOutcome::ZhipuNoPlan(_)) => {
                        crate::services::balance::query_zhipu_balance(&self.base_url, api_key).await
                    }
                    Ok(crate::services::coding_plan::CodingPlanOutcome::MiniMaxPayg(_)) => {
                        // No per-key plan quota. Only the account card can query its balance.
                        crate::services::balance::query_minimax_balance(&self.base_url, None).await
                    }
                    Err(error) => Err(error),
                }
            }
            QueryKind::Script => crate::services::provider::usage::execute_and_format_usage_result(
                &self.script.code,
                api_key,
                &self.base_url,
                self.script.timeout.unwrap_or(10),
                None,
                self.script.user_id.as_deref(),
                self.script.template_type.as_deref(),
                self.proxy_url.as_deref(),
            )
            .await
            .map_err(|error| error.to_string()),
        };
        outcome.unwrap_or_else(failure)
    }
}

fn invalid_usage(message: Option<String>) -> UsageData {
    UsageData {
        plan_name: None,
        extra: None,
        is_valid: Some(false),
        invalid_message: message,
        total: None,
        used: None,
        remaining: None,
        remaining_kind: None,
        unit: None,
        pace_window: Default::default(),
    }
}

fn subscription_usage(quota: SubscriptionQuota) -> UsageResult {
    if !quota.success {
        let invalid = matches!(quota.credential_status, CredentialStatus::Expired);
        let error = quota.error.or(quota.credential_message);
        return UsageResult {
            success: false,
            data: invalid.then(|| vec![invalid_usage(error.clone())]),
            error,
        };
    }

    let has_usd = quota.tiers.iter().any(|tier| tier.used_value_usd.is_some());
    let plan_label = quota
        .credential_message
        .as_deref()
        .and_then(|message| message.split(' ').next())
        .map(|tier| format!("ZenMux·{}", tier.to_uppercase()));
    let data = quota
        .tiers
        .into_iter()
        .enumerate()
        .map(|(index, tier)| {
            let extra = if has_usd {
                let mut extra = serde_json::json!({ "resetsAt": tier.resets_at });
                if let Some(value) = tier.used_value_usd {
                    extra["usedValueUsd"] = serde_json::json!(value);
                }
                if let Some(value) = tier.max_value_usd {
                    extra["maxValueUsd"] = serde_json::json!(value);
                }
                if index == 0 {
                    if let Some(label) = &plan_label {
                        extra["planLabel"] = serde_json::json!(label);
                    }
                }
                Some(extra.to_string())
            } else {
                tier.resets_at
            };
            UsageData {
                plan_name: Some(tier.name),
                extra,
                is_valid: Some(true),
                invalid_message: None,
                total: Some(100.0),
                used: Some(tier.utilization),
                remaining: Some(100.0 - tier.utilization),
                remaining_kind: None,
                unit: Some("%".to_string()),
                pace_window: tier.pace_window,
            }
        })
        .collect::<Vec<_>>();
    UsageResult {
        success: true,
        data: (!data.is_empty()).then_some(data),
        error: None,
    }
}

type CacheKey = [u8; 32];

fn cache_key(
    app: &AppType,
    provider: &Provider,
    candidate: &ApiKeyCandidate,
    query: &QueryConfig,
) -> CacheKey {
    let mut hasher = Sha256::new();
    let query_bytes = serde_json::to_vec(query).unwrap_or_default();
    for value in [
        b"api-key-pool/quota/v1".as_slice(),
        app.as_str().as_bytes(),
        provider.id.as_bytes(),
        candidate.id.as_bytes(),
        candidate.api_key.as_bytes(),
        query_bytes.as_slice(),
    ] {
        hasher.update((value.len() as u64).to_be_bytes());
        hasher.update(value);
    }
    hasher.finalize().into()
}

struct CachedUsage {
    result: UsageResult,
    completed_at: Instant,
    ttl: Duration,
}

#[derive(Default)]
struct PoolQuotaCache {
    entries: Mutex<HashMap<CacheKey, Arc<AsyncMutex<Option<CachedUsage>>>>>,
}

impl PoolQuotaCache {
    fn entry(&self, key: CacheKey) -> Arc<AsyncMutex<Option<CachedUsage>>> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !entries.contains_key(&key) && entries.len() >= MAX_CACHE_ENTRIES {
            // Never evict an in-flight query, which would split its deduplication
            // lock. Idle snapshots can always be re-fetched after eviction.
            if let Some(idle) = entries
                .iter()
                .find(|(_, entry)| Arc::strong_count(entry) == 1)
                .map(|(key, _)| *key)
            {
                entries.remove(&idle);
            }
        }
        entries.entry(key).or_default().clone()
    }

    async fn query<F, Fut>(&self, key: CacheKey, force: bool, fetch: F) -> UsageResult
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = UsageResult> + Send,
    {
        let requested_at = Instant::now();
        let entry = self.entry(key);
        let mut snapshot = entry.lock().await;
        if let Some(cached) = snapshot.as_ref() {
            if cached.completed_at.elapsed() < cached.ttl
                && (!force || cached.completed_at >= requested_at)
            {
                return cached.result.clone();
            }
        }

        // Holding only this credential's lock lets other keys query in parallel.
        // A manual refresh queued behind a running query shares its new result.
        let result = fetch().await;
        let ttl = result_ttl(&result);
        *snapshot = Some(CachedUsage {
            result: result.clone(),
            completed_at: Instant::now(),
            ttl,
        });
        result
    }
}

fn quota_cache() -> &'static PoolQuotaCache {
    static CACHE: OnceLock<PoolQuotaCache> = OnceLock::new();
    CACHE.get_or_init(PoolQuotaCache::default)
}

fn reset_at(data: &UsageData) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    if data.unit.as_deref() != Some("%") {
        return None;
    }
    let extra = data.extra.as_deref()?;
    let reset = if extra.starts_with('{') {
        serde_json::from_str::<serde_json::Value>(extra)
            .ok()?
            .get("resetsAt")?
            .as_str()?
            .to_string()
    } else {
        extra.to_string()
    };
    chrono::DateTime::parse_from_rfc3339(&reset).ok()
}

fn result_ttl(result: &UsageResult) -> Duration {
    if !result.success {
        return FAILURE_TTL;
    }
    let now = chrono::Utc::now();
    result
        .data
        .iter()
        .flatten()
        .filter_map(reset_at)
        .map(|reset| {
            (reset.with_timezone(&chrono::Utc) - now)
                .to_std()
                .unwrap_or(FAILURE_TTL)
                .max(Duration::from_secs(1))
        })
        .fold(SUCCESS_TTL, Duration::min)
}

fn secrets(provider: &Provider, candidates: &[ApiKeyCandidate]) -> Vec<String> {
    let mut values = candidates
        .iter()
        .map(|candidate| candidate.api_key.clone())
        .collect::<Vec<_>>();
    if let Some(proxy) = provider.meta.as_ref().and_then(|meta| meta.proxy_url()) {
        values.push(proxy.to_owned());
    }
    if let Some(script) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.usage_script.as_ref())
    {
        values.extend(
            [
                script.api_key.clone(),
                script.access_token.clone(),
                script.access_key_id.clone(),
                script.secret_access_key.clone(),
            ]
            .into_iter()
            .flatten(),
        );
    }
    // Include escaped representations because HTTP errors can echo a URL or
    // JSON fragment containing the credential instead of its literal form.
    for value in values.clone() {
        values.push(url::form_urlencoded::byte_serialize(value.as_bytes()).collect());
        if let Ok(encoded) = serde_json::to_string(&value) {
            values.push(encoded[1..encoded.len() - 1].to_string());
        }
    }
    values.retain(|value| !value.is_empty());
    values.sort_by_key(|value| std::cmp::Reverse(value.len()));
    values.dedup();
    values
}

fn redact(value: &mut String, secrets: &[String]) {
    for secret in secrets {
        if value.contains(secret) {
            *value = value.replace(secret, "[REDACTED]");
        }
    }
}

fn redact_result(mut result: UsageResult, secrets: &[String]) -> UsageResult {
    if let Some(error) = result.error.as_mut() {
        redact(error, secrets);
    }
    for data in result.data.iter_mut().flatten() {
        for value in [
            &mut data.plan_name,
            &mut data.extra,
            &mut data.invalid_message,
            &mut data.unit,
        ]
        .into_iter()
        .flatten()
        {
            redact(value, secrets);
        }
    }
    result
}

pub(crate) async fn query_pool_usage(
    app: &AppType,
    provider: &Provider,
    candidates: &[ApiKeyCandidate],
    force: bool,
) -> Vec<ApiKeyPoolUsage> {
    let query = Arc::new(resolve_query(app, provider));
    let secrets = Arc::new(secrets(provider, candidates));
    let queries = candidates
        .iter()
        .cloned()
        .map(|candidate| {
            let key = query
                .as_ref()
                .as_ref()
                .ok()
                .map(|query| cache_key(app, provider, &candidate, query));
            (candidate, key)
        })
        .collect::<Vec<_>>();
    // Owned inputs and an explicit Send future keep this usable from both
    // Axum handlers and Tauri commands. Borrowed iterator closures otherwise
    // impose lifetime-generalization requirements across buffered awaits.
    stream::iter(queries)
        .map(move |(candidate, key)| -> BoxFuture<'static, ApiKeyPoolUsage> {
            let query = Arc::clone(&query);
            let secrets = Arc::clone(&secrets);
            Box::pin(async move {
                let result = match key {
                    Some(key) => {
                        let fetch_query = Arc::clone(&query);
                        let fetch_secrets = Arc::clone(&secrets);
                        let api_key = candidate.api_key.clone();
                        quota_cache()
                            .query(key, force, move || async move {
                                let query = fetch_query.as_ref().as_ref().expect("resolved query has a cache key");
                                let result = tokio::time::timeout(QUERY_TIMEOUT, query.query(&api_key))
                                    .await
                                    .unwrap_or_else(|_| failure("API-key quota query timed out; using the configured scheduling strategy."));
                                redact_result(result, &fetch_secrets)
                            })
                            .await
                    }
                    None => failure(query.as_ref().as_ref().err().copied().unwrap_or("Usage query is unavailable")),
                };
                let mut name = candidate.name;
                if let Some(name) = name.as_mut() {
                    redact(name, &secrets);
                }
                ApiKeyPoolUsage {
                    key_id: candidate.id,
                    name,
                    per_key_supported: query.is_ok(),
                    result,
                }
            })
        })
        .buffered(MAX_PARALLEL_QUERIES)
        .collect()
        .await
}

enum QuotaValue {
    Unknown,
    Unavailable,
    Available { remaining: f64, unit: String },
}

fn canonical_unit(unit: Option<&str>) -> Option<String> {
    let unit = unit?.trim();
    if unit.is_empty() {
        return None;
    }
    Some(match unit.to_ascii_uppercase().as_str() {
        "$" | "US$" | "USD" => "USD".to_string(),
        "¥" | "￥" | "RMB" | "CNY" => "CNY".to_string(),
        _ => unit.to_ascii_lowercase(),
    })
}

fn remaining(data: &UsageData) -> Option<(f64, String)> {
    if data.total == Some(-1.0) {
        // The existing script contract uses -1 for an unlimited total. It is
        // not a comparable numeric balance and must not beat finite balances.
        return None;
    }
    if let Some(extra) = data.extra.as_deref().filter(|extra| extra.starts_with('{')) {
        if let Ok(extra) = serde_json::from_str::<serde_json::Value>(extra) {
            if extra.get("usedValueUsd").is_some() || extra.get("maxValueUsd").is_some() {
                let used = extra.get("usedValueUsd")?.as_f64()?;
                let total = extra.get("maxValueUsd")?.as_f64()?;
                let remaining = total - used;
                return (used.is_finite() && total.is_finite() && remaining.is_finite())
                    .then(|| (remaining, "USD".to_string()));
            }
        }
    }
    let value = match data.remaining {
        Some(value) => value,
        None => data.total? - data.used?,
    };
    value
        .is_finite()
        .then_some((value, canonical_unit(data.unit.as_deref())?))
}

fn quota_value(result: &UsageResult) -> QuotaValue {
    // A failed query is not evidence that the inference credential is invalid.
    // Some endpoints put isValid:false into their general business-error body.
    if !result.success {
        return QuotaValue::Unknown;
    }
    let Some(data) = result.data.as_deref().filter(|data| !data.is_empty()) else {
        return QuotaValue::Unknown;
    };
    let active = data
        .iter()
        .filter(|data| data.is_valid != Some(false))
        .collect::<Vec<_>>();
    if active.is_empty() {
        return QuotaValue::Unavailable;
    }
    let now = chrono::Utc::now();
    if active
        .iter()
        .filter_map(|data| reset_at(data))
        .any(|reset| reset <= now)
    {
        // A cached window has reset; its old exhaustion is no longer evidence
        // that the key is unavailable. Re-query or fall back to scheduling.
        return QuotaValue::Unknown;
    }
    let Some(values) = active
        .iter()
        .map(|data| remaining(data))
        .collect::<Option<Vec<_>>>()
    else {
        return QuotaValue::Unknown;
    };
    let limits = active.iter().all(|data| data.unit.as_deref() == Some("%"));
    if (limits && values.iter().any(|(value, _)| *value <= 0.0))
        || values.iter().all(|(value, _)| *value <= 0.0)
    {
        return QuotaValue::Unavailable;
    }
    let unit = &values[0].1;
    if values.iter().any(|(_, other)| other != unit) {
        return QuotaValue::Unknown;
    }
    // Simultaneous quota windows are constrained by the tightest window;
    // same-currency wallets are additive. Never add different units.
    let remaining = if limits {
        values
            .iter()
            .map(|(value, _)| *value)
            .fold(f64::INFINITY, f64::min)
    } else {
        values.iter().map(|(value, _)| value.max(0.0)).sum()
    };
    if !remaining.is_finite() {
        return QuotaValue::Unknown;
    }
    QuotaValue::Available {
        remaining,
        unit: unit.clone(),
    }
}

fn select_quotas(usage: &[ApiKeyPoolUsage]) -> QuotaSelection {
    let mut selection = QuotaSelection::default();
    let mut available = Vec::new();
    let mut unknown = false;
    for entry in usage {
        match quota_value(&entry.result) {
            QuotaValue::Unknown => unknown = true,
            QuotaValue::Unavailable => selection.unavailable.push(entry.key_id.clone()),
            QuotaValue::Available { remaining, unit } => {
                available.push((&entry.key_id, remaining, unit));
            }
        }
    }
    if unknown || available.is_empty() {
        return selection;
    }
    let unit = &available[0].2;
    if available.iter().any(|(_, _, other)| other != unit) {
        return selection;
    }
    let max = available
        .iter()
        .map(|(_, remaining, _)| *remaining)
        .fold(0.0, f64::max);
    selection.preferred = available
        .into_iter()
        .filter(|(_, remaining, _)| (remaining - max).abs() <= 1e-9 * max.abs().max(1.0))
        .map(|(id, _, _)| id.clone())
        .collect();
    selection
}

pub(crate) async fn quota_selection(
    app: &AppType,
    provider: &Provider,
    candidates: &[ApiKeyCandidate],
) -> QuotaSelection {
    if !provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_key_pool.as_ref())
        .is_some_and(|pool| pool.enabled && pool.quota_priority)
    {
        return QuotaSelection::default();
    }
    select_quotas(&query_pool_usage(app, provider, candidates, false).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn provider() -> Provider {
        let mut provider = Provider::with_id(
            "pool-provider".into(),
            "Pool".into(),
            json!({ "env": { "ANTHROPIC_AUTH_TOKEN": "primary-secret", "ANTHROPIC_BASE_URL": "https://quota.example/v1" } }),
            None,
        );
        provider.meta = Some(serde_json::from_value(json!({
            "apiKeyPool": { "enabled": true, "quotaPriority": true, "keys": [] },
            "usage_script": { "enabled": true, "language": "javascript", "code": "({request:{url:'{{baseUrl}}/usage',method:'GET',headers:{Authorization:'Bearer {{apiKey}}'}},extractor:function(r){return r;}})" }
        })).unwrap());
        provider
    }

    fn candidate(id: &str, key: &str) -> ApiKeyCandidate {
        ApiKeyCandidate {
            id: id.into(),
            api_key: key.into(),
            steps: 1,
            weight_tenths: 10,
            name: None,
        }
    }

    fn balance(value: f64, unit: &str) -> UsageData {
        UsageData {
            plan_name: None,
            extra: None,
            is_valid: Some(true),
            invalid_message: None,
            total: None,
            used: None,
            remaining: Some(value),
            remaining_kind: None,
            unit: Some(unit.into()),
            pace_window: Default::default(),
        }
    }

    fn result(data: Vec<UsageData>) -> UsageResult {
        UsageResult {
            success: true,
            data: Some(data),
            error: None,
        }
    }

    fn usage(id: &str, result: UsageResult) -> ApiKeyPoolUsage {
        ApiKeyPoolUsage {
            key_id: id.into(),
            name: None,
            per_key_supported: true,
            result,
        }
    }

    #[test]
    fn highest_comparable_balance_wins_and_ties_remain_schedulable() {
        let selected = select_quotas(&[
            usage("low", result(vec![balance(10.0, "USD")])),
            usage("high-a", result(vec![balance(30.0, "$")])),
            usage("high-b", result(vec![balance(30.0, "usd")])),
        ]);
        assert_eq!(selected.preferred, ["high-a", "high-b"]);
        assert!(selected.unavailable.is_empty());
    }

    #[test]
    fn invalid_exhausted_and_overdrawn_keys_are_unavailable() {
        let selected = select_quotas(&[
            usage(
                "invalid",
                UsageResult {
                    success: true,
                    data: Some(vec![invalid_usage(None)]),
                    error: None,
                },
            ),
            usage("zero", result(vec![balance(0.0, "USD")])),
            usage("negative", result(vec![balance(-5.0, "USD")])),
            usage("valid", result(vec![balance(1.0, "USD")])),
        ]);
        assert_eq!(selected.preferred, ["valid"]);
        assert_eq!(selected.unavailable, ["invalid", "zero", "negative"]);
    }

    #[test]
    fn failed_or_incomparable_queries_fall_back_without_hiding_known_unavailable_keys() {
        for other in [
            failure("Network failed"),
            UsageResult {
                success: false,
                data: Some(vec![invalid_usage(None)]),
                error: Some("HTTP 401 Unauthorized".into()),
            },
            result(vec![balance(100.0, "CNY")]),
            result(vec![]),
        ] {
            let selected = select_quotas(&[
                usage("a", result(vec![balance(20.0, "USD")])),
                usage("b", other),
                usage("zero", result(vec![balance(0.0, "USD")])),
            ]);
            assert!(selected.preferred.is_empty());
            assert_eq!(selected.unavailable, ["zero"]);
        }
    }

    #[test]
    fn missing_or_nonfinite_balances_cannot_win() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                quota_value(&result(vec![balance(value, "USD")])),
                QuotaValue::Unknown
            ));
        }
        let mut unlimited = balance(-1.0, "USD");
        unlimited.total = Some(-1.0);
        assert!(matches!(
            quota_value(&result(vec![unlimited])),
            QuotaValue::Unknown
        ));
        let mut derived = balance(0.0, "USD");
        derived.remaining = None;
        derived.total = Some(10.0);
        derived.used = Some(2.0);
        assert!(matches!(
            quota_value(&result(vec![derived])),
            QuotaValue::Available { remaining: 8.0, .. }
        ));
    }

    #[test]
    fn multi_window_limits_use_the_tightest_window() {
        let selected = select_quotas(&[
            usage("a", result(vec![balance(80.0, "%"), balance(10.0, "%")])),
            usage("b", result(vec![balance(30.0, "%"), balance(20.0, "%")])),
            usage("zero", result(vec![balance(100.0, "%"), balance(0.0, "%")])),
        ]);
        assert_eq!(selected.preferred, ["b"]);
        assert_eq!(selected.unavailable, ["zero"]);
    }

    #[test]
    fn mixed_currency_wallets_and_old_windows_do_not_produce_a_preference() {
        assert!(matches!(
            quota_value(&result(vec![balance(10.0, "USD"), balance(100.0, "CNY")])),
            QuotaValue::Unknown
        ));
        let mut old_window = balance(0.0, "%");
        old_window.extra = Some("2000-01-01T00:00:00Z".into());
        assert!(matches!(
            quota_value(&result(vec![old_window])),
            QuotaValue::Unknown
        ));
        let mut expired_plan = invalid_usage(None);
        expired_plan.remaining = Some(1000.0);
        assert!(matches!(
            quota_value(&result(vec![expired_plan, balance(5.0, "USD")])),
            QuotaValue::Available { remaining: 5.0, .. }
        ));
    }

    #[test]
    fn zenmux_compares_actual_dollar_quota_when_present() {
        let mut a = balance(10.0, "%");
        a.extra = Some(json!({ "maxValueUsd": 100, "usedValueUsd": 90 }).to_string());
        let mut b = balance(20.0, "%");
        b.extra = Some(json!({ "maxValueUsd": 10, "usedValueUsd": 8 }).to_string());
        assert_eq!(
            select_quotas(&[usage("a", result(vec![a])), usage("b", result(vec![b]))]).preferred,
            ["a"]
        );
    }

    #[test]
    fn usage_credentials_and_account_templates_are_not_per_key_queries() {
        for template in ["newapi", "github_copilot", "official_subscription"] {
            let mut provider = provider();
            provider
                .meta
                .as_mut()
                .unwrap()
                .usage_script
                .as_mut()
                .unwrap()
                .template_type = Some(template.into());
            assert!(resolve_query(&AppType::Claude, &provider).is_err());
        }
        for field in [
            "apiKey",
            "accessToken",
            "userId",
            "accessKeyId",
            "secretAccessKey",
        ] {
            let mut provider = provider();
            let script = provider
                .meta
                .as_mut()
                .unwrap()
                .usage_script
                .as_mut()
                .unwrap();
            let mut json = serde_json::to_value(&*script).unwrap();
            json[field] = "separate-secret".into();
            *script = serde_json::from_value(json).unwrap();
            assert!(resolve_query(&AppType::Claude, &provider).is_err());
        }
        let mut provider = provider();
        provider
            .meta
            .as_mut()
            .unwrap()
            .usage_script
            .as_mut()
            .unwrap()
            .code = "({})".into();
        assert!(resolve_query(&AppType::Claude, &provider).is_err());
    }

    #[tokio::test]
    async fn account_quota_is_identified_without_querying_each_key() {
        let mut provider = provider();
        let script = provider
            .meta
            .as_mut()
            .unwrap()
            .usage_script
            .as_mut()
            .unwrap();
        script.template_type = Some("newapi".into());
        let candidates = [candidate("primary", "key-a"), candidate("second", "key-b")];
        let rows = query_pool_usage(&AppType::Claude, &provider, &candidates, true).await;
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .all(|row| !row.per_key_supported && !row.result.success));
        assert_eq!(
            serde_json::to_value(&rows[0]).unwrap()["perKeySupported"],
            false
        );
    }

    #[test]
    fn legacy_usage_key_equal_to_the_primary_credential_remains_per_key() {
        let mut provider = provider();
        provider
            .meta
            .as_mut()
            .unwrap()
            .usage_script
            .as_mut()
            .unwrap()
            .api_key = Some(" primary-secret ".into());
        assert!(resolve_query(&AppType::Claude, &provider).is_ok());
        assert!(primary_api_key(&AppType::OpenCode, &provider).is_none());
    }

    #[tokio::test]
    async fn minimax_payg_has_no_per_key_quota_or_account_balance() {
        let mut provider = provider();
        provider.settings_config["env"]["ANTHROPIC_BASE_URL"] =
            json!("https://api.minimax.io/anthropic");
        let script = provider
            .meta
            .as_mut()
            .unwrap()
            .usage_script
            .as_mut()
            .unwrap();
        script.template_type = Some("token_plan".into());
        let keys = [candidate("primary", "sk-api-test")];
        let rows = query_pool_usage(&AppType::Claude, &provider, &keys, true).await;
        assert!(rows[0].result.success);
        assert!(matches!(quota_value(&rows[0].result), QuotaValue::Unknown));
        provider
            .meta
            .as_mut()
            .unwrap()
            .usage_script
            .as_mut()
            .unwrap()
            .template_type = Some("balance".into());
        assert!(resolve_query(&AppType::Claude, &provider).is_err());
    }

    #[test]
    fn cache_identity_changes_with_app_key_proxy_endpoint_and_script() {
        let mut provider = provider();
        let a = candidate("primary", "first-key");
        let query = resolve_query(&AppType::Claude, &provider).unwrap();
        let original = cache_key(&AppType::Claude, &provider, &a, &query);
        provider.meta.as_mut().unwrap().proxy_url = Some("http://localhost:8311".into());
        let proxied = resolve_query(&AppType::Claude, &provider).unwrap();
        assert_eq!(proxied.proxy_url.as_deref(), Some("http://localhost:8311"));
        assert_ne!(
            original,
            cache_key(&AppType::Claude, &provider, &a, &proxied)
        );
        provider.meta.as_mut().unwrap().proxy_url = None;
        assert_ne!(original, cache_key(&AppType::Gemini, &provider, &a, &query));
        assert_ne!(
            original,
            cache_key(
                &AppType::Claude,
                &provider,
                &candidate("primary", "changed-key"),
                &query
            )
        );
        provider
            .meta
            .as_mut()
            .unwrap()
            .usage_script
            .as_mut()
            .unwrap()
            .base_url = Some("https://other.example".into());
        assert_ne!(
            original,
            cache_key(
                &AppType::Claude,
                &provider,
                &a,
                &resolve_query(&AppType::Claude, &provider).unwrap()
            )
        );
        provider
            .meta
            .as_mut()
            .unwrap()
            .usage_script
            .as_mut()
            .unwrap()
            .code
            .push('\n');
        assert_ne!(
            original,
            cache_key(
                &AppType::Claude,
                &provider,
                &a,
                &resolve_query(&AppType::Claude, &provider).unwrap()
            )
        );
    }

    #[test]
    fn response_strings_and_url_encoded_credentials_are_redacted() {
        let provider = provider();
        let candidates = [candidate("primary", "secret+/=%")];
        let secrets = secrets(&provider, &candidates);
        let mut data = balance(10.0, "USD");
        data.extra = Some("key secret+/=%".into());
        let cleaned = redact_result(
            UsageResult {
                success: false,
                data: Some(vec![data]),
                error: Some("HTTP error https://host/usage?key=secret%2B%2F%3D%25".into()),
            },
            &secrets,
        );
        let json = serde_json::to_string(&cleaned).unwrap();
        assert!(!json.contains("secret"));
        assert!(json.contains("[REDACTED]"));
    }

    #[test]
    fn static_primary_uses_the_proxy_adapter() {
        let mut provider = provider();
        provider.settings_config["env"]["ANTHROPIC_AUTH_TOKEN"] = "".into();
        provider.settings_config["env"]["OPENAI_API_KEY"] = "proxy-primary-secret".into();
        assert!(provider
            .resolve_usage_credentials(&AppType::Claude)
            .1
            .is_empty());
        assert_eq!(
            primary_api_key(&AppType::Claude, &provider),
            Some("proxy-primary-secret".into())
        );
    }

    #[test]
    fn official_managed_and_legacy_google_oauth_credentials_are_not_static_pool_keys() {
        let mut official = provider();
        official.category = Some("official".into());
        assert!(primary_api_key(&AppType::Claude, &official).is_none());
        let mut managed = provider();
        managed.meta.as_mut().unwrap().auth_binding =
            Some(serde_json::from_value(json!({ "source": "managed_account" })).unwrap());
        assert!(primary_api_key(&AppType::Claude, &managed).is_none());
        for oauth in ["ya29.fake-token", "{malformed-oauth-json}"] {
            let mut google = provider();
            google.settings_config = json!({
                "env": { "GEMINI_API_KEY": oauth, "GOOGLE_GEMINI_BASE_URL": "https://generativelanguage.googleapis.com/v1beta" }
            });
            assert!(primary_api_key(&AppType::Gemini, &google).is_none());
        }
    }

    #[tokio::test]
    async fn cache_coalesces_queries_and_manual_refresh_bypasses_an_old_snapshot() {
        let cache = PoolQuotaCache::default();
        let calls = AtomicUsize::new(0);
        let fetch = || async {
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            result(vec![balance(10.0, "USD")])
        };
        let (a, b) = tokio::join!(
            cache.query([1; 32], false, fetch),
            cache.query([1; 32], true, fetch)
        );
        assert!(a.success && b.success);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        cache.query([1; 32], false, fetch).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        cache.query([1; 32], true, fetch).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let entry = cache.entry([1; 32]);
        entry.lock().await.as_mut().unwrap().completed_at = Instant::now() - SUCCESS_TTL;
        cache.query([1; 32], false, fetch).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn quota_priority_disabled_never_queries() {
        let mut provider = provider();
        provider
            .meta
            .as_mut()
            .unwrap()
            .api_key_pool
            .as_mut()
            .unwrap()
            .quota_priority = false;
        let selected = quota_selection(
            &AppType::Claude,
            &provider,
            &[candidate("primary", "unused-secret")],
        )
        .await;
        assert!(selected.preferred.is_empty() && selected.unavailable.is_empty());
    }

    #[tokio::test]
    async fn script_queries_each_key_and_manual_refresh_replaces_cached_quotas() {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = Arc::clone(&calls);
        let router = axum::Router::new().route(
            "/v1/usage",
            axum::routing::get(move |headers: http::HeaderMap| {
                let calls = Arc::clone(&handler_calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let remaining = match headers
                        .get(http::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                    {
                        Some("Bearer quota-key-a") => 5,
                        Some("Bearer quota-key-b") => 20,
                        _ => 0,
                    };
                    axum::Json(json!({ "remaining": remaining, "unit": "USD" }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut provider = provider();
        provider.settings_config["env"]["ANTHROPIC_BASE_URL"] =
            format!("http://{address}/v1").into();
        provider.settings_config["env"]["ANTHROPIC_AUTH_TOKEN"] = "quota-key-a".into();
        // A legacy saved usage key that matches primary must not shadow the
        // second candidate when the shared script is executed for each key.
        provider
            .meta
            .as_mut()
            .unwrap()
            .usage_script
            .as_mut()
            .unwrap()
            .api_key = Some("quota-key-a".into());
        let candidates = [
            candidate("primary", "quota-key-a"),
            candidate("second", "quota-key-b"),
        ];
        let selected = quota_selection(&AppType::Claude, &provider, &candidates).await;
        assert_eq!(selected.preferred, ["second"]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        quota_selection(&AppType::Claude, &provider, &candidates).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let refreshed = query_pool_usage(&AppType::Claude, &provider, &candidates, true).await;
        assert_eq!(refreshed.len(), 2);
        assert!(refreshed
            .iter()
            .all(|entry| entry.per_key_supported && entry.result.success));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        server.abort();
        let _ = server.await;
    }
}
