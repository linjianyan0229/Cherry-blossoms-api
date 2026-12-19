# Codex 聚合模式：压缩模型选择与压缩阈值实现设计

> 本文档面向实现者（可直接作为开发任务书交给 GPT 执行），参考了 `yetone/magpie` 的压缩阈值与独立压缩模型思路，并完全对齐本仓库（CC Switch / Cherry-blossoms-api）现有 Codex 聚合模式（Stack 模式）与本地代理架构。

---

## 1. 需求背景与目标

### 1.1 作用范围
- **仅作用于 Codex 聚合模式（Stack 模式）**。
- 直连模式（Direct）与普通路由模式（Proxy Route）的行为必须保持不变（输出与现有一致）。
- UI 入口：Codex 聚合页签的 **「聚合设置」** 抽屉（`src/components/providers/mode/StackSettingsSheet.tsx`）。

### 1.2 核心能力

#### (1) 压缩阈值（`codexStackCompactThreshold`）
- **优先级高于供应商**：高于各供应商卡片配置中的 `model_auto_compact_token_limit`，也高于默认的 90% 上下文比例阈值。
- **典型场景**：某供应商模型上下文窗口为 `1M`（`1,000,000`），默认压缩点为 `900K`；在「聚合设置」中将压缩阈值设为 `500K`（`500,000`）后，Codex 在上下文达到 `500K` 时即触发压缩，但模型声明的 `context_window` / `max_context_window` 仍保持 `1M` 不变。
- **安全向下钳制（Clamp）**：当某模型自身上下文窗口 `W <= 阈值` 时（例如 `128K` / `200K` / `272K` 模型遇到 `500K` 阈值），**禁止**把 `auto_compact_token_limit` 写成大于等于 `W` 的值，应向下安全钳制（保留原有 `< W` 的限制或取 `W * 9 / 10`），避免永不压缩导致超窗报错。
- **留空语义**：未设置（`None`）时跟随各供应商卡片及 Codex 默认行为。

#### (2) 压缩模型选择（`codexStackCompactModel`）
- **独立于当前会话模型**：触发上下文压缩时，不调用当前对话正在使用的主模型，而是由本地代理层拦截压缩请求，重定向到用户指定的压缩模型（及其所在供应商）生成摘要。
- **跨供应商无缝续聊**：压缩完成后返回 Codex 兼容的摘要格式，下一轮回到原会话主模型继续对话不丢上下文、不报密文校验错误。
- **留空语义**：未设置（`None`）时「跟随当前会话模型」。
- **生效方式**：代理层实时读取设置，修改后立即生效，**无需重写 Codex 模型目录，也无需重启 Codex**。

---

## 2. 现有代码架构定位

实现前请先熟悉以下现有文件与关键符号：

| 层级 | 文件路径 | 现有职责 / 关键符号 |
| --- | --- | --- |
| 设置定义 | `src-tauri/src/settings.rs` | `AppSettings`（`#[serde(rename_all = "camelCase")]`），已有 `codex_stack_classic_tools`、`codex_stack_subagent_model`、`codex_stack_subagent_reasoning_effort`、`codex_stack_auto_review_model` 及读取函数 `codex_stack_auto_review_model()` |
| 设置命令 | `src-tauri/src/commands/settings.rs` | `save_settings` 中的 `stack_settings_changed` 判断、调用 `resync_codex_stack_catalog` 及失败回滚逻辑；参考 `codex_forces_multi_agent_v2`（注册于 `src-tauri/src/lib.rs`） |
| 目录生成 | `src-tauri/src/codex_config.rs` | `plan_codex_stack_catalog`、`codex_stack_third_party_rows`、`sink_row_windows`、`apply_codex_auto_review_model` |
| 聚合契约 | `src-tauri/src/services/provider/codex_direct.rs` | `Target::Proxy`、`plan`、`stack_catalog`、`STACK_SUNK_WINDOW_KEYS`、`stack_subagent_choices`、`published_official_subagent_choices` |
| 聚合状态与解析 | `src-tauri/src/mode/stack.rs`、`src-tauri/src/mode/controller.rs` | `encode` / `decode` / `resolve` / `stack_mode_now` / `StackTarget` / `StackView`、`stack_views`、`resync_codex_stack_catalog` |
| 代理入口 | `src-tauri/src/proxy/handlers.rs` | `resolve_stack_target`、`handle_responses_for_app`、`handle_responses_compact`、`handle_codex_native_compaction_response` |
| 代理上下文 | `src-tauri/src/proxy/handler_context.rs` | `RequestContext`（含 `is_stack`、`provider`、`outbound_model`）、`create_forwarder` |
| 代理转发 | `src-tauri/src/proxy/forwarder.rs` | `RequestForwarder`（含 `stack_request` 字段）、`codex_official_auth_passthrough` 分支（约 L1872、L2516）、`compaction_retry_without_tool_choice`、`opaque_state_rectifier` |
| 压缩桥接 | `src-tauri/src/proxy/providers/codex_compaction.rs` | `COMPACT_PROMPT`、`SUMMARY_PREFIX`、`CCSWITCH_COMPACTION_PREFIX`、`is_compaction_request`、`prepare_native_third_party_request`、`scrub_ccswitch_state_for_official`、`compaction_output_item`、`create_native_compaction_sse_stream` |
| 协议转换 | `src-tauri/src/proxy/providers/transform_codex_chat.rs`、`transform_codex_anthropic.rs`、`streaming_codex_chat.rs`、`streaming_codex_anthropic.rs` | Responses ↔ Chat / Anthropic 的压缩请求改写与 `compaction` SSE 条目合成 |
| 前端类型 | `src/types.ts`、`src/types/proxy.ts` | `Settings`、`ProxyStackSubagentModel`、`ProxyStack` |
| 前端组件 | `src/components/providers/mode/StackSettingsSheet.tsx`、`src/components/providers/mode/SwitchModePanel.tsx` | 聚合设置抽屉与选项传入（`StackSettingsSheet`、`models` 过滤） |
| 国际化 | `src/i18n/locales/{zh,zh-TW,en,ja,ko,de,ru,tr}.json` | `mode.stackSettings.*`（共 8 个语言文件） |
| 前端测试 | `tests/components/StackSettingsSheet.test.tsx` | 聚合设置抽屉交互与保存断言 |

