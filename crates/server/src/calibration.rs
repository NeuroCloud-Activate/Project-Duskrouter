//! Jev recalibration loop (design: jev-recalibration-design.md).
//!
//! Capture -> label -> propose -> approve/revert, all offline against
//! stored rows. Fixed defaults stay the shipped ones (choice rule,
//! COMPLEX floor 0.40, cumulative 0.8, struggle 0.35, cap 1); a proposal
//! is only ever applied by explicit user approval through
//! `/api/jev/recal/approve` (atomic save writes the usual
//! `config.json.bak-<ts>`), never automatically. The gold set is the
//! anchor: a candidate that is worse on it is rejected. No request or
//! response text is ever stored -- only judge probabilities/choice/
//! source/noul, the wording hash, and in-force params snapshot.
//!
//! lean-ctx: ceiling = decisions+rollups join is best-effort (turn_index
//! mismatch yields an excluded row, never a fabricated label); upgrade
//! when a dedicated episode id links them exactly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use autorouter_core_impl::config::{Config, Rule, RouterCfg};
use autorouter_core_impl::decide::TierProbs;
use serde::{Serialize, Serializer};
use serde_json::{json, Map, Value};

use crate::jev::{JevParams, JevSource, Tier, TierVerdict};
use crate::store::{Store, StoreError};

/// Sessions/turns joined at most this many recent rows (API path only).
pub const MAX_EPISODES: usize = 5000;
pub const DEFAULT_HALF_LIFE_DAYS: f64 = 45.0;
pub const META_PREFIX: &str = "jev_recal_prev:";

fn clamp01(v: f64) -> f64 {
    if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }
}

fn tier_index(label: &str) -> Option<usize> {
    match label.trim().to_ascii_uppercase().as_str() {
        "SIMPLE" => Some(0),
        "MEDIUM" => Some(1),
        "COMPLEX" => Some(2),
        "REASONING" => Some(3),
        _ => None,
    }
}

fn index_tier(idx: usize) -> &'static str {
    ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"][idx.min(3)]
}

// ---------------------------------------------------------------- params

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Params {
    pub rule: String,
    pub complex_floor: f64,
    pub cum_threshold: f64,
    pub struggle_threshold: f64,
    pub escalation_cap: u32,
}

/// Shipped defaults: today's wording, choice rule, floor 0.40,
/// cumulative 0.8, struggle 0.35, cap 1.
pub fn default_params() -> Params {
    Params {
        rule: "choice".to_string(),
        complex_floor: 0.40,
        cum_threshold: 0.8,
        struggle_threshold: 0.35,
        escalation_cap: 1,
    }
}

impl Default for Params {
    fn default() -> Self { default_params() }
}

impl Params {
    pub fn from_router_cfg(cfg: &RouterCfg) -> Self {
        Params {
            rule: cfg.rule.as_str().to_string(),
            complex_floor: cfg.complex_floor,
            cum_threshold: cfg.cum_threshold,
            struggle_threshold: cfg.struggle_threshold,
            escalation_cap: cfg.escalation_cap,
        }
    }

