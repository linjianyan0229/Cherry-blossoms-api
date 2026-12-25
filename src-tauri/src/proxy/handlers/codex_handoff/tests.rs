use super::*;
use crate::{
    database::Database,
    provider::{HandoffRange, ProviderMeta},
};
use axum::{
    body::{to_bytes, Body},
    extract::State,
    response::IntoResponse,
    Json,
};
use futures::StreamExt;
use serde_json::json;
use std::{fs, path::PathBuf};
use uuid::Uuid;

#[test]
fn stage_uses_the_earliest_triggered_axis_and_stop_wins() {
    let config = CodexHandoff {
        enabled: true,
        calls: HandoffRange {
            draft: 70,
            start: 78,
            stop: 80,
        },
        input_tokens: HandoffRange {
            draft: 160_000,
            start: 180_000,
            stop: 200_000,
        },
    };
    let mut p = Progress {
        calls: 70,
        input: 0,
        ..Default::default()
    };
    assert_eq!(p.stage(config), Stage::Draft);
    p.calls = 78;
    assert_eq!(p.stage(config), Stage::Start);
    p.input = 200_000;
    assert_eq!(p.stage(config), Stage::Stop);
}

#[test]
fn summary_requires_the_five_ordered_handoff_headings() {
    let valid = document::HEADINGS
        .iter()
        .map(|heading| format!("{heading}\n\ncontent"))
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(document::valid_summary(&valid));

    let mut wrong = valid.replacen(document::HEADINGS[1], document::HEADINGS[2], 1);
    assert!(!document::valid_summary(&wrong));
    wrong = format!("{}\n\n{}", valid, "x".repeat(64 * 1024));
    assert!(!document::valid_summary(&wrong));
}

#[test]
fn prepared_handoff_prompt_keeps_history_and_removes_auto_tool_choice() {
    let mut body = json!({
        "model": "test",
        "stream": true,
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "history"}]}],
        "tools": [{"type": "function", "name": "dangerous"}],
        "tool_choice": "auto"
    });
    let mut bytes = bytes::Bytes::new();
    wire::prepare(&mut body, &mut bytes);
    assert_eq!(body["input"].as_array().unwrap().len(), 2);
    assert_eq!(body["tool_choice"], "none");
    assert!(!bytes.is_empty());
}

#[test]
fn notice_is_a_completed_codex_response() {
    let p = Progress {
        calls: 80,
        input: 200_000,
        ..Default::default()
    };
    let response = wire::notice(false, document::Saved::Local, &p);
    assert_eq!(response.status(), http::StatusCode::OK);
    let body =
        futures::executor::block_on(axum::body::to_bytes(response.into_body(), 64 * 1024)).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["status"], "completed");
    assert_eq!(value["output"][0]["phase"], "final_answer");
    assert!(value["output"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("HANDOFF.md"));
}

#[test]
fn provider_metadata_round_trips_and_rejects_bad_ranges() {
    let value = json!({"enabled":true, "calls":[1,2,2], "inputTokens":[5,5,9]});
    let meta: ProviderMeta = serde_json::from_value(json!({"codexHandoff":value})).unwrap();
    assert_eq!(serde_json::to_value(meta).unwrap()["codexHandoff"], value);
    for bad in [
        json!([0, 1, 2]),
        json!([2, 1, 3]),
        json!([1, 3, 2]),
        json!([1, 2]),
        json!([1, 2, 4294967296u64]),
    ] {
        assert!(serde_json::from_value::<HandoffRange>(bad).is_err());
    }
}

