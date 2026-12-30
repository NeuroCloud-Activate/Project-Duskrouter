use autorouter_core_impl::selector::{
    clear_dedupe_on_execution_started, is_fallback_error, model_key, next_candidate,
    normalize_config, parse_model_ref, pick_pin, prompt_guard, resolve_role, retry_decision,
    validate_selector_config, FallbackError, PickSnapshot, PromptAction, RetryDecisionInput,
    SelectorSession, AFFINITY_WARM_MS,
};
use autorouter_core_impl::ModelRef;
use std::collections::{BTreeMap, HashMap, HashSet};

fn r(s: &str) -> ModelRef {
    parse_model_ref(s).expect(s)
}
fn refs(list: &[&str]) -> Vec<ModelRef> {
    list.iter().map(|s| r(s)).collect()
}
fn key(s: &str) -> String {
    model_key(&r(s))
}
fn set(list: &[&str]) -> HashSet<String> {
    list.iter().map(|s| key(s)).collect()
}
fn raw_set(list: &[&str]) -> HashSet<String> {
    list.iter().map(|s| s.to_string()).collect()
}
#[allow(clippy::too_many_arguments)]
fn nc(
    route: &[ModelRef],
    current: Option<&ModelRef>,
    cooled: &HashSet<String>,
    groups: &[Vec<String>],
    active: Option<&HashSet<String>>,
    exhausted: Option<&HashSet<String>>,
) -> Option<ModelRef> {
    next_candidate(route, current, cooled, groups, active, exhausted)
}
fn nc_plain(
    route: &[ModelRef],
    current: Option<&ModelRef>,
    cooled: &HashSet<String>,
    groups: &[Vec<String>],
) -> Option<ModelRef> {
    nc(route, current, cooled, groups, None, None)
}
fn err(typ: Option<&str>, message: Option<&str>, status: Option<f64>) -> FallbackError {
    FallbackError {
        typ: typ.map(|s| s.to_string()),
        message: message.map(|s| s.to_string()),
        status,
    }
}
fn snap() -> PickSnapshot {
    PickSnapshot::default()
}
fn weights(list: &[(&str, f64)]) -> HashMap<String, f64> {
    list.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}
fn groups_of(list: &[&[&str]]) -> Vec<Vec<String>> {
    list.iter()
        .map(|g| g.iter().map(|s| s.to_string()).collect())
        .collect()
}
#[allow(clippy::too_many_arguments)]
fn session(
    parent: Option<&str>,
    agent: Option<&str>,
    model: Option<&str>,
    created: Option<i64>,
) -> SelectorSession {
    SelectorSession {
        parent_id: parent.map(|s| s.to_string()),
        agent: agent.map(|s| s.to_string()),
        model: model.map(r),
        time_created: created,
    }
}

// ---------- parse_model_ref ----------

#[test]
fn parse_ok_and_default_variant() {
    assert_eq!(r("p/m#high").variant.as_deref(), Some("high"));
    assert_eq!(r("p/m#default").variant, None);
    assert_eq!(r("p/a/b").model, "a/b");
}
#[test]
fn parse_rejects_strict() {
    for bad in ["", "ab", "/m", "p/", "p/m#", "p/m#x#y"] {
        assert!(parse_model_ref(bad).is_err(), "{bad}");
    }
}

// ---------- is_fallback_error ----------

#[test]
fn fallback_pattern_hit_case_insensitive() {
    let e = err(None, Some("hit RATE LIMIT exceeded"), None);
    assert!(is_fallback_error(&e, &["rate limit".to_string()]));
    let e2 = err(Some("Provider.Timeout"), None, None);
    assert!(is_fallback_error(&e2, &["provider.timeout".to_string()]));
}
#[test]
fn fallback_pattern_miss_and_near_miss() {
    let e = err(None, Some("rate  limit"), None);
    assert!(!is_fallback_error(&e, &["rate limit".to_string()]));
    let e2 = err(None, Some("something else"), None);
    assert!(!is_fallback_error(&e2, &["rate limit".to_string()]));
    assert!(!is_fallback_error(&e2, &["".to_string()]));
}
#[test]
fn fallback_no_route_unconditional() {
    let e = err(Some("provider.no-route"), Some("Model unavailable"), None);
    assert!(is_fallback_error(&e, &[]));
    assert!(is_fallback_error(&e, &["nope".to_string()]));
}
#[test]
fn fallback_status_classes() {
    for st in [429, 401, 403, 408, 500, 502, 503] {
        assert!(is_fallback_error(&err(None, None, Some(st as f64)), &[]), "{st}");
    }
    for st in [200, 400, 404, 422] {
        assert!(!is_fallback_error(&err(None, None, Some(st as f64)), &[]), "{st}");
    }
}

// ---------- next_candidate ----------

