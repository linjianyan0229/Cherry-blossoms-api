//! Opt-in Codex candy benchmarks through the public manxue.ai API.
//! Credentials are sent only when explicitly configured; saved jobs contain no keys.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{stream::FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::Emitter;
use tokio::sync::Mutex as AsyncMutex;

use crate::app_config::AppType;
use crate::database::Database;
use crate::provider::{ApiKeyCandidate, ApiKeyPool, ModelIntelligenceTest, Provider};
use crate::proxy::providers::{CodexAdapter, ProviderAdapter};
use crate::store::AppState;

const API_URL: &str = "https://manxue.ai/api/v1/tests";
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const JOB_DEADLINE_MS: i64 = 10 * 60 * 1000;
const MAX_RETRIES: usize = 2;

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
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdatedEvent {
    provider_id: String,
    app_type: String,
    result: ModelIntelligenceTestResult,
}

// Task IDs authorize remote result reads, so they never reach events, UI, or logs.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredTask {
    index: usize,
    idempotency_key: String,
    submission_started: bool,
    remote_task_id: Option<String>,
    started_at: i64,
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
    base_url: String,
    keys: Vec<ApiKeyCandidate>,
    secrets: Vec<String>,
    fingerprint: String,
}

#[derive(Clone)]
struct ApiClient {
    url: String,
    client: reqwest::Client,
    poll_interval: Duration,
    request_timeout: Duration,
}

impl ApiClient {
    fn production() -> Result<Self, String> {
        Ok(Self {
            url: API_URL.into(),
            client: crate::proxy::http_client::no_redirect_for_url(API_URL)
                .map_err(|_| "无法创建糖果测试连接".to_string())?,
            poll_interval: Duration::from_secs(3),
            request_timeout: Duration::from_secs(20),
        })
    }

    async fn cancel(&self, id: &str) {
        let _ = self
            .client
            .delete(format!("{}/{id}", self.url))
            .timeout(Duration::from_secs(5))
            .send()
            .await;
    }

    async fn request_json(
        &self,
        method: reqwest::Method,
        task_id: Option<&str>,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
        secrets: &[String],
    ) -> Result<Value, String> {
        let url = task_id.map_or_else(|| self.url.clone(), |id| format!("{}/{id}", self.url));
        for attempt in 0..=MAX_RETRIES {
            let mut request = self
                .client
                .request(method.clone(), &url)
                .timeout(self.request_timeout);
            if let Some(body) = body {
                request = request.json(body);
            }
            if let Some(key) = idempotency_key {
                request = request.header("Idempotency-Key", key);
            }
            // Network-uncertain POST failures are not retried: IP-scoped remote
            // idempotency cannot protect a client whose proxy changes its IP.
            let response = request
                .send()
                .await
                .map_err(|_| "满血 AI 请求失败或超时".to_string())?;
            let status = response.status();
            if matches!(status.as_u16(), 429 | 503) && attempt < MAX_RETRIES {
                let delay = retry_delay(response.headers().get("Retry-After"), attempt)
                    .ok_or_else(|| "满血 AI 要求较长时间退避，请稍后重试".to_string())?;
                tokio::time::sleep(delay).await;
                continue;
            }
            let mut bytes = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| "读取满血 AI 响应失败".to_string())?;
                if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                    return Err("满血 AI 响应过大".into());
                }
                bytes.extend_from_slice(&chunk);
            }
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| format!("满血 AI 返回了无效响应（HTTP {}）", status.as_u16()))?;
            if !status.is_success() {
                let message = value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("请求未成功");
                return Err(clean_text(
                    &format!("满血 AI HTTP {}：{message}", status.as_u16()),
                    secrets,
                ));
            }
            if method == reqwest::Method::POST && status != reqwest::StatusCode::ACCEPTED {
                return Err("满血 AI 未接受异步测试任务".into());
            }
            return Ok(value);
        }
        Err("满血 AI 暂时繁忙，请稍后重试".into())
    }
}

