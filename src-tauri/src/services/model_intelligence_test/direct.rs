//! Local, single-attempt Codex Responses transport for the candy benchmark.

use std::collections::BTreeMap;
use std::time::Duration;

use futures::StreamExt;
use http::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, USER_AGENT};
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Value};

use super::{TestSnapshot, MAX_RESPONSE_BYTES};
use crate::provider::{LocalProxyRequestOverrides, Provider};
use crate::proxy::forwarder::headers::{
    apply_local_proxy_header_overrides, is_protected_local_proxy_override_header,
};
use crate::proxy::providers::codex_oauth_auth::CODEX_OAUTH_CLIENT_VERSION;
use crate::proxy::providers::{AuthInfo, AuthStrategy, CodexAdapter, ProviderAdapter};
use crate::proxy::sse::{split_sse_lines, strip_sse_field, SseBuffer};

const CANDY_QUESTION: &str = "在一个黑色的袋子里放有三种口味的糖果，每种糖果有两种不同的形状（圆形和五角星形，不同的形状靠手感可以分辨）。现已知不同口味的糖和不同形状的数量统计如下表。参赛者需要在活动前决定摸出的糖果数目，那么，最少取出多少个糖果才能保证手中同时拥有不同形状的苹果味和桃子味的糖？（同时手中有圆形苹果味匹配五角星桃子味糖果，或者有圆形桃子味匹配五角星苹果味糖果都满足要求）\n\n| 形状 | 苹果味 | 桃子味 | 西瓜味 |\n| --- | --- | --- | --- |\n| 圆形 | 7 | 9 | 8 |\n| 五角星形 | 7 | 6 | 4 |\n\n请独立求解。最终回复只输出最少糖果数的十进制整数，不要附加解释、单位或 Markdown。";

pub(super) fn provider_headers(provider: &Provider) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("codex_desktop"));
    headers.insert(
        "version",
        HeaderValue::from_static(CODEX_OAUTH_CLIENT_VERSION),
    );
    let os = match std::env::consts::OS {
        "windows" => "Windows NT 10.0",
        "macos" => "Mac OS",
        _ => "Linux",
    };
    let ua = format!(
        "codex_desktop/{CODEX_OAUTH_CLIENT_VERSION} ({os}; {})",
        std::env::consts::ARCH
    );
    headers.insert(USER_AGENT, HeaderValue::from_str(&ua).unwrap());

    if let Some(config) = provider
        .settings_config
        .get("config")
        .and_then(Value::as_str)
    {
        let config: toml::Value = config
            .parse()
            .map_err(|_| "无法解析供应商 Codex 请求头配置".to_string())?;
        let table = match config.get("model_provider").and_then(toml::Value::as_str) {
            Some(active) => config.get("model_providers").and_then(|v| v.get(active)),
            None => Some(&config),
        };
        if let Some(table) = table {
            for (field, from_environment) in [("http_headers", false), ("env_http_headers", true)] {
                let Some(values) = table.get(field) else {
                    continue;
                };
                let values = values
                    .as_table()
                    .filter(|values| values.len() <= 64)
                    .ok_or_else(|| "供应商自定义请求头配置无效".to_string())?;
                for (name, value) in values {
                    let value = value
                        .as_str()
                        .ok_or_else(|| "供应商自定义请求头值必须是字符串".to_string())?;
                    let value = if from_environment {
                        provider
                            .settings_config
                            .get("env")
                            .and_then(|env| env.get(value))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| std::env::var(value).ok())
                            .ok_or_else(|| "供应商请求头引用的环境变量不可用".to_string())?
                    } else {
                        value.to_string()
                    };
                    insert_custom_header(&mut headers, name, &value)?;
                }
            }
        }
    }
    if let Some(meta) = &provider.meta {
        if let Some(ua) = meta
            .custom_user_agent_header()
            .map_err(|_| "供应商 User-Agent 请求头无效".to_string())?
        {
            headers.insert(USER_AGENT, ua);
        }
        apply_local_proxy_header_overrides(
            &mut headers,
            meta.local_proxy_request_overrides.as_ref(),
            false,
        );
    }
    // The benchmark's transport, framing and per-key authorization are fixed.
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    Ok(headers)
}