#[test]
fn walk_skips_cooled() {
    let route = refs(&["p/a", "p/b", "p/c"]);
    let cur = r("p/a");
    assert_eq!(
        nc_plain(&route, Some(&cur), &set(&["p/b"]), &[]),
        Some(r("p/c"))
    );
}
#[test]
fn walk_all_cooled_returns_last() {
    let route = refs(&["p/a", "p/b", "p/c"]);
    let cur = r("p/a");
    assert_eq!(
        nc_plain(&route, Some(&cur), &set(&["p/b", "p/c"]), &[]),
        Some(r("p/c"))
    );
}
#[test]
fn walk_end_unknown_and_none() {
    let route = refs(&["p/a", "p/b"]);
    assert_eq!(nc_plain(&route, Some(&r("p/b")), &HashSet::new(), &[]), None);
    assert_eq!(nc_plain(&route, Some(&r("p/z")), &HashSet::new(), &[]), None);
    assert_eq!(nc_plain(&route, None, &HashSet::new(), &[]), None);
    assert_eq!(nc_plain(&route, Some(&r("p/a")), &HashSet::new(), &[]), Some(r("p/b")));
}
#[test]
fn walk_exact_variant_wins_within_group() {
    let route = refs(&["p/m#low", "p/m#high", "p/other"]);
    let groups = groups_of(&[&["p/m#low", "p/m#high"]]);
    // exact-variant position is #high (last group member): wraps to group start.
    assert_eq!(
        nc_plain(&route, Some(&r("p/m#high")), &HashSet::new(), &groups),
        Some(r("p/m#low"))
    );
    // variant-insensitive position for a no-variant current finds first match.
    assert_eq!(
        nc_plain(&route, Some(&r("p/m")), &HashSet::new(), &groups),
        Some(r("p/m#high"))
    );
}
#[test]
fn walk_group_wrap_and_leave_group() {
    let route = refs(&["p/g1", "p/g2", "p/x", "p/y"]);
    let groups = groups_of(&[&["p/g1", "p/g2"]]);
    assert_eq!(
        nc_plain(&route, Some(&r("p/g2")), &HashSet::new(), &groups),
        Some(r("p/g1"))
    );
    assert_eq!(
        nc_plain(&route, Some(&r("p/g2")), &set(&["p/g1"]), &groups),
        Some(r("p/x"))
    );
}
#[test]
fn walk_group_forward_skips_cooled_member() {
    let route = refs(&["p/g1", "p/g2", "p/g3", "p/x"]);
    let groups = groups_of(&[&["p/g1", "p/g2", "p/g3"]]);
    assert_eq!(
        nc_plain(&route, Some(&r("p/g1")), &set(&["p/g2"]), &groups),
        Some(r("p/g3"))
    );
}
#[test]
fn walk_group_all_used_returns_last_entry() {
    let route = refs(&["p/g1", "p/g2", "p/x", "p/y"]);
    let groups = groups_of(&[&["p/g1", "p/g2"]]);
    assert_eq!(
        nc_plain(&route, Some(&r("p/g1")), &set(&["p/g2", "p/x", "p/y"]), &groups),
        Some(r("p/y"))
    );
}

// ---------- pick_pin ----------

