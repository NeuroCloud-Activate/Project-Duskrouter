use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::ModelRef;

pub const DEFAULT_TTL_MS: f64 = 300_000.0;
pub const DEFAULT_COOLDOWN_MS: u64 = 240_000;
pub const TIER_NAMES: [&str; 4] = ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"];
pub const DEFAULT_ROUTER_KEY: &str = "auto";
pub const DEFAULT_ROUTER_ID: &str = "Auto";
pub const DEFAULT_ROUTER_NAME: &str = "Auto Router";
pub const DEFAULT_COMPLEX_FLOOR: f64 = 0.40;
pub const DEFAULT_CUM_THRESHOLD: f64 = 0.8;
pub const DEFAULT_ROUTER_CONTEXT_WINDOW: u64 = 400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Enforce,
    Shadow,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Enforce => "enforce",
            Mode::Shadow => "shadow",
        }
    }
}

/// Which tier a server JEV verdict maps to (applied in step(), never in
/// decide()): "choice" trusts the server choice verbatim (with the
/// COMPLEX floor on server probabilities), "cumulative" takes the lowest
/// tier whose cumulative probability reaches cum_threshold, "argmax"
/// takes the probability argmax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    Choice,
    Cumulative,
    Argmax,
}

impl Rule {
    pub fn as_str(&self) -> &'static str {
        match self {
            Rule::Choice => "choice",
            Rule::Cumulative => "cumulative",
            Rule::Argmax => "argmax",
        }
    }
    pub fn parse(s: &str) -> Rule {
        if s.eq_ignore_ascii_case("cumulative") {
            Rule::Cumulative
        } else if s.eq_ignore_ascii_case("argmax") {
            Rule::Argmax
        } else {
            Rule::Choice
        }
    }
}

/// One router's full routing config. The default router lives at the top
/// level of autorouter.json; named routers inherit the default's values
/// and override only the fields they declare.
#[derive(Debug, Clone)]
pub struct RouterCfg {
    pub key: String,
    pub id: String,
    pub name: String,
    pub mode: Mode,
    pub endpoint_url: String,
    pub endpoint_model: String,
    /// Ordered ladders aligned with TIER_NAMES.
    pub tiers: Vec<Vec<ModelRef>>,
    /// Validated share groups aligned with TIER_NAMES (spec §4):
    /// [tier][group] = member refs in kept order, each present in that
    /// tier's kept rows. Empty = ungrouped (today's behaviour).
    pub share_groups: Vec<Vec<Vec<ModelRef>>>,
    pub struggle_threshold: f64,
    pub escalation_cap: u32,
    pub ttl_table: BTreeMap<String, f64>,
    pub default_ttl_ms: f64,
    pub cooldown_ms: u64,
    pub rule: Rule,
    pub complex_floor: f64,
    pub cum_threshold: f64,
    /// Router budget (tokens); 0 = no router budget (unset).
    pub context_window: u64,
    /// Slice 5 (§5.9) sub-agent trial: when `trial_enabled` and a
    /// `trial_candidate` parse, every `trial_every`-th child dispatch
    /// is substituted to the candidate by the server adapter (core
    /// brain never sees it; `extra`-carried, emitted back by
    /// `normalize_config_json` so GUI saves preserve it).
    pub trial_enabled: bool,
    pub trial_candidate: Option<ModelRef>,
    pub trial_every: u64,
    /// Per-router JEV classification params (`jev` block): custom
    /// judge instructions / tier criteria / fallback tier for this
    /// router's domain. `None` = global JEV defaults. Named routers
    /// inherit the default router's block (parse overlay merges
    /// field-wise over the inherited base).
    pub jev: Option<RouterJevCfg>,
    /// Unknown per-router keys, preserved verbatim through
    /// normalization (`router_json` re-emits them) so a GUI save of
    /// one router never drops fields the form never renders.
    pub extra: Map<String, Value>,
}

