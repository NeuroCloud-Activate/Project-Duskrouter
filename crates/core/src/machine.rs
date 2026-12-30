use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{
    parse_config_value, parse_ref_value, slugify_router_id, tier_index, ttl_for, Config, Mode,
    RouterCfg, Rule, DEFAULT_ROUTER_KEY,
};
use crate::cache::{canon_ref, norm_ref_str};
use crate::decide::{decide as core_decide, Input, Mechanical, TierProbs};
use crate::struggle::struggle_escalates;
use crate::{canon_variant, canon_variant_owned, ModelRef, Pin};

pub const AUTO_PROVIDER: &str = "autorouter";
pub const AUTO_MODEL: &str = "Auto";

fn is_auto_ref(m: &ModelRef) -> bool {
    m.provider == AUTO_PROVIDER && m.model == AUTO_MODEL
}

/// Any autorouter picker ref (the default "Auto" or a named router's
/// slug id): a session sitting on one is Auto-armed under that router.
fn is_router_ref(m: &ModelRef) -> bool {
    m.provider == AUTO_PROVIDER
}

fn default_router_label() -> String {
    DEFAULT_ROUTER_KEY.to_string()
}

fn same_ref(a: &ModelRef, b: &ModelRef) -> bool {
    a.provider == b.provider
        && a.model == b.model
        && canon_variant(&a.variant) == canon_variant(&b.variant)
}

/// A decision row for the `record` action (decisions log / health).
/// Costs use the snake_case names the log consumers pair up.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Row {
    #[serde(rename = "tMs")]
    pub t_ms: u64,
    #[serde(rename = "sessionID", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(rename = "messageID", skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub via: String,
    #[serde(default = "default_router_label")]
    pub router: String,
    pub tier: Option<String>,
    pub cause: String,
    pub model: ModelRef,
    pub cache_action: String,
    pub est_cost: f64,
    pub baseline_cost: f64,
    pub jev: String,
    pub mechanical: Mechanical,
    pub shadow: bool,
}

/// A switch awaiting confirmation via a `model_selected` event. Nothing is
/// committed (pin, switchedAt, bumps, record) until that confirmation, so
/// failed switches are never recorded and never move the pin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PendingSwitch {
    /// "route" | "escalate" | "recover"
    pub kind: String,
    #[serde(rename = "ref")]
    pub ref_: ModelRef,
    pub tier: Option<String>,
    pub row: Option<Row>,
}

/// Fully serializable per-session routing state. Lives in
/// `session.metadata.autorouter`; survives restart unchanged.
/// `on_auto` means Auto routing is armed for the session (the session may
/// be sitting on the picked real model; there is no restore-to-Auto).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct State {
    pub on_auto: bool,
    pub pending_ref: Option<ModelRef>,
    pub last_ref: Option<ModelRef>,
    pub tier: Option<String>,
    pub switched_at: Option<u64>,
    /// Last prompt/tool/settled use of the current model (epoch ms);
    /// absent in states persisted before affinity tracking.
    pub last_used_at: Option<u64>,
    pub bumps: u32,
    pub mechanical: Mechanical,
    pub call_counts: BTreeMap<String, u32>,
    /// Graded failure repeats: `tool\n<error-kind>` -> count, so varied
    /// args retrying the same tool with the same coarse error kind count
    /// toward struggle beside exact-sig repeats. Legacy states: empty.
    #[serde(default)]
    pub graded_counts: BTreeMap<String, u32>,
    pub edit_fails: u32,
    pub last_noul: f64,
    /// Previous turn's close: Some(true) clean/ok, Some(false)
    /// not-clean, None never settled. Gates the bumps reset: a new
    /// prompt after a not-clean close must not reset bumps; only a
    /// clean/ok settle (or this flag on settle) resets them. Time-based
    /// de-escalation (TTL) untouched.
    #[serde(default)]
    pub last_turn_clean: Option<bool>,
    /// ref key (canonical JSON, cost-free) -> cool-down until epoch ms.
    pub cooldowns: BTreeMap<String, u64>,
    pub gen: u64,
    pub pending_switch: Option<PendingSwitch>,
    pub last_context_tokens: u32,
    /// Router key this session is armed under ("auto" = the default
    /// router); absent in states persisted before named routers.
    pub router: Option<String>,
    /// §5.9: trial-pending ref for the current turn (server-side transient,
    /// serde-skipped so a persisted legacy clone never replays a trial pin).
    #[serde(skip)]
    pub pending_trial_ref: Option<ModelRef>,
}