#[test]
fn pick_no_groups_first_active_not_cooled_else_last() {
    let route = refs(&["p/a", "p/b"]);
    let mut s = snap();
    s.cooled = set(&["p/a"]);
    let (pin, delta) = pick_pin(&route, &s, &[]);
    assert_eq!(pin, r("p/b"));
    assert!(delta.is_empty());
    let mut s2 = snap();
    s2.active = Some(set(&["p/b"]));
    assert_eq!(pick_pin(&route, &s2, &[]).0, r("p/b"));
    let mut s3 = snap();
    s3.cooled = set(&["p/a", "p/b"]);
    assert_eq!(pick_pin(&route, &s3, &[]).0, r("p/b"));
}
#[test]
fn pick_warm_group_current_stays() {
    let route = refs(&["pa/a", "pb/b"]);
    let groups = groups_of(&[&["pa/a", "pb/b"]]);
    let mut s = snap();
    s.weights = weights(&[("pa", 100.0), ("pb", 1.0)]);
    s.current = Some(r("pb/b"));
    s.warm = true;
    let (pin, delta) = pick_pin(&route, &s, &groups);
    assert_eq!(pin, r("pb/b"));
    assert!(delta.is_empty());
}
#[test]
fn pick_warm_ineligible_falls_through() {
    let route = refs(&["pa/a", "pb/b"]);
    let groups = groups_of(&[&["pa/a", "pb/b"]]);
    let mut s = snap();
    s.weights = weights(&[("pa", 1.0), ("pb", 1.0)]);
    s.current = Some(r("pb/b"));
    s.warm = true;
    s.cooled = set(&["pb/b"]);
    assert_eq!(pick_pin(&route, &s, &groups).0, r("pa/a"));
}
#[test]
fn pick_free_first_and_zero_weight_free_excluded() {
    let route = refs(&["pa/a", "pb/b"]);
    let groups = groups_of(&[&["pa/a", "pb/b"]]);
    let mut s = snap();
    s.weights = weights(&[("pa", 100.0)]);
    s.free = set(&["pb/b"]);
    let (pin, delta) = pick_pin(&route, &s, &groups);
    assert_eq!(pin, r("pb/b"));
    assert_eq!(delta.get("pb"), Some(&1.0));
    let mut s2 = snap();
    s2.weights = weights(&[("pa", 100.0), ("pb", 0.0)]);
    s2.free = set(&["pb/b"]);
    assert_eq!(pick_pin(&route, &s2, &groups).0, r("pa/a"));
    let mut s3 = snap();
    s3.weights = weights(&[("pa", 100.0), ("pb", f64::NAN)]);
    s3.free = set(&["pb/b"]);
    assert_eq!(pick_pin(&route, &s3, &groups).0, r("pa/a"));
}
#[test]
fn pick_deficit_rr_and_tie_to_earliest() {
    let route = refs(&["pa/a", "pb/b"]);
    let groups = groups_of(&[&["pa/a", "pb/b"]]);
    let mut s = snap();
    s.weights = weights(&[("pa", 1.0), ("pb", 3.0)]);
    let (pin, delta) = pick_pin(&route, &s, &groups);
    assert_eq!(pin, r("pb/b"));
    assert_eq!(delta.get("pb"), Some(&1.0));
    // counter falls back to sum(served)=1: deficits tie at 0.5, earliest wins.
    let mut s2 = snap();
    s2.weights = weights(&[("pa", 1.0), ("pb", 3.0)]);
    s2.served = weights(&[("pb", 1.0)]);
    let (pin2, delta2) = pick_pin(&route, &s2, &groups);
    assert_eq!(pin2, r("pa/a"));
    assert_eq!(delta2.get("pa"), Some(&1.0));
    assert_eq!(s2.served.get("pb"), Some(&1.0));
}
#[test]
fn pick_unknown_paid_excluded_and_all_unknown_first() {
    let route = refs(&["pa/a", "pb/b"]);
    let groups = groups_of(&[&["pa/a", "pb/b"]]);
    let mut s = snap();
    s.weights = weights(&[("pb", 2.0)]);
    assert_eq!(pick_pin(&route, &s, &groups).0, r("pb/b"));
    let s2 = snap();
    let (pin, delta) = pick_pin(&route, &s2, &groups);
    assert_eq!(pin, r("pa/a"));
    assert!(delta.is_empty());
}
#[test]
fn pick_exhausted_skipped_and_used_up_group_left() {
    let route = refs(&["pa/a", "pb/b"]);
    let groups = groups_of(&[&["pa/a", "pb/b"]]);
    let mut s = snap();
    s.weights = weights(&[("pa", 10.0), ("pb", 1.0)]);
    s.exhausted = set(&["pa/a"]);
    assert_eq!(pick_pin(&route, &s, &groups).0, r("pb/b"));
    let route2 = refs(&["pa/a", "pb/b", "pc/x"]);
    let mut s2 = snap();
    s2.weights = weights(&[("pa", 10.0), ("pb", 1.0)]);
    s2.exhausted = set(&["pa/a", "pb/b"]);
    let (pin, delta) = pick_pin(&route2, &s2, &groups);
    assert_eq!(pin, r("pc/x"));
    assert!(delta.is_empty());
}
#[test]
fn pick_first_not_in_group_returns_first() {
    let route = refs(&["pz/x", "pa/a", "pb/b"]);
    let groups = groups_of(&[&["pa/a", "pb/b"]]);
    let mut s = snap();
    s.weights = weights(&[("pa", 1.0), ("pb", 9.0)]);
    let (pin, delta) = pick_pin(&route, &s, &groups);
    assert_eq!(pin, r("pz/x"));
    assert!(delta.is_empty());
}
#[test]
fn pick_distinct_provider_first_row_of_winner() {
    let route = refs(&["pa/m1", "pa/m2", "pb/m3"]);
    let groups = groups_of(&[&["pa/m1", "pa/m2", "pb/m3"]]);
    let mut s = snap();
    s.weights = weights(&[("pa", 1.0), ("pb", 1.0)]);
    assert_eq!(pick_pin(&route, &s, &groups).0, r("pa/m1"));
}

// ---------- prompt_guard ----------

