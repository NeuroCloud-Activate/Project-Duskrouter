//! Pure Rust port of the JS model-selector logic (selector.mjs / plugin.mjs
//! prompt guard): JSON/value data in, decisions out. No callbacks, no Map
//! mutation of caller input; allowance/cooldown state arrives as data sets
//! that `in_set` matches by model key ("provider/model", variant-insensitive),
//! full formatted ref, or bare provider (JS `isExhausted` is per-provider,
//! `isActive`/`CooldownCheck` are per-modelKey — matching all three keys lets
//! Rust accept either keying).

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::{canon_variant, parse_ref, ModelRef};

pub const MAX_ROUTE_LENGTH: usize = 7;
pub const AFFINITY_WARM_MS: i64 = 3_600_000;
pub const FAILED_DEDUPE_MS: i64 = 10_000;
/// Merged-config freeze default when `cooldownMs` is absent (the JS plugin
/// default is 300000; merged documents always supply the key).
pub const DEFAULT_COOLDOWN_MS: i64 = 240_000;
pub const DEFAULT_ERROR_PATTERNS: [&str; 5] = [
    "Error parsing chunk",
    "APIConnectionError",
    "Invalid function argument delta",
    "rate limit",
    "overloaded",
];

/// Strict "provider/model[#variant]" parse reusing core `parse_ref`
/// (first '/', non-empty parts, at most one '#', "default" variant -> None).
pub fn parse_model_ref(s: &str) -> Result<ModelRef, String> {
    parse_ref(s).map_err(|e| e.to_string())
}

pub fn format_model_ref(r: &ModelRef) -> String {
    match canon_variant(&r.variant) {
        Some(v) => format!("{}/{}#{}", r.provider, r.model, v),
        None => format!("{}/{}", r.provider, r.model),
    }
}

/// Canonical key ignoring variant: "provider/model".
pub fn model_key(r: &ModelRef) -> String {
    format!("{}/{}", r.provider, r.model)
}

/// Canonical share-group ref string: absent/"default" variant has no suffix.
pub fn canonical_group_ref(r: &ModelRef) -> String {
    format_model_ref(r)
}

fn same_key(a: &ModelRef, b: &ModelRef) -> bool {
    a.provider == b.provider && a.model == b.model
}

fn exact_variant(a: &ModelRef, b: &ModelRef) -> bool {
    same_key(a, b) && canon_variant(&a.variant) == canon_variant(&b.variant)
}

fn in_set(r: &ModelRef, set: &HashSet<String>) -> bool {
    set.contains(&model_key(r)) || set.contains(&format_model_ref(r)) || set.contains(&r.provider)
}

fn free_matches(r: &ModelRef, set: &HashSet<String>) -> bool {
    in_set(r, set) || set.contains(&r.provider)
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FallbackError {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none", default)]
    pub typ: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub message: Option<String>,
    /// Kept as f64 so float statuses (e.g. 500.5) survive without truncation;
    /// NaN compares false against every predicate below, as in JS.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub status: Option<f64>,
}

/// True for provider.no-route (unconditional), HTTP 429/401/403/408/5xx, or a
/// case-insensitive pattern substring of "{type} {message}".
pub fn is_fallback_error(error: &FallbackError, patterns: &[String]) -> bool {
    if error.typ.as_deref() == Some("provider.no-route") {
        return true;
    }
    if let Some(status) = error.status {
        if status == 429.0 || status == 401.0 || status == 403.0 || status == 408.0 || status >= 500.0 {
            return true;
        }
    }
    if !patterns.is_empty() {
        let haystack = format!(
            "{} {}",
            error.typ.as_deref().unwrap_or_default(),
            error.message.as_deref().unwrap_or_default()
        )
        .to_lowercase();
        for p in patterns {
            if !p.is_empty() && haystack.contains(&p.to_lowercase()) {
                return true;
            }
        }
    }
    false
}

fn canonical_group_sets(groups: &[Vec<String>]) -> Vec<HashSet<String>> {
    let mut sets = Vec::new();
    for group in groups {
        let mut set = HashSet::new();
        for entry in group {
            if let Ok(parsed) = parse_model_ref(entry) {
                set.insert(canonical_group_ref(&parsed));
            }
        }
        if set.len() >= 2 {
            sets.push(set);
        }
    }
    sets
}

fn group_set_of<'a>(r: &ModelRef, sets: &'a [HashSet<String>]) -> Option<&'a HashSet<String>> {
    let key = canonical_group_ref(r);
    sets.iter().find(|s| s.contains(&key))
}

