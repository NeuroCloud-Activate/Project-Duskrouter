use std::collections::HashMap;

use autorouter_core_impl::allowance::{
    apply_usage_entry, balanced_headroom_weight, env_var_for_provider, go_headroom, go_plan_factor,
    is_exhausted, is_free_ref, is_free_ref_value, is_fresh, parse_allowance_doc, parse_go_usage,
    plan_scale_for, ref_weight_for, tightest_remaining, weight_for,
};
use autorouter_core_impl::decide::decide;
use autorouter_core_impl::{parse_ref, Input, Mechanical, ModelRef, Pin};
use serde_json::{json, Value};

const NOW_MS: i64 = 1_800_000_000_000;

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

fn opt_str(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

fn ref_of(m: &ModelRef) -> Option<String> {
    if m.provider.is_empty() && m.model.is_empty() {
        return None;
    }
    match &m.variant {
        Some(v) if v != "default" => Some(format!("{}/{}#{}", m.provider, m.model, v)),
        _ => Some(format!("{}/{}", m.provider, m.model)),
    }
}

struct Built {
    ladder: Vec<ModelRef>,
    unavailable: Vec<ModelRef>,
    group_refs: Vec<String>,
    weights: HashMap<String, f64>,
    free_refs: Vec<String>,
}

fn built_from(rows: &[Value], providers: &Value, eligible: Option<&[String]>) -> Built {
    let kept: Vec<&Value> = rows
        .iter()
        .filter(|r| {
            eligible.is_none_or(|e| {
                e.iter()
                    .any(|p| Some(p.as_str()) == r.get("provider").and_then(Value::as_str))
            })
        })
        .collect();
    let ladder: Vec<ModelRef> = kept
        .iter()
        .map(|r| parse_ref(r["ref"].as_str().unwrap()).unwrap())
        .collect();
    let unavailable: Vec<ModelRef> = kept
        .iter()
        .filter(|r| r["cooled"].as_bool() == Some(true))
        .map(|r| parse_ref(r["ref"].as_str().unwrap()).unwrap())
        .collect();
    let group_refs: Vec<String> = kept.iter().map(|r| r["ref"].as_str().unwrap().to_string()).collect();
    let free_refs: Vec<String> = kept
        .iter()
        .filter(|r| {
            let p = r["provider"].as_str().unwrap();
            providers.get(p).and_then(|o| o.get("isFree")).and_then(Value::as_bool) == Some(true)
        })
        .map(|r| r["ref"].as_str().unwrap().to_string())
        .collect();
    // Derive weights/exhaustion in Rust from a synthesized fresh usage entry;
    // the vector's isExhausted field is never read here.
    let mut weights = HashMap::new();
    if let Some(obj) = providers.as_object() {
        for (pid, pobj) in obj {
            if let Some(w) = pobj.get("weight").and_then(Value::as_f64) {
                let entry = json!({"fetchedAt": NOW_MS, "status": "ok", "tightestRemaining": w});
                let derived = weight_for(&entry, 1.0, NOW_MS).expect("synthesized entry is fresh");
                assert_eq!(is_exhausted(&entry, NOW_MS), derived <= 0.0);
                weights.insert(pid.clone(), derived);
            }
        }
    }
    Built { ladder, unavailable, group_refs, weights, free_refs }
}

fn run_picks(
    rows: &[Value],
    providers: &Value,
    eligible: Option<&[String]>,
    initial_served: &Value,
    picks: usize,
    current: Option<&str>,
    warm: Option<bool>,
) -> Vec<(Option<String>, Option<String>)> {
    let built = built_from(rows, providers, eligible);
    let pin: Option<Pin> = current.map(|s| {
        let m = parse_ref(s).unwrap();
        Pin { provider: m.provider, model: m.model, variant: m.variant }
    });
    let mut served: HashMap<String, f64> = HashMap::new();
    if let Some(obj) = initial_served.as_object() {
        for (k, v) in obj {
            served.insert(k.clone(), v.as_f64().unwrap_or(0.0));
        }
    }
    let mut out = Vec::new();
    for _ in 0..picks {
        let counter: f64 = served.values().sum();
        let mut share_served = HashMap::new();
        for (p, v) in &served {
            share_served.insert(format!("0.0|{p}"), *v);
        }
        let mut share_counters = HashMap::new();
        share_counters.insert("0.0".to_string(), counter);
        let input = Input {
            tier_probs: None,
            struggle_noul: 0.0,
            mechanical: Mechanical::default(),
            pin: pin.clone(),
            prompt: None,
            context_tokens: 0,
            ttl_cold: false,
            struggle_threshold: None,
            unavailable: Some(built.unavailable.clone()),
            tiers: vec![built.ladder.clone()],
            share_tier_groups: vec![vec![built.group_refs.clone()]],
            share_weights: built.weights.clone(),
            share_costs: HashMap::new(),
        pin_last_use_cold: None,
        tier_ranked: Vec::new(),
            share_free_refs: built.free_refs.clone(),
            share_counters,
            share_served,
            pin_warm: warm,
            pin_near_empty: None,
            plan_headroom: HashMap::new(),
            unchecked_providers: Vec::new(),
            last_resort_providers: Vec::new(),
            switch_away: None,
            tier_order_cheapest: None,
        };
        let d = decide(input);
        let provider = if d.model.provider.is_empty() { None } else { Some(d.model.provider.clone()) };
        let r = ref_of(&d.model);
        if let Some(p) = &provider {
            *served.entry(p.clone()).or_insert(0.0) += 1.0;
        }
        out.push((provider, r));
    }
    out
}

fn compare_picks(
    id: &str,
    got: &[(Option<String>, Option<String>)],
    expected_providers: &Value,
    expected_refs: &Value,
    mismatches: &mut Vec<String>,
) {
    let ep = expected_providers.as_array().unwrap();
    let er = expected_refs.as_array().unwrap();
    if got.len() != ep.len() {
        mismatches.push(format!("{id}: {} picks, want {}", got.len(), ep.len()));
        return;
    }
    for (i, ((gp, gr), (wp, wr))) in got.iter().zip(ep.iter().zip(er.iter())).enumerate() {
        if *gp != opt_str(wp) || *gr != opt_str(wr) {
            mismatches.push(format!(
                "{id} pick {i}: got ({gp:?}, {gr:?}), want ({:?}, {:?})",
                opt_str(wp),
                opt_str(wr)
            ));
        }
    }
}

#[test]
fn frozen_vectors_21_of_21() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test-vectors/allowance-vectors.json");
    let text = std::fs::read_to_string(path).unwrap();
    let doc: Value = serde_json::from_str(&text).unwrap();
    let cases = doc["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 21, "frozen vector count drifted");
    let mut mismatches: Vec<String> = Vec::new();
    for case in cases {
        let id = case["id"].as_str().unwrap();
        match case["kind"].as_str().unwrap() {
            "sequence" | "single_pick" => {
                let rows = case["rows"].as_array().unwrap();
                let got = run_picks(
                    rows,
                    &case["providers"],
                    None,
                    &case["initialServed"],
                    case["picks"].as_u64().unwrap() as usize,
                    case.get("current").and_then(Value::as_str),
                    case.get("warm").and_then(Value::as_bool),
                );
                compare_picks(id, &got, &case["expectedProviders"], &case["expectedRefs"], &mut mismatches);
            }
            "phased_sequence" => {
                let rows = case["rows"].as_array().unwrap();
                let mut all: Vec<(Option<String>, Option<String>)> = Vec::new();
                for phase in case["phases"].as_array().unwrap() {
                    let elig: Vec<String> = phase["eligibleProviders"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap().to_string())
                        .collect();
                    let got = run_picks(
                        rows,
                        &phase["providers"],
                        Some(&elig),
                        &phase["initialServed"],
                        phase["picks"].as_u64().unwrap() as usize,
                        None,
                        None,
                    );
                    compare_picks(
                        &format!("{id}/{}", phase["label"]),
                        &got,
                        &phase["expectedProviders"],
                        &phase["expectedRefs"],
                        &mut mismatches,
                    );
                    all.extend(got);
                }
                compare_picks(&format!("{id}/top"), &all, &case["expectedProviders"], &case["expectedRefs"], &mut mismatches);
            }
            "snapshot_freshness" => {
                let usage = &case["usage"];
                let age = usage["ageSeconds"].as_i64().unwrap();
                let mut entry = json!({
                    "fetchedAt": NOW_MS - age * 1000,
                    "tightestRemaining": usage["tightestRemaining"],
                    "status": usage["status"],
                });
                entry["resetsAt"] = match usage["resetsAtOffsetSeconds"].as_i64() {
                    Some(off) => json!(NOW_MS + off * 1000),
                    None => Value::Null,
                };
                let exp = &case["expected"];
                let got_fresh = is_fresh(&entry, NOW_MS);
                let got_weight = weight_for(&entry, case["planScale"].as_f64().unwrap_or(1.0), NOW_MS);
                let got_exhausted = is_exhausted(&entry, NOW_MS);
                if got_fresh != exp["fresh"].as_bool().unwrap()
                    || got_weight != exp["weight"].as_f64()
                    || got_exhausted != exp["exhausted"].as_bool().unwrap()
                {
                    mismatches.push(format!(
                        "{id}: got (fresh={got_fresh}, weight={got_weight:?}, exhausted={got_exhausted}), want {exp}"
                    ));
                }
            }
            other => mismatches.push(format!("{id}: unknown kind {other}")),
        }
    }
    assert!(mismatches.is_empty(), "vector mismatches ({}):\n{}", mismatches.len(), mismatches.join("\n"));
}

#[test]
fn tightest_remaining_min_clamp_and_field_precedence() {
    let e = json!({"remaining": {"5h": 0.5, "weekly": 2.0, "monthly": 0.9}});
    assert!(approx(tightest_remaining(&e).unwrap(), 0.5));
    let e = json!({"remaining": {"a": -1.0, "b": 0.5}});
    assert!(approx(tightest_remaining(&e).unwrap(), 0.0));
    let e = json!({"remaining": {"a": "x", "b": 0.25}});
    assert!(approx(tightest_remaining(&e).unwrap(), 0.25));
    let e = json!({"remaining": {}});
    assert_eq!(tightest_remaining(&e), None);
    let e = json!({"status": "ok"});
    assert_eq!(tightest_remaining(&e), None);
    // explicit tightestRemaining wins and clamps
    let e = json!({"tightestRemaining": 1.7, "remaining": {"a": 0.1}});
    assert!(approx(tightest_remaining(&e).unwrap(), 1.0));
    let e = json!({"tightestRemaining": -0.2, "remaining": {"a": 0.1}});
    assert!(approx(tightest_remaining(&e).unwrap(), 0.0));
    // garbage tightestRemaining falls through to remaining
    let e = json!({"tightestRemaining": "x", "remaining": {"a": 0.3}});
    assert!(approx(tightest_remaining(&e).unwrap(), 0.3));
    // bare remaining map also accepted
    let e = json!({"5h": 0.5, "weekly": 0.9});
    assert!(approx(tightest_remaining(&e).unwrap(), 0.5));
    assert_eq!(tightest_remaining(&json!(42)), None);
}

#[test]
fn is_fresh_boundaries_and_resets_at() {
    let mk = |fetched: i64, resets: Value| json!({"fetchedAt": fetched, "resetsAt": resets});
    assert!(is_fresh(&mk(NOW_MS - 240_000, Value::Null), NOW_MS));
    assert!(!is_fresh(&mk(NOW_MS - 240_001, Value::Null), NOW_MS));
    assert!(!is_fresh(&mk(NOW_MS - 60_000, json!(NOW_MS - 1_000)), NOW_MS));
    assert!(!is_fresh(&mk(NOW_MS - 60_000, json!(NOW_MS)), NOW_MS)); // resetsAt == now is stale
    assert!(is_fresh(&mk(NOW_MS - 60_000, json!(NOW_MS + 1_000)), NOW_MS));
    assert!(!is_fresh(&json!({"resetsAt": null}), NOW_MS));
    assert!(!is_fresh(&json!(null), NOW_MS));
    // ISO strings: 2026-12-22T00:00:00Z == 1797897600000
    let e = json!({"fetchedAt": "2026-12-22T00:00:00Z", "resetsAt": null});
    assert!(is_fresh(&e, 1_797_897_600_000 + 240_000));
    assert!(!is_fresh(&e, 1_797_897_600_000 + 240_001));
    // fractional seconds + numeric zone offset: resetsAt 02:00+01:00 == 01:00Z
    let e = json!({"fetchedAt": "2026-12-22T00:00:00.500Z", "resetsAt": "2026-12-22T02:00:00+01:00"});
    assert!(is_fresh(&e, 1_797_897_600_500));
    assert!(!is_fresh(&e, 1_797_897_600_000 + 3_600_000)); // now == resetsAt 01:00Z
}

#[test]
fn is_exhausted_fresh_only_status_or_zero() {
    let fresh_zero = json!({"fetchedAt": NOW_MS, "tightestRemaining": 0.0, "status": "ok"});
    assert!(is_exhausted(&fresh_zero, NOW_MS));
    let fresh_status = json!({"fetchedAt": NOW_MS, "tightestRemaining": 0.5, "status": "exhausted"});
    assert!(is_exhausted(&fresh_status, NOW_MS));
    let fresh_rate = json!({"fetchedAt": NOW_MS, "tightestRemaining": 0.5, "status": "rate_limited"});
    assert!(is_exhausted(&fresh_rate, NOW_MS));
    let stale_zero = json!({"fetchedAt": NOW_MS - 999_999, "tightestRemaining": 0.0, "status": "ok"});
    assert!(!is_exhausted(&stale_zero, NOW_MS));
    let stale_status = json!({"fetchedAt": NOW_MS - 999_999, "tightestRemaining": 0.5, "status": "exhausted"});
    assert!(!is_exhausted(&stale_status, NOW_MS));
    let fresh_ok = json!({"fetchedAt": NOW_MS, "tightestRemaining": 0.5, "status": "ok"});
    assert!(!is_exhausted(&fresh_ok, NOW_MS));
    let fresh_remaining_zero = json!({"fetchedAt": NOW_MS, "remaining": {"5h": 0.0}, "status": "ok"});
    assert!(is_exhausted(&fresh_remaining_zero, NOW_MS));
}

#[test]
fn balanced_weight_soon_expiring_preferred_tightest_caps_unknown_no_boost() {
    // Soon-expiring window (1h) at 0.50 remaining beats the same
    // 0.50 at 6d/30d; a nearly-spent tightest window (0.02) is
    // never boosted past its tightest value; no reset data at all
    // means no boost (plain tightest).
    let soon = json!({"fetchedAt": NOW_MS, "remaining": {"weekly": 0.5},
        "windows": {"weekly": {"remaining": 0.5, "resetsAtMs": NOW_MS + 3_600_000}}});
    let later = json!({"fetchedAt": NOW_MS, "remaining": {"weekly": 0.5, "monthly": 0.5},
        "windows": {"weekly": {"remaining": 0.5, "resetsAtMs": NOW_MS + 6 * 86_400_000},
                    "monthly": {"remaining": 0.5, "resetsAtMs": NOW_MS + 30 * 86_400_000}}});
    let spent_soon = json!({"fetchedAt": NOW_MS, "remaining": {"weekly": 0.9, "monthly": 0.02},
        "windows": {"weekly": {"remaining": 0.9, "resetsAtMs": NOW_MS + 6 * 86_400_000},
                    "monthly": {"remaining": 0.02, "resetsAtMs": NOW_MS + 3_600_000}}});
    let no_reset = json!({"fetchedAt": NOW_MS, "remaining": {"weekly": 0.5}});
    let soon_w = balanced_headroom_weight(&soon, NOW_MS).unwrap();
    let later_w = balanced_headroom_weight(&later, NOW_MS).unwrap();
    let spent_w = balanced_headroom_weight(&spent_soon, NOW_MS).unwrap();
    assert!(soon_w > later_w * 1.5, "soon {soon_w} must beat later {later_w}");
    assert!(soon_w <= 1.0, "boost capped at 2x tightest: {soon_w}");
    assert!(spent_w <= 0.02 * 2.0 + 1e-9 && spent_w < later_w * 0.2, "tightest caps spent (<=2x tightest, still near-zero): {spent_w} vs later {later_w}");
    assert!((balanced_headroom_weight(&no_reset, NOW_MS).unwrap() - 0.5).abs() < 1e-9);
    assert_eq!(balanced_headroom_weight(&soon, NOW_MS + 300_000), None, "stale = unknown");
    // Go account `-free` models are free-first; non-free Go models stay
    // metered. Explicit `kind: "paid"` still wins.
    let go_prov = json!({"opencode-go": {"type": "opencode-go", "plan": "go"}});
    assert!(is_free_ref("opencode-go/model-free", Some(&go_prov)));
    assert!(!is_free_ref("opencode-go/model", Some(&go_prov)));
}

#[test]
fn weight_for_fresh_only_times_scale() {
    let e = json!({"fetchedAt": NOW_MS, "remaining": {"5h": 0.25, "weekly": 0.9}});
    assert!(approx(weight_for(&e, 2.0, NOW_MS).unwrap(), 0.5));
    let stale = json!({"fetchedAt": NOW_MS - 240_001, "remaining": {"5h": 0.25}});
    assert_eq!(weight_for(&stale, 2.0, NOW_MS), None);
    let nodata = json!({"fetchedAt": NOW_MS, "remaining": {}});
    assert_eq!(weight_for(&nodata, 2.0, NOW_MS), None);
}

#[test]
fn plan_scale_for_chain() {
    let doc = json!({
        "providers": {"p1": {"planScale": 2.0}, "p2": {"planScale": 0}, "p3": {"planScale": "garbage"}, "p4": {"planScale": -1.0}},
        "usage": {"p1": {"planScale": 9.0}, "p2": {"planScale": 3.0}, "p3": {"planScale": 4.0}, "p4": {"planScale": "x"}}
    });
    assert!(approx(plan_scale_for(&doc, "p1"), 2.0)); // providers wins
    assert!(approx(plan_scale_for(&doc, "p2"), 3.0)); // 0 falls through to entry
    assert!(approx(plan_scale_for(&doc, "p3"), 4.0)); // garbage string falls through
    assert!(approx(plan_scale_for(&doc, "p4"), 1.0)); // both invalid -> 1.0
    assert!(approx(plan_scale_for(&doc, "absent"), 1.0));
    // providers-subtree-as-doc mode
    let sub = json!({"p1": {"planScale": 5.0}});
    assert!(approx(plan_scale_for(&sub, "p1"), 5.0));
}

#[test]
fn is_free_ref_explicit_kind_wins_both_directions() {
    let providers = json!({
        "opencode-go": {"kind": "free"},
        "opencode": {"kind": "paid"},
        "prov-x": {"kind": "bogus"}
    });
    let p = Some(&providers);
    assert!(is_free_ref("opencode-go/some-model#max", p)); // explicit free beats paid heuristic
    assert!(!is_free_ref("opencode/model#max", p)); // explicit paid beats opencode heuristic
    assert!(is_free_ref("prov-x/model-free#low", p)); // garbage kind = unset -> -free heuristic
    assert!(is_free_ref("opencode/model", None)); // provider heuristic
    assert!(is_free_ref("someone/model-free", None)); // suffix heuristic
    assert!(!is_free_ref("someone/model", None));
    assert!(!is_free_ref("noslash", None));
    assert!(!is_free_ref("/model", None));
    assert!(!is_free_ref("prov/", None));
    assert!(is_free_ref_value(&json!({"providerID": "opencode", "modelID": "m"}), None));
    assert!(is_free_ref_value(&json!({"provider": "x", "model": "m-free"}), None));
    assert!(!is_free_ref_value(&json!(42), None));
}

#[test]
fn parse_go_usage_windows_and_tightest_reset() {
    let reset_ms: i64 = 1_797_897_600_000;
    let payload = json!({"usage": {
        "rolling": {"percent": 58, "resetsAt": 1797897600},
        "weekly": {"percent": "20", "resetsAt": reset_ms},
        "monthly": {"percent": 150, "resetsAt": "2026-12-22T00:00:00Z"}
    }});
    let g = parse_go_usage(&payload);
    assert!(approx(g.remaining["5h"], 0.42));
    assert!(approx(g.remaining["weekly"], 0.8));
    assert!(approx(g.remaining["monthly"], 0.0));
    assert_eq!(g.resets_at.as_deref(), Some("2026-12-22T00:00:00.000Z")); // tightest = monthly

    // windows missing percent or reset are skipped; earliest tightest wins ties
    let payload = json!({"usage": {
        "rolling": {"percent": 50},
        "weekly": {"percent": 50, "resetsAt": reset_ms},
        "monthly": {"percent": 50, "resetsAt": reset_ms}
    }});
    let g = parse_go_usage(&payload);
    assert!(!g.remaining.contains_key("5h"));
    assert_eq!(g.remaining.len(), 2);
    assert_eq!(g.resets_at.as_deref(), Some("2026-12-22T00:00:00.000Z"));

    let g = parse_go_usage(&json!(null));
    assert!(g.remaining.is_empty() && g.resets_at.is_none());
    let g = parse_go_usage(&json!({"usage": "nope"}));
    assert!(g.remaining.is_empty() && g.resets_at.is_none());
}

#[test]
fn parse_allowance_doc_bom_and_non_object() {
    assert_eq!(parse_allowance_doc("\u{feff}{\"a\": 1}").unwrap(), json!({"a": 1}));
    assert_eq!(parse_allowance_doc("{\"a\": 1}").unwrap(), json!({"a": 1}));
    assert_eq!(parse_allowance_doc("{bad"), None);
    assert_eq!(parse_allowance_doc("[1,2]"), None);
    assert_eq!(parse_allowance_doc("\"x\""), None);
    assert_eq!(parse_allowance_doc("null"), None);
    assert_eq!(parse_allowance_doc("\u{feff}{bad"), None);
}

#[test]
fn apply_usage_entry_preserves_providers_and_unknowns() {
    let doc = json!({"providers": {"p1": {"planScale": 2}}, "usage": {"p2": {"status": "ok"}}, "extra": {"keep": 1}});
    let out = apply_usage_entry(&doc, "p1", &json!({"tightestRemaining": 0.5}));
    assert_eq!(out["providers"]["p1"]["planScale"], json!(2));
    assert_eq!(out["usage"]["p2"]["status"], json!("ok"));
    assert_eq!(out["usage"]["p1"]["tightestRemaining"], json!(0.5));
    assert_eq!(out["extra"]["keep"], json!(1));
    // missing providers/usage -> created; non-object doc -> fresh object
    let out = apply_usage_entry(&json!({}), "p9", &json!({"a": 1}));
    assert_eq!(out["providers"], json!({}));
    assert_eq!(out["usage"]["p9"]["a"], json!(1));
    let out = apply_usage_entry(&json!([1]), "p9", &json!({"a": 1}));
    assert_eq!(out["usage"]["p9"]["a"], json!(1));
}

#[test]
fn env_var_for_provider_sanitizes() {
    assert_eq!(env_var_for_provider("opencode-go-a2"), "ALLOWANCE_KEY_OPENCODE_GO_A2");
    assert_eq!(env_var_for_provider("prov x.y"), "ALLOWANCE_KEY_PROV_X_Y");
    assert_eq!(env_var_for_provider(""), "ALLOWANCE_KEY_");
    assert_eq!(env_var_for_provider("ALREADY_OK9"), "ALLOWANCE_KEY_ALREADY_OK9");
}

// ---------- per-model Go plan weights (share-go change) ----------

fn go_limits() -> Value {
    json!({"models": {
        "deepseek-v4.1-flash": {"go": 100, "go-plus": 200, "go-teams": 110},
        "muse-ember-1.1": {"go": 100, "go-plus": 400, "go-teams": 110}
    }})
}

#[test]
fn go_headroom_is_tightest_window_and_ignores_absent() {
    // A nearly used 5h window dominates even with a healthy week/month.
    let e = json!({"remaining": {"5h": 0.1, "weekly": 0.9, "monthly": 0.9}});
    assert!(approx(go_headroom(&e).unwrap(), 0.1));
    // Tightest window wins unscaled: monthly 0.1 is the tightest.
    let e = json!({"remaining": {"5h": 0.9, "weekly": 0.9, "monthly": 0.1}});
    assert!(approx(go_headroom(&e).unwrap(), 0.1));
    // A lone window is its own min (no scaling up).
    let e = json!({"remaining": {"weekly": 0.2}});
    assert!(approx(go_headroom(&e).unwrap(), 0.2));
    // Weekly tightest: no 2.5x scaling (scaling would have given 0.65).
    let e = json!({"remaining": {"5h": 0.9, "weekly": 0.26}});
    assert!(approx(go_headroom(&e).unwrap(), 0.26));
    // Unknown window names are not the named windows: no data.
    let e = json!({"remaining": {"7d": 0.2}});
    assert_eq!(go_headroom(&e), None);
    assert_eq!(go_headroom(&json!({})), None);
}

#[test]
fn go_plan_factor_from_limits_with_fallbacks() {
    let limits = go_limits();
    assert!(approx(go_plan_factor("go-plus", "deepseek-v4.1-flash", Some(&limits)), 2.0));
    assert!(approx(go_plan_factor("go-plus", "muse-ember-1.1", Some(&limits)), 4.0));
    assert!(approx(go_plan_factor("go", "deepseek-v4.1-flash", Some(&limits)), 1.0));
    assert!(approx(go_plan_factor("go-teams", "deepseek-v4.1-flash", Some(&limits)), 1.1));
    // Model not listed, or no limits data yet: fallback factors 1 / 4 / 1.1.
    assert!(approx(go_plan_factor("go-plus", "hy4", Some(&limits)), 4.0));
    assert!(approx(go_plan_factor("go-teams", "hy4", None), 1.1));
    assert!(approx(go_plan_factor("go-plus", "muse-ember-1.1", None), 4.0));
    assert!(approx(go_plan_factor("go", "muse-ember-1.1", None), 1.0));
    assert!(approx(go_plan_factor("custom", "muse-ember-1.1", Some(&limits)), 1.0));
}

#[test]
fn named_plan_ref_weight_uses_headroom_times_factor() {
    let doc = json!({
        "providers": {
            "opencode-go": {"plan": "go-plus"},
            "opencode-go-a2": {"plan": "go"},
            "opencode-go-x": {"plan": "custom"}
        }
    });
    let limits = go_limits();
    let fresh = json!({"fetchedAt": NOW_MS, "status": "ok", "remaining": {"5h": 0.5, "weekly": 1.0, "monthly": 1.0}});
    // Equal remaining: go-plus deepseek (2x) weighs double the go account.
    let plus = ref_weight_for(&doc, "opencode-go", &fresh, "deepseek-v4.1-flash", Some(&limits), NOW_MS).unwrap();
    let plain = ref_weight_for(&doc, "opencode-go-a2", &fresh, "deepseek-v4.1-flash", Some(&limits), NOW_MS).unwrap();
    assert!(approx(plus, 1.0), "plus={plus}");
    assert!(approx(plain, 0.5), "plain={plain}");
    assert!(approx(plus / plain, 2.0));
    // Plan factor still skews on tightest-window headroom (no window
    // scaling): 26% weekly is the tightest, so go-plus (2x) weighs
    // double the plain go account at the same usage.
    let weekly_tight = json!({"fetchedAt": NOW_MS, "status": "ok", "remaining": {"5h": 0.9, "weekly": 0.26}});
    let plus = ref_weight_for(&doc, "opencode-go", &weekly_tight, "deepseek-v4.1-flash", Some(&limits), NOW_MS).unwrap();
    let plain = ref_weight_for(&doc, "opencode-go-a2", &weekly_tight, "deepseek-v4.1-flash", Some(&limits), NOW_MS).unwrap();
    assert!(approx(plus, 0.52), "plus={plus}");
    assert!(approx(plain, 0.26), "plain={plain}");
    assert!(approx(plus / plain, 2.0));
    // Unnamed/custom plan keeps today's behaviour: no per-ref weight.
    assert_eq!(ref_weight_for(&doc, "opencode-go-x", &fresh, "deepseek-v4.1-flash", Some(&limits), NOW_MS), None);
    assert_eq!(ref_weight_for(&doc, "opencode-go-absent", &fresh, "deepseek-v4.1-flash", Some(&limits), NOW_MS), None);
    // Stale entry is unknown, never a weight.
    let stale = json!({"fetchedAt": NOW_MS - 300_000, "status": "ok", "remaining": {"5h": 0.5}});
    assert_eq!(ref_weight_for(&doc, "opencode-go", &stale, "deepseek-v4.1-flash", Some(&limits), NOW_MS), None);
    // Exhausted (5h fully used) weighs 0 for every model.
    let used = json!({"fetchedAt": NOW_MS, "status": "ok", "remaining": {"5h": 0.0, "weekly": 0.9, "monthly": 0.9}});
    assert_eq!(ref_weight_for(&doc, "opencode-go", &used, "deepseek-v4.1-flash", Some(&limits), NOW_MS), Some(0.0));
}