    /// Validate an approve payload; returns normalised params or Err(msg).
    pub fn validate(v: &Value) -> Result<Params, String> {
        let o = v.as_object().ok_or("params must be a JSON object")?;
        let rule = o.get("rule").and_then(|x| x.as_str()).ok_or_else(|| "rule is required".to_string())?.to_string();
        if !matches!(rule.as_str(), "choice" | "cumulative" | "argmax") {
            return Err(format!("rule must be choice|cumulative|argmax, got {rule:?}"));
        }
        // All five knobs required: omitted fields must never silently
        // reset to shipped defaults (review Minor).
        let num = |k: &str| -> Result<f64, String> {
            let x = o.get(k).filter(|v| !v.is_null())
                .ok_or_else(|| format!("{k} is required"))?;
            x.as_f64().filter(|n| n.is_finite() && (0.0..=1.0).contains(n))
                .ok_or_else(|| format!("{k} must be a number in 0..=1"))
        };
        let cap_v = o.get("escalationCap").filter(|v| !v.is_null())
            .ok_or("escalationCap is required")?;
        let cap_n = cap_v.as_u64().ok_or("escalationCap must be a non-negative integer")?;
        if !(1..=16).contains(&cap_n) {
            return Err("escalationCap must be in 1..=16".to_string());
        }
        Ok(Params {
            rule,
            complex_floor: num("complexFloor")?,
            cum_threshold: num("cumThreshold")?,
            struggle_threshold: num("struggleThreshold")?,
            escalation_cap: cap_n as u32,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Caps {
    pub provisional_min: f64,
    pub server_share_floor: f64,
    pub decisive_share_floor: f64,
    pub half_life_days: f64,
}

impl Default for Caps {
    fn default() -> Self {
        Caps { provisional_min: 30.0, server_share_floor: 0.80, decisive_share_floor: 0.50, half_life_days: DEFAULT_HALF_LIFE_DAYS }
    }
}

// ---------------------------------------------------------------- capture

fn ser_probs<S>(v: &Option<[f64; 4]>, s: S) -> Result<S::Ok, S::Error>
where S: Serializer {
    match v {
        None => s.serialize_none(),
        Some(p) => {
            let mut m = Map::new();
            for (k, x) in ["simple", "medium", "complex", "reasoning"].iter().zip(p.iter()) {
                m.insert(k.to_string(), json!(clamp01(*x)));
            }
            s.serialize_some(&Value::Object(m))
        }
    }
}

/// What settlement persists per decision (`attempts_json.jevProbs`).
/// Numbers + hashes only -- never ask/state/response text.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capture {
    #[serde(serialize_with = "ser_probs")]
    pub probs: Option<[f64; 4]>,
    pub choice: Option<String>,
    pub source: String,
    pub from_server: bool,
    pub noul: f64,
    pub params_sha: String,
    pub params: Params,
}

pub fn capture_from_verdict(v: &TierVerdict, wording: &JevParams) -> Capture {
    capture_with_params(v, wording, &default_params())
}

#[cfg(test)]
mod zdr_judge_capture_tests {
    use super::*;
    #[test]
    fn capture_emitted_when_probs_none() {
        let mut v = TierVerdict {
            tier: Some(crate::jev::Tier::Medium),
            choice: None,
            probs: None,
            noul: 0.0,
            from_server: true,
            source: crate::jev::JevSource::Server,
            latency_ms: 12,
            error: None,
        };
        let wording = JevParams::default();
        let cap = capture_with_params(&v, &wording, &Params::default());
        assert_eq!(cap.probs, None);
        assert_eq!(cap.choice.as_deref(), Some("MEDIUM"));
        let j = serde_json::to_value(&cap).unwrap();
        assert_eq!(j["probs"], Value::Null);
        assert_eq!(j["choice"], "MEDIUM");
        v.tier = None;
        let cap2 = capture_with_params(&v, &wording, &Params::default());
        assert_eq!(cap2.probs, None);
    }
}

pub fn capture_with_params(v: &TierVerdict, wording: &JevParams, params: &Params) -> Capture {
    let source = match v.source {
        JevSource::Server => "Server",
        JevSource::Heuristic => "Heuristic",
        JevSource::Coalesced => "Coalesced",
        JevSource::Disabled => "Disabled",
    };
    Capture {
        probs: v.probs,
        choice: v.choice.clone().or_else(|| v.tier.map(|t| t.as_str().to_string())),
        source: source.to_string(),
        from_server: v.from_server,
        noul: clamp01(v.noul),
        params_sha: wording.sha(),
        params: params.clone(),
    }
}

// ---------------------------------------------------------------- replay

/// Replay stored probabilities through the core rule (shared with the
/// live brain: `machine::rule_tier`), so a parity drift is impossible.
pub fn replay_tier(p: &Params, choice: Option<usize>, probs: Option<[f64; 4]>, from_server: bool) -> Option<usize> {
    let mut cfg = RouterCfg::default();
    cfg.rule = Rule::parse(&p.rule);
    cfg.complex_floor = p.complex_floor;
    cfg.cum_threshold = p.cum_threshold;
    let tp = match probs {
        Some(a) => TierProbs { simple: Some(a[0]), medium: Some(a[1]), complex: Some(a[2]), reasoning: Some(a[3]) },
        None => TierProbs { simple: None, medium: None, complex: None, reasoning: None },
    };
    autorouter_core_impl::machine::rule_tier(&cfg, &tp, choice, from_server)
}

// ---------------------------------------------------------------- episodes

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct CapturedVerdict {
    #[serde(default)]
    pub probs: Option<[f64; 4]>,
    #[serde(default)]
    pub choice: Option<String>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub from_server: bool,
    #[serde(default)]
    pub noul: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct Episode {
    pub session_id: String,
    #[serde(default)]
    pub turn_index: i64,
    #[serde(default)]
    pub ts_ms: i64,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub cause: Option<String>,
    #[serde(default)]
    pub rule: Option<String>,
    #[serde(default)]
    pub is_shadow: bool,
    #[serde(default)]
    pub escalated: i64,
    #[serde(default)]
    pub assignment: Option<String>,
    #[serde(default)]
    pub clean: Option<i64>,
    #[serde(default)]
    pub basis: String,
    #[serde(default)]
    pub struggle_evidence: bool,
    #[serde(default)]
    pub tool_fail_count: i64,
    #[serde(default)]
    pub captured: Option<CapturedVerdict>,
    /// Router that served this episode (`decisions.router_key`,
    /// rollup fallback). Empty on legacy/test rows => default router.
    #[serde(default)]
    pub router_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Label {
    TooLowStrong,
    TooLowWeak,
    Sufficient,
}

pub fn label_episode(e: &Episode) -> Option<Label> {
    if e.is_shadow { return None; }
    if e.assignment.as_deref() == Some("user-pin") { return None; }
    // Trial serves are off-policy by design; never fit on them.
    if e.assignment.as_deref() == Some("trial") || e.cause.as_deref() == Some("trial") { return None; }
    if e.cause.as_deref() == Some("heuristic") { return None; }
    let cap = e.captured.as_ref()?;
    if cap.probs.is_none() { return None; }
    if !matches!(cap.source.as_str(), "Server" | "Coalesced") { return None; }
    let clean = e.clean?;
    // Objective labels only: judge-derived ("judged") clean scores are
    // the judge grading its own calls -- circular as fitting labels.
    if !e.basis.eq_ignore_ascii_case("objective") { return None; }
    // Failure at the top tiers says nothing about the floor/rule mapping.
    if clean == 0 {
        if let Some(t) = e.tier.as_deref().and_then(tier_index) {
            if t >= 2 { return None; }
        }
    }
    if e.escalated == 1 && clean == 1 {
        return Some(Label::TooLowStrong);
    }
    if clean == 0 && e.basis.eq_ignore_ascii_case("objective") && e.struggle_evidence {
        return Some(Label::TooLowWeak);
    }
    if clean == 1 && e.escalated == 0 {
        return Some(Label::Sufficient);
    }
    None
}

fn picked_index(e: &Episode) -> Option<usize> {
    e.tier.as_deref().and_then(tier_index)
}

fn required_index(label: Label, picked: Option<usize>) -> Option<usize> {
    let p = picked?;
    Some(match label {
        Label::Sufficient => p,
        Label::TooLowStrong | Label::TooLowWeak => (p + 1).min(3),
    })
}

fn episode_loss(p: &Params, e: &Episode, label: Label) -> f64 {
    let cap = e.captured.as_ref().expect("labelled episode has capture");
    let choice = cap.choice.as_deref().and_then(tier_index);
    let pred = replay_tier(p, choice, cap.probs, cap.from_server);
    let Some(req) = required_index(label, picked_index(e)) else { return 3.0 };
    let Some(pred) = pred else { return 3.0 };
    let req = req as i64;
    let pred = pred as i64;
    let weak = label == Label::TooLowWeak;
    // Asymmetric loss (design): too-low costs 3x too-high. Sufficient
    // below T is unobserved (selective labels): discounted, not free.
    if pred < req {
        let w = if weak { 0.5 } else { 1.0 };
        if label == Label::Sufficient {
            // Below-required on a success must cost at least as much as
            // over-provisioning (1.0x/step): success at T proves nothing
            // about T-1 (selective labels), so never tilt cheaper.
            return (req - pred) as f64 * 1.0;
        }
        return (req - pred) as f64 * 3.0 * w;
    }
    let w = if weak { 0.5 } else { 1.0 };
    (pred - req) as f64 * w
}

fn struggle_loss(p: &Params, e: &Episode) -> f64 {
    let cap = match e.captured.as_ref() { Some(c) => c, None => return 0.0 };
    let mech = autorouter_core_impl::decide::Mechanical {
        repeat_count: 0,
        fail_count: e.tool_fail_count.max(0) as u32,
        edit_fail_loop: false,
        graded_repeat_count: 0,
    };
    let pred = autorouter_core_impl::struggle::struggle_escalates(cap.noul, &mech, Some(p.struggle_threshold));
    match (pred, e.struggle_evidence) {
        (true, true) | (false, false) => 0.0,
        (false, true) => 2.0, // missed bump
        (true, false) => 1.0, // false bump
    }
}

fn decay_weight(ts_ms: i64, now_ms: i64, half_life_days: f64) -> f64 {
    let age_days = ((now_ms - ts_ms).max(0) as f64) / 86_400_000.0;
    0.5f64.powf(age_days / half_life_days.max(1.0))
}

struct Scored { loss: f64, too_low: f64, over: f64, n: f64 }

fn score(p: &Params, labelled: &[(Episode, Label)], weights: &[f64]) -> Scored {
    let mut s = Scored { loss: 0.0, too_low: 0.0, over: 0.0, n: 0.0 };
    for ((e, label), w) in labelled.iter().zip(weights.iter()) {
        s.loss += w * (episode_loss(p, e, *label) + struggle_loss(p, e));
        s.n += w;
        let cap = e.captured.as_ref().unwrap();
        let pred = replay_tier(p, cap.choice.as_deref().and_then(tier_index), cap.probs, cap.from_server);
        if let (Some(pr), Some(req)) = (pred, required_index(*label, picked_index(e))) {
            if pr < req { s.too_low += w; } else if pr > req { s.over += w; }
        }
    }
    s
}

// ---------------------------------------------------------------- gold

#[derive(Debug, Clone, PartialEq)]
pub struct GoldRow {
    pub probs: [f64; 4],
    pub choice: Option<usize>,
    pub gold: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GoldMetrics {
    pub exact: usize,
    pub total: usize,
    pub complex_recall: Option<f64>,
    pub simple_recall: Option<f64>,
}

pub fn gold_metrics(p: &Params, gold: &[GoldRow]) -> GoldMetrics {
    let mut exact = 0usize;
    let (mut cc, mut ct, mut sc, mut st) = (0usize, 0usize, 0usize, 0usize);
    for r in gold {
        let pred = replay_tier(p, r.choice, Some(r.probs), true);
        if pred == Some(r.gold) { exact += 1; }
        if r.gold == 2 { ct += 1; if pred == Some(2) { cc += 1; } }
        if r.gold == 0 { st += 1; if pred == Some(0) { sc += 1; } }
    }
    GoldMetrics {
        exact,
        total: gold.len(),
        complex_recall: if ct > 0 { Some(cc as f64 / ct as f64) } else { None },
        simple_recall: if st > 0 { Some(sc as f64 / st as f64) } else { None },
    }
}

fn gold_worse(cand: &GoldMetrics, cur: &GoldMetrics) -> bool {
    if cand.exact < cur.exact { return true; }
    if let (Some(c), Some(u)) = (cand.complex_recall, cur.complex_recall) {
        if c < u - 1e-9 { return true; }
    }
    if let (Some(c), Some(u)) = (cand.simple_recall, cur.simple_recall) {
        if c < u - 1e-9 { return true; }
    }
    false
}

pub fn load_gold_rows(path: &Path) -> Result<Vec<GoldRow>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let v: Value = serde_json::from_slice(text.as_bytes()).map_err(|e| format!("parse {}: {e}", path.display()))?;
    let arr = v.as_array().ok_or_else(|| format!("{}: expected JSON array", path.display()))?;
    let mut out = Vec::new();
    for row in arr {
        let gold = match row.get("gold").and_then(|g| g.as_str()).and_then(tier_index) {
            Some(g) => g,
            None => continue,
        };
        let rt = match row.get("response_tier") { Some(r) => r, None => continue };
        let choice = rt.get("choice").and_then(|c| c.as_str()).and_then(tier_index);
        let probs_o = match rt.get("probabilities").and_then(|p| p.as_object()) {
            Some(p) => p,
            None => continue,
        };
        let mut probs = [0.0f64; 4];
        for (i, k) in ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"].iter().enumerate() {
            probs[i] = probs_o.get(*k).and_then(|x| x.as_f64()).unwrap_or(0.0);
        }
        out.push(GoldRow { probs, choice, gold });
    }
    Ok(out)
}

fn gold_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/jev_s10").join(name)
}

/// Gold anchors compiled into the binary, so the gate survives
/// packaging that ships only the executable (review Critical 1).
/// `crates/server/src` -> workspace root is `../../../`.
const GOLD_SEARCH148: &str = include_str!("../../../test-vectors/jev_s10/search148.json");
const GOLD_HELDOUT50: &str = include_str!("../../../test-vectors/jev_s10/heldout50.json");

fn parse_gold_rows(text: &str) -> Result<Vec<GoldRow>, String> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let v: Value = serde_json::from_slice(text.as_bytes())
        .map_err(|e| format!("parse gold anchor: {e}"))?;
    let arr = v.as_array().ok_or_else(|| "gold anchor: expected JSON array".to_string())?;
    let mut out = Vec::new();
    for row in arr {
        let gold = match row.get("gold").and_then(|g| g.as_str()).and_then(tier_index) {
            Some(g) => g,
            None => continue,
        };
        let rt = match row.get("response_tier") { Some(r) => r, None => continue };
        let choice = rt.get("choice").and_then(|c| c.as_str()).and_then(tier_index);
        let probs_o = match rt.get("probabilities").and_then(|p| p.as_object()) {
            Some(p) => p,
            None => continue,
        };
        let mut probs = [0.0f64; 4];
        for (i, k) in ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"].iter().enumerate() {
            probs[i] = probs_o.get(*k).and_then(|x| x.as_f64()).unwrap_or(0.0);
        }
        out.push(GoldRow { probs, choice, gold });
    }
    Ok(out)
}

fn gold_anchor_rows_compiled() -> Vec<GoldRow> {
    parse_gold_rows(GOLD_SEARCH148).unwrap_or_default()
}

fn heldout_rows_compiled() -> Vec<GoldRow> {
    parse_gold_rows(GOLD_HELDOUT50).unwrap_or_default()
}

// ---------------------------------------------------------------- proposal

#[derive(Debug, Clone)]
pub struct CalibrationInput {
    pub current: Params,
    pub episodes: Vec<Episode>,
    pub gold: Vec<GoldRow>,
    pub caps: Caps,
    pub now_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposalOutcome {
    pub status: String,
    pub current: Params,
    pub proposal: Option<Params>,
    pub evidence: Value,
}

fn ledger_json(s: &Scored) -> Value {
    json!({
        "loss": s.loss,
        "too_low_rate": if s.n > 0.0 { s.too_low / s.n } else { 0.0 },
        "over_rate": if s.n > 0.0 { s.over / s.n } else { 0.0 },
        "effective_n": s.n,
    })
}

fn distance(a: &Params, b: &Params) -> f64 {
    let mut d = ((a.complex_floor - b.complex_floor).abs() * 20.0)
        + ((a.cum_threshold - b.cum_threshold).abs() * 20.0)
        + ((a.struggle_threshold - b.struggle_threshold).abs() * 20.0);
    if a.rule != b.rule { d += 2.0; }
    d
}

pub fn compute_proposal(inp: &CalibrationInput) -> ProposalOutcome {
    let caps = &inp.caps;
    let labelled: Vec<(Episode, Label)> = inp.episodes.iter()
        .filter_map(|e| label_episode(e).map(|l| (e.clone(), l)))
        .collect();
    let weights: Vec<f64> = labelled.iter()
        .map(|(e, _)| decay_weight(e.ts_ms, inp.now_ms, caps.half_life_days))
        .collect();
    let effective_n: f64 = weights.iter().sum();
    let server_rows = inp.episodes.iter().filter(|e| {
        e.captured.as_ref().is_some_and(|c| c.probs.is_some() && matches!(c.source.as_str(), "Server" | "Coalesced"))
    }).count();
    let server_share = if inp.episodes.is_empty() { 0.0 } else { server_rows as f64 / inp.episodes.len() as f64 };
    let decisive = labelled.iter().filter(|(e, _)| {
        e.basis.eq_ignore_ascii_case("objective")
    }).count();
    let decisive_share = if labelled.is_empty() { 0.0 } else { decisive as f64 / labelled.len() as f64 };

    let before = score(&inp.current, &labelled, &weights);
    let gold_before = if inp.gold.is_empty() { None } else { Some(gold_metrics(&inp.current, &inp.gold)) };

    let mut evidence = Map::new();
    evidence.insert("labelled".into(), json!(labelled.len()));
    evidence.insert("effective_n".into(), json!(effective_n));
    evidence.insert("server_share".into(), json!(server_share));
    evidence.insert("decisive_share".into(), json!(decisive_share));
    evidence.insert("provisional_min".into(), json!(caps.provisional_min));
    evidence.insert("before".into(), ledger_json(&before));
    if let Some(g) = &gold_before {
        evidence.insert("gold_before".into(), json!({
            "exact": g.exact, "total": g.total,
            "complex_recall": g.complex_recall, "simple_recall": g.simple_recall,
        }));
    }

    // Fail closed: no gold anchor, no proposal (review Critical 1).
    if inp.gold.is_empty() {
        return ProposalOutcome {
            status: "blocked_gold".to_string(),
            current: inp.current.clone(),
            proposal: None,
            evidence: Value::Object(evidence),
        };
    }

    let enough = effective_n >= caps.provisional_min
        && server_share >= caps.server_share_floor
        && decisive_share >= caps.decisive_share_floor;
    if !enough || labelled.is_empty() {
        return ProposalOutcome {
            status: "collecting".to_string(),
            current: inp.current.clone(),
            proposal: None,
            evidence: Value::Object(evidence),
        };
    }

    // Split-half validation rows (newer half must not get worse).
    let mut order: Vec<usize> = (0..labelled.len()).collect();
    order.sort_by_key(|&i| labelled[i].0.ts_ms);
    let split = order.len() / 2;
    let newer_idx: Vec<usize> = order[split..].to_vec();
    let newer: Vec<(Episode, Label)> = newer_idx.iter().map(|&i| labelled[i].clone()).collect();
    let newer_w: Vec<f64> = newer_idx.iter().map(|&i| weights[i]).collect();
    let newer_before = score(&inp.current, &newer, &newer_w);

    let floors: Vec<f64> = (0..20).map(|i| i as f64 * 0.05).collect();
    let cums: Vec<f64> = (10..20).map(|i| i as f64 * 0.05).collect();
    let struggles = [0.15, 0.20, 0.25, 0.30, 0.35, 0.40, 0.45, 0.50, 0.60];

    // struggle_threshold is separable (its loss never touches rule
    // replay): fit it on its own grid, then grid rule/floor/cum.
    let mut best_struggle = inp.current.struggle_threshold;
    {
        let mut bl: Option<(f64, f64)> = None;
        for &st in &struggles {
            let mut probe = inp.current.clone();
            probe.struggle_threshold = st;
            let mut l = 0.0f64;
            for ((e, _), w) in labelled.iter().zip(weights.iter()) { l += w * struggle_loss(&probe, e); }
            let better = match &bl {
                None => true,
                Some((_, bloss)) => l < *bloss - 1e-9 || ((l - *bloss).abs() <= 1e-9 && (st - inp.current.struggle_threshold).abs() < (best_struggle - inp.current.struggle_threshold).abs()),
            };
            if better { bl = Some((st, l)); best_struggle = st; }
        }
    }

    let mut best: Option<(Params, Scored)> = None;
    let mut gold_blocked_any = false;
    let mut consider = |cand: Params, best: &mut Option<(Params, Scored)>, gold_blocked_any: &mut bool| {
        let sc = score(&cand, &labelled, &weights);
        let better = match best {
            None => true,
            Some((bp, bs)) => {
                sc.loss < bs.loss - 1e-9
                    || ((sc.loss - bs.loss).abs() <= 1e-9
                        && distance(&cand, &inp.current) < distance(bp, &inp.current) - 1e-9)
            }
        };
        if !better { return; }
        if let Some(gb) = &gold_before {
            let gm = gold_metrics(&cand, &inp.gold);
            if gold_worse(&gm, gb) { *gold_blocked_any = true; return; }
        }
        let nv = score(&cand, &newer, &newer_w);
        if nv.loss > newer_before.loss + 1e-9 { return; }
        *best = Some((cand, sc));
    };
    for rule in ["choice", "cumulative", "argmax"] {
        for &floor in &floors {
            for &cum in &cums {
                let cand = Params {
                    rule: rule.to_string(),
                    complex_floor: (floor * 100.0).round() / 100.0,
                    cum_threshold: (cum * 100.0).round() / 100.0,
                    struggle_threshold: best_struggle,
                    escalation_cap: inp.current.escalation_cap,
                };
                consider(cand, &mut best, &mut gold_blocked_any);
            }
        }
    }

    let (cand, cand_sc) = match best {
        Some(x) => x,
        None => {
            return ProposalOutcome {
                status: if gold_blocked_any { "blocked_gold".to_string() } else { "no_proposal".to_string() },
                current: inp.current.clone(),
                proposal: None,
                evidence: Value::Object(evidence),
            };
        }
    };
    if cand_sc.loss >= before.loss - 1e-9 || cand == inp.current {
        return ProposalOutcome {
            status: "no_proposal".to_string(),
            current: inp.current.clone(),
            proposal: None,
            evidence: Value::Object(evidence),
        };
    }

    evidence.insert("after".into(), ledger_json(&cand_sc));
    if let Some(gb) = &gold_before {
        let gm = gold_metrics(&cand, &inp.gold);
        let _ = gb;
        evidence.insert("gold_after".into(), json!({
            "exact": gm.exact, "total": gm.total,
            "complex_recall": gm.complex_recall, "simple_recall": gm.simple_recall,
        }));
    }
    ProposalOutcome {
        status: "proposal".to_string(),
        current: inp.current.clone(),
        proposal: Some(cand),
        evidence: Value::Object(evidence),
    }
}

// ---------------------------------------------------------------- config

pub fn params_from_doc(doc: &Value, router: &str) -> Result<Params, String> {
    let cfg: Config = crate::pipeline::parse_auto_config(doc);
    if router.is_empty() || router == "auto" {
        return Ok(Params::from_router_cfg(&cfg.default_router));
    }
    cfg.routers.get(router).map(Params::from_router_cfg)
        .ok_or_else(|| format!("unknown router: {router}"))
}

fn auto_router_obj<'a>(doc: &'a mut Value, router: &str) -> Option<&'a mut Map<String, Value>> {
    let auto = doc.as_object_mut()?.get_mut("auto")?.as_object_mut()?;
    if router.is_empty() || router == "auto" {
        return Some(auto);
    }
    auto.get_mut("routers")?.as_object_mut()?.get_mut(router)?.as_object_mut()
}