fn guard_snap() -> PickSnapshot {
    let mut s = snap();
    s.weights = weights(&[("pa", 1.0), ("pb", 10.0)]);
    s.groups = groups_of(&[&["pa/a", "pb/b"]]);
    s
}
#[test]
fn guard_new_child_pins() {
    let route = refs(&["pa/a", "pb/b"]);
    let sess = session(Some("parent"), None, Some("pa/a"), Some(1000));
    let mut s = guard_snap();
    s.first_sight = true;
    let d = prompt_guard(&sess, &route, &s, 1000, 2000);
    assert_eq!(d.action, PromptAction::Pin);
    assert_eq!(d.pin, Some(r("pb/b")));
    assert!(d.reason.contains("new child"), "{}", d.reason);
}
#[test]
fn guard_cold_enters_and_warm_boundary_stays() {
    let route = refs(&["pa/a", "pb/b"]);
    let sess = session(Some("parent"), None, Some("pa/a"), Some(0));
    let mut s = guard_snap();
    s.last_used_at_ms = Some(2000 - AFFINITY_WARM_MS - 1);
    let d = prompt_guard(&sess, &route, &s, 1000, 2000 + AFFINITY_WARM_MS);
    assert_eq!(d.action, PromptAction::Pin, "{}", d.reason);
    assert!(d.reason.contains("cold"), "{}", d.reason);
    let mut s2 = guard_snap();
    s2.last_used_at_ms = Some(2000);
    let d2 = prompt_guard(&sess, &route, &s2, 1000, 2000 + AFFINITY_WARM_MS);
    assert_eq!(d2.action, PromptAction::Skip);
}
#[test]
fn guard_exhausted_and_cooled_enter() {
    let route = refs(&["pa/a", "pb/b"]);
    let sess = session(Some("parent"), None, Some("pa/a"), Some(0));
    let mut s = guard_snap();
    s.last_used_at_ms = Some(2000);
    s.exhausted = set(&["pa/a"]);
    let d = prompt_guard(&sess, &route, &s, 1000, 2000);
    assert_eq!(d.action, PromptAction::Pin);
    assert_eq!(d.pin, Some(r("pb/b")));
    let mut s2 = guard_snap();
    s2.last_used_at_ms = Some(2000);
    s2.cooled = set(&["pa/a"]);
    let d2 = prompt_guard(&sess, &route, &s2, 1000, 2000);
    assert_eq!(d2.action, PromptAction::Pin);
    assert!(d2.reason.contains("exhausted") || d2.reason.contains("cooled"), "{}", d2.reason);
}
#[test]
fn guard_preexisting_and_hand_switched_warm_stay() {
    let route = refs(&["pa/a", "pb/b"]);
    // Pre-existing child (created before start), no affinity record: not re-pinned.
    let sess = session(Some("parent"), None, Some("pa/a"), Some(999));
    let d = prompt_guard(&sess, &route, &guard_snap(), 1000, 2000);
    assert_eq!(d.action, PromptAction::Skip);
    assert_eq!(d.pin, None);
    // Hand-switched within the warm hour stays, even though weights favour pa.
    let sess2 = session(Some("parent"), None, Some("pb/b"), Some(0));
    let mut s = guard_snap();
    s.last_used_at_ms = Some(1500);
    let d2 = prompt_guard(&sess2, &route, &s, 1000, 2000);
    assert_eq!(d2.action, PromptAction::Skip);
}
#[test]
fn guard_primary_with_model_and_child_on_route_skip() {
    let route = refs(&["pa/a", "pb/b"]);
    let mut s = guard_snap();
    s.last_used_at_ms = Some(2000);
    let primary = session(None, Some("implementer"), Some("pa/a"), None);
    assert_eq!(prompt_guard(&primary, &route, &s, 1000, 2000).action, PromptAction::Skip);
    let primary_off = session(None, None, Some("pz/x"), None);
    assert_eq!(prompt_guard(&primary_off, &route, &s, 1000, 2000).action, PromptAction::Skip);
    let child = session(Some("parent"), None, Some("pb/b"), Some(0));
    assert_eq!(prompt_guard(&child, &route, &s, 1000, 2000).action, PromptAction::Skip);
}
#[test]
fn guard_child_nonroute_or_no_model_pins_and_no_route_skips() {
    let route = refs(&["pa/a", "pb/b"]);
    let s = guard_snap();
    let off = session(Some("parent"), None, Some("pz/x"), Some(0));
    let d = prompt_guard(&off, &route, &s, 1000, 2000);
    assert_eq!(d.action, PromptAction::Pin);
    assert_eq!(d.pin, Some(r("pb/b")));
    let none = session(Some("parent"), None, None, Some(0));
    assert_eq!(prompt_guard(&none, &route, &s, 1000, 2000).pin, Some(r("pb/b")));
    let d2 = prompt_guard(&none, &[], &s, 1000, 2000);
    assert_eq!(d2.action, PromptAction::Skip);
    assert!(d2.reason.contains("no route"), "{}", d2.reason);
}

// ---------- retry_decision / dedupe clear ----------

fn retry_input(switch_success: bool) -> RetryDecisionInput {
    RetryDecisionInput {
        error: Some(err(Some("provider.no-route"), None, None)),
        patterns: vec![],
        route: refs(&["p/a", "p/b"]),
        current: Some(r("p/a")),
        cooled: HashSet::new(),
        groups: vec![],
        active: None,
        exhausted: None,
        switch_success,
        switched_at_ms: None,
        now_ms: 0,
    }
}
#[test]
fn retry_decision_shape_only_on_switch_success() {
    let d = retry_decision(&retry_input(true)).expect("decision");
    assert!(d.retry);
    assert_eq!(d.delay, 0);
    assert_eq!(d.candidate, r("p/b"));
    assert!(retry_decision(&retry_input(false)).is_none());
}
#[test]
fn retry_decision_rejects_nonfallback_and_deduped() {
    let mut i = retry_input(true);
    i.error = Some(err(None, Some("nope"), Some(404.0)));
    assert!(retry_decision(&i).is_none());
    let mut i2 = retry_input(true);
    i2.switched_at_ms = Some(1000);
    i2.now_ms = 5000;
    assert!(retry_decision(&i2).is_none());
}
#[test]
fn execution_started_clears_dedupe_without_mutating_input() {
    let mut dedupe: HashMap<String, i64> = HashMap::new();
    dedupe.insert("s1".to_string(), 123);
    dedupe.insert("s2".to_string(), 456);
    let out = clear_dedupe_on_execution_started(&dedupe, "s1");
    assert!(!out.contains_key("s1"));
    assert_eq!(out.get("s2"), Some(&456));
    assert!(dedupe.contains_key("s1"));
}

// ---------- normalize_config / resolve_role ----------

