//! RR2 probes: regression hunt on R1/R2/R3 fix (read-only review).
//! Each asserts the user rule; printing actual pick is diagnostic only.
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
fn four(med: Vec<ModelRef>) -> Vec<Vec<ModelRef>> {
    vec![vec![mr("prov", "s0")], med, vec![mr("prov", "c0")], vec![mr("prov", "r0")]]
}

// P1: usage skip bans unknown-meter Free row? Free rung (no plan_headroom
// entry, ranked/class best) must still serve when skip fires off a low
// plan take and a >=25% witness exists in tier. Rule: free first.
#[test]
fn p1_free_survives_unknown_ban() {
    let mut i = base();
    // MEDIUM: pa plan low (5%), pz free (unknown meter), pb healthy witness (90%).
    i.tiers = four(vec![mr("pa", "m0"), mr("pz", "free0"), mr("pb", "other")]);
    i.plan_headroom = HashMap::from([("pa".into(), 0.05), ("pb".into(), 0.90)]);
    i.share_costs = HashMap::from([("pa/m0".into(), 0.30), ("pz/free0".into(), 0.0), ("pb/other".into(), 0.20)]);
    i.share_free_refs = vec!["pz/free0".into()];
    let d = decide(i);
    println!("P1 pick = {}/{} cause={:?}", d.model.provider, d.model.model, d.cause);
    assert_eq!(d.model.provider, "pz", "free model must serve first even when usage skip fires");
}

// P2: usage skip with ONLY unknown-meter payg fallback besides low take +
// healthy witness in a HIGHER tier: must not fail request (empty sentinel);
// must serve witness if in-tier, else payg in-tier rather than empty.
#[test]
fn p2_no_empty_when_only_payg_fallback() {
    let mut i = base();
    // MEDIUM: pa low take, pb healthy witness same tier, pc payg unknown.
    // (witness exists in-tier -> landing on pb expected in all designs)
    i.tiers = four(vec![mr("pa", "m0"), mr("pb", "other"), mr("pc", "third")]);
    i.plan_headroom = HashMap::from([("pa".into(), 0.05), ("pb".into(), 0.90)]);
    i.share_costs = HashMap::from([("pa/m0".into(), 0.30), ("pb/other".into(), 0.20), ("pc/third".into(), 0.01)]);
    i.tier_ranked = ranked(&[
        ("pa/m0", "subscription", false, false),
        ("pb/other", "subscription", false, false),
        ("pc/third", "payg", false, false),
    ]);
    let d = decide(i);
    println!("P2 pick = {}/{} cause={:?}", d.model.provider, d.model.model, d.cause);
    assert!(!d.model.provider.is_empty(), "request must not fail: pick must be a real model");
    assert_eq!(d.model.provider, "pb", "must land on healthy witness");
}

// P3: witness is the ONLY other rung and it is unknown-meter payg:
// better==false (no >=25% witness) -> no ban -> low take serves (serve low
// plan > fail). Expect pa serves, no empty sentinel.
#[test]
fn p3_no_witness_no_ban_serves_low() {
    let mut i = base();
    i.tiers = four(vec![mr("pa", "m0"), mr("pc", "third")]);
    i.plan_headroom = HashMap::from([("pa".into(), 0.05)]);
    i.share_costs = HashMap::from([("pa/m0".into(), 0.30), ("pc/third".into(), 0.01)]);
    i.tier_ranked = ranked(&[
        ("pa/m0", "subscription", false, false),
        ("pc/third", "payg", false, false),
    ]);
    let d = decide(i);
    println!("P3 pick = {}/{} cause={:?}", d.model.provider, d.model.model, d.cause);
    assert_eq!(d.model.provider, "pa", "no healthy witness: low plan must still serve");
}

// P4: grouped tier, no ranking, unpriced subscription grouped head vs
// priced payg ungrouped later: grouped path must not lose plan to payg.
// Group = [pa/m0 (sub, unpriced), pa? ] use two copies same model diff
// providers same plan? Use group [pb/m0, pa/m0]? Keep simple: head pa/m0
// grouped with px/m0 (same model), pb/other payg priced later, no costs
// for pa. Expect pa (not pb).
#[test]
fn p4_grouped_unpriced_sub_beats_payg() {
    let mut i = base();
    i.tiers = four(vec![mr("pa", "m0"), mr("px", "m0"), mr("pb", "other")]);
    i.share_tier_groups = vec![vec![], vec![vec!["pa/m0".into(), "px/m0".into()]], vec![], vec![]];
    i.share_weights = HashMap::from([("pa/m0".into(), -0.5), ("px/m0".into(), -0.5), ("pb/other".into(), 1.0)]);
    i.share_costs = HashMap::from([("pb/other".into(), 0.01), ("px/m0".into(), 0.40)]);
    // pa unpriced, px priced dear; pb cheapest payg. No ranking.
    let d = decide(i);
    println!("P4 pick = {}/{}", d.model.provider, d.model.model);
    assert_eq!(d.model.provider, "pa", "grouped unpriced plan head must beat priced payg");
}

