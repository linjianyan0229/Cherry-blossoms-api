use super::*;
use crate::{
    app_config::AppType,
    live::engine::DeviceStore,
    mode::state::{self, Mode},
    provider::Provider,
    proxy::providers::codex_compaction::{self, COMPACT_PROMPT},
};
use axum::{http::StatusCode, response::IntoResponse, Json};
use serde_json::{json, Value};
use tokio::sync::Mutex;

fn sse(events: Vec<Value>) -> axum::response::Response {
    let data = events
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>();
    ([("content-type", "text/event-stream")], data).into_response()
}

fn reply(path: &str, body: &Value) -> axum::response::Response {
    if path.ends_with(":streamGenerateContent") {
        let response = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"summary"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":9,"candidatesTokenCount":3}});
        if body.to_string().contains("buffered reply") {
            return Json(response).into_response();
        }
        return sse(vec![response]);
    }
    if path.ends_with("/chat/completions") {
        return sse(vec![
            json!({"id":"chat1","choices":[{"index":0,"delta":{"content":"summary"},"finish_reason":"stop"}]}),
        ]);
    }
    if path.ends_with("/messages") {
        return sse(vec![
            json!({"type":"message_start","message":{"id":"msg_c","model":"claude","usage":{"input_tokens":9}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"summary"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
            json!({"type":"message_stop"}),
        ]);
    }
    let item = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"summary"}]});
    let usage = json!({"input_tokens":123,"output_tokens":4});
    match body["instructions"].as_str() {
        Some("reject choice") if body["tool_choice"] == "none" => {
            return (StatusCode::BAD_REQUEST, "Invalid request").into_response()
        }
        Some("json") => {
            return Json(json!({"status":"completed","output":[item],"usage":usage}))
                .into_response()
        }
        Some("empty") => return Json(json!({"status":"completed","output":[]})).into_response(),
        Some("error") => return (StatusCode::FORBIDDEN, "Forbidden").into_response(),
        Some("truncated") => {
            return sse(vec![
                json!({"type":"response.incomplete","response":{"output":[item]}}),
            ])
        }
        _ => {}
    }
    sse(vec![
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[],"usage":usage}}),
    ])
}

fn configure(model: Option<&str>) {
    let mut settings = crate::settings::get_settings();
    settings.codex_stack_compact_model = model.map(str::to_owned);
    settings.codex_quota_protection.enabled = false;
    crate::settings::update_settings(settings).unwrap();
}

fn assert_one_summary(body: &str) {
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| serde_json::from_str(line.strip_prefix("data: ")?).ok())
        .collect();
    let items: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "response.output_item.done" && e["item"]["type"] == "compaction")
        .collect();
    assert_eq!(items.len(), 1, "{body}");
    assert_eq!(
        items[0]["item"]["encrypted_content"],
        codex_compaction::encode_compaction_summary("summary")
    );
}

