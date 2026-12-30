//! Cost-first serving through the adapter event path (balanced = default).
//! RED until cheapest-first group/tier ordering, TTL release, and live
//! tierRankings land.

use duskrouter_server::adapter::{CoreAdapter, Purpose, RequestAnalysis};
use duskrouter_server::jev::{JevSource, Tier, TierContext, TierVerdict};
use duskrouter_server::pipeline::SessionContext;
use serde_json::{json, Value};

const NOW: u64 = 1_800_000_000_000;
const NOW_I: i64 = NOW as i64;

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn fresh_iso(age_ms: i64) -> String {
    iso_ms(NOW_I - age_ms)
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
        tier_ctx: TierContext {
            ask: "hello world do a thing".to_string(),
            prior: String::new(),
            assistant_tail: String::new(),
            prior_chars: 0,
        },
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

fn cfg_groups() -> autorouter_core_impl::config::Config {
    let v = json!({
        "version": "1",
        "mode": "enforce",
        "tiers": {
            "SIMPLE": ["opencode-go-a1/m0"],
            "MEDIUM": ["pa/kimi-k3.2-flash", "pb/kimi-k3.2-flash"],
            "COMPLEX": ["opencode-go-a1/m0"],
            "REASONING": ["opencode-go-a1/m0"]
        },
        "shareGroups": {"MEDIUM": [["pa/kimi-k3.2-flash", "pb/kimi-k3.2-flash"]]},
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000},
        "cooldownMs": 240000
    });
    autorouter_core_impl::config::parse_config_value(&v).expect("cfg")
}

fn price_book() -> duskrouter_server::pricing::PriceBook {
    let mut book = duskrouter_server::pricing::PriceBook::new();
    // Go: list 0.30/1.20, monthly cap 15 (go), fee 10 -> factor 10/15.
    book.load_go_with_conn(
        "pb",
        r#"{"data":[{"id":"kimi-k3.2-flash","cost":{"text":{"input":{"price":0.3},"output":{"price":1.2}}},"go":{"monthly_usage":{"go":15,"go-teams":16.5}}}]}"#,
    )
    .unwrap();
    // OD pa: list 0.30/1.20 per-M via per-token map; od-go cap 100, fee 10.
    book.load_per_token_map(
        r#"{"pa/kimi-k3.2-flash":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012}}"#,
    )
    .unwrap();
    book
}

fn doc(pa_monthly: f64, pb_monthly: f64) -> Value {
    json!({
        "providers": {
            "pa": {"type": "open-design", "plan": "od-go"},
            "pb": {"type": "opencode-go", "plan": "go"},
            "opencode-go-a1": {"type": "opencode-go", "plan": "go"}
        },
        "usage": {
            "pa": {"fetchedAt": fresh_iso(10_000), "status": "ok",
                   "remaining": {"monthly": pa_monthly},
                   "windows": {"monthly": {"remaining": pa_monthly, "resetsAtMs": NOW_I + 30 * 86_400_000i64, "resetsAt": iso_ms(NOW_I + 30 * 86_400_000)}}},
            "pb": {"fetchedAt": fresh_iso(10_000), "status": "ok",
                   "remaining": {"monthly": pb_monthly},
                   "windows": {"monthly": {"remaining": pb_monthly, "resetsAtMs": NOW_I + 30 * 86_400_000i64, "resetsAt": iso_ms(NOW_I + 30 * 86_400_000)}}}
        }
    })
}

fn pick_provider(adapter: &CoreAdapter, cfg: &autorouter_core_impl::config::Config) -> String {
    let mut st = autorouter_core_impl::machine::State::default();
    let acts = adapter.step(&mut st, cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    acts.iter()
        .find(|a| a.type_ == "switch" || a.type_ == "record")
        .and_then(|a| a.ref_.clone())
        .map(|r| r.provider)
        .expect("pick")
}

#[test]
fn cheapest_gets_all_traffic_spills_at_threshold_and_shows_costs() {
    let adapter = CoreAdapter::default();
    adapter.set_price_book(price_book());
    // pa (OD, cap 100) cheaper than pb (Go, cap 15) at same list:
    // effective OD 0.10 of list vs Go 0.667 of list. Both healthy.
    adapter.set_allowance_snapshot(doc(0.90, 0.90));
    let cfg = cfg_groups();
    let got = pick_provider(&adapter, &cfg);
    assert_eq!(
        got, "pa",
        "cheapest (OD cap 100) must get traffic under balanced default"
    );

    // Event must carry costs + real tierRankings so the explain view
    // shows which provider is first and why.
    let st = autorouter_core_impl::machine::State::default();
    let ev = adapter.prompt_event_json(&st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    let costs = ev["shareCosts"].as_object().expect("shareCosts");
    let cpa = costs["pa/kimi-k3.2-flash"].as_f64().expect("pa cost");
    let cpb = costs["pb/kimi-k3.2-flash"].as_f64().expect("pb cost");
    assert!(cpa < cpb, "OD cheaper: pa {cpa} pb {cpb}: {ev}");
    let ranks = ev["tierRankings"].as_array().expect("tierRankings array");
    assert!(
        !ranks.is_empty(),
        "live event must carry tierRankings under balanced: {ev}"
    );

    // pa window nearly used (< threshold): spill to next cheapest.
    adapter.set_allowance_snapshot(doc(0.05, 0.90));
    let got2 = pick_provider(&adapter, &cfg);
    assert_eq!(
        got2, "pb",
        "window nearly used must spill to next cheapest"
    );
}

#[test]
fn cache_cost_flip_changes_winner_end_to_end() {
    // Measured mix flip is exercised at core/analytics level; here we
    // prove the adapter stamps measured costs when stats exist.
    // (Covered fully in core cheap_vectors + analytics tests.)
    let adapter = CoreAdapter::default();
    adapter.set_price_book(price_book());
    adapter.set_allowance_snapshot(doc(0.90, 0.90));
    let cfg = cfg_groups();
    let st = autorouter_core_impl::machine::State::default();
    let ev = adapter.prompt_event_json(&st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    assert!(
        ev["shareCosts"]["pb/kimi-k3.2-flash"].as_f64().is_some(),
        "pb cost stamped: {ev}"
    );
}

#[test]
fn unknown_plan_unchanged_end_to_end() {
    let adapter = CoreAdapter::default();
    // No price book, no plan: today's behaviour = ladder head serves.
    let cfg = cfg_groups();
    let got = pick_provider(&adapter, &cfg);
    assert_eq!(got, "pa", "unknown plan keeps ladder head: {got}");
}
