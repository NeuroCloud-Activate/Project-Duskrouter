//! Dynamic Weighting (2026-12-28, refined): per-provider Auto-group
//! checkboxes, cheapest-first sharing, and the tier cost rule.
use autorouter_core_impl::cache::{
    choose_rung_share_dw, choose_rung_share_dw_tier_ranked, CHEAPEST_SPILL_THRESHOLD,
};
use autorouter_core_impl::config::{parse_config_value, Config};
use autorouter_core_impl::decide::{decide, Input, TierProbs};
use autorouter_core_impl::machine::{run_step, State as MachineState};
use autorouter_core_impl::ModelRef;
use serde_json::{json, Value};
use std::collections::HashMap;

fn off() -> Vec<String> {
    vec!["claude-bridge".to_string(), "gemini-antigravity".to_string()]
}

fn mr(p: &str, m: &str) -> ModelRef {
    ModelRef { provider: p.into(), model: m.into(), variant: None, cost_per_1k: None }
}

fn weights(pairs: &[(&str, f64)]) -> HashMap<String, f64> {
    pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

#[test]
fn unchecked_exhausted_never_same_model_elsewhere() {
    // Claude provider unchecked (Auto-group off), plan exhausted;
    // same model on OpenRouter must NOT serve. Different model next.
    let ladder = vec![mr("claude-bridge", "claude-sonnet-5"), mr("openrouter", "claude-sonnet-5"), mr("opencode-go", "muse-x")];
    let groups = vec![vec!["claude-bridge/claude-sonnet-5".to_string(), "openrouter/claude-sonnet-5".to_string()]];
    let w = weights(&[("claude-bridge/claude-sonnet-5", 0.0), ("openrouter/claude-sonnet-5", 1.0), ("opencode-go/muse-x", 1.0)]);
    let pick = choose_rung_share_dw(&ladder, None, &[], &groups, &w, &[], &HashMap::new(), 0, &HashMap::new(), &HashMap::new(), Some(&off()), CHEAPEST_SPILL_THRESHOLD);
    let pick = pick.expect("a different model must serve");
    assert_eq!(pick.provider, "opencode-go", "must move to a different model, got {pick:?}");
    assert_eq!(pick.model, "muse-x");
}

#[test]
fn checked_exhausted_fails_over_to_same_model() {
    // Checking the provider (not in the off list) enables failover:
    // exhausted head, same model elsewhere serves.
    let ladder = vec![mr("claude-bridge", "claude-sonnet-5"), mr("openrouter", "claude-sonnet-5"), mr("opencode-go", "muse-x")];
    let groups = vec![vec!["claude-bridge/claude-sonnet-5".to_string(), "openrouter/claude-sonnet-5".to_string()]];
    let w = weights(&[("claude-bridge/claude-sonnet-5", 0.0), ("openrouter/claude-sonnet-5", 1.0), ("opencode-go/muse-x", 1.0)]);
    let pick = choose_rung_share_dw(&ladder, None, &[], &groups, &w, &[], &HashMap::new(), 0, &HashMap::new(), &HashMap::new(), None, CHEAPEST_SPILL_THRESHOLD);
    let pick = pick.expect("same model elsewhere must serve when checked");
    assert_eq!(pick.provider, "openrouter");
    assert_eq!(pick.model, "claude-sonnet-5");
}

#[test]
fn gemini_unchecked_exhausted_never_same_model_elsewhere() {
    let ladder = vec![mr("gemini-antigravity", "gemini-2.5-pro"), mr("openrouter", "gemini-2.5-pro"), mr("opencode-go", "muse-x")];
    let groups = vec![vec!["gemini-antigravity/gemini-2.5-pro".to_string(), "openrouter/gemini-2.5-pro".to_string()]];
    let w = weights(&[("gemini-antigravity/gemini-2.5-pro", 0.0), ("openrouter/gemini-2.5-pro", 1.0)]);
    let pick = choose_rung_share_dw(&ladder, None, &[], &groups, &w, &[], &HashMap::new(), 0, &HashMap::new(), &HashMap::new(), Some(&off()), CHEAPEST_SPILL_THRESHOLD);
    let pick = pick.expect("a different model must serve");
    assert_eq!(pick.provider, "opencode-go");
    assert_ne!(pick.model, "gemini-2.5-pro");
}

#[test]
fn unchecked_healthy_keeps_its_place() {
    // Unchecked but plan has allowance: keeps its place and serves.
    let ladder = vec![mr("claude-bridge", "claude-sonnet-5"), mr("opencode-go", "muse-x")];
    let groups = vec![vec!["claude-bridge/claude-sonnet-5".to_string(), "openrouter/claude-sonnet-5".to_string()]];
    let w = weights(&[("claude-bridge/claude-sonnet-5", 0.8), ("openrouter/claude-sonnet-5", 1.0)]);
    let pick = choose_rung_share_dw(&ladder, None, &[], &groups, &w, &[], &HashMap::new(), 0, &HashMap::new(), &HashMap::new(), Some(&off()), CHEAPEST_SPILL_THRESHOLD);
    assert_eq!(pick.expect("pick").provider, "claude-bridge");
}

#[test]
fn shared_across_two_plan_types_cheapest_first_spill() {
    // Same model on two subscription plan types (Go + OpenDesign):
    // cheapest serves while healthy; under the switch-away point it spills.
    let ladder = vec![mr("go-a", "shared-m"), mr("od-a", "shared-m")];
    let groups = vec![vec!["go-a/shared-m".to_string(), "od-a/shared-m".to_string()]];
    let mut costs = HashMap::new();
    costs.insert("go-a/shared-m".to_string(), 0.001);
    costs.insert("od-a/shared-m".to_string(), 0.005);
    let w = weights(&[("go-a/shared-m", 0.9), ("od-a/shared-m", 0.9)]);
    let pick = choose_rung_share_dw(&ladder, None, &[], &groups, &w, &[], &costs, 0, &HashMap::new(), &HashMap::new(), None, CHEAPEST_SPILL_THRESHOLD);
    assert_eq!(pick.expect("pick").provider, "go-a", "cheapest on plans first");

    let w_low = weights(&[("go-a/shared-m", 0.05), ("od-a/shared-m", 0.9)]);
    let pick2 = choose_rung_share_dw(&ladder, None, &[], &groups, &w_low, &[], &costs, 0, &HashMap::new(), &HashMap::new(), None, CHEAPEST_SPILL_THRESHOLD);
    assert_eq!(pick2.expect("pick").provider, "od-a", "spills when low (15% default)");
}

#[test]
fn tier_cost_rule_cheaper_different_model_beats_grouped_copy() {
    // Grouped model's only healthy copy is dearer than a different
    // model in the tier: the cheaper different model is preferred.
    let ladder = vec![mr("go-a", "shared-m"), mr("od-a", "shared-m"), mr("go-b", "cheap-m")];
    let groups = vec![vec!["go-a/shared-m".to_string(), "od-a/shared-m".to_string()]];
    let mut costs = HashMap::new();
    costs.insert("go-a/shared-m".to_string(), 0.05);
    costs.insert("od-a/shared-m".to_string(), 0.05);
    costs.insert("go-b/cheap-m".to_string(), 0.001);
    // go-a spent (weight 0): grouped winner is od-a copy at 0.05.
    let w = weights(&[("go-a/shared-m", 0.0), ("od-a/shared-m", 0.9), ("go-b/cheap-m", 0.9)]);
    let unavailable = vec![mr("go-a", "shared-m")];
    let pick = choose_rung_share_dw(&ladder, None, &unavailable, &groups, &w, &[], &costs, 0, &HashMap::new(), &HashMap::new(), None, CHEAPEST_SPILL_THRESHOLD);
    let pick = pick.expect("pick");
    assert_eq!(pick.model, "cheap-m", "cheaper different model wins: {pick:?}");
}

#[test]
fn tier_cost_rule_cheaper_grouped_copy_beats_costlier_model() {
    // Grouped copy cheaper than the different model: copy wins.
    let ladder = vec![mr("go-a", "shared-m"), mr("od-a", "shared-m"), mr("go-b", "pricey-m")];
    let groups = vec![vec!["go-a/shared-m".to_string(), "od-a/shared-m".to_string()]];
    let mut costs = HashMap::new();
    costs.insert("go-a/shared-m".to_string(), 0.001);
    costs.insert("od-a/shared-m".to_string(), 0.001);
    costs.insert("go-b/pricey-m".to_string(), 0.05);
    let w = weights(&[("go-a/shared-m", 0.9), ("od-a/shared-m", 0.9), ("go-b/pricey-m", 0.9)]);
    let pick = choose_rung_share_dw(&ladder, None, &[], &groups, &w, &[], &costs, 0, &HashMap::new(), &HashMap::new(), None, CHEAPEST_SPILL_THRESHOLD);
    let pick = pick.expect("pick");
    assert_eq!(pick.model, "shared-m", "cheaper grouped copy wins: {pick:?}");
}

#[test]
fn decide_unchecked_exhausted_moves_to_different_model() {
    let mut input = Input::default();
    input.tiers = vec![
        vec![mr("claude-bridge", "claude-sonnet-5"), mr("openrouter", "claude-sonnet-5"), mr("opencode-go", "muse-x")],
        vec![],
        vec![],
        vec![],
    ];
    input.share_tier_groups = vec![vec![vec!["claude-bridge/claude-sonnet-5".into(), "openrouter/claude-sonnet-5".into()]], vec![], vec![], vec![]];
    input.share_weights = weights(&[("claude-bridge/claude-sonnet-5", 0.0), ("openrouter/claude-sonnet-5", 1.0)]);
    input.unchecked_providers = off();
    let d = decide(input);
    assert_eq!(d.model.provider, "opencode-go", "decide must move to a different model: {d:?}");
    assert_ne!(d.model.model, "claude-sonnet-5");
}

#[test]
fn decide_checked_exhausted_keeps_same_model() {
    let mut input = Input::default();
    input.tiers = vec![
        vec![mr("claude-bridge", "claude-sonnet-5"), mr("openrouter", "claude-sonnet-5"), mr("opencode-go", "muse-x")],
        vec![],
        vec![],
        vec![],
    ];
    input.share_tier_groups = vec![vec![vec!["claude-bridge/claude-sonnet-5".into(), "openrouter/claude-sonnet-5".into()]], vec![], vec![], vec![]];
    input.share_weights = weights(&[("claude-bridge/claude-sonnet-5", 0.0), ("openrouter/claude-sonnet-5", 1.0)]);
    // Nobody unchecked: checked providers fail over same-model.
    let d = decide(input);
    assert_eq!(d.model.provider, "openrouter", "checked provider fails over same-model: {d:?}");
}

#[test]
fn decide_switch_away_zero_never_spills() {
    // switchAway 0.0 ("switch plans at 0% remaining") must stay on the
    // cheapest provider even when its share weight is low (0.05 < 0.15),
    // while with the default 0.15 threshold the same setup spills.
    let mut input = Input::default();
    input.tiers = vec![
        vec![mr("go-a", "shared-m"), mr("od-a", "shared-m")],
        vec![],
        vec![],
        vec![],
    ];
    input.share_tier_groups = vec![vec![vec!["go-a/shared-m".into(), "od-a/shared-m".into()]], vec![], vec![], vec![]];
    let mut costs = HashMap::new();
    costs.insert("go-a/shared-m".to_string(), 0.001);
    costs.insert("od-a/shared-m".to_string(), 0.005);
    input.share_costs = costs;
    input.share_weights = weights(&[("go-a/shared-m", 0.05), ("od-a/shared-m", 0.9)]);
    input.switch_away = Some(0.0);
    let d = decide(input);
    assert_eq!(d.model.provider, "go-a", "0% switch-away must stay on cheapest/pa: {d:?}");
}

#[test]
fn decide_unchecked_only_exhausted_returns_own_row() {
    // No different model: the unchecked row itself is returned so
    // the server surfaces a clear limit error.
    let mut input = Input::default();
    input.tiers = vec![
        vec![mr("claude-bridge", "claude-sonnet-5"), mr("openrouter", "claude-sonnet-5")],
        vec![],
        vec![],
        vec![],
    ];
    input.share_tier_groups = vec![vec![vec!["claude-bridge/claude-sonnet-5".into(), "openrouter/claude-sonnet-5".into()]], vec![], vec![], vec![]];
    input.share_weights = weights(&[("claude-bridge/claude-sonnet-5", 0.0), ("openrouter/claude-sonnet-5", 1.0)]);
    input.unchecked_providers = off();
    let d = decide(input);
    assert_eq!(d.model.provider, "claude-bridge");
}

#[test]
fn last_resort_cheapest_loses_grouped_pick_to_pricier_primary() {
    // openrouter is last-resort and cheapest same-model candidate;
    // pricier primary must win the grouped weighted pick.
    let ladder = vec![mr("primary", "m0"), mr("openrouter", "m0")];
    let groups = vec![vec!["primary/m0".to_string(), "openrouter/m0".to_string()]];
    let costs = weights(&[("primary/m0", 0.30), ("openrouter/m0", 0.01)]);
    let w = weights(&[("primary/m0", 0.9), ("openrouter/m0", 0.9)]);
    let pick = choose_rung_share_dw_tier_ranked(
        &ladder, None, &[], &groups, &w, &[], &costs, 0, &HashMap::new(),
        &HashMap::new(), None, CHEAPEST_SPILL_THRESHOLD, true, None,
        Some(&["openrouter".to_string()]),
    );
    assert_eq!(
        pick.expect("pick").provider,
        "primary",
        "last-resort cheapest must lose grouped pick to pricier primary"
    );
}

#[test]
fn sole_last_resort_still_serves_grouped_pick() {
    // Only last-resort provider in group: must still serve.
    let ladder = vec![mr("openrouter", "m0")];
    let groups = vec![vec!["openrouter/m0".to_string()]];
    let costs = weights(&[("openrouter/m0", 0.01)]);
    let w = weights(&[("openrouter/m0", 0.9)]);
    let pick = choose_rung_share_dw_tier_ranked(
        &ladder, None, &[], &groups, &w, &[], &costs, 0, &HashMap::new(),
        &HashMap::new(), None, CHEAPEST_SPILL_THRESHOLD, true, None,
        Some(&["openrouter".to_string()]),
    );
    assert_eq!(pick.expect("pick").provider, "openrouter");
}

#[test]
fn last_resort_excluded_equal_cost_deficit_rr() {
    // Equal cost, equal payg weights: deficit RR would share, but
    // last-resort excluded while a primary exists (prime RR wins).
    let ladder = vec![mr("primary", "m0"), mr("openrouter", "m0")];
    let groups = vec![vec!["primary/m0".to_string(), "openrouter/m0".to_string()]];
    let costs = weights(&[("primary/m0", 0.05), ("openrouter/m0", 0.05)]);
    let w = weights(&[("primary/m0", 0.5), ("openrouter/m0", 0.5)]);
    // served counter gives openrouter deficit lead if it were in the pool.
    let served = weights(&[("0.0|openrouter", 0.0), ("0.0|primary", 9.0)]);
    let pick = choose_rung_share_dw_tier_ranked(
        &ladder, None, &[], &groups, &w, &[], &costs, 0, &HashMap::new(), &served,
        None, CHEAPEST_SPILL_THRESHOLD, true, None,
        Some(&["openrouter".to_string()]),
    );
    assert_eq!(
        pick.expect("pick").provider,
        "primary",
        "equal-cost RR must exclude last-resort while primaries exist"
    );
}

#[test]
fn last_resort_cheapest_different_model_wins_tier_cost() {
    // Carve-out: tier_cost_winner ignores last_resort — a genuinely
    // cheapest last-resort provider on a different model still wins
    // autoroute tier selection when actual cost applies.
    let mut input = Input::default();
    input.tier_probs = Some(TierProbs {
        simple: Some(0.1),
        medium: Some(0.8),
        complex: Some(0.05),
        reasoning: Some(0.05),
    });
    input.struggle_threshold = Some(0.35);
    input.tiers = vec![
        vec![mr("prov", "simple-0")],
        vec![mr("primary", "m0"), mr("openrouter", "cheap-other")],
        vec![mr("prov", "complex-0")],
        vec![mr("prov", "reasoning-0")],
    ];
    input.share_costs = weights(&[("primary/m0", 0.30), ("openrouter/cheap-other", 0.01)]);
    input.last_resort_providers = vec!["openrouter".to_string()];
    let d = decide(input);
    assert_eq!(
        d.model.provider, "openrouter",
        "cheapest last-resort different model must win via tier_cost_winner: {:?}",
        d.model
    );
    assert_eq!(d.model.model, "cheap-other");
}

#[test]
fn machine_event_last_resort_providers_parses() {
    let v = json!({
        "version": "1",
        "mode": "enforce",
        "tiers": {
            "SIMPLE": ["prov/simple-0"],
            "MEDIUM": ["primary/m0", "openrouter/m0"],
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
    let ev = |extra: Value| {
        let mut e = json!({
            "type": "prompt", "sessionID": "s", "tMs": now, "contextTokens": 1000,
            "tierProbs": {"simple": 0.1, "medium": 0.8, "complex": 0.05, "reasoning": 0.05},
            "lastRef": {"provider": "primary", "model": "m0"},
            "shareTierGroups": [[], [["primary/m0", "openrouter/m0"]], [], []],
            "shareWeights": {"primary/m0": 0.9, "openrouter/m0": 0.9},
            "shareCosts": {"primary/m0": 0.30, "openrouter/m0": 0.01}
        });
        if let Some(x) = extra.as_object() {
            for (k, val) in x {
                e[k] = val.clone();
            }
        }
        e
    };
    // Present: last-resort loses the grouped pick to pricier primary.
    let mut st = MachineState::default();
    st.on_auto = true;
    let acts = run_step(&mut st, &ev(json!({"lastResortProviders": ["openrouter"]})), &cfg);
    let prov = acts.iter().find_map(|a| {
        a.ref_
            .as_ref()
            .map(|m| m.provider.clone())
            .or_else(|| a.row.as_ref().map(|r| r.model.provider.clone()))
    });
    assert_eq!(
        prov.as_deref(),
        Some("primary"),
        "event lastResortProviders must reach the grouped pick: {acts:?}"
    );
    // Absent: empty default, cheapest (openrouter) wins as before.
    let mut st2 = MachineState::default();
    st2.on_auto = true;
    let acts2 = run_step(&mut st2, &ev(json!({})), &cfg);
    let prov2 = acts2.iter().find_map(|a| {
        a.ref_
            .as_ref()
            .map(|m| m.provider.clone())
            .or_else(|| a.row.as_ref().map(|r| r.model.provider.clone()))
    });
    assert_eq!(
        prov2.as_deref(),
        Some("openrouter"),
        "absent lastResortProviders = empty, cheapest wins: {acts2:?}"
    );
}
