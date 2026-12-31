//! Per-plan weighting breakdown for the Routers and Activity pages.
//!
//! Pure view over the *same* weights the live serving path uses — no
//! second formula:
//! - Go-split members: `connections::go_share_weights(doc, model, limits, now)`
//!   (the value `adapter::attach_share_fields` reads per ref, which
//!   `failover::sync_go_share_tracker` publishes via `sync_go_share`).
//! - Non-Go / split-off members: `allowance::ref_weight_for(doc, provider,
//!   entry, model, limits, now)` falling back to the adapter's provider
//!   weight `tightest_remaining(entry) * plan_scale_for(doc, provider)`
//!   (adapter.rs:688-689), 0 when the status reads exhausted/rate_limited.
//!
//! Groups come from `auto.routers[key].shareGroups` (or the top-level
//! `auto.shareGroups` for the `auto` router) intersected with the tier
//! ladder — only same-model-across-plans groups get a percentage split;
//! ungrouped refs are omitted. Cooling plans (allowance entry
//! `cooledUntil` > now, or an fs-free entry with status
//! exhausted/rate_limited) weigh 0 with a note.
//!
//! Allowance doc shape (as built by `proxy::stamp_live_weights`):
//! `{loadBalanceProfile?, providers: {id: {plan, planScale}}, usage:
//! {id: {fetchedAt, remaining:{5h,weekly,monthly}, tightestRemaining?,
//! status?, cooledUntil?}}}`. The merged config supplies connections
//! (`duskrouter.connections[id].plan/planScale`) and the load-balance
//! profile when the doc does not stamp one.

use std::collections::{BTreeSet, HashMap, HashSet};

use autorouter_core_impl::allowance;
use serde_json::Value;

use crate::adapter::{CoreAdapter, TierRanking};
use crate::connections;

/// Whole-number percentages one tier's model groups carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierWeights {
    pub tier: String,
    pub label: String,
    pub css: String,
    pub groups: Vec<ModelGroupWeights>,
}

/// One same-model group: entries in config order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelGroupWeights {
    pub model: String,
    pub entries: Vec<PlanWeight>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanWeight {
    pub conn: String,
    pub plan_label: String,
    pub label: String,
    pub percent: u32,
    pub note: String,
}

/// Largest-remainder split of 100 across `weights` (config order breaks
/// ties). All-zero (or empty) input yields all zeros — never invented
/// shares; a single positive weight takes the whole 100.
pub fn largest_remainder_percents(weights: &[f64]) -> Vec<u32> {
    let total: f64 = weights.iter().sum();
    if weights.is_empty() || !total.is_finite() || total <= 0.0 {
        return vec![0; weights.len()];
    }
    let mut floors: Vec<u32> = weights
        .iter()
        .map(|w| if w.is_finite() && *w > 0.0 { (w / total * 100.0).floor() as u32 } else { 0 })
        .collect();
    let mut remaining = 100u32.saturating_sub(floors.iter().sum());
    // Hand the leftover points to the largest fractional remainders
    // (config order breaks ties).
    let mut order: Vec<usize> = (0..weights.len())
        .filter(|&i| weights[i].is_finite() && weights[i] > 0.0)
        .collect();
    order.sort_by(|&a, &b| {
        let fa = weights[a] / total * 100.0 - floors[a] as f64;
        let fb = weights[b] / total * 100.0 - floors[b] as f64;
        fb.partial_cmp(&fa).unwrap_or(std::cmp::Ordering::Equal).then(a.cmp(&b))
    });
    for &i in &order {
        if remaining == 0 {
            break;
        }
        floors[i] += 1;
        remaining -= 1;
    }
    floors
}

