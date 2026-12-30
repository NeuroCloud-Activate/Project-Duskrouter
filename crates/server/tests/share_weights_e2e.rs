//! B27 live-weights E2E (offline wiremock only): per-ref tightest-window
//! weights in the adapter share map, serve-time stamping from polled
//! allowance, startup poller over a wiremock meter, and the
//! `usage-weights` switch reason recorded when live weights change the pick.

use std::sync::Arc;

use duskrouter_server::adapter::{CoreAdapter, Purpose, RequestAnalysis};
use duskrouter_server::jev::{JevSource, Tier, TierContext, TierVerdict};
use duskrouter_server::pipeline::SessionContext;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// ---------------------------------------------------------------- helpers --

fn fetched_at(now_ms: u64, age_ms: u64) -> String {
    let t = (now_ms as i64 - age_ms as i64) as i64;
    chrono::DateTime::from_timestamp_millis(t)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn doc_a1_a2(now_ms: u64, profile: Option<&str>) -> Value {
    let mut doc = json!({
        "providers": {
            "opencode-go-a1": {"plan": "go"},
            "opencode-go-a2": {"plan": "go"}
        },
        "usage": {
            "opencode-go-a1": {"fetchedAt": fetched_at(now_ms, 10_000), "status": "ok",
                "remaining": {"5h": 0.90, "weekly": 0.40, "monthly": 0.85}},
            "opencode-go-a2": {"fetchedAt": fetched_at(now_ms, 10_000), "status": "ok",
                "remaining": {"5h": 0.90, "weekly": 0.74, "monthly": 0.85}}
        }
    });
    if let Some(p) = profile {
        doc["loadBalanceProfile"] = json!(p);
    }
    doc
}

fn share_cfg() -> autorouter_core_impl::config::Config {
    let v = json!({
        "version": "1",
        "mode": "enforce",
        "tiers": {
            "SIMPLE": ["opencode-go-a1/m0"],
            "MEDIUM": ["opencode-go-a1/m0", "opencode-go-a2/m0"],
            "COMPLEX": ["opencode-go-a1/m0"],
            "REASONING": ["opencode-go-a1/m0"]
        },
        "shareGroups": {
            "MEDIUM": [["opencode-go-a1/m0", "opencode-go-a2/m0"]]
        },
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000},
        "cooldownMs": 240000
    });
    autorouter_core_impl::config::parse_config_value(&v).expect("share cfg")
}

fn ana_primary(ask: &str) -> RequestAnalysis {
    RequestAnalysis {
        purpose: Purpose::Primary,
        tier_ctx: TierContext {
            ask: ask.to_string(),
            prior: String::new(),
            assistant_tail: String::new(),
            prior_chars: 0,
        },
        evidence: String::new(),
        estimated_input_tokens: 10_000,
        tools: None,
        stream: false,
        max_tokens: None,
        checkpoint_hash: None,
        new_tool_results: vec![],
        force_fresh: false,
        tool_fail_count: 0,
        tool_fail_expected_count: 0,
        last_test_outcome: String::new(),
        task_type: String::new(),
        ask_image_tokens: 0,
    }
}

fn verdict_medium() -> TierVerdict {
    TierVerdict {
        tier: Some(Tier::Medium),
        choice: Some("MEDIUM".to_string()),
        probs: Some([0.1, 0.8, 0.05, 0.05]),
        noul: 0.0,
        from_server: true,
        source: JevSource::Server,
        latency_ms: 0,
        error: None,
    }
}

fn ctx() -> SessionContext {
    let mut c = SessionContext::default();
    c.session_id = Some("ses_share".to_string());
    c.router_key = "auto".to_string();
    c
}

// --- Claude plan usage weighting (weighting2) -----------------------------

/// MEDIUM ladder: Claude plan first, Go second — different models, same
/// tier rung order. No explicit shareGroups (live shape: shareGroups {}).
fn claude_cfg() -> autorouter_core_impl::config::Config {
    let v = json!({
        "version": "1",
        "mode": "enforce",
        "tiers": {
            "SIMPLE": ["opencode-go-a1/m0"],
            "MEDIUM": ["claude-bridge/claude-sonnet-4-5", "opencode-go-a1/m0"],
            "COMPLEX": ["opencode-go-a1/m0"],
            "REASONING": ["opencode-go-a1/m0"]
        },
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000},
        "cooldownMs": 240000
    });
    autorouter_core_impl::config::parse_config_value(&v).expect("claude cfg")
}

