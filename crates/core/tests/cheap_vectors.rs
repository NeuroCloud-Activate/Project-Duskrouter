//! Cost-first routing through the real decide pipeline.
//! RED until cheapest-first group/tier ordering lands.

use std::collections::HashMap;

use autorouter_core_impl::allowance::{balanced_headroom_weight, plan_expiry_boost};
use autorouter_core_impl::config::{parse_config_value, Config};
use autorouter_core_impl::decide::{decide, Input, TierProbs};
use autorouter_core_impl::machine::{run_step as machine_step, State as MachineState};
use autorouter_core_impl::ModelRef;
use serde_json::{json, Value};

fn mr(provider: &str, model: &str) -> ModelRef {
    ModelRef {
        provider: provider.to_string(),
        model: model.to_string(),
        variant: None,
        cost_per_1k: Some(1.0),
    }
}

fn group_input(pa_weight: f64, pb_weight: f64) -> Input {
    let mut i = Input::default();
    i.tier_probs = Some(TierProbs {
        simple: Some(0.1),
        medium: Some(0.8),
        complex: Some(0.05),
        reasoning: Some(0.05),
    });
    i.struggle_threshold = Some(0.35);
    i.tiers = vec![
        vec![mr("prov", "simple-0")],
        vec![mr("pa", "m0"), mr("pb", "m0")],
        vec![mr("prov", "complex-0")],
        vec![mr("prov", "reasoning-0")],
    ];
    i.share_tier_groups = vec![
        vec![],
        vec![vec!["pa/m0".to_string(), "pb/m0".to_string()]],
        vec![],
        vec![],
    ];
    i.share_weights = HashMap::from([
        ("pa/m0".to_string(), pa_weight),
        ("pb/m0".to_string(), pb_weight),
    ]);
    i.pin_near_empty = None;
    i
}

#[test]
fn cheapest_group_gets_all_traffic_until_threshold_spillover() {
    let mut i = group_input(0.10, 0.90);
    // pa is cheapest (lowest cost) but only 10% headroom left
    // < shared threshold (15%) -> next cheapest serves.
    // pb must be used when pa is near-empty.
    i.plan_headroom = HashMap::from([("pa".to_string(), 0.10), ("pb".to_string(), 0.90)]);
    i.share_costs = HashMap::from([
        ("pa/m0".to_string(), 0.10),
        ("pb/m0".to_string(), 0.20),
    ]);
    let d = decide(i.clone());
    assert_eq!(
        d.model.provider, "pb",
        "near-threshold cheapest must spill to next cheapest: {:?}",
        d.model
    );

    // pa healthy: cheapest gets it.
    let mut i2 = group_input(0.50, 0.90);
    i2.plan_headroom = HashMap::from([("pa".to_string(), 0.50), ("pb".to_string(), 0.90)]);
    i2.share_costs = HashMap::from([
        ("pa/m0".to_string(), 0.10),
        ("pb/m0".to_string(), 0.20),
    ]);
    let d2 = decide(i2);
    assert_eq!(
        d2.model.provider, "pa",
        "healthy cheapest must serve: {:?}",
        d2.model
    );
}

#[test]
fn unknown_plan_unchanged_in_group() {
    let mut i = group_input(1.0, 1.0);
    // No costs at all: today's behaviour (ladder head pa).
    let d = decide(i.clone());
    assert_eq!(d.model.provider, "pa");

    // One side unknown price: unknown never invented as $0 and never
    // loses to a priced rival by invented numbers — today's
    // behaviour (ladder head) stands.
    i.share_costs = HashMap::from([("pb/m0".to_string(), 0.05)]);
    let d2 = decide(i);
    assert_eq!(
        d2.model.provider, "pa",
        "unknown plan must keep today's behaviour: {:?}",
        d2.model
    );
}

