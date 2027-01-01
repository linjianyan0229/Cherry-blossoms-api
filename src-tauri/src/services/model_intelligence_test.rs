//! Opt-in Dubias fingerprint detection sent locally to each Codex provider key.
//! Credentials never leave the configured provider transport; saved jobs contain no keys.

mod direct;
mod fingerprint;

use direct::ApiClient;
use fingerprint::{Fingerprint, Round};

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use chrono::{DateTime, Local};
use futures::{stream::FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::json;
use sha2::{Digest, Sha256};
use tauri::Emitter;
use tokio::sync::Mutex as AsyncMutex;

use crate::app_config::AppType;
use crate::database::Database;
use crate::provider::{ApiKeyCandidate, ApiKeyPool, ModelIntelligenceTest, Provider};
use crate::proxy::providers::{CodexAdapter, ProviderAdapter};
use crate::store::AppState;

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const JOB_DEADLINE_MS: i64 = 10 * 60 * 1000;
const TRANSPORT_REVISION: &str = "local-codex-responses-dubias-sdk-0.4-v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelIntelligenceModelResult {
    pub model: String,
    pub key_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_name: Option<String>,
    pub status: String,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_time_ms: Option<u64>,
    pub tested_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<Fingerprint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelIntelligenceTestResult {
    pub provider_id: String,
    pub app_type: String,
    /// Milliseconds since Unix epoch, matching frontend Date.
    pub tested_at: i64,
    pub running: bool,
    pub models: Vec<ModelIntelligenceModelResult>,
    #[serde(default)]
    pub daily_history: Vec<FingerprintRoundSummary>,
}

/// One completed provider check across all configured models and keys.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintRoundSummary {
    pub tested_at: i64,
    pub matched: usize,
    pub total: usize,
}

impl ModelIntelligenceTestResult {
    fn record_round(&mut self) {
        if self.models.is_empty() {
            return;
        }
        // Partial samples can also yield a ranking. Confidence and lower
        // candidates do not determine whether the first model ID matches.
        let matched = self
            .models
            .iter()
            .filter(|row| {
                row.fingerprint
                    .as_ref()
                    .and_then(|report| report.candidates.first())
                    .is_some_and(|first| first.model == row.model)
            })
            .count();
        self.daily_history.push(FingerprintRoundSummary {
            tested_at: self.tested_at,
            matched,
            total: self.models.len(),
        });
    }

    fn retain_day(&mut self, now: &DateTime<Local>) {
        let today = now.date_naive();
        self.daily_history.retain(|round| {
            DateTime::from_timestamp_millis(round.tested_at)
                .is_some_and(|at| at.with_timezone(&Local).date_naive() == today)
        });
    }