/// Per-router JEV block (`jev: {instructions?, criteria?, fallbackTier?}`):
/// all fields optional; absent fields fall back to the global JEV
/// prompt/criteria or the global `duskrouter.jevFallbackTier`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouterJevCfg {
    pub instructions: Option<String>,
    /// Per-tier criteria overrides aligned [`TIER_NAMES`]
    /// (SIMPLE..REASONING); `None` per tier = global criteria.
    pub criteria: [Option<String>; 4],
    /// `"Simple"|"Medium"|"Complex"|"Maximum"` (or upper-case tier
    /// name), as saved; resolved at apply time.
    pub fallback_tier: Option<String>,
}

impl Default for RouterCfg {
    fn default() -> Self {
        RouterCfg {
            key: DEFAULT_ROUTER_KEY.to_string(),
            id: DEFAULT_ROUTER_ID.to_string(),
            name: DEFAULT_ROUTER_NAME.to_string(),
            mode: Mode::Shadow,
            endpoint_url: String::new(),
            endpoint_model: String::new(),
            tiers: vec![Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            share_groups: empty_share_groups(),
            struggle_threshold: 0.35,
            escalation_cap: 1,
            ttl_table: BTreeMap::new(),
            default_ttl_ms: DEFAULT_TTL_MS,
            cooldown_ms: DEFAULT_COOLDOWN_MS,
            rule: Rule::Choice,
            complex_floor: DEFAULT_COMPLEX_FLOOR,
            cum_threshold: DEFAULT_CUM_THRESHOLD,
            context_window: DEFAULT_ROUTER_CONTEXT_WINDOW,
            trial_enabled: false,
            trial_candidate: None,
            trial_every: 5,
            jev: None,
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub version: String,
    pub default_router: RouterCfg,
    pub routers: BTreeMap<String, RouterCfg>,
    /// Unknown top-level keys from the source document, preserved verbatim
    /// by `normalize_config_json` (merged-config writers must not drop them).
    pub extra: Map<String, Value>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            version: "1".to_string(),
            default_router: RouterCfg::default(),
            routers: BTreeMap::new(),
            extra: Map::new(),
        }
    }
}

/// Picker model id for a named-router key: lowercase, every run of
/// non-[a-z0-9] collapses to one '-', edges trimmed, empty -> "router".
/// The JS shim duplicates this exactly; keep them in lockstep.
pub fn slugify_router_id(key: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in key.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "router".to_string()
    } else {
        out
    }
}

pub fn tier_index(name: &str) -> Option<usize> {
    TIER_NAMES.iter().position(|t| t.eq_ignore_ascii_case(name))
}

pub fn tier_name(idx: usize) -> &'static str {
    TIER_NAMES[idx]
}

/// Parse a "provider/model#variant" string ref with config.mjs semantics:
/// provider before the FIRST '/', variant after the LAST '#' (a '#' at
/// position 0 does not start a variant); invalid shapes return None.
/// A slash-less bare name is a grouped ref (empty provider): the server
/// expands it to subscription group members at serve time.
pub fn parse_ref_string(text: &str) -> Option<ModelRef> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (no_variant, variant) = match trimmed.rfind('#') {
        Some(i) if i > 0 => (&trimmed[..i], Some(&trimmed[i + 1..])),
        _ => (trimmed, None),
    };
    let Some(slash) = no_variant.find('/') else {
        // A grouped model name is one token; typed prose is not a ref.
        if no_variant.contains(char::is_whitespace) {
            return None;
        }
        return Some(ModelRef {
            provider: String::new(),
            model: no_variant.to_string(),
            variant: variant
                .filter(|v| !v.is_empty() && *v != "default")
                .map(str::to_string),
            cost_per_1k: None,
        });
    };
    if slash == 0 || slash == no_variant.len() - 1 {
        return None;
    }
    // Legacy alias: pre-migration `claude-headless/*` refs resolve to
    // the sidecar (claude-bridge) so an old request still works.
    let provider = if &no_variant[..slash] == "claude-headless" {
        "claude-bridge".to_string()
    } else {
        no_variant[..slash].to_string()
    };
    Some(ModelRef {
        provider,
        model: no_variant[slash + 1..].to_string(),
        variant: variant
            .filter(|v| !v.is_empty() && *v != "default")
            .map(str::to_string),
        cost_per_1k: None,
    })
}