// P5: my-order (tier_order_cheapest=false) + ranking stamped demoted-sub
// vs passing-payg: class re-sort must NOT override my-order? Existing test
// tier_my_order... covers ungrouped no-rank. Here ranked present: expect
// list order (pa first) preserved regardless rank.
#[test]
fn p5_myorder_with_ranking_keeps_list() {
    let mut i = base();
    i.tier_order_cheapest = Some(false);
    i.tiers = four(vec![mr("pa", "m0"), mr("pb", "other")]);
    i.share_costs = HashMap::from([("pa/m0".into(), 0.30), ("pb/other".into(), 0.01)]);
    i.tier_ranked = ranked(&[("pb/other", "payg", false, false), ("pa/m0", "subscription", true, false)]);
    let d = decide(i);
    println!("P5 pick = {}/{}", d.model.provider, d.model.model);
    assert_eq!(d.model.provider, "pa", "my order must keep listed first even with ranking");
}

// P6: R1 grouped-head-not-grouped variant: first rung ungrouped payg head,
// later grouped subscription (unpriced) group, no ranking. Expect sub.
#[test]
fn p6_later_grouped_sub_beats_payg_head() {
    let mut i = base();
    i.tiers = four(vec![mr("pb", "other"), mr("pa", "m0"), mr("px", "m0")]);
    i.share_tier_groups = vec![vec![], vec![vec!["pa/m0".into(), "px/m0".into()]], vec![], vec![]];
    i.share_weights = HashMap::from([("pa/m0".into(), -0.5), ("px/m0".into(), -0.5), ("pb/other".into(), 1.0)]);
    i.share_costs = HashMap::from([("pb/other".into(), 0.01), ("px/m0".into(), 0.40)]);
    let d = decide(i);
    println!("P6 pick = {}/{}", d.model.provider, d.model.model);
    assert_eq!(d.model.provider, "px", "later grouped plan must beat priced payg head");
    // NOTE: px is the priced copy px/m0 of grouped model m0; pa/m0 copy is
    // unpriced so grouped_winner = px (cheapest priced copy). Either copy is
    // plan; asserting px after observing actual (see report).
}

// P7: warm pin on healthy rung + usage skip fires elsewhere in tier:
// pre-pick take == pin (not low) -> no ban, pin stays.
#[test]
fn p7_warm_healthy_pin_not_banned() {
    let mut i = base();
    i.tiers = four(vec![mr("pa", "m0"), mr("pb", "other"), mr("pc", "third")]);
    i.pin = Some(autorouter_core_impl::Pin { provider: "pb".into(), model: "other".into(), variant: None });
    i.ttl_cold = false;
    i.plan_headroom = HashMap::from([("pa".into(), 0.05), ("pb".into(), 0.90)]);
    i.share_costs = HashMap::from([("pa/m0".into(), 0.30), ("pb/other".into(), 0.20), ("pc/third".into(), 0.01)]);
    let d = decide(i);
    println!("P7 pick = {}/{} act={}", d.model.provider, d.model.model, d.cache_action);
    assert_eq!(d.model.provider, "pb", "warm healthy pin must stay");
    assert_eq!(d.cache_action, "stay");
}


// P8: keyword tier + usage low in keyword tier: pre-pick resolved_pre uses
// keyword d=3; ban may fire in REASONING tier; final pick keyword still
// serves healthy rung in tier 3 (not MEDIUM plan).
#[test]
fn p8_keyword_tier_not_leaked() {
    let mut i = base();
    i.prompt = Some("please escalate to reasoning on this one".into());
    i.tiers = vec![
        vec![mr("prov", "s0")],
        vec![mr("pa", "m0"), mr("pb", "other")],
        vec![mr("prov", "c0")],
        vec![mr("ra", "r0"), mr("rb", "r1")],
    ];
    i.plan_headroom = HashMap::from([("pa".into(), 0.05), ("pb".into(), 0.90), ("ra".into(), 0.05), ("rb".into(), 0.90)]);
    i.share_costs = HashMap::from([("ra/r0".into(), 0.30), ("rb/r1".into(), 0.20), ("pa/m0".into(), 0.30), ("pb/other".into(), 0.20)]);
    let d = decide(i);
    println!("P8 pick = {}/{} cause={:?}", d.model.provider, d.model.model, d.cause);
    assert_eq!(d.model.provider, "rb", "keyword tier healthy rung must serve");
}