fn insert_custom_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<(), String> {
    if name.len() > 256 || value.len() > 16 * 1024 {
        return Err("供应商自定义请求头过大".into());
    }
    let name = HeaderName::from_bytes(name.trim().as_bytes())
        .map_err(|_| "供应商自定义请求头名称无效".to_string())?;
    if is_protected_local_proxy_override_header(&name) {
        return Ok(());
    }
    let value = HeaderValue::from_str(value).map_err(|_| "供应商自定义请求头值无效".to_string())?;
    headers.insert(name, value);
    Ok(())
}

#[derive(Debug)]
pub(super) struct Answer {
    pub text: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

#[derive(Clone)]
pub(super) struct ApiClient {
    pub client: reqwest::Client,
    pub request_timeout: Duration,
}

impl ApiClient {
    pub(super) fn production(url: &str) -> Result<Self, String> {
        Ok(Self {
            // Even protocol-level retries could spend a second model request.
            client: crate::proxy::http_client::build_for_url(
                reqwest::Client::builder()
                    .retry(reqwest::retry::never())
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(10 * 60))
                    .connect_timeout(Duration::from_secs(30))
                    .tcp_keepalive(Duration::from_secs(60))
                    .no_gzip()
                    .no_brotli()
                    .no_deflate()
                    .no_zstd(),
                url,
            )
            .map_err(|_| "无法创建糖果测试连接".to_string())?,
            request_timeout: Duration::from_secs(10 * 60),
        })
    }

    pub(super) async fn test(
        &self,
        snapshot: &TestSnapshot,
        index: usize,
        session: &str,
    ) -> Result<Answer, String> {
        let outcome = self.test_once(snapshot, index, session).await;
        outcome.map_err(|error| {
            crate::redact_known_secrets_strict(&error, &snapshot.secrets)
                .chars()
                .take(4096)
                .collect()
        })
    }