    fn finish(&mut self, now: DateTime<Local>) {
        self.running = false;
        self.tested_at = now.timestamp_millis();
        self.retain_day(&now);
        self.record_round();
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdatedEvent {
    provider_id: String,
    app_type: String,
    result: ModelIntelligenceTestResult,
}

// Persist the send marker before opening a connection. A restarted app never
// repeats a possibly charged upstream request. Legacy remote fields are ignored.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredTask {
    #[serde(default = "new_session_id")]
    session_id: String,
    submission_started: bool,
    started_at: i64,
}

fn new_session_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredBatch {
    fingerprint: String,
    result: ModelIntelligenceTestResult,
    tasks: Vec<StoredTask>,
}

// No Debug/Serialize: this snapshot intentionally owns the actual credentials.
struct TestSnapshot {
    config: ModelIntelligenceTest,
    url: String,
    proxy_url: Option<String>,
    headers: http::HeaderMap,
    primary_key: String,
    keys: Vec<ApiKeyCandidate>,
    secrets: Vec<String>,
    fingerprint: String,
}

fn clean_text(text: &str, secrets: &[String]) -> String {
    let redacted = crate::redact_known_secrets_strict(text, secrets);
    redacted.chars().take(32 * 1024).collect()
}

fn storage_key(provider_id: &str) -> String {
    format!("model_intelligence_test:codex:{provider_id}")
}

fn is_due(batch: &StoredBatch, config: &ModelIntelligenceTest, now: i64) -> bool {
    batch.result.running
        || now.saturating_sub(batch.result.tested_at)
            >= (config.interval_hours * 3_600_000.0) as i64
}

fn hash_field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn snapshot(provider: &Provider) -> Result<TestSnapshot, String> {
    let config = provider
        .meta
        .as_ref()
        .and_then(|m| m.model_intelligence_test.as_ref())
        .filter(|c| c.enabled)
        .ok_or_else(|| "请先启用并保存模型指纹检测".to_string())?
        .clone();
    config.validate()?;
    let adapter = CodexAdapter::new();
    if crate::proxy::providers::should_convert_codex_responses_to_chat(provider, "/responses")
        || crate::proxy::providers::should_convert_codex_responses_to_anthropic(
            provider,
            "/responses",
        )
    {
        return Err("模型指纹检测仅支持 Codex Responses 接口".into());
    }
    let primary_key = crate::services::api_key_pool::primary_api_key(&AppType::Codex, provider)
        .ok_or_else(|| "模型指纹检测需要供应商的静态 API Key".to_string())?;
    let pool = provider.meta.as_ref().and_then(|m| m.api_key_pool.as_ref());
    let keys = if let Some(pool) = pool.filter(|pool| pool.enabled) {
        pool.candidates(&primary_key)
    } else {
        let primary_name = pool.and_then(|pool| pool.primary_name.clone());
        ApiKeyPool {
            enabled: false,
            strategy: Default::default(),
            quota_priority: false,
            primary_name,
            primary_steps: std::num::NonZeroU32::new(1).unwrap(),
            primary_weight_tenths: None,
            keys: vec![],
        }
        .candidates(&primary_key)
    };
    if keys.is_empty() {
        return Err("没有有效的测试 API Key".into());
    }
    let configured_url = adapter
        .extract_base_url(provider)
        .map_err(|_| "供应商缺少有效的 Codex Base URL".to_string())?;
    let parsed = url::Url::parse(configured_url.trim())
        .map_err(|_| "模型指纹检测需要有效的 HTTP 或 HTTPS Base URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("模型指纹检测需要不含用户名、密码或查询参数的 HTTP/HTTPS Base URL".into());
    }
    let full_url = if parsed.path().trim_end_matches('/').ends_with("/responses") {
        configured_url.trim().trim_end_matches('/').to_string()
    } else if provider
        .meta
        .as_ref()
        .and_then(|m| m.is_full_url)
        .unwrap_or(false)
    {
        return Err("完整请求地址必须以 /responses 结尾".into());
    } else {
        adapter.build_url(configured_url.trim(), "/responses")
    };
    let headers = direct::provider_headers(provider)?;
    let proxy_url = provider.proxy_url(&AppType::Codex);
    let mut secrets: Vec<String> = keys.iter().map(|k| k.api_key.clone()).collect();
    secrets.push(primary_key.clone());
    secrets.extend(proxy_url.map(str::to_owned));
    secrets.extend(
        headers
            .values()
            .filter_map(|value| value.to_str().ok())
            .map(str::to_string),
    );
    secrets.retain(|secret| !secret.is_empty());
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets.dedup();
    let mut hash = Sha256::new();
    hash_field(&mut hash, TRANSPORT_REVISION.as_bytes());
    // Header iteration order is not part of the configuration's identity.
    let mut sorted_headers: Vec<_> = headers.iter().collect();
    sorted_headers.sort_by_key(|(name, _)| name.as_str());
    for (name, value) in sorted_headers {
        hash_field(&mut hash, name.as_str().as_bytes());
        hash_field(&mut hash, value.as_bytes());
    }
    hash_field(
        &mut hash,
        &serde_json::to_vec(&config).map_err(|_| "无法读取测试配置".to_string())?,
    );
    hash_field(&mut hash, full_url.as_bytes());
    if let Some(proxy) = proxy_url {
        hash_field(&mut hash, proxy.as_bytes());
    }
    for key in &keys {
        hash_field(&mut hash, key.id.as_bytes());
        hash_field(&mut hash, key.api_key.as_bytes());
        hash_field(&mut hash, key.name.as_deref().unwrap_or("").as_bytes());
    }
    Ok(TestSnapshot {
        config,
        url: full_url,
        proxy_url: proxy_url.map(str::to_owned),
        headers,
        primary_key,
        keys,
        secrets,
        fingerprint: format!("{:x}", hash.finalize()),
    })
}

pub(crate) fn validate_provider(provider: &Provider) -> Result<(), String> {
    snapshot(provider).map(|_| ())
}

#[derive(Clone)]
pub struct ModelIntelligenceTestService {
    db: Arc<Database>,
    running: Arc<Mutex<HashSet<String>>>,
    started: Arc<AtomicBool>,
}

#[derive(Clone)]
pub(crate) struct WeakModelIntelligenceTestService {
    db: Weak<Database>,
    running: Weak<Mutex<HashSet<String>>>,
    started: Weak<AtomicBool>,
}

impl WeakModelIntelligenceTestService {
    pub(crate) fn upgrade(&self) -> Option<ModelIntelligenceTestService> {
        Some(ModelIntelligenceTestService {
            db: self.db.upgrade()?,
            running: self.running.upgrade()?,
            started: self.started.upgrade()?,
        })
    }
}

struct RunningGuard {
    running: Arc<Mutex<HashSet<String>>>,
    provider_id: String,
}
impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.provider_id);
    }
}