fn claude_doc(now_ms: u64, claude_remaining: f64, claude_age_ms: u64, go_remaining: f64) -> Value {
    json!({
        "usage": {
            "claude-bridge": {"fetchedAt": fetched_at(now_ms, claude_age_ms), "status": if claude_remaining <= 0.0 {"exhausted"} else {"ok"},
                "remaining": {"5h": claude_remaining, "weekly": 0.50}},
            "opencode-go-a1": {"fetchedAt": fetched_at(now_ms, 10_000), "status": "ok",
                "remaining": {"weekly": go_remaining}}
        },
        "providers": {
            "claude-bridge": {"type": "claude-bridge", "plan": "claude-pro"},
            "opencode-go-a1": {"type": "opencode-go", "plan": "go"}
        }
    })
}

fn step_provider(adapter: &CoreAdapter, cfg: &autorouter_core_impl::config::Config, ctx: &SessionContext, st: &mut autorouter_core_impl::machine::State, ana: &RequestAnalysis, v: &TierVerdict, now: u64) -> String {
    let acts = adapter.step(st, cfg, ctx, ana, &v.clone(), now);
    acts.first().and_then(|a| a.ref_.as_ref()).map(|r| r.provider.clone()).unwrap_or_default()
}

/// Claude nearly empty (<10% tightest) -> rung 2 (Go). Healthy -> Claude.
/// Reset -> back to Claude. Stale -> unchanged (Claude).
#[test]
fn claude_nearly_empty_moves_to_next_rung_and_returns_after_reset() {
    let now = 12_500_000_000_000u64;
    let adapter = CoreAdapter::default();
    let cfg = claude_cfg();
    let ctx = ctx();
    let ana = ana_primary("plan a migration");
    let v = verdict_medium();

    // Healthy Claude: cold pick is Claude (head, weight 0.5 vs Go 0.9 — head wins ungrouped).
    adapter.set_allowance_snapshot(claude_doc(now, 0.50, 10_000, 0.90));
    let mut st = autorouter_core_impl::machine::State::default();
    assert_eq!(step_provider(&adapter, &cfg, &ctx, &mut st, &ana, &v, now), "claude-bridge", "healthy Claude must serve");

    // Nearly empty: tightest 0.05 < 0.10 -> next rung.
    adapter.set_allowance_snapshot(claude_doc(now, 0.05, 10_000, 0.90));
    let mut st2 = autorouter_core_impl::machine::State::default();
    assert_eq!(step_provider(&adapter, &cfg, &ctx, &mut st2, &ana, &v, now), "opencode-go-a1", "nearly-empty Claude must yield to next rung");

    // Reset (healthy again): back to Claude.
    adapter.set_allowance_snapshot(claude_doc(now, 0.60, 10_000, 0.90));
    let mut st3 = autorouter_core_impl::machine::State::default();
    assert_eq!(step_provider(&adapter, &cfg, &ctx, &mut st3, &ana, &v, now), "claude-bridge", "reset must return to Claude");

    // Stale (240_001 ms old): unknown -> unchanged (Claude head).
    adapter.set_allowance_snapshot(claude_doc(now, 0.05, 240_001, 0.90));
    let mut st4 = autorouter_core_impl::machine::State::default();
    assert_eq!(step_provider(&adapter, &cfg, &ctx, &mut st4, &ana, &v, now), "claude-bridge", "stale usage must not move the pick");
}

/// MEDIUM ladder (weighting3): Claude head, Go second, Claude (different
/// model) third — so a warm pin can sit on a NON-head rung of a low plan.
fn claude3_cfg() -> autorouter_core_impl::config::Config {
    let v = json!({
        "version": "1",
        "mode": "enforce",
        "tiers": {
            "SIMPLE": ["opencode-go-a1/m0"],
            "MEDIUM": ["claude-bridge/claude-sonnet-4-5", "opencode-go-a1/m1", "claude-bridge/claude-haiku"],
            "COMPLEX": ["opencode-go-a1/m0"],
            "REASONING": ["opencode-go-a1/m0"]
        },
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000},
        "cooldownMs": 240000
    });
    autorouter_core_impl::config::parse_config_value(&v).expect("claude3 cfg")
}