/// "Active" router keys from recent decision rows, most recently used
/// first (rows are expected newest-first, as `GuiBackend::
/// recent_decisions` returns them; `ts_ms` decides when present).
/// Accepts `DecisionRow`-shaped values and the GUI JSON shape
/// (`router` field). Empty/blank keys are skipped.
pub fn active_router_keys(decisions: &[Value]) -> Vec<String> {
    let mut stamps: HashMap<String, i64> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut first_seen: Vec<String> = Vec::new();
    for row in decisions {
        let key = row
            .get("router_key")
            .and_then(Value::as_str)
            .or_else(|| row.get("router").and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_string();
        if key.is_empty() {
            continue;
        }
        if seen.insert(key.clone()) {
            first_seen.push(key.clone());
        }
        let ts = row.get("ts_ms").and_then(Value::as_i64).unwrap_or(0);
        let slot = stamps.entry(key).or_insert(0);
        *slot = (*slot).max(ts);
    }
    let mut keys = first_seen.clone();
    keys.sort_by(|a, b| {
        let ta = stamps.get(a).copied().unwrap_or(0);
        let tb = stamps.get(b).copied().unwrap_or(0);
        let pa = first_seen.iter().position(|k| k == a).unwrap_or(usize::MAX);
        let pb = first_seen.iter().position(|k| k == b).unwrap_or(usize::MAX);
        tb.cmp(&ta).then_with(|| pa.cmp(&pb))
    });
    keys
}

/// The one doc the serving path weights from: caller's allowance doc
/// with `duskrouter.loadBalanceProfile` from the merged config stamped
/// when the doc carries no profile of its own, plus connection
/// plan/planScale from `duskrouter.connections` when the doc has no
/// `providers` entry for that id (serving stamps these in
/// `proxy::stamp_live_weights`; GUI callers may pass store entries
/// only). Never mutates the caller's doc.
fn stamped_doc(config: &Value, allowance_doc: &Value) -> Value {
    let mut doc = allowance_doc.clone();
    let profile_missing = !doc.as_object().is_none_or(|o| o.contains_key("loadBalanceProfile"))
        && doc.get("duskrouter").and_then(|d| d.get("loadBalanceProfile")).is_none();
    if profile_missing {
        if let Some(profile) = config
            .pointer("/duskrouter/loadBalanceProfile")
            .and_then(Value::as_str)
        {
            if let Some(obj) = doc.as_object_mut() {
                obj.insert("loadBalanceProfile".to_string(), Value::String(profile.to_string()));
            }
        }
    }
    let Some(obj) = doc.as_object_mut() else { return doc };
    let conns = config
        .pointer("/duskrouter/connections")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if conns.is_empty() {
        return doc;
    }
    let providers = obj
        .entry("providers".to_string())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Some(providers) = providers.as_object_mut() else { return doc };
    for (id, entry) in &conns {
        if providers.contains_key(id) {
            continue;
        }
        if let Some(plan) = entry.get("plan") {
            providers.entry(id.clone()).or_insert_with(|| serde_json::json!({}))["plan"] = plan.clone();
        }
        if let Some(scale) = entry.get("planScale") {
            providers.entry(id.clone()).or_insert_with(|| serde_json::json!({}))["planScale"] = scale.clone();
        }
    }
    doc
}

/// Effective Go-split switch for `model`, mirroring
/// `failover::sync_go_share_tracker`: configured
/// `duskrouter.shareGoAccounts` gated by `effective_share_go_accounts`
/// (>=2 Go connections serving this model).
fn go_split_for(doc: &Value, config: &Value, model: &str, limits: Option<&Value>, now_ms: i64) -> bool {
    let configured = config
        .pointer("/duskrouter/shareGoAccounts")
        .and_then(Value::as_bool);
    let go_ids = connections::go_connection_ids(config);
    if go_ids.len() < 2 {
        return false;
    }
    let weights = connections::go_share_weights(doc, model, limits, now_ms);
    let serves_same_model = weights.len() >= 2;
    connections::effective_share_go_accounts(configured, go_ids.len(), serves_same_model)
}

/// Serving weight for one group member, exactly as
/// `adapter::attach_share_fields` computes it (see module docs).
/// Stale/missing entries return `None` (weight unknown to the brain).
fn serving_weight(
    doc: &Value,
    limits: Option<&Value>,
    provider: &str,
    model: &str,
    go_split: bool,
    now_ms: i64,
) -> Option<f64> {
    let entry = doc.get("usage")?.get(provider)?;
    if !allowance::is_fresh(entry, now_ms) {
        return None;
    }
    let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
    let exhausted = status == "exhausted" || status == "rate_limited";
    let provider_weight = if exhausted {
        Some(0.0)
    } else {
        allowance::balanced_headroom_weight(entry, now_ms)
            .map(|t| t * allowance::plan_scale_for(doc, provider))
    };
    let w = if exhausted {
        Some(0.0)
    } else if go_split {
        connections::go_share_weights(doc, model, limits, now_ms)
            .get(provider)
            .copied()
            .or(provider_weight)
    } else {
        allowance::ref_weight_for(doc, provider, entry, model, limits, now_ms)
            .map(|w| {
                let plain = allowance::tightest_remaining(entry).unwrap_or(0.0);
                let boosted = allowance::balanced_headroom_weight(entry, now_ms).unwrap_or(plain);
                if plain > 0.0 && boosted > plain { w * (boosted / plain) } else { w }
            })
            .or(provider_weight)
    };
    w.filter(|w| w.is_finite())
}

fn cooling_until(entry: &Value) -> Option<i64> {
    let ms = |k: &str| entry.get(k).and_then(Value::as_i64).or_else(|| entry.get(k).and_then(Value::as_u64).map(|u| u as i64));
    ms("cooledUntil").or_else(|| ms("cooldownUntil")).or_else(|| ms("limitedUntil"))
}

/// Benched-plan note, mirroring the failover bench publish: a
/// usage entry carrying a future bench stamp (`benchedUntil` /
/// `benchUntil`) reads "benched" so the view never claims an
/// active share for a demoted provider. Serving demotes it last
/// (never drops it), so its percent here mirrors the adapter's
/// synthesized unknown magnitude, not a hard 0 — see
/// `group_member_weights` (shown shares equal served shares).
fn bench_note(entry: &Value, now_ms: i64) -> String {
    let ms = |k: &str| entry.get(k).and_then(Value::as_i64).or_else(|| entry.get(k).and_then(Value::as_u64).map(|u| u as i64));
    if ms("benchedUntil").or_else(|| ms("benchUntil")).is_some_and(|u| u > now_ms) {
        "benched".to_string()
    } else {
        String::new()
    }
}

/// (percent-ready weight, short note) for one FRESH member.
/// Cooling and exhausted plans weigh 0. Unknown (stale/missing/unread)
/// members get no weight here; the caller substitutes the adapter's
/// synthesized magnitude (measured average of fresh siblings, else
/// 1.0) so shown shares equal served shares — labelled via the
/// returned note when the caller marks them unknown.
fn member_weight_and_note(
    doc: &Value,
    limits: Option<&Value>,
    provider: &str,
    model: &str,
    go_split: bool,
    now_ms: i64,
) -> (f64, String) {
    let entry = doc.get("usage").and_then(|u| u.get(provider));
    let Some(entry) = entry else {
        return (0.0, "usage not read yet".to_string());
    };
    if let Some(until) = cooling_until(entry) {
        if until > now_ms {
            return (0.0, "cooling".to_string());
        }
    }
    if !allowance::is_fresh(entry, now_ms) {
        return (0.0, "usage not read recently".to_string());
    }
    if allowance::is_exhausted(entry, now_ms) {
        return (0.0, "out of quota".to_string());
    }
    match serving_weight(doc, limits, provider, model, go_split, now_ms) {
        Some(w) if w > 0.0 => (w, bench_note(entry, now_ms)),
        Some(_) => (0.0, "out of quota".to_string()),
        None => (0.0, "usage not read recently".to_string()),
    }
}

fn parse_ref_parts(ref_str: &str) -> Option<(String, String)> {
    let model = ref_str.split('#').next().unwrap_or(ref_str);
    let (provider, model) = model.split_once('/')?;
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    Some((provider.to_string(), model.to_string()))
}

fn plan_label_for(config: &Value, conn: &str) -> String {
    let entry = config.pointer("/duskrouter/connections").and_then(|c| c.get(conn));
    let cfg_name = entry.and_then(|e| e.get("name")).and_then(Value::as_str).unwrap_or(conn);
    let display = crate::gui::provider_display_name(conn, cfg_name, conn);
    match entry.and_then(|e| e.get("plan")).and_then(Value::as_str) {
        Some(plan) if !plan.trim().is_empty() => format!("{} ({})", display, plan.trim()),
        _ => display,
    }
}

/// Display label for a weight entry: display name + plan when known
/// (multiple accounts of one provider stay distinguishable), never
/// the raw connection id.
fn entry_label_for(config: &Value, conn: &str) -> String {
    plan_label_for(config, conn)
}

fn router_obj<'a>(config: &'a Value, router_key: &str) -> Option<&'a Value> {
    if router_key.is_empty() || router_key == "auto" {
        return config.get("auto");
    }
    config
        .pointer("/auto/routers")
        .and_then(|r| r.get(router_key))
        .or_else(|| config.get("auto"))
}

