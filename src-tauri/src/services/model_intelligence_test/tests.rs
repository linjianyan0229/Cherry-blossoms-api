use super::*;
use axum::{extract::State, http::HeaderMap, routing::post, Json, Router};
use serde_json::Value;

#[test]
#[serial_test::serial]
fn headless_state_restores_the_same_test_service_without_retaining_it() {
    let _home = crate::test_support::TestHome::new();
    let state = AppState::new(Arc::new(Database::memory().unwrap()));
    state
        .model_intelligence_test
        .running
        .lock()
        .unwrap()
        .insert("in-flight-provider".into());
    state
        .model_intelligence_test
        .started
        .store(true, Ordering::SeqCst);
    let weak = crate::store::WeakAppState::from_state(&state);
    let restored = weak.upgrade(state.proxy_service.clone()).unwrap();
    assert!(Arc::ptr_eq(
        &state.model_intelligence_test.running,
        &restored.model_intelligence_test.running
    ));
    assert!(restored
        .model_intelligence_test
        .running
        .lock()
        .unwrap()
        .contains("in-flight-provider"));
    assert!(restored
        .model_intelligence_test
        .started
        .load(Ordering::SeqCst));
    assert!(Arc::ptr_eq(
        &state.model_intelligence_test.started,
        &restored.model_intelligence_test.started
    ));
    assert!(Arc::ptr_eq(
        &state.model_intelligence_test.db,
        &restored.model_intelligence_test.db
    ));
    let proxy = state.proxy_service.clone();
    let weak_test = state.model_intelligence_test.downgrade();
    drop(restored);
    drop(state);
    assert!(weak_test.upgrade().is_none());
    assert!(weak.upgrade(proxy).is_none());
}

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
    assert_eq!(
        snapshot(&p).unwrap().url,
        "https://api.example.com/v1/responses"
    );
    assert_eq!(snapshot(&p).unwrap().keys.len(), 2);
    p.settings_config["base_url"] = json!("https://api.example.com/custom");
    assert_eq!(
        snapshot(&p).unwrap().url,
        "https://api.example.com/custom/responses"
    );
    p.settings_config["base_url"] = json!("https://api.example.com/custom/responses/");
    p.meta.as_mut().unwrap().is_full_url = Some(true);
    assert_eq!(
        snapshot(&p).unwrap().url,
        "https://api.example.com/custom/responses"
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
    for format in ["openai_chat", "anthropic"] {
        p.meta.as_mut().unwrap().api_format = Some(format.into());
        assert!(snapshot(&p).is_err());
    }
    p.meta.as_mut().unwrap().api_format = None;
    p.meta.as_mut().unwrap().is_full_url = None;
    p.settings_config["base_url"] = json!("http://localhost:4444");
    assert_eq!(
        snapshot(&p).unwrap().url,
        "http://localhost:4444/v1/responses"
    );
    for invalid in [
        "file:///etc/passwd",
        "https://user:pass@api.example.com",
        "https://api.example.com?key=secret",
        "https://api.example.com#fragment",
    ] {
        p.settings_config["base_url"] = json!(invalid);
        assert!(snapshot(&p).is_err());
    }
}

#[test]
fn never_treats_old_candy_answers_as_success_and_redacts_errors() {
    let current = snapshot(&provider(&["m1"], true)).unwrap();
    let mut batch = new_batch("p", &current, 1);
    for error in [
        "secret-primary-candy failed",
        "secret-secondary-candy failed",
    ] {
        apply_outcome(
            &mut batch.result.models[0],
            Err(error.into()),
            &current.secrets,
        );
        let encoded = serde_json::to_string(&batch).unwrap();
        assert!(!encoded.contains("secret-primary-candy"));
        assert!(!encoded.contains("secret-secondary-candy"));
        assert!(encoded.contains("[REDACTED]"));
    }
    assert!(!batch.result.models[0].success);
    assert!(batch.result.models[0].fingerprint.is_none());
    assert_ne!(TRANSPORT_REVISION, "local-codex-responses-candy-v1");
}