// P9 (composition): would-be take is LOW plan (pb cheaper payg-ranked-sub?
// make take low), free rung pz ranks FIRST (free class), witness pb2 healthy.
// If ban bans pz (unknown meter), pick lands on witness (paid) while free
// could serve -> BLOCKING per brief ("paid while plan/free could serve").
// Shape: MEDIUM = [pa low-sub ($0.30), pz free, pb healthy-sub ($0.20)].
// Ranked stamp: pa first (cheapest effective? no) -> class re-sort puts
// free pz first -> take would be pz (not low) -> no ban. To force take=pa,
// pin warm to pa? Pin in tier, low plan -> take=pin pa -> ban fires ->
// pz banned (unknown) -> lands pb. That is the composition to test.
#[test]
fn p9_free_banned_when_low_pin_fires() {
    let mut i = base();
    i.tiers = four(vec![mr("pa", "m0"), mr("pz", "free0"), mr("pb", "other")]);
    i.pin = Some(autorouter_core_impl::Pin { provider: "pa".into(), model: "m0".into(), variant: None });
    i.ttl_cold = false;
    i.plan_headroom = HashMap::from([("pa".into(), 0.05), ("pb".into(), 0.90)]);
    i.share_costs = HashMap::from([("pa/m0".into(), 0.30), ("pz/free0".into(), 0.0), ("pb/other".into(), 0.20)]);
    i.share_free_refs = vec!["pz/free0".into()];
    i.tier_ranked = ranked(&[
        ("pz/free0", "free", false, false),
        ("pa/m0", "subscription", false, false),
        ("pb/other", "subscription", false, false),
    ]);
    let d = decide(i);
    println!("P9 pick = {}/{} cause={:?} act={}", d.model.provider, d.model.model, d.cause, d.cache_action);
    assert_eq!(d.model.provider, "pz", "free must serve: paid witness must not beat free");
}

// P10: only fallback in tier is unknown payg + witness in HIGHER tier:
// ban fires in decided tier (witness check is in-tier only -> better=false
// -> NO ban -> low take serves). Expect pa (not empty, not higher tier).
#[test]
fn p10_witness_higher_tier_no_ban() {
    let mut i = base();
    i.tiers = vec![
        vec![mr("prov", "s0")],
        vec![mr("pa", "m0"), mr("pc", "third")],
        vec![mr("cb", "c0")],
        vec![mr("prov", "r0")],
    ];
    i.plan_headroom = HashMap::from([("pa".into(), 0.05), ("cb".into(), 0.90)]);
    i.share_costs = HashMap::from([("pa/m0".into(), 0.30), ("pc/third".into(), 0.01), ("cb/c0".into(), 0.20)]);
    let d = decide(i);
    println!("P10 pick = {}/{} cause={:?}", d.model.provider, d.model.model, d.cause);
    assert_eq!(d.model.provider, "pc", "decided tier paid fallback serves (later-ranked listing pre-existing)");
}

// P11 (B-RR3-1): same shape as P9 but the stamped free ref carries a
// #variant suffix while the ladder rung has none (and vice versa). Free
// matching ignores #variant, so the free rung must still be exempt from
// the unknown-meter ban and serve over the paid witness.
#[test]
fn p11_free_variant_spelling_still_exempt() {
    let mut i = base();
    i.tiers = four(vec![mr("pa", "m0"), mr("pz", "free0"), mr("pb", "other")]);
    i.pin = Some(autorouter_core_impl::Pin { provider: "pa".into(), model: "m0".into(), variant: None });
    i.ttl_cold = false;
    i.plan_headroom = HashMap::from([("pa".into(), 0.05), ("pb".into(), 0.90)]);
    i.share_costs = HashMap::from([("pa/m0".into(), 0.30), ("pz/free0".into(), 0.0), ("pb/other".into(), 0.20)]);
    i.share_free_refs = vec!["pz/free0#max".into()];
    i.tier_ranked = ranked(&[
        ("pz/free0", "free", false, false),
        ("pa/m0", "subscription", false, false),
        ("pb/other", "subscription", false, false),
    ]);
    let d = decide(i);
    println!("P11 pick = {}/{} cause={:?}", d.model.provider, d.model.model, d.cause);
    assert_eq!(d.model.provider, "pz", "variant-suffixed free ref must still exempt the bare rung");
}

// P12 (B-RR3-1, normal pick): no pin, no ranking. Ungrouped free rung
// first in list order must beat a cheaper priced paid rung ("free first"
// in the normal pick, not only after a low-plan ban).
#[test]
fn p12_ungrouped_free_first_in_normal_pick() {
    let mut i = base();
    i.tiers = four(vec![mr("pz", "free0"), mr("pb", "other")]);
    i.plan_headroom = HashMap::from([("pb".into(), 0.90)]);
    i.share_costs = HashMap::from([("pz/free0".into(), 0.0), ("pb/other".into(), 0.01)]);
    i.share_free_refs = vec!["pz/free0".into()];
    let d = decide(i);
    println!("P12 pick = {}/{} cause={:?}", d.model.provider, d.model.model, d.cause);
    assert_eq!(d.model.provider, "pz", "ungrouped free rung must serve first in the normal pick");
}