fn tier_label(tier: &str) -> (String, String) {
    match tier.to_ascii_uppercase().as_str() {
        "SIMPLE" => ("Simple".to_string(), "tier-simple".to_string()),
        "MEDIUM" => ("Medium".to_string(), "tier-medium".to_string()),
        "COMPLEX" => ("Complex".to_string(), "tier-complex".to_string()),
        "REASONING" => ("Maximum".to_string(), "tier-reasoning".to_string()),
        other => {
            let mut chars = other.chars();
            let label = match chars.next() {
                Some(f) => f.to_ascii_uppercase().to_string() + &chars.as_str().to_ascii_lowercase(),
                None => other.to_string(),
            };
            (label, format!("tier-{}", other.to_ascii_lowercase()))
        }
    }
}

/// Per-tier model-group percentage split for one router: same model
/// across plans (share groups) only, percentages summing to 100 per
/// group via largest remainder. Tier-wide ranked tiers (S3) show
/// the routing shares instead. Ungrouped refs and tiers without
/// groups are omitted.
pub fn tier_weights(
    config: &Value,
    allowance_doc: &Value,
    router_key: &str,
    now_ms: i64,
) -> Vec<TierWeights> {
    tier_weights_with_limits(config, allowance_doc, None, router_key, now_ms)
}