#[tokio::test]
async fn codex_compaction_stack_end_to_end() {
    if !crate::sync_utils::in_isolated_process(
        "proxy::server::compaction_tests::codex_compaction_stack_end_to_end",
    ) {
        return;
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mock = Router::new().route(
        "/*path",
        post({
            let seen = seen.clone();
            move |uri: axum::http::Uri, Json(body): Json<Value>| {
                let seen = seen.clone();
                async move {
                    let response = reply(uri.path(), &body);
                    seen.lock().await.push((uri.to_string(), body));
                    response
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    crate::proxy::forwarder::TEST_CODEX_OFFICIAL_PORT
        .set(addr.port())
        .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let db = Arc::new(Database::memory().unwrap());
    let app = AppType::Codex;
    for (id, format) in [
        ("session", "openai_responses"),
        ("native", "openai_responses"),
        ("chat", "openai_chat"),
        ("anth", "anthropic"),
        ("gemini", "gemini_native"),
        ("route", "openai_responses"),
    ] {
        let provider = Provider::with_id(
            id.into(),
            id.into(),
            json!({
                "base_url": format!("http://{addr}/{id}/v1"), "api_format":format,
                "auth":{"OPENAI_API_KEY":"test-key"},
                "config":format!("model = \"{id}-model\"\n"),
            }),
            None,
        );
        db.save_provider(&app, &provider).unwrap();
    }
    let official = crate::database::CODEX_OFFICIAL_PROVIDER_ID;
    let mut provider = Provider::with_id(
        official.into(),
        "Official".into(),
        json!({"auth":{},"config":""}),
        None,
    );
    provider.category = Some("official".into());
    db.save_provider(&app, &provider).unwrap();
    db.set_current_provider(&app, "route").unwrap();
    let store = DeviceStore::for_device();
    state::update(&store, |live| {
        let codex = live.apps.entry("codex".into()).or_default();
        codex.mode = Some(Mode::Proxy);
        codex.proxy_route = Some("route".into());
        codex.stack.enabled = true;
        for id in ["session", "native", "chat", "anth", "gemini"] {
            codex.stack.members.push(id.into());
            codex.stack.keys.insert(id.into(), id.into());
        }
    })
    .unwrap();
    let proxy = ProxyServer::new(
        ProxyConfig {
            listen_port: 0,
            ..Default::default()
        },
        db,
        None,
    );
    let port = proxy.start().await.unwrap().port;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let send = |path: &str, body: &Value| {
        client
            .post(format!("http://127.0.0.1:{port}/v1/responses{path}"))
            .bearer_auth("test-bearer")
            .json(body)
            .send()
    };
    let user = codex_compaction::user_message_item("hi");
    let trigger = json!({"model":"ccs-session/session-model","stream":true,"input":[user,{"type":"compaction_trigger"}],"service_tier":"priority","reasoning":{"effort":"xhigh"}});
    for (model, path, expected) in [
        (
            "ccs-native/native-model",
            "/native/v1/responses",
            "native-model",
        ),
        (
            "ccs-chat/chat-model",
            "/chat/v1/chat/completions",
            "chat-model",
        ),
        ("ccs-anth/anth-model", "/anth/v1/messages", "anth-model"),
        ("route-model", "/route/v1/responses", "route-model"),
    ] {
        configure(Some(model));
        let response = send("", &trigger).await.unwrap();
        let text = response.text().await.unwrap();
        let (url, body) = seen.lock().await.pop().unwrap_or_else(|| panic!("{text}"));
        assert_eq!(url, path, "{text}");
        assert_eq!(body["model"], expected);
        assert!(body.get("service_tier").is_none() && body.pointer("/reasoning/effort").is_none());
        assert!(!body.to_string().contains("compaction_trigger"));
        assert!(body.to_string().contains("CONTEXT CHECKPOINT COMPACTION"));
        assert_one_summary(&text);
    }

    configure(Some("ccs-gemini/gemini-model"));
    let gemini_path = "/gemini/v1beta/models/gemini-model:streamGenerateContent?alt=sse";
    for instructions in ["streamed reply", "buffered reply"] {
        let mut request = trigger.clone();
        request["instructions"] = json!(instructions);
        let text = send("", &request).await.unwrap().text().await.unwrap();
        let (url, body) = seen.lock().await.pop().unwrap_or_else(|| panic!("{text}"));
        assert_eq!(url, gemini_path, "{text}");
        assert!(body.to_string().contains("CONTEXT CHECKPOINT COMPACTION"));
        assert!(body.to_string().contains(instructions));
        assert_one_summary(&text);
    }

    configure(Some("ccs-native/native-model"));
    let mut local = trigger.clone();
    local["input"][1] = json!({"role":"user","content":COMPACT_PROMPT});
    local["tools"] = json!([]);
    local["tool_choice"] = json!("auto");
    local["parallel_tool_calls"] = json!(false);
    let text = send("", &local).await.unwrap().text().await.unwrap();
    assert!(text.contains("summary") && !text.contains("ccswitch-compaction"));
    let (url, body) = seen.lock().await.pop().unwrap();
    assert_eq!(url, "/native/v1/responses");
    assert!(body.get("tool_choice").is_none() && body.get("parallel_tool_calls").is_none());
    let normal = json!({"model":"ccs-session/session-model","input":[user]});
    send("", &normal).await.unwrap().text().await.unwrap();
    assert_eq!(seen.lock().await.pop().unwrap().0, "/session/v1/responses");

    let mut unary = json!({"model":"ccs-session/session-model","input":[user,{"type":"message","role":"assistant","content":"hi"}],"tools":[],"text":{"format":{"type":"json_object"}}});
    for format in ["sse", "json"] {
        unary["instructions"] = json!(format);
        let response = send("/compact?x=1", &unary).await.unwrap();
        let value: Value = response.json().await.unwrap();
        let (url, body) = seen.lock().await.pop().unwrap();
        assert_eq!(url, "/native/v1/responses?x=1");
        assert!(body.get("tool_choice").is_none());
        assert!(body.pointer("/text/format").is_none());
        assert_eq!(body["input"][2], codex_compaction::compaction_prompt_item());
        assert_eq!(value["object"], "response.compaction", "{value}");
        assert!(value["id"].as_str().unwrap().starts_with("resp_"));
        assert_eq!(value["usage"]["input_tokens"], 123);
        assert_eq!(value["output"].as_array().unwrap().len(), 2);
        assert_eq!(value["output"][0], user);
        assert_eq!(
            value["output"][1]["encrypted_content"],
            codex_compaction::encode_compaction_summary("summary")
        );
    }
    for (model, path) in [
        ("ccs-chat/chat-model", "/chat/v1/chat/completions"),
        ("ccs-anth/anth-model", "/anth/v1/messages"),
        ("ccs-gemini/gemini-model", gemini_path),
    ] {
        configure(Some(model));
        let value: Value = send("/compact", &trigger)
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(value["object"], "response.compaction", "{value}");
        assert_eq!(
            value["output"][1]["encrypted_content"],
            codex_compaction::encode_compaction_summary("summary")
        );
        assert_eq!(seen.lock().await.pop().unwrap().0, path);
    }
    configure(Some("ccs-native/native-model"));
    let mut stale = trigger.clone();
    stale["model"] = json!("ccs-deleted/old");
    stale["instructions"] = json!("json");
    assert_one_summary(&send("", &stale).await.unwrap().text().await.unwrap());
    assert_eq!(seen.lock().await.pop().unwrap().0, "/native/v1/responses");
    for problem in ["truncated", "empty", "error"] {
        unary["instructions"] = json!(problem);
        let response = send("/compact", &unary).await.unwrap();
        assert!(!response.status().is_success());
        if problem == "error" {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        assert!(!response
            .text()
            .await
            .unwrap()
            .contains("ccswitch-compaction"));
        assert_eq!(seen.lock().await.pop().unwrap().0, "/native/v1/responses");
    }

    for missing in [
        Some("ccs-gone/gone"),
        Some("ccs-native/removed"),
        Some("removed"),
        None,
        Some("ccs-session/session-model"),
    ] {
        configure(missing);
        let text = send("", &trigger).await.unwrap().text().await.unwrap();
        assert_one_summary(&text);
        assert_eq!(seen.lock().await.pop().unwrap().0, "/session/v1/responses");
        send("/compact", &normal)
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(
            seen.lock().await.pop().unwrap().0,
            "/session/v1/responses/compact"
        );
    }
    configure(Some("ccs-native/native-model"));
    state::update(&store, |live| {
        live.apps.get_mut("codex").unwrap().stack.enabled = false
    })
    .unwrap();
    let plain = json!({"model":"route-model","input":[user]});
    send("/compact", &plain)
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        seen.lock().await.pop().unwrap(),
        ("/route/v1/responses/compact".to_string(), plain)
    );

    state::update(&store, |live| {
        let codex = live.apps.get_mut("codex").unwrap();
        codex.stack.enabled = true;
        codex.proxy_route = Some(official.into());
    })
    .unwrap();
    crate::config::write_json_file(
        &crate::codex_config::get_codex_model_catalog_path(),
        &json!({"models":[{"slug":"gpt-official","visibility":"list"}]}),
    )
    .unwrap();
    configure(Some("gpt-official"));
    let mut request = trigger.clone();
    request["instructions"] = json!("reject choice");
    request["tools"] = json!([{"type":"function","name":"shell"}]);
    let text = send("", &request).await.unwrap().text().await.unwrap();
    assert_one_summary(&text);
    let requests = std::mem::take(&mut *seen.lock().await);
    assert_eq!(requests.len(), 2, "{requests:?}");
    for (i, (url, body)) in requests.iter().enumerate() {
        assert_eq!(url, "/official/responses");
        assert_eq!(body["model"], "gpt-official");
        assert_eq!(body["store"], false);
        assert_eq!(body["input"][1], codex_compaction::compaction_prompt_item());
        assert_eq!(body.get("tool_choice").is_some(), i == 0);
        assert!(body.get("reasoning").is_none() && body.get("service_tier").is_none());
    }
    proxy.stop().await.unwrap();
    server.abort();
}