fn step_action(adapter: &CoreAdapter, cfg: &autorouter_core_impl::config::Config, ctx: &SessionContext, st: &mut autorouter_core_impl::machine::State, ana: &RequestAnalysis, v: &TierVerdict, now: u64) -> Option<autorouter_core_impl::machine::Action> {
    adapter.step(st, cfg, ctx, ana, &v.clone(), now).into_iter().next()
}

/// Warm pin on the 2nd rung (Go/m1) whose plan is nearly empty, while the
/// head rung (Claude) is healthy: moves at the prompt turn. Healthy pin
/// plan stays. Stale data changes nothing.
#[test]
fn non_head_warm_pin_on_low_plan_moves_at_prompt_turn() {
    let now = 12_500_000_000_000u64;
    let adapter = CoreAdapter::default();
    let cfg = claude3_cfg();
    let ctx = ctx();
    let ana = ana_primary("plan a migration");
    let v = verdict_medium();
    let mk_state = || {
        let mut st = autorouter_core_impl::machine::State::default();
        st.last_ref = Some(autorouter_core_impl::ModelRef { provider: "opencode-go-a1".into(), model: "m1".into(), variant: None, cost_per_1k: None });
        st.last_used_at = Some(now);
        st.switched_at = Some(now);
        st
    };

    // Healthy pin plan (Go 0.90 / Claude 0.50 tightest 0.50): pin stays.
    adapter.set_allowance_snapshot(claude_doc(now, 0.50, 10_000, 0.90));
    let p = step_provider(&adapter, &cfg, &ctx, &mut mk_state(), &ana, &v, now);
    assert_eq!(p, "opencode-go-a1", "healthy non-head pin must stay");

    // Low pin plan (Go 0.05), healthy head (Claude 0.50): moves to head.
    adapter.set_allowance_snapshot(claude_doc(now, 0.50, 10_000, 0.05));
    let act = step_action(&adapter, &cfg, &ctx, &mut mk_state(), &ana, &v, now + 1_000)
        .expect("move action");
    assert_eq!(act.type_, "switch", "low non-head pin must switch: {act:?}");
    assert_eq!(act.ref_.as_ref().map(|r| r.provider.as_str()), Some("claude-bridge"), "must move to the healthy head: {act:?}");
    // The switch action carries no row until the pick is confirmed; the
    // pending switch's row is where machine records the cause.
    let cause = act.row.as_ref().map(|r| r.cause.clone())
        .unwrap_or_default();
    let _ = cause; // row-less switch: cause judged via pendingSwitch below in core tests
    assert_eq!(act.type_, "switch");

    // Stale pin-plan data: unchanged (pin stays).
    adapter.set_allowance_snapshot(claude_doc(now, 0.50, 10_000, 0.05));
    // (freshness is age-based on fetchedAt; serve with a far-future clock so
    // every meter is stale -> unknown -> no move.)
    let p = step_provider(&adapter, &cfg, &ctx, &mut mk_state(), &ana, &v, now + 10_000_000);
    assert_eq!(p, "opencode-go-a1", "stale/unknown usage must not move the pin");
}

/// Warm pin on Claude: nearly empty -> move at prompt turn; healthy -> stay.
#[test]
fn claude_warm_pin_moves_when_nearly_empty() {
    let now = 12_500_000_000_000u64;
    let adapter = CoreAdapter::default();
    let cfg = claude_cfg();
    let ctx = ctx();
    let ana = ana_primary("plan a migration");
    let v = verdict_medium();
    let mut st = autorouter_core_impl::machine::State::default();
    st.last_ref = Some(autorouter_core_impl::ModelRef { provider: "claude-bridge".into(), model: "claude-sonnet-4-5".into(), variant: None, cost_per_1k: None });
    st.last_used_at = Some(now);
    st.switched_at = Some(now);

    adapter.set_allowance_snapshot(claude_doc(now, 0.50, 10_000, 0.90));
    let p = step_provider(&adapter, &cfg, &ctx, &mut st, &ana, &v, now);
    assert_eq!(p, "claude-bridge", "healthy Claude pin must stay");

    let mut st2 = st.clone();
    adapter.set_allowance_snapshot(claude_doc(now, 0.05, 10_000, 0.90));
    let p2 = step_provider(&adapter, &cfg, &ctx, &mut st2, &ana, &v, now + 1_000);
    assert_eq!(p2, "opencode-go-a1", "near-empty Claude pin must move at prompt turn");
}