/// Next route entry after `current` (variant-insensitive position,
/// exact-variant wins within the same key when `current.variant.is_some()`),
/// mirroring JS `nextCandidate` exactly. `current` None or not on the route
/// yields None. Ungrouped: next non-cooled forward (cooled-only — active and
/// exhausted are ignored), else LAST entry. Grouped: forward group members,
/// wrap to group start (both legs require active-if-known, not cooled, not
/// exhausted), then leave the group forward with a cooled-only check, else
/// LAST entry. `active: None` means unknown (no filtering), as in JS.
pub fn next_candidate(
    route: &[ModelRef],
    current: Option<&ModelRef>,
    cooled: &HashSet<String>,
    groups: &[Vec<String>],
    active: Option<&HashSet<String>>,
    exhausted: Option<&HashSet<String>>,
) -> Option<ModelRef> {
    let current = current?;
    let mut pos = route.iter().position(|r| same_key(r, current))?;
    if current.variant.is_some() {
        if let Some(exact) = route.iter().position(|r| exact_variant(r, current)) {
            pos = exact;
        }
    }
    let sets = canonical_group_sets(groups);
    let Some(set) = group_set_of(&route[pos], &sets) else {
        if pos + 1 >= route.len() {
            return None;
        }
        for r in &route[pos + 1..] {
            if !in_set(r, cooled) {
                return Some(r.clone());
            }
        }
        return route.last().cloned();
    };
    let ok = |r: &ModelRef| {
        active.map_or(true, |a| in_set(r, a))
            && !in_set(r, cooled)
            && !exhausted.map_or(false, |e| in_set(r, e))
    };
    let cur_key = canonical_group_ref(&route[pos]);
    for r in &route[pos + 1..] {
        let k = canonical_group_ref(r);
        if k != cur_key && set.contains(&k) && ok(r) {
            return Some(r.clone());
        }
    }
    for r in &route[..pos] {
        let k = canonical_group_ref(r);
        if k != cur_key && set.contains(&k) && ok(r) {
            return Some(r.clone());
        }
    }
    if pos + 1 >= route.len() {
        return None;
    }
    for r in &route[pos + 1..] {
        if !set.contains(&canonical_group_ref(r)) && !in_set(r, cooled) {
            return Some(r.clone());
        }
    }
    route.last().cloned()
}

/// Allowance/affinity data for one pick. `active: None` means unknown (no
/// filtering), mirroring JS. `served` must be THIS group's
/// provider -> served map (the shim passes the per-group slice, as JS
/// `groupView` does). `counter`: `Some(c)` with `c.is_finite()` wins
/// (including `Some(0.0)`); otherwise the counter is the sum of the finite
/// values in `served` — an explicit `Some(0.0)` never falls back to that sum.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PickSnapshot {
    pub weights: HashMap<String, f64>,
    pub active: Option<HashSet<String>>,
    pub cooled: HashSet<String>,
    pub exhausted: HashSet<String>,
    pub free: HashSet<String>,
    pub served: HashMap<String, f64>,
    pub counter: Option<f64>,
    pub current: Option<ModelRef>,
    pub warm: bool,
    /// Pre-prompt affinity last-used time (`affBefore.lastUsedAt`); the shim
    /// reads it BEFORE updating affinity for the current prompt.
    pub last_used_at_ms: Option<i64>,
    /// Share groups for the prompt guard (pick_pin takes its groups explicitly).
    pub groups: Vec<Vec<String>>,
    /// True only on the session's first prompt in this plugin process
    /// (JS `!seenPromptSessions.has(sid)`).
    pub first_sight: bool,
}

/// Per-ref weight first (`weights["provider/model"]`), then the
/// per-provider weight — the share-go per-model split rides on this.
fn weight_of(snap: &PickSnapshot, r: &ModelRef) -> Option<f64> {
    snap.weights
        .get(&model_key(r))
        .or_else(|| snap.weights.get(&r.provider))
        .copied()
}

fn eligible(r: &ModelRef, snap: &PickSnapshot) -> bool {
    if let Some(active) = &snap.active {
        if !in_set(r, active) {
            return false;
        }
    }
    !in_set(r, &snap.cooled) && !in_set(r, &snap.exhausted)
}