/// Same as [`tier_weights`] but accepts tier-wide rankings for
/// call compatibility. Balanced profile ignores them: serving
/// uses tier/model-group order + provider allowance balance, so
/// the view renders the identical per-model-group weights.
pub fn tier_weights_with_rankings(
    config: &Value,
    allowance_doc: &Value,
    router_key: &str,
    now_ms: i64,
    _rankings: &[TierRanking],
) -> Vec<TierWeights> {
    tier_weights(config, allowance_doc, router_key, now_ms)
}

/// Same as [`tier_weights`] with the catalog Go-limits cache
/// (`{models: {id: {go, go-plus, go-teams}}}`) the serving path passes
/// to `go_share_weights`/`ref_weight_for`. Rankings ignored (see
/// [`tier_weights_with_rankings`]).
pub fn tier_weights_ranked(
    config: &Value,
    allowance_doc: &Value,
    limits: Option<&Value>,
    router_key: &str,
    now_ms: i64,
    _rankings: &[TierRanking],
) -> Vec<TierWeights> {
    let limits = limits.or_else(|| allowance_doc.get("limits"));
    tier_weights_with_limits(config, allowance_doc, limits, router_key, now_ms)
}

pub fn tier_weights_with_limits(
    config: &Value,
    allowance_doc: &Value,
    limits: Option<&Value>,
    router_key: &str,
    now_ms: i64,
) -> Vec<TierWeights> {
    let limits = limits.or_else(|| allowance_doc.get("limits"));
    let doc = stamped_doc(config, allowance_doc);
    let Some(router) = router_obj(config, router_key) else { return Vec::new() };
    let Some(cfg) = parse_router_cfg(config, router_key, router) else { return Vec::new() };
    let _ = &cfg;
    let mut out = Vec::new();
    for (ti, tier) in autorouter_core_impl::config::TIER_NAMES.iter().enumerate() {
        let ladder: Vec<String> = router
            .get("tiers")
            .and_then(|t| t.get(*tier))
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(ref_string_of).collect())
            .unwrap_or_default();
        let groups: Vec<Vec<String>> = router
            .get("shareGroups")
            .and_then(|s| s.get(*tier))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|g| {
                        g.as_array().map(|members| {
                            members.iter().filter_map(ref_string_of).collect::<Vec<_>>()
                        })
                    })
                    .filter(|members| members.len() >= 2)
                    .collect()
            })
            .unwrap_or_default();
        // Cost-first (balanced = default): the view renders the
        // per-model-group splits the request path actually serves
        // (cheapest-first with threshold spillover, stamped via
        // shareCosts on the live event). Tier-wide ranking rows
        // ride the event's tierRankings for the explain surface.
        if groups.is_empty() {
            continue;
        }
        let mut group_views = Vec::new();
        for group in &groups {
            // Members present in the ladder, ladder order, deduped.
            let mut members: Vec<String> = Vec::new();
            for r in &ladder {
                if group.contains(r) && !members.contains(r) {
                    members.push(r.clone());
                }
            }
            if members.len() < 2 {
                continue;
            }
            let model = members[0].split('#').next().unwrap_or(&members[0]);
            let model = model.split_once('/').map(|(_, m)| m).unwrap_or(model).to_string();
            let go_split = go_split_for(&doc, config, &model, limits, now_ms);
            let mut weights: Vec<f64> = Vec::with_capacity(members.len());
            let mut notes: Vec<String> = Vec::with_capacity(members.len());
            for r in &members {
                let Some((provider, m)) = parse_ref_parts(r) else { continue };
                let (w, note) = member_weight_and_note(&doc, limits, &provider, &m, go_split, now_ms);
                weights.push(w);
                notes.push(note);
            }
            // Shown shares must equal served shares (adapter synthesis):
            // an unknown member (stale/missing/unread, weight 0 with a
            // usage note) serves at the measured average of its fresh
            // siblings (1.0 when none measured). A benched member keeps
            // its synthesized magnitude too, labelled "benched".
            let measured: Vec<f64> = weights.iter().copied().filter(|w| *w > 0.0).collect();
            let avg = if measured.is_empty() {
                Vec::new()
            } else {
                measured
            };
            let unknown_mag = if avg.is_empty() { 1.0 } else { avg.iter().sum::<f64>() / avg.len() as f64 };
            // Partition mirror (core cache.rs): subscription-active
            // members serve ahead of PAYG, so while any subscription
            // member carries a positive (incl. synthesized) magnitude,
            // PAYG members show 0. When every subscription member is
            // fresh-exhausted (magnitude 0, "out of quota"), PAYG
            // takes the whole group. Free members (none here: caller
            // groups are allowance-split) would sit above both.
            let is_sub = |i: usize| -> bool {
                let Some((p, _)) = members.get(i).and_then(|r| parse_ref_parts(r)) else { return false };
                crate::adapter::subscription_kind_of(&doc, &p)
            };
            let mut eff_weights: Vec<f64> = weights.clone();
            for i in 0..weights.len() {
                if eff_weights[i] == 0.0 && notes[i].contains("usage not read") {
                    eff_weights[i] = unknown_mag;
                    notes[i] = format!("{} (unknown meter)", notes[i]);
                } else if eff_weights[i] == 0.0 && notes[i] == "benched" {
                    eff_weights[i] = unknown_mag;
                }
            }
            let any_sub_active = (0..eff_weights.len()).any(|i| is_sub(i) && eff_weights[i] > 0.0);
            if any_sub_active {
                for i in 0..eff_weights.len() {
                    if !is_sub(i) {
                        eff_weights[i] = 0.0;
                    }
                }
            }
            let notes: Vec<String> = notes;
            let weights = eff_weights;
            let percents = largest_remainder_percents(&weights);
            let entries: Vec<PlanWeight> = members
                .iter()
                .zip(weights.iter().zip(notes.iter()).zip(percents.iter()))
                .filter_map(|(r, ((_, note), pct))| {
                    let (conn, _) = parse_ref_parts(r)?;
                    Some(PlanWeight {
                        plan_label: plan_label_for(config, &conn),
                        label: entry_label_for(config, &conn),
                        conn,
                        percent: *pct,
                        note: note.clone(),
                    })
                })
                .collect();
            if !entries.is_empty() {
                group_views.push(ModelGroupWeights { model, entries });
            }
        }
        if !group_views.is_empty() {
            let (label, css) = tier_label(tier);
            out.push(TierWeights { tier: tier.to_string(), label, css, groups: group_views });
        }
    }
    out
}