#[test]
fn restores_only_proxy_successes_and_latest_nonzero_input_for_this_provider_and_session() {
    let db = Database::memory().unwrap();
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("INSERT INTO proxy_request_logs
        (request_id, provider_id, app_type, session_id, status_code, data_source, input_tokens, model, latency_ms, created_at)
        VALUES
        ('1','p','codex','codex_a',200,'proxy',900,'m',1,1),
        ('2','p','codex','codex_a',200,'proxy',400,'m',1,1),
        ('3','p','codex','codex_a',200,'proxy',0,'m',1,2),
        ('4','p','codex','codex_a',503,'proxy',800,'m',1,3),
        ('5','p','codex','codex_a',200,'session_log',801,'m',1,4),
        ('6','q','codex','codex_a',200,'proxy',802,'m',1,5),
        ('7','p','codex','codex_b',200,'proxy',803,'m',1,6),
        ('8','p','claude','codex_a',200,'proxy',804,'m',1,7)").unwrap();
    let p = history(&conn, "codex_a", "p").unwrap();
    assert_eq!((p.calls, p.input), (3, 400));
}

struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    root: PathBuf,
    id: Uuid,
    state: ProxyState,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("codex");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir(&root).unwrap();
        let id = Uuid::new_v4();
        let rollout = home.join(format!("sessions/rollout-test-{id}.jsonl"));
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads(id TEXT, cwd TEXT, rollout_path TEXT, archived INTEGER)",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES(?1,?2,?3,0)",
            rusqlite::params![id.to_string(), root.to_str(), rollout.to_str()],
        )
        .unwrap();
        let events = [
            json!({"type":"session_meta","payload":{"id":id.to_string(),"cwd":root,"source":"vscode"}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"fix the renderer"}]}}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"FileChange","status":"completed","changes":{"src/view.ts":{"type":"update"}}}}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","command":["pnpm","test"],"exit_code":1,"aggregated_output":"error: missing view\nprivate output"}}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"Reasoning","text":"private reasoning"}}}),
        ];
        fs::write(
            &rollout,
            events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let mut state = ProxyState::for_test(Arc::new(Database::memory().unwrap()));
        state.codex_handoffs = Arc::new(Counters {
            test_home: Some(home.clone()),
            ..Default::default()
        });
        Self {
            _temp: temp,
            home,
            root,
            id,
            state,
        }
    }

    fn local(&self) -> document::Local {
        document::Local {
            id: self.id,
            test_home: Some(self.home.clone()),
        }
    }

    fn file(&self) -> PathBuf {
        self.root.join("HANDOFF.md")
    }

    async fn context(&self) -> RequestContext {
        let mut headers = http::HeaderMap::new();
        headers.insert("session-id", self.id.to_string().parse().unwrap());
        RequestContext::new(
            &self.state,
            &json!({"model":"gpt-5"}),
            &headers,
            AppType::Codex,
            "Codex",
            "codex",
            None,
        )
        .await
        .unwrap()
    }

    fn select(&self, addr: std::net::SocketAddr, calls: [u32; 3], tokens: [u32; 3]) {
        let mut provider = Provider::with_id(
            "relay".into(),
            "Relay".into(),
            json!({
                "base_url":format!("http://{addr}/v1"), "auth":{"OPENAI_API_KEY":"test"}
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            codex_handoff: Some(CodexHandoff {
                enabled: true,
                calls: calls.try_into().unwrap(),
                input_tokens: tokens.try_into().unwrap(),
            }),
            ..Default::default()
        });
        self.state
            .db
            .save_provider(&AppType::Codex, &provider)
            .unwrap();
        self.state
            .db
            .set_current_provider(&AppType::Codex, &provider.id)
            .unwrap();
    }

    async fn request(&self, stream: bool) -> String {
        let request = http::Request::post("/v1/responses")
            .header("content-type", "application/json")
            .header("session_id", self.id.to_string())
            .body(Body::from(
                json!({
                    "model":"gpt-5", "stream":stream, "input":"continue", "tool_choice":"auto",
                    "tools":[{"type":"function","name":"write_file","parameters":{"type":"object"}}]
                })
                .to_string(),
            ))
            .unwrap();
        let response = super::super::handle_responses(State(self.state.clone()), request)
            .await
            .unwrap();
        let status = response.status();
        let text = String::from_utf8(
            to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert_eq!(status, http::StatusCode::OK, "{text}");
        text
    }
}

#[tokio::test]
async fn checkpoints_protect_manual_edits_and_require_a_matching_rollout() {
    let f = Fixture::new();
    let p = Progress::default();
    let local = f.local();
    fs::write(f.file(), "manual").unwrap();
    local.write(&p, Stage::Draft, None).await.unwrap();
    let text = fs::read_to_string(f.file()).unwrap();
    for part in [
        "fix the renderer",
        "src/view.ts",
        "pnpm test",
        "error: missing view",
    ] {
        assert!(text.contains(part), "{text}");
    }
    assert!(!text.contains("private"));
    assert!(document::HEADINGS.iter().all(|h| text.contains(h)));
    local.write(&p, Stage::Start, None).await.unwrap();
    let backups: Vec<_> = fs::read_dir(f.home.join("handoff-backups"))
        .unwrap()
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(
        fs::read_to_string(backups[0].as_ref().unwrap().path()).unwrap(),
        "manual"
    );
    let existing = fs::read(f.file()).unwrap();
    let rollout = f.home.join(format!("sessions/rollout-test-{}.jsonl", f.id));
    fs::write(
        rollout,
        json!({"type":"session_meta","payload":{"id":f.id.to_string(),"cwd":f.home}}).to_string(),
    )
    .unwrap();
    assert!(local.write(&p, Stage::Stop, None).await.is_err());
    assert_eq!(fs::read(f.file()).unwrap(), existing);
}

#[tokio::test]
async fn local_notes_separate_workspace_changes_and_trace_powershell_exit_codes() {
    let f = Fixture::new();
    let rollout = f.home.join(format!("sessions/rollout-test-{}.jsonl", f.id));
    let mut log = fs::OpenOptions::new().append(true).open(rollout).unwrap();
    // Simulate a shell in the verified directory. The runner's temp path may
    // use /var instead of /private/var or a Windows 8.3 user directory.
    let canonical = f.root.canonicalize().unwrap();
    let root = dunce::simplified(&canonical);
    let cwd = url::Url::from_directory_path(root).unwrap();
    let command = |script: &str, code: i32, output: &str| {
        json!({"type":"event_msg","payload":{"type":"item_completed","item":{
            "type":"CommandExecution", "command":["pwsh.exe", "-Command", script],
            "cwd":cwd.as_str(), "exit_code":code, "aggregated_output":output
        }}})
    };
    use std::io::Write;
    for event in [
        json!({"type":"event_msg","payload":{"type":"patch_apply_end","success":true,
            "changes":{(root.join("src").join("view.ts").to_str().unwrap()):{"type":"update"}}}}),
        command("Get-Content build.log; git status --short --branch --untracked-files=all", 0,
            " M unrelated.txt\n## main...origin/main\r\n M src/old.rs\r\n?? src/view.ts\r\n?? tests/added.ts\r\n"),
        command("Set-Location ../other; git status --short --branch", 0, "## main\n M foreign.rs\n"),
        command("cargo fmt; pnpm lint; exit $LASTEXITCODE", 0, ""),
        command(r#"$env:EXAMPLE='private'; pnpm typecheck *> "$logDir/types.log"; $code=$LASTEXITCODE; Get-Content "$logDir/types.log" -Tail 35; exit $code"#, 0, "private"),
        command(r#"cargo test --lib > "$logDir/tests.log" 2>&1; $rc = $LASTEXITCODE; Get-Content "$logDir/tests.log" -Tail 16; if ($rc) {exit $rc}; cargo clippy --all-targets *> "audit.log"; $rc=$LASTEXITCODE; exit $rc"#, 0, ""),
        command("cargo check *> failed.log\n$result=$LASTEXITCODE\nGet-Content failed.log -Tail 20\nexit $result", 101,
            "error[E0308]: mismatched types\nprivate"),
    ] {
        writeln!(log, "\n{event}").unwrap();
    }
    drop(log);
    f.local()
        .write(&Progress::default(), Stage::Draft, None)
        .await
        .unwrap();
    let text = fs::read_to_string(f.file()).unwrap();
    for part in [
        "update src/view.ts",
        "工作区",
        "src/old.rs",
        "tests/added.ts",
        "通过（退出码 0） `pnpm lint`",
        "通过（退出码 0） `pnpm typecheck`",
        "通过（退出码 0） `cargo test --lib`",
        "通过（退出码 0） `cargo clippy --all-targets`",
        "失败（退出码 101） `cargo check`",
        "error[E0308]: mismatched types",
    ] {
        assert!(text.contains(part), "{part}\n{text}");
    }
    assert_eq!(text.matches("src/view.ts").count(), 1);
    for part in [
        "private",
        "unrelated.txt",
        "foreign.rs",
        "cargo fmt",
        ".log",
        "LASTEXITCODE",
        "$env:",
    ] {
        assert!(!text.contains(part), "{part}\n{text}");
    }
}

#[tokio::test]
async fn local_notes_skip_ambiguous_scripts_and_foreign_status_output() {
    let f = Fixture::new();
    let rollout = f.home.join(format!("sessions/rollout-test-{}.jsonl", f.id));
    let mut log = fs::OpenOptions::new().append(true).open(rollout).unwrap();
    use std::io::Write;
    for script in [
        "cargo check; Get-Content other.log",
        "cargo check; $code=$LASTEXITCODE; $code=0; exit $code",
        "cargo check; $code=$LASTEXITCODE; exit $other",
        "cargo check | Out-String; exit $LASTEXITCODE",
        "cargo check; $code=$LASTEXITCODE; if ($code) {exit $code}; pnpm lint; exit $LASTEXITCODE",
        "pnpm test --token=private; exit $LASTEXITCODE",
        "Write-Output 'hello; cargo check; exit $LASTEXITCODE'",
        "git status --short --branch",
    ] {
        let event = json!({"type":"event_msg","payload":{
            "type":"exec_command_end","command":["powershell.exe","-Command",script],
            "cwd":f.home,"exit_code": if script.starts_with("git") { 0 } else { 1 },
            "aggregated_output":"## main\n M foreign.rs\nerror: private"
        }});
        writeln!(log, "\n{event}").unwrap();
    }
    drop(log);
    f.local()
        .write(&Progress::default(), Stage::Stop, None)
        .await
        .unwrap();
    let text = fs::read_to_string(f.file()).unwrap();
    for part in ["private", "cargo check", "pnpm lint", "foreign.rs"] {
        assert!(!text.contains(part), "{part}\n{text}");
    }
}

#[tokio::test]
async fn responses_route_saves_draft_then_only_allows_a_single_tool_free_summary() {
    let f = Fixture::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    f.select(
        listener.local_addr().unwrap(),
        [1, 2, 4],
        [1000, 2000, 3000],
    );
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let upstream = move |Json(body): Json<Value>| {
        let mut items = recorded.lock().unwrap();
        items.push(body);
        let n = items.len();
        async move {
            let text = if n == 3 {
                document::HEADINGS
                    .map(|h| format!("{h}\n\nverified result"))
                    .join("\n\n")
            } else {
                "ordinary response".to_owned()
            };
            let response = json!({
                "id": format!("resp_{n}"), "object": "response", "status": "completed", "model": "gpt-5",
                "output": [{"type":"message", "role":"assistant", "content":[{"type":"output_text","text":text}]}],
                "usage": {"input_tokens": 10 + n, "output_tokens": 5}
            });
            if n < 3 {
                Json(response).into_response()
            } else {
                let event = json!({"type":"response.completed","response":response});
                (
                    [(http::header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {event}\n\n"),
                )
                    .into_response()
            }
        }
    };
    let app = axum::Router::new().route("/v1/responses", axum::routing::post(upstream));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert!(f.request(false).await.contains("ordinary response"));
    let draft = fs::read_to_string(f.file()).unwrap();
    assert!(
        draft.contains(" draft ") && draft.contains("11 tokens"),
        "{draft}"
    );
    assert!(f.request(false).await.contains("ordinary response"));
    let local = fs::read_to_string(f.file()).unwrap();
    assert!(
        local.contains(" local ") && local.contains("12 tokens"),
        "{local}"
    );
    let notice = f.request(true).await;
    let result = super::super::aggregate_responses_sse(&notice, true).unwrap();
    assert_eq!(result["output"][0]["phase"], "final_answer");
    assert!(notice.contains("阅读 HANDOFF.md 继续执行"), "{notice}");
    assert!(!notice.contains("verified result"));
    let saved = fs::read_to_string(f.file()).unwrap();
    assert!(saved.contains("verified result"), "{saved}");
    assert!(saved.contains("13 tokens"));
    assert!(f.request(false).await.contains("阅读 HANDOFF.md 继续执行"));
    server.abort();
    let items = requests.lock().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[2]["tool_choice"], "none");
    assert!(items[2]["input"].to_string().contains("HANDOFF.md"));
    assert!(!items[2]["input"].to_string().contains("compaction_trigger"));
}

#[tokio::test]
async fn count_stop_saves_before_streaming_and_refreshes_the_last_input_when_read() {
    let f = Fixture::new();
    f.select("127.0.0.1:1".parse().unwrap(), [1, 1, 1], [100, 200, 300]);
    let ctx = f.context().await;
    let mut body = json!({"input":"task"});
    let mut plan = Plan::begin(&f.state, &ctx, &mut body, &mut Bytes::new(), false)
        .await
        .unwrap()
        .unwrap();
    plan.upstream_ok = true;
    let response = Json(json!({"usage":{"input_tokens":42}})).into_response();
    let res = plan.finish(&ctx.provider, Ok(response)).await.unwrap();
    assert!(f.file().is_file());
    to_bytes(res.into_body(), 1024).await.unwrap();
    let saved = fs::read_to_string(f.file()).unwrap();
    assert!(saved.contains("42 tokens"), "{saved}");
    assert!(f.request(false).await.contains("42 tokens"));
    assert_eq!(fs::read_to_string(f.file()).unwrap(), saved);
}

#[tokio::test]
async fn token_limit_in_headerless_split_sse_stops_locally_and_does_not_reframe() {
    let f = Fixture::new();
    f.select(
        "127.0.0.1:1".parse().unwrap(),
        [10, 20, 30],
        [100, 200, 300],
    );
    let ctx = f.context().await;
    let mut body = json!({"input":"task","stream":true});
    let mut plan = Plan::begin(&f.state, &ctx, &mut body, &mut Bytes::new(), false)
        .await
        .unwrap()
        .unwrap();
    plan.upstream_ok = true;
    let text = "event: response.completed\r\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":300}}}\r\n\r\n";
    let chunks = text
        .as_bytes()
        .chunks(7)
        .map(|part| Ok::<_, std::io::Error>(Bytes::copy_from_slice(part)));
    let response = Response::new(Body::from_stream(futures::stream::iter(chunks)));
    let res = plan.finish(&ctx.provider, Ok(response)).await.unwrap();
    assert_eq!(to_bytes(res.into_body(), 1024).await.unwrap(), text);
    let saved = fs::read_to_string(f.file()).unwrap();
    assert!(saved.contains("300 tokens"), "{saved}");
    let notice = f.request(true).await;
    assert!(notice.contains("根据本机会话记录"));
    assert!(notice.contains("阅读 HANDOFF.md 继续执行"));
    assert_eq!(fs::read_to_string(f.file()).unwrap(), saved);
}

#[tokio::test]
async fn actual_compaction_is_preserved_and_cannot_cancel_pending_handoff() {
    let f = Fixture::new();
    f.select(
        "127.0.0.1:1".parse().unwrap(),
        [10, 20, 30],
        [100, 200, 300],
    );
    let ctx = f.context().await;
    let mut body = json!({"input":"task"});
    let mut bytes = Bytes::new();
    let mut plan = Plan::begin(&f.state, &ctx, &mut body, &mut bytes, false)
        .await
        .unwrap()
        .unwrap();
    plan.upstream_ok = true;
    let res = Json(json!({"usage":{"input_tokens":201}})).into_response();
    // A client reading exactly Content-Length can drop without another poll.
    let res = plan.finish(&ctx.provider, Ok(res)).await.unwrap();
    let mut stream = res.into_body().into_data_stream();
    stream.next().await.unwrap().unwrap();
    drop(stream);
    assert!(f.file().is_file());
    let mut compact = json!({"input":[{"type":"compaction_trigger"}],"stream":true});
    let original = compact.clone();
    let mut plan = Plan::begin(&f.state, &ctx, &mut compact, &mut bytes, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(compact, original);
    assert!(plan.deadline.is_none());
    plan.upstream_ok = true;
    let res = Json(json!({"usage":{"input_tokens":30}})).into_response();
    let res = plan.finish(&ctx.provider, Ok(res)).await.unwrap();
    to_bytes(res.into_body(), 1024).await.unwrap();
    let plan = Plan::begin(&f.state, &ctx, &mut body, &mut bytes, false)
        .await
        .unwrap()
        .unwrap();
    assert!(plan.deadline.is_some());
    assert_eq!(plan.progress["relay"].calls, 2);
    assert_eq!(plan.progress["relay"].input, 30);
    assert!(body["input"].to_string().contains("HANDOFF.md"));
    let response = plan
        .finish(&ctx.provider, Err(ProxyError::Timeout("timeout".into())))
        .await
        .unwrap();
    let message = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    assert!(std::str::from_utf8(&message)
        .unwrap()
        .contains("根据本机会话记录"));
    assert!(fs::read_to_string(f.file())
        .unwrap()
        .contains("fix the renderer"));
}

#[tokio::test]
async fn upstream_rejection_wrapped_as_http_200_is_not_counted() {
    let f = Fixture::new();
    f.select("127.0.0.1:1".parse().unwrap(), [1, 2, 3], [10, 20, 30]);
    let ctx = f.context().await;
    let mut body = json!({"stream":true,"input":"task"});
    let plan = Plan::begin(&f.state, &ctx, &mut body, &mut Bytes::new(), false)
        .await
        .unwrap()
        .unwrap();
    let res = super::super::codex_context_window_sse_response(
        "gpt-5",
        &json!({"error":{"code":"context_length_exceeded"}}),
        http::StatusCode::BAD_REQUEST,
        true,
    )
    .unwrap();
    assert_eq!(res.status(), http::StatusCode::OK);
    let res = plan.finish(&ctx.provider, Ok(res)).await.unwrap();
    to_bytes(res.into_body(), 64 * 1024).await.unwrap();
    assert_eq!(
        f.state.codex_handoffs.session(f.id).lock().await["relay"].calls,
        0
    );
    assert!(!f.file().exists());
}

#[tokio::test]
async fn tool_output_is_suppressed_and_unverified_projects_never_claim_success() {
    let f = Fixture::new();
    f.select("127.0.0.1:1".parse().unwrap(), [1, 2, 3], [10, 20, 30]);
    let ctx = f.context().await;
    let session = f.state.codex_handoffs.session(f.id);
    session.lock().await.insert(
        "relay".into(),
        Progress {
            calls: 2,
            ..Default::default()
        },
    );
    let mut body = json!({"stream":true,"input":"task"});
    let mut plan = Plan::begin(&f.state, &ctx, &mut body, &mut Bytes::new(), false)
        .await
        .unwrap()
        .unwrap();
    plan.upstream_ok = true;
    let res =
        Json(json!({"output":[{"type":"function_call","name":"write_file","arguments":"{}"}]}))
            .into_response();
    let res = plan.finish(&ctx.provider, Ok(res)).await.unwrap();
    let text =
        String::from_utf8(to_bytes(res.into_body(), 64 * 1024).await.unwrap().to_vec()).unwrap();
    assert!(text.contains("根据本机会话记录"));
    assert!(!text.contains("write_file"));
    assert!(!fs::read_to_string(f.file()).unwrap().contains("write_file"));

    let mut other = Fixture::new();
    other.select("127.0.0.1:1".parse().unwrap(), [1, 2, 3], [10, 20, 30]);
    other.id = Uuid::new_v4();
    other
        .state
        .codex_handoffs
        .session(other.id)
        .lock()
        .await
        .insert(
            "relay".into(),
            Progress {
                calls: 3,
                ..Default::default()
            },
        );
    let text = other.request(false).await;
    assert!(text.contains("未能确认"));
    assert!(!text.contains("已将交接内容写入"));
    assert!(!other.file().exists());
}