/// Write the five calibratable fields into the merged doc (`auto` for the
/// default router, `auto.routers[name]` for named ones). Pure; caller
/// persists atomically (existing backup path).
pub fn apply_params_to_auto(doc: &mut Value, router: &str, p: &Params) -> bool {
    let Some(o) = auto_router_obj(doc, router) else { return false };
    o.insert("rule".to_string(), json!(p.rule));
    o.insert("complexFloor".to_string(), json!(p.complex_floor));
    o.insert("cumThreshold".to_string(), json!(p.cum_threshold));
    o.insert("struggleThreshold".to_string(), json!(p.struggle_threshold));
    o.insert("escalationCap".to_string(), json!(p.escalation_cap));
    true
}

pub fn wording_sha() -> String {
    JevParams::default().sha()
}

// ---------------------------------------------------------------- store

fn parse_captured(attempts_json: &str) -> Option<CapturedVerdict> {
    let v: Value = serde_json::from_str(attempts_json).ok()?;
    let jp = v.get("jevProbs")?;
    let probs = match jp.get("probs") {
        Some(Value::Array(a)) if a.len() == 4 => {
            let mut out = [0.0f64; 4];
            for (i, x) in a.iter().enumerate() { out[i] = x.as_f64().unwrap_or(0.0); }
            Some(out)
        }
        Some(Value::Object(o)) => {
            let get = |keys: &[&str]| keys.iter().find_map(|k| o.get(*k)).and_then(|x| x.as_f64()).unwrap_or(0.0);
            Some([
                get(&["simple", "SIMPLE"]),
                get(&["medium", "MEDIUM"]),
                get(&["complex", "COMPLEX"]),
                get(&["reasoning", "REASONING"]),
            ])
        }
        _ => None,
    };
    Some(CapturedVerdict {
        probs,
        choice: jp.get("choice").and_then(|c| c.as_str()).map(str::to_string),
        source: jp.get("source").and_then(|s| s.as_str()).unwrap_or("").to_string(),
        from_server: jp.get("fromServer").and_then(|x| x.as_bool()).unwrap_or(false),
        noul: jp.get("noul").and_then(|x| x.as_f64()).unwrap_or(0.0),
    })
}