/// First present-and-non-null value among `keys` (JS `??` semantics).
fn pick<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .map(|k| obj.get(*k))
        .find(|v| v.is_some_and(|x| !x.is_null()))
        .flatten()
}

fn finite(v: &Value) -> Option<f64> {
    v.as_f64().filter(|x| x.is_finite())
}

/// Normalize a ref given as a string or an object
/// ({providerID|provider, modelID|model|id, variant?, costPer1k?}).
pub fn parse_ref_value(v: &Value) -> Option<ModelRef> {
    if let Some(s) = v.as_str() {
        return parse_ref_string(s);
    }
    let obj = v.as_object()?;
    let provider_v = pick(obj, &["providerID", "provider"])?;
    let raw_provider = provider_v.as_str()?;
    let provider = if raw_provider == "claude-headless" {
        "claude-bridge".to_string()
    } else {
        raw_provider.to_string()
    };
    let model_v = pick(obj, &["modelID", "model", "id"])?;
    let model = model_v.as_str()?.to_string();
    let variant = obj
        .get("variant")
        .and_then(|x| x.as_str())
        .filter(|x| !x.is_empty() && *x != "default")
        .map(str::to_string);
    let cost_per_1k = pick(obj, &["costPer1k", "cost_per_1k"]).and_then(finite);
    Some(ModelRef {
        provider,
        model,
        variant,
        cost_per_1k,
    })
}

fn non_empty_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

fn empty_share_groups() -> Vec<Vec<Vec<ModelRef>>> {
    vec![Vec::new(), Vec::new(), Vec::new(), Vec::new()]
}

/// Validate groups against final kept tier rows (spec §4.3): duplicate
/// member refs keep first; a row claimed by two groups goes to the first;
/// duplicate rows with the same ref group only the first row; members not
/// present are dropped; a group with <2 present rows dissolves (its claims
/// are released, rows walk ungrouped).
fn validate_share_groups(groups: &mut Vec<Vec<Vec<ModelRef>>>, tiers: &[Vec<ModelRef>]) {
    for ti in 0..TIER_NAMES.len() {
        let mut claimed_rows: Vec<usize> = Vec::new();
        let mut claimed_refs: Vec<ModelRef> = Vec::new();
        let mut kept_groups: Vec<Vec<ModelRef>> = Vec::new();
        for group in groups[ti].drain(..) {
            let mut kept: Vec<ModelRef> = Vec::new();
            let mut group_rows: Vec<usize> = Vec::new();
            for member in &group {
                if kept.contains(member) || claimed_refs.contains(member) {
                    continue;
                }
                let found = tiers[ti]
                    .iter()
                    .enumerate()
                    .find(|(i, r)| *r == member && !claimed_rows.contains(i) && !group_rows.contains(i))
                    .map(|(i, _)| i);
                if let Some(idx) = found {
                    group_rows.push(idx);
                    let mut m = member.clone();
                    m.cost_per_1k = None;
                    kept.push(m);
                }
            }
            if kept.len() >= 2 {
                claimed_rows.extend(group_rows);
                claimed_refs.extend(kept.iter().cloned());
                kept_groups.push(kept);
            }
        }
        groups[ti] = kept_groups;
    }
}

fn ref_string(r: &ModelRef) -> String {
    match crate::canon_variant(&r.variant) {
        Some(v) if !r.provider.is_empty() => format!("{}/{}#{}", r.provider, r.model, v),
        Some(v) => format!("{}#{}", r.model, v),
        None if !r.provider.is_empty() => format!("{}/{}", r.provider, r.model),
        None => r.model.clone(),
    }
}

fn share_groups_json(groups: &[Vec<Vec<ModelRef>>]) -> Value {
    let mut obj = Map::new();
    for (i, tier_groups) in groups.iter().enumerate() {
        if tier_groups.is_empty() {
            continue;
        }
        obj.insert(
            TIER_NAMES[i].to_string(),
            json!(tier_groups
                .iter()
                .map(|g| g.iter().map(ref_string).collect::<Vec<_>>())
                .collect::<Vec<_>>()),
        );
    }
    Value::Object(obj)
}