impl Default for State {
    fn default() -> Self {
        State {
            on_auto: true,
            pending_ref: None,
            last_ref: None,
            tier: None,
            switched_at: None,
            last_used_at: None,
            bumps: 0,
            mechanical: Mechanical::default(),
            call_counts: BTreeMap::new(),
            graded_counts: BTreeMap::new(),
            edit_fails: 0,
            last_noul: 0.0,
            last_turn_clean: None,
            cooldowns: BTreeMap::new(),
            gen: 0,
            pending_switch: None,
            last_context_tokens: 0,
            router: None,
            pending_trial_ref: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Action {
    #[serde(rename = "type")]
    pub type_: String,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_: Option<ModelRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<Row>,
}

impl Action {
    fn switch(r: ModelRef) -> Action {
        Action {
            type_: "switch".to_string(),
            ref_: Some(r),
            row: None,
        }
    }
    fn record(row: Row) -> Action {
        Action {
            type_: "record".to_string(),
            ref_: None,
            row: Some(row),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StepOutput {
    pub state: State,
    pub actions: Vec<Action>,
}

// ---------- small Value helpers (lenient, JS-style) ----------

fn ev<'a>(e: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let obj = e.as_object()?;
    keys.iter().filter_map(|k| obj.get(*k)).next()
}

fn ev_str<'a>(e: &'a Value, keys: &[&str]) -> Option<&'a str> {
    ev(e, keys).and_then(|v| v.as_str())
}

fn ev_u64(e: &Value, keys: &[&str]) -> Option<u64> {
    ev(e, keys).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
    })
}

fn ev_ref(e: &Value, keys: &[&str]) -> Option<ModelRef> {
    ev(e, keys).and_then(parse_ref_value)
}

fn session_id(e: &Value) -> Option<String> {
    ev_str(e, &["sessionID", "sessionId", "session_id"]).map(str::to_string)
}

fn message_id(e: &Value) -> Option<String> {
    ev_str(e, &["messageID", "messageId", "message_id"]).map(str::to_string)
}

fn finite_or(v: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

// ---------- tiers / refs ----------

fn tier_of_model(cfg: &RouterCfg, m: &ModelRef) -> Option<usize> {
    // Canonical (missing variant == "default") so session-reported refs
    // match tier members regardless of which form they arrived in.
    cfg.tiers
        .iter()
        .position(|ladder| ladder.iter().any(|member| same_ref(member, m)))
}

fn tier_name_of(cfg: &RouterCfg, m: &ModelRef) -> Option<String> {
    tier_of_model(cfg, m).map(|i| crate::config::tier_name(i).to_string())
}

fn state_tier_idx(cfg: &RouterCfg, state: &State) -> Option<usize> {
    state
        .tier
        .as_deref()
        .and_then(tier_index)
        .or_else(|| state.last_ref.as_ref().and_then(|m| tier_of_model(cfg, m)))
}

fn one_hot(idx: usize) -> TierProbs {
    let mut p = [None, None, None, None];
    p[idx.min(3)] = Some(1.0);
    TierProbs {
        simple: p[0],
        medium: p[1],
        complex: p[2],
        reasoning: p[3],
    }
}

fn ref_key(m: &ModelRef) -> String {
    // Canonical, cost-free key so a cost-less event ref matches a priced
    // tier member for the same provider/model/variant.
    let mut v = json!({"provider": m.provider, "model": m.model});
    if let Some(var) = canon_variant(&m.variant) {
        v["variant"] = json!(var);
    }
    v.to_string()
}

fn prune_cooldowns(state: &mut State, now: u64) {
    if now > 0 {
        state.cooldowns.retain(|_, until| *until > now);
    }
}

fn active_unavailable(state: &State, now: u64) -> Vec<ModelRef> {
    state
        .cooldowns
        .iter()
        .filter(|(_, until)| now == 0 || **until > now)
        .filter_map(|(k, _)| serde_json::from_str::<Value>(k).ok())
        .filter_map(|v| parse_ref_value(&v))
        .collect()
}

fn is_sentinel(m: &ModelRef) -> bool {
    m.provider.is_empty() && m.model.is_empty()
}

// ---------- heuristic tier (fallback.mjs heuristicTier, moved to Rust) ----------

fn tokens(lower: &str) -> Vec<&str> {
    lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
        .collect()
}

fn has_word(toks: &[&str], word: &str) -> bool {
    toks.iter().any(|t| *t == word)
}

fn has_phrase(toks: &[&str], phrase: &[&str]) -> bool {
    !phrase.is_empty()
        && toks.len() >= phrase.len()
        && toks.windows(phrase.len()).any(|w| w == phrase)
}

fn heuristic_tier_idx(text: &str) -> usize {
    let lower = text.to_ascii_lowercase();
    let toks = tokens(&lower);
    let escalate_phrase = has_phrase(&toks, &["escalate", "to", "reasoning"])
        || has_phrase(&toks, &["escalate", "reasoning"])
        || has_word(&toks, "escalate_reasoning");
    let reasoning_word = [
        "prove", "theorem", "derive", "invariant", "complexity", "algorithm", "proof",
        "optimise", "optimize", "consensus",
    ]
    .iter()
    .any(|w| has_word(&toks, w))
        || has_phrase(&toks, &["race", "condition"]);
    if escalate_phrase || reasoning_word {
        return 3;
    }
    let code_word = [
        "implement", "refactor", "debug", "fix", "bug", "test", "function", "class",
        "endpoint", "migration", "compile", "typecheck",
    ]
    .iter()
    .any(|w| has_word(&toks, w))
        || has_phrase(&toks, &["stack", "trace"]);
    if code_word {
        return 2;
    }
    let simple_word = ["summarise", "summarize", "translate", "reformat", "list"]
        .iter()
        .any(|w| has_word(&toks, w))
        || has_phrase(&toks, &["what", "is"])
        || has_phrase(&toks, &["who", "is"])
        || has_phrase(&toks, &["when", "did"]);
    if simple_word {
        return 0;
    }
    1 // MEDIUM
}

// ---------- JEV ----------

fn tier_prob(obj: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    obj.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .and_then(|(_, v)| v.as_f64())
        .filter(|x| x.is_finite())
        .map(|x| x.clamp(0.0, 1.0))
}

fn parse_jev(v: &Value) -> Option<(TierProbs, f64, Option<usize>, bool)> {
    let obj = v.as_object()?;
    let probs_obj = ev(v, &["tierProbs", "tier_probs", "probs"])
        .and_then(|p| p.as_object())
        .unwrap_or(obj);
    let probs = TierProbs {
        simple: tier_prob(probs_obj, "simple"),
        medium: tier_prob(probs_obj, "medium"),
        complex: tier_prob(probs_obj, "complex"),
        reasoning: tier_prob(probs_obj, "reasoning"),
    };
    let noul = ev(v, &["struggleNoul", "struggle_noul", "noul"])
        .and_then(|x| x.as_f64())
        .filter(|x| x.is_finite())
        .map(|x| x.clamp(0.0, 1.0))
        .unwrap_or(0.0);
    let choice = ev_str(v, &["tierChoice", "tier_choice", "choice"])
        .and_then(tier_index);
    // Absent flag = server probabilities (direct addon calls); only an
    // explicit false marks locally synthesized one-hot probabilities.
    let from_server = ev(v, &["tierProbsFromServer", "tier_probs_from_server"])
        .and_then(|x| x.as_bool())
        .unwrap_or(true);
    Some((probs, noul, choice, from_server))
}

/// Map a server JEV verdict to a tier index under the router's rule.
/// Choice: the server choice verbatim (argmax when no choice arrived),
/// demoting COMPLEX to MEDIUM only when max(P(COMPLEX), P(REASONING))
/// is below complex_floor on SERVER probabilities — fail-open when
/// P(COMPLEX) is missing, and one-hot synthesized probabilities never
/// engage the floor. Cumulative: lowest tier whose cumulative
/// probability reaches cum_threshold. Argmax: probability argmax.
pub fn rule_tier(
    cfg: &RouterCfg,
    probs: &TierProbs,
    choice: Option<usize>,
    from_server: bool,
) -> Option<usize> {
    match cfg.rule {
        Rule::Choice => {
            let base = choice.or_else(|| probs.argmax())?;
            if base == 2 && from_server {
                if let Some(pc) = probs.complex {
                    let pr = probs.reasoning.unwrap_or(0.0);
                    if pc.max(pr) < cfg.complex_floor {
                        return Some(1);
                    }
                }
            }
            Some(base)
        }
        Rule::Cumulative => {
            let values = [probs.simple, probs.medium, probs.complex, probs.reasoning];
            if values.iter().all(|v| v.is_none()) {
                return choice;
            }
            let mut cum = 0.0;
            for (i, v) in values.iter().enumerate() {
                cum += v.unwrap_or(0.0);
                if cum >= cfg.cum_threshold {
                    return Some(i);
                }
            }
            probs.argmax().or(choice)
        }
        Rule::Argmax => probs.argmax().or(choice),
    }
}

// ---------- decide plumbing ----------

fn pin_of(m: &ModelRef) -> Pin {
    Pin {
        provider: m.provider.clone(),
        model: m.model.clone(),
        variant: canon_variant_owned(m.variant.clone()),
    }
}

/// Warm-chat affinity window (spec §9.1): a quiet chat keeps its account.
/// Separate from the per-provider cache TTL; not conflated with ttl_cold.
const AFFINITY_WARM_MS: u64 = 3_600_000;

fn ev_share_groups(e: &Value) -> Vec<Vec<Vec<String>>> {
    ev(e, &["shareTierGroups"])
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

/// Server-stamped within-tier ranking rows (`tierRankings` array
/// on the event, B1b). Malformed rows are skipped; decide filters
/// to the resolved tier.
fn ev_tier_ranked(e: &Value) -> Vec<crate::decide::TierRankedRow> {
    let Some(rows) = ev(e, &["tierRankings"]).and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let ref_str = row.get("ref")?.as_str()?.to_string();
            let tier_idx = row
                .get("tier")
                .and_then(|v| v.as_str())
                .and_then(crate::config::tier_index)
                .or_else(|| row.get("tierIdx").and_then(|v| v.as_u64()).map(|n| n as usize))
                .unwrap_or(usize::MAX);
            Some(crate::decide::TierRankedRow {
                tier_idx,
                ref_str,
                ladder_pos: row.get("ladderPos").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                class: row
                    .get("class")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                ecpc: row.get("ecpc").and_then(|v| v.as_f64()),
                gate_pass: row.get("gatePass").and_then(|v| v.as_bool()).unwrap_or(true),
                demoted: row.get("demoted").and_then(|v| v.as_bool()).unwrap_or(false),
                banned: row.get("banned").and_then(|v| v.as_bool()).unwrap_or(false),
            })
        })
        .collect()
}

fn ev_f64_map(e: &Value, key: &str) -> HashMap<String, f64> {
    ev(e, &[key])
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

fn ev_share_free_refs(e: &Value) -> Vec<String> {
    ev(e, &["shareFreeRefs"])
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn build_input(
    cfg: &RouterCfg,
    probs: Option<TierProbs>,
    noul: f64,
    mechanical: Mechanical,
    pin: Option<ModelRef>,
    prompt: &str,
    ctx: u32,
    ttl_cold: bool,
    unavailable: &[ModelRef],
    e: &Value,
    last_used_at: Option<u64>,
    pin_last_use_cold: Option<bool>,
    now: u64,
) -> Input {
    let share_tier_groups = ev_share_groups(e);
    // Shadow (spec §11): ignore the allowance snapshot; every provider in
    // the share groups previews at equal weight 1.0 (nothing consumed).
    // Used-up eligibility is decide()'s job now (spec §8 step 1).
    let share_weights = if cfg.mode == Mode::Shadow {
        let mut m: HashMap<String, f64> = HashMap::new();
        for r in share_tier_groups.iter().flatten().flatten() {
            if let Some((provider, _)) = r.split_once('/') {
                m.insert(provider.to_string(), 1.0);
            }
        }
        m
    } else {
        ev_f64_map(e, "shareWeights")
    };
    let unavailable_vec = unavailable.to_vec();
    // Cold = prompt-cache TTL expired for the pin's provider (the same
    // ttl_cold the prompt path computes): moving is free once the cache
    // is gone. No usage record = cold for a grouped pin (decide ignores
    // it when ungrouped). AFFINITY_WARM_MS no longer gates the move.
    let pin_warm = Some(match (&pin, last_used_at) {
        (Some(p), Some(t)) => {
            now.saturating_sub(t) <= crate::config::ttl_for(cfg, &p.provider).max(1)
        }
        (Some(_), None) => false,
        (None, _) => false,
    });
    // Smart-move (prompt events only): pin nearly used up, a same-group
    // sibling clearly healthier. Fractions ride the event's shareWeights
    // (tightest-based); tool/recovery events never carry the signal.
    let pin_near_empty = if e.get("type").and_then(Value::as_str) == Some("prompt") {
        pin.as_ref().and_then(|p| {
            let canon = crate::cache::canon_ref(p);
            let in_group = share_tier_groups
                .iter()
                .flatten()
                .flatten()
                .any(|r| crate::cache::norm_ref_str(r) == canon);
            if !in_group {
                return None;
            }
            let sw = ev_f64_map(e, "shareWeights");
            let w = |prov: &str, model: &str| -> Option<f64> {
                sw.get(&format!("{prov}/{model}"))
                    .or_else(|| sw.get(prov))
                    .copied()
                    .filter(|x| x.is_finite())
            };
            let pin_tightest = crate::allowance::tightest_remaining(
                &serde_json::json!({"tightestRemaining": w(&p.provider, &p.model)?}),
            )?;
            let mut best: Option<f64> = None;
            for groups in &share_tier_groups {
                for group in groups {
                    if !group.iter().any(|r| crate::cache::norm_ref_str(r) == canon) {
                        continue;
                    }
                    for r in group {
                    let Some((prov, rest)) = r.split_once('/') else { continue };
                    if prov == p.provider {
                        continue;
                    }
                    let model = rest.split('#').next().unwrap_or(rest);
                    if let Some(sib) = w(prov, model) {
                        best = Some(match best {
                            None => sib,
                            Some(b) => b.max(sib),
                        });
                    }
                    }
                }
            }
            best.map(|best_sibling_tightest| crate::decide::NearEmptyMove {
                pin_tightest,
                best_sibling_tightest: best_sibling_tightest.clamp(0.0, 1.0),
            })
        })
    } else {
        None
    };
    Input {
        tier_probs: probs,
        struggle_noul: noul,
        mechanical,
        pin: pin.as_ref().map(pin_of),
        prompt: Some(prompt.to_string()),
        context_tokens: ctx,
        ttl_cold,
        struggle_threshold: Some(cfg.struggle_threshold),
        unavailable: Some(unavailable_vec),
        tiers: cfg.tiers.clone(),
        share_tier_groups,
        share_weights,
        share_costs: ev_f64_map(e, "shareCosts"),
        pin_last_use_cold,
        share_free_refs: ev_share_free_refs(e),
        share_counters: ev_f64_map(e, "shareCounters"),
        share_served: ev_f64_map(e, "shareServed"),
        pin_warm,
        pin_near_empty,
        plan_headroom: if e.get("type").and_then(Value::as_str) == Some("prompt") {
            ev_f64_map(e, "usageWeights")
        } else {
            HashMap::new()
        },
        unchecked_providers: ev(e, &["uncheckedProviders"])
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        last_resort_providers: ev(e, &["lastResortProviders"])
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        switch_away: ev(e, &["switchAway"]).and_then(|v| v.as_f64()),
        // Absent = cheapest first (decide default); only an
        // explicit `tierOrderCheapest: false` keeps list order.
        tier_order_cheapest: ev(e, &["tierOrderCheapest"]).and_then(|v| v.as_bool()),
        // B1b: server-stamped within-tier ranking rows ride the
        // event (`tierRankings`); decide filters to the resolved
        // tier. Absent = cache class-then-price fallback.
        tier_ranked: ev_tier_ranked(e),
    }
}

#[allow(clippy::too_many_arguments)]
fn make_row(
    now: u64,
    sid: Option<String>,
    mid: Option<String>,
    via: &str,
    tier: Option<String>,
    cause: String,
    model: ModelRef,
    cache_action: String,
    est_cost: f64,
    baseline_cost: f64,
    jev: &str,
    mechanical: Mechanical,
    shadow: bool,
    router: &str,
) -> Row {
    Row {
        t_ms: now,
        session_id: sid,
        message_id: mid,
        via: via.to_string(),
        router: router.to_string(),
        tier,
        cause,
        model,
        cache_action,
        est_cost,
        baseline_cost,
        jev: jev.to_string(),
        mechanical,
        shadow,
    }
}

fn router_label(state: &State) -> &str {
    state.router.as_deref().unwrap_or(DEFAULT_ROUTER_KEY)
}

// ---------- events ----------

/// Prompt text: live 2.6.6 shape nests it at `prompt.text`; the flat
/// contract shape carries it at top-level `text`.
fn prompt_text<'a>(e: &'a Value) -> &'a str {
    let nested = ev(e, &["prompt"]).and_then(|p| {
        p.as_str()
            .or_else(|| {
                p.as_object()
                    .and_then(|o| o.get("text"))
                    .and_then(|t| t.as_str())
            })
    });
    match nested {
        Some(s) if !s.is_empty() => s,
        _ => ev_str(e, &["text", "ask"]).unwrap_or(""),
    }
}

fn prompt_event(state: &mut State, e: &Value, cfg: &RouterCfg, now: u64) -> Vec<Action> {
    state.gen += 1;
    // Shadow must not mutate routing state: guard before prune, the
    // on_auto/pending clears, and the per-turn counter resets below.
    // The decision row is still recorded (shadow: true).
    let shadow = cfg.mode == Mode::Shadow;
    if !shadow {
        prune_cooldowns(state, now);
    }
    let current = ev_ref(e, &["current", "currentRef", "sessionModel", "model"]);
    // Affinity is judged on the previous use, not this prompt: capture
    // before refreshing, so a >1h-quiet chat is still cold for this pick.
    let prev_last_used = state.last_used_at;
    if !shadow && current.as_ref().is_some_and(|c| !is_router_ref(c)) {
        state.last_used_at = Some(now);
    }
    let routable = match &current {
        Some(c) if is_router_ref(c) => {
            if !shadow {
                state.on_auto = true;
                state.pending_ref = None;
            }
            true
        }
        Some(c) => {
            if state.on_auto && state.last_ref.as_ref().is_some_and(|l| same_ref(l, c)) {
                true // session stayed on our picked model; re-route on new ask
            } else {
                if !shadow {
                    state.on_auto = false; // manual pick: Auto off
                    state.pending_switch = None;
                }
                false
            }
        }
        None => state.on_auto,
    };
    if !routable {
        return Vec::new();
    }
    if cfg.tiers.iter().all(|l| l.is_empty()) {
        return Vec::new();
    }
    let text = prompt_text(e);
    // Server verdicts go through the router's rule; locally synthesized
    // one-hot probabilities (heuristic fallback) bypass the COMPLEX
    // floor entirely (rule_tier only sees them outside the server path).
    let (probs, noul, jev_label) = match ev(e, &["jev"]).filter(|v| !v.is_null()) {
        Some(j) if j.is_object() => match parse_jev(j) {
            Some((p, n, choice, from_server)) => {
                let desired = rule_tier(cfg, &p, choice, from_server)
                    .unwrap_or_else(|| heuristic_tier_idx(text));
                (Some(one_hot(desired)), finite_or(n, 0.0), "ok")
            }
            None => (Some(one_hot(heuristic_tier_idx(text))), 0.0, "heuristic"),
        },
        _ => (Some(one_hot(heuristic_tier_idx(text))), 0.0, "heuristic"),
    };
    // New turn: reset per-turn counters (pin/switchedAt untouched here).
    // In shadow these stay in locals only.
    let noul_val = finite_or(noul, 0.0);
    let ctx_val = ev_u64(e, &["contextTokens", "context_tokens"])
        .map(|v| v.min(u32::MAX as u64) as u32)
        .unwrap_or(0);
    if !shadow {
        // Bumps survive a new prompt when the previous turn closed
        // not-clean; reset only after a clean/ok turn. Unknown (never
        // settled) resets as before, so legacy behaviour is kept.
        // TTL-cold also clears: a not-clean close must not lock out
        // escalation forever (review section 3) — once the pin is
        // past its TTL the carried count expires with it.
        let ttl_expired = match (&state.last_ref, state.switched_at) {
            (Some(last), Some(at)) => now.saturating_sub(at) > ttl_for(cfg, &last.provider),
            _ => true,
        };
        if state.last_turn_clean != Some(false) || ttl_expired {
            state.bumps = 0;
        }
        state.mechanical = Mechanical::default();
        state.call_counts.clear();
        state.graded_counts.clear();
        state.edit_fails = 0;
        state.last_noul = noul_val;
        state.last_context_tokens = ctx_val;
        state.pending_switch = None;
    }

    let ttl_cold = match (&state.last_ref, state.switched_at) {
        (Some(last), Some(at)) => now.saturating_sub(at) > ttl_for(cfg, &last.provider),
        _ => true,
    };
    // Cost release uses the last-use clock for the pin (one clock,
    // <= boundary, ttlTable): warm while now - last use <= ttl.
    let pin_last_use_cold = match (&state.last_ref, prev_last_used) {
        (Some(last), Some(t)) => {
            Some(now.saturating_sub(t) > ttl_for(cfg, &last.provider).max(1))
        }
        (Some(_), None) => Some(true),
        (None, _) => None,
    };
    let unavailable = active_unavailable(state, now);
    let input = build_input(
        cfg,
        probs,
        noul_val,
        Mechanical::default(),
        state.last_ref.clone(),
        text,
        ctx_val,
        ttl_cold,
        &unavailable,
        e,
        prev_last_used,
        pin_last_use_cold,
        now,
    );
    let d = core_decide(input);
    if is_sentinel(&d.model) {
        return Vec::new(); // nothing available: no switch, no record
    }
    let tier_name = tier_name_of(cfg, &d.model);
    let row = make_row(
        now,
        session_id(e),
        message_id(e),
        "prompt",
        tier_name.clone(),
        format!("{:?}", d.cause),
        d.model.clone(),
        d.cache_action.clone(),
        d.est_cost,
        d.baseline_cost,
        jev_label,
        Mechanical::default(),
        cfg.mode == Mode::Shadow,
        router_label(state),
    );
    if cfg.mode == Mode::Shadow {
        // Record only: never touch the real pin/pending/switchedAt/tier.
        return vec![Action::record(row)];
    }
    let same_as_current = current.as_ref().is_some_and(|c| same_ref(c, &d.model));
    if same_as_current {
        if !state.last_ref.as_ref().is_some_and(|l| same_ref(l, &d.model)) {
            state.switched_at = Some(now);
            state.last_ref = Some(d.model.clone());
        }
        state.pending_ref = Some(d.model.clone());
        state.tier = tier_name;
        return vec![Action::record(row)];
    }
    state.pending_switch = Some(PendingSwitch {
        kind: "route".to_string(),
        ref_: d.model.clone(),
        tier: tier_name,
        row: Some(row),
    });
    vec![Action::switch(d.model)]
}

fn is_edit_tool(tool: &str) -> bool {
    let lower = tool.to_ascii_lowercase();
    lower.contains("edit") || lower.contains("write") || lower.contains("patch")
}

fn nonzero_exit(v: &Value) -> bool {
    v.as_i64().is_some_and(|n| n != 0) || v.as_f64().is_some_and(|n| n != 0.0)
}

/// Live 2.6.6 tool.execute.after failure detection: a completed built-in
/// tool reports failure via result.metadata.status / output.exitCode,
/// not isError. Explicit contract fields win when present.
fn tool_failed(e: &Value) -> bool {
    if let Some(b) = ev(e, &["failed", "isError", "error"]).and_then(|v| v.as_bool()) {
        if b {
            return true;
        }
    }
    if ev_str(e, &["status"]).is_some_and(|s| s.eq_ignore_ascii_case("error")) {
        return true;
    }
    let Some(result) = ev(e, &["result"]) else {
        return false;
    };
    if let Some(meta) = result.get("metadata") {
        if meta
            .get("status")
            .and_then(|s| s.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("error") || s.to_ascii_lowercase().contains("fail"))
        {
            return true;
        }
        if meta.get("exit").is_some_and(nonzero_exit) {
            return true;
        }
    }
    if let Some(output) = result.get("output") {
        if output.get("exitCode").is_some_and(nonzero_exit) {
            return true;
        }
        if output
            .get("status")
            .and_then(|s| s.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("error"))
        {
            return true;
        }
    }
    false
}

/// Coarse error kind for graded repeats: explicit `errorKind`/
/// `errorClass` wins; else derive from the failure shape (exit code,
/// status text). No kind derivable => `None`: bare failures must not
/// merge into a synthetic "failed" kind that duplicates fail_count
/// (review section 4); fail>=3 still escalates on its own leg.
fn error_kind(e: &Value) -> Option<String> {
    if let Some(k) = ev_str(e, &["errorKind", "errorClass"]) {
        if !k.trim().is_empty() {
            return Some(k.to_ascii_lowercase());
        }
    }
    let texts = [
        ev_str(e, &["status", "error", "message"]).unwrap_or(""),
        ev(e, &["result"])
            .and_then(|r| r.get("metadata"))
            .and_then(|m| m.get("status"))
            .and_then(|s| s.as_str())
            .unwrap_or(""),
        ev(e, &["result"])
            .and_then(|r| r.get("output"))
            .and_then(|o| o.get("status"))
            .and_then(|s| s.as_str())
            .unwrap_or(""),
    ]
    .join(" ")
    .to_ascii_lowercase();
    if texts.contains("timeout") || texts.contains("timed out") {
        Some("timeout".to_string())
    } else if texts.contains("not found") || texts.contains("no such") {
        Some("not_found".to_string())
    } else if texts.contains("permission") || texts.contains("access denied") {
        Some("permission".to_string())
    } else if ev(e, &["result"])
        .and_then(|r| r.get("output"))
        .and_then(|o| o.get("exitCode"))
        .is_some_and(nonzero_exit)
        || ev(e, &["result"])
            .and_then(|r| r.get("metadata"))
            .and_then(|m| m.get("exit"))
            .is_some_and(nonzero_exit)
    {
        Some("exit_nonzero".to_string())
    } else {
        None
    }
}

/// Repeat signature: explicit callSignature wins; live shape derives it
/// from the flat tool args (`input`) so identical calls repeat-match.
fn tool_signature(e: &Value, tool: &str) -> String {
    if let Some(s) = ev_str(e, &["callSignature", "signature", "callKey", "argsKey"]) {
        return s.to_string();
    }
    match ev(e, &["input", "args", "arguments"]) {
        Some(v) => format!("{tool}:{v}"),
        None => tool.to_string(),
    }
}

fn tool_event(state: &mut State, e: &Value, cfg: &RouterCfg, now: u64) -> Vec<Action> {
    prune_cooldowns(state, now);
    if state.pending_ref.is_none() {
        return Vec::new();
    }
    // The pending model is the current ref for tool use (spec §9.1).
    if cfg.mode != Mode::Shadow
        && state
            .pending_ref
            .as_ref()
            .is_some_and(|p| !is_router_ref(p))
    {
        state.last_used_at = Some(now);
    }
    let tool = ev_str(e, &["tool", "name", "toolName"])
        .or_else(|| ev(e, &["info"]).and_then(|i| i.get("name")).and_then(|n| n.as_str()))
        .unwrap_or("");
    let sig = tool_signature(e, tool);
    if let Some(ctx) = ev_u64(e, &["contextTokens", "context_tokens"]) {
        state.last_context_tokens = ctx.min(u32::MAX as u64) as u32;
    }
    // Expected failures (test-first "red" runs, grep no-matches) are
    // signalled by the server and must not count toward struggle at
    // all: no fail_count, no graded repeat, no edit-fail loop, and
    // no exact-sig repeat either — otherwise the poisoned count
    // escalates the next real hit at once (review section 2).
    let expected_failure = ev(e, &["expectedFailure", "expected_failure"])
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if expected_failure {
        return Vec::new();
    }
    let count = {
        let c = state.call_counts.entry(sig).or_insert(0);
        *c += 1;
        *c
    };
    state.mechanical.repeat_count = count;
    if tool_failed(e) {
        state.mechanical.fail_count += 1;
        // Graded repeats only when a real kind is known: bare
        // failures (kind None) never merge into a synthetic kind.
        if let Some(kind) = error_kind(e) {
            let graded_key = format!("{tool}\n{kind}");
            let graded = {
                let c = state.graded_counts.entry(graded_key).or_insert(0);
                *c += 1;
                *c
            };
            state.mechanical.graded_repeat_count = graded;
        }
        if is_edit_tool(tool) {
            state.edit_fails += 1;
            if state.edit_fails >= 2 {
                state.mechanical.edit_fail_loop = true;
            }
        }
    }
    if cfg.mode == Mode::Shadow || state.pending_switch.is_some() {
        return Vec::new();
    }
    if !struggle_escalates(
        state.last_noul,
        &state.mechanical,
        Some(cfg.struggle_threshold),
    ) {
        return Vec::new();
    }
    if state.bumps >= cfg.escalation_cap {
        return Vec::new();
    }
    let idx = state_tier_idx(cfg, state).unwrap_or(1);
    if idx >= 3 {
        return Vec::new();
    }
    let active = state.pending_ref.clone().unwrap_or_default();
    let unavailable = active_unavailable(state, now);
    let input = build_input(
        cfg,
        Some(one_hot(idx)),
        state.last_noul,
        state.mechanical.clone(),
        state.pending_ref.clone(),
        "",
        state.last_context_tokens,
        false,
        &unavailable,
        e,
        state.last_used_at,
        None,
        now,
    );
    let d = core_decide(input);
    if is_sentinel(&d.model) || same_ref(&d.model, &active) {
        return Vec::new();
    }
    let row = make_row(
        now,
        session_id(e),
        message_id(e),
        "tool.execute.after",
        tier_name_of(cfg, &d.model),
        format!("{:?}", d.cause),
        d.model.clone(),
        d.cache_action.clone(),
        d.est_cost,
        d.baseline_cost,
        "mechanical",
        state.mechanical.clone(),
        false,
        router_label(state),
    );
    state.pending_switch = Some(PendingSwitch {
        kind: "escalate".to_string(),
        ref_: d.model.clone(),
        tier: tier_name_of(cfg, &d.model),
        row: Some(row.clone()),
    });
    // Attach the escalation row to the switch action too: server
    // stamp logic (row_is_tier_escalation) reads action rows, and a
    // row-less switch made mid-task escalation invisible live.
    vec![Action {
        type_: "switch".to_string(),
        ref_: Some(d.model),
        row: Some(row),
    }]
}

fn model_error_event(state: &mut State, e: &Value, cfg: &RouterCfg, now: u64) -> Vec<Action> {
    // Shadow records no switch and must not mutate routing state:
    // no cooldown insert, no pending-switch clear, not even prune.
    if cfg.mode == Mode::Shadow {
        return Vec::new();
    }
    prune_cooldowns(state, now);
    let Some(err_ref) = ev_ref(e, &["ref", "model", "current", "target"]) else {
        return Vec::new();
    };
    let kind_raw = ev_str(e, &["kind", "errorKind", "outcome"])
        .unwrap_or("failed")
        .to_ascii_lowercase();
    let kind = if kind_raw.contains("switch") {
        "switch_failed"
    } else if kind_raw.contains("retry") {
        "retry"
    } else {
        "failed"
    };
    let was_pending = state
        .pending_switch
        .as_ref()
        .is_some_and(|p| same_ref(&p.ref_, &err_ref));
    if was_pending {
        state.pending_switch = None; // failed switch: never recorded
    }
    let relevant = was_pending
        || state.pending_ref.as_ref().is_some_and(|p| same_ref(p, &err_ref))
        || state.last_ref.as_ref().is_some_and(|l| same_ref(l, &err_ref));
    cooldown_and_recover(state, e, cfg, now, &err_ref, kind, relevant)
}

/// Shared cooldown + recover walk for a failed ref: cool it (unless Auto),
/// then decide the next available model in the same tier with the failed
/// ref pinned (now unavailable, so decide skips it). On a different model,
/// arm a `recover` pending switch (row recorded only on confirmation);
/// the failed model itself is never recorded. `relevant=false` still cools
/// (model_error semantics) but emits no switch.
#[allow(clippy::too_many_arguments)]
fn cooldown_and_recover(
    state: &mut State,
    e: &Value,
    cfg: &RouterCfg,
    now: u64,
    failed_ref: &ModelRef,
    via: &str,
    relevant: bool,
) -> Vec<Action> {
    if !is_router_ref(failed_ref) {
        state
            .cooldowns
            .insert(ref_key(failed_ref), now.saturating_add(cfg.cooldown_ms));
    }
    if !relevant {
        return Vec::new();
    }
    let idx = state_tier_idx(cfg, state)
        .or_else(|| tier_of_model(cfg, failed_ref))
        .unwrap_or(1);
    let unavailable = active_unavailable(state, now);
    // Group-aware failure walk (spec §10): when the failed ref sits in a
    // share group, re-pick weighted among the remaining eligible group
    // members before the first-available leg may leave the group. The
    // pre-pick excludes every non-group row of the tier (and passes no
    // pin, so the failed member's provider gets no pin-branch shortcut);
    // it is used only when it lands inside the group.
    let mut group_pick = None;
    if let Some(group) = ev_share_groups(e)
        .get(idx)
        .and_then(|tier_groups| {
            tier_groups.iter().find(|g| {
                g.iter()
                    .any(|r| norm_ref_str(r) == canon_ref(failed_ref))
            })
        })
        .cloned()
    {
        let group_set: HashSet<String> = group.iter().map(|r| norm_ref_str(r)).collect();
        let mut ext_unavailable = unavailable.clone();
        if let Some(ladder) = cfg.tiers.get(idx) {
            for m in ladder {
                if !group_set.contains(&canon_ref(m))
                    && !ext_unavailable.iter().any(|u| same_ref(u, m))
                {
                    ext_unavailable.push(m.clone());
                }
            }
        }
        let pre = core_decide(build_input(
            cfg,
            Some(one_hot(idx)),
            0.0,
            Mechanical::default(),
            None,
            "",
            state.last_context_tokens,
            false,
            &ext_unavailable,
            e,
            state.last_used_at,
            None,
            now,
        ));
        if !is_sentinel(&pre.model) && group_set.contains(&canon_ref(&pre.model)) {
            group_pick = Some(pre);
        }
    }
    let d = match group_pick {
        Some(d) => d,
        None => core_decide(build_input(
            cfg,
            Some(one_hot(idx)),
            0.0,
            Mechanical::default(),
            Some(failed_ref.clone()),
            "",
            state.last_context_tokens,
            false,
            &unavailable,
            e,
            state.last_used_at,
            None,
            now,
        )),
    };
    if is_sentinel(&d.model) || same_ref(&d.model, failed_ref) {
        return Vec::new();
    }
    let row = make_row(
        now,
        session_id(e),
        message_id(e),
        via,
        tier_name_of(cfg, &d.model),
        format!("{:?}", d.cause),
        d.model.clone(),
        d.cache_action.clone(),
        d.est_cost,
        d.baseline_cost,
        "mechanical",
        state.mechanical.clone(),
        false,
        router_label(state),
    );
    state.pending_switch = Some(PendingSwitch {
        kind: "recover".to_string(),
        ref_: d.model.clone(),
        tier: tier_name_of(cfg, &d.model),
        row: Some(row),
    });
    vec![Action::switch(d.model)]
}

fn model_selected_event(state: &mut State, e: &Value, cfg: &RouterCfg, now: u64) -> Vec<Action> {
    prune_cooldowns(state, now);
    let Some(r) = ev_ref(e, &["ref", "model", "current", "selected"]) else {
        return Vec::new();
    };
    if is_router_ref(&r) {
        state.on_auto = true;
        state.pending_ref = None;
        state.pending_switch = None;
        return Vec::new();
    }
    let origin = ev_str(e, &["origin", "source"])
        .unwrap_or("")
        .to_ascii_lowercase();
    let ours = if origin == "user" || origin == "manual" {
        false
    } else if origin == "ours" || origin == "self" || origin == "autorouter" {
        true
    } else {
        state.pending_switch.as_ref().is_some_and(|p| same_ref(&p.ref_, &r))
    };
    if !ours {
        // Manual pick: Auto off, our pending switch superseded (no record).
        state.on_auto = false;
        state.pending_switch = None;
        state.pending_ref = None;
        if let Some(t) = tier_name_of(cfg, &r) {
            state.tier = Some(t);
        }
        return Vec::new();
    }
    let Some(pending) = state.pending_switch.take() else {
        if state.pending_ref.as_ref().is_some_and(|p| same_ref(p, &r)) {
            return Vec::new();
        }
        state.on_auto = false;
        state.pending_ref = None;
        if let Some(t) = tier_name_of(cfg, &r) {
            state.tier = Some(t);
        }
        return Vec::new();
    };
    if state.pending_trial_ref.as_ref().is_some_and(|t| same_ref(t, &r)) {
        state.pending_trial_ref = None;
        return Vec::new();
    }
    if !same_ref(&pending.ref_, &r) {
        state.on_auto = false;
        state.pending_ref = None;
        return Vec::new();
    }
    // Confirmation: commit. switchedAt moves ONLY when model/tier changed.
    let tier_name = pending
        .tier
        .clone()
        .or_else(|| tier_name_of(cfg, &r));
    let changed = !state
        .last_ref
        .as_ref()
        .is_some_and(|l| same_ref(l, &pending.ref_))
        || tier_name
            .as_deref()
            .is_some_and(|t| state.tier.as_deref() != Some(t));
    if changed {
        state.switched_at = Some(now);
    }
    state.last_ref = Some(pending.ref_.clone());
    state.pending_ref = Some(pending.ref_.clone());
    if let Some(t) = &tier_name {
        state.tier = Some(t.clone());
    }
    state.on_auto = true;
    if pending.kind == "escalate" {
        state.bumps += 1;
    }
    match pending.row {
        Some(row) => vec![Action::record(row)],
        None => Vec::new(),
    }
}

fn turn_settled_event(
    state: &mut State,
    e: &Value,
    cfg: &RouterCfg,
    now: u64,
    outcome_override: Option<&str>,
) -> Vec<Action> {
    prune_cooldowns(state, now);
    let outcome = match outcome_override {
        Some(s) => s.to_ascii_lowercase(),
        None => ev_str(e, &["outcome", "result", "status"])
            .unwrap_or("")
            .to_ascii_lowercase(),
    };
    let failed = outcome.contains("fail");
    // Clean/ok close: a not-clean outcome, or an explicit signal the
    // turn did not complete correctly. Successful settles default to
    // clean; `clean:false` overrides. Unknown/interrupted stays
    // not-clean? No: interrupted is not a failure, but it is not
    // proven clean either, so it does not earn the bumps reset below.
    let clean_explicit = ev(e, &["clean", "turnClean", "turn_clean"])
        .and_then(|v| v.as_bool());
    let ok_outcome = outcome.contains("succeed")
        || outcome.contains("complete")
        || outcome == "ok"
        || outcome == "success";
    let turn_clean = clean_explicit.unwrap_or(ok_outcome && !failed);
    let failed_ref = state.pending_ref.clone();
    // Settled use of the pending model refreshes affinity (before the
    // turn-close reset below clears pending_ref).
    if cfg.mode != Mode::Shadow
        && failed_ref.as_ref().is_some_and(|p| !is_router_ref(p))
    {
        state.last_used_at = Some(now);
    }
    let mut actions = Vec::new();
    if failed {
        if let Some(m) = &failed_ref {
            actions.push(Action::record(make_row(
                now,
                session_id(e),
                message_id(e),
                "turn_settled",
                state.tier.clone(),
                "TurnFailed".to_string(),
                m.clone(),
                "stay".to_string(),
                0.0,
                0.0,
                "mechanical",
                state.mechanical.clone(),
                false,
                router_label(state),
            )));
        }
    }
    // Execution failure in Enforce: cool the failed pending ref and walk to
    // the next rung (shared with model_error). Shadow keeps today's
    // behavior exactly: record only, no cooldown, no switch. The walk runs
    // before the turn-close reset so its row sees live mechanical state;
    // its pending_switch is preserved across that reset below.
    let mut walk_actions = Vec::new();
    let mut recover_switch: Option<PendingSwitch> = None;
    if failed && cfg.mode != Mode::Shadow {
        if let Some(fr) = &failed_ref {
            if !is_router_ref(fr) {
                walk_actions = cooldown_and_recover(state, e, cfg, now, fr, "failed", true);
                if !walk_actions.is_empty() {
                    recover_switch = state.pending_switch.take();
                }
            }
        }
    }
    // Close the turn: counters reset (recover switch, if any, restored).
    // Bumps reset only on a clean/ok close; a not-clean close records
    // last_turn_clean=false so the next prompt keeps the count (and
    // the one-step-per-turn cap) instead of re-arming escalation.
    state.mechanical = Mechanical::default();
    state.call_counts.clear();
    state.graded_counts.clear();
    state.edit_fails = 0;
    if turn_clean {
        state.bumps = 0;
    }
    state.last_turn_clean = Some(turn_clean);
    state.last_noul = 0.0;
    state.pending_ref = None;
    state.pending_switch = recover_switch;
    actions.extend(walk_actions);
    actions
}

fn rehydrate_event(state: &mut State, e: &Value, cfg: &RouterCfg, now: u64) -> Vec<Action> {
    prune_cooldowns(state, now);
    if let Some(c) = ev_ref(e, &["current", "currentRef", "sessionModel", "model"]) {
        if is_router_ref(&c) {
            state.on_auto = true;
            state.pending_ref = None;
            state.pending_switch = None;
        } else if state.last_ref.as_ref().is_some_and(|l| same_ref(l, &c)) {
            // Sitting on our picked model after restart: keep routing armed.
            if state
                .pending_switch
                .as_ref()
                .is_some_and(|p| !same_ref(&p.ref_, &c))
            {
                state.pending_switch = None;
            }
        } else {
            state.on_auto = false;
            state.pending_ref = None;
            state.pending_switch = None;
            if let Some(t) = tier_name_of(cfg, &c) {
                state.tier = Some(t);
            }
        }
    }
    Vec::new() // never re-decides on stale state
}

/// Live ctx.event.subscribe envelope `{id, created, type, data:{...}}`:
/// unwrap `data` to the top level (data wins; other top-level keys fill
/// gaps) so handlers see one flat shape. Flat events pass through.
fn envelope_event(e: &Value) -> Value {
    let Some(obj) = e.as_object() else {
        return e.clone();
    };
    let Some(data) = obj.get("data").and_then(|d| d.as_object()) else {
        return e.clone();
    };
    let mut merged = data.clone();
    for (k, v) in obj {
        if k != "data" && !merged.contains_key(k) {
            merged.insert(k.clone(), v.clone());
        }
    }
    Value::Object(merged)
}

fn normalize_kind(raw: &str) -> String {
    let mut s = raw.to_ascii_lowercase().replace(['.', '-'], "_");
    while let Some(rest) = s.strip_prefix("session_") {
        s = rest.to_string();
    }
    s
}

/// Resolve the effective router for one event: an explicit `router`
/// key wins, then an autorouter picker ref on the event, then the
/// session's persisted label. Unknown labels (a vanished router kept
/// alive as a picker alias by the shim) fall back to the default
/// router's config but keep their label for the decision row.
fn resolve_router<'a>(
    cfg: &'a Config,
    state: &State,
    e: &Value,
) -> (&'a RouterCfg, String) {
    if let Some(k) = ev_str(e, &["router"]).filter(|s| !s.is_empty()) {
        if k == DEFAULT_ROUTER_KEY {
            return (&cfg.default_router, k.to_string());
        }
        if let Some(r) = cfg.routers.get(k) {
            return (r, k.to_string());
        }
        return (&cfg.default_router, k.to_string());
    }
    for key in ["current", "currentRef", "sessionModel", "ref", "model", "selected"] {
        if let Some(r) = ev_ref(e, &[key]) {
            if is_router_ref(&r) {
                if is_auto_ref(&r) {
                    return (&cfg.default_router, DEFAULT_ROUTER_KEY.to_string());
                }
                if let Some((k, rc)) = cfg.routers.iter().find(|(_, rc)| rc.id == r.model) {
                    return (rc, k.clone());
                }
                return (&cfg.default_router, slugify_router_id(&r.model));
            }
        }
    }
    if let Some(k) = state.router.as_deref().filter(|s| !s.is_empty()) {
        if let Some(r) = cfg.routers.get(k) {
            return (r, k.to_string());
        }
        return (&cfg.default_router, k.to_string());
    }
    (&cfg.default_router, DEFAULT_ROUTER_KEY.to_string())
}

