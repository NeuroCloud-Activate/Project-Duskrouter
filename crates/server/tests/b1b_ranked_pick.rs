//! B1b live proof (offline wiremock only): a MEDIUM tier with a
//! plan (subscription) model carrying allowance listed DEARER and
//! a cheaper pay-as-you-go model. Under "cheapest first" the plan
//! model must serve (class order beats raw price); when the plan
//! is spent the payg model serves. Fake upstreams count hits;
//! nothing leaves loopback.

use std::sync::Arc;

use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn completion_json(model: &str) -> Value {
    json!({
        "id": "chatcmpl-b1b", "object": "chat.completion", "created": 1, "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "cached_tokens": 2, "completion_tokens": 5, "total_tokens": 15}
    })
}

fn tier_cfg(order: &str) -> Value {
    json!({
        "version": 1,
        "duskrouter": {
            "connections": {
                "pa-plan": {"type": "opencode-go", "baseUrl": "http://127.0.0.1:9/v1", "plan": "go"},
                "pb-payg": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}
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
                "SIMPLE": ["pb-payg/cheap-m"],
                "MEDIUM": ["pa-plan/plan-m", "pb-payg/cheap-m"],
                "COMPLEX": ["pb-payg/cheap-m"],
                "REASONING": ["pb-payg/cheap-m"]
            },
            "routers": {"b1b-router": {"mode": "enforce", "tiers": {
                "SIMPLE": ["pb-payg/cheap-m"],
                "MEDIUM": ["pa-plan/plan-m", "pb-payg/cheap-m"],
                "COMPLEX": ["pb-payg/cheap-m"],
                "REASONING": ["pb-payg/cheap-m"]
            }, "groups": {"MEDIUM": [["pa-plan/plan-m", "pb-payg/cheap-m"]]}}}
        },
        "routes": {"explorer": ["pb-payg/cheap-m"], "implementer": ["pb-payg/cheap-m"]}
    })
}

