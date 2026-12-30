//! Re-review probes (read-only review scratch copy). Each test prints
//! the actual pick; assertions encode the user rules so a failure is a
//! defect demonstration, not just a print.

use std::collections::HashMap;

use autorouter_core_impl::decide::{decide, Input, TierProbs, TierRankedRow};
use autorouter_core_impl::ModelRef;

fn mr(p: &str, m: &str) -> ModelRef {
    ModelRef { provider: p.to_string(), model: m.to_string(), variant: None, cost_per_1k: Some(1.0) }
}

fn base() -> Input {
    let mut i = Input::default();
    i.tier_probs = Some(TierProbs { simple: Some(0.1), medium: Some(0.8), complex: Some(0.05), reasoning: Some(0.05) });
    i.struggle_threshold = Some(0.35);
    i
}

fn ranked(rows: &[(&str, &str, bool, bool)]) -> Vec<TierRankedRow> {
    rows.iter().enumerate().map(|(pos, (r, class, demoted, banned))| TierRankedRow {
        tier_idx: 1,
        ref_str: r.to_string(),
        ladder_pos: pos,
        class: class.to_string(),
        ecpc: Some(0.1),
        gate_pass: !demoted && !banned,
        demoted: *demoted,
        banned: *banned,
    }).collect()
}

// D1: demoted subscription (spent-ish, below clean gate) ranked AFTER a
// passing payg row (ranking.rs puts demoted group after all passing
// rows, class-major within the group). User rule: included plan with
// allowance before payg. Probe A: ranking puts payg first.
#[test]
fn probe_demoted_sub_after_passing_payg() {
    let mut i = base();
    i.tiers = vec![
        vec![mr("prov", "s0")],
        vec![mr("pa", "m0"), mr("pb", "other")],
        vec![mr("prov", "c0")],
        vec![mr("prov", "r0")],
    ];
    i.share_costs = HashMap::from([("pa/m0".into(), 0.30), ("pb/other".into(), 0.01)]);
    // ranking.rs order: passing payg (group 0) then demoted subscription.
    i.tier_ranked = ranked(&[("pb/other", "payg", false, false), ("pa/m0", "subscription", true, false)]);
    let d = decide(i);
    println!("D1 pick = {}/{}", d.model.provider, d.model.model);
    assert_eq!(d.model.provider, "pa", "demoted-but-allowed plan must still beat payg");
}

// D1b: same but group winner path: head is grouped copy (payg grouped),
// demoted subscription different model ranked after passing payg copy.
#[test]
fn probe_grouped_demoted_challenger() {
    let mut i = base();
    i.tiers = vec![
        vec![mr("prov", "s0")],
        vec![mr("pb", "m0"), mr("pc", "m0"), mr("pa", "other")],
        vec![mr("prov", "c0")],
        vec![mr("prov", "r0")],
    ];
    i.share_tier_groups = vec![vec![], vec![vec!["pb/m0".into(), "pc/m0".into()]], vec![], vec![]];
    i.share_weights = HashMap::from([("pb/m0".into(), 1.0), ("pc/m0".into(), 1.0)]);
    i.share_costs = HashMap::from([("pb/m0".into(), 0.5), ("pc/m0".into(), 0.9), ("pa/other".into(), 0.2)]);
    i.tier_ranked = ranked(&[("pb/m0", "payg", false, false), ("pa/other", "subscription", true, false)]);
    let d = decide(i);
    println!("D1b pick = {}/{}", d.model.provider, d.model.model);
    assert_eq!(d.model.provider, "pa", "demoted plan must beat grouped payg copy");
}

// D2: unpriced plan model loses to priced payg when NO ranking stamped
// (ranking unavailable: no stats/book/allowance). Rules: included-plan
// before payg; unknown cost never free. Stamp a negative share weight
// (subscription-active marker) on the plan but leave its price unknown.
#[test]
fn probe_unpriced_plan_no_ranking() {
    let mut i = base();
    i.tiers = vec![
        vec![mr("prov", "s0")],
        vec![mr("pb", "other"), mr("pa", "m0")],
        vec![mr("prov", "c0")],
        vec![mr("prov", "r0")],
    ];
    // pa is subscription-active (negative weight) but has NO cost entry.
    i.share_weights = HashMap::from([("pa/m0".into(), -0.5), ("pb/other".into(), 1.0)]);
    i.share_costs = HashMap::from([("pb/other".into(), 0.01)]);
    // no tier_ranked at all
    let d = decide(i);
    println!("D2 pick = {}/{}", d.model.provider, d.model.model);
    assert_eq!(d.model.provider, "pa", "unpriced plan with allowance must beat priced payg");
}

// D2b: same with ranking stamped but ranking rows exist only from book
// fallback path giving costs but no ranks? Covered by D2 (no ranks).
// D2c: unpriced plan with ranking present but plan row ranked SECOND
// because unknown-price passing rows rank inside class after priced
// rows of same class only — here payg is different class so plan first.
// sanity: plan first when ranked subscription before payg (b1b vector 3
// shape) — expected pass.
#[test]
fn probe_unpriced_plan_ranked_first() {
    let mut i = base();
    i.tiers = vec![
        vec![mr("prov", "s0")],
        vec![mr("pb", "other"), mr("pa", "m0")],
        vec![mr("prov", "c0")],
        vec![mr("prov", "r0")],
    ];
    i.share_costs = HashMap::from([("pb/other".into(), 0.01)]);
    i.tier_ranked = ranked(&[("pa/m0", "subscription", false, false), ("pb/other", "payg", false, false)]);
    let d = decide(i);
    println!("D2c pick = {}/{}", d.model.provider, d.model.model);
    assert_eq!(d.model.provider, "pa");
}