/// Overlay the fields declared in `obj` onto `base` (inheritance for
/// named routers; the default router starts from RouterCfg::default()).
/// Tiers replace per-tier ladders named in the object; endpoint fields
/// overlay individually.
fn parse_router_fields(obj: &Map<String, Value>, base: RouterCfg) -> RouterCfg {
    let mut cfg = base;
    if let Some(s) = non_empty_str(obj, "name") {
        cfg.name = s;
    }
    if let Some(s) = obj.get("mode").and_then(|v| v.as_str()) {
        // Missing/unknown mode stays Shadow (the default): switching
        // models requires an explicit "enforce".
        cfg.mode = if s.eq_ignore_ascii_case("enforce") {
            Mode::Enforce
        } else {
            Mode::Shadow
        };
    }
    if let Some(ep) = obj.get("endpoint").and_then(|v| v.as_object()) {
        if let Some(url) = ep.get("url").and_then(|v| v.as_str()) {
            cfg.endpoint_url = url.to_string();
        }
        if let Some(model) = ep.get("model").and_then(|v| v.as_str()) {
            cfg.endpoint_model = model.to_string();
        }
    }
    if let Some(tiers) = obj.get("tiers").and_then(|v| v.as_object()) {
        for (key, list) in tiers {
            if let Some(idx) = tier_index(key) {
                if let Some(items) = list.as_array() {
                    cfg.tiers[idx] = items.iter().filter_map(parse_ref_value).collect();
                }
            }
        }
    }
    // shareGroups (spec §4.4): groups inherit only together with tiers.
    // Declaring tiers without shareGroups resets groups to empty;
    // declaring shareGroups replaces them. Wrong shapes are dropped,
    // never fatal; validation below runs against the final kept tiers.
    if let Some(sg) = obj.get("shareGroups") {
        let mut parsed = empty_share_groups();
        if let Some(sg_obj) = sg.as_object() {
            for (key, list) in sg_obj {
                if let Some(idx) = tier_index(key) {
                    if let Some(groups) = list.as_array() {
                        parsed[idx] = groups
                            .iter()
                            .filter_map(|g| {
                                g.as_array().map(|items| {
                                    items
                                        .iter()
                                        .filter_map(|m| m.as_str().and_then(parse_ref_string))
                                        .collect::<Vec<ModelRef>>()
                                })
                            })
                            .collect();
                    }
                }
            }
        }
        cfg.share_groups = parsed;
    } else if obj.contains_key("tiers") {
        cfg.share_groups = empty_share_groups();
    }
    if let Some(v) = pick(obj, &["struggleThreshold", "struggle_threshold"]).and_then(finite) {
        cfg.struggle_threshold = v.clamp(0.0, 1.0);
    }
    if let Some(v) = pick(obj, &["escalationCap", "escalation_cap"]).and_then(finite) {
        if v >= 0.0 {
            cfg.escalation_cap = v.floor() as u32;
        }
    }
    if let Some(ttl) = obj.get("ttlTable").and_then(|v| v.as_object()) {
        for (k, v) in ttl {
            if let Some(n) = finite(v) {
                if k == "defaultMs" || k == "default_ms" {
                    cfg.default_ttl_ms = n;
                } else {
                    cfg.ttl_table.insert(k.clone(), n);
                }
            }
        }
    }
    if let Some(v) = pick(obj, &["cooldownMs", "cooldown_ms"]).and_then(finite) {
        if v >= 0.0 {
            cfg.cooldown_ms = v.floor() as u64;
        }
    }
    if let Some(v) = pick(obj, &["contextWindow", "context_window"]).and_then(finite) {
        if v >= 0.0 {
            cfg.context_window = v.floor() as u64;
        }
    }
    if let Some(s) = obj.get("rule").and_then(|v| v.as_str()) {
        cfg.rule = Rule::parse(s);
    }
    if let Some(v) = pick(obj, &["complexFloor", "complex_floor"]).and_then(finite) {
        cfg.complex_floor = v.clamp(0.0, 1.0);
    }
    if let Some(v) = pick(obj, &["cumThreshold", "cum_threshold"]).and_then(finite) {
        cfg.cum_threshold = v.clamp(0.0, 1.0);
    }
    // Slice 5 (§5.9): sub-agent trial — `candidate` (parseable
    // provider/model[#variant] ref) + `every` (integer >= 2, default
    // 5) + `enabled`. Legacy spelling `task_split` (snake_case, lexical)
    // normalizes to `every` when `every` is absent; both present is
    // rejected upstream in config_store. Wrong shapes are dropped (never
    // fatal in core, parity with shareGroups); config_store rejects
    // malformed shapes on the raw document before normalization erases them.
    if let Some(trial) = obj.get("trial").and_then(|v| v.as_object()) {
        let enabled = trial.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        let every = trial
            .get("every")
            .and_then(|v| v.as_u64())
            .filter(|n| *n >= 2)
            .or_else(|| trial.get("task_split").and_then(|v| v.as_u64()).filter(|n| *n >= 2))
            .unwrap_or(5);
        let candidate = trial
            .get("candidate")
            .and_then(|v| v.as_str())
            .and_then(parse_ref_string);
        if let Some(candidate) = candidate {
            cfg.trial_enabled = enabled;
            cfg.trial_every = every;
            cfg.trial_candidate = Some(candidate);
        }
    }
    // Per-router JEV block: overlay declared fields onto the inherited
    // block field-wise (named routers start from the default router's
    // jev via `base`). Wrong shapes dropped in core (config_store
    // rejects malformed shapes on the raw document, trial parity).
    if let Some(jev) = obj.get("jev").and_then(|v| v.as_object()) {
        let mut block = cfg.jev.take().unwrap_or_default();
        if let Some(s) = jev.get("instructions").and_then(|v| v.as_str()) {
            let s = s.trim();
            block.instructions = if s.is_empty() { None } else { Some(s.to_string()) };
        }
        if let Some(crit) = jev.get("criteria").and_then(|v| v.as_object()) {
            for (i, tier) in TIER_NAMES.iter().enumerate() {
                if let Some(s) = crit.get(*tier).and_then(|v| v.as_str()) {
                    let s = s.trim();
                    block.criteria[i] = if s.is_empty() { None } else { Some(s.to_string()) };
                }
            }
        }
        if let Some(s) = jev
            .get("fallbackTier")
            .and_then(|v| v.as_str())
            .or_else(|| jev.get("fallback_tier").and_then(|v| v.as_str()))
        {
            let s = s.trim();
            block.fallback_tier = if s.is_empty() { None } else { Some(s.to_string()) };
        }
        cfg.jev = Some(block);
    }
    validate_share_groups(&mut cfg.share_groups, &cfg.tiers);
    // Preserve unknown per-router keys verbatim. Declared keys
    // (the known set plus the snake_case aliases the parser
    // understands) stay owned by the normalized surface and are
    // never duplicated here. Inheritance: start from the base
    // router's unknown keys so a named router that declares none
    // still round-trips the default router's unknowns only where
    // the entry overrode nothing — declared keys on the entry
    // replace inherited unknowns by key.
    let mut extra = cfg.extra.clone();
    for (key, value) in obj {
        if !KNOWN_CONFIG_KEYS.contains(&key.as_str()) {
            extra.insert(key.clone(), value.clone());
        }
    }
    cfg.extra = extra;
    cfg
}

