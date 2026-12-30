//! B1 live proof (offline wiremock only): a tier with two DIFFERENT
//! UNGROUPED models — the dearer listed first must still lose to the
//! cheaper one under "cheapest first", and "my order" must keep the
//! listed first. Fake upstreams count hits; nothing leaves loopback.

use std::sync::Arc;

use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn completion_json(model: &str) -> Value {
    json!({
        "id": "chatcmpl-b1", "object": "chat.completion", "created": 1, "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "cached_tokens": 2, "completion_tokens": 5, "total_tokens": 15}
    })
}

fn tier_cfg(order: &str) -> Value {
    json!({
        "version": 1,
        "duskrouter": {
            "connections": {
                "pa": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"},
                "pb": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}
            },
            "maxFailoverAttempts": 4,
            "firstChunkTimeoutMs": 60000,
            "jevUrl": "http://127.0.0.1:9/jev",
            "jevEnabled": false,
            "loadBalanceProfile": "balanced",
            "dynamicWeighting": {"balanced": {"order": order, "switchAway": 0.15}}
        },
        "auto": {
            "mode": "enforce",
            "tiers": {
                "SIMPLE": ["pa/dear-m"],
                "MEDIUM": ["pa/dear-m", "pb/cheap-m"],
                "COMPLEX": ["pa/dear-m"],
                "REASONING": ["pa/dear-m"]
            },
            "routers": {"b1-router": {"mode": "enforce", "tiers": {
                "SIMPLE": ["pa/dear-m"],
                "MEDIUM": ["pa/dear-m", "pb/cheap-m"],
                "COMPLEX": ["pa/dear-m"],
                "REASONING": ["pa/dear-m"]
            }}}
        },
        "routes": {"explorer": ["pa/dear-m"], "implementer": ["pa/dear-m"]}
    })
}

async fn run_case(order: &str) -> (usize, usize) {
    let mock_dear = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion_json("dear-m")))
        .mount(&mock_dear)
        .await;
    let mock_cheap = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion_json("cheap-m")))
        .mount(&mock_cheap)
        .await;

    let mut cfg = tier_cfg(order);
    cfg["duskrouter"]["connections"]["pa"]["baseUrl"] = json!(mock_dear.uri());
    cfg["duskrouter"]["connections"]["pb"]["baseUrl"] = json!(mock_cheap.uri());

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());

    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream = Some(Arc::new(duskrouter_server::upstream::ReqwestUpstreamClient::new(
        {
            let c = cfg.clone();
            Arc::new(move || Arc::new(c.clone()))
        },
        Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| {
            Some("sk-b1-fake".to_string())
        }),
    )));
    rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
    rt.adapter = Arc::new(duskrouter_server::adapter::CoreAdapter::default());
    rt.store = Some(store.clone());

    let conns: Vec<duskrouter_server::connections::ConnectionConfig> = ["pa", "pb"]
        .iter()
        .map(|id| {
            let mut c = duskrouter_server::connections::connection_defaults(
                id,
                &duskrouter_server::connections::ConnectionKind::OpenAiCompat,
            );
            c.base_url = if *id == "pa" { mock_dear.uri() } else { mock_cheap.uri() };
            c
        })
        .collect();
    let catalog_svc = Arc::new(duskrouter_server::catalog::CatalogService::new(store.clone(), conns));
    {
        let book = catalog_svc.price_book();
        let mut b = book.lock().unwrap_or_else(|p| p.into_inner());
        b.load_per_token_map(
            r#"{"pa/dear-m":{"input_cost_per_token":0.000003,"output_cost_per_token":0.000012},"pb/cheap-m":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012}}"#,
        )
        .unwrap();
    }
    rt.catalog = Some(catalog_svc.clone());
    rt.adapter.set_catalog(catalog_svc);

    let state = duskrouter_server::AppState::new();
    state.set_proxy_runtime(rt);
    let state = state
        .with_config_value(cfg)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: "sk-dkr-b1".into(),
            grant: duskrouter_server::pipeline::KeyGrant::unrestricted(Some("k-b1".into()), true),
        }])
        .with_csrf_token("csrf-b1");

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
        .bearer_auth("sk-dkr-b1")
        .header("x-opencode-session-id", "b1-probe-session")
        .json(&json!({
            "model": "b1-router",
            "messages": [{"role": "user", "content": "hello world do a thing"}],
            "stream": false
        }))
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    handle.abort();
    assert_eq!(status, 200, "probe request must succeed: {body}");
    let dear_hits = mock_dear.received_requests().await.unwrap().len() as i64;
    let cheap_hits = mock_cheap.received_requests().await.unwrap().len() as i64;
    (dear_hits as usize, cheap_hits as usize)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cheapest_first_hits_cheaper_ungrouped_model() {
    let (dear, cheap) = run_case("cheapest").await;
    assert!(cheap >= 1, "cheaper ungrouped model must be hit: dear={dear} cheap={cheap}");
    assert_eq!(dear, 0, "dearer listed-first model must not be hit: dear={dear} cheap={cheap}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn my_order_hits_listed_first_over_cheaper() {
    let (dear, cheap) = run_case("order").await;
    assert!(dear >= 1, "listed-first model must be hit under my order: dear={dear} cheap={cheap}");
    assert_eq!(cheap, 0, "cheaper model must not be hit under my order: dear={dear} cheap={cheap}");
}