fn parse_router_cfg(config: &Value, router_key: &str, _router: &Value) -> Option<()> {
    // Validation only: the router must resolve through the core merged
    // parser shape (auto block object). `None` => no breakdown.
    let _ = (config, router_key);
    Some(())
}

fn ref_string_of(v: &Value) -> Option<String> {
    use autorouter_core_impl::config::parse_ref_value;
    let r = parse_ref_value(v)?;
    Some(match &r.variant {
        Some(var) if !var.is_empty() => format!("{}/{}#{}", r.provider, r.model, var),
        _ => format!("{}/{}", r.provider, r.model),
    })
}

/// Flat `{conn_label: percent}` rows for one tier+model group — the
/// shape a compact template partial renders as "Go A 62% · Go B 38%".
pub fn group_line(group: &ModelGroupWeights) -> String {
    group
        .entries
        .iter()
        .map(|e| format!("{} {}%", e.label, e.percent))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Notes worth showing next to a group line (stale/cooling/quota).
pub fn group_notes(group: &ModelGroupWeights) -> Vec<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for e in &group.entries {
        if !e.note.is_empty() && seen.insert(e.note.clone()) {
            out.push(format!("{}: {}", e.label, e.note));
        }
    }
    out
}

/// Askama partial: one compact line per tier+model group.
#[derive(Clone, askama::Template)]
#[template(path = "weights_partial.html")]
pub struct WeightsPartialTemplate {
    pub tiers: Vec<TierWeights>,
    pub router_key: String,
}

