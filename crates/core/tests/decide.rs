use autorouter_core_impl::decide::decide;
use autorouter_core_impl::{decide_json, Cause, Input, Mechanical, ModelRef, Pin, TierProbs};

fn mr(provider: &str, model: &str, variant: Option<&str>, cost: Option<f64>) -> ModelRef {
    ModelRef {
        provider: provider.to_string(),
        model: model.to_string(),
        variant: variant.map(str::to_string),
        cost_per_1k: cost,
    }
}

/// [SIMPLE, MEDIUM, COMPLEX, REASONING]; MEDIUM ladder: effort rungs of one
/// model (low, high) before a pricier different model.
fn tiers() -> Vec<Vec<ModelRef>> {
    vec![
        vec![
            mr("prov", "simple-0", Some("low"), Some(0.5)),
            mr("prov", "simple-0", Some("high"), Some(0.8)),
        ],
        vec![
            mr("prov", "medium-0", Some("low"), Some(1.0)),
            mr("prov", "medium-0", Some("high"), Some(1.5)),
            mr("prov2", "medium-pricey", None, Some(3.0)),
        ],
        vec![mr("prov", "complex-0", None, Some(4.0))],
        vec![mr("prov", "reasoning-0", Some("high"), Some(8.0))],
    ]
}

fn base() -> Input {
    Input {
        tier_probs: None,
        struggle_noul: 0.0,
        mechanical: Mechanical::default(),
        pin: None,
        prompt: None,
        context_tokens: 0,
        ttl_cold: false,
        struggle_threshold: None,
        unavailable: None,
        tiers: tiers(),
        share_tier_groups: Vec::new(),
        share_weights: std::collections::HashMap::new(),
        share_costs: std::collections::HashMap::new(),
        pin_last_use_cold: None,
        share_free_refs: Vec::new(),
        share_counters: std::collections::HashMap::new(),
        share_served: std::collections::HashMap::new(),
        pin_warm: None,
        pin_near_empty: None,
        plan_headroom: std::collections::HashMap::new(),
        unchecked_providers: Vec::new(),
        last_resort_providers: Vec::new(),
        switch_away: None,
        tier_order_cheapest: None,
        tier_ranked: Vec::new(),
    }
}

fn probs(simple: f64, medium: f64, complex: f64, reasoning: f64) -> Option<TierProbs> {
    Some(TierProbs {
        simple: Some(simple),
        medium: Some(medium),
        complex: Some(complex),
        reasoning: Some(reasoning),
    })
}

fn pin_of(m: &ModelRef) -> Pin {
    Pin {
        provider: m.provider.clone(),
        model: m.model.clone(),
        variant: m.variant.clone(),
    }
}

#[test]
fn argmax_tier_choice_medium_first_member() {
    let mut i = base();
    i.tier_probs = probs(0.2, 0.7, 0.08, 0.02);
    let d = decide(i);
    assert_eq!(d.model, tiers()[1][0]);
    assert_eq!(d.cause, Cause::JeV);
    assert_eq!(d.cache_action, "switch");
}

#[test]
fn keyword_override_escalate_to_reasoning() {
    let mut i = base();
    i.tier_probs = probs(0.9, 0.05, 0.03, 0.02);
    i.prompt = Some("please escalate to reasoning on this one".into());
    let d = decide(i);
    assert_eq!(d.model, tiers()[3][0]);
    assert_eq!(d.cause, Cause::Keyword);
}

#[test]
fn keyword_override_all_spellings() {
    for text in ["escalate reasoning", "ESCALATE_REASONING now", "Escalate To Reasoning"] {
        let mut i = base();
        i.tier_probs = probs(0.9, 0.05, 0.03, 0.02);
        i.prompt = Some(text.into());
        let d = decide(i);
        assert_eq!(d.model, tiers()[3][0], "prompt: {text}");
        assert_eq!(d.cause, Cause::Keyword, "prompt: {text}");
    }
}

#[test]
fn escalation_repeat_count_bumps_one_tier() {
    let mut i = base();
    i.tier_probs = probs(0.1, 0.8, 0.05, 0.05);
    i.mechanical.repeat_count = 3;
    let d = decide(i);
    assert_eq!(d.model, tiers()[2][0]);
    assert_eq!(d.cause, Cause::Escalate);
}

#[test]
fn escalation_fail_count_bumps_one_tier() {
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.mechanical.fail_count = 3;
    let d = decide(i);
    assert_eq!(d.model, tiers()[1][0]);
    assert_eq!(d.cause, Cause::Escalate);
}

#[test]
fn escalation_edit_fail_loop_bumps_one_tier() {
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.mechanical.edit_fail_loop = true;
    let d = decide(i);
    assert_eq!(d.model, tiers()[1][0]);
    assert_eq!(d.cause, Cause::Escalate);
}

#[test]
fn graded_repeat_count_bumps_one_tier() {
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.mechanical.graded_repeat_count = 3;
    let d = decide(i);
    assert_eq!(d.model, tiers()[1][0]);
    assert_eq!(d.cause, Cause::Escalate);
}

#[test]
fn graded_repeat_count_two_does_not_escalate() {
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.mechanical.graded_repeat_count = 2;
    let d = decide(i);
    assert_eq!(d.model, tiers()[0][0]);
    assert_eq!(d.cause, Cause::JeV);
}

#[test]
fn struggle_noul_above_jev_floor_escalates_with_fail() {
    // Reverted default 0.35 (review section 6): 0.88 + 1 fail escalates.
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.struggle_noul = 0.88;
    i.mechanical.fail_count = 1;
    let d = decide(i);
    assert_eq!(d.model, tiers()[1][0]);
    assert_eq!(d.cause, Cause::Escalate);
}

#[test]
fn struggle_with_failure_escalates_at_threshold() {
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.struggle_noul = 0.35;
    i.mechanical.fail_count = 1;
    let d = decide(i);
    assert_eq!(d.model, tiers()[1][0]);
    assert_eq!(d.cause, Cause::Escalate);
}

#[test]
fn struggle_without_failure_does_not_escalate() {
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.struggle_noul = 0.95;
    let d = decide(i);
    assert_eq!(d.model, tiers()[0][0]);
    assert_eq!(d.cause, Cause::JeV);
}

#[test]
fn escalation_capped_one_tier_per_turn() {
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.mechanical.repeat_count = 9;
    i.mechanical.fail_count = 9;
    i.mechanical.edit_fail_loop = true;
    i.struggle_noul = 0.9;
    let d = decide(i);
    assert_eq!(d.model, tiers()[1][0]);
    assert_eq!(d.cause, Cause::Escalate);
}

#[test]
fn escalation_at_top_tier_stays() {
    let mut i = base();
    i.tier_probs = probs(0.01, 0.01, 0.02, 0.96);
    i.mechanical.repeat_count = 9;
    let d = decide(i);
    assert_eq!(d.model, tiers()[3][0]);
    assert_eq!(d.cause, Cause::JeV);
}

#[test]
fn deescalation_only_when_ttl_cold() {
    let t = tiers();
    // Warm: pin (COMPLEX) above desired (SIMPLE) must be kept.
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.pin = Some(pin_of(&t[2][0]));
    i.ttl_cold = false;
    let d = decide(i);
    assert_eq!(d.model, t[2][0]);
    assert_eq!(d.cache_action, "stay");
    // Cold: drop to desired tier.
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.pin = Some(pin_of(&t[2][0]));
    i.ttl_cold = true;
    let d = decide(i);
    assert_eq!(d.model, t[0][0]);
    assert_eq!(d.cause, Cause::Deescalate);
    assert_eq!(d.cache_action, "switch");
}

#[test]
fn stay_when_pin_matches_and_cache_warm() {
    let t = tiers();
    let mut i = base();
    i.tier_probs = probs(0.1, 0.8, 0.05, 0.05);
    i.pin = Some(pin_of(&t[1][0]));
    let d = decide(i);
    assert_eq!(d.model, t[1][0]);
    assert_eq!(d.cache_action, "stay");
    assert_eq!(d.cause, Cause::JeV);
}

#[test]
fn no_a_b_a_inside_ttl_warm_pin_stays_repeatedly() {
    let t = tiers();
    for _ in 0..2 {
        let mut i = base();
        i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
        i.pin = Some(pin_of(&t[2][0]));
        i.ttl_cold = false;
        let d = decide(i);
        assert_eq!(d.model, t[2][0]);
    }
}

#[test]
fn effort_rung_before_pricier_model_same_provider_model() {
    // Pin is a variant of the same provider/model that desired tier lists at
    // rung 0 (low); walk must pick that rung, not the pricier rung 2.
    let mut i = base();
    i.tier_probs = probs(0.1, 0.8, 0.05, 0.05);
    i.pin = Some(Pin {
        provider: "prov".into(),
        model: "medium-0".into(),
        variant: Some("xhigh".into()),
    });
    let d = decide(i);
    assert_eq!(d.model, tiers()[1][0]);
    assert_eq!(d.cache_action, "switch");
}