#[test]
fn headers_and_transport_are_part_of_revision_and_header_secrets_are_redacted() {
    let mut p = provider(&["m1"], false);
    let original = snapshot(&p).unwrap().fingerprint;
    p.meta.as_mut().unwrap().custom_user_agent = Some("configured-agent/1".into());
    let with_ua = snapshot(&p).unwrap().fingerprint;
    assert_ne!(original, with_ua);
    p.meta.as_mut().unwrap().local_proxy_request_overrides = Some(
        serde_json::from_value(json!({"headers":{"X-Vendor-Secret":"vendor-secret-candy"}}))
            .unwrap(),
    );
    let current = snapshot(&p).unwrap();
    assert_ne!(with_ua, current.fingerprint);
    assert_eq!(
        clean_text("failed vendor-secret-candy", &current.secrets),
        "failed [REDACTED]"
    );
    assert_ne!(current.fingerprint, "old-manxue-fingerprint");
    let proxy = "http://localhost:8311";
    p.meta.as_mut().unwrap().proxy_url = Some(proxy.into());
    let proxied = snapshot(&p).unwrap();
    assert_eq!(proxied.proxy_url.as_deref(), Some(proxy));
    assert_ne!(proxied.fingerprint, current.fingerprint);
    assert_eq!(clean_text(proxy, &proxied.secrets), "[REDACTED]");
}

#[test]
fn unrelated_settings_and_toml_formatting_do_not_restart_a_paid_test() {
    let mut p = provider(&["m1"], false);
    p.settings_config["config"] = json!("model_provider = 'chosen'\nmodel = 'default-a'\n[model_providers.chosen.http_headers]\nx-tenant = 'test'\nx-client = 'codex'\n");
    let original = snapshot(&p).unwrap().fingerprint;
    p.settings_config["config"] = json!("# User comment\nmodel = 'default-b'\nmodel_provider = 'chosen'\n\n[model_providers.chosen.http_headers]\nx-client = 'codex'\nx-tenant = 'test'\n");
    assert_eq!(snapshot(&p).unwrap().fingerprint, original);
    p.settings_config["unused"] = json!("not part of the test");
    assert_eq!(snapshot(&p).unwrap().fingerprint, original);
}

#[derive(Clone, Default)]
struct FakeServer {
    requests: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
    barrier: Option<Arc<tokio::sync::Barrier>>,
    change_revision: Option<(Arc<Database>, Provider)>,
    fail: bool,
}

async fn respond(
    State(state): State<FakeServer>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (axum::http::StatusCode, Json<Value>) {
    state
        .requests
        .lock()
        .unwrap()
        .push((headers.clone(), body.clone()));
    if let Some(barrier) = state.barrier {
        barrier.wait().await;
    }
    if let Some((db, mut provider)) = state.change_revision {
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
    if state.fail {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":{"message":"upstream unavailable"}})),
        );
    }
    let fixture_numbers = fingerprint::tests::numbers();
    let answer = if headers["authorization"] == "Bearer secret-primary-candy" {
        fixture_numbers.as_str()
    } else {
        "22"
    };
    (
        axum::http::StatusCode::OK,
        Json(json!({"object":"response","status":"completed",
        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":answer}]}],
        "usage":{"input_tokens":10,"output_tokens":20}})),
    )
}

async fn server(state: FakeServer) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/v1/responses", post(respond))
        .with_state(state);
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, handle)
}

async fn run_fixture(
    mut p: Provider,
    state: FakeServer,
    interrupted: bool,
) -> (ModelIntelligenceTestService, StoredBatch) {
    let db = state
        .change_revision
        .as_ref()
        .map(|(db, _)| db.clone())
        .unwrap_or_else(|| Arc::new(Database::memory().unwrap()));
    let (url, server) = server(state).await;
    p.settings_config["base_url"] = json!(url);
    db.save_provider(&AppType::Codex, &p).unwrap();
    let service = ModelIntelligenceTestService::new(db);
    let current = Arc::new(snapshot(&p).unwrap());
    let mut batch = new_batch(&p.id, &current, chrono::Utc::now().timestamp_millis());
    if interrupted {
        batch.tasks[0].submission_started = true;
    }
    let batch = Arc::new(AsyncMutex::new(batch));
    let api = ApiClient::production(&current.url, current.proxy_url.as_deref()).unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        service.run_batch(&api, current, batch.clone(), None),
    )
    .await
    .unwrap()
    .unwrap();
    server.abort();
    let saved = batch.lock().await.clone();
    (service, saved)
}