---

## 3. 数据模型与持久化设计

### 3.1 后端 `src-tauri/src/settings.rs`

在 `AppSettings` 中紧接 `codex_stack_auto_review_model` 新增两个设备级字段（`Default` 均初始化为 `None`）：

```rust
/// Codex 聚合模式下执行上下文压缩的独立模型 slug（第三方为 `ccs-<key>/<model>`，
/// 默认供应商为原生模型名）。未设时跟随当前会话模型。代理层实时读取，无需重写目录。
#[serde(default, skip_serializing_if = "Option::is_none")]
pub codex_stack_compact_model: Option<String>,

/// Codex 聚合模式下的全局压缩阈值（token 数，例如 500_000 表示 500K）。
/// 优先级高于供应商卡片的 model_auto_compact_token_limit 与默认 90%；
/// 若某模型自身 context_window <= 阈值则向下安全钳制。未设时跟随供应商默认。
#[serde(default, skip_serializing_if = "Option::is_none")]
pub codex_stack_compact_threshold: Option<u64>,
```

对应的 JSON 字段名（由 `#[serde(rename_all = "camelCase")]` 生成）：
- `codexStackCompactModel`
- `codexStackCompactThreshold`

新增辅助读取函数（与 `codex_stack_auto_review_model()` 并列）：

```rust
pub fn codex_stack_compact_model() -> Option<String> {
    read_settings()
        .codex_stack_compact_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
}

pub fn codex_stack_compact_threshold() -> Option<u64> {
    read_settings()
        .codex_stack_compact_threshold
        .filter(|&threshold| threshold > 0)
}
```

### 3.2 后端保存、校验与回滚 `src-tauri/src/commands/settings.rs`

1. **最小安全阈值常量**：定义 `MIN_CODEX_STACK_COMPACT_THRESHOLD: u64 = 10_000;`（防止用户误填 `500` 当成 `500K`）。
2. **规范化与校验**（在 `merge_settings_for_save` 之后）：
   - `codex_stack_compact_model`：`trim` 后若为空串则置为 `None`。
   - `codex_stack_compact_threshold`：
     - `Some(0)` 规范化为 `None`（等价于清空）；
     - `Some(v)` 且 `v < 10_000` 时直接返回明确的中英双语错误，拒绝保存。
3. **`stack_settings_changed` 与回滚**：
   - 将 `merged.codex_stack_compact_threshold != existing.codex_stack_compact_threshold` 加入 `stack_settings_changed` 判断；
   - **不要**将 `codex_stack_compact_model` 加入 `stack_settings_changed`，因为它只由代理层实时读取，不改变 Codex 配置文件或模型目录；
   - 在 `resync_codex_stack_catalog` 失败回滚块中同步恢复：
     ```rust
     rollback.codex_stack_compact_threshold = existing.codex_stack_compact_threshold;
     ```

> 修改 `codex_stack_compact_threshold` 会重写 `cc-switch-model-catalog.json`。前端现有的 `queryClient.invalidateQueries({ queryKey: ["providers", "codex", "stack"] })` 会触发 stale clients 检测，提醒用户重启 Codex 使新目录生效。

### 3.3 前端类型 `src/types.ts`

在 `Settings` 接口紧接 `codexStackAutoReviewModel` 新增：

```ts
  // Codex aggregation: model used for context compaction (a published `ccs-<key>/<model>`
  // id or the default route's native slug). Unset = follow the active session model.
  codexStackCompactModel?: string;
  // Codex aggregation: global auto-compact threshold in tokens (overrides provider limits;
  // safely clamped when a model's context_window <= threshold). Unset = provider default.
  codexStackCompactThreshold?: number;
```

---

## 4. 压缩阈值生效机制（Catalog 层）

### 4.1 核心覆盖函数 `src-tauri/src/codex_config.rs`

在 `apply_codex_auto_review_model` 附近新增：