#[test]
fn normalize_clamps_route_to_seven() {
    let mut roles: BTreeMap<String, Vec<String>> = BTreeMap::new();
    roles.insert(
        "implementer".to_string(),
        (0..9).map(|i| format!("p/m{i}")).collect(),
    );
    roles.insert("bad".to_string(), vec!["no-slash".to_string(), "p/ok".to_string()]);
    let out = normalize_config(&roles, &BTreeMap::new());
    assert_eq!(out.routes["implementer"].len(), 7);
    assert_eq!(out.routes["implementer"][6], r("p/m6"));
    assert_eq!(out.routes["bad"].len(), 1);
}
#[test]
fn normalize_share_groups_lenient_pruned_first_claim_wins() {
    let mut roles: BTreeMap<String, Vec<String>> = BTreeMap::new();
    roles.insert(
        "implementer".to_string(),
        vec!["p/a#default".to_string(), "p/b#low".to_string(), "p/c".to_string(), "p/d".to_string()],
    );
    let mut sg: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
    sg.insert(
        "implementer".to_string(),
        vec![
            vec!["p/a#default".to_string(), "p/absent".to_string(), "p/a".to_string(), "p/b#low".to_string()],
            vec!["p/b#low".to_string(), "p/c".to_string()],
            vec!["p/d".to_string()],
            vec!["garbage".to_string(), "p/c".to_string(), "p/d".to_string()],
        ],
    );
    sg.insert("ghost".to_string(), vec![vec!["p/a".to_string(), "p/b#low".to_string()]]);
    let out = normalize_config(&roles, &sg);
    // Group1 kept [a,b#low]; group2 loses b (claimed) -> [c] dropped;
    // group3 [d] dropped; group4 keeps [c,d] (c/d were never claimed by dropped groups).
    assert_eq!(
        out.share_groups["implementer"],
        vec![
            vec!["p/a".to_string(), "p/b#low".to_string()],
            vec!["p/c".to_string(), "p/d".to_string()],
        ]
    );
    assert!(!out.share_groups.contains_key("ghost"));
}
#[test]
fn resolve_role_agent_then_default_then_none() {
    let mut routes: BTreeMap<String, Vec<ModelRef>> = BTreeMap::new();
    routes.insert("implementer".to_string(), refs(&["p/a"]));
    routes.insert("default".to_string(), refs(&["p/b"]));
    let a = session(None, Some("implementer"), None, None);
    assert_eq!(resolve_role(&a, &routes).as_deref(), Some("implementer"));
    let b = session(Some("parent"), Some("unknown"), None, None);
    assert_eq!(resolve_role(&b, &routes).as_deref(), Some("default"));
    let c = session(None, Some("unknown"), None, None);
    assert_eq!(resolve_role(&c, &routes), None);
    let mut no_default = routes.clone();
    no_default.remove("default");
    assert_eq!(resolve_role(&b, &no_default), None);
}

// ---------- FIX-FIRST: next_candidate active/exhausted (B1) ----------

#[test]
fn walk_group_skips_inactive_and_exhausted_forward_and_wrap() {
    let route = refs(&["p/g1", "p/g2", "p/g3", "p/x"]);
    let groups = groups_of(&[&["p/g1", "p/g2", "p/g3"]]);
    let none: &HashSet<String> = &HashSet::new();
    // Forward: g2 inactive -> g3.
    let active = raw_set(&["p/g1", "p/g3", "p/x"]);
    assert_eq!(
        nc(&route, Some(&r("p/g1")), none, &groups, Some(&active), None),
        Some(r("p/g3"))
    );
    // Forward: g2 exhausted -> g3.
    let exhausted = raw_set(&["p/g2"]);
    assert_eq!(
        nc(&route, Some(&r("p/g1")), none, &groups, None, Some(&exhausted)),
        Some(r("p/g3"))
    );
    // Wrap: current g3 (last member), g1/g2 inactive -> leave group -> x.
    assert_eq!(
        nc(&route, Some(&r("p/g3")), none, &groups, Some(&raw_set(&["p/g3", "p/x"])), None),
        Some(r("p/x"))
    );
    // Wrap: current g3, g1/g2 exhausted -> leave group -> x.
    assert_eq!(
        nc(&route, Some(&r("p/g3")), none, &groups, None, Some(&raw_set(&["p/g1", "p/g2"]))),
        Some(r("p/x"))
    );
}
#[test]
fn walk_active_none_means_unknown_not_filtered() {
    let route = refs(&["p/g1", "p/g2", "p/x"]);
    let groups = groups_of(&[&["p/g1", "p/g2"]]);
    assert_eq!(
        nc(&route, Some(&r("p/g1")), &HashSet::new(), &groups, None, None),
        Some(r("p/g2"))
    );
}
#[test]
fn walk_ungrouped_and_leave_legs_ignore_active_and_exhausted() {
    // Ungrouped forward: cooled-only, b is inactive+exhausted but returned.
    let route = refs(&["p/a", "p/b", "p/c"]);
    assert_eq!(
        nc(
            &route,
            Some(&r("p/a")),
            &HashSet::new(),
            &[],
            Some(&raw_set(&["p/c"])),
            Some(&raw_set(&["p/b"])),
        ),
        Some(r("p/b"))
    );
    // Leave-group leg: cooled-only, b is inactive+exhausted but returned.
    let route2 = refs(&["p/g1", "p/g2", "p/b", "p/c"]);
    let groups = groups_of(&[&["p/g1", "p/g2"]]);
    assert_eq!(
        nc(
            &route2,
            Some(&r("p/g2")),
            &raw_set(&["p/g1"]),
            &groups,
            Some(&raw_set(&["p/g2", "p/c"])),
            Some(&raw_set(&["p/b"])),
        ),
        Some(r("p/b"))
    );
}
#[test]
fn walk_all_group_ineligible_wrap_leave_then_last() {
    let route = refs(&["p/g1", "p/g2", "p/x", "p/y"]);
    let groups = groups_of(&[&["p/g1", "p/g2"]]);
    // g1 exhausted (wrap), x/y cooled (leave leg) -> LAST entry.
    assert_eq!(
        nc(
            &route,
            Some(&r("p/g2")),
            &raw_set(&["p/x", "p/y"]),
            &groups,
            None,
            Some(&raw_set(&["p/g1", "p/g2"])),
        ),
        Some(r("p/y"))
    );
    // Grouped current not on route -> None.
    assert_eq!(
        nc(&route, Some(&r("p/zz")), &HashSet::new(), &groups, None, None),
        None
    );
}
#[test]
fn walk_provider_and_modelkey_keys_match_via_in_set() {
    let route = refs(&["pa/g1", "pb/g2", "pc/g3"]);
    let groups = groups_of(&[&["pa/g1", "pb/g2", "pc/g3"]]);
    let none: &HashSet<String> = &HashSet::new();
    // Provider-keyed exhausted {"pb"} skips pb/g2.
    assert_eq!(
        nc(&route, Some(&r("pa/g1")), none, &groups, None, Some(&raw_set(&["pb"]))),
        Some(r("pc/g3"))
    );
    // ModelKey-keyed active {"pc/g3"}: pb/g2 inactive, pc/g3 wins.
    assert_eq!(
        nc(&route, Some(&r("pa/g1")), none, &groups, Some(&raw_set(&["pc/g3"])), None),
        Some(r("pc/g3"))
    );
    // Provider-keyed active {"pb"} selects pb/g2.
    assert_eq!(
        nc(&route, Some(&r("pa/g1")), none, &groups, Some(&raw_set(&["pb"])), None),
        Some(r("pb/g2"))
    );
}