fn retry_delay(value: Option<&reqwest::header::HeaderValue>, attempt: usize) -> Option<Duration> {
    let seconds = value.and_then(|v| v.to_str().ok()).and_then(|v| {
        v.parse::<u64>().ok().or_else(|| {
            chrono::DateTime::parse_from_rfc2822(v)
                .ok()
                .map(|date| (date.timestamp() - chrono::Utc::now().timestamp()).max(0) as u64)
        })
    });
    let seconds = seconds.unwrap_or(1 << attempt).max(1);
    // Never retry earlier than Retry-After. Long delays fail this local run.
    (seconds <= 60).then(|| {
        Duration::from_secs(seconds)
            + Duration::from_millis((uuid::Uuid::new_v4().as_u128() % 250) as u64)
    })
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
        .ok_or_else(|| "请先启用并保存模型智商测试".to_string())?
        .clone();
    config.validate()?;
    let adapter = CodexAdapter::new();
    if crate::proxy::providers::should_convert_codex_responses_to_chat(provider, "/responses")
        || crate::proxy::providers::should_convert_codex_responses_to_anthropic(
            provider,
            "/responses",
        )
    {
        return Err("满血 AI 糖果测试仅支持 Codex Responses 接口".into());
    }
    let primary_key = crate::services::api_key_pool::primary_api_key(&AppType::Codex, provider)
        .ok_or_else(|| "糖果测试需要供应商的静态 API Key".to_string())?;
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
        .map_err(|_| "糖果测试需要公网 HTTPS Base URL".to_string())?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("糖果测试需要不含用户名、密码或查询参数的 HTTPS Base URL".into());
    }
    let full_url = if parsed.path().trim_end_matches('/').ends_with("/responses") {
        configured_url.trim_end_matches('/').to_string()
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
    let base_url = full_url
        .strip_suffix("/responses")
        .ok_or_else(|| "无法解析 Codex Responses 请求地址".to_string())?
        .to_string();
    let mut secrets: Vec<String> = keys.iter().map(|k| k.api_key.clone()).collect();
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut hash = Sha256::new();
    hash_field(
        &mut hash,
        &serde_json::to_vec(&config).map_err(|_| "无法读取测试配置".to_string())?,
    );
    hash_field(&mut hash, base_url.as_bytes());
    hash_field(
        &mut hash,
        &serde_json::to_vec(&provider.settings_config)
            .map_err(|_| "无法读取供应商配置".to_string())?,
    );
    for key in &keys {
        hash_field(&mut hash, key.id.as_bytes());
        hash_field(&mut hash, key.api_key.as_bytes());
        hash_field(&mut hash, key.name.as_deref().unwrap_or("").as_bytes());
    }
    Ok(TestSnapshot {
        config,
        base_url,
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
            .map(|value| serde_json::from_str(&value).map_err(|_| "测试结果无法读取".to_string()))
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
        let batch = if let Some(existing) = existing.filter(|batch| batch.result.running) {
            existing
        } else {
            new_batch(&provider_id, &current, now)
        };
        let api = ApiClient::production()?;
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
                // Never log server messages, URLs, task IDs, keys, or raw response bodies.
                log::warn!("保存模型智商测试进度失败");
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
        // Each model is a round; all enabled keys run concurrently in that round.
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
                jobs.push(self.run_task(api, &snapshot, batch.clone(), index, app));
            }
            while let Some((index, outcome)) = jobs.next().await {
                let mut batch = batch.lock().await;
                apply_outcome(&mut batch.result.models[index], outcome, &snapshot.secrets);
                self.save(&batch, app).await?;
            }
        }
        let mut batch = batch.lock().await;
        batch.result.running = false;
        batch.result.tested_at = chrono::Utc::now().timestamp_millis();
        self.save(&batch, app).await
    }

    async fn run_task(
        &self,
        api: &ApiClient,
        snapshot: &TestSnapshot,
        batch: Arc<AsyncMutex<StoredBatch>>,
        index: usize,
        app: Option<&tauri::AppHandle>,
    ) -> (usize, Result<Value, String>) {
        let budget_ms = {
            let batch = batch.lock().await;
            let task = &batch.tasks[index];
            if task.remote_task_id.is_some() {
                let remaining = JOB_DEADLINE_MS
                    .saturating_sub(
                        chrono::Utc::now()
                            .timestamp_millis()
                            .saturating_sub(task.started_at),
                    )
                    .max(0);
                // Completed tasks remain retrievable for an hour. Every known
                // task gets a full bounded read even near the local deadline.
                remaining.max((api.request_timeout + Duration::from_secs(5)).as_millis() as i64)
            } else {
                JOB_DEADLINE_MS
            }
        };
        let result = match tokio::time::timeout(
            Duration::from_millis(budget_ms as u64),
            self.run_task_inner(api, snapshot, batch.clone(), index, app),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                let id = batch.lock().await.tasks[index].remote_task_id.clone();
                if let Some(id) = id {
                    api.cancel(&id).await;
                }
                Err("糖果测试超过 10 分钟，已停止查询".into())
            }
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
    ) -> Result<Value, String> {
        let (provider_id, mut task) = {
            let batch = batch.lock().await;
            (batch.result.provider_id.clone(), batch.tasks[index].clone())
        };
        self.check_revision(&provider_id, &snapshot.fingerprint)
            .await?;
        let key = &snapshot.keys[index % snapshot.keys.len()];
        let model = &snapshot.config.models[index / snapshot.keys.len()];
        if task.remote_task_id.is_none() {
            if task.submission_started {
                return Err("上次提交被中断，未重复创建远程任务；请手动重试".into());
            }
            task.submission_started = true;
            task.started_at = chrono::Utc::now().timestamp_millis();
            {
                let mut batch = batch.lock().await;
                batch.tasks[index] = task.clone();
                batch.result.models[index].tested_at = task.started_at;
                self.save(&batch, app).await?;
            }
            let body = json!({ "benchmark": "candy", "base_url": snapshot.base_url,
                "api_key": key.api_key, "model": model,
                "reasoning_effort": snapshot.config.reasoning_effort.as_deref().unwrap_or("low") });
            let response = api
                .request_json(
                    reqwest::Method::POST,
                    None,
                    Some(&body),
                    Some(&task.idempotency_key),
                    &snapshot.secrets,
                )
                .await?;
            let id = response
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| {
                    !id.is_empty()
                        && id.len() <= 128
                        && id
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                })
                .ok_or_else(|| "满血 AI 未返回有效任务 ID".to_string())?;
            task.remote_task_id = Some(id.to_string());
            {
                let mut batch = batch.lock().await;
                batch.tasks[index] = task.clone();
                self.save(&batch, app).await?;
            }
        }
        let id = task.remote_task_id.as_deref().unwrap();
        loop {
            if let Err(error) = self
                .check_revision(&provider_id, &snapshot.fingerprint)
                .await
            {
                api.cancel(id).await;
                return Err(error);
            }
            let response = api
                .request_json(
                    reqwest::Method::GET,
                    Some(id),
                    None,
                    None,
                    &snapshot.secrets,
                )
                .await?;
            if response.get("benchmark").and_then(Value::as_str) != Some("candy") {
                return Err("满血 AI 返回了错误的检测类别".into());
            }
            match response.get("status").and_then(Value::as_str) {
                Some("succeeded" | "failed" | "cancelled") => return Ok(response),
                Some("running") => {
                    if chrono::Utc::now()
                        .timestamp_millis()
                        .saturating_sub(task.started_at)
                        > JOB_DEADLINE_MS
                    {
                        api.cancel(id).await;
                        return Err("糖果测试超过 10 分钟，已停止查询".into());
                    }
                    tokio::time::sleep(api.poll_interval).await
                }
                _ => return Err("满血 AI 返回了未知任务状态".into()),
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
            });
        }
    }
    let tasks = (0..models.len())
        .map(|index| StoredTask {
            index,
            idempotency_key: uuid::Uuid::new_v4().to_string(),
            submission_started: false,
            remote_task_id: None,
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
        },
    }
}