// D3: usage-skip ban aims at would-be take = old ladder head, but fresh
// ranked pick would have taken a different (cheaper-ranked) model.
// Head pa (low plan <10%) listed first; ranked order puts pb (healthy
// >=25%) first... wait pb healthy is the intended serve. Make the
// ranked winner a THIRD provider pc with NO headroom entry (unknown
// meter, never skipped) priced cheapest, while pa low and pb healthy.
// Rules: near-empty rung yields to healthy rung; unknown never wins
// over healthy by accident? At minimum assert pick is NOT the banned
// head; print actual.
#[test]
fn probe_usage_skip_ranked_winner() {
    let mut i = base();
    i.tiers = vec![
        vec![mr("prov", "s0")],
        vec![mr("pa", "m0"), mr("pb", "other"), mr("pc", "third")],
        vec![mr("prov", "c0")],
        vec![mr("prov", "r0")],
    ];
    i.plan_headroom = HashMap::from([("pa".into(), 0.05), ("pb".into(), 0.90)]);
    // pc has no headroom entry (stale/unknown meter).
    i.share_costs = HashMap::from([("pa/m0".into(), 0.30), ("pb/other".into(), 0.20), ("pc/third".into(), 0.01)]);
    i.tier_ranked = ranked(&[
        ("pc/third", "payg", false, false),
        ("pb/other", "payg", false, false),
        ("pa/m0", "subscription", false, false),
    ]);
    let d = decide(i);
    println!("D3 pick = {}/{} cause={:?}", d.model.provider, d.model.model, d.cause);
    assert_eq!(d.model.provider, "pb", "usage skip must land on the healthy rung, not ranked pc");
}

// D4: banned ranked rows in the resolved tier + a pricier payg model in
// the SAME tier: spent plan must fall to payg, never serve banned.
#[test]
fn probe_all_banned_single_model() {
    let mut i = base();
    i.tiers = vec![
        vec![mr("prov", "s0")],
        vec![mr("pa", "m0"), mr("pb", "other")],
        vec![mr("prov", "c0")],
        vec![mr("prov", "r0")],
    ];
    i.share_costs = HashMap::from([("pa/m0".into(), 0.05), ("pb/other".into(), 0.99)]);
    i.tier_ranked = ranked(&[("pb/other", "payg", false, false), ("pa/m0", "subscription", false, true)]);
    let d = decide(i);
    println!("D4 pick = {}/{}", d.model.provider, d.model.model);
    assert_eq!(d.model.provider, "pb", "banned spent plan must fall to payg in same tier");
}

// D5: keyword/escalation tier + ranking from a DIFFERENT tier stamped
// (server stamps all tiers; decide filters by resolved tier). Probe:
// prompt keyword forces REASONING tier; ranked rows for MEDIUM say
// cheap pb first; reasoning ladder has only pa. Must pick pa.
#[test]
fn probe_keyword_tier_ranking_filter() {
    let mut i = base();
    i.tiers = vec![
        vec![mr("prov", "s0")],
        vec![mr("pb", "other"), mr("pa", "m0")],
        vec![mr("prov", "c0")],
        vec![mr("pa", "deep")],
    ];
    i.prompt = Some("please escalate reasoning now".to_string());
    i.share_costs = HashMap::from([("pb/other".into(), 0.01), ("pa/m0".into(), 0.30), ("pa/deep".into(), 0.30)]);
    // MEDIUM rows (tier_idx 1) would pick pb, but keyword resolves tier 3.
    i.tier_ranked = ranked(&[("pb/other", "payg", false, false), ("pa/m0", "payg", false, false)]);
    let d = decide(i);
    println!("D5 pick = {}/{} cause={:?}", d.model.provider, d.model.model, d.cause);
    assert_eq!(d.model.model, "deep", "keyword tier must not be overridden by MEDIUM ranking");
}

// D6: warm pin in the SAME tier as the ranking: pin must ride over a
// cheaper ranked rival (stickiness beats cheapest-first while TTL
// lives). Pin pa/m0 listed first; ranked order puts pb/other first.
#[test]
fn probe_warm_pin_holds_over_ranking() {
    let mut i = base();
    i.tiers = vec![
        vec![mr("prov", "s0")],
        vec![mr("pa", "m0"), mr("pb", "other")],
        vec![mr("prov", "c0")],
        vec![mr("prov", "r0")],
    ];
    i.pin = Some(autorouter_core_impl::Pin { provider: "pa".into(), model: "m0".into(), variant: None });
    i.ttl_cold = false;
    i.share_costs = HashMap::from([("pb/other".into(), 0.01), ("pa/m0".into(), 0.30)]);
    i.tier_ranked = ranked(&[("pb/other", "payg", false, false), ("pa/m0", "payg", false, false)]);
    let d = decide(i);
    println!("D6 pick = {}/{}", d.model.provider, d.model.model);
    assert_eq!(d.model.provider, "pa", "warm pin must ride over cheaper ranked model");
}