// ---------- FIX-FIRST: pick_pin counter + ungrouped leg (M1) ----------

#[test]
fn pick_counter_some_zero_wins_and_nan_falls_back_to_served_sum() {
    let route = refs(&["pa/a", "pb/b"]);
    let groups = groups_of(&[&["pa/a", "pb/b"]]);
    let base = || {
        let mut s = snap();
        s.weights = weights(&[("pa", 3.0), ("pb", 1.0)]);
        s.served = weights(&[("pa", 6.0), ("pb", 4.0)]);
        s
    };
    // counter Some(0.0): deficits pa -5.25, pb -3.75 -> pb (sum(served)=10 would pick pa).
    let mut s0 = base();
    s0.counter = Some(0.0);
    let (pin0, delta0) = pick_pin(&route, &s0, &groups);
    assert_eq!(pin0, r("pb/b"));
    assert_eq!(delta0.get("pb"), Some(&1.0));
    // counter None: sum(served)=10 -> pa (2.25 vs -1.25).
    let (pin_none, _) = pick_pin(&route, &base(), &groups);
    assert_eq!(pin_none, r("pa/a"));
    // counter NaN: not finite -> falls back to sum(served)=10 -> pa.
    let mut sn = base();
    sn.counter = Some(f64::NAN);
    assert_eq!(pick_pin(&route, &sn, &groups).0, r("pa/a"));
}
#[test]
fn pick_ungrouped_leg_ignores_exhausted_but_skips_inactive() {
    let route = refs(&["p/a", "p/b"]);
    let mut s = snap();
    s.exhausted = set(&["p/a"]);
    assert_eq!(pick_pin(&route, &s, &[]).0, r("p/a"));
    let mut s2 = snap();
    s2.active = Some(set(&["p/b"]));
    s2.exhausted = set(&["p/b"]);
    assert_eq!(pick_pin(&route, &s2, &[]).0, r("p/b"));
}

// ---------- FIX-FIRST: prompt_guard group gate + first-sight (B2+M2) ----------

