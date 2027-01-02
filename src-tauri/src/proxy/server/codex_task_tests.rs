use super::*;
use crate::{
    app_config::AppType,
    live::engine::DeviceStore,
    mode::state::{self, Mode},
    provider::{Provider, ProviderMeta, RequestConcurrency},
    settings::{CodexCompactTarget, CodexImageRoute},
};
use axum::{
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
    Json,
};
use serde_json::{json, Value};
use tokio::sync::Mutex;

#[tokio::test]
async fn codex_task_routes_do_not_change_chat_or_duplicate_charges() {
    if !crate::sync_utils::in_isolated_process(
        "proxy::server::codex_task_tests::codex_task_routes_do_not_change_chat_or_duplicate_charges",
    ) { return; }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let app = Router::new().route("/*path", post(move |uri: Uri, headers: HeaderMap, Json(body): Json<Value>| {
        let log = log.clone();
        async move {
            let auth = headers["authorization"].to_str().unwrap().to_string();
            assert!(!headers.contains_key("chatgpt-account-id"));
            // The client sees the chat route. Image edits and compact requests
            // must instead use the selected provider and its current key.
            if uri.path().starts_with("/art/") {
                assert_eq!(headers["x-openai-actor-authorization"], "art-marker");
                assert_eq!(headers["x-relay-auth"], auth.as_str());
                assert_eq!(headers["x-tenant"], "independent");
            } else {
                assert!(!headers.contains_key("x-openai-actor-authorization"));
                assert!(!headers.contains_key("x-relay-auth"));
            }
            log.lock().await.push((uri.to_string(), auth.clone(), body.clone()));
            if body["instructions"] == "fail" {
                return (StatusCode::BAD_GATEWAY, "summary unavailable").into_response();
            }
            if body["input"][0]["output"].as_str().is_some_and(|s|s.len()>4096) {
                return (StatusCode::PAYLOAD_TOO_LARGE,"request too large").into_response();
            }
            if uri.path().contains("/images/") {
                if body["prompt"] == "mcp-test" {
                    return Json(json!({"data":[{"b64_json":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="}]})).into_response();
                }
                if body["prompt"] == "limited" && auth.ends_with("art-key") {
                    return (StatusCode::TOO_MANY_REQUESTS, "quota").into_response();
                }
                if body["prompt"] == "rejected" {
                    return (StatusCode::BAD_GATEWAY, "rejected").into_response();
                }
                return Json(json!({"data":[{"url":"data:image/png;base64,aW1hZ2U="}],"usage":{"input_tokens":7,"output_tokens":11}})).into_response();
            }
            Json(json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"summary"}]}],"usage":{"input_tokens":19,"output_tokens":3}})).into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let db = Arc::new(Database::memory().unwrap());
    let app = AppType::Codex;
    for id in ["chat", "art", "notes", "member"] {
        let mut provider = Provider::with_id(
            id.into(),
            id.into(),
            json!({
                "base_url":format!("http://{addr}/{id}/v1"),
                "auth":{"OPENAI_API_KEY":format!("{id}-key")},
                "config":format!("model = \"{id}-model\"\n")
            }),
            None,
        );
        if id == "art" {
            provider.settings_config["config"] = json!(
                r#"
model_provider = "art"
model = "art-model"
[model_providers.art.http_headers]
x-openai-actor-authorization = "art-marker"
x-relay-auth = "Bearer art-key"
x-tenant = "independent"
"#
            );
        }
        if matches!(id, "art" | "notes") {
            provider.meta = Some(ProviderMeta {
                request_concurrency: Some(RequestConcurrency { enabled:true, count:3 }),
                api_key_pool: Some(serde_json::from_value(json!({
                    "enabled":true, "strategy":"roundRobin", "primarySteps":1, "primaryName":"first",
                    "keys":[{"id":"two","name":"second","apiKey":format!("{id}-other"),"steps":1}]
                })).unwrap()),
                ..Default::default()
            });
        }
        db.save_provider(&app, &provider).unwrap();
    }
    db.set_current_provider(&app, "chat").unwrap();
    let store = DeviceStore::for_device();
    state::update(&store, |live| {
        let codex = live.apps.entry("codex".into()).or_default();
        codex.mode = Some(Mode::Proxy);
        codex.attached = true;
        codex.proxy_route = Some("chat".into());
    })
    .unwrap();
    let mut settings = crate::settings::get_settings();
    settings.codex_quota_protection.enabled = false;
    settings.codex_image_route = Some(CodexImageRoute {
        provider_id: Some("art".into()),
        model: Some("art/model".into()),
        size: Some("1536x1024".into()),
        timeout_seconds: 15,
        fallback_to_default: false,
    });
    settings.codex_compact_target = Some(CodexCompactTarget {
        provider_id: "notes".into(),
        model: "brief".into(),
    });
    crate::settings::update_settings(settings.clone()).unwrap();
    let proxy = ProxyServer::new(
        ProxyConfig {
            listen_port: 0,
            enable_logging: true,
            ..Default::default()
        },
        db.clone(),
        None,
    );
    let port = proxy.start().await.unwrap().port;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let send = |path: &str, body: &Value| {
        client
            .post(format!("http://127.0.0.1:{port}/v1/{path}"))
            .bearer_auth("test-client")
            .header("chatgpt-account-id", "test-account")
            .header("x-openai-actor-authorization", "chat-marker")
            .header("session-id", "conversation-id-123456789")
            .json(body)
    };

    let chat = json!({"model":"chat-model","input":"hello"});
    let response = send("responses", &chat).send().await.unwrap();
    assert!(
        response.status().is_success(),
        "{:?}",
        response.text().await
    );
    assert_eq!(seen.lock().await.pop().unwrap().0, "/chat/v1/responses");

    // Exercise the outgoing wire copy and the live opt-out against the same proxy.
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use image::{
        codecs::png::{CompressionType, FilterType, PngEncoder},
        ExtendedColorType, ImageEncoder,
    };
    let mut png = vec![];
    PngEncoder::new_with_quality(
        &mut png,
        CompressionType::Uncompressed,
        FilterType::NoFilter,
    )
    .write_image(
        &[42, 83, 160].repeat(400 * 240),
        400,
        240,
        ExtendedColorType::Rgb8,
    )
    .unwrap();
    let original = format!("data:image/png;base64,{}", STANDARD.encode(png));
    let mut history = json!({"model":"chat-model","input":[
        {"type":"function_call","name":"inspect","arguments":"{}","call_id":"a"},
        {"type":"function_call_output","call_id":"a","output":[
            {"type":"input_image","image_url":original}
        ]},
        {"role":"user","content":"continue"}
    ]});
    for enabled in [false, true] {
        settings.codex_compress_tool_images = enabled;
        crate::settings::update_settings(settings.clone()).unwrap();
        let result = send("responses", &history).send().await.unwrap();
        assert!(result.status().is_success());
        let (_, _, sent) = seen.lock().await.pop().unwrap();
        let image = sent["input"][1]["output"][0]["image_url"].as_str().unwrap();
        if enabled {
            assert!(image.starts_with("data:image/jpeg;base64,") && image.len() < original.len());
        } else {
            assert!(image == original);
        }
    }
    // The latest result is still previewed for an independent summary.
    history["input"].as_array_mut().unwrap().pop();
    for (path, key, size) in [
        ("generations", "art-key", "auto"),
        ("edits", "art-other", "1024x1024"),
    ] {
        let body = json!({"model":"gpt-image-2","prompt":"draw","image":"data:image/png;base64,YQ==","size":size});
        let response = send(&format!("images/{path}?test=1"), &body)
            .send()
            .await
            .unwrap();
        let output: Value = response.json().await.unwrap();
        assert_eq!(output["data"][0]["b64_json"], "aW1hZ2U=", "{output}");
        assert!(output["data"][0].get("url").is_none());
        let mut calls = seen.lock().await;
        assert_eq!(calls.len(), 1);
        let (url, auth, sent) = calls.pop().unwrap();
        assert_eq!(url, format!("/art/v1/images/{path}?test=1"));
        assert_eq!(auth, format!("Bearer {key}"));
        assert_eq!(sent["model"], "art/model");
        assert_eq!(sent["image"], body["image"]);
        assert_eq!(
            sent["size"],
            if size == "auto" { "1536x1024" } else { size }
        );
    }
    for key in ["notes-key", "notes-other"] {
        let response = send("responses/compact", &history).send().await.unwrap();
        let output: Value = response.json().await.unwrap();
        assert_eq!(output["object"], "response.compaction", "{output}");
        let mut calls = seen.lock().await;
        assert_eq!(calls.len(), 1);
        let (url, auth, sent) = calls.pop().unwrap();
        assert_eq!(url, "/notes/v1/responses");
        assert_eq!(auth, format!("Bearer {key}"));
        assert_eq!(sent["model"], "brief");
        assert!(sent["input"][1]["output"][0]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,"));
    }
    for last in [
        json!({"type":"compaction_trigger"}),
        json!({"type":"message","role":"user","content":"You are performing a CONTEXT CHECKPOINT COMPACTION."}),
    ] {
        let body = json!({"model":"chat-model","input":[{"type":"additional_tools","tools":[]},last],"previous_response_id":"old","stream":false});
        let response = send("responses", &body).send().await.unwrap();
        assert!(
            response.status().is_success(),
            "{:?}",
            response.text().await
        );
        let (url, _, sent) = seen.lock().await.pop().unwrap();
        assert_eq!(url, "/notes/v1/responses");
        assert_eq!(sent["model"], "brief");
        assert!(sent.get("previous_response_id").is_none());
        assert_ne!(sent["input"][0]["type"], "additional_tools");
    }
    let switch = json!({
        "thread_id":"thread-switched","request_kind":"compaction",
        "compaction":{"trigger":"auto","phase":"pre_turn","reason":"model_downshift"}
    });
    let body = json!({"model":"ccs-old/unknown","client_metadata":{"x-codex-turn-metadata":switch.to_string()},
        "input":[{"type":"message","role":"user","content":"custom summary prompt"}]});
    let response = send("responses", &body).send().await.unwrap();
    assert!(response.status().is_success());
    let (url, _, sent) = seen.lock().await.pop().unwrap();
    assert_eq!(url, "/notes/v1/responses");
    assert_eq!(sent["model"], "brief");
    let large = json!({"model":"chat-model","input":[
        {"type":"function_call_output","call_id":"c","output":format!("start{}end","图".repeat(2000))},
        {"type":"message","role":"user","content":[{"type":"input_image","image_url":format!("data:image/jpeg;base64,{}","a".repeat(600))}]}
    ]});
    let response = send("responses/compact", &large).send().await.unwrap();
    let summary: Value = response.json().await.unwrap();
    assert_eq!(summary["output"][0], large["input"][1], "{summary}");
    let calls = std::mem::take(&mut *seen.lock().await);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].1, calls[1].1);
    assert_eq!(calls[1].0, "/notes/v1/responses");
    let output = calls[1].2["input"][0]["output"].as_str().unwrap();
    assert!(output.starts_with("start") && output.ends_with("end") && output.len() < 4096);
    assert_eq!(calls[1].2["input"][1]["content"][0]["type"], "input_text");
    let limited = json!({"model":"gpt-image-2","prompt":"limited"});
    let response = send("images/generations", &limited).send().await.unwrap();
    assert!(response.status().is_success());
    let calls = std::mem::take(&mut *seen.lock().await);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].1, "Bearer art-key");
    assert_eq!(calls[1].1, "Bearer art-other");
    assert_eq!(calls[0].2, calls[1].2);

    let mut fail = chat.clone();
    fail["instructions"] = json!("fail");
    for _ in 0..3 {
        let response = send("responses/compact", &fail).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }
    assert_eq!(
        send("responses/compact", &fail)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(std::mem::take(&mut *seen.lock().await).len(), 3);
    send("responses", &chat).send().await.unwrap();
    assert_eq!(seen.lock().await.pop().unwrap().0, "/chat/v1/responses");

    let mcp = |body: &Value| {
        client
            .post(format!("http://127.0.0.1:{port}/codex/mcp/images"))
            .json(body)
    };
    let rpc = |id: u64, method: &str, params: Value| json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    let init = rpc(1, "initialize", json!({"protocolVersion":"2025-06-18"}));
    let list = rpc(2, "tools/list", json!({}));
    let call = rpc(
        3,
        "tools/call",
        json!({"name":"generate_image","arguments":{"prompt":"mcp-test","quality":"medium"}}),
    );
    let init: Value = mcp(&init).send().await.unwrap().json().await.unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert!(init["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("generate_image"));
    let listed: Value = mcp(&list).send().await.unwrap().json().await.unwrap();
    assert_eq!(listed["result"]["tools"][0]["name"], "generate_image");
    assert_eq!(
        mcp(&call)
            .header("origin", "https://example.com")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let mut notification = call.clone();
    notification.as_object_mut().unwrap().remove("id");
    assert_eq!(
        mcp(&notification).send().await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    for bad in [
        json!({"prompt":""}),
        json!({"prompt":"abc","size":"bad"}),
        json!({"prompt":"abc","model":"other"}),
        json!({"prompt":"abc","output_path":"other"}),
    ] {
        let request = rpc(
            4,
            "tools/call",
            json!({"name":"generate_image","arguments":bad}),
        );
        let invalid: Value = mcp(&request).send().await.unwrap().json().await.unwrap();
        assert_eq!(invalid["error"]["code"], -32602);
    }
    assert!(seen.lock().await.is_empty());
    let generated: Value = mcp(&call).send().await.unwrap().json().await.unwrap();
    assert_eq!(generated["result"]["isError"], false, "{generated}");
    let path = generated["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .strip_prefix("Saved image: ")
        .unwrap();
    assert!(std::path::Path::new(path).starts_with(
        crate::codex_config::get_codex_config_dir().join("generated_images/cc-switch")
    ));
    assert!(std::fs::read(path).unwrap().starts_with(b"\x89PNG"));
    let requests = std::mem::take(&mut *seen.lock().await);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "/art/v1/images/generations");
    assert_eq!(
        requests[0].2,
        json!({"model":"art/model","prompt":"mcp-test","quality":"medium","size":"1536x1024","n":1})
    );

    let image = json!({"model":"gpt-image-2","prompt":"draw"});
    settings.codex_image_route.as_mut().unwrap().provider_id = Some("deleted".into());
    crate::settings::update_settings(settings.clone()).unwrap();
    assert!(!send("images/generations", &image)
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    assert!(seen.lock().await.is_empty());
    settings
        .codex_image_route
        .as_mut()
        .unwrap()
        .fallback_to_default = true;
    crate::settings::update_settings(settings.clone()).unwrap();
    let missing: Value = mcp(&call).send().await.unwrap().json().await.unwrap();
    assert_eq!(missing["result"]["isError"], true);
    assert!(seen.lock().await.is_empty());
    send("images/generations", &image).send().await.unwrap();
    let (url, _, sent) = seen.lock().await.pop().unwrap();
    assert_eq!(url, "/chat/v1/images/generations");
    assert_eq!(sent["model"], "gpt-image-2");
    assert!(sent.get("size").is_none());

    state::update(&store, |live| {
        let stack = &mut live.apps.get_mut("codex").unwrap().stack;
        stack.enabled = true;
        stack.members.push("member".into());
        stack.keys.insert("p".into(), "member".into());
    })
    .unwrap();
    let route = settings.codex_image_route.as_mut().unwrap();
    route.provider_id = None;
    route.model = None;
    crate::settings::update_settings(settings).unwrap();
    let empty: Value = mcp(&list).send().await.unwrap().json().await.unwrap();
    assert_eq!(empty["result"]["tools"], json!([]));
    let stale: Value = mcp(&call).send().await.unwrap().json().await.unwrap();
    assert_eq!(stale["result"]["isError"], true);
    assert!(seen.lock().await.is_empty());
    let turn = json!({"model":"ccs-p/member-model","input":"go","client_metadata":{"x-codex-turn-metadata":"{\"turn_id\":\"t1\"}"}});
    send("responses", &turn).send().await.unwrap();
    assert_eq!(seen.lock().await.pop().unwrap().0, "/member/v1/responses");
    // A later conversation request must not steal an image of the earlier turn.
    send("responses", &chat).send().await.unwrap();
    assert_eq!(seen.lock().await.pop().unwrap().0, "/chat/v1/responses");
    let response = send(
        "images/generations",
        &json!({"prompt":"rejected","model":"gpt-image-2"}),
    )
    .header("x-codex-image-turn-id", "t1")
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let calls = std::mem::take(&mut *seen.lock().await);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "/member/v1/images/generations");
    assert_eq!(calls[0].2["model"], "gpt-image-2");
    let recorded: i64 = crate::database::lock_recovering(&db.conn)
        .unwrap()
        .query_row(
            "SELECT COUNT(DISTINCT provider_id) FROM proxy_request_logs
             WHERE (provider_id='art' AND model='art/model' AND api_key_name='second' AND input_tokens=7)
                OR (provider_id='notes' AND model='brief' AND api_key_name='first' AND input_tokens=19)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(recorded, 2);
    proxy.stop().await.unwrap();
    server.abort();
}