/// Recent labelled-join input rows: decisions carrying `jevProbs`
/// LEFT JOINed to episode rollups on session+turn. API/admin path only;
/// bounded, newest first. Unmatched rows stay (basis unknown -> excluded).
pub fn load_episodes(store: &Store) -> Result<Vec<Episode>, StoreError> {
    store.with_read(|c| {
        let mut stmt = c.prepare(
            "SELECT d.session_id, d.turn_index, d.ts_ms, d.tier, d.cause, d.rule, \
             d.is_shadow, d.escalated, d.assignment, d.tool_fail_count, d.attempts_json, \
             r.clean, r.basis, r.tool_fail_count, r.tier, r.closed_ms, \
             d.router_key, r.router_key, r.assignment \
             FROM decisions d \
             LEFT JOIN task_rollups r ON r.session_id = d.session_id AND r.turn_index = d.turn_index \
             WHERE d.session_id IS NOT NULL AND d.attempts_json LIKE '%\"jevProbs\"%' \
             ORDER BY d.ts_ms DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![MAX_EPISODES as i64], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<i64>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, String>(10)?,
                row.get::<_, Option<i64>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<i64>>(13)?,
                row.get::<_, Option<String>>(14)?,
                row.get::<_, Option<i64>>(15)?,
                row.get::<_, Option<String>>(16)?,
                row.get::<_, Option<String>>(17)?,
                row.get::<_, Option<String>>(18)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (sid, turn, ts, dtier, cause, rule, shadow, desc, assign, dfail, attempts, clean, basis, rfail, rtier, closed, drouter, rrouter, rassign) = r?;
            let Some(sid) = sid else { continue };
            let fails = rfail.or(dfail).unwrap_or(0);
            let struggle_evidence = fails >= 3
                || matches!(cause.as_deref(), Some("escalate") | Some("struggle"));
            out.push(Episode {
                session_id: sid,
                turn_index: turn.unwrap_or(0),
                ts_ms: closed.or(Some(ts)).unwrap_or(ts),
                tier: rtier.or(dtier),
                cause,
                rule,
                is_shadow: shadow != 0,
                escalated: desc.unwrap_or(0),
                assignment: assign.or(rassign),
                clean,
                basis: basis.unwrap_or_else(|| "unknown".to_string()),
                struggle_evidence,
                tool_fail_count: fails,
                captured: parse_captured(&attempts),
                router_key: drouter.or(rrouter).unwrap_or_default(),
            });
        }
        Ok(out)
    })
}