#[test]
fn guard_ungrouped_on_route_child_skips_even_when_exhausted_cooled_cold_new() {
    let route = refs(&["pa/a", "pb/b"]);
    let sess = session(Some("parent"), None, Some("pa/a"), Some(2000));
    let variants: Vec<PickSnapshot> = {
        let mut ung = guard_snap();
        ung.groups = vec![];
        let mut a = ung.clone();
        a.exhausted = set(&["pa/a"]);
        let mut b = ung.clone();
        b.cooled = set(&["pa/a"]);
        let mut c = ung.clone();
        c.last_used_at_ms = Some(0);
        let mut d = ung.clone();
        d.first_sight = true;
        vec![a, b, c, d]
    };
    for s in &variants {
        let dec = prompt_guard(&sess, &route, s, 1000, 999_999_999);
        assert_eq!(dec.action, PromptAction::Skip, "{}", dec.reason);
        assert_eq!(dec.pin, None);
        assert_eq!(dec.reason, "has model");
    }
}
#[test]
fn guard_grouped_cold_new_second_prompt_and_warm_rules() {
    let route = refs(&["pa/a", "pb/b"]);
    // Cold grouped -> pins.
    let sess = session(Some("parent"), None, Some("pa/a"), Some(0));
    let mut cold = guard_snap();
    cold.last_used_at_ms = Some(1000);
    let d = prompt_guard(&sess, &route, &cold, 1000, 1000 + AFFINITY_WARM_MS + 1);
    assert_eq!(d.action, PromptAction::Pin, "{}", d.reason);
    // New child grouped: first_sight, no affinity, created >= start -> pins.
    let new_sess = session(Some("parent"), None, Some("pa/a"), Some(5000));
    let mut newsnap = guard_snap();
    newsnap.first_sight = true;
    newsnap.last_used_at_ms = None;
    assert_eq!(prompt_guard(&new_sess, &route, &newsnap, 1000, 6000).action, PromptAction::Pin);
    // Second prompt (first_sight=false, no affinity), created >= start -> NOT new -> skip.
    let mut second = guard_snap();
    second.first_sight = false;
    second.last_used_at_ms = None;
    let d2 = prompt_guard(&new_sess, &route, &second, 1000, 6000);
    assert_eq!(d2.action, PromptAction::Skip);
    assert_eq!(d2.pin, None);
    // Pre-existing child (created < start), first sight, no affinity -> skip.
    let old_sess = session(Some("parent"), None, Some("pa/a"), Some(999));
    let d3 = prompt_guard(&old_sess, &route, &newsnap, 1000, 6000);
    assert_eq!(d3.action, PromptAction::Skip);
    // Warm grouped (used 1s ago) -> skip.
    let mut warm = guard_snap();
    warm.last_used_at_ms = Some(5000);
    assert_eq!(prompt_guard(&sess, &route, &warm, 1000, 6000).action, PromptAction::Skip);
}
#[test]
fn pick_snapshot_serde_camelcase_roundtrip_and_defaults() {
    let snap: PickSnapshot = serde_json::from_str(
        r#"{"weights":{"pa":1.5},"counter":0,"firstSight":true,"lastUsedAtMs":123,"groups":[["pa/a","pb/b"]]}"#,
    )
    .expect("deserialize");
    assert_eq!(snap.counter, Some(0.0));
    assert!(snap.first_sight);
    assert_eq!(snap.last_used_at_ms, Some(123));
    assert_eq!(snap.groups, groups_of(&[&["pa/a", "pb/b"]]));
    assert_eq!(snap.weights.get("pa"), Some(&1.5));
    let text = serde_json::to_string(&snap).expect("serialize");
    assert!(text.contains("\"firstSight\":true"), "{text}");
    assert!(text.contains("\"lastUsedAtMs\":123"), "{text}");
    assert!(text.contains("\"counter\":"), "{text}");
    let empty: PickSnapshot = serde_json::from_str("{}").expect("defaults");
    assert_eq!(empty.counter, None);
    assert!(!empty.first_sight);
    assert_eq!(empty.last_used_at_ms, None);
}
#[test]
fn wire_json_field_names_for_shim() {
    use autorouter_core_impl::selector::{PromptGuardDecision, RetryDecision};
    let pin_decision = PromptGuardDecision {
        action: PromptAction::Pin,
        pin: Some(r("pa/a")),
        served_delta: weights(&[("pa", 1.0)]),
        reason: "cold session".to_string(),
    };
    let v = serde_json::to_value(&pin_decision).expect("decision json");
    assert_eq!(v["action"], "pin");
    assert_eq!(v["pin"]["provider"], "pa");
    assert_eq!(v["pin"]["model"], "a");
    assert!(v["pin"].get("variant").is_none(), "{v}");
    assert_eq!(v["servedDelta"]["pa"], 1.0);
    assert_eq!(v["reason"], "cold session");
    let skip_decision = PromptGuardDecision {
        action: PromptAction::Skip,
        pin: None,
        served_delta: HashMap::new(),
        reason: "has model".to_string(),
    };
    let v2 = serde_json::to_value(&skip_decision).expect("skip json");
    assert_eq!(v2["action"], "skip");
    assert!(v2.get("pin").is_none(), "{v2}");
    assert_eq!(v2["servedDelta"], serde_json::json!({}));
    let sess = SelectorSession {
        parent_id: Some("parent".to_string()),
        agent: None,
        model: None,
        time_created: Some(5),
    };
    let sv = serde_json::to_value(&sess).expect("session json");
    assert_eq!(sv["parentID"], "parent");
    assert_eq!(sv["timeCreated"], 5);
    let ev = serde_json::to_value(FallbackError {
        typ: Some("t".to_string()),
        message: None,
        status: Some(500.5),
    })
    .expect("error json");
    assert_eq!(ev["type"], "t");
    assert_eq!(ev["status"], 500.5);
    let rd = serde_json::to_value(RetryDecision {
        retry: true,
        delay: 0,
        candidate: r("p/b"),
    })
    .expect("retry json");
    assert_eq!(rd["retry"], true);
    assert_eq!(rd["candidate"]["provider"], "p");
    assert_eq!(rd["candidate"]["model"], "b");
}
#[test]
fn fallback_error_float_status_serde_and_predicates() {
    let e: FallbackError = serde_json::from_str(r#"{"status":500.5}"#).expect("float status");
    assert_eq!(e.status, Some(500.5));
    assert!(is_fallback_error(&e, &[]));
    let e2: FallbackError = serde_json::from_str(r#"{"status":null}"#).expect("null status");
    assert_eq!(e2.status, None);
    assert!(!is_fallback_error(&err(None, None, Some(429.5)), &[]));
    assert!(is_fallback_error(&err(None, None, Some(500.0)), &[]));
    assert!(is_fallback_error(&err(None, None, Some(999.0)), &[]));
}

// ---------- FIX-FIRST: validate_selector_config (B3) ----------

#[test]
fn validate_ok_canonicalizes_routes_and_prunes_share_groups() {
    let raw = r#"{
      "version": 1,
      "cooldownMs": 240000,
      "errorPatterns": ["rate limit"],
      "routes": {"implementer": ["pa/a#default", "pb/b#low"], "default": ["pc/c"]},
      "shareGroups": {"implementer": [["pa/a", "garbage", "pb/b#low", "pa/a"], ["pc/c"]], "ghost": [["pa/a", "pb/b#low"]]}
    }"#;
    let out = validate_selector_config(raw).expect("valid config");
    assert_eq!(out["version"], 1);
    assert_eq!(out["cooldownMs"], 240000);
    assert_eq!(out["errorPatterns"], serde_json::json!(["rate limit"]));
    assert_eq!(out["routes"]["implementer"], serde_json::json!(["pa/a", "pb/b#low"]));
    assert_eq!(out["routes"]["default"], serde_json::json!(["pc/c"]));
    assert_eq!(
        out["shareGroups"]["implementer"],
        serde_json::json!([["pa/a", "pb/b#low"]])
    );
    assert!(out["shareGroups"].get("ghost").is_none());
}
#[test]
fn validate_defaults_when_keys_absent_and_bom_stripped() {
    let out = validate_selector_config("\u{FEFF}{\"version\":1}").expect("minimal valid");
    assert_eq!(out["cooldownMs"], 240000);
    assert_eq!(
        out["errorPatterns"],
        serde_json::json!(["Error parsing chunk", "APIConnectionError", "Invalid function argument delta", "rate limit", "overloaded"])
    );
    assert_eq!(out["routes"], serde_json::json!({}));
    assert_eq!(out["shareGroups"], serde_json::json!({}));
}
#[test]
fn validate_rejects_bad_top_version_and_cooldown() {
    for (raw, needle) in [
        ("null", "config: must be an object"),
        ("[1,2]", "config: must be an object"),
        (r#"{"version":"1"}"#, "config.version"),
        (r#"{"version":2}"#, "config.version"),
        (r#"{"version":true}"#, "config.version"),
        (r#"{}"#, "config.version"),
        (r#"{"version":1,"cooldownMs":500}"#, "config.cooldownMs"),
        (r#"{"version":1,"cooldownMs":90000000}"#, "config.cooldownMs"),
        (r#"{"version":1,"cooldownMs":1000.5}"#, "config.cooldownMs"),
        (r#"{"version":1,"cooldownMs":null}"#, "config.cooldownMs"),
        (r#"{"version":1,"errorPatterns":["ok",""]}"#, "config.errorPatterns"),
        (r#"{"version":1,"errorPatterns":"notarray"}"#, "config.errorPatterns"),
        (r#"{"version":1,"routes":[]}"#, "config.routes"),
    ] {
        let e = validate_selector_config(raw).expect_err(raw);
        assert!(e.contains(needle), "{raw}: {e}");
    }
}
#[test]
fn validate_rejects_bad_routes_without_clamping() {
    let eight = (0..8).map(|i| format!("\"p/m{i}\"")).collect::<Vec<_>>().join(",");
    let cases: Vec<(String, &str)> = vec![
        (r#"{"version":1,"routes":{"implementer":[]}}"#.into(), "routes.implementer:"),
        (format!(r#"{{"version":1,"routes":{{"implementer":[{eight}]}}}}"#), "routes.implementer:"),
        (r#"{"version":1,"routes":{"implementer":["noSlash"]}}"#.into(), "routes.implementer[0]:"),
        (r#"{"version":1,"routes":{"implementer":["a/"]}}"#.into(), "routes.implementer[0]:"),
        (r#"{"version":1,"routes":{"implementer":["/b"]}}"#.into(), "routes.implementer[0]:"),
        (r#"{"version":1,"routes":{"implementer":["a/b#c#d"]}}"#.into(), "routes.implementer[0]:"),
        (r#"{"version":1,"routes":{"implementer":["a/b#"]}}"#.into(), "routes.implementer[0]:"),
        (r#"{"version":1,"routes":{"implementer":[123]}}"#.into(), "routes.implementer[0]:"),
    ];
    for (raw, needle) in &cases {
        let e = validate_selector_config(raw).expect_err(raw);
        assert!(e.contains(needle), "{raw}: {e}");
    }
}
#[test]
fn pick_uses_per_ref_weight_before_provider_weight() {
    // weights[ref] wins over weights[provider]: p1's per-ref weight is used
    // up (0) despite a healthy provider weight, so the pick lands on p2.
    let route = refs(&["p1/m", "p2/m"]);
    let groups = groups_of(&[&["p1/m", "p2/m"]]);
    let mut s = snap();
    s.weights = weights(&[("p1", 100.0), ("p1/m", 0.0), ("p2", 1.0)]);
    let (pin, _) = pick_pin(&route, &s, &groups);
    assert_eq!(pin.provider, "p2", "pin={pin:?}");
    // And a strong per-ref weight beats a stronger provider-only weight.
    let mut s = snap();
    s.weights = weights(&[("p1", 1.0), ("p1/m", 100.0), ("p2", 50.0)]);
    let (pin, _) = pick_pin(&route, &s, &groups);
    assert_eq!(pin.provider, "p1", "pin={pin:?}");
}

#[test]
fn validate_share_groups_garbage_pruned_leniently_not_an_error() {
    let raw = r#"{"version":1,"routes":{"implementer":["pa/a","pb/b"]},
      "shareGroups":{"implementer":[["garbage",123,"pa/a"],["pa/a","pb/b"]],"nope":"junk"}}"#;
    let out = validate_selector_config(raw).expect("lenient shareGroups");
    assert_eq!(out["shareGroups"]["implementer"], serde_json::json!([["pa/a", "pb/b"]]));
}