/// Top-level keys with defined Auto Router semantics; anything else in a
/// config document is an unknown key preserved verbatim (`Config::extra`).
const KNOWN_CONFIG_KEYS: [&str; 24] = [
    "version",
    "id",
    "name",
    "mode",
    "endpoint",
    "tiers",
    "shareGroups",
    "struggleThreshold",
    "struggle_threshold",
    "escalationCap",
    "escalation_cap",
    "ttlTable",
    "cooldownMs",
    "cooldown_ms",
    "rule",
    "complexFloor",
    "complex_floor",
    "cumThreshold",
    "cum_threshold",
    "contextWindow",
    "context_window",
    "trial",
    "jev",
    "routers",
];

pub fn parse_config_value(raw: &Value) -> Result<Config, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "autorouter config must be an object".to_string())?;
    let mut cfg = Config::default();
    for (key, value) in obj {
        if !KNOWN_CONFIG_KEYS.contains(&key.as_str()) {
            cfg.extra.insert(key.clone(), value.clone());
        }
    }
    if let Some(s) = obj.get("version").and_then(|v| v.as_str()) {
        cfg.version = s.to_string();
    }
    cfg.default_router = parse_router_fields(obj, RouterCfg::default());
    if let Some(routers) = obj.get("routers").and_then(|v| v.as_object()) {
        for (key, entry) in routers {
            let Some(entry_obj) = entry.as_object() else {
                continue;
            };
            // §5.9: named routers never inherit Auto's trial block —
            // each enables its own trial explicitly.
            let mut base = cfg.default_router.clone();
            base.trial_enabled = false;
            base.trial_candidate = None;
            base.trial_every = 5;
            // Unknown keys are per-router: never inherit the default
            // router's unknowns into a named router.
            base.extra = Map::new();
            let mut router = parse_router_fields(entry_obj, base);
            router.key = key.clone();
            router.id = slugify_router_id(key);
            if non_empty_str(entry_obj, "name").is_none() {
                router.name = key.clone();
            }
            cfg.routers.insert(key.clone(), router);
        }
    }
    Ok(cfg)
}