#[tokio::test]
async fn daily_history_is_per_completed_batch_and_survives_reload() {
    let (url, server) = server(FakeServer::default()).await;
    let mut p = provider(&["fixture-model", "other"], true);
    p.settings_config["base_url"] = json!(url);
    let db = Arc::new(Database::memory().unwrap());
    db.save_provider(&AppType::Codex, &p).unwrap();
    let mut history = Vec::new();
    for _ in 0..2 {
        let service = ModelIntelligenceTestService::new(db.clone());
        let started = service.start_test(p.id.clone(), None, false).await.unwrap();
        assert!(started.running);
        assert_eq!(started.daily_history, history);
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let result = service.get_results().unwrap().remove(&p.id).unwrap();
                if !result.running {
                    break result;
                }
                assert_eq!(result.daily_history, history);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // Only one of the two ranked combinations matches. Both unranked
        // combinations still contribute to the denominator.
        history.push(FingerprintRoundSummary {
            tested_at: result.tested_at,
            matched: 1,
            total: 4,
        });
        assert_eq!(result.daily_history, history);
    }
    server.abort();
}

#[tokio::test]
async fn legacy_results_recover_one_round_and_roll_over_on_local_completion_day() {
    let (service, mut batch) = run_fixture(
        provider(&["fixture-model"], false),
        FakeServer::default(),
        false,
    )
    .await;
    let id = batch.result.provider_id.clone();
    let mut legacy = serde_json::to_value(&batch).unwrap();
    legacy["result"]
        .as_object_mut()
        .unwrap()
        .remove("dailyHistory");
    service
        .db
        .set_setting(&storage_key(&id), &legacy.to_string())
        .unwrap();
    for _ in 0..2 {
        let loaded = service.get_results().unwrap().remove(&id).unwrap();
        assert_eq!(loaded.daily_history, batch.result.daily_history);
        assert_eq!(loaded.daily_history[0].matched, 1);
    }
    let result = &mut batch.result;
    let yesterday = Local::now() - chrono::Days::new(1);
    result.finish(yesterday);
    service.save(&batch, None).await.unwrap();
    assert!(service.get_results().unwrap()[&id].daily_history.is_empty());
    // A batch spanning midnight belongs to the day on which it finishes.
    let result = &mut batch.result;
    result.models[0]
        .fingerprint
        .as_mut()
        .unwrap()
        .candidates
        .clear();
    result.finish(Local::now());
    assert_eq!(result.daily_history.len(), 1);
    assert_eq!(result.daily_history[0].matched, 0);
    assert_eq!(result.daily_history[0].total, 1);
}

#[tokio::test]
async fn only_the_first_candidate_counts_even_without_confidence() {
    let (_, batch) = run_fixture(
        provider(&["fixture-model"], false),
        FakeServer::default(),
        false,
    )
    .await;
    let mut result = batch.result;
    let row = &mut result.models[0];
    row.status = "partial".into();
    row.success = false;
    let report = row.fingerprint.as_mut().unwrap();
    report.decision = lmfpd::Decision::Partial;
    report.candidates[0].probability = None;
    result.finish(Local::now());
    assert_eq!(result.daily_history.last().unwrap().matched, 1);
    let candidates = &mut result.models[0].fingerprint.as_mut().unwrap().candidates;
    candidates.push(candidates[0].clone());
    candidates[0].model = "fixture-model-2".into();
    result.finish(Local::now());
    assert_eq!(result.daily_history.last().unwrap().matched, 0);
}

#[tokio::test]
async fn every_model_tests_all_keys_concurrently_and_reports_them_separately() {
    let state = FakeServer {
        barrier: Some(Arc::new(tokio::sync::Barrier::new(2))),
        ..Default::default()
    };
    let requests = state.requests.clone();
    let (_, batch) = run_fixture(provider(&["m1", "m2"], true), state, false).await;
    assert!(!batch.result.running);
    assert_eq!(batch.result.models.len(), 4);
    assert!(batch.result.models[0].success);
    assert!(!batch.result.models[1].success);
    assert!(batch.result.models[2].success);
    assert!(!batch.result.models[3].success);
    assert_eq!(batch.result.models[0].key_name.as_deref(), Some("github"));
    assert_eq!(batch.result.models[1].key_name.as_deref(), Some("linuxdo"));
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 12);
    assert!(requests[..6].iter().all(|(_, body)| body["model"] == "m1"));
    assert!(requests[6..].iter().all(|(_, body)| body["model"] == "m2"));
    let mut sessions = HashSet::new();
    for (headers, body) in requests.iter() {
        let session = headers["session_id"].to_str().unwrap();
        assert!(sessions.insert(session.to_string()));
        assert_eq!(body["prompt_cache_key"], session);
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert!(body.get("api_key").is_none());
        assert!(body.get("base_url").is_none());
        assert!(body.get("benchmark").is_none());
        assert!(body.get("expectedAnswer").is_none());
    }
}