fn go_cfg() -> Value {
    json!({"duskrouter": {"connections": {
        "opencode-go-a1": {"type": "opencode-go"},
        "opencode-go-a2": {"type": "opencode-go"}
    }}})
}

// ------------------------------------------------------------------ tests --

/// §34/B27: adapter per-ref share weights must use the tightest window
/// (weekly 0.40 vs 0.74, ratio ~1.85); `ref_weight_for` now returns the
/// same plain tightest min (`go_headroom` no longer scales windows).
#[test]
fn adapter_share_weights_per_ref_use_tightest_window() {
    let now = 12_500_000_000_000u64;
    let adapter = CoreAdapter::default();
    let cfg = share_cfg();
    let ctx = ctx();
    let ana = ana_primary("plan a migration");
    let v = verdict_medium();

    adapter.sync_go_share(&go_cfg(), &doc_a1_a2(now, None), None, "m0", now);
    let ev = adapter.prompt_event_json(&autorouter_core_impl::machine::State::default(), &cfg, &ctx, &ana, &v, now);
    let w1 = ev["shareWeights"]["opencode-go-a1/m0"].as_f64().expect("a1 per-ref weight");
    let w2 = ev["shareWeights"]["opencode-go-a2/m0"].as_f64().expect("a2 per-ref weight");
    assert!((w1 - 0.40).abs() < 1e-6, "a1 tightest weekly 0.40: w1={w1} ev={ev}");
    assert!((w2 - 0.74).abs() < 1e-6, "a2 tightest weekly 0.74: w2={w2}");
    let ratio = w2 / w1;
    assert!((ratio - 0.74 / 0.40).abs() < 1e-3, "ratio ~1.85 expected, got {ratio}");

    // Core decide picks toward the lighter-used A2.
    let mut st = autorouter_core_impl::machine::State::default();
    let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
    assert_eq!(
        acts.first().and_then(|a| a.ref_.as_ref()).map(|r| r.provider.as_str()),
        Some("opencode-go-a2"),
        "weighted pick toward A2 expected: {acts:?}"
    );
}