#[test]
fn heuristic_fallback_picks_pin_tier_or_medium() {
    let t = tiers();
    // No probs, pin in COMPLEX -> stay on pin tier.
    let mut i = base();
    i.pin = Some(pin_of(&t[2][0]));
    let d = decide(i.clone());
    assert_eq!(d.model, t[2][0]);
    assert_eq!(d.cause, Cause::Heuristic);
    assert_eq!(d.cache_action, "stay");
    // All-None probs behaves like no probs.
    let mut i2 = base();
    i2.tier_probs = Some(TierProbs {
        simple: None,
        medium: None,
        complex: None,
        reasoning: None,
    });
    let d = decide(i2);
    assert_eq!(d.model, t[1][0]);
    assert_eq!(d.cause, Cause::Heuristic);
    // No probs, no pin -> MEDIUM.
    let d = decide(base());
    assert_eq!(d.model, t[1][0]);
    assert_eq!(d.cause, Cause::Heuristic);
}

#[test]
fn empty_tiers_does_not_panic() {
    let t = tiers();
    let mut i = base();
    i.tiers = vec![vec![], vec![], vec![], vec![]];
    i.pin = Some(pin_of(&t[1][0]));
    let d = decide(i);
    assert_eq!(d.model, t[1][0]);
    assert_eq!(d.cache_action, "stay");

    let mut i = base();
    i.tiers = vec![];
    let d = decide(i);
    assert_eq!(d.model.provider, "");
    assert_eq!(d.model.model, "");
    assert_eq!(d.est_cost, 0.0);
}

#[test]
fn est_cost_uses_cost_per_1k_and_context_tokens() {
    let mut i = base();
    i.tier_probs = probs(0.1, 0.8, 0.05, 0.05);
    i.context_tokens = 100_000;
    let d = decide(i);
    // MEDIUM rung 0: cost_per_1k = 1.0 -> 1.0 * 100k/1000 = 100.0
    assert!((d.est_cost - 100.0).abs() < 1e-9, "est_cost={}", d.est_cost);
}

#[test]
fn empty_desired_tier_clamps_to_nearest_available() {
    let mut i = base();
    i.tiers = vec![
        vec![mr("prov", "simple-0", Some("low"), Some(0.5))],
        vec![mr("prov", "medium-0", Some("low"), Some(1.0))],
        vec![],
        vec![mr("prov", "reasoning-0", Some("high"), Some(8.0))],
    ];
    i.tier_probs = probs(0.05, 0.05, 0.8, 0.1); // COMPLEX empty -> MEDIUM
    let d = decide(i);
    assert_eq!(d.model.model, "medium-0");
}