    async fn test_once(
        &self,
        snapshot: &TestSnapshot,
        index: usize,
        session: &str,
    ) -> Result<Answer, String> {
        for (address, port) in crate::proxy::http_client::active_proxy_listeners() {
            crate::proxy::upstream_guard::reject_self_forwarding(&snapshot.url, &address, port)
                .await
                .map_err(|_| {
                    "糖果测试地址指向 CC Switch 自身代理，请使用供应商上游地址".to_string()
                })?;
        }
        let key_count = snapshot.keys.len();
        if key_count == 0 {
            return Err("没有有效的测试 API Key".into());
        }
        let key = &snapshot.keys[index % key_count];
        let model = snapshot
            .config
            .models
            .get(index / key_count)
            .ok_or_else(|| "测试模型索引无效".to_string())?;
        let mut headers = snapshot.headers.clone();
        let overrides = LocalProxyRequestOverrides {
            headers: headers
                .iter()
                .filter_map(|(name, value)| {
                    value
                        .to_str()
                        .ok()
                        .map(|value| (name.to_string(), value.to_string()))
                })
                .collect(),
            body: None,
        };
        crate::proxy::forwarder::replace_override_credentials(
            &mut headers,
            Some(&overrides),
            &snapshot.primary_key,
            &key.api_key,
        );
        for (name, value) in CodexAdapter::new()
            .get_auth_headers(&AuthInfo::new(key.api_key.clone(), AuthStrategy::Bearer))
            .map_err(|_| "测试 API Key 无效".to_string())?
        {
            headers.insert(name, value);
        }
        for name in [
            "session_id",
            "session-id",
            "thread-id",
            "x-client-request-id",
        ] {
            headers.insert(
                name,
                HeaderValue::from_str(session).map_err(|_| "测试会话标识无效".to_string())?,
            );
        }
        headers.insert(
            "x-codex-window-id",
            HeaderValue::from_str(&format!("{session}:0"))
                .map_err(|_| "测试会话标识无效".to_string())?,
        );
        let mut body = json!({
            "model": model,
            "instructions": "You are Codex, an AI assistant. Solve the user's task accurately and follow the requested final-answer format.",
            "input": [{"type":"message", "role":"user", "content":[{"type":"input_text", "text":CANDY_QUESTION}]}],
            "stream": true, "store": false, "tools": [], "tool_choice": "auto",
            "parallel_tool_calls": true, "include": ["reasoning.encrypted_content"],
            "prompt_cache_key": session
        });
        if let Some(effort) = &snapshot.config.reasoning_effort {
            body["reasoning"] = json!({"effort": effort});
        }
        let response = self
            .client
            .post(&snapshot.url)
            .headers(headers)
            .json(&body)
            .timeout(self.request_timeout)
            .send()
            .await
            .map_err(|_| "糖果测试请求失败或超时".to_string())?;
        let status = response.status();
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        let mut mode = None;
        let mut framer = SseBuffer::with_max_pending_bytes(MAX_RESPONSE_BYTES);
        let mut collector = Collector::default();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| "读取糖果测试响应失败或超时".to_string())?;
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err("糖果测试响应过大".into());
            }
            bytes.extend_from_slice(&chunk);
            if !status.is_success() {
                continue;
            }
            if mode.is_none() {
                // Wait through a possibly split BOM before classifying the wire body.
                let Ok(prefix) = std::str::from_utf8(&bytes) else {
                    continue;
                };
                let prefix = prefix.trim_start_matches('\u{feff}').trim_start();
                if prefix.is_empty() {
                    continue;
                }
                let is_sse = !prefix.starts_with('{') && !prefix.starts_with('[');
                mode = Some(is_sse);
                if is_sse {
                    framer
                        .try_push_bytes(&bytes)
                        .map_err(|_| "糖果测试响应过大".to_string())?;
                }
            } else if mode == Some(true) {
                framer
                    .try_push_bytes(&chunk)
                    .map_err(|_| "糖果测试响应过大".to_string())?;
            }
            if mode == Some(true) {
                while let Some(block) = framer.next_block() {
                    if let Some(answer) = collector.event(block)? {
                        return Ok(answer);
                    }
                }
            }
        }
        if !status.is_success() {
            let detail = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|value| error_message(&value).map(str::to_owned));
            return Err(match detail {
                Some(detail) => format!("上游 HTTP {}：{detail}", status.as_u16()),
                None => format!("上游 HTTP {}：糖果测试请求未成功", status.as_u16()),
            });
        }
        if mode == Some(true) {
            if let Some(answer) = collector.event(&framer.take_tail())? {
                return Ok(answer);
            }
            Err("上游未完整返回 response.completed，测试已中断".into())
        } else {
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| "上游返回了无效的 Responses 响应".to_string())?;
            if value.get("error").is_some_and(|error| !error.is_null()) {
                return Err(error_message(&value)
                    .unwrap_or("上游返回测试错误")
                    .to_string());
            }
            if value.get("type").and_then(Value::as_str) == Some("response.completed") {
                collector.complete(value.get("response").unwrap_or(&value), true)
            } else {
                collector.complete(&value, false)
            }
        }
    }
}

fn error_message(value: &Value) -> Option<&str> {
    value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))
        .or_else(|| {
            value
                .pointer("/response/error/message")
                .and_then(Value::as_str)
        })
        .or_else(|| value.get("message").and_then(Value::as_str))
}

#[derive(Default)]
struct Output {
    parts: BTreeMap<u64, String>,
    final_answer: bool,
    excluded: bool,
}

#[derive(Default)]
struct Collector {
    output: BTreeMap<u64, Output>,
}