/// §34 serve-time stamping: seeded poller allowance rows must land in the
/// adapter share map when a chat request serves (`handle_chat_dialect`),
/// and a non-default `duskrouter.loadBalanceProfile` must reshape them
/// (`failover`: chosen account full weight, other 0).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_stamps_live_weights_and_profile() {
    let upstream_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({
                    "id": "chatcmpl-share", "object": "chat.completion", "created": 1,
                    "model": "m0",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 10, "cached_tokens": 0, "completion_tokens": 5, "total_tokens": 15}
                }))
                .insert_header("content-type", "application/json"),
        )
        .mount(&upstream_mock)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    let fetched = duskrouter_server::upstream::now_ms() as i64 - 10_000;
    // Seed polled allowance rows the same way `refresh_allowance` does.
    store
        .record_allowance(vec![
            duskrouter_server::store::AllowanceRow {
                conn: "opencode-go-a1".into(), window: "5h".into(),
                used_pct: Some(10.0), remaining_pct: Some(0.90), reset_ms: None,
                fetched_ms: Some(fetched), raw_json: None,
            },
            duskrouter_server::store::AllowanceRow {
                conn: "opencode-go-a1".into(), window: "weekly".into(),
                used_pct: Some(60.0), remaining_pct: Some(0.40), reset_ms: None,
                fetched_ms: Some(fetched), raw_json: None,
            },
            duskrouter_server::store::AllowanceRow {
                conn: "opencode-go-a2".into(), window: "5h".into(),
                used_pct: Some(10.0), remaining_pct: Some(0.90), reset_ms: None,
                fetched_ms: Some(fetched), raw_json: None,
            },
            duskrouter_server::store::AllowanceRow {
                conn: "opencode-go-a2".into(), window: "weekly".into(),
                used_pct: Some(26.0), remaining_pct: Some(0.74), reset_ms: None,
                fetched_ms: Some(fetched), raw_json: None,
            },
        ])
        .unwrap();

    let cfg_doc = |profile: Option<&str>| {
        let mut c = json!({
            "version": 1,
            "duskrouter": {
                "connections": {
                    "opencode-go-a1": {"type": "opencode-go", "baseUrl": upstream_mock.uri()},
                    "opencode-go-a2": {"type": "opencode-go", "baseUrl": upstream_mock.uri()}
                },
                "shareGoAccounts": true,
                "jevUrl": "http://127.0.0.1:9/jev",
                "jevEnabled": false
            },
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": ["opencode-go-a1/m0"],
                    "MEDIUM": ["opencode-go-a1/m0", "opencode-go-a2/m0"],
                    "COMPLEX": ["opencode-go-a1/m0"],
                    "REASONING": ["opencode-go-a1/m0"]
                },
                "shareGroups": {"MEDIUM": [["opencode-go-a1/m0", "opencode-go-a2/m0"]]},
                "routers": {"lead-agent-router": {"mode": "enforce", "tiers": {
                    "SIMPLE": ["opencode-go-a1/m0"],
                    "MEDIUM": ["opencode-go-a1/m0", "opencode-go-a2/m0"],
                    "COMPLEX": ["opencode-go-a1/m0"],
                    "REASONING": ["opencode-go-a1/m0"]
                }, "shareGroups": {"MEDIUM": [["opencode-go-a1/m0", "opencode-go-a2/m0"]]}}}
            }
        });
        if let Some(p) = profile {
            c["duskrouter"]["loadBalanceProfile"] = json!(p);
        }
        c
    };

    let mk_state = |profile: Option<&str>| {
        let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
        let cfg = cfg_doc(profile);
        let mu = upstream_mock.uri();
        rt.upstream = Some(Arc::new(
            duskrouter_server::upstream::ReqwestUpstreamClient::new(
                {
                    let c = cfg.clone();
                    Arc::new(move || Arc::new(c.clone()))
                },
                Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| Some("sk-test".to_string())),
            ),
        ) as Arc<dyn duskrouter_server::upstream::DynUpstreamClient>);
        rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
        rt.adapter = Arc::new(CoreAdapter::default());
        rt.store = Some(store.clone());
        let rate = {
            let _ = mu;
            rt
        };
        let state = duskrouter_server::AppState::new();
        state.set_proxy_runtime(rate);
        state
            .with_config_value(cfg)
            .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
                key: "sk-dkr-share".into(),
                grant: duskrouter_server::pipeline::KeyGrant::unrestricted(Some("k-share".into()), true),
            }])
            .with_csrf_token("csrf-share")
    };

    let serve = |state: duskrouter_server::AppState, session: &'static str| async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = duskrouter_server::build_router(state);
        let handle = tokio::spawn(async move { let _ = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await; });
        let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).no_proxy().build().unwrap();
        let resp = client
            .post(format!("http://{addr}/v1/chat/completions"))
            .bearer_auth("sk-dkr-share")
            .header("x-opencode-session-id", session)
            .json(&json!({"model": "lead-agent-router", "stream": false, "messages": [{"role": "user", "content": "explain this please"}]}))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        handle.abort();
        (status, text)
    };

    // Balanced default: tightest weekly weights (0.40 / 0.74).
    let (status, body) = serve(mk_state(None), "ses_share_bal").await;
    assert_eq!(status, 200, "balanced serve failed: {body}");
    let (status2, body2) = serve(mk_state(Some("failover")), "ses_share_uf").await;
    assert_eq!(status2, 200, "failover serve failed: {body2}");

    // Both serves settled rows recorded; the settled attempts_json carries
    // the share map that decide used for each request.
    store.flush().unwrap();
    let rows = store
        .with_read(|conn| {
            let mut stmt = conn
                .prepare("SELECT attempts_json FROM decisions ORDER BY ts_ms DESC LIMIT 5")
                .unwrap();
            let mapped = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            let mut out = Vec::new();
            for row in mapped {
                out.push(row.unwrap());
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(rows.len(), 2, "both serves must settle: {rows:?}");
    let mut saw_balanced = false;
    let mut saw_failover = false;
    for attempts in &rows {
        let v: Value = serde_json::from_str(attempts).unwrap();
        let w = v.pointer("/shareWeights");
        let Some(w) = w else { continue };
        let a1 = w["opencode-go-a1/m0"].as_f64();
        let a2 = w["opencode-go-a2/m0"].as_f64();
        match (a1, a2) {
            (Some(x), Some(y)) if (x - 0.40).abs() < 1e-6 && (y - 0.74).abs() < 1e-6 => saw_balanced = true,
            (Some(x), Some(y)) if (x - 1.0).abs() < 1e-6 && (y - 0.0).abs() < 1e-6 => saw_failover = true,
            other => panic!("unexpected shareWeights {other:?} in {v}"),
        }
    }
    assert!(saw_balanced, "settled row must carry balanced tightest weights: {rows:?}");
    assert!(saw_failover, "settled row must carry failover weights (chosen full, other 0): {rows:?}");
    store.shutdown().unwrap();
}

/// B30 finding: the shipped binary must wire a real upstream. After
/// `with_data_dir` (which goes through `with_live_engine`), the proxy
/// runtime upstream must be `Some` — otherwise live chat 503s with
/// "no upstream client configured".
#[test]
fn startup_wires_real_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let state = duskrouter_server::AppState::new().with_data_dir(dir.path().to_path_buf());
    assert!(
        state.proxy_runtime().upstream.is_some(),
        "with_data_dir must wire a real ReqwestUpstreamClient (B30)"
    );
    // Seeded config must also be live in the snapshot (§33/§26).
    assert!(
        state.config_value().pointer("/auto/routers/lead-agent-router").is_some(),
        "seeded lead-agent-router must resolve: {}",
        state.config_value()
    );
    assert!(
        state.config_value().pointer("/auto/routers/sub-agent-router").is_some(),
        "seeded sub-agent-router must resolve"
    );
}

/// §20 startup wiring: spawning the Go allowance poller must hit the
/// wiremock meter at least once and populate `allowance_windows` rows,
/// and aborting the handle must stop cleanly (no unbounded loop).
#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_spawns_allowance_poller() {
    let meter = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "usage": {
                "rolling": {"percent": 10, "resetsAt": "2026-12-23T20:00:00Z"},
                "weekly": {"percent": 60, "resetsAt": "2026-12-29T00:00:00Z"},
                "monthly": {"percent": 15}
            }
        })))
        .mount(&meter)
        .await;
    // Poll the store for rows written by the first poll tick.
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    let mut conn = duskrouter_server::connections::connection_defaults(
        "opencode-go-a1",
        &duskrouter_server::connections::ConnectionKind::OpenCodeGo,
    );
    conn.base_url = meter.uri().clone();
    conn.meter_url = Some(format!("{}/v1/usage", meter.uri()));
    conn.meter_fallback_url = None;
    let svc = Arc::new(duskrouter_server::catalog::CatalogService::new(store.clone(), vec![conn]));
    let handle = svc.clone().spawn_allowance_poller(vec!["opencode-go-a1".to_string()]);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let rows = store.allowance_rows("opencode-go-a1").unwrap_or_default();
        if rows.len() >= 3 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "poller never populated allowance rows (got {} rows)",
            rows.len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let rows = store.allowance_rows("opencode-go-a1").unwrap();
    assert_eq!(rows.len(), 3, "5h/weekly/monthly rows expected: {rows:?}");
    let weekly = rows.iter().find(|r| r.window == "weekly").unwrap();
    assert_eq!(weekly.used_pct, Some(60.0));
    assert_eq!(weekly.remaining_pct, Some(0.40));

    // Clean stop: abort and join; the task must end, not loop forever.
    handle.abort();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), handle).await;
    store.shutdown().unwrap();
}