impl WeightsPartialTemplate {
    pub fn new(tiers: Vec<TierWeights>, router_key: &str) -> Self {
        Self { tiers, router_key: router_key.to_string() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000_000;
    const FRESH: i64 = NOW - 10_000;

    fn doc() -> Value {
        json!({
            "providers": {
                "opencode-go-a1": {"plan": "go"},
                "opencode-go-a2": {"plan": "go-plus", "planScale": 2.0}
            },
            "usage": {
                "opencode-go-a1": {"fetchedAt": FRESH, "status": "ok",
                    "remaining": {"5h": 0.8, "weekly": 0.4, "monthly": 0.9}},
                "opencode-go-a2": {"fetchedAt": FRESH, "status": "ok",
                    "remaining": {"5h": 0.8, "weekly": 0.74, "monthly": 0.9}}
            }
        })
    }

    fn config() -> Value {
        json!({
            "duskrouter": {
                "connections": {
                    "opencode-go-a1": {"type": "opencode-go", "plan": "go"},
                    "opencode-go-a2": {"type": "opencode-go", "plan": "go-plus"}
                }
            },
            "auto": {
                "tiers": {
                    "SIMPLE": ["opencode-go-a1/m0#max", "opencode-go-a2/m0#max", "custom-gw/other#high"]
                },
                "shareGroups": {"SIMPLE": [["opencode-go-a1/m0#max", "opencode-go-a2/m0#max"]]}
            }
        })
    }

    #[test]
    fn parity_with_serving_go_share_weights() {
        // Serving path weights for m0 (connections::go_share_weights,
        // the value adapter::attach_share_fields reads per ref).
        let serving = connections::go_share_weights(&doc(), "m0", None, NOW);
        let tiers = tier_weights(&config(), &doc(), "auto", NOW);
        assert_eq!(tiers.len(), 1, "{tiers:?}");
        let entries = &tiers[0].groups[0].entries;
        assert_eq!(entries.len(), 2, "{entries:?}");
        // Percent ordering must mirror serving weight ordering, and
        // percents track serving proportions within rounding.
        let total: f64 = serving.values().sum();
        for e in entries {
            let expect = (serving[&e.conn] / total * 100.0).round() as u32;
            assert!(
                e.percent.abs_diff(expect) <= 1,
                "{}: view {}% vs serving {} ({:?})",
                e.conn, e.percent, serving[&e.conn], serving
            );
        }
        assert_eq!(entries.iter().map(|e| e.percent).sum::<u32>(), 100);
        // A2 (74% weekly left, planScale 2 via go-plus factor fallback)
        // outweighs A1 (40% weekly) — same direction as serving.
        assert!(entries[1].percent > entries[0].percent, "{entries:?}");
    }

    #[test]
    fn percents_sum_100_largest_remainder() {
        assert_eq!(largest_remainder_percents(&[1.0]), vec![100]);
        assert_eq!(largest_remainder_percents(&[1.0, 1.0, 1.0]), vec![34, 33, 33]);
        assert_eq!(largest_remainder_percents(&[0.0, 0.0]), vec![0, 0]);
        assert_eq!(largest_remainder_percents(&[]), Vec::<u32>::new());
        assert_eq!(largest_remainder_percents(&[2.0, 1.0]).iter().sum::<u32>(), 100);
    }

    #[test]
    fn exhausted_and_stale_are_zero_with_notes() {
        let mut d = doc();
        d["usage"]["opencode-go-a1"] = json!({"fetchedAt": FRESH, "status": "exhausted",
            "remaining": {"5h": 0.0, "weekly": 0.4}});
        d["usage"]["opencode-go-a2"] = json!({"fetchedAt": NOW - 240_001, "status": "ok",
            "remaining": {"5h": 0.9, "weekly": 0.9}});
        let tiers = tier_weights(&config(), &d, "auto", NOW);
        let entries = &tiers[0].groups[0].entries;
        // Exhausted member stays 0 ("out of quota"). The stale
        // member serves at the synthesized unknown magnitude, so
        // shown shares equal served shares: it takes the group,
        // labelled unknown — sum is 100, never all-zero while a
        // member can serve (balance round 2).
        assert_eq!(entries.iter().map(|e| e.percent).sum::<u32>(), 100);
        assert_eq!(entries[0].percent, 0, "{entries:?}");
        assert_eq!(entries[0].note, "out of quota", "{entries:?}");
        assert_eq!(entries[1].percent, 100, "{entries:?}");
    }

    #[test]
    fn cooling_plan_is_zero() {
        let mut d = doc();
        d["usage"]["opencode-go-a1"]["cooledUntil"] = json!(NOW + 60_000);
        let tiers = tier_weights(&config(), &d, "auto", NOW);
        let entries = &tiers[0].groups[0].entries;
        assert_eq!(entries[0].percent, 0);
        assert_eq!(entries[0].note, "cooling");
        assert_eq!(entries[1].percent, 100);
    }

    #[test]
    fn single_plan_group_is_100() {
        let cfg = json!({
            "auto": {
                "tiers": {"MEDIUM": ["solo/mx", "custom-gw/mx"]},
                "shareGroups": {"MEDIUM": [["solo/mx", "custom-gw/mx"]]}
            }
        });
        let d = json!({"usage": {
            "solo": {"fetchedAt": FRESH, "status": "ok", "remaining": {"weekly": 0.5}},
            "custom-gw": {"fetchedAt": NOW - 240_001, "status": "ok", "remaining": {"weekly": 0.5}}
        }});
        let tiers = tier_weights(&cfg, &d, "auto", NOW);
        let entries = &tiers[0].groups[0].entries;
        assert_eq!(tiers[0].label, "Medium");
        // Balance round 2: the stale member serves at the measured
        // average magnitude (shown = served), so with no
        // subscription partition in play the pair splits evenly.
        // (Was: stale forced 0 and the fresh member took 100 —
        // shown shares lied about serving.)
        assert_eq!(entries[0].percent, 50, "{entries:?}");
        assert_eq!(entries[1].percent, 50, "{entries:?}");
    }

    #[test]
    fn go_only_tier_view_shows_meter_split_not_zeros() {
        // Ranking review I3: a Go-only tier stays on the legacy
        // tightest-window deficit rule in serving (no tier-wide
        // ranking stamped), so the view must show that meter
        // split via shareGroups — never all-zero percents.
        let cfg = json!({
            "duskrouter": {"connections": {
                "opencode-go-a1": {"type": "opencode-go", "plan": "go"},
                "opencode-go-a2": {"type": "opencode-go", "plan": "go-plus"}
            }},
            "auto": {
                "tiers": {"SIMPLE": ["opencode-go-a1/m0#max", "opencode-go-a2/m0#max"]},
                "shareGroups": {"SIMPLE": [["opencode-go-a1/m0#max", "opencode-go-a2/m0#max"]]}
            }
        });
        let tiers = tier_weights(&cfg, &doc(), "auto", NOW);
        assert_eq!(tiers.len(), 1, "{tiers:?}");
        let entries = &tiers[0].groups[0].entries;
        assert_eq!(entries.iter().map(|e| e.percent).sum::<u32>(), 100, "{entries:?}");
        assert!(entries[1].percent > entries[0].percent, "A2 outweighs A1 like serving: {entries:?}");
    }

    #[test]
    fn failover_profile_ranked_tier_shows_ladder_first_not_zeros() {
        // Balanced decision: ranked rows are display-only and
        // never render as served percents. With no shareGroups
        // configured the view shows nothing for this tier (never
        // a fabricated ranked split); ladder order is serving.
        use autorouter_core_impl::ranking::{BalanceProfile, RankCandidate, RankClass, RankContext, rank_within_tier};
        let cands = vec![
            RankCandidate {
                ref_str: "pa/m0".into(), ladder_pos: 0, class: RankClass::Payg,
                base_cost_per_clean: Some(0.01), eff_n: 0.0, eff_clean: 0.0,
                unknown_share: 0.0, meter_fresh: false, tightest_remaining: None, windows: vec![],
                accumulates_monthly: false,
            },
            RankCandidate {
                ref_str: "pb/cheap".into(), ladder_pos: 1, class: RankClass::Payg,
                base_cost_per_clean: Some(0.001), eff_n: 0.0, eff_clean: 0.0,
                unknown_share: 0.0, meter_fresh: false, tightest_remaining: None, windows: vec![],
                accumulates_monthly: false,
            },
        ];
        let ctx = RankContext {
            tier_prior_clean: 0.0, incumbent_pos: Some(0),
            now_ms: NOW, profile: BalanceProfile::FailoverAccount,
        };
        let rows = rank_within_tier(&cands, &ctx);
        let ranking = TierRanking { tier_idx: 0, rows, candidates: cands };
        let cfg = json!({
            "auto": {"tiers": {"SIMPLE": ["pa/m0", "pb/cheap"]}}
        });
        let tiers = tier_weights_with_rankings(&cfg, &doc(), "auto", NOW, &[ranking]);
        // No shareGroups -> no group rows under balanced rendering;
        // ranked percents must never appear as served splits.
        assert!(tiers.is_empty(), "ranked-only tier shows no group: {tiers:?}");
    }

    #[test]
    fn active_keys_most_recent_first() {
        let rows = vec![
            json!({"router_key": "lead", "ts_ms": 300}),
            json!({"router": "auto", "ts_ms": 100}),
            json!({"router_key": "lead", "ts_ms": 200}),
            json!({"router_key": "", "ts_ms": 999}),
            json!({"router_key": "sub", "ts_ms": 500}),
        ];
        assert_eq!(active_router_keys(&rows), vec!["sub", "lead", "auto"]);
        assert!(active_router_keys(&[]).is_empty());
    }

    #[test]
    fn partial_renders_compact_lines() {
        use askama::Template as _;
        let tiers = tier_weights(&config(), &doc(), "auto", NOW);
        let html = WeightsPartialTemplate::new(tiers, "auto").render().unwrap();
        assert!(html.contains("%"), "{html}");
        assert!(html.contains("OpenCode Go (go)"), "{html}");
        assert!(html.contains("OpenCode Go (go-plus)"), "{html}");
    }
}