impl Collector {
    fn event(&mut self, block: &str) -> Result<Option<Answer>, String> {
        let mut event = None;
        let mut data = Vec::new();
        for line in split_sse_lines(block.trim_start_matches('\u{feff}')) {
            if let Some(value) = strip_sse_field(line, "event") {
                event = Some(value.trim());
            }
            if let Some(value) = strip_sse_field(line, "data") {
                data.push(value);
            }
        }
        if data.is_empty() {
            return Ok(None);
        }
        let data = data.join("\n");
        if data.trim() == "[DONE]" {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(&data)
            .map_err(|_| "上游返回了无效的 Responses SSE 事件".to_string())?;
        if value.get("error").is_some_and(|error| !error.is_null()) {
            return Err(error_message(&value)
                .unwrap_or("上游返回测试错误")
                .to_string());
        }
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .or(event)
            .unwrap_or("");
        match kind {
            "error" | "response.failed" | "response.incomplete" => {
                return Err(error_message(&value)
                    .unwrap_or("上游未完成糖果测试响应")
                    .to_string());
            }
            "response.completed" => {
                return self
                    .complete(value.get("response").unwrap_or(&value), true)
                    .map(Some);
            }
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = value.get("item") {
                    self.item(
                        value
                            .get("output_index")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        item,
                    );
                }
            }
            "response.output_text.delta" | "response.output_text.done" => {
                let output = self
                    .output
                    .entry(
                        value
                            .get("output_index")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    )
                    .or_default();
                let content = value
                    .get("content_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if kind == "response.output_text.done" {
                    if let Some(text) = value.get("text").and_then(Value::as_str) {
                        output.parts.insert(content, text.into());
                    }
                } else if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    output.parts.entry(content).or_default().push_str(delta);
                }
            }
            _ => {}
        }
        Ok(None)
    }

    fn item(&mut self, index: u64, item: &Value) {
        let output = self.output.entry(index).or_default();
        let phase = item
            .get("phase")
            .or_else(|| item.get("channel"))
            .and_then(Value::as_str);
        output.excluded = item.get("type").and_then(Value::as_str) != Some("message")
            || item.get("role").and_then(Value::as_str) != Some("assistant")
            || phase.is_some_and(|phase| !matches!(phase, "final_answer" | "final"));
        output.final_answer = matches!(phase, Some("final_answer" | "final"));
        if output.excluded {
            output.parts.clear();
            return;
        }
        if let Some(content) = item.get("content").and_then(Value::as_array) {
            if !content.is_empty() {
                output.parts.clear();
            }
            for (part, value) in content.iter().enumerate() {
                if value.get("type").and_then(Value::as_str) == Some("output_text") {
                    if let Some(text) = value.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            output.parts.insert(part as u64, text.into());
                        }
                    }
                }
            }
        }
    }

    fn complete(&mut self, response: &Value, explicit_event: bool) -> Result<Answer, String> {
        if response.get("error").is_some_and(|error| !error.is_null()) {
            return Err(error_message(response)
                .unwrap_or("上游返回测试错误")
                .to_string());
        }
        match response.get("status").and_then(Value::as_str) {
            Some("completed") => {}
            None if explicit_event => {}
            _ => return Err("上游未完整返回 response.completed，测试已中断".into()),
        }
        if let Some(output) = response.get("output") {
            let output = output
                .as_array()
                .ok_or_else(|| "上游返回了无效的 Responses 输出".to_string())?;
            let mut completed = Collector::default();
            for (index, item) in output.iter().enumerate() {
                completed.item(index as u64, item);
            }
            // Explicit terminal output is authoritative, including an empty or
            // refused answer. Only omitted output may use the SSE fallback.
            self.output = completed.output;
        }
        let has_final = self
            .output
            .values()
            .any(|item| item.final_answer && !item.excluded);
        let text = self
            .output
            .values()
            .filter(|item| !item.excluded && (!has_final || item.final_answer))
            .map(|item| item.parts.values().cloned().collect::<Vec<_>>().join(""))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if text.trim().is_empty() {
            return Err("上游完整响应未包含 assistant 输出文本".into());
        }
        Ok(Answer {
            text,
            input_tokens: response
                .pointer("/usage/input_tokens")
                .and_then(Value::as_u64),
            output_tokens: response
                .pointer("/usage/output_tokens")
                .and_then(Value::as_u64),
        })
    }
}

#[cfg(test)]
mod tests;