```rust
/// 聚合设置中的全局压缩阈值覆盖：优先级高于供应商卡片的 model_auto_compact_token_limit
/// 与默认 90%。仅修改 `auto_compact_token_limit`，不得修改 `context_window` / `max_context_window`。
/// 若模型窗口 `W <= threshold`，向下安全钳制，避免模型永不压缩导致超窗报错。
/// 返回是否有条目被改动。
pub(crate) fn apply_codex_stack_compact_threshold(catalog: &mut Value, threshold: u64) -> bool
```

对 `catalog["models"]` 中的**每一行**（包含默认供应商行与所有 `ccs-*` 聚合成员行）执行以下精确规则：

1. 读取 `window = obj.get("context_window").and_then(Value::as_u64).filter(|&w| w > 0)`。
2. 计算目标值 `target`：
   - 若 `window` 为 `Some(w)`：
     - 如果 `threshold < w`：`target = threshold`（**直接覆盖**供应商原值与默认 90%，实现「聚合阈值优先级高于供应商」）。
     - 如果 `threshold >= w`：
       - 若该条目已有 `existing = obj.get("auto_compact_token_limit").and_then(Value::as_u64)` 且 `existing > 0 && existing < w`，保持 `existing`；
       - 否则设为 `(u128::from(w) * 9 / 10) as u64`。
   - 若 `window` 为 `None`（未声明上下文窗口）：`target = threshold`。
3. 写入 `obj.insert("auto_compact_token_limit".to_string(), json!(target))`（仅在值变化时将 `changed` 置为 `true`）。
4. **绝对不要修改** `context_window` 或 `max_context_window`。

#### 行为对照表

| 模型 `context_window` | 供应商原 `auto_compact_token_limit` | 聚合阈值设置 | 最终写入 `auto_compact_token_limit` |
| --- | --- | --- | --- |
| `1,000,000` (1M) | 未设（默认 900K） | `500,000` (500K) | **`500,000`** |
| `1,000,000` (1M) | `800,000` 或 `300,000` | `500,000` (500K) | **`500,000`**（聚合阈值优先） |
| `272,000` (272K) | `244,800` | `500,000` (500K) | **`244,800`**（向下安全钳制，保留原值） |
| `272,000` (272K) | `244,800` | `200,000` (200K) | **`200,000`** |
| `128,000` (128K) | 未设 | `500,000` (500K) | **`115,200`**（按 `128K * 9 / 10` 钳制） |

### 4.2 调用位置 `src-tauri/src/services/provider/codex_direct.rs`

在 `plan()` 中、`stack_catalog` 返回之后、与 `apply_codex_auto_review_model` 同级位置调用：

```rust
if let Some(catalog) = stack_catalog.as_mut() {
    if let Some(model) = crate::settings::codex_stack_auto_review_model() {
        apply_codex_auto_review_model(catalog, &model);
    }
    if let Some(threshold) = crate::settings::codex_stack_compact_threshold() {
        apply_codex_stack_compact_threshold(catalog, threshold);
    }
}
```

### 4.3 必须处理的两个边界情况

#### 边界 1：聚合模式已开启，但当前只有默认供应商（`stack` 切片为空）
- 现状：`stack_catalog()` 在 `stack.is_empty()` 时返回 `None`，导致退回普通目录分支。
- 要求：确保**非聚合的路由模式输出逐字节不变**。同时让「已开启聚合模式但仅含默认供应商」时，聚合阈值依然可以生效：
  - 在 `Target::Proxy`（或通过辅助函数 `crate::mode::stack::stack_mode_now(&AppType::Codex)` / 显式传入 `stack_enabled: bool`）区分「路由模式」与「聚合模式仅默认供应商」。推荐通过参数传入，避免 `plan()` 内部产生隐式 I/O 影响纯函数单元测试。
  - 当 `stack_enabled && threshold.is_some()` 且 `stack_catalog` 为 `None` 时：
    - 若普通目录 `catalog` 存在，在上面调用 `apply_codex_stack_compact_threshold(catalog, threshold)`；
    - 同步确保 `exclusive` 不写入 `STACK_SUNK_WINDOW_KEYS` 中的 `model_auto_compact_token_limit`（否则顶层键会覆盖目录值）。
    - 若默认供应商既没有目录文件也未走 `stack_catalog`（例如未配 `modelCatalog` 的第三方默认卡，且 `stack` 为空），可选择：利用 `codex_stack_third_party_rows` 生成单家目录并应用阈值；或者若该卡 `route_owns_catalog`，不覆盖其自有目录并在日志提示。

#### 边界 2：用户手动在 `~/.codex/config.toml` 顶层写了 `model_auto_compact_token_limit`
- Codex 读取 `config.toml` 顶层 `model_auto_compact_token_limit` 的优先级高于模型目录里的 `auto_compact_token_limit`。
- `STACK_SUNK_WINDOW_KEYS` 只阻止 CC Switch 写入该键，**不会删除**用户自己手写的键。
- **要求**：仿照现有的 `codex_forces_multi_agent_v2`（`src-tauri/src/commands/settings.rs` + `src-tauri/src/lib.rs` 注册 + 前端 `settingsApi` 封装），新增只读检测命令 `codex_has_top_level_compact_limit() -> Result<bool, String>`：
  - 复用 `codex_config::extract_codex_top_level_u64` 读取 `~/.codex/config.toml` 顶层是否存在 `model_auto_compact_token_limit`。
  - 当用户在聚合设置中设置了压缩阈值且检测到顶层键存在时，在 UI 展示黄色告警提示（说明手写键会优先生效，需用户自行检查 `~/.codex/config.toml`）。不要擅自删改用户的手写键。