pub fn gold_anchor_rows() -> Vec<GoldRow> {
    // Compiled-in anchor first; runtime file only as a dev override
    // when it actually parses non-empty. Never silently empty in prod:
    // `compute_proposal` blocks every proposal on an empty gold set.
    let rows = load_gold_rows(&gold_path("search148.json")).unwrap_or_default();
    if !rows.is_empty() { return rows; }
    gold_anchor_rows_compiled()
}

pub fn heldout_metrics(p: &Params) -> Option<GoldMetrics> {
    let rows = load_gold_rows(&gold_path("heldout50.json")).ok()
        .filter(|r| !r.is_empty())
        .unwrap_or_else(heldout_rows_compiled);
    if rows.is_empty() { return None; }
    Some(gold_metrics(p, &rows))
}

// ---------------------------------------------------------------- outcome

pub struct RouterOutcome {
    pub current: Params,
    pub outcome: ProposalOutcome,
    pub labelled: usize,
    pub effective_n: f64,
}

/// True when an episode belongs to `router`: exact router_key match,
/// with blank/legacy rows counted as the default (`auto`) router.
pub fn episode_matches_router(e: &Episode, router: &str) -> bool {
    let key = if router.is_empty() { "auto" } else { router };
    if key == "auto" {
        e.router_key.is_empty() || e.router_key == "auto"
    } else {
        e.router_key == key
    }
}