#[test]
fn decide_json_accepts_nulls_and_missing_fields() {
    let json = r#"{"tierProbs":{"simple":0.2,"medium":0.7,"complex":0.08,"reasoning":0.02},
        "struggleNoul":0,"mechanical":{"repeatCount":0,"failCount":0,"editFailLoop":false},
        "pin":null,"prompt":null,"contextTokens":100000,"ttlCold":false,
        "tiers":[[{"provider":"prov","model":"simple-0","variant":"low","costPer1k":0.5}],
                  [{"provider":"prov","model":"medium-0","variant":"low","costPer1k":1.0}],
                  [{"provider":"prov","model":"complex-0","variant":null}],
                  [{"provider":"prov","model":"reasoning-0","variant":"high"}]]}"#;
    let out = decide_json(json.to_string()).expect("decide_json");
    assert!(out.contains(r#""model":"medium-0""#), "out={out}");
    assert!(out.contains(r#""cause":"JeV""#), "out={out}");
    assert!(out.contains(r#""cacheAction":"switch""#), "out={out}");
    assert!(out.contains(r#""estCost":100.0"#), "out={out}");
    // Highest tier's first member has no costPer1k here => baseline 0.0.
    assert!(out.contains(r#""baselineCost":0.0"#), "out={out}");
}

// --- Review-fix reproductions (0.2.0). These build their inputs through
// decide_json so they compile against 0.1.0 and fail on the behaviour. ---

const TIERS_JSON: &str = r#"[[{"provider":"prov","model":"simple-0","variant":"low","costPer1k":0.5},{"provider":"prov","model":"simple-0","variant":"high","costPer1k":0.8}],[{"provider":"prov","model":"medium-0","variant":"low","costPer1k":1.0},{"provider":"prov","model":"medium-0","variant":"high","costPer1k":1.5},{"provider":"prov2","model":"medium-pricey","variant":null,"costPer1k":3.0}],[{"provider":"prov","model":"complex-0","variant":null,"costPer1k":4.0}],[{"provider":"prov","model":"reasoning-0","variant":"high","costPer1k":8.0}]]"#;

struct JIn<'a> {
    probs: &'a str,
    noul: f64,
    fail: u32,
    pin: &'a str,
    ttl_cold: bool,
    ctx: u32,
    threshold: Option<f64>,
    unavailable: Option<&'a str>,
}

impl Default for JIn<'_> {
    fn default() -> Self {
        Self {
            probs: r#"{"simple":0.1,"medium":0.8,"complex":0.05,"reasoning":0.05}"#,
            noul: 0.0,
            fail: 0,
            pin: "null",
            ttl_cold: false,
            ctx: 100_000,
            threshold: None,
            unavailable: None,
        }
    }
}

fn jrun(o: JIn) -> String {
    let threshold = o
        .threshold
        .map(|t| format!(r#","struggleThreshold":{t}"#))
        .unwrap_or_default();
    let unavailable = o
        .unavailable
        .map(|u| format!(r#","unavailable":{u}"#))
        .unwrap_or_default();
    let json = format!(
        r#"{{"tierProbs":{},"struggleNoul":{},"mechanical":{{"repeatCount":0,"failCount":{},"editFailLoop":false}},"pin":{},"prompt":null,"contextTokens":{},"ttlCold":{},"tiers":{TIERS_JSON}{threshold}{unavailable}}}"#,
        o.probs, o.noul, o.fail, o.pin, o.ctx, o.ttl_cold,
    );
    decide_json(json).expect("decide_json")
}

#[test]
fn custom_struggle_threshold_low_escalates() {
    let mut o = JIn::default();
    o.probs = r#"{"simple":0.8,"medium":0.1,"complex":0.05,"reasoning":0.05}"#;
    o.noul = 0.2;
    o.fail = 1;
    o.threshold = Some(0.1);
    let out = jrun(o);
    assert!(out.contains(r#""cause":"Escalate""#), "out={out}");
    assert!(out.contains(r#""model":"medium-0""#), "out={out}");
}

#[test]
fn custom_struggle_threshold_high_suppresses_escalation() {
    let mut o = JIn::default();
    o.probs = r#"{"simple":0.8,"medium":0.1,"complex":0.05,"reasoning":0.05}"#;
    o.noul = 0.5;
    o.fail = 1;
    o.threshold = Some(0.9);
    let out = jrun(o);
    assert!(out.contains(r#""cause":"JeV""#), "out={out}");
    assert!(out.contains(r#""model":"simple-0""#), "out={out}");
}

#[test]
fn unavailable_first_member_skipped_in_ladder() {
    let mut o = JIn::default(); // MEDIUM desired
    o.unavailable = Some(r#"[{"provider":"prov","model":"medium-0","variant":"low"}]"#);
    let out = jrun(o);
    assert!(out.contains(r#""model":"medium-0""#), "out={out}");
    assert!(out.contains(r#""variant":"high""#), "out={out}");
}

#[test]
fn unavailable_no_variant_entry_bans_every_variant_of_model() {
    let mut o = JIn::default();
    o.unavailable = Some(r#"[{"provider":"prov","model":"medium-0"}]"#);
    let out = jrun(o);
    assert!(out.contains(r#""model":"medium-pricey""#), "out={out}");
}

#[test]
fn unavailable_pin_never_stays() {
    let mut o = JIn::default();
    o.pin = r#"{"provider":"prov","model":"medium-0","variant":"low"}"#;
    o.unavailable = Some(r#"[{"provider":"prov","model":"medium-0","variant":"low"}]"#);
    let out = jrun(o);
    assert!(out.contains(r#""variant":"high""#), "out={out}");
    assert!(out.contains(r#""cacheAction":"switch""#), "out={out}");
}

#[test]
fn unavailable_warm_pin_above_desired_is_not_kept() {
    let mut o = JIn::default();
    o.probs = r#"{"simple":0.8,"medium":0.1,"complex":0.05,"reasoning":0.05}"#;
    o.pin = r#"{"provider":"prov","model":"complex-0","variant":null}"#;
    o.unavailable = Some(r#"[{"provider":"prov","model":"complex-0"}]"#);
    let out = jrun(o);
    assert!(out.contains(r#""model":"simple-0""#), "out={out}");
    assert!(out.contains(r#""cacheAction":"switch""#), "out={out}");
}

#[test]
fn unavailable_whole_tier_uses_next_higher() {
    let mut o = JIn::default(); // MEDIUM desired, whole tier banned
    o.unavailable = Some(
        r#"[{"provider":"prov","model":"medium-0"},{"provider":"prov2","model":"medium-pricey"}]"#,
    );
    let out = jrun(o);
    assert!(out.contains(r#""model":"complex-0""#), "out={out}");
}

#[test]
fn unavailable_whole_tier_uses_nearest_lower_when_no_higher_available() {
    let mut o = JIn::default();
    o.probs = r#"{"simple":0.05,"medium":0.05,"complex":0.8,"reasoning":0.1}"#;
    // COMPLEX desired and banned; REASONING (higher) also banned -> MEDIUM.
    o.unavailable = Some(r#"[{"provider":"prov","model":"complex-0"},{"provider":"prov","model":"reasoning-0"}]"#);
    let out = jrun(o);
    assert!(out.contains(r#""model":"medium-0""#), "out={out}");
}

#[test]
fn nothing_available_returns_empty_model_sentinel() {
    let mut o = JIn::default();
    o.unavailable = Some(
        r#"[{"provider":"prov","model":"simple-0"},{"provider":"prov","model":"medium-0"},{"provider":"prov2","model":"medium-pricey"},{"provider":"prov","model":"complex-0"},{"provider":"prov","model":"reasoning-0"}]"#,
    );
    let out = jrun(o);
    assert!(out.contains(r#""provider":"","model":"""#), "out={out}");
    assert!(out.contains(r#""cacheAction":"switch""#), "out={out}");
    assert!(out.contains(r#""estCost":0.0"#), "out={out}");
}

#[test]
fn baseline_cost_uses_highest_tier_first_member_price() {
    let o = JIn::default(); // picks medium-0 low (est 100), highest tier first member cost 8.0
    let out = jrun(o);
    assert!(out.contains(r#""baselineCost":800.0"#), "out={out}");
    assert!(out.contains(r#""estCost":100.0"#), "out={out}");
}

#[test]
fn baseline_cost_zero_when_highest_tier_first_member_has_no_price() {
    let json = r#"{"tierProbs":{"simple":0.1,"medium":0.8,"complex":0.05,"reasoning":0.05},
        "struggleNoul":0,"mechanical":{"repeatCount":0,"failCount":0,"editFailLoop":false},
        "pin":null,"prompt":null,"contextTokens":100000,"ttlCold":false,
        "tiers":[[{"provider":"prov","model":"simple-0","variant":"low","costPer1k":0.5}],
                  [{"provider":"prov","model":"medium-0","variant":"low","costPer1k":1.0}],
                  [{"provider":"prov","model":"complex-0","variant":null}],
                  [{"provider":"prov","model":"reasoning-0","variant":"high"}]]}"#;
    let out = decide_json(json.to_string()).expect("decide_json");
    assert!(out.contains(r#""baselineCost":0.0"#), "out={out}");
    assert!(out.contains(r#""estCost":100.0"#), "out={out}");
}

#[test]
fn struggle_threshold_non_finite_defaults_to_035() {
    // Infinity: noul 0.2 < default 0.35 => no escalation despite fail>=1.
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.struggle_noul = 0.2;
    i.mechanical.fail_count = 1;
    i.struggle_threshold = Some(f64::INFINITY);
    let d = decide(i);
    assert_eq!(d.model, tiers()[0][0]);
    assert_eq!(d.cause, Cause::JeV);
    // NaN: noul 0.5 >= default 0.35 => escalation.
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.struggle_noul = 0.5;
    i.mechanical.fail_count = 1;
    i.struggle_threshold = Some(f64::NAN);
    let d = decide(i);
    assert_eq!(d.model, tiers()[1][0]);
    assert_eq!(d.cause, Cause::Escalate);
    let mut i = base();
    i.tier_probs = probs(0.8, 0.1, 0.05, 0.05);
    i.struggle_noul = 0.9;
    i.mechanical.fail_count = 1;
    i.struggle_threshold = Some(f64::NAN);
    let d = decide(i);
    assert_eq!(d.model, tiers()[1][0]);
    assert_eq!(d.cause, Cause::Escalate);
}

#[test]
fn default_variant_unavailable_bans_no_variant_member() {
    let mut o = JIn::default(); // MEDIUM desired; whole medium-0 banned
    o.unavailable = Some(
        r#"[{"provider":"prov","model":"medium-0"},{"provider":"prov2","model":"medium-pricey","variant":"default"}]"#,
    );
    let out = jrun(o);
    assert!(out.contains(r#""model":"complex-0""#), "default entry must ban no-variant pricey: out={out}");
}

#[test]
fn default_variant_pin_matches_no_variant_tier_member() {
    let mut o = JIn::default();
    o.probs = r#"{"simple":0.8,"medium":0.1,"complex":0.05,"reasoning":0.05}"#;
    o.pin = r#"{"provider":"prov","model":"complex-0","variant":"default"}"#;
    let out = jrun(o); // warm pin above desired is kept
    assert!(out.contains(r#""model":"complex-0""#), "out={out}");
    assert!(out.contains(r#""cacheAction":"stay""#), "out={out}");
}

#[test]
fn baseline_cost_typed_uses_highest_non_empty_tier() {
    let mut i = base();
    i.tiers = vec![
        vec![mr("prov", "simple-0", Some("low"), Some(0.5))],
        vec![mr("prov", "medium-0", Some("low"), Some(1.0))],
        vec![mr("prov", "complex-0", None, Some(4.0))],
        vec![], // REASONING empty => highest non-empty is COMPLEX (4.0)
    ];
    i.tier_probs = probs(0.1, 0.8, 0.05, 0.05);
    i.context_tokens = 100_000;
    let d = decide(i);
    assert!((d.est_cost - 100.0).abs() < 1e-9, "est_cost={}", d.est_cost);
    assert!(
        (d.baseline_cost - 400.0).abs() < 1e-9,
        "baseline_cost={}",
        d.baseline_cost
    );
}

// --- Task 4: allowance-weighted pick (plan Task 4 step 1, Task 0 vectors) ---

use std::collections::HashMap;

/// MEDIUM ladder: pa has TWO group rows (distinct-provider collapse must
/// not double-weight pa), pb one; pc is an ungrouped tail row.
fn share_tiers() -> Vec<Vec<ModelRef>> {
    vec![
        vec![mr("prov", "simple-0", Some("low"), Some(0.5))],
        vec![
            mr("pa", "m0", Some("low"), Some(1.0)),
            mr("pb", "m0", Some("max"), Some(1.0)),
            mr("pa", "m1", Some("low"), Some(1.0)),
            mr("pc", "m2", None, Some(1.0)),
        ],
        vec![mr("prov", "complex-0", None, Some(4.0))],
        vec![mr("prov", "reasoning-0", Some("high"), Some(8.0))],
    ]
}

fn share_base() -> Input {
    let mut i = base();
    i.tiers = share_tiers();
    i.tier_probs = probs(0.05, 0.8, 0.1, 0.05); // MEDIUM desired
    i.share_tier_groups = vec![
        vec![],
        vec![vec![
            "pa/m0#low".into(),
            "pb/m0#max".into(),
            "pa/m1#low".into(),
        ]],
        vec![],
        vec![],
    ];
    i
}

fn weights(pairs: &[(&str, f64)]) -> HashMap<String, f64> {
    pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

/// Simulate the caller-owned counter/served bookkeeping: run `n` picks,
/// feeding counter = sum(served) and incrementing the winner's served.
fn pick_sequence(mut i: Input, n: usize) -> Vec<ModelRef> {
    let mut served: HashMap<String, f64> = HashMap::new();
    let mut out = Vec::new();
    for _ in 0..n {
        i.share_counters = weights(&[("1.0", served.values().sum())]);
        i.share_served = served
            .iter()
            .map(|(p, c)| (format!("1.0|{p}"), *c))
            .collect();
        let d = decide(i.clone());
        *served.entry(d.model.provider.clone()).or_insert(0.0) += 1.0;
        out.push(d.model);
    }
    out
}

fn providers(seq: &[ModelRef]) -> Vec<&str> {
    seq.iter().map(|m| m.provider.as_str()).collect()
}

#[test]
fn share_equal_weights_rr_and_distinct_provider_collapse() {
    let mut i = share_base();
    i.share_weights = weights(&[("pa", 1.0), ("pb", 1.0)]);
    let seq = pick_sequence(i, 4);
    // Provider-ONLY weights (no per-ref stamps): legacy
    // distinct-provider collapse is preserved byte-for-byte —
    // 1:1 by provider despite pa owning 2 rows; ties -> earliest.
    // Per-ref-ranked weights are a different regime (see
    // same_provider_cheaper_sibling_wins_and_gets_its_share).
    assert_eq!(providers(&seq), ["pa", "pb", "pa", "pb"]);
    assert_eq!(seq[0], mr("pa", "m0", Some("low"), Some(1.0)));
    assert_eq!(seq[1], mr("pb", "m0", Some("max"), Some(1.0)));
}

#[test]
fn share_plan_scale_two_to_one() {
    let mut i = share_base();
    i.share_weights = weights(&[("pa", 2.0), ("pb", 1.0)]);
    let seq = pick_sequence(i, 6);
    assert_eq!(providers(&seq), ["pa", "pb", "pa", "pa", "pb", "pa"]);
}

#[test]
fn share_weights_08_02_four_to_one() {
    let mut i = share_base();
    i.share_weights = weights(&[("pa", 0.8), ("pb", 0.2)]);
    let seq = pick_sequence(i, 5);
    assert_eq!(providers(&seq), ["pa", "pa", "pb", "pa", "pa"]);
}

#[test]
fn share_served_reset_restarts_sequence() {
    let mut i = share_base();
    i.share_weights = weights(&[("pa", 1.0), ("pb", 1.0)]);
    let seq = pick_sequence(i.clone(), 2);
    assert_eq!(providers(&seq), ["pa", "pb"]);
    // Caller resets counter/served (provider set changed): pure core sees
    // counter=0/served empty again -> sequence restarts at pa.
    let seq2 = pick_sequence(i, 2);
    assert_eq!(providers(&seq2), ["pa", "pb"]);
}

#[test]
fn share_free_partition_beats_paid_weight() {
    let mut i = share_base();
    i.share_weights = weights(&[("pa", 10.0)]); // pb unknown-paid, but free
    i.share_free_refs = vec!["pb/m0#max".into()];
    let d = decide(i);
    assert_eq!(d.model.provider, "pb");
}

#[test]
fn share_free_members_share_equally_among_themselves() {
    let mut i = share_base();
    i.share_weights = weights(&[("pa", 10.0), ("pb", 0.1)]);
    i.share_free_refs = vec!["pa/m0#low".into(), "pa/m1#low".into(), "pb/m0#max".into()];
    let seq = pick_sequence(i, 4);
    // Paid weights here are provider-only, so legacy collapse
    // applies to the free partition totals too (1:1 providers).
    assert_eq!(providers(&seq), ["pa", "pb", "pa", "pb"]);
}

#[test]
fn share_paid_used_when_all_free_unavailable() {
    let mut i = share_base();
    i.share_weights = weights(&[("pa", 1.0), ("pb", 5.0)]);
    i.share_free_refs = vec!["pb/m0#max".into()];
    i.unavailable = Some(vec![mr("pb", "m0", Some("max"), None)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pa");
}

#[test]
fn share_unknown_paid_member_excluded() {
    let mut i = share_base();
    i.share_weights = weights(&[("pb", 1.0)]); // pa unknown
    let d = decide(i);
    assert_eq!(d.model.provider, "pb");
}

#[test]
fn share_all_unknown_falls_back_to_todays_order() {
    let i = share_base(); // no weights at all
    let d = decide(i);
    assert_eq!(d.model, mr("pa", "m0", Some("low"), Some(1.0)));
    // First eligible overall when the head row is banned.
    let mut i = share_base();
    i.unavailable = Some(vec![mr("pa", "m0", Some("low"), None)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pb");
}

#[test]
fn share_zero_weight_exhausted_never_picked() {
    let mut i = share_base();
    i.share_weights = weights(&[("pa", 0.0), ("pb", 1.0)]);
    let seq = pick_sequence(i, 3);
    assert_eq!(providers(&seq), ["pb", "pb", "pb"]);
}

#[test]
fn share_go_free_zero_weight_not_free_first_picked() {
    // A Go `-free` ref listed in free_refs whose stamped weight is 0.0
    // (exhausted) must not enter the free-first partition: the healthy
    // paid sibling wins at the cache level, not the -free row.
    let ladder = vec![
        mr("opencode-go", "deepseek-v4.1-flash-free", None, Some(1.0)),
        mr("openrouter", "deepseek-v4.1-flash", None, Some(1.0)),
    ];
    let groups = vec![vec![
        "opencode-go/deepseek-v4.1-flash-free".to_string(),
        "openrouter/deepseek-v4.1-flash".to_string(),
    ]];
    let w = weights(&[("opencode-go/deepseek-v4.1-flash-free", 0.0), ("openrouter", 1.0)]);
    let pick = autorouter_core_impl::cache::choose_rung_share(
        &ladder,
        None,
        &[],
        &groups,
        &w,
        &["opencode-go/deepseek-v4.1-flash-free".to_string()],
        &HashMap::new(),
        1,
        &HashMap::new(),
        &HashMap::new(),
    );
    assert_eq!(
        pick,
        Some(&ladder[1]),
        "exhausted (0.0) Go -free ref is not free-first picked"
    );
}

#[test]
fn share_ungrouped_weights_ignored_byte_identical() {
    let mut i = share_base();
    i.share_tier_groups = vec![vec![], vec![], vec![], vec![]];
    i.share_weights = weights(&[("pb", 100.0)]);
    let d = decide(i);
    assert_eq!(d.model, mr("pa", "m0", Some("low"), Some(1.0)));
}

#[test]
fn share_group_not_containing_first_available_does_not_jump_order() {
    // Ungrouped pc row ahead of the group: rank order kept, group only
    // reached when earlier rows are unavailable (plan Produces clause).
    let mut i = share_base();
    i.tiers[1] = vec![
        mr("pc", "m2", None, Some(1.0)),
        mr("pa", "m0", Some("low"), Some(1.0)),
        mr("pb", "m0", Some("max"), Some(1.0)),
    ];
    i.share_weights = weights(&[("pb", 1.0)]); // pa unknown
    let d = decide(i);
    assert_eq!(d.model.provider, "pc");
    // pc banned -> first available is in-group -> weighted pick (pb known).
    let mut i = share_base();
    i.tiers[1] = vec![
        mr("pc", "m2", None, Some(1.0)),
        mr("pa", "m0", Some("low"), Some(1.0)),
        mr("pb", "m0", Some("max"), Some(1.0)),
    ];
    i.share_weights = weights(&[("pb", 1.0)]);
    i.unavailable = Some(vec![mr("pc", "m2", None, None)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pb");
}

#[test]
fn share_cold_grouped_pin_withheld_warm_pin_stays() {
    let t = share_tiers();
    // Cold: weighted pick moves off the grouped pin pb to heavier pa.
    let mut i = share_base();
    i.pin = Some(pin_of(&t[1][1]));
    i.pin_warm = Some(false);
    i.share_weights = weights(&[("pa", 10.0), ("pb", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pa");
    assert_eq!(d.cache_action, "switch");
    // Warm (explicit true): pin stays despite heavier sibling.
    let mut i = share_base();
    i.pin = Some(pin_of(&t[1][1]));
    i.pin_warm = Some(true);
    i.share_weights = weights(&[("pa", 10.0), ("pb", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pb");
    assert_eq!(d.cache_action, "stay");
    // Absent pinWarm = warm (today's unconditional pin preserved).
    let mut i = share_base();
    i.pin = Some(pin_of(&t[1][1]));
    i.share_weights = weights(&[("pa", 10.0), ("pb", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pb");
    assert_eq!(d.cache_action, "stay");
}

#[test]
fn share_cold_ungrouped_pin_not_withheld() {
    let t = share_tiers();
    let mut i = share_base();
    i.pin = Some(pin_of(&t[1][3])); // pc ungrouped tail
    i.pin_warm = Some(false);
    i.share_weights = weights(&[("pa", 10.0), ("pb", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pc");
    assert_eq!(d.cache_action, "stay");
}

#[test]
fn share_near_empty_pin_moves_before_limit_warm_pin_stays_otherwise() {
    let t = share_tiers();
    // Near-empty pin (pb 5% left) with a clearly healthier sibling (pa 80%):
    // even a warm pin moves.
    let mut i = share_base();
    i.pin = Some(pin_of(&t[1][1]));
    i.pin_warm = Some(true);
    i.pin_near_empty = Some(autorouter_core_impl::decide::NearEmptyMove {
        pin_tightest: 0.05,
        best_sibling_tightest: 0.80,
    });
    i.share_weights = weights(&[("pa", 0.80), ("pb", 0.05)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pa");
    assert_eq!(d.cache_action, "switch");
    // Pin not near-empty (20% left): warm pin stays.
    let mut i = share_base();
    i.pin = Some(pin_of(&t[1][1]));
    i.pin_warm = Some(true);
    i.pin_near_empty = Some(autorouter_core_impl::decide::NearEmptyMove {
        pin_tightest: 0.20,
        best_sibling_tightest: 0.80,
    });
    i.share_weights = weights(&[("pa", 0.80), ("pb", 0.20)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pb");
    assert_eq!(d.cache_action, "stay");
    // Sibling not clearly healthier (20%): warm pin stays.
    let mut i = share_base();
    i.pin = Some(pin_of(&t[1][1]));
    i.pin_warm = Some(true);
    i.pin_near_empty = Some(autorouter_core_impl::decide::NearEmptyMove {
        pin_tightest: 0.05,
        best_sibling_tightest: 0.20,
    });
    i.share_weights = weights(&[("pa", 0.20), ("pb", 0.05)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pb");
    assert_eq!(d.cache_action, "stay");
}

#[test]
fn share_warm_exhausted_pin_not_returned() {
    // Eligibility before affinity: warm grouped pin is unavailable, so the
    // weighted pick among remaining members applies (pa known only).
    let mut i = share_base();
    i.pin = Some(Pin {
        provider: "pb".into(),
        model: "m0".into(),
        variant: Some("max".into()),
    });
    i.pin_warm = Some(true);
    i.share_weights = weights(&[("pa", 1.0)]);
    i.unavailable = Some(vec![mr("pb", "m0", Some("max"), None)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pa");
    assert_eq!(d.cache_action, "switch");
}

#[test]
fn share_old_payload_without_share_fields_decides_as_today() {
    let out = jrun(JIn::default()); // no share* keys in the JSON at all
    assert!(out.contains(r#""model":"medium-0""#), "out={out}");
}

#[test]
fn share_unsigned_old_format_payg_wins_as_pre_wave() {
    // Fixwave RED pin (Important #3): OLD-format unsigned payload
    // (all-positive blind weights, payg member highest) must pick
    // the SAME winner as pre-wave semantics (magnitude RR, payg can
    // win) — backward compat of the sign convention.
    let mut i = sub_ladder_input(&["go-acc"], &["openrouter"]);
    i.share_weights = sub_weights(&[("go-acc/m0", 0.3), ("openrouter/m0", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "openrouter", "unsigned old-format payg must win: {d:?}");
}

#[test]
fn share_negative_weight_on_free_ref_is_free_equal() {
    // Fixwave RED pin (Important #3): a negative weight on a FREE
    // ref is treated free-equal by core (free partition wins, no ban).
    let mut i = share_base();
    i.share_weights = weights(&[("pa", 10.0), ("pb", -1.0)]);
    i.share_free_refs = vec!["pb/m0#max".into()];
    let d = decide(i);
    assert_eq!(d.model.provider, "pb", "negative-on-free must win free partition: {d:?}");
}

#[test]
fn share_new_fields_json_pick() {
    let json = r#"{"tierProbs":{"simple":0.05,"medium":0.8,"complex":0.1,"reasoning":0.05},
        "struggleNoul":0,"mechanical":{"repeatCount":0,"failCount":0,"editFailLoop":false},
        "pin":null,"prompt":null,"contextTokens":0,"ttlCold":false,
        "tiers":[[],[{"provider":"pa","model":"m0","variant":"low"},{"provider":"pb","model":"m0","variant":"max"}],[],[]],
        "shareTierGroups":[[],[["pa/m0#low","pb/m0#max"]],[],[]],
        "shareWeights":{"pb":1.0},"shareFreeRefs":[],"shareCounters":{"1.0":0},
        "shareServed":{},"pinWarm":false}"#
    .to_string();
    let out = decide_json(json).expect("decide_json");
    assert!(out.contains(r#""provider":"pb""#), "out={out}");
}

// --- Exhausted-group fallthrough (spec §5/§8/§13): a reached group whose
// members are all unusable (weights present, exhausted) is used up, so the
// pick is the first eligible row after the group — never its first member.
// With no weights anywhere in the group, order fallback still returns the
// first member. Free members with unknown weight are known-equal (§7).

fn exhausted_group_base() -> Input {
    let mut i = share_base();
    i.tiers[1] = vec![
        mr("ga", "m1", Some("low"), Some(1.0)),
        mr("ga", "m2", Some("low"), Some(1.0)),
        mr("pc", "m2", None, Some(1.0)),
    ];
    i.share_tier_groups[1] = vec![vec!["ga/m1#low".into(), "ga/m2#low".into()]];
    i
}

#[test]
fn share_exhausted_group_falls_through_to_next_row() {
    let mut i = exhausted_group_base();
    i.share_weights = weights(&[("ga", 0.0)]); // both group rows exhausted
    let d = decide(i);
    assert_eq!(d.model, mr("pc", "m2", None, Some(1.0)));
}

#[test]
fn share_exhausted_group_nothing_after_returns_first_at_cache_level() {
    // Cache level (no decide()-built effective unavailable): empty
    // candidates now means "first eligible", not fall-through-after-group.
    let ladder = vec![
        mr("ga", "m1", Some("low"), Some(1.0)),
        mr("ga", "m2", Some("low"), Some(1.0)),
    ];
    let groups = vec![vec!["ga/m1#low".to_string(), "ga/m2#low".to_string()]];
    let w = weights(&[("ga", 0.0)]);
    let pick = autorouter_core_impl::cache::choose_rung_share(
        &ladder,
        None,
        &[],
        &groups,
        &w,
        &[],
        &HashMap::new(),
        1,
        &HashMap::new(),
        &HashMap::new(),
    );
    assert_eq!(pick, ladder.first());
    // decide() level: the used-up group is ineligible, so MEDIUM is
    // skipped and the existing tier fall-through picks COMPLEX.
    let mut i = exhausted_group_base();
    i.tiers[1].pop(); // drop the ungrouped tail row
    i.share_weights = weights(&[("ga", 0.0)]);
    let d = decide(i);
    assert_eq!(d.model, mr("prov", "complex-0", None, Some(4.0)));
}

#[test]
fn per_ref_weight_beats_provider_weight_at_cache_level() {
    // Provider weights favour pb 10:1, but pa's per-ref weight (100) rides
    // on its row, so the weighted leg picks pa's row.
    let ladder = vec![
        mr("pa", "m0", Some("low"), Some(1.0)),
        mr("pb", "m0", Some("max"), Some(1.0)),
    ];
    let groups = vec![vec!["pa/m0#low".to_string(), "pb/m0#max".to_string()]];
    let w = weights(&[("pa", 1.0), ("pa/m0", 100.0), ("pb", 10.0)]);
    let pick = autorouter_core_impl::cache::choose_rung_share(
        &ladder,
        None,
        &[],
        &groups,
        &w,
        &[],
        &HashMap::new(),
        1,
        &HashMap::new(),
        &HashMap::new(),
    );
    assert_eq!(pick, Some(&ladder[0]));
}

#[test]
fn same_provider_rows_keep_ladder_order_under_balanced_profile() {
    // User decision (balanced profile): serving does NOT choose
    // models by cost per task. Two models on ONE provider keep
    // ladder order (first row) even when per-ref weights name
    // the sibling heavier — provider balancing only. Cross-model
    // ranking is out of the live path; ranking.rs stays unused.
    let ladder = vec![
        mr("custom-gw", "m0", None, Some(1.0)),
        mr("custom-gw", "cheap", None, Some(1.0)),
    ];
    let groups = vec![vec!["custom-gw/m0".to_string(), "custom-gw/cheap".to_string()]];
    let w = weights(&[("custom-gw/m0", 0.2), ("custom-gw/cheap", 0.8)]);
    let pick = autorouter_core_impl::cache::choose_rung_share(
        &ladder,
        None,
        &[],
        &groups,
        &w,
        &[],
        &HashMap::new(),
        1,
        &HashMap::new(),
        &HashMap::new(),
    );
    assert_eq!(
        pick.map(|m| m.model.as_str()),
        Some("m0"),
        "balanced profile: ladder order wins, cost never picks the model"
    );
}

#[test]
fn per_ref_zero_weight_excludes_row_at_cache_level() {
    // pa's provider weight is healthy, but its per-ref weight is 0: the row
    // leaves the paid candidates and pb wins.
    let ladder = vec![
        mr("pa", "m0", Some("low"), Some(1.0)),
        mr("pb", "m0", Some("max"), Some(1.0)),
    ];
    let groups = vec![vec!["pa/m0#low".to_string(), "pb/m0#max".to_string()]];
    let w = weights(&[("pa", 100.0), ("pa/m0", 0.0), ("pb", 1.0)]);
    let pick = autorouter_core_impl::cache::choose_rung_share(
        &ladder,
        None,
        &[],
        &groups,
        &w,
        &[],
        &HashMap::new(),
        1,
        &HashMap::new(),
        &HashMap::new(),
    );
    assert_eq!(pick, Some(&ladder[1]));
}

#[test]
fn share_all_unknown_group_returns_first_member_not_tail() {
    let i = exhausted_group_base(); // no weights anywhere in the group
    let d = decide(i);
    assert_eq!(d.model, mr("ga", "m1", Some("low"), Some(1.0)));
}

#[test]
fn share_free_unknown_member_picked_when_paid_member_exhausted() {
    let mut i = exhausted_group_base();
    i.tiers[1] = vec![
        mr("ga", "m1", Some("low"), Some(1.0)),
        mr("gf", "m1", Some("low"), Some(1.0)),
        mr("pc", "m2", None, Some(1.0)),
    ];
    i.share_tier_groups[1] = vec![vec!["ga/m1#low".into(), "gf/m1#low".into()]];
    i.share_weights = weights(&[("ga", 0.0)]); // gf: free, weight unknown
    i.share_free_refs = vec!["gf/m1#low".into()];
    let d = decide(i);
    assert_eq!(d.model.provider, "gf");
}

// --- Used-up group members are ineligible at pick time (spec §8 step 1):
// like cooled rows they are removed before the pick; whatever is then
// first eligible wins by itself (weighted if it has data, in order if not).

fn used_up_ladder_input(rows: Vec<ModelRef>, group: Vec<String>) -> Input {
    let mut i = base();
    i.tiers = vec![vec![], rows, vec![], vec![]];
    i.tier_probs = probs(0.05, 0.8, 0.1, 0.05); // MEDIUM desired
    i.share_tier_groups = vec![vec![], vec![group], vec![], vec![]];
    i
}

#[test]
fn exhausted_first_member_unknown_sibling_picked_not_after_group() {
    let mut i = used_up_ladder_input(
        vec![
            mr("go", "m", None, Some(1.0)),
            mr("claude-agent", "haiku", None, Some(1.0)),
            mr("opencode", "next", None, Some(1.0)),
        ],
        vec!["go/m".into(), "claude-agent/haiku".into()],
    );
    i.share_weights = weights(&[("go", 0.0)]); // claude-agent: no data
    let d = decide(i);
    assert_eq!(d.model, mr("claude-agent", "haiku", None, Some(1.0)));
}

#[test]
fn all_group_members_used_up_picks_row_after_group() {
    let rows = vec![
        mr("go", "m", None, Some(1.0)),
        mr("claude-agent", "haiku", None, Some(1.0)),
        mr("opencode", "next", None, Some(1.0)),
    ];
    let group = || vec!["go/m".into(), "claude-agent/haiku".into()];
    let mut i = used_up_ladder_input(rows.clone(), group());
    i.share_weights = weights(&[("go", 0.0), ("claude-agent", 0.0)]);
    let d = decide(i);
    assert_eq!(d.model, mr("opencode", "next", None, Some(1.0)));
    // Non-finite weights count as used up too.
    let mut i = used_up_ladder_input(rows.clone(), group());
    i.share_weights = weights(&[("go", f64::NAN), ("claude-agent", -1.0)]);
    let d = decide(i);
    // Task B: a negative weight is the subscription-active marker,
    // never exhausted — claude-agent (stamped -1.0) is NOT banned and,
    // as the only active subscription member, serves. (Pre-Task-B
    // this case asserted "negative counts as used up".)
    assert_eq!(d.model, mr("claude-agent", "haiku", None, Some(1.0)));
    // Non-finite still counts as used up on its own.
    let mut i = used_up_ladder_input(rows.clone(), group());
    i.share_weights = weights(&[("go", f64::NAN), ("claude-agent", f64::INFINITY)]);
    let d = decide(i);
    assert_eq!(d.model, mr("opencode", "next", None, Some(1.0)));
}

#[test]
fn ref_zero_weight_bans_despite_positive_provider_weight() {
    let mut i = used_up_ladder_input(
        vec![
            mr("go", "m", None, Some(1.0)),
            mr("other", "m2", None, Some(1.0)),
        ],
        vec!["go/m".into(), "other/m2".into()],
    );
    i.share_weights = weights(&[("go", 5.0), ("go/m", 0.0), ("other", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model, mr("other", "m2", None, Some(1.0)));
}

#[test]
fn ref_positive_weight_overrides_provider_zero_at_decide_level() {
    let mut i = used_up_ladder_input(
        vec![
            mr("go", "m", None, Some(1.0)),
            mr("other", "m2", None, Some(1.0)),
        ],
        vec!["go/m".into(), "other/m2".into()],
    );
    i.share_weights = weights(&[("go", 0.0), ("go/m", 2.0), ("other", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model, mr("go", "m", None, Some(1.0)));
}

#[test]
fn warm_used_up_grouped_pin_moves_to_sibling_at_decide_level() {
    let mut i = share_base();
    i.pin = Some(Pin {
        provider: "pa".into(),
        model: "m0".into(),
        variant: Some("low".into()),
    });
    i.pin_warm = Some(true);
    i.share_weights = weights(&[("pa", 0.0), ("pb", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "pb");
    assert_eq!(d.cache_action, "switch");
}

#[test]
fn exhausted_provider_bans_every_variant_of_the_pin() {
    // Pin pa/m0#low, sibling pa/m0#high shares the used-up pa account:
    // the variant-None ban must take both, so neither is returned.
    let mut i = used_up_ladder_input(
        vec![
            mr("pa", "m0", Some("low"), Some(1.0)),
            mr("pa", "m0", Some("high"), Some(1.0)),
            mr("pb", "m0", Some("max"), Some(1.0)),
        ],
        vec![
            "pa/m0#low".into(),
            "pa/m0#high".into(),
            "pb/m0#max".into(),
        ],
    );
    i.pin = Some(Pin {
        provider: "pa".into(),
        model: "m0".into(),
        variant: Some("low".into()),
    });
    i.pin_warm = Some(true);
    i.share_weights = weights(&[("pa", 0.0), ("pb", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model, mr("pb", "m0", Some("max"), Some(1.0)));
}

#[test]
fn cold_grouped_pin_whole_group_used_up_nothing_after_empty_no_resurrection() {
    let mut i = used_up_ladder_input(
        vec![
            mr("pa", "m0", Some("low"), Some(1.0)),
            mr("pb", "m0", Some("max"), Some(1.0)),
        ],
        vec!["pa/m0#low".into(), "pb/m0#max".into()],
    );
    i.pin = Some(Pin {
        provider: "pa".into(),
        model: "m0".into(),
        variant: Some("low".into()),
    });
    i.pin_warm = Some(false);
    i.share_weights = weights(&[("pa", 0.0), ("pb", 0.0)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "", "pin must not be resurrected: {d:?}");
    assert_eq!(d.model.model, "");
}

// --- Cost-first / PAYG-last (Task B): signed share weight encodes
// rule="C:MARKER:0-26000:0" as subscription-active partition.
// weight < 0 => subscription-active member, magnitude is its share.
// A subscription member with NO weight entry is inactive unless the
// subscription-partner set below names it. PAYG = weight > 0 entries
// plus everything else; exhausted subscriptions (weight <= 0 unsigned
// legacy) join the PAYG pool ordering. Encoded negative weights must
// NEVER be banned as exhausted by decide() step 1.

fn sub_ladder_input(subs: &[&str], payg: &[&str]) -> Input {
    let mut rows: Vec<ModelRef> = Vec::new();
    let mut group: Vec<String> = Vec::new();
    for p in subs.iter().chain(payg.iter()) {
        rows.push(mr(p, "m0", None, Some(1.0)));
        group.push(format!("{p}/m0"));
    }
    let i = used_up_ladder_input(rows, group);
    i
}

fn sub_weights(pairs: &[(&str, f64)]) -> HashMap<String, f64> {
    pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

#[test]
fn plan_b_active_subscription_beats_larger_payg_weight() {
    // Go fresh 0.3 encoded as -0.3 (subscription-active) vs OpenRouter
    // synthesized 1.0 (payg): Go serves while active even though the
    // payg weight is larger.
    let mut i = sub_ladder_input(&["go-acc"], &["openrouter"]);
    i.share_weights = sub_weights(&[("go-acc/m0", -0.3), ("openrouter/m0", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "go-acc", "active subscription first: {d:?}");
}

#[test]
fn plan_b_unknown_subscription_counts_active_never_beaten_by_payg() {
    // Claude member with NO weight entry at all (stale/absent meter):
    // the payload contract (Input.share_weights doc + adapter) is that
    // a subscription member needing active status is stamped -1.0 by
    // the adapter; core treats a wholly weightless member as unknown
    // fallback. Here the stamp is supplied directly. Regression vs.
    // old rule where unknown members were excluded and a synthesized
    // payg weight beat a real subscription sibling.
    let mut i = sub_ladder_input(&["claude-bridge"], &["openrouter"]);
    i.share_weights = sub_weights(&[("openrouter/m0", 1.0), ("claude-bridge/m0", -1.0)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "claude-bridge", "unknown subscription stays in partition (a): {d:?}");
}

#[test]
fn plan_b_exhausted_subscription_yields_to_payg_sibling() {
    // Go exhausted (payg-pool, weight 0.0 banned in step 1) vs
    // OpenRouter synthesized 1.0: OpenRouter serves.
    let mut i = sub_ladder_input(&["go-acc"], &["openrouter"]);
    i.share_weights = sub_weights(&[("go-acc/m0", 0.0), ("openrouter/m0", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "openrouter", "exhausted subscription loses to payg: {d:?}");
}

#[test]
fn plan_b_opendesign_and_go_share_only_subscription_partition() {
    // OpenDesign (no meter, encoded -1.0) + Go (fresh -0.3) +
    // OpenRouter (+1.0 payg): picks rotate only between the two
    // subscription members; payg never picked while a sub is active.
    let mut i = sub_ladder_input(&["opend", "go-acc"], &["openrouter"]);
    i.share_weights = sub_weights(&[
        ("opend/m0", -1.0),
        ("go-acc/m0", -0.3),
        ("openrouter/m0", 1.0),
    ]);
    let mut served: HashMap<String, f64> = HashMap::new();
    for k in 0..8 {
        i.share_counters = sub_weights(&[("1.0", served.values().sum::<f64>())]);
        i.share_served = served
            .iter()
            .map(|(p, c)| (format!("1.0|{p}"), *c))
            .collect();
        let d = decide(i.clone());
        assert_ne!(
            d.model.provider, "openrouter",
            "payg picked at step {k} while subscription active: {d:?}"
        );
        *served.entry(d.model.provider.clone()).or_insert(0.0) += 1.0;
    }
    assert!(
        served.get("opend").copied().unwrap_or(0.0) >= 1.0,
        "meter-less OpenDesign must receive picks over time: {served:?}"
    );
    assert!(served.get("openrouter").is_none(), "payg never picked: {served:?}");
}

#[test]
fn plan_b_exhausted_subscription_orders_with_payg_pool_by_ladder() {
    // Exhausted Go (0.0, step-1 banned at decide level) ordered after
    // the healthy payg sibling: ladder order in the payg pool decides
    // only winners that are actually eligible.
    let mut i = sub_ladder_input(&["go-acc"], &["openrouter"]);
    i.share_weights = sub_weights(&[("go-acc/m0", -0.0), ("openrouter/m0", 0.7)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "openrouter");
}

#[test]
fn plan_b_sole_payg_member_still_serves() {
    // Single payg member with a synthesized weight: unchanged fallback.
    let mut i = sub_ladder_input(&[], &["openrouter"]);
    i.share_weights = sub_weights(&[("openrouter/m0", 1.0)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "openrouter");
}

#[test]
fn plan_b_unknown_payg_excluded_when_subscription_active_serves() {
    // Cache-level mirror of plan_b_unknown_subscription: weightless
    // OpenRouter (no entry) must never win over an active Go member
    // encoded negative, however the rows are ordered.
    let ladder = vec![
        mr("openrouter", "m0", None, Some(1.0)),
        mr("go-acc", "m0", None, Some(1.0)),
    ];
    let groups = vec![vec!["openrouter/m0".to_string(), "go-acc/m0".to_string()]];
    let w = sub_weights(&[("go-acc/m0", -0.3), ("openrouter/m0", 9.0)]);
    let pick = autorouter_core_impl::cache::choose_rung_share(
        &ladder,
        None,
        &[],
        &groups,
        &w,
        &[],
        &HashMap::new(),
        1,
        &HashMap::new(),
        &HashMap::new(),
    );
    assert_eq!(pick.map(|m| m.provider.as_str()), Some("go-acc"), "payg weight 9.0 must not beat active subscription");
}

#[test]
fn plan_b_negative_weight_never_banned_as_exhausted() {
    // decide() step 1 bans unsigned weight <= 0; a signed subscription
    // weight (-0.3) must survive: the member stays pickable in a
    // PAYG-only group too (signed magnitude ignored outside partition).
    let mut i = sub_ladder_input(&["go-acc"], &["openrouter"]);
    i.share_weights = sub_weights(&[("go-acc/m0", -0.3)]);
    let d = decide(i);
    assert_eq!(d.model.provider, "go-acc");
}

#[test]
fn whole_tier_used_up_falls_through_to_next_tier() {
    let mut i = used_up_ladder_input(
        vec![
            mr("pa", "m0", Some("low"), Some(1.0)),
            mr("pb", "m0", Some("max"), Some(1.0)),
        ],
        vec!["pa/m0#low".into(), "pb/m0#max".into()],
    );
    i.tiers[2] = vec![mr("prov", "complex-0", None, Some(4.0))];
    i.share_weights = weights(&[("pa", 0.0), ("pb", 0.0)]);
    let d = decide(i);
    assert_eq!(d.model, mr("prov", "complex-0", None, Some(4.0)));
}

// --- Golden-vector conformance (Task 0 frozen vectors): drive decide()
// through the published pick sequences and assert the exact expected
// sequences, so this Rust path cannot drift from the frozen numbers.
// Mapping (published autoInput shape): rows -> MEDIUM ladder + sole share
// group; cooled -> unavailable; providers.weight null/absent -> absent
// (unknown), number -> shareWeights (0.0 = exhausted); isFree -> free refs;
// current/warm -> pin/pinWarm. Expected null refs -> decide's empty-model
// sentinel ("nothing available"). Served increments after a pick only when
// the winner is a group member (vector servedIncrement rule).

fn golden_parse_ref(s: &str) -> ModelRef {
    let (provider, rest) = s.split_once('/').expect("vector ref provider/model");
    match rest.split_once('#') {
        Some((model, variant)) => mr(provider, model, Some(variant), None),
        None => mr(provider, rest, None, None),
    }
}

fn golden_run(
    id: &str,
    rows: &[serde_json::Value],
    providers: &serde_json::Value,
    initial_served: &serde_json::Value,
    initial_counter: f64,
    picks: usize,
    pin: Option<ModelRef>,
    pin_warm: Option<bool>,
) -> Vec<ModelRef> {
    fn prov_of<'a>(row: &'a serde_json::Value) -> &'a str {
        row.get("provider").and_then(|v| v.as_str()).expect("row provider")
    }
    fn ref_of(row: &serde_json::Value) -> String {
        row.get("ref").and_then(|v| v.as_str()).expect("row ref").to_string()
    }
    let ladder: Vec<ModelRef> = rows.iter().map(|r| golden_parse_ref(&ref_of(r))).collect();
    let group_refs: Vec<String> = rows.iter().map(ref_of).collect();
    let unavailable: Vec<ModelRef> = rows
        .iter()
        .filter(|r| r.get("cooled").and_then(|v| v.as_bool()) == Some(true))
        .map(|r| golden_parse_ref(&ref_of(r)))
        .collect();
    let mut w: HashMap<String, f64> = HashMap::new();
    let mut free_refs: Vec<String> = Vec::new();
    for row in rows {
        // No providers entry (phased before_join): provider is unknown.
        if let Some(p) = providers.get(prov_of(row)) {
            if let Some(weight) = p.get("weight").and_then(|v| v.as_f64()) {
                w.insert(prov_of(row).to_string(), weight);
            }
            if p.get("isFree").and_then(|v| v.as_bool()) == Some(true) {
                free_refs.push(ref_of(row));
            }
        }
    }
    let mut served: HashMap<String, f64> = HashMap::new();
    if let Some(obj) = initial_served.as_object() {
        for (k, v) in obj {
            served.insert(k.clone(), v.as_f64().expect("initialServed number"));
        }
    }
    assert_eq!(
        served.values().sum::<f64>(),
        initial_counter,
        "{id}: initialCounter must equal sum(initialServed)"
    );
    let mut input = base();
    input.tiers = vec![vec![], ladder, vec![], vec![]];
    input.tier_probs = probs(0.05, 0.8, 0.1, 0.05);
    input.share_tier_groups = vec![vec![], vec![group_refs.clone()], vec![], vec![]];
    input.share_weights = w;
    input.share_free_refs = free_refs;
    if !unavailable.is_empty() {
        input.unavailable = Some(unavailable);
    }
    input.pin = pin.as_ref().map(pin_of);
    input.pin_warm = pin_warm;
    let mut out = Vec::new();
    for _ in 0..picks {
        input.share_counters = weights(&[("1.0", served.values().sum())]);
        input.share_served = served.iter().map(|(p, c)| (format!("1.0|{p}"), *c)).collect();
        let d = decide(input.clone());
        if !d.model.provider.is_empty() {
            let r = autorouter_core_impl::cache::canon_ref(&d.model);
            if group_refs.contains(&r) {
                *served.entry(d.model.provider.clone()).or_insert(0.0) += 1.0;
            }
        }
        out.push(d.model);
    }
    out
}

fn golden_assert_seq(id: &str, got: &[ModelRef], case: &serde_json::Value) {
    let exp_refs = case.get("expectedRefs").and_then(|v| v.as_array()).expect("expectedRefs");
    let exp_provs = case.get("expectedProviders").and_then(|v| v.as_array()).expect("expectedProviders");
    assert_eq!(got.len(), exp_refs.len(), "{id}: sequence length");
    for (idx, (g, (er, ep))) in got.iter().zip(exp_refs.iter().zip(exp_provs.iter())).enumerate() {
        if er.is_null() {
            assert!(ep.is_null(), "{id} pick {idx}: null ref with non-null provider");
            assert_eq!(g.provider, "", "{id} pick {idx}: expected fallthrough sentinel");
            assert_eq!(g.model, "", "{id} pick {idx}: expected fallthrough sentinel");
        } else {
            assert_eq!(
                autorouter_core_impl::cache::canon_ref(g),
                er.as_str().expect("expectedRef string"),
                "{id} pick {idx}"
            );
            assert_eq!(g.provider.as_str(), ep.as_str().expect("expectedProvider string"), "{id} pick {idx}");
        }
    }
}

#[test]
fn golden_vectors_conformance() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test-vectors/allowance-vectors.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let root: serde_json::Value = serde_json::from_str(&text).expect("vectors JSON");
    let cases = root.get("cases").and_then(|v| v.as_array()).expect("cases array");
    let mut snapshot_ids: Vec<String> = Vec::new();
    let mut driven = 0usize;
    for case in cases {
        let id = case.get("id").and_then(|v| v.as_str()).expect("case id").to_string();
        let kind = case.get("kind").and_then(|v| v.as_str()).expect("case kind");
        match kind {
            "sequence" | "single_pick" => {
                let rows = case.get("rows").and_then(|v| v.as_array()).expect("rows");
                let pin = case
                    .get("current")
                    .and_then(|v| v.as_str())
                    .map(golden_parse_ref);
                let pin_warm = case.get("warm").and_then(|v| v.as_bool());
                let got = golden_run(
                    &id,
                    rows,
                    case.get("providers").expect("providers"),
                    case.get("initialServed").expect("initialServed"),
                    case.get("initialCounter").and_then(|v| v.as_f64()).expect("initialCounter"),
                    case.get("picks").and_then(|v| v.as_u64()).expect("picks") as usize,
                    pin,
                    pin_warm,
                );
                golden_assert_seq(&id, &got, case);
                driven += 1;
            }
            "phased_sequence" => {
                let rows = case.get("rows").and_then(|v| v.as_array()).expect("rows");
                for phase in case.get("phases").and_then(|v| v.as_array()).expect("phases") {
                    let pid = format!("{id}:{}", phase.get("label").and_then(|v| v.as_str()).unwrap_or("phase"));
                    let got = golden_run(
                        &pid,
                        rows,
                        phase.get("providers").expect("phase providers"),
                        phase.get("initialServed").expect("phase initialServed"),
                        phase.get("initialCounter").and_then(|v| v.as_f64()).expect("phase initialCounter"),
                        phase.get("picks").and_then(|v| v.as_u64()).expect("phase picks") as usize,
                        None,
                        None,
                    );
                    golden_assert_seq(&pid, &got, phase);
                }
                driven += 1;
            }
            "snapshot_freshness" => snapshot_ids.push(id),
            other => panic!("unknown vector kind {other}"),
        }
    }
    // Snapshot-freshness vectors pin caller-side weight derivation, which
    // has no decide() Input field; they are not driven here (see report).
    assert_eq!(
        snapshot_ids,
        [
            "stale_boundary_age_240_fresh",
            "stale_boundary_age_241_unknown",
            "stale_past_resets_at_unknown",
            "snapshot_fresh_exhausted",
        ]
    );
    assert_eq!(driven + snapshot_ids.len(), cases.len());
}

// --- Usage-weighted rung skip (weighting3): scoped to the decided tier.
// A candidate whose plan has <10% fresh headroom yields to another
// AVAILABLE candidate in the SAME tier with >=25% fresh; if none exists,
// keep normal order (serve the low plan) — never jump tier or sentinel.
// Stale/unknown (absent/non-finite) changes nothing. Cause UsageWeights
// only when usage actually changed the pick.

fn uw_input(tiers: Vec<Vec<ModelRef>>) -> Input {
    let mut i = base();
    i.tiers = tiers;
    i.tier_probs = probs(0.05, 0.8, 0.1, 0.05); // MEDIUM desired
    i.share_tier_groups = vec![vec![], vec![], vec![], vec![]];
    i
}

#[test]
fn usage_skip_all_low_decided_tier_never_jumps_tier() {
    // SIMPLE (not decided) has a low head with a healthy rung; the decided
    // MEDIUM tier is all <10%. Nothing to move to in MEDIUM -> serve its
    // head in-tier, normal cause.
    let tiers = vec![
        vec![mr("sx", "s0", None, Some(1.0)), mr("sy", "s1", None, Some(1.0))],
        vec![mr("pa", "m0", None, Some(1.0)), mr("pc", "m2", None, Some(1.0))],
        vec![mr("prov", "complex-0", None, Some(4.0))],
        vec![mr("prov", "reasoning-0", Some("high"), Some(8.0))],
    ];
    let mut i = uw_input(tiers.clone());
    i.plan_headroom = weights(&[("sx", 0.05), ("sy", 0.90), ("pa", 0.05), ("pc", 0.05)]);
    let d = decide(i);
    assert_eq!(d.model, tiers[1][0], "all-low decided tier serves its head: {d:?}");
    assert_eq!(d.cause, Cause::JeV, "usage in another tier changed nothing: {d:?}");
}

#[test]
fn usage_skip_only_better_rung_unavailable_serves_low_plan() {
    // The only >=25% rung is cooled: no ban, no up-tier jump, no sentinel.
    let tiers = vec![
        vec![mr("sx", "s0", None, Some(1.0))],
        vec![mr("pa", "m0", None, Some(1.0)), mr("pb", "m0", None, Some(1.0))],
        vec![mr("prov", "complex-0", None, Some(4.0))],
        vec![mr("prov", "reasoning-0", Some("high"), Some(8.0))],
    ];
    let mut i = uw_input(tiers.clone());
    i.plan_headroom = weights(&[("sx", 0.90), ("pa", 0.05), ("pb", 0.90)]);
    i.unavailable = Some(vec![mr("pb", "m0", None, None)]);
    let d = decide(i);
    assert_eq!(d.model, tiers[1][0], "cooled better rung: low plan still serves in-tier: {d:?}");
    assert_eq!(d.cause, Cause::JeV, "usage changed nothing: {d:?}");
}

#[test]
fn usage_skip_warm_pin_not_head_on_low_plan_moves() {
    // Warm pin on the 2nd rung (pb, 5% left); head pa and tail pc healthy.
    // The pin must move at this (prompt) turn to the healthy rung.
    let tiers = vec![
        vec![mr("sx", "s0", None, Some(1.0))],
        vec![
            mr("pa", "a0", None, Some(1.0)),
            mr("pb", "b0", None, Some(1.0)),
            mr("pc", "c0", None, Some(1.0)),
        ],
        vec![mr("prov", "complex-0", None, Some(4.0))],
        vec![mr("prov", "reasoning-0", Some("high"), Some(8.0))],
    ];
    let mut i = uw_input(tiers.clone());
    i.plan_headroom = weights(&[("sx", 0.90), ("pa", 0.80), ("pb", 0.05), ("pc", 0.80)]);
    i.pin = Some(pin_of(&tiers[1][1]));
    i.pin_warm = Some(true);
    let d = decide(i);
    assert_eq!(d.model, tiers[1][0], "non-head warm pin on low plan moves to healthy rung: {d:?}");
    assert_eq!(d.cause, Cause::UsageWeights, "usage changed the pick: {d:?}");
    assert_eq!(d.cache_action, "switch");

    // Head warm pin on a low plan also moves (existing behaviour, guarded).
    let mut i = uw_input(tiers.clone());
    i.plan_headroom = weights(&[("sx", 0.90), ("pa", 0.05), ("pb", 0.80), ("pc", 0.80)]);
    i.pin = Some(pin_of(&tiers[1][0]));
    i.pin_warm = Some(true);
    let d = decide(i);
    assert_eq!(d.model, tiers[1][1], "head warm pin on low plan moves: {d:?}");
    assert_eq!(d.cause, Cause::UsageWeights, "usage changed the pick: {d:?}");
}

#[test]
fn usage_skip_no_fresh_headroom_changes_nothing() {
    let tiers = vec![
        vec![mr("sx", "s0", None, Some(1.0))],
        vec![mr("pa", "m0", None, Some(1.0)), mr("pb", "m0", None, Some(1.0))],
        vec![mr("prov", "complex-0", None, Some(4.0))],
        vec![mr("prov", "reasoning-0", Some("high"), Some(8.0))],
    ];
    // No fresh data at all: normal order, normal cause.
    let i = uw_input(tiers.clone());
    let d = decide(i);
    assert_eq!(d.model, tiers[1][0]);
    assert_eq!(d.cause, Cause::JeV);
    // Non-finite headroom is unknown, not low.
    let mut i = uw_input(tiers.clone());
    i.plan_headroom = weights(&[("pa", f64::NAN), ("pb", 0.90)]);
    let d = decide(i);
    assert_eq!(d.model, tiers[1][0]);
    assert_eq!(d.cause, Cause::JeV);
}

#[test]
fn usage_skip_scoped_to_decided_tier() {
    // Decided MEDIUM is healthy; SIMPLE (earlier in the old all-tier loop)
    // has a low head with a healthy rung. Must not fire / stamp the cause.
    let tiers = vec![
        vec![mr("sx", "s0", None, Some(1.0)), mr("sy", "s1", None, Some(1.0))],
        vec![mr("mx", "m0", None, Some(1.0)), mr("my", "m1", None, Some(1.0))],
        vec![mr("cx", "c0", None, Some(4.0))],
        vec![mr("prov", "reasoning-0", Some("high"), Some(8.0))],
    ];
    let mut i = uw_input(tiers.clone());
    i.plan_headroom = weights(&[("sx", 0.05), ("sy", 0.90), ("mx", 0.90), ("my", 0.90)]);
    let d = decide(i);
    assert_eq!(d.model, tiers[1][0]);
    assert_eq!(d.cause, Cause::JeV, "usage in SIMPLE must not stamp a MEDIUM pick: {d:?}");

    // Warm pin tier held above desired: low SIMPLE must not fire either.
    let mut i = uw_input(tiers.clone());
    i.tier_probs = probs(0.9, 0.05, 0.03, 0.02); // SIMPLE desired
    i.plan_headroom = weights(&[("sx", 0.05), ("sy", 0.90), ("mx", 0.90), ("cx", 0.90)]);
    i.pin = Some(pin_of(&tiers[2][0]));
    i.pin_warm = Some(true);
    let d = decide(i);
    assert_eq!(d.model, tiers[2][0], "warm pin tier held: {d:?}");
    assert_eq!(d.cache_action, "stay");
    assert_eq!(d.cause, Cause::JeV, "usage outside the held tier changed nothing: {d:?}");

    // Positive control: when the decided tier IS the low one, the skip
    // fires there and stamps UsageWeights.
    let mut i = uw_input(tiers.clone());
    i.tier_probs = probs(0.9, 0.05, 0.03, 0.02); // SIMPLE decided
    i.plan_headroom = weights(&[("sx", 0.05), ("sy", 0.90), ("mx", 0.90), ("my", 0.90)]);
    let d = decide(i);
    assert_eq!(d.model, tiers[0][1], "decided-tier low head yields: {d:?}");
    assert_eq!(d.cause, Cause::UsageWeights);
}

#[test]
fn usage_skip_warm_pin_above_desired_moves_within_pin_tier() {
    // Desired MEDIUM, warm COMPLEX pin on a <10% plan: the pin rung is
    // banned, but the pick must stay in the pin's tier and land on the
    // healthy (>=25%, available) COMPLEX sibling — not drop to MEDIUM.
    let tiers = vec![
        vec![mr("sx", "s0", None, Some(1.0))],
        vec![mr("mx", "m0", None, Some(1.0)), mr("my", "m1", None, Some(1.0))],
        vec![mr("ca", "c0", None, Some(4.0)), mr("cb", "c1", None, Some(4.0))],
        vec![mr("prov", "reasoning-0", Some("high"), Some(8.0))],
    ];
    let mut i = uw_input(tiers.clone()); // MEDIUM desired
    i.plan_headroom = weights(&[("mx", 0.90), ("my", 0.90), ("ca", 0.05), ("cb", 0.90)]);
    i.pin = Some(pin_of(&tiers[2][0]));
    i.pin_warm = Some(true);
    let d = decide(i);
    assert_eq!(d.model, tiers[2][1], "moves within pin tier to healthy sibling: {d:?}");
    assert_eq!(d.cause, Cause::UsageWeights, "usage ban changed the pick: {d:?}");
    assert_eq!(d.cache_action, "switch");

    // Heuristic variant: no tier_probs, so the pin tier is the desired
    // tier; a banned pin must not collapse the pick to MEDIUM either.
    let mut i = uw_input(tiers.clone());
    i.tier_probs = None;
    i.plan_headroom = weights(&[("mx", 0.90), ("my", 0.90), ("ca", 0.05), ("cb", 0.90)]);
    i.pin = Some(pin_of(&tiers[2][0]));
    i.pin_warm = Some(true);
    let d = decide(i);
    assert_eq!(d.model, tiers[2][1], "heuristic pin tier held, moves within it: {d:?}");
    assert_eq!(d.cause, Cause::UsageWeights, "usage ban changed the pick: {d:?}");
    assert_eq!(d.cache_action, "switch");
}