---

## 5. 压缩模型重定向机制（Proxy 层）

### 5.1 触发条件

必须同时满足以下 3 个条件才介入重定向：
1. `app_type == AppType::Codex`；
2. 当前处于聚合模式（`crate::mode::stack::stack_mode_now(&AppType::Codex)`）；
3. `crate::settings::codex_stack_compact_model()` 返回 `Some(configured_model)`。

### 5.2 三种 Codex 压缩请求的统一识别

在 `src-tauri/src/proxy/providers/codex_compaction.rs` 中新增：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodexCompactionKind {
    /// POST /responses/compact（或 /v1/responses/compact 等别名）
    UnaryCompactEndpoint,
    /// POST /responses 且 input 中包含 {"type": "compaction_trigger"}（V2 远程压缩）
    ResponsesTrigger,
    /// POST /responses 无 compaction_trigger，但最后一条 user 消息前 2048 字节含 Codex 本地压缩提示词
    ResponsesLocalPrompt,
}

pub(crate) fn detect_codex_compaction_kind(
    is_unary_compact_endpoint: bool,
    body: &Value,
) -> Option<CodexCompactionKind>
```

识别规则与防误判要求：
1. 若 `is_unary_compact_endpoint` 为 `true`，直接返回 `Some(CodexCompactionKind::UnaryCompactEndpoint)`。
2. 若 `is_compaction_request(body)` 为 `true`，返回 `Some(CodexCompactionKind::ResponsesTrigger)`。
3. 否则倒序遍历 `body["input"]` 数组，找到**最后一条** `role == "user"`（且 `type` 为 `"message"` 或缺省）的条目：
   - 提取文本：支持 `content` 为字符串，或数组中 `type == "input_text"` / `"text"` 的 `text` 字段。
   - **防误判**：仅检查每个文本片段前 `2048` 字节（按 UTF-8 字符边界安全截取，不要直接在字节索引处切片引发 panic）是否包含 `"You are performing a CONTEXT CHECKPOINT COMPACTION."`（可提取为常量 `LOCAL_COMPACT_MARKER`）。
   - 仅检查最后一条 user 消息即 `break`（避免历史消息引用过该提示词导致后续普通对话误触发重定向）。
   - 命中则返回 `Some(CodexCompactionKind::ResponsesLocalPrompt)`，否则返回 `None`。

### 5.3 目标压缩模型解析与安全回退

在 `src-tauri/src/proxy/handlers.rs` 的 `handle_responses_for_app` 中，在 `resolve_stack_target` 之后、构造 `RequestContext` 之前执行压缩重定向解析：

1. 保存原请求模型名 `original_model = body.get("model").and_then(Value::as_str).unwrap_or("").to_string()`。
2. 若检测到 `compaction_kind = Some(kind)`，且 `stack_mode_now(&AppType::Codex)`，且 `configured = settings::codex_stack_compact_model()` 非空：
   - 若 `configured == original_model`：跳过重定向（`compaction_redirected = false`）。
   - **情况 A：`configured` 带 `ccs-` 前缀**（`!matches!(stack::decode(&AppType::Codex, &configured), Decoded::Plain)`，即指向聚合成员第三方模型）：
     - 调用 `stack::resolve(&state.db, &DeviceStore::for_device(), &AppType::Codex, &configured)`。
     - 命中 `Resolved::Hit(target)`：
       - 将本次请求的 `stack` 替换为 `Some(*target)`；
       - 将 `body["model"]` 设为 `target.upstream_model`；
       - 设置 `compaction_redirected = true`。
     - 未命中 `Resolved::Miss(miss)`（如成员被移除、供应商已删除、key 无效）：
       - **禁止返回 HTTP 400 阻断用户压缩**；
       - 打印 `log::warn!("[Codex] Configured compact model {configured} unavailable ({miss:?}), falling back to session model {original_model}")`；
       - 保留原有的 `stack` 与 `body["model"]`，`compaction_redirected = false`。
   - **情况 B：`configured` 不带 `ccs-` 前缀**（指向当前 Codex 默认路由供应商的原生模型，可能是默认第三方或默认官方供应商）：
     - 读取当前 Codex 默认路由供应商（复用 `mode::current::routing_providers(db, &AppType::Codex, false)` 验证默认供应商存在）。
     - 若存在：
       - 将本次请求的 `stack` 置为 `None`（`RequestContext::new` 在 `stack_mode` 下已将 `auto_failover_enabled` 设为 `false`，仅发往默认单供应商）；
       - 将 `body["model"]` 设为 `configured`；
       - 设置 `compaction_redirected = true`。
     - 若无默认供应商或 DB 读取失败：
       - 打印 `log::warn!` 并回退到原 `stack` 与原模型。
3. 命中重定向时记录日志：
   ```rust
   log::info!(
       "[Codex] Compaction redirected: {original_model} -> {configured} (kind={kind:?}, provider={provider_id})"
   );
   ```

> 注：如果原请求带有**失效的** `ccs-*` 模型 id，但用户配了可用的压缩模型，注意 `resolve_stack_target` 仅在非重定向或需要回退时才返回 400 拒绝（更稳妥的做法是：先计算 `compaction_kind` 与尝试重定向；仅在未重定向成功时，再按原来的 `resolve_stack_target` 对原 `model` 进行解析/报错）。

### 5.4 跨供应商关键防坑（必须全部实现）

#### 防坑 1：官方密文陷阱 → 重定向的 V2 压缩强制走明文摘要信封
- **问题**：若将第三方会话（或官方会话）的 `ResponsesTrigger`（`compaction_trigger`）重定向到了**官方模型**，如果让官方执行原生加密压缩，它返回的是 OpenAI 私有密文 `gAAAA...`。下一轮回到第三方模型时，第三方无法解密该密文，会被降级为 `OPAQUE_COMPACTION_NOTE`，导致上下文彻底丢失。
- **统一方案**：凡是触发了重定向（`compaction_redirected == true`）的 `ResponsesTrigger` 请求，**无论目标供应商是官方还是第三方，都强制走明文摘要回合**：
  - 在 `RequestForwarder`（`src-tauri/src/proxy/forwarder.rs`）中参照 `stack_request: bool` 新增字段 `force_plaintext_compaction: bool`（通过 `RequestContext` 传递，仅在 `compaction_request && compaction_redirected` 时为 `true`；这样 `compaction_retry_without_tool_choice` 或 `opaque_state_rectifier` 重试再次调用 `forward()` 时该标志不会丢失）。
  - 在 `forwarder.rs`（约 L2512–L2535）的 `codex_official_auth_passthrough` 分支中：
    1. 先执行 `scrub_ccswitch_state_for_official(&mut request_body)`（清理异构推理状态、旧 `ccswitch-compaction-v1:` 摘要等）；
    2. 若 `self.force_plaintext_compaction` 为 `true`，再执行 `prepare_native_third_party_request(&mut request_body)`（将 `compaction_trigger` 替换为 `COMPACT_PROMPT`、设 `tool_choice: "none"` 等）。
  - 在 `handlers.rs`（约 L1403–L1409）中：
    将 `!super::providers::is_codex_official_provider(&ctx.provider)` 放宽为：
    ```rust
    if compaction_request
        && matches!(app_type, AppType::Codex)
        && (!super::providers::is_codex_official_provider(&ctx.provider) || compaction_redirected)
    {
        return handle_codex_native_compaction_response(response, &ctx, &state, connection_guard)
            .await;
    }
    ```
    使官方模型返回的纯文本摘要同样被包装为 `{"type": "compaction", "encrypted_content": "ccswitch-compaction-v1:<base64>"}`。
- **结果**：下一轮无论回到官方（`scrub_ccswitch_state_for_official`）还是任意第三方（Native / Chat / Anthropic），现有代码都已能把 `ccswitch-compaction-v1:` 解包为 `{SUMMARY_PREFIX}\n{summary}`，实现**官方 ↔ 第三方、第三方 ↔ 第三方无损互通**。

#### 防坑 2：本地压缩（`ResponsesLocalPrompt`）不要包装 `compaction` 条目
- `compaction_request`（触发 `handle_codex_native_compaction_response` 与 Chat/Anthropic 合成 `compaction` 条目的标志）**仅在 `kind == ResponsesTrigger` 时为 `true`**。
- `ResponsesLocalPrompt` 本身是 Codex 发起的普通文本摘要请求，重定向后直接将目标模型产出的普通 SSE / 响应流返回即可，**绝不可**额外追加 `{"type": "compaction"}` 条目。

#### 防坑 3：一元压缩接口（`UnaryCompactEndpoint`，`/responses/compact`）的兼容转换
- **问题**：`/responses/compact` 并非所有第三方网关都支持，尤其是走 Chat / Anthropic 协议转换或普通 Responses 网关的供应商，直接透传会 404/400。
- **要求**：
  - 未配置压缩模型，或解析失败回退时：保持现有透传逻辑逐字节不变。
  - 命中重定向时（`kind == UnaryCompactEndpoint && compaction_redirected`）：
    1. 将请求转为向目标压缩模型发起 `/responses` 的摘要回合（复用 `forwarder` 自动完成 Native / Chat / Anthropic 协议转换与 `force_plaintext_compaction`）：
       - 若 `input` 中没有 `compaction_trigger`，在末尾追加 `compaction_prompt_item()`；
       - 复用 `shape_summary_turn_request`（保留历史调用引用的 `tools` 定义，置 `tool_choice: "none"`，移除 `text.format`）；
       - 执行转发，读取并汇总摘要文本（兼容流式 SSE `response.output_item.done` / `response.completed` 或非流式 JSON `output`）。
    2. 组装标准 OpenAI `response.compaction` JSON 响应返回给客户端：
       - `id`: `"resp_<uuid>"`
       - `object`: `"response.compaction"`
       - `output`: 保留输入中的用户消息条目（`type == "message"` 且 `role == "user"`）+ 追加 `compaction_output_item(&summary)`（`ccswitch-compaction-v1:<base64>`）
       - `usage`: 尽量透传上游 `usage`（若上游未返回则置 `null` 或省略）。
    3. 若摘要为空或上游状态为 `incomplete` / 非 2xx，如实返回错误给 Codex（不要返回空的 `compaction` 条目覆写历史）。

#### 防坑 4：跨模型参数清洗（防 400 错误）
当 `compaction_redirected == true` 时，原主模型请求体里可能携带目标压缩模型不支持的字段，应在发往压缩模型前清理：
- 移除 `service_tier`（例如主模型开了 `priority` / Fast 档，压缩模型可能不支持并报 400）；
- 移除 `reasoning` 中的 `effort`（或直接移除整个 `reasoning` 对象）：主模型的 `xhigh` / `high` 档位可能不被轻量压缩模型支持，移除后使用压缩模型默认档位，既防止 400 也降低压缩延迟；
- 若为 `ResponsesTrigger` / `UnaryCompactEndpoint` 且发往官方透传路径，注意保留 `store: false` 等 Codex 必选字段。

#### 防坑 5：跨供应商历史状态与重试兜底
- 确认并保留现有机制在 `is_stack` 重定向场景下的生效：
  - `opaque_state_rectifier`：主模型与压缩模型分属不同厂商时，历史中的异构 `reasoning` / `compaction` / `item.id` 被拒后自动剥离重试；
  - `compaction_retry_without_tool_choice`：目标压缩模型若不接受 `tool_choice: "none"`（如 Kimi For Coding），自动去掉后对同一家重试一次；
  - `scrub_ccswitch_state_for_official`：重定向目标为官方时清理第三方历史状态。
- 在 `RequestContext` 层面核对：`is_stack` 为 `true` 时不触发跨家熔断器与故障转移，确保重定向后的压缩请求严格发往用户指定的压缩模型供应商；若压缩失败直接把错误返回 Codex，**不要**在未知状态下静默切换去扣其他供应商额度（配置失效在转发前已回退）。

#### 防坑 6：用量归因
- 重定向后 `RequestContext.provider` 即实际执行压缩的供应商，`ctx.outbound_model` 由 forwarder 回填为压缩模型实际出站名。
- 用量与费用记录自动归因到压缩模型及其供应商，无需额外改动计费表结构（`request_model` 记录重定向前的原模型或目标模型均可，建议在 `RequestContext` 或日志注释中明确 `request_model` 为 `target.original_model` / 压缩目标名与实际 `outbound_model` 一致）。

---

## 6. 前端 UI、选项范围与 i18n 设计

### 6.1 压缩模型下拉选项范围（需修正现有过滤）

**现状问题**：
- `src/components/providers/mode/SwitchModePanel.tsx`（约 L723–L726）目前把默认供应商的 `ccs-*` 模型过滤掉了；
- `src-tauri/src/mode/controller.rs` 的 `stack_views`（约 L1612–L1626）仅在默认供应商为**官方**时额外调用了 `published_official_subagent_choices` 补入不带 `ccs-` 的原生模型；当默认供应商为**第三方**时，前端过滤后**丢失了默认第三方供应商自己的模型**。

**要求**：
- 确保「压缩模型」下拉能够选到聚合模式下的**全部可用模型**：
  1. 所有已加入聚合的第三方成员模型（id 为 `ccs-<key>/<model>`）；
  2. 当前默认供应商的模型（无论是官方还是第三方，id 均为**不带 `ccs-` 前缀**的原生 slug，显示名统一为 `<模型显示名>（<供应商名>）`）。
- **推荐实现方式**：
  - 在 `src-tauri/src/services/provider/codex_direct.rs` 新增 `published_route_compact_choices(provider: &Provider)`（官方复用 `official_subagent_choices`，第三方调用 `codex_stack_third_party_rows` 但不加 `ccs-` 前缀），在 `StackView`（`src-tauri/src/mode/stack.rs`）和 `ProxyStack`（`src/types/proxy.ts`）中新增 `compact_models: Vec<StackSubagentModel>`（`compactModels?: ProxyStackSubagentModel[]`，或复用结构相同的类型），在 `stack_views` 中填充，并由 `SwitchModePanel.tsx` 作为独立 prop `compactModels` 传给 `StackSettingsSheet`。
  - 这样做不改变现有「子代理模型」和「自动审批模型」的选项范围与既有测试契约。

### 6.2 `StackSettingsSheet.tsx` UI 布局

在 `src/components/providers/mode/StackSettingsSheet.tsx` 的「自动审批模型」区块下方，用 `border-t border-border pt-3` 新增「上下文压缩」分区，包含以下两项：

#### (1) 压缩模型（`Select`）
- 哨兵常量：`const FOLLOW_CURRENT = "__follow_current__";`（Radix Select 不接受空字符串）。
- 选项列表：
  - 默认项：`FOLLOW_CURRENT` → 「跟随当前会话模型（默认）」；
  - 所有 `compactModels` 选项（`value={candidate.id}`，文案 `{candidate.displayName}`）；
  - 若已保存的 `codexStackCompactModel` 不在 `compactModels` 中（成员移除或模型下架）：保留显示为不可用项，并在下拉下方展示黄色提示条 `data-testid="stack-compact-model-unavailable"`（说明该模型当前不可用，压缩将自动回退到当前会话模型）。
- 提示文字：说明压缩时改用所选模型生成摘要，实时生效、无需重启 Codex。
- 选择变化立即调用 `save({ codexStackCompactModel: next === FOLLOW_CURRENT ? undefined : next })`。

#### (2) 压缩阈值（`Input` + 快捷预设按钮）
- 输入框支持格式（建议抽纯函数 `parseCompactThreshold` / `formatCompactThreshold` 并补单测）：
  - `500k` / `500K` → `500000`
  - `1m` / `1M` / `0.5m` → `1000000` / `500000`
  - `500000` → `500000`
  - 允许前后空白；清空输入 → `undefined`（跟随供应商默认）。
  - 校验：非法格式或小于 `10_000`（10K）时显示内联错误或 `toast.error`，不触发保存，恢复输入框为当前已保存值。
- 快捷预设按钮（点击即保存，当前值匹配时高亮）：
  - `默认`（清空 → `undefined`）
  - `128K`（`128000`）
  - `200K`（`200000`）
  - `272K`（`272000`）
  - `500K`（`500000`）
  - `800K`（`800000`）
- 交互：输入后按 `Enter` 或失焦（`onBlur`）校验并保存；按 `Escape` 还原输入；若值未变化不重复调用 `save`。
- 提示文字：说明优先级高于供应商设置（例如 1M 模型设 `500K` 则在 `500K` 触发压缩；小于阈值的模型自动向下适配），修改后需重启 Codex 生效。
- 冲突告警：打开抽屉且已设置 `codexStackCompactThreshold` 时，调用 `codexHasTopLevelCompactLimit`；若为 `true`，展示黄色警告条 `data-testid="stack-compact-threshold-override"`（提示 `~/.codex/config.toml` 顶层存在手动 `model_auto_compact_token_limit`，Codex 会优先使用该值）。

### 6.3 i18n 键清单

在 `src/i18n/locales/zh.json` 的 `mode.stackSettings` 下新增以下键，并同步补齐 `zh-TW.json`、`en.json`、`ja.json`、`ko.json`、`de.json`、`ru.json`、`tr.json`（其余 5 个语言文件不可漏键）：

| Key（`mode.stackSettings.*`） | 中文（`zh.json`） | 英文（`en.json`） |
| --- | --- | --- |
| `compactSectionTitle` | `上下文压缩` | `Context compaction` |
| `compactModel` | `压缩模型` | `Compaction model` |
| `compactModelDescription` | `触发压缩时改用所选模型生成摘要，不消耗当前会话模型。实时生效，无需重启 Codex。` | `Use the selected model to generate compaction summaries instead of the active session model. Takes effect immediately without restarting Codex.` |
| `compactModelFollowCurrent` | `跟随当前会话模型（默认）` | `Follow current session model (default)` |
| `compactModelUnavailable` | `这个模型已不在聚合名单里，压缩将自动回退到当前会话模型。保留当前设置；加回名单后自动恢复。` | `This model is no longer in the aggregation list; compaction will fall back to the active session model. The selection is kept and resumes if the model is added back.` |
| `compactThreshold` | `压缩阈值` | `Compaction threshold` |
| `compactThresholdDescription` | `优先级高于供应商设置（例如 1M 模型设为 500K，则在 500K 时触发压缩；窗口更小的模型自动向下适配）。留空跟随供应商默认；修改后需重启 Codex 生效。` | `Overrides provider limits (e.g. a 1M model set to 500K compacts at 500K; smaller models are clamped safely). Leave empty to follow provider defaults. Restart Codex after changing.` |
| `compactThresholdPlaceholder` | `例如 500k、1m，留空跟随供应商` | `e.g. 500k, 1m (empty = provider default)` |
| `compactThresholdDefault` | `默认` | `Default` |
| `compactThresholdInvalid` | `请输入有效的压缩阈值（至少 10K），例如 200k、500k 或 500000。` | `Enter a valid threshold (at least 10K), such as 200k, 500k, or 500000.` |
| `compactThresholdTopLevelOverride` | `检测到 ~/.codex/config.toml 顶层手动设置了 model_auto_compact_token_limit，Codex 会优先使用该值，聚合压缩阈值不会生效。` | `Detected a top-level model_auto_compact_token_limit in ~/.codex/config.toml. Codex prioritizes that value over the aggregation threshold.` |

---

## 7. 推荐实现顺序与验收测试清单

### 7.1 推荐实现顺序
1. **数据层**：`src-tauri/src/settings.rs` → `src-tauri/src/commands/settings.rs`（含 `codex_has_top_level_compact_limit` 及 `src-tauri/src/lib.rs` 注册）→ `src/types.ts` 与 API 封装。
2. **目录阈值层**：`src-tauri/src/codex_config.rs`（`apply_codex_stack_compact_threshold`）→ `src-tauri/src/services/provider/codex_direct.rs`（接入 `plan()` 与单默认供应商边界处理）。
3. **选项范围**：`src-tauri/src/services/provider/codex_direct.rs`（`published_route_compact_choices`）→ `src-tauri/src/mode/stack.rs` / `controller.rs` → `src/types/proxy.ts`。
4. **代理重定向层**：`src-tauri/src/proxy/providers/codex_compaction.rs`（`detect_codex_compaction_kind`、参数清洗）→ `src-tauri/src/proxy/handler_context.rs` & `forwarder.rs`（`force_plaintext_compaction`）→ `src-tauri/src/proxy/handlers.rs`（重定向解析、官方明文信封包装、`/responses/compact` 转换）。
5. **前端 UI 与 i18n**：`src/components/providers/mode/StackSettingsSheet.tsx` → `SwitchModePanel.tsx` → 8 个语言文件。
6. **测试与回归验证**。

### 7.2 必补测试清单

#### Rust 后端测试
1. **目录阈值（`src-tauri/src/codex_config/tests.rs`）**
   - 1M 模型无原限制 + `500K` 阈值 → `auto_compact_token_limit == 500_000`，且 `context_window` / `max_context_window` 仍为 `1_000_000`。
   - 1M 模型供应商原限制 `800K`（以及 `300K`）+ `500K` 阈值 → 均被覆盖为 `500_000`。
   - 272K 官方模型原限制 `244,800` + `500K` 阈值 → 保持 `244,800`（不超窗）。
   - 128K 模型无原限制 + `500K` 阈值 → 钳制为 `115,200`。
   - 272K 模型 + `200K` 阈值 → 覆盖为 `200,000`。
   - 阈值为 `None` 时目录输出与现有行为逐字节一致。
   - 聚合模式开启但仅默认供应商时阈值仍生效；普通路由模式不受阈值影响。
2. **设置保存与回滚（`src-tauri/src/mode/controller/mode_tests.rs` 或 `commands/settings.rs` 测试）**
   - `codex_stack_compact_threshold = Some(0)` 规范化为 `None`。
   - `codex_stack_compact_threshold = Some(500)` 返回校验错误。
   - 仅修改 `codex_stack_compact_model` 不触发 `resync_codex_stack_catalog`。
   - 修改 `codex_stack_compact_threshold` 触发 `resync_codex_stack_catalog`，失败时回滚。
3. **压缩识别（`src-tauri/src/proxy/providers/codex_compaction.rs`）**
   - `UnaryCompactEndpoint`、`ResponsesTrigger`、`ResponsesLocalPrompt` 均能准确识别。
   - 最后一条 user 消息正文在 2048 字节**之后**引用 `COMPACT_PROMPT` 时不误判。
   - 多轮历史中只有早期 user 消息包含 `COMPACT_PROMPT`、最后一条 user 消息为普通提问时不误判。
   - 非 ASCII / 中文文本在 2048 字节边界处截断不 panic。
4. **代理重定向集成测试（`src-tauri/src/proxy/server.rs` 或独立测试模块）**
   - 第三方会话 `ResponsesTrigger` 重定向到另一第三方成员（Native / Chat / Anthropic）：请求发往目标压缩供应商，模型名正确替换，返回 1 个 `ccswitch-compaction-v1:` 的 `compaction` 条目。
   - 第三方会话 `ResponsesTrigger` 重定向到**官方默认模型**：发往官方的请求不再含 `compaction_trigger`（已改写为 `COMPACT_PROMPT`），官方返回文本同样被包装为 `ccswitch-compaction-v1:` 明文信封，不产生第三方解不开的密文。
   - `ResponsesLocalPrompt` 重定向：请求发往目标压缩模型，返回普通文本响应，**不**额外包装 `compaction` 条目。
   - `UnaryCompactEndpoint`（`/responses/compact`）重定向到第三方模型：转换为 `/responses` 摘要回合，返回合法 `response.compaction` JSON（含 `compaction_output_item`）。
   - 配置的压缩模型已被移除/不存在：打印警告并静默回退到当前会话模型继续压缩，**不返回 400**。
   - 重定向时 `service_tier` 与 `reasoning.effort` 已按规清洗。
   - 非聚合模式或未配置压缩模型时请求路径与现有逐字节一致。

#### 前端测试（`tests/components/StackSettingsSheet.test.tsx`）
- 选择压缩模型立即调用 `save_settings` 保存 `codexStackCompactModel`；选回默认项清除为 `undefined`。
- 压缩模型下拉包含默认第三方供应商的原生模型与聚合成员的 `ccs-*` 模型。
- 已选压缩模型不在列表中时显示 `stack-compact-model-unavailable` 警告。
- 输入 `500k`、`1m`、`500000` 并失焦/回车保存为对应整数；输入非法值（如 `abc`、`500`）报错且不保存。
- 点击快捷预设按钮（`500K` / `默认`）正确保存或清空。
- 模拟 `codexHasTopLevelCompactLimit` 返回 `true` 且已设阈值时显示 `stack-compact-threshold-override` 警告。

### 7.3 验证命令

```powershell
# 后端单元测试与编译检查（在 src-tauri 目录或根目录指定 manifest）
cargo test --manifest-path src-tauri/Cargo.toml codex_config
cargo test --manifest-path src-tauri/Cargo.toml codex_compaction
cargo test --manifest-path src-tauri/Cargo.toml proxy::server

# 前端单测与类型检查
pnpm test tests/components/StackSettingsSheet.test.tsx
pnpm typecheck
```