#[tokio::test]
async fn interrupted_request_is_not_resent_and_unsent_keys_can_continue() {
    let state = FakeServer::default();
    let requests = state.requests.clone();
    let (_, batch) = run_fixture(provider(&["m1"], true), state, true).await;
    assert_eq!(requests.lock().unwrap().len(), 3);
    assert_eq!(
        requests.lock().unwrap()[0].0["authorization"],
        "Bearer secret-secondary-candy"
    );
    assert_eq!(batch.result.models[0].status, "error");
    assert!(batch.result.models[0]
        .error
        .as_ref()
        .unwrap()
        .contains("中断"));
    assert!(!batch.result.running);
}

#[tokio::test]
async fn upstream_failure_does_not_retry_or_hide_other_key_results() {
    let state = FakeServer {
        fail: true,
        ..Default::default()
    };
    let requests = state.requests.clone();
    let (_, batch) = run_fixture(provider(&["m1"], true), state, false).await;
    assert_eq!(requests.lock().unwrap().len(), 6);
    assert!(batch
        .result
        .models
        .iter()
        .all(|result| result.status == "unscorable" && !result.success));
}

#[tokio::test]
async fn configuration_change_stops_next_calls_and_hides_old_results() {
    let db = Arc::new(Database::memory().unwrap());
    let p = provider(&["m1", "m2"], false);
    let state = FakeServer {
        change_revision: Some((db, p.clone())),
        ..Default::default()
    };
    let requests = state.requests.clone();
    let (service, batch) = run_fixture(p, state, false).await;
    let requests = requests.lock().unwrap();
    assert!(!requests.is_empty() && requests.len() <= 3);
    assert!(requests.iter().all(|(_, body)| body["model"] == "m1"));
    assert!(!batch.result.models[0].success);
    assert!(service.get_results().unwrap().is_empty());
}

#[tokio::test]
async fn interval_and_in_flight_guard_avoid_duplicate_batches() {
    let p = provider(&["m1"], false);
    let db = Arc::new(Database::memory().unwrap());
    db.save_provider(&AppType::Codex, &p).unwrap();
    let service = ModelIntelligenceTestService::new(db);
    let current = snapshot(&p).unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let mut batch = new_batch(&p.id, &current, now);
    batch.result.running = false;
    service.save(&batch, None).await.unwrap();
    assert!(!is_due(&batch, &current.config, now + 3_599_999));
    assert!(is_due(&batch, &current.config, now + 3_600_000));
    assert!(
        !service
            .start_test(p.id.clone(), None, true)
            .await
            .unwrap()
            .running
    );
    batch.result.running = true;
    service.save(&batch, None).await.unwrap();
    service.running.lock().unwrap().insert(p.id.clone());
    assert!(service.start_test(p.id, None, false).await.unwrap().running);
    assert_eq!(service.running.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn legacy_remote_results_are_hidden_and_never_polled() {
    let p = provider(&["m1"], false);
    let db = Arc::new(Database::memory().unwrap());
    db.save_provider(&AppType::Codex, &p).unwrap();
    let service = ModelIntelligenceTestService::new(db);
    let mut batch = serde_json::to_value(new_batch(&p.id, &snapshot(&p).unwrap(), 1)).unwrap();
    batch["fingerprint"] = json!("old-manxue-fingerprint");
    batch["tasks"] = json!([{"index":0,"idempotencyKey":"old-id","submissionStarted":true,"remoteTaskId":"old-remote-task","startedAt":1}]);
    service
        .db
        .set_setting(&storage_key(&p.id), &batch.to_string())
        .unwrap();
    assert!(service.load(&p.id).unwrap().is_some());
    assert!(service.get_results().unwrap().is_empty());
}