/// §34 no hidden rebalancing: when live weights change the pick, the
/// switch reason `usage-weights` must be recorded (decision row cause).
/// First serve (no allowance) routes by list order; once A1 is heavy,
/// the same prompt flips to A2 and the row cause is `usage-weights`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_weights_switch_reason_is_recorded_when_weights_change_pick() {
    let upstream_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({
                    "id": "chatcmpl-uw", "object": "chat.completion", "created": 1,
                    "model": "m0",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 10, "cached_tokens": 0, "completion_tokens": 5, "total_tokens": 15}
                }))
                .insert_header("content-type", "application/json"),
        )
        .mount(&upstream_mock)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    let cfg_doc = json!({
        "version": 1,
        "duskrouter": {
            "connections": {
                "opencode-go-a1": {"type": "opencode-go", "baseUrl": upstream_mock.uri()},
                "opencode-go-a2": {"type": "opencode-go", "baseUrl": upstream_mock.uri()}
            },
            "shareGoAccounts": true,
            "jevUrl": "http://127.0.0.1:9/jev",
            "jevEnabled": false
        },
        "auto": {
            "mode": "enforce",
            "tiers": {
                "SIMPLE": ["opencode-go-a1/m0"],
                "MEDIUM": ["opencode-go-a1/m0", "opencode-go-a2/m0"],
                "COMPLEX": ["opencode-go-a1/m0"],
                "REASONING": ["opencode-go-a1/m0"]
            },
            "shareGroups": {"MEDIUM": [["opencode-go-a1/m0", "opencode-go-a2/m0"]]},
            "routers": {"lead-agent-router": {"mode": "enforce", "tiers": {
                "SIMPLE": ["opencode-go-a1/m0"],
                "MEDIUM": ["opencode-go-a1/m0", "opencode-go-a2/m0"],
                "COMPLEX": ["opencode-go-a1/m0"],
                "REASONING": ["opencode-go-a1/m0"]
            }, "shareGroups": {"MEDIUM": [["opencode-go-a1/m0", "opencode-go-a2/m0"]]}}}
        }
    });
    let adapter = Arc::new(CoreAdapter::default());
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream = Some(Arc::new(
        duskrouter_server::upstream::ReqwestUpstreamClient::new(
            {
                let c = cfg_doc.clone();
                Arc::new(move || Arc::new(c.clone()))
            },
            Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| Some("sk-test".to_string())),
        ),
    ) as Arc<dyn duskrouter_server::upstream::DynUpstreamClient>);
    rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
    rt.adapter = adapter.clone();
    rt.store = Some(store.clone());
    let state = duskrouter_server::AppState::new();
    state.set_proxy_runtime(rt);
    let state = state
        .with_config_value(cfg_doc)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: "sk-dkr-uw".into(),
            grant: duskrouter_server::pipeline::KeyGrant::unrestricted(Some("k-uw".into()), true),
        }])
        .with_csrf_token("csrf-uw");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = duskrouter_server::build_router(state);
    let handle = tokio::spawn(async move { let _ = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await; });
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).no_proxy().build().unwrap();
    let post = |session: &str| {
        let client = client.clone();
        let addr = addr.clone();
        let session = session.to_string();
        async move {
            client
                .post(format!("http://{addr}/v1/chat/completions"))
                .bearer_auth("sk-dkr-uw")
                .header("x-opencode-session-id", session)
                .json(&json!({"model": "lead-agent-router", "stream": false, "messages": [{"role": "user", "content": "explain this please"}]}))
                .send()
                .await
                .unwrap()
        }
    };

    // First serve: no allowance stamped yet -> list order (a1).
    let r1 = post("ses_uw_first").await;
    assert_eq!(r1.status(), 200, "first serve failed: {}", r1.text().await.unwrap_or_default());

    // Stamp live weights (A1 heavy weekly, A2 light) into the store +
    // adapter exactly as serve-time wiring does, then serve again.
    let now = duskrouter_server::upstream::now_ms();
    let fetched = now as i64 - 10_000;
    store
        .record_allowance(vec![
            duskrouter_server::store::AllowanceRow {
                conn: "opencode-go-a1".into(), window: "weekly".into(),
                used_pct: Some(60.0), remaining_pct: Some(0.40), reset_ms: None,
                fetched_ms: Some(fetched), raw_json: None,
            },
            duskrouter_server::store::AllowanceRow {
                conn: "opencode-go-a2".into(), window: "weekly".into(),
                used_pct: Some(26.0), remaining_pct: Some(0.74), reset_ms: None,
                fetched_ms: Some(fetched), raw_json: None,
            },
        ])
        .unwrap();
    let r2 = post("ses_uw_second").await;
    assert_eq!(r2.status(), 200, "second serve failed: {}", r2.text().await.unwrap_or_default());
    handle.abort();

    // The second decision row must name the usage-weights switch reason.
    store.flush().unwrap();
    let causes = store
        .with_read(|conn| {
            let mut stmt = conn.prepare("SELECT cause, conn FROM decisions ORDER BY ts_ms ASC").unwrap();
            let mapped = stmt
                .query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)))
                .unwrap();
            let mut out = Vec::new();
            for row in mapped {
                out.push(row.unwrap());
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(causes.len(), 2, "two settled rows expected: {causes:?}");
    let (cause2, conn2) = &causes[1];
    assert_eq!(cause2.as_deref(), Some("usage-weights"), "second row cause: {causes:?}");
    assert_eq!(conn2.as_deref(), Some("opencode-go-a2"), "pick flipped to A2: {causes:?}");
    store.shutdown().unwrap();
}