pub fn run_step(state: &mut State, event: &Value, cfg: &Config) -> Vec<Action> {
    let merged = envelope_event(event);
    let kind = normalize_kind(ev_str(&merged, &["type", "kind", "event"]).unwrap_or(""));
    let now = ev_u64(&merged, &["now", "timestamp", "tMs", "created"]).unwrap_or(0);
    let (eff, label) = resolve_router(cfg, state, &merged);
    state.router = Some(label);
    match kind.as_str() {
        "prompt" => prompt_event(state, &merged, eff, now),
        "tool_result" | "toolresult" | "tool" => tool_event(state, &merged, eff, now),
        "model_error" | "modelerror" => model_error_event(state, &merged, eff, now),
        "model_selected" | "modelselected" => model_selected_event(state, &merged, eff, now),
        "turn_settled" | "turnsettled" => turn_settled_event(state, &merged, eff, now, None),
        // Live execution lifecycle (data carries only sessionID).
        "execution_succeeded" | "execution_completed" => {
            turn_settled_event(state, &merged, eff, now, Some("succeeded"))
        }
        "execution_failed" => turn_settled_event(state, &merged, eff, now, Some("failed")),
        "execution_interrupted" | "execution_cancelled" => {
            turn_settled_event(state, &merged, eff, now, Some("interrupted"))
        }
        // Wake-ups and metadata echoes never re-decide.
        "execution_started" | "metadata_updated" | "rehydrate" => {
            rehydrate_event(state, &merged, eff, now)
        }
        _ => Vec::new(),
    }
}

fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{FEFF}').unwrap_or(s)
}

fn parse_state(json: &str) -> Result<State, String> {
    let trimmed = strip_bom(json).trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(State::default());
    }
    serde_json::from_str::<State>(trimmed)
        .map_err(|e| format!("autorouter state is not valid state JSON: {e}"))
}

pub fn step_json(state_json: &str, event_json: &str, config_json: &str) -> Result<String, String> {
    let mut state = parse_state(state_json)?;
    let event: Value = serde_json::from_str(strip_bom(event_json))
        .map_err(|e| format!("autorouter event is not valid JSON: {e}"))?;
    let config_value: Value = if strip_bom(config_json).trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(strip_bom(config_json))
            .map_err(|e| format!("autorouter config is not valid JSON: {e}"))?
    };
    let cfg = parse_config_value(&config_value)?;
    let actions = run_step(&mut state, &event, &cfg);
    let out = StepOutput { state, actions };
    serde_json::to_string(&out).map_err(|e| e.to_string())
}