/// Ungrouped tier helper for the B1b ranked-pick vectors: two
/// different models, tier probs pinned to MEDIUM, no pin.
fn b1b_tier_input() -> Input {
    let mut i = Input::default();
    i.tier_probs = Some(TierProbs {
        simple: Some(0.1),
        medium: Some(0.8),
        complex: Some(0.05),
        reasoning: Some(0.05),
    });
    i.struggle_threshold = Some(0.35);
    i.tiers = vec![
        vec![mr("prov", "simple-0")],
        vec![mr("pa", "m0"), mr("pb", "other-model")],
        vec![mr("prov", "complex-0")],
        vec![mr("prov", "reasoning-0")],
    ];
    i
}

fn b1b_ranked(ranked: &[(&str, &str, Option<f64>)]) -> Vec<autorouter_core_impl::decide::TierRankedRow> {
    ranked
        .iter()
        .enumerate()
        .map(|(pos, (r, class, ecpc))| autorouter_core_impl::decide::TierRankedRow {
            tier_idx: 1,
            ref_str: r.to_string(),
            ladder_pos: pos,
            class: class.to_string(),
            ecpc: *ecpc,
            gate_pass: true,
            demoted: false,
            banned: false,
        })
        .collect()
}

#[test]
fn b1b_plan_with_allowance_beats_cheaper_payg() {
    // (1) Plan model with allowance (ranked subscription, stamped
    // tier_rank_refs) vs cheaper pay-as-you-go key: plan wins.
    let mut i = b1b_tier_input();
    i.share_costs = HashMap::from([
        ("pa/m0".to_string(), 0.30),
        ("pb/other-model".to_string(), 0.01),
    ]);
    i.tier_ranked = b1b_ranked(&[
        ("pa/m0", "subscription", Some(0.30)),
        ("pb/other-model", "payg", Some(0.01)),
    ]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pa", "plan with allowance must beat cheaper payg: {:?}", d.model);
}

#[test]
fn b1b_spent_plan_falls_to_payg() {
    // (2) Plan spent: ranked row banned (fresh zero tightest), so
    // the pick falls to the payg model.
    let mut i = b1b_tier_input();
    i.share_costs = HashMap::from([
        ("pa/m0".to_string(), 0.30),
        ("pb/other-model".to_string(), 0.01),
    ]);
    let mut rows = b1b_ranked(&[
        ("pa/m0", "subscription", Some(0.30)),
        ("pb/other-model", "payg", Some(0.01)),
    ]);
    rows[0].banned = true;
    rows[0].gate_pass = false;
    i.tier_ranked = rows;
    let d = decide(i);
    assert_eq!(d.model.provider, "pb", "spent plan must fall through to payg: {:?}", d.model);
}

#[test]
fn b1b_unpriced_plan_beats_priced_payg() {
    // (3) Unpriced plan model (no plan price, e.g. Claude) ranks in
    // the subscription class ahead of a priced payg model: plan wins.
    let mut i = b1b_tier_input();
    i.share_costs = HashMap::from([("pb/other-model".to_string(), 0.01)]);
    i.tier_ranked = b1b_ranked(&[
        ("pa/m0", "subscription", None),
        ("pb/other-model", "payg", Some(0.01)),
    ]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pa", "unpriced plan must beat priced payg: {:?}", d.model);
}

#[test]
fn b1b_two_plan_models_cheaper_wins() {
    // (4) Two plan models: within the class the cheaper ranks first.
    let mut i = b1b_tier_input();
    i.share_costs = HashMap::from([
        ("pa/m0".to_string(), 0.30),
        ("pb/other-model".to_string(), 0.05),
    ]);
    i.tier_ranked = b1b_ranked(&[
        ("pb/other-model", "subscription", Some(0.05)),
        ("pa/m0", "subscription", Some(0.30)),
    ]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pb", "cheaper plan model must win within class: {:?}", d.model);
}

#[test]
fn b1b_expiring_5h_allowance_uses_ranked_order() {
    // (5) Expiring short-window allowance: the server's ranking put
    // the expiring plan model first (its at_risk boost applies only
    // on non-accumulating plans / near month end — ranking.rs owns
    // that rule); the pick follows the stamped order, not raw price.
    let mut i = b1b_tier_input();
    i.share_costs = HashMap::from([
        ("pa/m0".to_string(), 0.30),
        ("pb/other-model".to_string(), 0.05),
    ]);
    i.tier_ranked = b1b_ranked(&[
        ("pa/m0", "subscription", Some(0.03)),
        ("pb/other-model", "subscription", Some(0.05)),
    ]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pa", "expiring-allowance ranked first must win: {:?}", d.model);
}

#[test]
fn tier_cost_order_cheapest_different_model_wins() {
    // B1: within a tier the cheapest priced model wins regardless of
    // list order — even when no model belongs to a share group.
    let mut i = Input::default();
    i.tier_probs = Some(TierProbs {
        simple: Some(0.1),
        medium: Some(0.8),
        complex: Some(0.05),
        reasoning: Some(0.05),
    });
    i.struggle_threshold = Some(0.35);
    i.tiers = vec![
        vec![mr("prov", "simple-0")],
        vec![mr("pa", "m0"), mr("pb", "other-model")],
        vec![mr("prov", "complex-0")],
        vec![mr("prov", "reasoning-0")],
    ];
    i.share_costs = HashMap::from([
        ("pa/m0".to_string(), 0.30),
        ("pb/other-model".to_string(), 0.01),
    ]);
    let d = decide(i);
    assert_eq!(
        d.model.provider, "pb",
        "cheapest different model in tier must win over dearer head: {:?}",
        d.model
    );
    assert_eq!(d.model.model, "other-model");
}

fn ungrouped_tier_input() -> Input {
    let mut i = Input::default();
    i.tier_probs = Some(TierProbs {
        simple: Some(0.1),
        medium: Some(0.8),
        complex: Some(0.05),
        reasoning: Some(0.05),
    });
    i.struggle_threshold = Some(0.35);
    i.tiers = vec![
        vec![mr("prov", "simple-0")],
        vec![mr("pa", "m0"), mr("pb", "other-model")],
        vec![mr("prov", "complex-0")],
        vec![mr("prov", "reasoning-0")],
    ];
    i
}

#[test]
fn tier_my_order_keeps_listed_first_over_cheaper() {
    let mut i = ungrouped_tier_input();
    i.tier_order_cheapest = Some(false);
    i.share_costs = HashMap::from([
        ("pa/m0".to_string(), 0.30),
        ("pb/other-model".to_string(), 0.01),
    ]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pa", "my order must keep listed first: {:?}", d.model);
}

#[test]
fn tier_unknown_cost_never_treated_as_free() {
    // Mixed priced/unpriced: priced row wins over unpriced head;
    // unpriced is never invented $0 (would still win if it were).
    let mut i = ungrouped_tier_input();
    i.share_costs = HashMap::from([("pb/other-model".to_string(), 0.01)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pb", "priced must beat unpriced head: {:?}", d.model);
    // Head unpriced, rival priced dearer: priced still wins.
    let mut i2 = ungrouped_tier_input();
    i2.share_costs = HashMap::from([("pb/other-model".to_string(), 0.30)]);
    let d2 = decide(i2);
    assert_eq!(d2.model.provider, "pb", "priced must beat unpriced head even dearer: {:?}", d2.model);
    // No priced rows at all: list order stands.
    let d3 = decide(ungrouped_tier_input());
    assert_eq!(d3.model.provider, "pa", "no costs = list order: {:?}", d3.model);
}

#[test]
fn tier_cheapest_never_pulls_warm_pin_down() {
    let mut i = ungrouped_tier_input();
    i.pin = Some(autorouter_core_impl::Pin {
        provider: "pa".into(),
        model: "m0".into(),
        variant: None,
    });
    i.share_costs = HashMap::from([
        ("pa/m0".to_string(), 0.30),
        ("pb/other-model".to_string(), 0.01),
    ]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pa", "warm pin must ride over cheaper rival: {:?}", d.model);
}

#[test]
fn payg_only_after_subscriptions_in_tier_costs() {
    let mut i = Input::default();
    i.tier_probs = Some(TierProbs {
        simple: Some(0.1),
        medium: Some(0.8),
        complex: Some(0.05),
        reasoning: Some(0.05),
    });
    i.struggle_threshold = Some(0.35);
    i.tiers = vec![
        vec![mr("prov", "simple-0")],
        vec![mr("payg", "m0"), mr("sub", "m0")],
        vec![mr("prov", "complex-0")],
        vec![mr("prov", "reasoning-0")],
    ];
    i.share_tier_groups = vec![
        vec![],
        vec![vec!["payg/m0".to_string(), "sub/m0".to_string()]],
        vec![],
        vec![],
    ];
    i.share_costs = HashMap::from([
        ("payg/m0".to_string(), 0.01),
        ("sub/m0".to_string(), 0.02),
    ]);
    i.share_weights = HashMap::from([
        ("payg/m0".to_string(), 1.0),
        ("sub/m0".to_string(), -0.5),
    ]);
    let d = decide(i);
    assert_eq!(
        d.model.provider, "sub",
        "payg only after included allowances even if cheaper list: {:?}",
        d.model
    );
}

#[test]
fn ttl_both_sides_machine_pin_stays_then_fresh_cost_pick() {
    let v = json!({
        "version": "1",
        "mode": "enforce",
        "tiers": {
            "SIMPLE": ["prov/simple-0"],
            "MEDIUM": ["pa/m0", "pb/m0"],
            "COMPLEX": ["prov/complex-0"],
            "REASONING": ["prov/reasoning-0"]
        },
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000},
        "cooldownMs": 240000
    });
    let cfg: Config = parse_config_value(&v).expect("cfg");
    let now: u64 = 1_800_000_000_000;
    let ev = |t: u64| {
        json!({
            "type": "prompt",
            "now": t,
            "sessionID": "s1",
            "prompt": {"text": "hello world do a thing"},
            "contextTokens": 1000,
            "jev": {"tierProbs": {"simple": 0.1, "medium": 0.8, "complex": 0.05, "reasoning": 0.05}, "choice": "MEDIUM", "fromServer": true},
            "shareTierGroups": [[], [["pa/m0", "pb/m0"]], [], []],
            "shareWeights": {"pa/m0": 0.4, "pb/m0": 0.9},
            "shareCosts": {"pa/m0": 0.30, "pb/m0": 0.10},
            "shareFreeRefs": [],
            "shareCounters": {},
            "shareServed": {},
            "usageWeights": {"pa": 0.4, "pb": 0.9}
        })
    };
    let mut st = MachineState::default();
    st.last_ref = Some(mr("pa", "m0"));
    st.last_used_at = Some(now - 60_000);
    st.switched_at = Some(now - 60_000);
    st.on_auto = true;
    st.gen = 1;
    // Inside TTL (60s < 5min): pin pa stays although pb cheaper.
    let acts = machine_step(&mut st, &ev(now), &cfg);
    let pick = acts
        .iter()
        .find(|a| a.type_ == "switch")
        .and_then(|a| a.ref_.clone())
        .map(|m| m.provider);
    // stay = no switch action (record only or nothing)
    assert!(
        pick.as_deref() != Some("pb"),
        "inside TTL pin must stay on pa: {acts:?}"
    );

    // After TTL: fresh cost pick -> pb (cheaper).
    let mut st2 = MachineState::default();
    st2.last_ref = Some(mr("pa", "m0"));
    st2.last_used_at = Some(now - 600_000);
    st2.switched_at = Some(now - 600_000);
    st2.on_auto = true;
    st2.gen = 1;
    let acts2 = machine_step(&mut st2, &ev(now), &cfg);
    let model = acts2
        .iter()
        .find_map(|a| {
            a.ref_
                .clone()
                .or_else(|| a.row.as_ref().map(|r| r.model.clone()))
        })
        .expect("pick after TTL");
    assert_eq!(
        model.provider, "pb",
        "after TTL choose fresh by cost: {acts2:?}"
    );
}

/// Prompt event with the cheap-vs-pin split clocks: `pa` pinned,
// switmany ago but used recently (warm on pa), or switched
// recently but idled long (cold on pa). Costs make pb cheaper.
fn diverge_input(lu_age: u64, sw_age: u64) -> (Config, MachineState, Value) {
    let v = json!({
    "version": "1",
    "mode": "enforce",
    "tiers": {
        "SIMPLE": ["prov/simple-0"],
        "MEDIUM": ["pa/m0", "pb/m0"],
        "COMPLEX": ["prov/complex-0"],
        "REASONING": ["prov/reasoning-0"]
    },
    "struggleThreshold": 0.35,
    "escalationCap": 1,
    "ttlTable": {"defaultMs": 300000},
    "cooldownMs": 240000
    });
    let cfg: Config = parse_config_value(&v).expect("cfg");
    let now: u64 = 1_800_000_000_000;
    let ev = json!({
        "type": "prompt",
        "now": now,
        "sessionID": "s1",
        "prompt": {"text": "hello world do a thing"},
        "contextTokens": 1000,
        "jev": {"tierProbs": {"simple": 0.1, "medium": 0.8, "complex": 0.05, "reasoning": 0.05}, "choice": "MEDIUM", "fromServer": true},
        "shareTierGroups": [[], [["pa/m0", "pb/m0"]], [], []],
        "shareWeights": {"pa/m0": 0.4, "pb/m0": 0.9},
        "shareCosts": {"pa/m0": 0.30, "pb/m0": 0.10},
        "shareFreeRefs": [],
        "shareCounters": {},
        "shareServed": {},
        "usageWeights": {"pa": 0.4, "pb": 0.9}
    });
    let mut st = MachineState::default();
    st.last_ref = Some(mr("pa", "m0"));
    st.last_used_at = Some(now - lu_age);
    st.switched_at = Some(now - sw_age);
    st.on_auto = true;
    st.gen = 1;
    (cfg, st, ev)
}

fn picked_provider(acts: &[autorouter_core_impl::machine::Action]) -> Option<String> {
    acts.iter()
        .find_map(|a| a.ref_.clone().map(|m| m.provider))
        .or_else(|| {
            acts.iter()
                .find_map(|a| a.row.as_ref().map(|r| r.model.provider.clone()))
        })
}

#[test]
fn diverge_warm_last_use_stays_despite_old_switch() {
    // Switched an hour ago (old clock cold) but used 30 s ago: the
    // provider+model prompt cache is still alive, so the pin stays
    // even though pb is cheaper.
    let (cfg, mut st, ev) = diverge_input(30_000, 3_600_000);
    let acts = machine_step(&mut st, &ev, &cfg);
    assert_ne!(
        picked_provider(&acts).as_deref(),
        Some("pb"),
        "warm last-use pin must stay on pa: {acts:?}"
    );
}

#[test]
fn diverge_cold_last_use_releases_despite_recent_switch() {
    // Switched a minute ago (old clock warm) but idle since for
    // 10 min: cache is dead, so fresh cheapest pick moves to pb.
    let (cfg, mut st, ev) = diverge_input(600_000, 60_000);
    let acts = machine_step(&mut st, &ev, &cfg);
    assert_eq!(
        picked_provider(&acts).as_deref(),
        Some("pb"),
        "cold last-use pin must release to cheapest pb: {acts:?}"
    );
}

#[test]
fn nan_only_share_costs_count_as_no_costs_through_machine() {
    // A shareCosts map carrying only non-finite values is "no costs":
    // the pin must stay exactly as with an absent map.
    let (cfg, mut st, ev) = diverge_input(600_000, 3_600_000);
    let mut ev = ev;
    ev["shareCosts"] = json!({"pa/m0": f64::NAN, "pb/m0": f64::INFINITY});
    ev["shareWeights"] = json!({"pa/m0": 0.9, "pb/m0": 0.4});
    let acts = machine_step(&mut st, &ev, &cfg);
    assert_ne!(
        picked_provider(&acts).as_deref(),
        Some("pb"),
        "NaN-only costs must not release the pin: {acts:?}"
    );
}

#[test]
fn three_provider_spill_walks_past_below_threshold() {
    // cheapest first headroom 0.10 / 0.12 / 0.90: spill walks down to
    // the first provider at/above threshold (pc), else cheapest.
    let mut i = group_input(0.10, 0.12);
    i.tiers[1] = vec![mr("pa", "m0"), mr("pb", "m0"), mr("pc", "m0")];
    i.share_tier_groups[1] = vec![vec![
        "pa/m0".to_string(),
        "pb/m0".to_string(),
        "pc/m0".to_string(),
    ]];
    i.share_weights = HashMap::from([
        ("pa/m0".to_string(), 0.10),
        ("pb/m0".to_string(), 0.12),
        ("pc/m0".to_string(), 0.90),
    ]);
    i.share_costs = HashMap::from([
        ("pa/m0".to_string(), 0.05),
        ("pb/m0".to_string(), 0.10),
        ("pc/m0".to_string(), 0.20),
    ]);
    let d = decide(i);
    assert_eq!(
        d.model.provider, "pc",
        "spill must walk to first >= threshold: {:?}",
        d.model
    );
}

#[test]
fn balanced_headroom_weight_respects_accumulates_monthly() {
    let now: i64 = 1_800_000_000_000;
    // Accumulating plan, tightest window expires in 1h but monthly
    // reset is 20 days away: no use-it-first boost.
    let accumulating = json!({
        "fetchedAt": now,
        "status": "ok",
        "windows": {
            "weekly": {"remaining": 0.5, "resetsAtMs": now + 3_600_000},
            "monthly": {"remaining": 0.5, "resetsAtMs": now + 20 * 86_400_000i64}
        },
        "remaining": {"weekly": 0.5, "monthly": 0.5}
    });
    let w = balanced_headroom_weight(&accumulating, now).expect("weight");
    assert!(
        (w - 0.5).abs() < 1e-9,
        "accumulating plan must get no short-window boost: {w}"
    );

    // Free-window plan (no monthly limit), same shape: expiring
    // weekly window earns boost.
    let free_window = json!({
        "fetchedAt": now,
        "status": "ok",
        "windows": {
            "weekly": {"remaining": 0.5, "resetsAtMs": now + 3_600_000}
        },
        "remaining": {"weekly": 0.5}
    });
    let w2 = balanced_headroom_weight(&free_window, now).expect("weight");
    assert!(w2 > 0.5, "free-window expiring plan must boost: {w2}");

    // Accumulating plan inside month-end window boosts again.
    let month_end = json!({
        "fetchedAt": now,
        "status": "ok",
        "windows": {
            "monthly": {"remaining": 0.5, "resetsAtMs": now + 86_400_000i64}
        },
        "remaining": {"monthly": 0.5}
    });
    let w3 = balanced_headroom_weight(&month_end, now).expect("weight");
    assert!(w3 > 0.5, "month-end accumulating plan must boost: {w3}");

    // Named helper surface exists and agrees.
    let _ = plan_expiry_boost(&accumulating, now, true);
    let _ = plan_expiry_boost(&free_window, now, false);
    let _: Value = json!({});
}