pub fn outcome_for_router(state: &crate::AppState, router: &str, now_ms: i64) -> Result<RouterOutcome, String> {
    let doc = state.config_value();
    let current = params_from_doc(&doc, router)?;
    let store = state.auth_service().map(|s| s.store().clone())
        .or_else(|| state.proxy_runtime().store.clone());
    let episodes: Vec<Episode> = store.as_ref()
        .and_then(|s| load_episodes(s).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|e| episode_matches_router(e, router))
        .collect();
    let gold = gold_anchor_rows();
    let inp = CalibrationInput { current: current.clone(), episodes, gold, caps: Caps::default(), now_ms };
    let mut outcome = compute_proposal(&inp);
    // heldout50 is report-only: evidence, never fitted or gated on.
    if let Some(h) = heldout_metrics(&current) {
        if let Value::Object(m) = &mut outcome.evidence {
            m.insert("heldout50_before_report_only".into(), json!({
                "exact": h.exact, "total": h.total,
                "complex_recall": h.complex_recall, "simple_recall": h.simple_recall,
            }));
        }
    }
    let labelled = outcome.evidence.get("labelled").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let effective_n = outcome.evidence.get("effective_n").and_then(|v| v.as_f64()).unwrap_or(0.0);
    Ok(RouterOutcome { current, outcome, labelled, effective_n })
}

pub fn evidence_counts(outcome: &ProposalOutcome) -> BTreeMap<String, Value> {
    let mut m = BTreeMap::new();
    for k in ["labelled", "effective_n", "server_share", "decisive_share", "provisional_min"] {
        if let Some(v) = outcome.evidence.get(k) { m.insert(k.to_string(), v.clone()); }
    }
    m
}
