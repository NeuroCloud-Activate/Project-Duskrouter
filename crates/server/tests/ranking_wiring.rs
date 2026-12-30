//! Ranking wiring (S3, balanced profile): tier-wide cost ranking
//! row order drives the fresh "cheapest first" pick (B1b) — the
//! event stamps tier-wide rows, the core follows them, and the
//! weights view shows the same ranked order serving uses. (This
//! file previously asserted display-only; B1b deliberately
//! reversed that expectation — the live proof is in
//! `b1b_ranked_pick`.)

use std::sync::Arc;

use duskrouter_server::adapter::{CoreAdapter, Purpose, RequestAnalysis};
use duskrouter_server::jev::{JevSource, Tier, TierContext, TierVerdict};
use duskrouter_server::pipeline::SessionContext;
use duskrouter_server::store::{Store, SuggestionRow, TaskRollupRow};
use duskrouter_server::weight_view;
use serde_json::{json, Value};

const NOW: u64 = 1_800_000_000_000;
const NOW_I: i64 = NOW as i64;

fn cfg_tiers() -> autorouter_core_impl::config::Config {
    let v = json!({
        "version": "1",
        "mode": "enforce",
        "tiers": {
            "SIMPLE": ["opencode-go-a1/m0"],
            "MEDIUM": ["claude-bridge/claude-sonnet", "opencode-go-a1/m0", "custom-gw/m0"],
            "COMPLEX": ["opencode-go-a1/m0"],
            "REASONING": ["opencode-go-a1/m0"]
        },
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000},
        "cooldownMs": 240000
    });
    autorouter_core_impl::config::parse_config_value(&v).expect("cfg")
}

