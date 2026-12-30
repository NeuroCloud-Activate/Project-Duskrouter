//! Payg default unticked (2026-12-28 decision): with a default
//! config (no saved Auto-group list), a grouped model on a spent
//! subscription plan must NOT fall back to OpenRouter — paid backup
//! only happens once the user ticks it. Real router, fake upstreams
//! counting hits; nothing leaves loopback.

use std::sync::Arc;

use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn completion_json(model: &str) -> Value {
    json!({
        "id": "chatcmpl-payg", "object": "chat.completion", "created": 1, "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "cached_tokens": 2, "completion_tokens": 5, "total_tokens": 15}
    })
}

fn cfg_for(_go_uri: &str, _or_uri: &str, ticked: bool) -> Value {
    // Config baseUrls stay at the real public endpoints: a
    // loopback baseUrl would (correctly) tick by default as a
    // never-bill local endpoint. Sends still hit the mocks via
    // the CatalogService connection base URLs below.
    let mut dw = json!({"autoGroup": true});
    if ticked {
        dw["autoGroupProviders"] = json!(["go-plan", "ore"]);
    }
    json!({
        "version": 1,
        "duskrouter": {
            "connections": {
                "go-plan": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go", "plan": "go"},
                "ore": {"type": "openrouter", "baseUrl": "https://openrouter.ai/api/v1"},
            },
            "maxFailoverAttempts": 4,
            "firstChunkTimeoutMs": 60000,
            "jevUrl": "http://127.0.0.1:9/jev",
            "dynamicWeighting": dw,
        },
        "auto": {
            "mode": "enforce",
            "tiers": {
                "SIMPLE": ["go-plan/shared-m", "ore/shared-m"],
                "MEDIUM": ["go-plan/shared-m", "ore/shared-m"],
                "COMPLEX": ["go-plan/shared-m"],
                "REASONING": ["go-plan/shared-m"],
            },
            "shareGroups": {"MEDIUM": [["go-plan/shared-m", "ore/shared-m"]]},
            "routers": {"payg-router": {
                "tiers": {
                    "SIMPLE": ["go-plan/shared-m", "ore/shared-m"],
                    "MEDIUM": ["go-plan/shared-m", "ore/shared-m"],
                    "COMPLEX": ["go-plan/shared-m"],
                    "REASONING": ["go-plan/shared-m"],
                },
                "shareGroups": {"MEDIUM": [["go-plan/shared-m", "ore/shared-m"]]},
            }},
        },
    })
}

async fn run_case(ticked: bool) -> (usize, usize) {
    let mock_go = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion_json("shared-m")))
        .mount(&mock_go)
        .await;
    let mock_or = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion_json("shared-m")))
        .mount(&mock_or)
        .await;

    let cfg = cfg_for(&mock_go.uri(), &mock_or.uri(), ticked);

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    let caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true});
    for conn in ["go-plan", "ore"] {
        store
            .upsert_catalog(vec![duskrouter_server::store::CatalogRow {
                conn: conn.into(),
                model: "shared-m".into(),
                context_window: Some(128_000),
                dialect: Some("openai".into()),
                caps_extra_json: Some(caps.to_string()),
                ..Default::default()
            }])
            .unwrap();
    }
    // go-plan is spent (fresh row, remaining 0.0): must not serve.
    let now_ms = duskrouter_server::upstream::now_ms() as i64;
    store
        .record_allowance(vec![duskrouter_server::store::AllowanceRow {
            conn: "go-plan".into(),
            window: "weekly".into(),
            used_pct: Some(100.0),
            remaining_pct: Some(0.0),
            reset_ms: Some(now_ms + 7 * 86_400_000),
            fetched_ms: Some(now_ms - 10_000),
            raw_json: None,
        }])
        .unwrap();

    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream = Some(Arc::new(duskrouter_server::upstream::ReqwestUpstreamClient::new(
        {
            let c = cfg.clone();
            Arc::new(move || Arc::new(c.clone()))
        },
        Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| {
            Some("sk-payg-fake".to_string())
        }),
    )));
    rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
    rt.adapter = Arc::new(duskrouter_server::adapter::CoreAdapter::default());
    rt.store = Some(store.clone());
    rt.adapter.set_ranking_store(store.clone());

    let go_conn = {
        let mut c = duskrouter_server::connections::connection_defaults(
            "go-plan",
            &duskrouter_server::connections::ConnectionKind::OpenCodeGo,
        );
        c.base_url = mock_go.uri();
        c
    };
    let or_conn = {
        let mut c = duskrouter_server::connections::connection_defaults(
            "ore",
            &duskrouter_server::connections::ConnectionKind::OpenRouter,
        );
        c.base_url = mock_or.uri();
        c
    };
    let catalog_svc = Arc::new(duskrouter_server::catalog::CatalogService::new(
        store.clone(),
        vec![go_conn, or_conn],
    ));
    rt.catalog = Some(catalog_svc.clone());
    rt.adapter.set_catalog(catalog_svc);

    let state = duskrouter_server::AppState::new();
    state.set_proxy_runtime(rt);
    let state = state
        .with_config_value(cfg)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: "sk-dkr-payg".into(),
            grant: duskrouter_server::pipeline::KeyGrant::unrestricted(Some("k-payg".into()), true),
        }])
        .with_csrf_token("csrf-payg");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = duskrouter_server::build_router(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
    });
    let base = format!("http://{addr}");

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-payg")
        .header("x-opencode-session-id", "payg-probe-session")
        .json(&json!({
            "model": "shared-m",
            "messages": [{"role": "user", "content": "hello world do a thing"}],
            "stream": false
        }))
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .unwrap();
    let _status = resp.status();
    let _text = resp.text().await.unwrap_or_default();
    handle.abort();

    let go = mock_go.received_requests().await.unwrap().len();
    let or = mock_or.received_requests().await.unwrap().len();
    (go, or)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spent_plan_does_not_fall_back_to_unticked_openrouter_but_ticked_does() {
    // Default config (no saved tick list): OpenRouter unticked by
    // default, so the spent plan's model must not use it as backup.
    // (The lone group member, the spent plan itself, may still be
    // walked and error from its real upstream — that is the honest
    // limit outcome, not a paid backup.)
    let (go, or) = run_case(false).await;
    assert_eq!(or, 0, "unticked OpenRouter must not be used as same-model backup by default: go={go} ore={or}");

    // Ticked: OpenRouter is the same-model backup and serves.
    let (go, or) = run_case(true).await;
    assert_eq!(go, 0, "spent plan must not be hit when ticked either: go={go} ore={or}");
    assert!(or >= 1, "ticked OpenRouter must serve as backup: go={go} ore={or}");
}