/// Weighted/mechanical pin. Returns the chosen ref and the served delta
/// (winner provider +1) only when a weighted group pick actually happens;
/// caller input is never mutated. Empty route yields the empty ModelRef
/// (core's "nothing available" signal).
pub fn pick_pin(
    route: &[ModelRef],
    snap: &PickSnapshot,
    groups: &[Vec<String>],
) -> (ModelRef, HashMap<String, f64>) {
    if route.is_empty() {
        return (ModelRef::default(), HashMap::new());
    }
    let sets = canonical_group_sets(groups);
    // JS `sets.length === 0` leg runs FIRST (before the warm stay): active
    // (when known) + not cooled only — no exhausted check on this leg.
    if sets.is_empty() {
        for r in route {
            if let Some(active) = &snap.active {
                if !in_set(r, active) {
                    continue;
                }
            }
            if in_set(r, &snap.cooled) {
                continue;
            }
            return (r.clone(), HashMap::new());
        }
        return (route[route.len() - 1].clone(), HashMap::new());
    }
    if snap.warm {
        if let Some(current) = &snap.current {
            let row = route
                .iter()
                .find(|r| exact_variant(r, current))
                .or_else(|| route.iter().find(|r| same_key(r, current)));
            if let Some(row) = row {
                if eligible(row, snap) && group_set_of(row, &sets).is_some() {
                    return (row.clone(), HashMap::new());
                }
            }
        }
    }
    let Some(first) = route.iter().find(|r| eligible(r, snap)) else {
        return (route[route.len() - 1].clone(), HashMap::new());
    };
    let Some(set) = group_set_of(first, &sets) else {
        return (first.clone(), HashMap::new());
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut group_rows: Vec<ModelRef> = Vec::new();
    for r in route {
        if !eligible(r, snap) {
            continue;
        }
        let k = canonical_group_ref(r);
        if !set.contains(&k) || !seen.insert(k) {
            continue;
        }
        group_rows.push(r.clone());
    }
    let usable = |w: Option<&f64>| matches!(w, Some(w) if w.is_finite() && *w > 0.0);
    let free_rows: Vec<ModelRef> = group_rows
        .iter()
        .filter(|r| {
            free_matches(r, &snap.free)
                && !matches!(weight_of(snap, r), Some(w) if !w.is_finite() || w <= 0.0)
        })
        .cloned()
        .collect();
    let (candidates, free_mode): (Vec<ModelRef>, bool) = if !free_rows.is_empty() {
        (free_rows, true)
    } else {
        (
            group_rows
                .iter()
                .filter(|r| usable(weight_of(snap, r).as_ref()))
                .cloned()
                .collect(),
            false,
        )
    };
    if candidates.is_empty() {
        return (first.clone(), HashMap::new());
    }
    let mut providers: Vec<(String, f64)> = Vec::new();
    for r in &candidates {
        if !providers.iter().any(|(id, _)| id == &r.provider) {
            let w = if free_mode {
                1.0
            } else {
                weight_of(snap, r).unwrap_or(0.0)
            };
            providers.push((r.provider.clone(), w));
        }
    }
    let total: f64 = providers.iter().map(|(_, w)| w).sum();
    if !(total > 0.0) {
        return (first.clone(), HashMap::new());
    }
    let counter = match snap.counter {
        Some(c) if c.is_finite() => c,
        _ => snap.served.values().filter(|v| v.is_finite()).sum(),
    };
    let mut winner: Option<String> = None;
    let mut best_deficit = f64::NEG_INFINITY;
    for (id, w) in &providers {
        let deficit = (w / total) * (counter + 1.0) - snap.served.get(id).copied().unwrap_or(0.0);
        if deficit > best_deficit {
            best_deficit = deficit;
            winner = Some(id.clone());
        }
    }
    let Some(winner) = winner else {
        return (first.clone(), HashMap::new());
    };
    let mut delta = HashMap::new();
    delta.insert(winner.clone(), 1.0);
    let chosen = candidates
        .iter()
        .find(|r| r.provider == winner)
        .unwrap_or(first);
    (chosen.clone(), delta)
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SelectorSession {
    #[serde(rename = "parentID", skip_serializing_if = "Option::is_none", default)]
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub model: Option<ModelRef>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub time_created: Option<i64>,
}

fn has_parent(session: &SelectorSession) -> bool {
    session
        .parent_id
        .as_deref()
        .map(|s| !s.is_empty())
        .unwrap_or(false)
}

/// Session agent's role if routed, else "default" for a child session.
pub fn resolve_role(
    session: &SelectorSession,
    routes: &BTreeMap<String, Vec<ModelRef>>,
) -> Option<String> {
    if let Some(agent) = &session.agent {
        if routes.contains_key(agent) {
            return Some(agent.clone());
        }
    }
    if has_parent(session) && routes.contains_key("default") {
        return Some("default".to_string());
    }
    None
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptAction {
    Pin,
    #[default]
    Skip,
}

/// Serializes as `{"action":"pin"|"skip","pin":{provider,model,variant?},
/// "servedDelta":{...},"reason":"..."}`; `pin` is omitted when None and
/// `servedDelta` is `{}` unless a weighted pick produced a delta.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PromptGuardDecision {
    pub action: PromptAction,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub pin: Option<ModelRef>,
    #[serde(default)]
    pub served_delta: HashMap<String, f64>,
    pub reason: String,
}

fn skip(reason: &str) -> PromptGuardDecision {
    PromptGuardDecision {
        action: PromptAction::Skip,
        pin: None,
        served_delta: HashMap::new(),
        reason: reason.to_string(),
    }
}

fn on_route_row<'a>(route: &'a [ModelRef], model: &ModelRef) -> Option<&'a ModelRef> {
    route
        .iter()
        .find(|r| exact_variant(r, model))
        .or_else(|| route.iter().find(|r| same_key(r, model)))
}