impl ModelIntelligenceTestService {
    pub(crate) fn downgrade(&self) -> WeakModelIntelligenceTestService {
        WeakModelIntelligenceTestService {
            db: Arc::downgrade(&self.db),
            running: Arc::downgrade(&self.running),
            started: Arc::downgrade(&self.started),
        }
    }

    pub fn new(db: Arc<Database>) -> Self {
        Self {
            db,
            running: Arc::new(Mutex::new(HashSet::new())),
            started: Arc::new(AtomicBool::new(false)),
        }
    }

    fn load(&self, provider_id: &str) -> Result<Option<StoredBatch>, String> {
        self.db
            .get_setting(&storage_key(provider_id))
            .map_err(|_| "读取测试结果失败".to_string())?
            .map(|value| {
                let mut batch: StoredBatch =
                    serde_json::from_str(&value).map_err(|_| "测试结果无法读取".to_string())?;
                // Older versions only stored the latest batch. Recover that
                // round without sending a request or counting progress events.
                if !batch.result.running && batch.result.daily_history.is_empty() {
                    batch.result.record_round();
                }
                batch.result.retain_day(&Local::now());
                Ok(batch)
            })
            .transpose()
    }

    async fn load_async(&self, provider_id: &str) -> Result<Option<StoredBatch>, String> {
        let service = self.clone();
        let id = provider_id.to_string();
        self.db
            .run_blocking(move |_| service.load(&id).map_err(crate::error::AppError::Message))
            .await
            .map_err(|_| "读取测试结果失败".to_string())
    }

    pub fn get_results(&self) -> Result<HashMap<String, ModelIntelligenceTestResult>, String> {
        let providers = self
            .db
            .get_provider_rows(&AppType::Codex)
            .map_err(|_| "读取供应商配置失败".to_string())?;
        let mut results = HashMap::new();
        for (id, provider) in providers.readable {
            let Ok(current) = snapshot(&provider) else {
                continue;
            };
            if let Ok(Some(batch)) = self.load(&id) {
                if batch.fingerprint == current.fingerprint {
                    results.insert(id, batch.result);
                }
            }
        }
        Ok(results)
    }

    async fn current_snapshot(&self, provider_id: &str) -> Result<TestSnapshot, String> {
        let id = provider_id.to_string();
        let provider = self
            .db
            .run_blocking(move |db| db.get_provider_by_id(&id, &AppType::Codex))
            .await
            .map_err(|_| "读取供应商配置失败".to_string())?
            .ok_or_else(|| "供应商已删除".to_string())?;
        snapshot(&provider)
    }

    async fn check_revision(&self, provider_id: &str, fingerprint: &str) -> Result<(), String> {
        let current = self.current_snapshot(provider_id).await?;
        if current.fingerprint != fingerprint {
            Err("供应商测试配置已更改，旧测试已停止".into())
        } else {
            Ok(())
        }
    }

    async fn save(
        &self,
        batch: &StoredBatch,
        app_handle: Option<&tauri::AppHandle>,
    ) -> Result<(), String> {
        let key = storage_key(&batch.result.provider_id);
        let value = serde_json::to_string(batch).map_err(|_| "无法保存测试结果".to_string())?;
        self.db
            .run_blocking(move |db| db.set_setting(&key, &value))
            .await
            .map_err(|_| "保存测试结果失败".to_string())?;
        if let Some(app) = app_handle {
            let _ = app.emit(
                "model-intelligence-test-updated",
                UpdatedEvent {
                    app_type: "codex".into(),
                    provider_id: batch.result.provider_id.clone(),
                    result: batch.result.clone(),
                },
            );
        }
        Ok(())
    }