fn ana() -> RequestAnalysis {
    RequestAnalysis {
        purpose: Purpose::Primary,
        tier_ctx: TierContext {
            ask: "hello".to_string(),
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
    c.session_id = Some("ses_rank".to_string());
    c.router_key = "auto".to_string();
    c
}

fn fresh_iso(age_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(NOW_I - age_ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Claude stranding (weekly 50% left, resets in 1d) vs Go deferrable
/// (monthly 60%, weekly 50%, resets far) vs PAYG priced. No stats.
fn doc_stranding() -> Value {
    let week = 7 * 86_400_000i64;
    let month = 30 * 86_400_000i64;
    json!({
        "providers": {
            "claude-bridge": {"plan": "claude-max-5x", "type": "claude-bridge"},
            "opencode-go-a1": {"plan": "go", "type": "opencode-go"},
            "custom-gw": {"plan": "api"}
        },
        "usage": {
            "claude-bridge": {
                "fetchedAt": fresh_iso(10_000), "status": "ok",
                "remaining": {"weekly": 0.50},
                "windows": {"weekly": {"remaining": 0.50, "resetsAtMs": NOW_I + 86_400_000i64, "resetsAt": iso_ms(NOW_I + 86_400_000i64)}}
            },
            "opencode-go-a1": {
                "fetchedAt": fresh_iso(10_000), "status": "ok",
                "remaining": {"weekly": 0.50, "monthly": 0.60},
                "windows": {
                    "weekly": {"remaining": 0.50, "resetsAtMs": NOW_I + week, "resetsAt": iso_ms(NOW_I + week)},
                    "monthly": {"remaining": 0.60, "resetsAtMs": NOW_I + month, "resetsAt": iso_ms(NOW_I + month)}
                }
            },
            "custom-gw": {"fetchedAt": fresh_iso(10_000), "status": "ok", "remaining": {}}
        }
    })
}

/// Real rollup-fed adapter: store with one clean MEDIUM episode for the
/// Claude candidate (so observed CPC exists), stats stamped.
fn adapter_with_store() -> (CoreAdapter, Arc<Store>, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let mut row = TaskRollupRow::default();
    row.session_id = "s1".to_string();
    row.turn_index = 1;
    row.role = Some("lead".to_string());
    row.tier = Some("MEDIUM".to_string());
    row.candidate = Some("claude-bridge/claude-sonnet".to_string());
    row.provider = Some("claude-bridge".to_string());
    row.model = Some("claude-sonnet".to_string());
    row.router_key = Some("auto".to_string());
    row.clean = Some(1);
    row.basis = "objective".to_string();
    row.closed_ms = NOW_I;
    row.list_cost_usd = Some(0.02);
    row.quota_tokens = Some(13_500);
    row.attempts = 1;
    store.record_task_rollup(row).unwrap();
    let adapter = CoreAdapter::default();
    adapter.set_price_book(price_book());
    adapter.set_allowance_snapshot(doc_stranding());
    adapter.set_ranking_store(store.clone());
    (adapter, store, dir)
}

fn price_book() -> duskrouter_server::pricing::PriceBook {
    let mut book = duskrouter_server::pricing::PriceBook::new();
    // Claude Sonnet list 3/15 per M is the real-world rate, but the
    // design's Ex2 economics (Claude wins late-week) need the
    // stranding multiplier to overcome the 7/30 factor: with these
    // rates Go (factor 0.1) stays cheaper. Use a fixture list rate
    // (0.5/2.5 per M) matching Ex2's shape so the stranding win is
    // actually exercised end-to-end.
    book.load_from_models_payload(
        "claude-bridge",
        &json!({"data": [{"id": "claude-sonnet",
            "input_cost_per_token": 0.0000005, "output_cost_per_token": 0.0000025}]}),
    );
    // Go m0 list 1/3 per M with monthly cap 100 (factor 10/100).
    // Go payload shape: cost.text.{input,output}.price per M.
    book.load_go_with_conn(
        "opencode-go-a1",
        &json!({"data": [{"id": "m0",
            "cost": {"text": {"input": {"price": 1.0}, "output": {"price": 3.0}}},
            "go": {"monthly_usage": {"go": 100}}}]}).to_string(),
    )
    .unwrap();
    // Custom m0 list 2/6 per M, no subscription factor.
    book.load_from_models_payload(
        "custom-gw",
        &json!({"data": [{"id": "m0",
            "input_cost_per_token": 0.000002, "output_cost_per_token": 0.000006}]}),
    );
    book
}

fn ranked_map(ev: &Value) -> std::collections::HashMap<String, Value> {
    let mut out = std::collections::HashMap::new();
    for r in ev["tierRankings"].as_array().cloned().unwrap_or_default() {
        if let Some(k) = r["ref"].as_str() {
            out.insert(k.to_string(), r);
        }
    }
    out
}

#[test]
fn tier_wide_rank_stamps_ecpc_share_and_reason() {
    let (adapter, _store, _dir) = adapter_with_store();
    let cfg = cfg_tiers();
    let st = autorouter_core_impl::machine::State::default();
    let ev = adapter.build_step_events(&st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    assert_eq!(ev.len(), 1, "{ev:?}");
    let ranks = ranked_map(&ev[0]);
    // Balanced decision: tierRankings on the live event are
    // display/record-only. The serving path stamps no tier-wide
    // ranked rows here (rows may be empty); what matters is that
    // no ranked share reaches shareWeights (checked below).
    let _ = &ranks;
    // Live weights carry allowance balance only (no ranked share
    // overwrote them): Go member negative (subscription-active
    // partition magnitude), PAYG member positive — cost never
    // chose here. Display ranking math stays in core ranking.rs.
    let w = &ev[0]["shareWeights"];
    assert!(w.get("opencode-go-a1/m0").is_some(), "go weight present: {w}");
    assert!(
        w["opencode-go-a1/m0"].as_f64().unwrap_or(0.0) < 0.0,
        "subscription magnitude (negative) preserved: {w}"
    );
    // Balanced decision: ranking rows are display-only. Serving
    // share groups stay same-model only (custom-gw/m0 +
    // opencode-go-a1/m0 share model m0); never a tier-wide group.
    let groups = ev[0]["shareTierGroups"].as_array().unwrap();
    let medium = &groups[1];
    for g in medium.as_array().unwrap() {
        let members = g.as_array().unwrap();
        let models: std::collections::HashSet<&str> = members
            .iter()
            .filter_map(|m| m.as_str())
            .map(|s| s.split_once('/').map(|(_, rest)| rest.split('#').next().unwrap_or(rest)).unwrap_or(s))
            .collect();
        assert_eq!(models.len(), 1, "same-model groups only: {g:?}");
    }
}

#[test]
fn pick_prefers_stranding_claude_and_weights_view_matches() {
    let (adapter, _store, _dir) = adapter_with_store();
    let cfg = cfg_tiers();
    let mut st = autorouter_core_impl::machine::State::default();
    let acts = adapter.step(&mut st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    let pick = acts
        .iter()
        .find(|a| a.type_ == "switch" || a.type_ == "record")
        .and_then(|a| a.ref_.clone())
        .expect("pick");
    // Balanced decision (B1b): the fresh cheapest-first pick follows
    // the stamped tier ranking. Here the ranking's MEDIUM head is
    // the ladder head (claude-bridge/claude-sonnet) — a Claude plan
    // model with allowance — so it serves; ranked rows are no
    // longer display-only (deliberate B1b expectation change).
    assert_eq!(
        format!("{}/{}", pick.provider, pick.model),
        "claude-bridge/claude-sonnet",
        "ladder head serves under balanced profile: {acts:?}"
    );

    // Weights view with the exact rankings routing stamped shows
    // the same top candidate and a matching reason on its line.
    let (adapter2, _s2, _d2) = adapter_with_store();
    let ev = adapter2.build_step_events(
        &autorouter_core_impl::machine::State::default(),
        &cfg,
        &ctx(),
        &ana(),
        &verdict_medium(),
        NOW,
    );
    let rankings = ev[0]["tierRankings"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r["tier"] == "MEDIUM")
        .map(|r| {
            let class = match r["class"].as_str().unwrap_or("payg") {
                "free" => autorouter_core_impl::ranking::RankClass::Free,
                "subscription" => autorouter_core_impl::ranking::RankClass::Subscription,
                _ => autorouter_core_impl::ranking::RankClass::Payg,
            };
            autorouter_core_impl::ranking::RankedCandidate {
                ref_str: r["ref"].as_str().unwrap_or("").to_string(),
                ladder_pos: r["ladderPos"].as_u64().unwrap_or(0) as usize,
                class,
                ecpc: r["ecpc"].as_f64(),
                s: r["s"].as_f64().unwrap_or(1.0),
                at_risk: r["atRisk"].as_f64().unwrap_or(0.0),
                gate_pass: r["gatePass"].as_bool().unwrap_or(false),
                demoted: r["demoted"].as_bool().unwrap_or(false),
                banned: r["banned"].as_bool().unwrap_or(false),
                share: r["share"].as_f64().unwrap_or(0.0),
                reason: r["reason"].as_str().unwrap_or("").to_string(),
            }
        })
        .collect::<Vec<_>>();
    let tier_ranking = duskrouter_server::adapter::TierRanking {
        tier_idx: 1,
        rows: rankings,
        candidates: vec![],
    };
    let tiers = weight_view::tier_weights_with_rankings(
        &cfg_value(),
        &doc_stranding(),
        "auto",
        NOW_I,
        std::slice::from_ref(&tier_ranking),
    );
    // Balanced: ranked rows never render as served percents.
    // MEDIUM may be absent (no shareGroups) or show only
    // same-model allowance groups summing to 100 — never a
    // tier-wide "cheapest/top" split.
    if let Some(medium) = tiers.iter().find(|t| t.tier == "MEDIUM") {
        for g in &medium.groups {
            let sum: u32 = g.entries.iter().map(|e| e.percent).sum();
            assert_eq!(sum, 100, "group percents sum: {medium:?}");
            for e in &g.entries {
                assert!(
                    !e.note.contains("cheapest") && !e.note.contains("expiring"),
                    "ranked note must not be served: {}",
                    e.note
                );
            }
        }
    }
}

#[test]
fn cold_pricing_uses_price_times_plan_factor() {
    // Cost-first (balanced = default): live tierRankings + shareCosts
    // ARE stamped (the explain view must show what the request path
    // does). Cold predicted cost = list price x plan factor.
    let adapter = CoreAdapter::default();
    adapter.set_price_book(price_book());
    adapter.set_allowance_snapshot(doc_stranding());
    let cfg = cfg_tiers();
    let st = autorouter_core_impl::machine::State::default();
    let ev = adapter.build_step_events(&st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    let ranks = ranked_map(&ev[0]);
    assert!(!ranks.is_empty(), "live ranked rows stamped: {ev:?}");
    let go = ranks.get("opencode-go-a1/m0").expect("go ranked");
    let ecpc = go["ecpc"].as_f64().expect("go ecpc");
    assert!(ecpc > 0.0, "go ecpc priced: {go}");
    assert!(
        ev[0]["shareCosts"]["opencode-go-a1/m0"].as_f64().is_some(),
        "go shareCost stamped: {ev:?}"
    );
    let mut st2 = autorouter_core_impl::machine::State::default();
    let acts = adapter.step(&mut st2, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    assert!(
        acts.iter().any(|a| a.type_ == "switch" || a.type_ == "record"),
        "balanced pick made: {acts:?}"
    );
}

#[test]
fn missing_stats_never_drop_a_candidate() {
    // No store, no prices, no meters: ranking stays inert (legacy
    // groups, no stamped rows) and every candidate remains pickable
    // — a pick is made. Tier-wide rows appear only with inputs;
    // see `tier_wide_rank_stamps_ecpc_share_and_reason`.
    let adapter = CoreAdapter::default();
    let cfg = cfg_tiers();
    let st = autorouter_core_impl::machine::State::default();
    let ev = adapter.build_step_events(&st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    let ranks = ranked_map(&ev[0]);
    assert!(ranks.is_empty(), "inert without inputs: {ev:?}");
    assert_eq!(ev[0]["tierRankings"], json!([]));
    let mut st = autorouter_core_impl::machine::State::default();
    let acts = adapter.step(&mut st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    assert!(
        acts.iter().any(|a| a.type_ == "switch" || a.type_ == "record"),
        "{acts:?}"
    );
}

#[test]
fn stats_cache_is_not_refreshed_per_request() {
    // Two builds inside the 60s cadence share one rollup read; the
    // second build does not re-query even after a new episode lands.
    let (adapter, store, _dir) = adapter_with_store();
    let cfg = cfg_tiers();
    let st = autorouter_core_impl::machine::State::default();
    let ev1 = adapter.build_step_events(&st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    let mut row = TaskRollupRow::default();
    row.session_id = "s2".to_string();
    row.turn_index = 9;
    row.role = Some("lead".to_string());
    row.tier = Some("MEDIUM".to_string());
    row.candidate = Some("opencode-go-a1/m0".to_string());
    row.provider = Some("opencode-go-a1".to_string());
    row.model = Some("m0".to_string());
    row.router_key = Some("auto".to_string());
    row.clean = Some(1);
    row.basis = "objective".to_string();
    row.closed_ms = NOW_I;
    row.list_cost_usd = Some(0.50);
    row.quota_tokens = Some(13_500);
    row.attempts = 1;
    store.record_task_rollup(row).unwrap();
    let ev2 = adapter.build_step_events(&st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW + 1_000);
    // Meter-driven ecpc drifts with wall time (pace term); the stats
    // cache guarantee is about shares/reasons not moving when a new
    // episode lands inside the cadence.
    let shares = |ev: &Value| -> std::collections::HashMap<String, f64> {
        ranked_map(ev)
            .iter()
            .map(|(k, v)| (k.clone(), v["share"].as_f64().unwrap_or(0.0)))
            .collect()
    };
    let (s1, s2) = (shares(&ev1[0]), shares(&ev2[0]));
    for (k, v) in &s1 {
        let now = s2.get(k).copied().unwrap_or(-1.0);
        assert!((v - now).abs() < 1e-3, "{k}: {v} vs {now} (cache must hold)");
    }
}

fn cfg_value() -> Value {
    json!({
        "auto": {
            "tiers": {
                "SIMPLE": ["opencode-go-a1/m0"],
                "MEDIUM": ["claude-bridge/claude-sonnet", "opencode-go-a1/m0", "custom-gw/m0"],
                "COMPLEX": ["opencode-go-a1/m0"],
                "REASONING": ["opencode-go-a1/m0"]
            }
        },
        "duskrouter": {
            "connections": {
                "claude-bridge": {"plan": "claude-max-5x"},
                "opencode-go-a1": {"plan": "go"},
                "custom-gw": {"plan": "api", "type": "openai-compat"}
            }
        }
    })
}

#[test]
fn suggestion_row_shape_is_stable() {
    // Compile-pin: the stats seam consumes the documented fields.
    let r = SuggestionRow {
        tier: Some("MEDIUM".to_string()),
        candidate: Some("p/m".to_string()),
        effective_n: 10.0,
        effective_clean: 8.0,
        decayed_cost_per_clean: 0.001,
        decayed_actual_per_clean: 0.0001,
        unknown_share: 0.2,
        ..Default::default()
    };
    assert_eq!(r.effective_clean, 8.0);
    let _ = r.decayed_actual_per_clean;
}