fn apply_outcome(
    result: &mut ModelIntelligenceModelResult,
    outcome: Result<Value, String>,
    secrets: &[String],
) {
    let now = chrono::Utc::now().timestamp_millis();
    result.success = false;
    result.answer = None;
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
        Ok(response) => {
            let candy = &response["candy"];
            result.success = response["status"] == "succeeded" && candy["status"] == "passed";
            result.status = if result.success {
                "passed"
            } else if candy["status"] == "incorrect" {
                "incorrect"
            } else {
                "error"
            }
            .into();
            result.answer = candy["answer"]
                .as_str()
                .map(|answer| clean_text(answer, secrets));
            result.response_time_ms = candy["duration_ms"].as_u64().or(result.response_time_ms);
            result.input_tokens = candy["input_tokens"].as_u64();
            result.output_tokens = candy["output_tokens"].as_u64();
            if !result.success {
                result.error = Some(clean_text(
                    response["error"]
                        .as_str()
                        .or_else(|| candy["error"].as_str())
                        .unwrap_or(if result.status == "incorrect" {
                            "糖果测试答案不符"
                        } else {
                            "糖果测试未通过或远程任务未完成"
                        }),
                    secrets,
                ));
            }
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
mod tests {
    use super::*;
    use axum::{
        extract::{Path, State},
        http::StatusCode,
        routing::{get, post},
        Json, Router,
    };
    use std::sync::atomic::AtomicUsize;

    fn provider(models: &[&str], multi_key: bool) -> Provider {
        let mut provider = Provider::with_id(
            "candy-provider".into(),
            "Candy".into(),
            json!({"base_url":"https://api.example.com", "auth":{"OPENAI_API_KEY":"secret-primary-candy"}}),
            None,
        );
        provider.meta = Some(
            serde_json::from_value(json!({
                "modelIntelligenceTest":{"enabled":true,"models":models,"intervalHours":1},
                "apiKeyPool":{"enabled":multi_key,"primaryName":"github","keys":[
                    {"id":"secondary","name":"linuxdo","apiKey":"secret-secondary-candy"}
                ]}
            }))
            .unwrap(),
        );
        provider
    }

    #[test]
    fn config_defaults_and_invalid_values() {
        let config: ModelIntelligenceTest = serde_json::from_value(json!({})).unwrap();
        assert!(!config.enabled);
        assert_eq!(config.interval_hours, 1.0);
        for value in [
            json!({"enabled":true,"models":[],"intervalHours":1}),
            json!({"enabled":true,"models":["x","x"],"intervalHours":1}),
            json!({"enabled":true,"models":["x"],"intervalHours":0}),
            json!({"enabled":true,"models":["x"],"intervalHours":8761}),
            json!({"enabled":true,"models":["x"],"reasoningEffort":"unknown"}),
        ] {
            assert!(serde_json::from_value::<ModelIntelligenceTest>(value)
                .unwrap()
                .validate()
                .is_err());
        }
    }

    #[test]
    fn native_responses_url_and_effective_key_pool_are_preserved() {
        let mut p = provider(&["m1", "m2"], true);
        assert_eq!(snapshot(&p).unwrap().base_url, "https://api.example.com/v1");
        assert_eq!(snapshot(&p).unwrap().keys.len(), 2);
        p.settings_config["base_url"] = json!("https://api.example.com/custom");
        assert_eq!(
            snapshot(&p).unwrap().base_url,
            "https://api.example.com/custom"
        );
        p.settings_config["base_url"] = json!("https://api.example.com/custom/responses");
        p.meta.as_mut().unwrap().is_full_url = Some(true);
        assert_eq!(
            snapshot(&p).unwrap().base_url,
            "https://api.example.com/custom"
        );
        p.meta
            .as_mut()
            .unwrap()
            .api_key_pool
            .as_mut()
            .unwrap()
            .enabled = false;
        let only_primary = snapshot(&p).unwrap();
        assert_eq!(only_primary.keys.len(), 1);
        assert_eq!(only_primary.keys[0].id, "primary");
        p.meta.as_mut().unwrap().api_format = Some("openai_chat".into());
        assert!(snapshot(&p).is_err());
        p.meta.as_mut().unwrap().api_format = Some("anthropic".into());
        assert!(snapshot(&p).is_err());
        p.meta.as_mut().unwrap().api_format = None;
        p.settings_config["base_url"] = json!("http://localhost:4444");
        assert!(snapshot(&p).is_err());
    }

    #[test]
    fn remote_grade_is_the_only_success_signal_and_secrets_are_redacted() {
        let snapshot = snapshot(&provider(&["m1"], true)).unwrap();
        let mut batch = new_batch("p", &snapshot, 1);
        apply_outcome(
            &mut batch.result.models[0],
            Ok(json!({"status":"succeeded", "candy":{
                "status":"incorrect", "answer":"mentions 21 and secret-secondary-candy", "duration_ms":123,
                "input_tokens":10,"output_tokens":20
            }})),
            &snapshot.secrets,
        );
        assert!(!batch.result.models[0].success);
        assert_eq!(batch.result.models[0].response_time_ms, Some(123));
        assert_eq!(batch.result.models[0].output_tokens, Some(20));
        assert!(batch.result.models[0]
            .answer
            .as_ref()
            .unwrap()
            .contains("[REDACTED]"));
        apply_outcome(
            &mut batch.result.models[1],
            Ok(json!({"status":"failed", "error":"secret-primary-candy",
            "candy":{"status":"passed"}})),
            &snapshot.secrets,
        );
        assert!(!batch.result.models[1].success);
        assert_eq!(batch.result.models[1].error.as_deref(), Some("[REDACTED]"));
        apply_outcome(
            &mut batch.result.models[1],
            Ok(json!({"status":"succeeded",
            "candy":{"status":"passed", "answer":"21"}})),
            &snapshot.secrets,
        );
        assert!(batch.result.models[1].success);
        let encoded = serde_json::to_string(&batch).unwrap();
        assert!(!encoded.contains("secret-primary-candy"));
        assert!(!encoded.contains("secret-secondary-candy"));
    }

    #[test]
    fn retry_after_is_honored_without_early_retry_for_long_delays() {
        let short = reqwest::header::HeaderValue::from_static("3");
        assert!(retry_delay(Some(&short), 0).unwrap() >= Duration::from_secs(3));
        let long = reqwest::header::HeaderValue::from_static("600");
        assert!(retry_delay(Some(&long), 0).is_none());
    }

    #[derive(Clone)]
    struct FakeServer {
        submissions: Arc<Mutex<Vec<Value>>>,
        idempotency: Arc<Mutex<Vec<String>>>,
        polls: Arc<AtomicUsize>,
        barrier: Option<Arc<tokio::sync::Barrier>>,
        fail_get: bool,
        poll_delay: Duration,
        retry_submit: Arc<AtomicUsize>,
        revision_change: Option<(Arc<Database>, Provider)>,
    }

    impl Default for FakeServer {
        fn default() -> Self {
            Self {
                submissions: Default::default(),
                idempotency: Default::default(),
                polls: Default::default(),
                barrier: None,
                fail_get: false,
                poll_delay: Duration::ZERO,
                retry_submit: Default::default(),
                revision_change: None,
            }
        }
    }

    async fn submit(
        State(state): State<FakeServer>,
        headers: axum::http::HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, axum::http::HeaderMap, Json<Value>) {
        state
            .idempotency
            .lock()
            .unwrap()
            .push(headers["Idempotency-Key"].to_str().unwrap().to_string());
        state.submissions.lock().unwrap().push(body.clone());
        if state
            .retry_submit
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert("Retry-After", "1".parse().unwrap());
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                headers,
                Json(json!({"error":"busy"})),
            );
        }
        if let Some(barrier) = state.barrier {
            barrier.wait().await;
        }
        if let Some((db, mut provider)) = state.revision_change {
            provider
                .meta
                .as_mut()
                .unwrap()
                .model_intelligence_test
                .as_mut()
                .unwrap()
                .models = vec!["changed".into()];
            db.save_provider(&AppType::Codex, &provider).unwrap();
        }
        (
            StatusCode::ACCEPTED,
            axum::http::HeaderMap::new(),
            Json(json!({
                "id":format!("task-{}-{}", body["model"].as_str().unwrap(),
                    if body["api_key"] == "secret-primary-candy" {"primary"} else {"secondary"}),
                "benchmark":"candy", "status":"running", "phase":"generating"
            })),
        )
    }

    async fn poll(
        Path(id): Path<String>,
        State(state): State<FakeServer>,
    ) -> (StatusCode, Json<Value>) {
        state.polls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(state.poll_delay).await;
        if state.fail_get {
            return (StatusCode::NOT_FOUND, Json(json!({"error":"expired"})));
        }
        let status = if id.ends_with("secondary") {
            "incorrect"
        } else {
            "passed"
        };
        (
            StatusCode::OK,
            Json(json!({"id":id,"benchmark":"candy", "status":"succeeded",
            "candy":{"status":status,"duration_ms":42,"answer":"21"}})),
        )
    }

    async fn api(state: FakeServer) -> (ApiClient, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/tests", post(submit))
            .route("/tests/:id", get(poll))
            .with_state(state);
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (
            ApiClient {
                url: format!("http://{address}/tests"),
                client: reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap(),
                poll_interval: Duration::from_millis(1),
                request_timeout: Duration::from_secs(3),
            },
            handle,
        )
    }

    async fn run_fixture(
        p: Provider,
        state: FakeServer,
        existing: Option<StoredBatch>,
    ) -> (ModelIntelligenceTestService, StoredBatch) {
        let db = state
            .revision_change
            .as_ref()
            .map(|(db, _)| db.clone())
            .unwrap_or_else(|| Arc::new(Database::memory().unwrap()));
        db.save_provider(&AppType::Codex, &p).unwrap();
        let service = ModelIntelligenceTestService::new(db);
        let snapshot = Arc::new(snapshot(&p).unwrap());
        let batch = Arc::new(AsyncMutex::new(existing.unwrap_or_else(|| {
            new_batch(&p.id, &snapshot, chrono::Utc::now().timestamp_millis())
        })));
        let (api, server) = api(state).await;
        tokio::time::timeout(
            Duration::from_secs(10),
            service.run_batch(&api, snapshot, batch.clone(), None),
        )
        .await
        .unwrap()
        .unwrap();
        server.abort();
        let saved = batch.lock().await.clone();
        (service, saved)
    }

    #[tokio::test]
    async fn each_model_tests_all_keys_concurrently_and_reports_them_separately() {
        let state = FakeServer {
            barrier: Some(Arc::new(tokio::sync::Barrier::new(2))),
            ..Default::default()
        };
        let submissions = state.submissions.clone();
        let (_, batch) = run_fixture(provider(&["m1", "m2"], true), state, None).await;
        assert!(!batch.result.running);
        assert_eq!(batch.result.models.len(), 4);
        assert!(batch.result.models[0].success);
        assert!(!batch.result.models[1].success);
        assert!(batch.result.models[2].success);
        assert!(!batch.result.models[3].success);
        let bodies = submissions.lock().unwrap();
        assert_eq!(bodies.len(), 4);
        assert!(bodies[..2].iter().all(|body| body["model"] == "m1"));
        assert!(bodies[2..].iter().all(|body| body["model"] == "m2"));
        for body in bodies.iter() {
            assert_eq!(body["benchmark"], "candy");
            assert_eq!(body["base_url"], "https://api.example.com/v1");
            assert_eq!(body["reasoning_effort"], "low");
            assert!(body.get("prompt").is_none());
            assert!(body.get("expectedAnswer").is_none());
        }
        assert_eq!(batch.result.models[1].key_name.as_deref(), Some("linuxdo"));
    }

    #[tokio::test]
    async fn resumes_known_task_after_restart_without_resubmitting_and_filters_edited_config() {
        let p = provider(&["m1"], false);
        let snapshot = snapshot(&p).unwrap();
        let mut existing = new_batch(&p.id, &snapshot, chrono::Utc::now().timestamp_millis());
        existing.tasks[0].submission_started = true;
        existing.tasks[0].remote_task_id = Some("existing-primary".into());
        existing.tasks[0].started_at = chrono::Utc::now().timestamp_millis() - 15 * 60 * 1000;
        let state = FakeServer::default();
        let submissions = state.submissions.clone();
        let (service, batch) = run_fixture(p.clone(), state, Some(existing)).await;
        assert_eq!(submissions.lock().unwrap().len(), 0);
        assert!(batch.result.models[0].success);
        let fresh_service = ModelIntelligenceTestService::new(service.db.clone());
        assert!(fresh_service.get_results().unwrap().contains_key(&p.id));
        let mut edited = p;
        edited.settings_config["auth"]["OPENAI_API_KEY"] = json!("new-key");
        fresh_service
            .db
            .save_provider(&AppType::Codex, &edited)
            .unwrap();
        assert!(fresh_service.get_results().unwrap().is_empty());
    }

    #[tokio::test]
    async fn near_deadline_delayed_terminal_result_is_restored_without_resubmitting() {
        let p = provider(&["m1"], false);
        let snapshot = snapshot(&p).unwrap();
        let mut existing = new_batch(&p.id, &snapshot, chrono::Utc::now().timestamp_millis());
        existing.tasks[0].submission_started = true;
        existing.tasks[0].remote_task_id = Some("existing-primary".into());
        existing.tasks[0].started_at =
            chrono::Utc::now().timestamp_millis() - JOB_DEADLINE_MS + 500;
        let state = FakeServer {
            poll_delay: Duration::from_millis(750),
            ..Default::default()
        };
        let submissions = state.submissions.clone();
        let polls = state.polls.clone();
        let (_, batch) = run_fixture(p, state, Some(existing)).await;
        assert!(submissions.lock().unwrap().is_empty());
        assert_eq!(polls.load(Ordering::SeqCst), 1);
        assert!(batch.result.models[0].success);
    }

    #[tokio::test]
    async fn schedule_respects_saved_interval_and_manual_requests_do_not_overlap() {
        let p = provider(&["m1"], false);
        let snapshot = snapshot(&p).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let mut batch = new_batch(&p.id, &snapshot, now);
        batch.result.running = false;
        assert!(!is_due(&batch, &snapshot.config, now + 3_599_000));
        assert!(is_due(&batch, &snapshot.config, now + 3_600_000));
        let db = Arc::new(Database::memory().unwrap());
        db.save_provider(&AppType::Codex, &p).unwrap();
        let service = ModelIntelligenceTestService::new(db);
        service.save(&batch, None).await.unwrap();
        // Returns the recent result before constructing any network client/task.
        let unchanged = service.start_test(p.id.clone(), None, true).await.unwrap();
        assert!(!unchanged.running);
        assert!(service.running.lock().unwrap().is_empty());
        batch.result.running = true;
        assert!(is_due(&batch, &snapshot.config, now));
        service.save(&batch, None).await.unwrap();
        service.running.lock().unwrap().insert(p.id.clone());
        assert!(service.start_test(p.id, None, false).await.unwrap().running);
        assert_eq!(service.running.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn interrupted_or_expired_submission_never_creates_another_task() {
        for known_task in [false, true] {
            let p = provider(&["m1"], false);
            let snapshot = snapshot(&p).unwrap();
            let mut existing = new_batch(&p.id, &snapshot, chrono::Utc::now().timestamp_millis());
            existing.tasks[0].submission_started = true;
            existing.tasks[0].remote_task_id = known_task.then(|| "expired-primary".into());
            let state = FakeServer {
                fail_get: true,
                ..Default::default()
            };
            let submissions = state.submissions.clone();
            let (_, batch) = run_fixture(p, state, Some(existing)).await;
            assert!(submissions.lock().unwrap().is_empty());
            assert!(!batch.result.models[0].success);
            assert_eq!(batch.result.models[0].status, "error");
        }
    }

    #[tokio::test]
    async fn configuration_change_stops_queries_and_old_results_are_not_returned() {
        let db = Arc::new(Database::memory().unwrap());
        let p = provider(&["m1"], false);
        let state = FakeServer {
            revision_change: Some((db, p.clone())),
            ..Default::default()
        };
        let polls = state.polls.clone();
        let (service, batch) = run_fixture(p, state, None).await;
        assert_eq!(polls.load(Ordering::SeqCst), 0);
        assert!(!batch.result.models[0].success);
        assert!(service.get_results().unwrap().is_empty());
    }

    #[tokio::test]
    async fn submission_retries_keep_the_exact_idempotency_key() {
        let state = FakeServer {
            retry_submit: Arc::new(AtomicUsize::new(1)),
            ..Default::default()
        };
        let keys = state.idempotency.clone();
        let (_, batch) = run_fixture(provider(&["m1"], false), state, None).await;
        assert!(batch.result.models[0].success);
        let keys = keys.lock().unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], keys[1]);
    }
}