    pub async fn start_test(
        &self,
        provider_id: String,
        app_handle: Option<tauri::AppHandle>,
        automatic: bool,
    ) -> Result<ModelIntelligenceTestResult, String> {
        let current = Arc::new(self.current_snapshot(&provider_id).await?);
        let acquired = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider_id.clone());
        if !acquired {
            return self
                .load_async(&provider_id)
                .await?
                .map(|batch| batch.result)
                .ok_or_else(|| "该供应商正在测试".to_string());
        }
        let guard = RunningGuard {
            running: self.running.clone(),
            provider_id: provider_id.clone(),
        };
        // Re-read after acquiring the provider guard so an in-flight completion
        // cannot be overwritten with a stale pre-lock snapshot.
        let existing = self
            .load_async(&provider_id)
            .await?
            .filter(|batch| batch.fingerprint == current.fingerprint);
        let now = chrono::Utc::now().timestamp_millis();
        if automatic
            && existing
                .as_ref()
                .is_some_and(|batch| !is_due(batch, &current.config, now))
        {
            return Ok(existing.unwrap().result);
        }
        let batch = match existing {
            Some(batch) if batch.result.running => batch,
            previous => {
                let mut batch = new_batch(&provider_id, &current, now);
                if let Some(previous) = previous {
                    batch.result.daily_history = previous.result.daily_history;
                }
                batch
            }
        };
        let api = ApiClient::production(&current.url, current.proxy_url.as_deref())?;
        self.save(&batch, app_handle.as_ref()).await?;
        let result = batch.result.clone();
        let batch = Arc::new(AsyncMutex::new(batch));
        let service = self.clone();
        tauri::async_runtime::spawn(async move {
            let _guard = guard;
            if service
                .run_batch(&api, current, batch, app_handle.as_ref())
                .await
                .is_err()
            {
                // Never log server messages, URLs, keys, or raw response bodies.
                log::warn!("保存模型指纹检测进度失败");
            }
        });
        Ok(result)
    }

    async fn run_batch(
        &self,
        api: &ApiClient,
        snapshot: Arc<TestSnapshot>,
        batch: Arc<AsyncMutex<StoredBatch>>,
        app: Option<&tauri::AppHandle>,
    ) -> Result<(), String> {
        // Test one model at a time, with all enabled keys in parallel.
        for model_index in 0..snapshot.config.models.len() {
            let indices: Vec<usize> = {
                let batch = batch.lock().await;
                batch
                    .result
                    .models
                    .iter()
                    .enumerate()
                    .filter_map(|(i, result)| {
                        (i / snapshot.keys.len() == model_index && result.status == "running")
                            .then_some(i)
                    })
                    .collect()
            };
            let mut jobs = FuturesUnordered::new();
            for index in indices {
                let batch = batch.clone();
                let snapshot = &snapshot;
                jobs.push(async move {
                    let (index, outcome) = self
                        .run_task(api, snapshot, batch.clone(), index, app)
                        .await;
                    let mut batch = batch.lock().await;
                    apply_outcome(&mut batch.result.models[index], outcome, &snapshot.secrets);
                    self.save(&batch, app).await
                });
            }
            // Keep polling sibling tasks while a result waits for the batch lock.
            // A sibling may hold it across save().await and needs polling to release it.
            while let Some(result) = jobs.next().await {
                result?;
            }
        }
        let mut batch = batch.lock().await;
        batch.result.finish(Local::now());
        self.save(&batch, app).await
    }

    async fn run_task(
        &self,
        api: &ApiClient,
        snapshot: &TestSnapshot,
        batch: Arc<AsyncMutex<StoredBatch>>,
        index: usize,
        app: Option<&tauri::AppHandle>,
    ) -> (usize, Result<Round, String>) {
        let result = match tokio::time::timeout(
            Duration::from_millis(JOB_DEADLINE_MS as u64),
            self.run_task_inner(api, snapshot, batch, index, app),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err("模型指纹检测超过 10 分钟，已停止请求".into()),
        };
        (index, result)
    }

    async fn run_task_inner(
        &self,
        api: &ApiClient,
        snapshot: &TestSnapshot,
        batch: Arc<AsyncMutex<StoredBatch>>,
        index: usize,
        app: Option<&tauri::AppHandle>,
    ) -> Result<Round, String> {
        let (provider_id, mut task) = {
            let batch = batch.lock().await;
            (batch.result.provider_id.clone(), batch.tasks[index].clone())
        };
        self.check_revision(&provider_id, &snapshot.fingerprint)
            .await?;
        if task.submission_started {
            return Err("上次测试请求被中断，未重复发送；请手动重试或等待下次定时测试".into());
        }
        let detector = fingerprint::load(api).await?;
        let challenges = fingerprint::challenges()?;
        self.check_revision(&provider_id, &snapshot.fingerprint)
            .await?;
        task.submission_started = true;
        task.started_at = chrono::Utc::now().timestamp_millis();
        {
            let mut batch = batch.lock().await;
            batch.tasks[index] = task.clone();
            batch.result.models[index].tested_at = task.started_at;
            self.save(&batch, app).await?;
        }
        let request =
            fingerprint::run(api, snapshot, index, detector, challenges, &task.session_id);
        tokio::pin!(request);
        let mut revision_check = tokio::time::interval(Duration::from_secs(1));
        revision_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                response = &mut request => {
                    // A just-completed response must not republish stale results.
                    self.check_revision(&provider_id, &snapshot.fingerprint).await?;
                    return response;
                }
                _ = revision_check.tick() => {
                    self.check_revision(&provider_id, &snapshot.fingerprint).await?;
                }
            }
        }
    }
}