/// Prompt guard, mirroring plugin.mjs onPrompt: skip a primary session
/// carrying any model; a grouped on-route child enters the weighted pick
/// only when its row is exhausted/cooled, the session is cold
/// (now - last_used > AFFINITY_WARM_MS), or it is a genuinely new child
/// (first sight, no affinity record, created at/after plugin start); an
/// ungrouped on-route child always skips ("has model"); a child with no
/// model or a non-route model gets the initial pin.
pub fn prompt_guard(
    session: &SelectorSession,
    route: &[ModelRef],
    snapshot: &PickSnapshot,
    plugin_start_ms: i64,
    now_ms: i64,
) -> PromptGuardDecision {
    if route.is_empty() {
        return skip("no route");
    }
    let Some(model) = &session.model else {
        let mut s = snapshot.clone();
        s.current = None;
        s.warm = false;
        let (pin, delta) = pick_pin(route, &s, &snapshot.groups);
        return PromptGuardDecision {
            action: PromptAction::Pin,
            pin: Some(pin),
            served_delta: delta,
            reason: "no model".to_string(),
        };
    };
    if !has_parent(session) {
        return skip("primary with model");
    }
    let Some(row) = on_route_row(route, model) else {
        let mut s = snapshot.clone();
        s.current = None;
        s.warm = false;
        let (pin, delta) = pick_pin(route, &s, &snapshot.groups);
        return PromptGuardDecision {
            action: PromptAction::Pin,
            pin: Some(pin),
            served_delta: delta,
            reason: "non-route model".to_string(),
        };
    };
    let row = row.clone();
    // JS `groupIndexOf(role, currentRow) >= 0`: ungrouped rows never enter
    // the weighted pick (the "has model" skip below handles them).
    let group_sets = canonical_group_sets(&snapshot.groups);
    let group_idx_present = group_set_of(&row, &group_sets).is_some();
    let enter_reason: Option<&str> = if in_set(&row, &snapshot.exhausted) {
        Some("exhausted member")
    } else if in_set(&row, &snapshot.cooled) {
        Some("cooled member")
    } else if snapshot
        .last_used_at_ms
        .map_or(false, |t| now_ms - t > AFFINITY_WARM_MS)
    {
        Some("cold session")
    } else if snapshot.last_used_at_ms.is_none()
        && snapshot.first_sight
        && has_parent(session)
        && session
            .time_created
            .map_or(false, |c| c >= plugin_start_ms)
    {
        Some("new child")
    } else {
        None
    };
    match enter_reason {
        Some(reason) if group_idx_present => {
            let mut s = snapshot.clone();
            s.current = Some(model.clone());
            s.warm = false;
            s.last_used_at_ms = None;
            let (pin, delta) = pick_pin(route, &s, &snapshot.groups);
            PromptGuardDecision {
                action: PromptAction::Pin,
                pin: Some(pin),
                served_delta: delta,
                reason: reason.to_string(),
            }
        }
        _ => skip("has model"),
    }
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RetryDecisionInput {
    pub error: Option<FallbackError>,
    pub patterns: Vec<String>,
    pub route: Vec<ModelRef>,
    pub current: Option<ModelRef>,
    pub cooled: HashSet<String>,
    pub groups: Vec<Vec<String>>,
    /// JS `failureOpts`: active set (None = unknown) and exhausted set,
    /// forwarded to `next_candidate`'s grouped legs.
    pub active: Option<HashSet<String>>,
    pub exhausted: Option<HashSet<String>>,
    pub switch_success: bool,
    pub switched_at_ms: Option<i64>,
    pub now_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RetryDecision {
    pub retry: bool,
    pub delay: i64,
    pub candidate: ModelRef,
}

/// Retry payload emitted only when the JS-side switch to `candidate`
/// succeeded; a deduped failure (switched within FAILED_DEDUPE_MS) yields None.
pub fn retry_decision(input: &RetryDecisionInput) -> Option<RetryDecision> {
    if let Some(switched) = input.switched_at_ms {
        if input.now_ms - switched < FAILED_DEDUPE_MS {
            return None;
        }
    }
    let error = input.error.as_ref()?;
    if !is_fallback_error(error, &input.patterns) {
        return None;
    }
    let candidate = next_candidate(
        &input.route,
        input.current.as_ref(),
        &input.cooled,
        &input.groups,
        input.active.as_ref(),
        input.exhausted.as_ref(),
    )?;
    if !input.switch_success {
        return None;
    }
    Some(RetryDecision {
        retry: true,
        delay: 0,
        candidate,
    })
}

/// `execution.started` clears one session's dedupe entry (data in/out).
pub fn clear_dedupe_on_execution_started(
    dedupe: &HashMap<String, i64>,
    session_id: &str,
) -> HashMap<String, i64> {
    let mut out = dedupe.clone();
    out.remove(session_id);
    out
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NormalizedConfig {
    pub routes: BTreeMap<String, Vec<ModelRef>>,
    #[serde(rename = "shareGroups", default)]
    pub share_groups: BTreeMap<String, Vec<Vec<String>>>,
}

/// Lenient normalizer — only call on output of `validate_selector_config`
/// or where lenient pruning is intended. Clamps each route to
/// MAX_ROUTE_LENGTH entries (unparseable refs dropped); share groups are
/// leniently pruned: present-in-route only, deduped, groups need >= 2
/// members, first kept group claims its members.
pub fn normalize_config(
    roles: &BTreeMap<String, Vec<String>>,
    share_groups: &BTreeMap<String, Vec<Vec<String>>>,
) -> NormalizedConfig {
    let mut routes: BTreeMap<String, Vec<ModelRef>> = BTreeMap::new();
    for (role, entries) in roles {
        let parsed: Vec<ModelRef> = entries
            .iter()
            .take(MAX_ROUTE_LENGTH)
            .filter_map(|e| parse_model_ref(e).ok())
            .collect();
        routes.insert(role.clone(), parsed);
    }
    let mut kept_share: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
    for (role, groups) in share_groups {
        let Some(route) = routes.get(role) else {
            continue;
        };
        let present: HashSet<String> = route.iter().map(canonical_group_ref).collect();
        let mut claimed: HashSet<String> = HashSet::new();
        let mut kept_groups: Vec<Vec<String>> = Vec::new();
        for group in groups {
            let mut seen: HashSet<String> = HashSet::new();
            let mut members: Vec<String> = Vec::new();
            for entry in group {
                let Ok(parsed) = parse_model_ref(entry) else {
                    continue;
                };
                let key = canonical_group_ref(&parsed);
                if !present.contains(&key) || seen.contains(&key) || claimed.contains(&key) {
                    continue;
                }
                seen.insert(key.clone());
                members.push(key);
            }
            if members.len() >= 2 {
                for m in &members {
                    claimed.insert(m.clone());
                }
                kept_groups.push(members);
            }
        }
        if !kept_groups.is_empty() {
            kept_share.insert(role.clone(), kept_groups);
        }
    }
    NormalizedConfig {
        routes,
        share_groups: kept_share,
    }
}

/// Strict selector-config validator (port of selector.mjs `normalizeConfig`
/// throws). Input is the raw (or merged) config JSON text; a leading BOM is
/// stripped. Returns the normalized document or an `Err` naming the failing
/// field — route refs are never silently dropped and route length is never
/// clamped. The output is the Selector-normalized view only
/// (`version`/`cooldownMs`/`errorPatterns`/`routes`/`shareGroups`); unknown
/// keys (e.g. `auto`) are not emitted — the shim merges/keeps them separately.
pub fn validate_selector_config(raw_json: &str) -> Result<serde_json::Value, String> {
    let text = raw_json.strip_prefix('\u{FEFF}').unwrap_or(raw_json);
    let raw: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("config: invalid JSON: {e}"))?;
    let obj = raw
        .as_object()
        .ok_or_else(|| "config: must be an object".to_string())?;
    match obj.get("version").and_then(|v| v.as_f64()) {
        Some(v) if v == 1.0 => {}
        _ => {
            return Err(format!(
                "config.version: must be 1, got {}",
                obj.get("version")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "undefined".to_string())
            ));
        }
    }
    let cooldown_ms: i64 = match obj.get("cooldownMs") {
        None => DEFAULT_COOLDOWN_MS,
        Some(v) => {
            let parsed = v.as_f64().filter(|f| {
                f.is_finite() && f.fract() == 0.0 && (1_000.0..=86_400_000.0).contains(f)
            });
            match parsed {
                Some(f) => f as i64,
                None => {
                    return Err(format!(
                        "config.cooldownMs: must be an integer in [1000, 86400000], got {v}"
                    ));
                }
            }
        }
    };
    let error_patterns: Vec<String> = match obj.get("errorPatterns") {
        None => DEFAULT_ERROR_PATTERNS
            .iter()
            .map(|s| s.to_string())
            .collect(),
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::new();
            for p in items {
                match p.as_str() {
                    Some(s) if !s.is_empty() => out.push(s.to_string()),
                    _ => {
                        return Err(
                            "config.errorPatterns: must be an array of non-empty strings"
                                .to_string(),
                        );
                    }
                }
            }
            out
        }
        Some(_) => {
            return Err("config.errorPatterns: must be an array of non-empty strings".to_string());
        }
    };
    let mut routes_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut routes_out = serde_json::Map::new();
    if let Some(rv) = obj.get("routes") {
        let robj = rv.as_object().ok_or_else(|| {
            "config.routes: must be an object of role -> model ref array".to_string()
        })?;
        for (role, entries) in robj {
            let arr = entries
                .as_array()
                .filter(|a| (1..=MAX_ROUTE_LENGTH).contains(&a.len()))
                .ok_or_else(|| {
                    format!("routes.{role}: must be an array of 1-{MAX_ROUTE_LENGTH} model refs")
                })?;
            let mut strs = Vec::new();
            for (i, e) in arr.iter().enumerate() {
                let s = e.as_str().ok_or_else(|| {
                    format!("routes.{role}[{i}]: invalid model ref {e}: must be a string")
                })?;
                let parsed = parse_model_ref(s).map_err(|err| {
                    format!("routes.{role}[{i}]: invalid model ref \"{s}\": {err}")
                })?;
                strs.push(format_model_ref(&parsed));
            }
            routes_out.insert(
                role.clone(),
                serde_json::Value::Array(
                    strs.iter()
                        .map(|s| serde_json::Value::String(s.clone()))
                        .collect(),
                ),
            );
            routes_map.insert(role.clone(), strs);
        }
    }
    // Lenient share-group pruning, exactly as `normalize_config`: non-object
    // or non-array shapes are ignored, never an error.
    let mut share_map: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
    if let Some(sg) = obj.get("shareGroups").and_then(|v| v.as_object()) {
        for (role, groups) in sg {
            let Some(arr) = groups.as_array() else {
                continue;
            };
            let mut gs = Vec::new();
            for g in arr {
                let Some(members) = g.as_array() else {
                    continue;
                };
                gs.push(
                    members
                        .iter()
                        .filter_map(|e| e.as_str().map(|s| s.to_string()))
                        .collect(),
                );
            }
            share_map.insert(role.clone(), gs);
        }
    }
    let normalized = normalize_config(&routes_map, &share_map);
    let share_out = serde_json::to_value(&normalized.share_groups)
        .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()));
    let mut out = serde_json::Map::new();
    out.insert("version".to_string(), serde_json::Value::from(1));
    out.insert(
        "cooldownMs".to_string(),
        serde_json::Value::from(cooldown_ms),
    );
    out.insert(
        "errorPatterns".to_string(),
        serde_json::Value::Array(
            error_patterns
                .into_iter()
                .map(serde_json::Value::String)
                .collect(),
        ),
    );
    out.insert("routes".to_string(), serde_json::Value::Object(routes_out));
    out.insert("shareGroups".to_string(), share_out);
    Ok(serde_json::Value::Object(out))
}