fn jev_json(r: &RouterCfg) -> Option<Value> {
    let j = r.jev.as_ref()?;
    let mut obj = Map::new();
    if let Some(s) = &j.instructions {
        obj.insert("instructions".to_string(), json!(s));
    }
    let mut crit = Map::new();
    for (i, tier) in TIER_NAMES.iter().enumerate() {
        if let Some(s) = &j.criteria[i] {
            crit.insert(tier.to_string(), json!(s));
        }
    }
    if !crit.is_empty() {
        obj.insert("criteria".to_string(), Value::Object(crit));
    }
    if let Some(s) = &j.fallback_tier {
        obj.insert("fallbackTier".to_string(), json!(s));
    }
    if obj.is_empty() {
        None
    } else {
        Some(Value::Object(obj))
    }
}

fn trial_json(r: &RouterCfg) -> Option<Value> {
    let candidate = r.trial_candidate.as_ref()?;
    Some(json!({
        "enabled": r.trial_enabled,
        "candidate": ref_string(candidate),
        "every": r.trial_every,
    }))
}

fn router_json(r: &RouterCfg) -> Value {
    let mut ttl = Map::new();
    for (k, v) in &r.ttl_table {
        ttl.insert(k.clone(), json!(v));
    }
    ttl.insert("defaultMs".to_string(), json!(r.default_ttl_ms));
    let mut obj = json!({
        "id": r.id,
        "name": r.name,
        "mode": r.mode.as_str(),
        "endpoint": {"url": r.endpoint_url, "model": r.endpoint_model},
        "tiers": {
            "SIMPLE": r.tiers[0],
            "MEDIUM": r.tiers[1],
            "COMPLEX": r.tiers[2],
            "REASONING": r.tiers[3],
        },
        "shareGroups": share_groups_json(&r.share_groups),
        "struggleThreshold": r.struggle_threshold,
        "escalationCap": r.escalation_cap,
        "ttlTable": ttl,
        "cooldownMs": r.cooldown_ms,
        "rule": r.rule.as_str(),
        "complexFloor": r.complex_floor,
        "cumThreshold": r.cum_threshold,
        "contextWindow": r.context_window,
    });
    if let Some(t) = trial_json(r) {
        obj["trial"] = t;
    }
    if let Some(j) = jev_json(r) {
        obj["jev"] = j;
    }
    // Unknown per-router keys survive normalization untouched; keys
    // the normalized surface emits always win over stale extra.
    if let Value::Object(map) = &mut obj {
        for (key, value) in &r.extra {
            map.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    obj
}

pub fn normalize_config_json(cfg: &Config) -> Value {
    let d = &cfg.default_router;
    let mut routers = Map::new();
    for (key, r) in &cfg.routers {
        routers.insert(key.clone(), router_json(r));
    }
    let mut out = json!({
        "version": cfg.version,
        "name": d.name,
        "mode": d.mode.as_str(),
        "endpoint": {"url": d.endpoint_url, "model": d.endpoint_model},
        "tiers": {
            "SIMPLE": d.tiers[0],
            "MEDIUM": d.tiers[1],
            "COMPLEX": d.tiers[2],
            "REASONING": d.tiers[3],
        },
        "shareGroups": share_groups_json(&d.share_groups),
        "struggleThreshold": d.struggle_threshold,
        "escalationCap": d.escalation_cap,
        "ttlTable": router_json(d)["ttlTable"].clone(),
        "cooldownMs": d.cooldown_ms,
        "rule": d.rule.as_str(),
        "complexFloor": d.complex_floor,
        "cumThreshold": d.cum_threshold,
        "contextWindow": d.context_window,
        "routers": routers,
    });
    if let Some(t) = trial_json(d) {
        out["trial"] = t;
    }
    if let Some(j) = jev_json(d) {
        out["jev"] = j;
    }
    // Unknown auto-level keys survive normalization untouched.
    if let Value::Object(map) = &mut out {
        for (key, value) in &d.extra {
            map.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    // Unknown top-level keys survive normalization untouched; keys the
    // normalized surface emits always win over a stale extra.
    if let Value::Object(map) = &mut out {
        for (key, value) in &cfg.extra {
            map.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    out
}

/// TTL (ms) for a provider: per-provider entry or the table default;
/// non-positive/non-finite values fall back to DEFAULT_TTL_MS (ttlFor).
pub fn ttl_for(cfg: &RouterCfg, provider: &str) -> u64 {
    let v = cfg
        .ttl_table
        .get(provider)
        .copied()
        .unwrap_or(cfg.default_ttl_ms);
    if v.is_finite() && v > 0.0 {
        v as u64
    } else {
        DEFAULT_TTL_MS as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn router_jev_parses_instructions_criteria_and_fallback_tier() {
        let v = json!({
            "routers": {
                "legal": {
                    "jev": {
                        "instructions": "Judge legal risk first.",
                        "criteria": { "SIMPLE": "legal simple", "COMPLEX": "legal complex" },
                        "fallbackTier": "Complex"
                    }
                }
            }
        });
        let cfg = parse_config_value(&v).unwrap();
        let r = cfg.routers.get("legal").expect("named router");
        let j = r.jev.as_ref().expect("jev block");
        assert_eq!(j.instructions.as_deref(), Some("Judge legal risk first."));
        assert_eq!(j.criteria[0].as_deref(), Some("legal simple"));
        assert_eq!(j.criteria[1], None);
        assert_eq!(j.criteria[2].as_deref(), Some("legal complex"));
        assert_eq!(j.fallback_tier.as_deref(), Some("Complex"));
    }

    #[test]
    fn named_router_inherits_default_jev_when_absent() {
        let v = json!({
            "jev": { "instructions": "base instructions", "fallbackTier": "Medium" },
            "routers": { "coding": {} }
        });
        let cfg = parse_config_value(&v).unwrap();
        let base = cfg.default_router.jev.as_ref().expect("default jev");
        assert_eq!(base.instructions.as_deref(), Some("base instructions"));
        let r = cfg.routers.get("coding").expect("named router");
        let j = r.jev.as_ref().expect("inherited jev");
        assert_eq!(j.instructions.as_deref(), Some("base instructions"));
        assert_eq!(j.fallback_tier.as_deref(), Some("Medium"));
    }

    #[test]
    fn normalize_round_trips_jev_block() {
        let v = json!({
            "routers": {
                "legal": {
                    "jev": {
                        "instructions": "Judge legal risk first.",
                        "criteria": { "REASONING": "legal reasoning" },
                        "fallbackTier": "Maximum"
                    }
                }
            }
        });
        let cfg = parse_config_value(&v).unwrap();
        let out = normalize_config_json(&cfg);
        let j = &out["routers"]["legal"]["jev"];
        assert_eq!(j["instructions"], json!("Judge legal risk first."));
        assert_eq!(j["criteria"]["REASONING"], json!("legal reasoning"));
        assert_eq!(j["fallbackTier"], json!("Maximum"));
        // Re-parse the normalized doc: values survive.
        let cfg2 = parse_config_value(&out).unwrap();
        let j2 = cfg2.routers["legal"].jev.as_ref().expect("jev");
        assert_eq!(j2.instructions.as_deref(), Some("Judge legal risk first."));
        assert_eq!(j2.criteria[3].as_deref(), Some("legal reasoning"));
        assert_eq!(j2.fallback_tier.as_deref(), Some("Maximum"));
    }

    #[test]
    fn absent_jev_stays_none_and_is_not_emitted() {
        let cfg = parse_config_value(&json!({})).unwrap();
        assert!(cfg.default_router.jev.is_none());
        let out = normalize_config_json(&cfg);
        assert!(out.get("jev").is_none());
    }

    #[test]
    fn router_context_window_defaults_and_emits() {
        let cfg = parse_config_value(&json!({})).unwrap();
        assert_eq!(cfg.default_router.context_window, 400_000);
        assert_eq!(cfg.default_router.context_window, DEFAULT_ROUTER_CONTEXT_WINDOW);
        let out = normalize_config_json(&cfg);
        assert_eq!(out["contextWindow"], json!(400000));
    }

    #[test]
    fn named_router_inherits_default_context_window() {
        let v = json!({
            "contextWindow": 250000,
            "routers": { "coding": {} }
        });
        let cfg = parse_config_value(&v).unwrap();
        assert_eq!(cfg.default_router.context_window, 250000);
        let r = cfg.routers.get("coding").expect("named router");
        assert_eq!(r.context_window, 250000);
        let out = normalize_config_json(&cfg);
        assert_eq!(out["routers"]["coding"]["contextWindow"], json!(250000));
    }

    #[test]
    fn named_router_explicit_context_window_wins() {
        let v = json!({
            "contextWindow": 250000,
            "routers": { "coding": { "contextWindow": 123456 } }
        });
        let cfg = parse_config_value(&v).unwrap();
        assert_eq!(cfg.default_router.context_window, 250000);
        let r = cfg.routers.get("coding").expect("named router");
        assert_eq!(r.context_window, 123456);
        let out = normalize_config_json(&cfg);
        assert_eq!(out["contextWindow"], json!(250000));
        assert_eq!(out["routers"]["coding"]["contextWindow"], json!(123456));
    }

    #[test]
    fn router_context_window_zero_preserved_and_snake_case() {
        let v = json!({
            "context_window": 0,
            "routers": { "coding": { "context_window": 0 } }
        });
        let cfg = parse_config_value(&v).unwrap();
        assert_eq!(cfg.default_router.context_window, 0);
        assert_eq!(cfg.routers["coding"].context_window, 0);
        let out = normalize_config_json(&cfg);
        assert_eq!(out["contextWindow"], json!(0));
        assert_eq!(out["routers"]["coding"]["contextWindow"], json!(0));
    }
}

/// Normalized config as a JSON string, or a clear error for garbage JSON /
/// a non-object top level. Everything else is lenient (config.mjs parity),
/// plus case-insensitive tier keys/mode and a kept `cooldownMs`.
pub fn parse_config(json: String) -> Result<String, String> {
    // Tolerate a UTF-8 BOM (the GUI/other editors may write one).
    let json = json.strip_prefix('\u{FEFF}').unwrap_or(&json);
    let value: Value = serde_json::from_str(json)
        .map_err(|e| format!("autorouter config is not valid JSON: {e}"))?;
    let cfg = parse_config_value(&value)?;
    Ok(normalize_config_json(&cfg).to_string())
}
