//! Production-shaped cost-first reproduction: adapter built the way
//! `lib.rs` builds it (catalog + ranking store only, NO
//! `set_price_book`), stamped with the plan/meter shapes the reviewer
//! harness (`rr2`) used. Prints `shareCosts`/`shareWeights` for every
//! pick. Guards: same-model cheapest planned serves day one (no
//! meters), with fresh meters, and stale meters; below the spill
//! threshold the next cheapest serves; plan-less/unknown keeps the
//! old binary's behaviour (deficit round-robin, no invented cost).

use std::sync::Arc;

use duskrouter_server::adapter::{CoreAdapter, Purpose, RequestAnalysis};
use duskrouter_server::catalog::CatalogService;
use duskrouter_server::jev::{JevSource, Tier, TierContext, TierVerdict};
use duskrouter_server::pipeline::SessionContext;
use duskrouter_server::store::Store;
use serde_json::json;

const NOW: u64 = 1_800_000_000_000;
const NOW_I: i64 = NOW as i64;

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn ctx() -> SessionContext {
    let mut c = SessionContext::default();
    c.session_id = Some("s1".to_string());
    c.router_key = "auto".to_string();
    c
}

fn ana() -> RequestAnalysis {
    RequestAnalysis {
        purpose: Purpose::Primary,
        tier_ctx: TierContext::default(),
        evidence: String::new(),
        estimated_input_tokens: 12_000,
        tools: None,
        stream: false,
        max_tokens: None,
        checkpoint_hash: None,
        new_tool_results: vec![],
        force_fresh: false,
        tool_fail_count: 0,
        tool_fail_expected_count: 0,
        last_test_outcome: String::new(),
        ask_image_tokens: 0,
        task_type: String::new(),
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

fn cfg_groups() -> autorouter_core_impl::config::Config {
    autorouter_core_impl::config::parse_config_value(&json!({
        "version": "1",
        "mode": "enforce",
        "tiers": {
            "SIMPLE": ["opencode-go-a1/m0"],
            "MEDIUM": ["pa/m0", "pb/m0"],
            "COMPLEX": ["opencode-go-a1/m0"],
            "REASONING": ["opencode-go-a1/m0"]
        },
        "shareGroups": {"MEDIUM": [["pa/m0", "pb/m0"]]},
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000},
        "cooldownMs": 240000
    }))
    .expect("cfg")
}

/// Production-shaped adapter: catalog + ranking store only.
fn production_adapter(dir: &tempfile::TempDir) -> (Arc<Store>, Arc<CatalogService>, CoreAdapter) {
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let svc = Arc::new(CatalogService::new(store.clone(), Vec::new()));
    // Same payload shapes rr2 used: same list rates ($0.30/$1.20 per
    // 1M); only the plan caps differ.
    {
        let arc = svc.price_book();
        let mut book = arc.lock().unwrap_or_else(|p| p.into_inner());
        book.load_go_with_conn(
            "pb",
            &json!({"data": [{"id": "m0",
                "cost": {"text": {"input": {"price": 0.3}, "output": {"price": 1.2}}},
                "go": {"monthly_usage": {"go": 15.0, "go-teams": 20.0}}}]}).to_string(),
        )
        .unwrap();
        book.load_per_token_map(
            r#"{"pa/m0":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012}}"#,
        )
        .unwrap();
    }
    let adapter = CoreAdapter::default();
    adapter.set_catalog(svc.clone());
    adapter.set_ranking_store(store.clone());
    (store, svc, adapter)
}

fn pick_and_print(adapter: &CoreAdapter, cfg: &autorouter_core_impl::config::Config) -> String {
    let st = autorouter_core_impl::machine::State::default();
    let ev = adapter.prompt_event_json(&st, cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    println!(
        "shareCosts={} shareWeights={}",
        ev["shareCosts"], ev["shareWeights"]
    );
    let mut st2 = autorouter_core_impl::machine::State::default();
    let acts = adapter.step(&mut st2, cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    let got = acts
        .iter()
        .find(|a| a.type_ == "serve" || a.ref_.is_some())
        .and_then(|a| a.ref_.clone())
        .map(|r| r.provider)
        .unwrap_or_default();
    println!("pick={got} acts={acts:?}");
    got
}

#[test]
fn day_one_dear_first_ladder_seeded_weights_serve_cheapest() {
    // D1 guard: ladder heads the DEAR provider; day-one pick must
    // still be the cheap planned one, driven by seeded plan weights
    // (shareWeights non-empty, pa > pb) through the catalog book
    // (no set_price_book anywhere in this harness).
    let dir = tempfile::TempDir::new().unwrap();
    let (_store, _svc, adapter) = production_adapter(&dir);
    adapter.set_allowance_snapshot(json!({
        "providers": {
            "pa": {"type": "open-design", "plan": "od-go"},
            "pb": {"type": "opencode-go", "plan": "go"}
        },
        "usage": {}
    }));
    let cfg_dear_first = autorouter_core_impl::config::parse_config_value(&json!({
        "version": "1",
        "mode": "enforce",
        "tiers": {
            "SIMPLE": ["opencode-go-a1/m0"],
            "MEDIUM": ["pb/m0", "pa/m0"],
            "COMPLEX": ["opencode-go-a1/m0"],
            "REASONING": ["opencode-go-a1/m0"]
        },
        "shareGroups": {"MEDIUM": [["pb/m0", "pa/m0"]]},
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000},
        "cooldownMs": 240000
    }))
    .expect("cfg");
    let st = autorouter_core_impl::machine::State::default();
    let ev = adapter.prompt_event_json(&st, &cfg_dear_first, &ctx(), &ana(), &verdict_medium(), NOW);
    println!(
        "shareCosts={} shareWeights={}",
        ev["shareCosts"], ev["shareWeights"]
    );
    let wa = ev["shareWeights"]["pa/m0"].as_f64().expect("pa seeded day-one");
    let wb = ev["shareWeights"]["pb/m0"].as_f64().expect("pb seeded day-one");
    assert!(wa > wb, "seeded weights must favor cheap plan: pa {wa} pb {wb}");
    let got = pick_and_print(&adapter, &cfg_dear_first);
    assert_eq!(got, "pa", "cheapest planned must serve day one even dear-first");
}

#[test]
fn day_one_no_meters_cheapest_planned_serves() {
    let dir = tempfile::TempDir::new().unwrap();
    let (_store, _svc, adapter) = production_adapter(&dir);
    // Day one: plans stamped, usage empty (no meters yet).
    adapter.set_allowance_snapshot(json!({
        "providers": {
            "pa": {"type": "open-design", "plan": "od-go"},
            "pb": {"type": "opencode-go", "plan": "go"}
        },
        "usage": {}
    }));
    let cfg = cfg_groups();
    let got = pick_and_print(&adapter, &cfg);
    assert_eq!(got, "pa", "cheapest planned must serve on day one");
}

#[test]
fn fresh_meters_both_90_cheapest_planned_serves() {
    let dir = tempfile::TempDir::new().unwrap();
    let (_store, _svc, adapter) = production_adapter(&dir);
    let fetched = iso_ms(NOW_I - 10_000);
    adapter.set_allowance_snapshot(json!({
        "providers": {
            "pa": {"type": "open-design", "plan": "od-go"},
            "pb": {"type": "opencode-go", "plan": "go"}
        },
        "usage": {
            "pa": {"fetchedAt": fetched, "status": "ok", "remaining": {"monthly": 0.90}, "windows": {"monthly": {"remaining": 0.90, "resetsAtMs": NOW_I + 30 * 86_400_000i64, "resetsAt": iso_ms(NOW_I + 30 * 86_400_000)}}},
            "pb": {"fetchedAt": fetched, "status": "ok", "remaining": {"monthly": 0.90}, "windows": {"monthly": {"remaining": 0.90, "resetsAtMs": NOW_I + 30 * 86_400_000i64, "resetsAt": iso_ms(NOW_I + 30 * 86_400_000)}}}
        }
    }));
    let cfg = cfg_groups();
    let got = pick_and_print(&adapter, &cfg);
    assert_eq!(got, "pa", "cheapest planned must serve with fresh meters");
}

#[test]
fn stale_meters_cheapest_planned_serves() {
    let dir = tempfile::TempDir::new().unwrap();
    let (_store, _svc, adapter) = production_adapter(&dir);
    // fetchedAt 10 min ago (> 240 s fresh window): stale.
    let fetched = iso_ms(NOW_I - 600_000);
    adapter.set_allowance_snapshot(json!({
        "providers": {
            "pa": {"type": "open-design", "plan": "od-go"},
            "pb": {"type": "opencode-go", "plan": "go"}
        },
        "usage": {
            "pa": {"fetchedAt": fetched, "status": "ok", "remaining": {"monthly": 0.90}},
            "pb": {"fetchedAt": fetched, "status": "ok", "remaining": {"monthly": 0.90}}
        }
    }));
    let cfg = cfg_groups();
    let got = pick_and_print(&adapter, &cfg);
    assert_eq!(got, "pa", "cheapest planned must serve with stale meters");
}

#[test]
fn cheapest_below_spill_threshold_next_cheapest_serves() {
    let dir = tempfile::TempDir::new().unwrap();
    let (_store, _svc, adapter) = production_adapter(&dir);
    let fetched = iso_ms(NOW_I - 10_000);
    adapter.set_allowance_snapshot(json!({
        "providers": {
            "pa": {"type": "open-design", "plan": "od-go"},
            "pb": {"type": "opencode-go", "plan": "go"}
        },
        "usage": {
            "pa": {"fetchedAt": fetched, "status": "ok", "remaining": {"monthly": 0.10}},
            "pb": {"fetchedAt": fetched, "status": "ok", "remaining": {"monthly": 0.90}}
        }
    }));
    let cfg = cfg_groups();
    let got = pick_and_print(&adapter, &cfg);
    assert_eq!(got, "pb", "below spill threshold must spill to next cheapest");
}

#[test]
fn plan_less_go_keeps_old_behaviour_no_invented_cost() {
    let dir = tempfile::TempDir::new().unwrap();
    let (_store, _svc, adapter) = production_adapter(&dir);
    // pa has a plan; pb is plan-less Go (unknown plan, old behaviour).
    let fetched = iso_ms(NOW_I - 10_000);
    adapter.set_allowance_snapshot(json!({
        "providers": {
            "pa": {"type": "open-design", "plan": "od-go"},
            "pb": {"type": "opencode-go"}
        },
        "usage": {
            "pa": {"fetchedAt": fetched, "status": "ok", "remaining": {"monthly": 0.90}},
            "pb": {"fetchedAt": fetched, "status": "ok", "remaining": {"monthly": 0.90}}
        }
    }));
    let cfg = cfg_groups();
    let st = autorouter_core_impl::machine::State::default();
    let ev = adapter.prompt_event_json(&st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    println!(
        "shareCosts={} shareWeights={}",
        ev["shareCosts"], ev["shareWeights"]
    );
    assert!(ev["shareCosts"].get("pb/m0").is_none(), "plan-less must stay unknown: {ev}");
}