/// Meter freshness reads the adapter event's `now` — the wall-clock
/// fetch time used by the live path — so the snapshot fetch time
/// must be that same instant. `now` here mirrors production
/// (`SystemTime::now` ms in adapter events).
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn run_case(plan_remaining: f64) -> (usize, usize) {
    let mock_plan = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion_json("plan-m")))
        .mount(&mock_plan)
        .await;
    let mock_payg = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion_json("cheap-m")))
        .mount(&mock_payg)
        .await;

    let mut cfg = tier_cfg("cheapest");
    cfg["duskrouter"]["connections"]["pa-plan"]["baseUrl"] = json!(mock_plan.uri());
    cfg["duskrouter"]["connections"]["pb-payg"]["baseUrl"] = json!(mock_payg.uri());

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    // Catalog rows so both models are known to the router.
    let caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true});
    for (conn, model) in [("pa-plan", "plan-m"), ("pb-payg", "cheap-m")] {
        store
            .upsert_catalog(vec![duskrouter_server::store::CatalogRow {
                conn: conn.into(),
                model: model.into(),
                context_window: Some(128_000),
                dialect: Some("openai".into()),
                caps_extra_json: Some(caps.to_string()),
                ..Default::default()
            }])
            .unwrap();
    }

    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream = Some(Arc::new(duskrouter_server::upstream::ReqwestUpstreamClient::new(
        {
            let c = cfg.clone();
            Arc::new(move || Arc::new(c.clone()))
        },
        Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| {
            Some("sk-b1b-fake".to_string())
        }),
    )));
    rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
    rt.adapter = Arc::new(duskrouter_server::adapter::CoreAdapter::default());
    rt.store = Some(store.clone());
    rt.adapter.set_ranking_store(store.clone());
    // Fresh allowance (production shape): the live handler calls
    // `stamp_live_weights`, which rebuilds the allowance doc from
    // STORE allowance rows for Go/Claude/OD ids — a snapshot set
    // here alone would be replaced. Seed the store row(s) for the
    // plan provider; the snapshot only carries the type/plan
    // markers (OpenCodeGo = subscription kind; an openai-compat
    // provider with a plan string is still payg to the ranking).
    let fetched = now_ms() - 1_000;
    store
        .record_allowance(vec![
            duskrouter_server::store::AllowanceRow {
                conn: "pa-plan".into(),
                window: "monthly".into(),
                used_pct: Some(100.0 * (1.0 - plan_remaining)),
                remaining_pct: Some(plan_remaining),
                reset_ms: Some(now_ms() + 30 * 86_400_000),
                fetched_ms: Some(fetched),
                raw_json: None,
            },
            duskrouter_server::store::AllowanceRow {
                conn: "pa-plan".into(),
                window: "weekly".into(),
                used_pct: Some(100.0 * (1.0 - plan_remaining)),
                remaining_pct: Some(plan_remaining),
                reset_ms: Some(now_ms() + 7 * 86_400_000),
                fetched_ms: Some(fetched),
                raw_json: None,
            },
        ])
        .unwrap();
    rt.adapter.set_allowance_snapshot(json!({
        "providers": {
            "pa-plan": {"type": "opencode-go", "plan": "go"},
            "pb-payg": {"type": "openai-compat"}
        },
        "usage": {
            "pa-plan": {
                "fetchedAt": iso_ms(fetched),
                "status": if plan_remaining <= 0.0 { "exhausted" } else { "ok" },
                "remaining": {"monthly": plan_remaining, "weekly": plan_remaining},
                "windows": {
                    "monthly": {"remaining": plan_remaining, "resetsAtMs": now_ms() + 30 * 86_400_000},
                    "weekly": {"remaining": plan_remaining, "resetsAtMs": now_ms() + 7 * 86_400_000}
                }
            }
        }
    }));

    let plan_conn = duskrouter_server::connections::connection_defaults(
        "pa-plan",
        &duskrouter_server::connections::ConnectionKind::OpenCodeGo,
    );
    let mut plan_conn = plan_conn;
    plan_conn.base_url = mock_plan.uri();
    let payg_conn = {
        let mut c = duskrouter_server::connections::connection_defaults(
            "pb-payg",
            &duskrouter_server::connections::ConnectionKind::OpenAiCompat,
        );
        c.base_url = mock_payg.uri();
        c
    };
    let catalog_svc = Arc::new(duskrouter_server::catalog::CatalogService::new(
        store.clone(),
        vec![plan_conn, payg_conn],
    ));
    {
        let book = catalog_svc.price_book();
        let mut b = book.lock().unwrap_or_else(|p| p.into_inner());
        b.load_per_token_map(
            r#"{"pa-plan/plan-m":{"input_cost_per_token":0.000003,"output_cost_per_token":0.000012},"pb-payg/cheap-m":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012}}"#,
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
            key: "sk-dkr-b1b".into(),
            grant: duskrouter_server::pipeline::KeyGrant::unrestricted(Some("k-b1b".into()), true),
        }])
        .with_csrf_token("csrf-b1b");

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
        .bearer_auth("sk-dkr-b1b")
        .header("x-opencode-session-id", "b1b-probe-session")
        .json(&json!({
            "model": "b1b-router",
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
    let plan_hits = mock_plan.received_requests().await.unwrap().len();
    let payg_hits = mock_payg.received_requests().await.unwrap().len();
    (plan_hits, payg_hits)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_with_allowance_beats_cheaper_payg() {
    let (plan, payg) = run_case(0.60).await;
    assert!(plan >= 1, "plan model with allowance must be hit: plan={plan} payg={payg}");
    assert_eq!(payg, 0, "cheaper payg must not be hit while plan allowance lasts: plan={plan} payg={payg}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spent_plan_falls_to_payg() {
    // Fresh meter at zero = spent plan (the production
    // `stamp_live_weights` path reads store allowance rows; a 0.0
    // remaining with no fresh row would read stale/unknown and
    // correctly never ban).
    let (plan, payg) = run_case(0.0).await;
    assert_eq!(plan, 0, "spent plan must not be hit: plan={plan} payg={payg}");
    assert!(payg >= 1, "payg must serve once plan is spent: plan={plan} payg={payg}");
}
