use super::{
    document::{self, Saved},
    CodexHandoff, Plan, Progress,
};
use crate::proxy::{
    providers::{codex_compaction, codex_responses_sse as events},
    sse::{split_sse_lines, strip_sse_field, SseBuffer},
};
use axum::{
    body::{Body, HttpBody},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{json, Value};

const MAX_OBSERVED_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn prepare(body: &mut Value, bytes: &mut Bytes) {
    let headings = document::HEADINGS.join("\n");
    let prompt = format!(
        "本会话已到用户设定的交接点。立即停止开发，禁止调用工具。只返回 HANDOFF.md 正文，本地代理会负责保存和提醒。\
         使用下面的五个二级标题，按顺序逐节填写。列出目标及验收标准、真实改动文件路径与关键符号、实际验证命令和结果（区分通过、失败、未运行，保留关键报错）、\
         后续 1 至 3 步和可直接执行的第一条指令、约束与已排除的方案。不得编造、不得包含凭证或私密信息。不要使用外层代码围栏。\n{headings}"
    );
    let mut input = match body["input"].take() {
        Value::Array(input) => input,
        Value::String(text) => vec![codex_compaction::user_message_item(&text)],
        _ => Vec::new(),
    };
    input.push(codex_compaction::user_message_item(&prompt));
    body["input"] = Value::Array(input);
    codex_compaction::shape_summary_turn_request(body);
    // ForwardBody re-parses the wire bytes on a retry.
    *bytes = Bytes::from(serde_json::to_vec(body).expect("JSON value serializes"));
}

pub(super) async fn read_summary(response: Response, progress: &mut Progress) -> Option<String> {
    let bytes = axum::body::to_bytes(response.into_body(), MAX_OBSERVED_BYTES)
        .await
        .ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let result = if super::super::body_looks_like_sse(text) {
        super::super::aggregate_responses_sse(text, true).ok()?
    } else {
        serde_json::from_slice(&bytes).ok()?
    };
    if !result["error"].is_null() || result.get("status").is_some_and(|s| s != "completed") {
        return None;
    }
    if let Some(n) = input_size(&result).filter(|n| *n != 0) {
        progress.input = n;
    }
    let items = result["output"].as_array()?;
    if items
        .iter()
        .any(|i| i["type"] != "message" && i["type"] != "reasoning")
    {
        return None;
    }
    let text = codex_compaction::summary_from_output_items(items);
    document::valid_summary(&text).then_some(text)
}

fn input_size(value: &Value) -> Option<u32> {
    let usage = value.get("usage")?;
    let n = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))?
        .as_u64()?;
    Some(u32::try_from(n).unwrap_or(u32::MAX))
}

fn event_input(block: &str) -> Option<u32> {
    if !block.contains("usage") {
        return None;
    }
    let data = split_sse_lines(block)
        .into_iter()
        .filter_map(|l| strip_sse_field(l.trim_start(), "data"))
        .collect::<Vec<_>>()
        .join("\n");
    let event: Value = serde_json::from_str(&data).ok()?;
    input_size(event.get("response").unwrap_or(&event))
}

/// Observe usage without reframing or holding back the client's SSE stream.
/// The session guard keeps the next request from racing the final usage event.
pub(super) fn observe(
    response: Response,
    mut plan: Plan,
    key: String,
    config: CodexHandoff,
) -> Response {
    let (parts, body) = response.into_parts();
    let sse = parts
        .headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .map_or(plan.stream, |s| s.contains("text/event-stream"));
    let size = body.size_hint().exact().or_else(|| {
        parts
            .headers
            .get(http::header::CONTENT_LENGTH)?
            .to_str()
            .ok()?
            .parse()
            .ok()
    });
    let stream = async_stream::stream! {
        let mut data = body.into_data_stream();
        let mut buffer = SseBuffer::with_max_pending_bytes(MAX_OBSERVED_BYTES);
        let mut json = Vec::new();
        let mut received = 0u64;
        while let Some(chunk) = data.next().await {
            if let Ok(bytes) = &chunk {
                received = received.saturating_add(bytes.len() as u64);
                if sse {
                    buffer.push_bytes(bytes);
                    while let Some(block) = buffer.next_block() {
                        if let Some(n) = event_input(block) {
                            plan.record_input(&key, config, n).await;
                        }
                    }
                } else if received <= MAX_OBSERVED_BYTES as u64 {
                    json.extend_from_slice(bytes);
                }
                // HTTP clients need not poll the body again after Content-Length
                // bytes. Commit the last usage before yielding those bytes.
                if size == Some(received) {
                    observe_tail(&mut plan, &key, config, sse, &buffer, &json).await;
                }
            }
            yield chunk;
        }
        if size.is_none() {
            observe_tail(&mut plan, &key, config, sse, &buffer, &json).await;
        }
    };
    Response::from_parts(parts, Body::from_stream(stream))
}

async fn observe_tail(
    plan: &mut Plan,
    key: &str,
    config: CodexHandoff,
    sse: bool,
    buffer: &SseBuffer,
    json: &[u8],
) {
    let input = if sse {
        event_input(buffer.pending())
    } else {
        serde_json::from_slice(json)
            .ok()
            .as_ref()
            .and_then(input_size)
    };
    if let Some(input) = input {
        plan.record_input(key, config, input).await;
    }
}

pub(super) fn notice(stream: bool, saved: Saved, p: &Progress) -> Response {
    let what = match saved {
        Saved::Summary => "已将交接内容写入项目根目录的 `HANDOFF.md`。",
        Saved::Local => "已根据本机会话记录写入项目根目录的 `HANDOFF.md`，请在接手时核对记录。",
    };
    message(stream, &format!("当前会话已到交接点（本供应商成功请求 {} 次，最近输入 {} tokens）。{what}已停止开发。请新开一个会话，首句直接发送：`阅读 HANDOFF.md 继续执行`。",p.calls,p.input))
}

pub(super) fn failure(stream: bool) -> Response {
    message(stream, "当前会话已到交接点，已停止开发。未能确认本机 Codex 项目目录或安全写入 `HANDOFF.md`。请检查本机会话记录、文件类型和目录写权限，手动保存交接内容后新开会话。")
}

fn message(stream: bool, text: &str) -> Response {
    let item_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
    let (close, item) = events::message_close_with_phase(0, &item_id, text, Some("final_answer"));
    let mut response = json!({
        "id": format!("resp_{}", uuid::Uuid::new_v4().simple()), "object":"response",
        "created_at": chrono::Utc::now().timestamp(), "status":"in_progress",
        "output": [], "error": null, "usage": null
    });
    let created = events::response_created(&response);
    response["status"] = json!("completed");
    response["output"] = json!([item]);
    if !stream {
        return Json(response).into_response();
    }
    let events = [
        created,
        events::message_item_added(0, &item_id),
        events::message_content_part_added(0, &item_id),
        events::output_text_delta(0, &item_id, text),
    ]
    .into_iter()
    .chain(close)
    .chain([events::response_completed(&response)]);
    let mut out = Vec::new();
    for (index, event) in events.enumerate() {
        out.extend_from_slice(&events::inject_sequence_number(&event, index as u64));
    }
    ([(http::header::CONTENT_TYPE, "text/event-stream")], out).into_response()
}