fn new_batch(provider_id: &str, snapshot: &TestSnapshot, now: i64) -> StoredBatch {
    let mut models = Vec::new();
    for model in &snapshot.config.models {
        for key in &snapshot.keys {
            models.push(ModelIntelligenceModelResult {
                model: clean_text(model, &snapshot.secrets),
                key_id: clean_text(&key.id, &snapshot.secrets),
                key_name: key
                    .name
                    .as_ref()
                    .map(|name| clean_text(name, &snapshot.secrets)),
                status: "running".into(),
                success: false,
                response_time_ms: None,
                tested_at: now,
                answer: None,
                error: None,
                input_tokens: None,
                output_tokens: None,
                fingerprint: None,
            });
        }
    }
    let tasks = (0..models.len())
        .map(|_| StoredTask {
            session_id: new_session_id(),
            submission_started: false,
            started_at: now,
        })
        .collect();
    StoredBatch {
        fingerprint: snapshot.fingerprint.clone(),
        tasks,
        result: ModelIntelligenceTestResult {
            provider_id: provider_id.into(),
            app_type: "codex".into(),
            tested_at: now,
            running: true,
            models,
            daily_history: Vec::new(),
        },
    }
}

fn apply_outcome(
    result: &mut ModelIntelligenceModelResult,
    outcome: Result<Round, String>,
    secrets: &[String],
) {
    let now = chrono::Utc::now().timestamp_millis();
    result.success = false;
    result.answer = None;
    result.fingerprint = None;
    result.error = None;
    result.input_tokens = None;
    result.output_tokens = None;
    result.response_time_ms = Some(now.saturating_sub(result.tested_at) as u64);
    result.tested_at = now;
    match outcome {
        Err(error) => {
            result.status = "error".into();
            result.error = Some(clean_text(&error, secrets));
        }
        Ok(mut round) => {
            let decision = round.fingerprint.decision;
            result.success = decision == lmfpd::Decision::Scored;
            result.status = match decision {
                lmfpd::Decision::Scored => "scored",
                lmfpd::Decision::Partial => "partial",
                lmfpd::Decision::Unscorable => "unscorable",
                lmfpd::Decision::NotModel => "not_model",
            }
            .into();
            for sample in &mut round.fingerprint.samples {
                sample.error = sample
                    .error
                    .as_deref()
                    .map(|error| clean_text(error, secrets));
            }
            result.input_tokens = round.input_tokens;
            result.output_tokens = round.output_tokens;
            result.fingerprint = Some(round.fingerprint);
        }
    }
}

/// Start once after AppState has been managed by Tauri; checks survive page changes.
pub fn start_background_checks(state: AppState, app_handle: tauri::AppHandle) {
    if state
        .model_intelligence_test
        .started
        .swap(true, Ordering::AcqRel)
    {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let providers = state
                .db
                .run_blocking(|db| db.get_provider_rows(&AppType::Codex))
                .await;
            if let Ok(providers) = providers {
                for (id, provider) in providers.readable {
                    if provider
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.model_intelligence_test.as_ref())
                        .is_some_and(|config| config.enabled)
                    {
                        let _ = state
                            .model_intelligence_test
                            .start_test(id, Some(app_handle.clone()), true)
                            .await;
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests;
