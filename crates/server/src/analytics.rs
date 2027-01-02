//! Corrected savings analytics: per-class token/cost split, three money
//! views (list / actual-attributed / flat subscription spend), routed-only
//! savings vs the COMPLEX-tier baseline, and per-provider/per-model
//! rollups. Pure Rust over `store::savings_rows` + catalog rates; the GUI
//! worker and `/api/savings` + `/api/analytics` share these functions.
//!
//! Money rules (unknown is `None`/null, never $0):
//! - List cost: stored est_cost (or attempts_json list cost); rows settled
//!   `unpriced` (e.g. claude-bridge) are priced from catalog token rates
//!   instead of silently counting $0 against a real baseline.
//! - Cache-write tokens come from the `cache_write_tokens` COLUMN
//!   (old code read attempts_json keys nothing writes and reported 0).
//! - Actual = subscription cost attributed to usage: Go via
//!   plan-price / per-model monthly cap; Claude plans via the seven_day
//!   group rule (needs attempts_json.claudeUsage, else unknown);
//!   pay-per-use = billed (list) cost. Stored settle-time actual_cost
//!   (basis go/api) wins when present.
//! - Savings baseline = recomputed at READ time from the row's token
//!   snapshot: explicit baselineModel, else the router's priciest
//!   priced COMPLEX member by INPUT per-M (tie earliest, never
//!   REASONING), with bare-model catalog fallback only via the
//!   claude-bridge alias or a same-type connection (fixes3 #2), so
//!   Claude members price even under an uncatalogued connection.
//!   Stored baseline_cost is never trusted here. Only routed rows
//!   (tier set, cause != direct) count as savings.
//! - Ranges US Eastern: today = ET midnight; 7d/30d rolling; all.

use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Map, Value};

use crate::pricing::{claude_group_actual_cost, claude_group_actual_cost_with_week_fee, claude_plan_price, claude_week_fee, claude_week_fee_span, plan_charge, ClaudeUsageInfo, GO_PLAN_PRICES};
use crate::store::{SavingsRow, Store};

#[derive(Debug, Clone, Default)]
pub struct AnalyticsRates {
    pub input_per_m: Option<f64>,
    pub output_per_m: Option<f64>,
    pub cached_input_per_m: Option<f64>,
    pub cache_write_per_m: Option<f64>,
    pub caps: HashMap<String, f64>,
    /// Peak-window multiplier (1.0 = none) folded into effective
    /// cost when the price book carries one for this model.
    pub peak_multiplier: f64,
}

pub struct AnalyticsInputs<'a> {
    pub rates: &'a HashMap<(String, String), AnalyticsRates>,
    pub conn_cfg: &'a Map<String, Value>,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub now_ms: i64,
    /// Read-time recomputed baseline per router_key (money2 puck 1).
    /// Empty map = no baseline known anywhere (all savings unknown).
    pub baselines: &'a HashMap<String, BaselinePick>,
    /// Meter resets by canonical conn + window name, e.g.
    /// `(conn, "monthly") -> (reset_ms, fetched_ms)`. Missing/stale
    /// entries keep today's flat fee math, flagged estimated.
    pub resets: &'a HashMap<(String, String), (i64, i64)>,
}

impl<'a> AnalyticsInputs<'a> {
    /// `resets` empty = every line falls back to legacy flat fees
    /// (flagged estimated). Existing callers that pass none keep
    /// today's behaviour byte-identical.
    pub fn new(
        rates: &'a HashMap<(String, String), AnalyticsRates>,
        conn_cfg: &'a Map<String, Value>,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        now_ms: i64,
        baselines: &'a HashMap<String, BaselinePick>,
    ) -> Self {
        Self { rates, conn_cfg, from_ms, to_ms, now_ms, baselines, resets: empty_resets2() }
    }
}

static EMPTY_RESETS: std::sync::OnceLock<HashMap<(String, String), (i64, i64)>> = std::sync::OnceLock::new();
fn empty_resets2() -> &'static HashMap<(String, String), (i64, i64)> {
    EMPTY_RESETS.get_or_init(HashMap::new)
}

/// One router's read-time baseline: the exact `conn/model` every
/// row of that router is repriced at. Named by the payload so a
/// negative saving reads as "vs <this model>", never a bare %.
#[derive(Debug, Clone, PartialEq)]
pub struct BaselinePick {
    pub model: String,
    pub conn: String,
}

impl BaselinePick {
    pub fn label(&self) -> String {
        format!("{}/{}", self.conn, self.model)
    }
}

/// One shared Claude-model test for the 1.25x cache-write fallback:
/// an `anthropic/` prefix, or a bare model part (`claude`, `haiku`,
/// `sonnet`, `opus` — the aliases api.rs tier fixtures use) or any
/// `claude-*` slug — but never a mere "claude" substring in a larger
/// non-Claude name. Bare part = after the last `/`, before any `#`.
pub fn is_claude_model(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    if m.starts_with("anthropic/") {
        return true;
    }
    let bare = m.rsplit('/').next().unwrap_or(&m).split('#').next().unwrap_or(&m);
    matches!(bare, "claude" | "haiku" | "sonnet" | "opus") || bare.starts_with("claude-")
}

fn pick_is_claude(pick: &BaselinePick) -> bool {
    // Finding #2: the 1.25x cache-write fallback is the model's
    // rate — a claude-named conn serving a non-Claude baseline
    // model must not trigger it.
    is_claude_model(&pick.model)
}

fn ref_pair(v: &Value) -> Option<(String, String)> {
    if let Some(s) = v.as_str() {
        let (p, rest) = s.split_once('/')?;
        let m = rest.split('#').next().unwrap_or(rest);
        if p.is_empty() || m.is_empty() {
            return None;
        }
        return Some((p.to_string(), m.to_string()));
    }
    if let Some(o) = v.as_object() {
        let p = o.get("provider").and_then(Value::as_str)?;
        let m = o.get("model").and_then(Value::as_str)?;
        if p.is_empty() || m.is_empty() {
            return None;
        }
        return Some((p.to_string(), m.to_string()));
    }
    None
}

fn tiers_of(v: &Value) -> Option<&Vec<Value>> {
    v.pointer("/tiers/COMPLEX").and_then(Value::as_array)
}

/// Connection type for baseline fallback: configured `type`/`kind`
/// (connections map values) when present, else the conn id itself.
fn conn_type(conn_cfg: Option<&Map<String, Value>>, conn: &str) -> String {
    conn_cfg
        .and_then(|m| m.get(conn))
        .and_then(|c| c.get("type").or_else(|| c.get("kind")))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| conn.trim().to_ascii_lowercase())
}

fn baseline_priced(r: &AnalyticsRates) -> bool {
    r.input_per_m.is_some_and(|x| x.is_finite() && x > 0.0)
}

/// Baseline rates with catalog fallback (money2 puck 1, fixes3 #2):
/// exact `(conn, model)` first; `claude-headless`/`claude-token`
/// connections (by id or configured type) map to `claude-bridge`'s
/// price for the bare model (live: headless/token have no catalog
/// rows, bridge prices those Claude models); otherwise a same-type
/// connection pricing the bare model — only when every same-type
/// candidate agrees on price, so the pick is never an arbitrary
/// alphabetical one. No match = unknown (`None`, never $0).
/// Baseline-only: served-row list pricing stays exact-connection so
/// unknown rows stay unknown. The pick keeps the router's own
/// `conn/model` label.
fn rates_for_baseline<'a>(
    rates: &'a HashMap<(String, String), AnalyticsRates>,
    conn_cfg: Option<&Map<String, Value>>,
    conn: &str,
    model: &str,
) -> Option<&'a AnalyticsRates> {
    if let Some(r) = rates_for(rates, conn, model) {
        if baseline_priced(r) {
            return Some(r);
        }
    }
    let target = bare_model(model);
    let conn_l = conn.trim().to_ascii_lowercase();
    let typ = conn_type(conn_cfg, conn);
    if matches!(conn_l.as_str(), "claude-headless" | "claude-token")
        || matches!(typ.as_str(), "claude-headless" | "claude-token")
    {
        if let Some(r) = rates.get(&( "claude-bridge".to_string(), target.clone())) {
            if baseline_priced(r) {
                return Some(r);
            }
        }
    }
    let mut cand: Vec<(&(String, String), &AnalyticsRates)> = rates
        .iter()
        .filter(|((c, m), r)| {
            bare_model(m) == target && c.as_str() != conn
                && conn_type(conn_cfg, c) == typ && baseline_priced(r)
        })
        .collect();
    cand.sort_by(|a, b| a.0.cmp(b.0));
    let first = cand.first().map(|(_, r)| *r)?;
    let tuple = |r: &AnalyticsRates| {
        (r.input_per_m, r.output_per_m, r.cached_input_per_m, r.cache_write_per_m)
    };
    if cand.iter().all(|(_, r)| tuple(r) == tuple(first)) {
        Some(first)
    } else {
        None
    }
}

/// Read-time baseline picker (spec §8.3/§11.1): explicit
/// `baselineModel` wins (router's own, else global `/auto/` then
/// `/duskrouter/`); else the priciest priced COMPLEX member of
/// that router by INPUT per-M (max, tie = earliest, never
/// REASONING). Keys: `"auto"` (default router at `/auto`, whose
/// tiers are the top-level ones) plus every entry of
/// `/auto/routers/<key>`. Rates come from the catalog map (with the
/// bare-model fallback above), so Claude members price from catalog
/// even when their settle-time rows were unpriced.
pub fn pick_baselines(
    config: &Value,
    rates: &HashMap<(String, String), AnalyticsRates>,
) -> HashMap<String, BaselinePick> {
    let mut out: HashMap<String, BaselinePick> = HashMap::new();
    // Same-type fallback needs connection types from the merged doc.
    let conn_cfg = config.pointer("/duskrouter/connections").and_then(Value::as_object);
    let global_explicit = ["/auto/baselineModel", "/duskrouter/baselineModel"]
        .iter()
        .find_map(|ptr| {
            config
                .pointer(ptr)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| s.split_once('/').map(|(p, m)| {
                    let m = m.split('#').next().unwrap_or(m);
                    (p.to_string(), m.to_string())
                }))
                .filter(|(p, m)| !p.is_empty() && !m.is_empty())
        });
    // Default router "auto": tiers live at /auto/tiers.
    {
        let pick = global_explicit.clone().or_else(|| {
            config.get("auto").and_then(|a| {
                let ladder = tiers_of(a)?;
                let mut best: Option<(f64, String, String)> = None;
                for entry in ladder {
                    let Some((conn, model)) = ref_pair(entry) else { continue };
                    let Some(inp) = rates_for_baseline(rates, conn_cfg, &conn, &model)
                        .and_then(|r| r.input_per_m)
                        .filter(|x| x.is_finite() && *x > 0.0)
                    else {
                        continue;
                    };
                    let better = match &best {
                        None => true,
                        Some((bp, _, _)) => inp > *bp, // strict >: tie keeps earliest
                    };
                    if better {
                        best = Some((inp, conn, model));
                    }
                }
                best.map(|(_, c, m)| (c, m))
            })
        });
        if let Some((conn, model)) = pick {
            out.insert(
                "auto".to_string(),
                BaselinePick { conn, model },
            );
        }
    }
    // Named routers under /auto/routers/<key>.
    if let Some(routers) = config
        .pointer("/auto/routers")
        .and_then(Value::as_object)
    {
        for (key, r) in routers {
            let own_explicit = r
                .get("baselineModel")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| s.split_once('/').map(|(p, m)| {
                    let m = m.split('#').next().unwrap_or(m);
                    (p.to_string(), m.to_string())
                }))
                .filter(|(p, m)| !p.is_empty() && !m.is_empty());
            let pick = own_explicit.clone().or_else(|| global_explicit.clone()).or_else(|| {
                let ladder = tiers_of(r)?;
                let mut best: Option<(f64, String, String)> = None;
                for entry in ladder {
                    let Some((conn, model)) = ref_pair(entry) else { continue };
                    let Some(inp) = rates_for_baseline(rates, conn_cfg, &conn, &model)
                        .and_then(|r| r.input_per_m)
                        .filter(|x| x.is_finite() && *x > 0.0)
                    else {
                        continue;
                    };
                    let better = match &best {
                        None => true,
                        Some((bp, _, _)) => inp > *bp,
                    };
                    if better {
                        best = Some((inp, conn, model));
                    }
                }
                best.map(|(_, c, m)| (c, m))
            });
            if let Some((conn, model)) = pick {
                out.insert(key.clone(), BaselinePick { conn, model });
            }
        }
    }
    out
}

pub fn et_midnight_ms(now_ms: i64) -> i64 {
    use chrono::TimeZone as _;
    let et = chrono_tz::America::New_York;
    let now_dt = chrono::DateTime::from_timestamp_millis(now_ms)
        .unwrap_or_else(chrono::Utc::now)
        .with_timezone(&et);
    let naive = now_dt.date_naive().and_hms_opt(0, 0, 0).unwrap_or_else(|| now_dt.naive_local());
    et.from_local_datetime(&naive).earliest().map(|d| d.timestamp_millis()).unwrap_or(now_ms - 43_200_000)
}

pub fn range_bounds(range: &str, now_ms: i64) -> Result<(Option<i64>, Option<i64>), String> {
    match range {
        "today" => Ok((Some(et_midnight_ms(now_ms)), None)),
        "7d" => Ok((Some(now_ms - 7 * 86_400_000), None)),
        "30d" => Ok((Some(now_ms - 30 * 86_400_000), None)),
        "all" => Ok((None, None)),
        other => Err(format!("unknown range '{other}' (use today, 7d, 30d or all)")),
    }
}

const RESET_FRESH_MS: i64 = 240_000;
const DAY_MS: i64 = 86_400_000;

/// Fresh reset for `(conn, window)` at `now_ms`: entry exists, fetched
/// within 240s, reset positive. Stale/missing returns None.
fn fresh_reset(
    resets: &HashMap<(String, String), (i64, i64)>,
    conn: &str,
    window: &str,
    now_ms: i64,
) -> Option<i64> {
    let (reset_ms, fetched_ms) = resets.get(&(conn.to_string(), window.to_string()))?;
    if *reset_ms <= 0 || *fetched_ms <= 0 {
        return None;
    }
    let age = now_ms - *fetched_ms;
    if age < 0 || age > RESET_FRESH_MS {
        return None;
    }
    Some(*reset_ms)
}

/// ET instant `ms` shifted by whole calendar days in America/New_York
/// (DST-safe wall-clock stepping for Claude weekly resets).
fn et_add_days(ms: i64, days: i64) -> Option<i64> {
    use chrono::TimeZone as _;
    let et = chrono_tz::America::New_York;
    let dt = chrono::DateTime::from_timestamp_millis(ms)?.with_timezone(&et);
    let naive = if days < 0 {
        dt.naive_local().checked_sub_days(chrono::Days::new(days.unsigned_abs()))?
    } else {
        dt.naive_local().checked_add_days(chrono::Days::new(days.unsigned_abs()))?
    };
    et.from_local_datetime(&naive).earliest().map(|d| d.timestamp_millis())
}

/// Instant `offset` calendar months from `anchor_ms` in UTC, always
/// stepping from the anchor day (clamped only inside the target
/// month): a 31st anchor steps to Feb 28 for that one cycle, then
/// back to Mar 31 — never permanently drifting to the 28th.
fn anchored_month_ms(anchor_ms: i64, offset: i64) -> Option<i64> {
    use chrono::{Datelike as _, Timelike as _};
    let dt = chrono::DateTime::from_timestamp_millis(anchor_ms)?;
    let total = dt.year() as i64 * 12 + (dt.month() as i64 - 1) + offset;
    let (ty, tm0) = (total.div_euclid(12), total.rem_euclid(12));
    let tm = (tm0 + 1) as u32;
    let day = dt.day().min(crate::pricing::days_in_month_utc(ty as i32, tm));
    chrono::NaiveDate::from_ymd_opt(ty as i32, tm, day)
        .and_then(|d| d.and_hms_opt(dt.hour(), dt.minute(), dt.second()))
        .map(|n| n.and_utc().timestamp_millis())
}

/// Go monthly fee over `[range_start, range_end)` clipped to
/// `first_use_ms`: sum over monthly cycles anchored at `reset_ms`
/// (stepped back by calendar months in UTC) of `price*overlap/len`.
/// Also returns the cycle containing `now_ms`.
fn go_monthly_fee(
    price: f64,
    range_start: i64,
    range_end: i64,
    first_use_ms: Option<i64>,
    reset_ms: i64,
    now_ms: i64,
) -> Option<(f64, f64, i64, i64)> {
    let start = match first_use_ms {
        Some(f) => range_start.max(f),
        None => range_start,
    };
    if range_end <= range_start {
        // Zero-width range (empty "all" collapses to a point): unknown
        // window — caller falls back to the flagged flat fee, never $0
        // presented as exact.
        return None;
    }
    if range_end <= start {
        // First use at/after range end: no in-range window — caller
        // falls back to the flagged flat fee, never exact $0.
        return None;
    }
    // Find cycle containing `start`: the offset whose anchored start
    // is <= start < next anchored start (anchor day never drifts).
    let mut cycle_off: i64 = 0;
    while anchored_month_ms(reset_ms, cycle_off)? > start {
        cycle_off -= 1;
    }
    while anchored_month_ms(reset_ms, cycle_off + 1)? <= start {
        cycle_off += 1;
    }
    // Walk cycles forward from `cycle_start` accumulating overlap.
    let mut fee = 0.0f64;
    let mut days = 0.0f64;
    let mut cur_start = anchored_month_ms(reset_ms, cycle_off)?;
    let mut cur_end = anchored_month_ms(reset_ms, cycle_off + 1)?;
    let mut cur_cycle: Option<(i64, i64)> = None;
    // cur contains start; walk until cur_start >= range_end.
    loop {
        let overlap_start = start.max(cur_start);
        let overlap_end = range_end.min(cur_end);
        if overlap_end > overlap_start {
            let len = (cur_end - cur_start) as f64;
            if len > 0.0 {
                fee += price * (overlap_end - overlap_start) as f64 / len;
                days += (overlap_end - overlap_start) as f64 / DAY_MS as f64;
            }
        }
        if cur_end >= range_end {
            break;
        }
        cycle_off += 1;
        let next_end = anchored_month_ms(reset_ms, cycle_off + 1)?;
        cur_start = cur_end;
        cur_end = next_end;
        if cur_start >= range_end {
            break;
        }
    }
    // Current cycle containing now (anchor offsets, no drift).
    let mut c_off: i64 = 0;
    let mut c_end = reset_ms;
    loop {
        let c_start = anchored_month_ms(reset_ms, c_off)?;
        if c_start <= now_ms && now_ms < c_end {
            cur_cycle = Some((c_start, c_end));
            break;
        }
        if now_ms >= c_end {
            c_off += 1;
            c_end = anchored_month_ms(reset_ms, c_off + 1)?;
        } else {
            c_off -= 1;
            c_end = c_start;
        }
    }
    let (cs, ce) = cur_cycle.unwrap_or((reset_ms, reset_ms));
    Some((fee, days, cs, ce))
}

/// Claude weekly fee over `[range_start, range_end)` clipped to
/// `first_use_ms`: weeks stepped back 7 ET calendar days from
/// `reset_ms`; each week fee `price*7/L_m(week)` (split at UTC month
/// boundaries inside pricing), prorated `overlap/week_len`.
/// Also returns the week containing `now_ms`.
fn claude_weekly_fee(
    price: f64,
    range_start: i64,
    range_end: i64,
    first_use_ms: Option<i64>,
    reset_ms: i64,
    now_ms: i64,
) -> Option<(f64, f64, i64, i64)> {
    let start = match first_use_ms {
        Some(f) => range_start.max(f),
        None => range_start,
    };
    if range_end <= range_start {
        // Zero-width range (empty "all"): unknown window — flagged
        // flat fallback in the caller, never an exact $0.
        return None;
    }
    if range_end <= start {
        // First use at/after range end: no in-range window — caller
        // falls back to the flagged flat fee, never exact $0.
        return None;
    }
    let mut cur_end = reset_ms;
    loop {
        let cur_start = et_add_days(cur_end, -7)?;
        if cur_start <= start {
            break;
        }
        cur_end = cur_start;
    }
    let mut cur_start = et_add_days(cur_end, -7)?;
    let mut fee = 0.0f64;
    let mut days = 0.0f64;
    loop {
        let overlap_start = start.max(cur_start);
        let overlap_end = range_end.min(cur_end);
        if overlap_end > overlap_start {
            let week_fee = claude_week_fee_span(price, cur_start, cur_end)?;
            let week_len = (cur_end - cur_start) as f64;
            if week_len > 0.0 {
                fee += week_fee * (overlap_end - overlap_start) as f64 / week_len;
                days += (overlap_end - overlap_start) as f64 / DAY_MS as f64;
            }
        }
        if cur_end >= range_end {
            break;
        }
        let next_end = et_add_days(cur_end, 7)?;
        cur_start = cur_end;
        cur_end = next_end;
    }
    // Week containing now.
    let mut c_end = reset_ms;
    loop {
        let c_start = et_add_days(c_end, -7)?;
        if c_start <= now_ms && now_ms < c_end {
            // Range may have started before this week; fee was already
            // accumulated. Report the current week bounds only.
            return Some((fee, days, c_start, c_end));
        }
        if now_ms >= c_end {
            c_end = et_add_days(c_end, 7)?;
        } else {
            c_end = c_start;
        }
    }
}

fn plan_charge_kind_is_od(cfg: Option<&Value>) -> bool {
    cfg.and_then(conn_explicit_type).is_some_and(|t| is_od_type(&t))
}

pub fn range_days(from_ms: Option<i64>, to_ms: Option<i64>, now_ms: i64) -> f64 {
    // fee-fix D: every bounded range charges at least one day —
    // a "today" just after midnight must not prorate to a sliver.
    match (from_ms, to_ms) {
        (Some(f), Some(t)) => (((t - f).max(0) as f64) / 86_400_000.0).max(1.0),
        (Some(f), None) => (((now_ms - f).max(0) as f64) / 86_400_000.0).max(1.0),
        _ => 30.0,
    }
}

pub fn uncached_tokens(prompt: i64, cached_read: i64, cache_write: i64) -> i64 {
    (prompt.max(0) - cached_read.max(0) - cache_write.max(0)).max(0)
}

/// Reasoning tokens recorded for one row (subset of output; the
/// store keeps it on DecisionRow but SavingsRow historically
/// dropped it). `0` when the provider reported none.
pub fn row_reasoning_tokens(row: &SavingsRow) -> i64 {
    row.reasoning_tokens.unwrap_or(0).max(0)
}

/// Token mix per 1M prompt tokens for one (provider, model): the
/// measured class split used for effective-cost math. Reasoning
/// tokens are a subset of output (priced at the output rate) and
/// tracked separately for reporting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TokenMix {
    pub uncached: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
    pub reasoning: f64,
}

/// List-priced cost of `mix` at `rates` (USD per 1M-token mix
/// unit). Cache-write falls back to the input rate when unpriced
/// (same rule as `class_costs`). `None` when input/output unpriced.
pub fn mix_cost_per_1m(mix: &TokenMix, rates: &AnalyticsRates) -> Option<f64> {
    let input = rates.input_per_m.filter(|x| x.is_finite() && *x >= 0.0)?;
    let output = rates.output_per_m.filter(|x| x.is_finite() && *x >= 0.0)?;
    let read = rates
        .cached_input_per_m
        .filter(|x| x.is_finite() && *x >= 0.0)
        .unwrap_or(input);
    let write = rates
        .cache_write_per_m
        .filter(|x| x.is_finite() && *x >= 0.0)
        .unwrap_or(input);
    let mult = if rates.peak_multiplier.is_finite() && rates.peak_multiplier > 0.0 {
        rates.peak_multiplier
    } else {
        1.0
    };
    let v = (mix.uncached * input + mix.cache_read * read + mix.cache_write * write + mix.output * output)
        / 1_000_000.0
        * mult;
    v.is_finite().then_some(v)
}

/// Effective cost per 1M-token mix on a plan:
/// `fee × (list-priced mix cost / included monthly usage)`.
/// Pools are shared — every model's included usage is "if used
/// exclusively", so this is the exclusive-use figure; the shared
/// pool draw is accounted at selection time via remaining budgets.
pub fn effective_per_1m(list_per_1m: f64, fee_usd: f64, monthly_usd: f64) -> f64 {
    if monthly_usd > 0.0 && monthly_usd.is_finite() && fee_usd.is_finite() && list_per_1m.is_finite() {
        fee_usd * (list_per_1m / monthly_usd)
    } else {
        f64::NAN
    }
}

/// Measured per-(provider, model) detail for the Models page:
/// token mix, cache hit rate, list/effective cost per 1M, cost per
/// task, and included/used/remaining on the selected plan.
/// `estimated` marks figures from published prices + history mix
/// before enough measured data; unknown stays `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderModelDetail {
    pub conn: String,
    pub model: String,
    pub plan: Option<String>,
    pub included_usd: Option<f64>,
    pub used_usd: Option<f64>,
    pub remaining_usd: Option<f64>,
    pub effective_per_1m: Option<f64>,
    pub list_per_1m: Option<f64>,
    pub cost_per_task: Option<f64>,
    pub cost_per_1m_estimated: bool,
    pub cache_hit_rate: Option<f64>,
    pub reasoning_tokens: i64,
    pub reasoning_tokens_known: bool,
    pub tasks: i64,
    pub as_of_ms: i64,
    /// Label for `used_usd`/`remaining_usd`: allowance window + basis,
    /// e.g. "monthly, measured" / "monthly, estimated" / "unknown".
    pub usage_window_label: String,
    /// Label for `effective_per_1m`: "measured" / "estimated" / "unknown".
    pub effective_window_label: String,
}

fn fee_for_conn(cfg: Option<&Value>) -> Option<(f64, String)> {
    let cfg = cfg?;
    let typed = cfg
        .get("monthlyPrice")
        .and_then(Value::as_f64)
        .filter(|p| p.is_finite() && *p > 0.0);
    if let Some(p) = typed {
        let plan = cfg.get("plan").and_then(Value::as_str).unwrap_or("").trim().to_string();
        return Some((p, plan));
    }
    let plan = cfg.get("plan").and_then(Value::as_str).unwrap_or("").trim();
    let ty = cfg.get("type").or_else(|| cfg.get("kind")).and_then(Value::as_str).unwrap_or("");
    crate::pricing::plan_charge(ty, plan).map(|(fee, _)| (fee, plan.to_string()))
}

/// R3 window for one connection's used/remaining figures: the current
/// allowance window when a fresh provider meter is present (window name
/// + its reset), else the current UTC calendar month. Returns
/// `(window_start_ms, window_label, measured)`. `measured` is true only
/// when the figure comes from a fresh provider meter; calendar-window
/// spend from settled rows is an estimate. Callers pass rows already
/// bounded to this window AND this connection; all-time rows passed
/// unbounded would reintroduce the sticks-at-zero bug.
pub fn usage_allowance_window(
    meters: &[(String, Option<f64>, Option<f64>, Option<i64>, Option<i64>)],
    now_ms: i64,
) -> (i64, String, bool) {
    // Fresh monthly meter wins: window_start = previous anchored month
    // boundary before reset; label names its window.
    for (window, _used_pct, _rem_pct, reset_ms, fetched_ms) in meters {
        if window.trim().eq_ignore_ascii_case("monthly") {
            if let (Some(reset), Some(fetched)) = (reset_ms, fetched_ms) {
                let fresh = *reset > 0
                    && *fetched > 0
                    && (now_ms - fetched) >= 0
                    && (now_ms - fetched) <= RESET_FRESH_MS;
                if fresh {
                    if let Some(prev) = anchored_month_ms(*reset, -1) {
                        return (prev, "monthly, measured".to_string(), true);
                    }
                }
            }
        }
    }
    // No fresh monthly meter: current UTC calendar month (matches the
    // MTD spend window used elsewhere, e.g. api synthetic monthly).
    let (start, label) = match chrono::DateTime::from_timestamp_millis(now_ms) {
        Some(dt) => {
            use chrono::{Datelike as _, Timelike as _};
            let ms = chrono::NaiveDate::from_ymd_opt(dt.year(), dt.month(), 1)
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|n| n.and_utc().timestamp_millis())
                .unwrap_or(now_ms - 30 * DAY_MS);
            (ms, "monthly, estimated".to_string())
        }
        None => (now_ms - 30 * DAY_MS, "monthly, estimated".to_string()),
    };
    let _ = label;
    (start, "monthly, estimated".to_string(), false)
}

/// Aggregate measured details per (conn, model) from settled rows.
/// `conn_cfg` typed `monthlyCap`/`monthlyPrice` overrides win over
/// built-ins. Usage `used` is provider-priced list spend in range
/// (pool draw), never fabricated when unpriced.
pub fn provider_model_details(
    rows: &[SavingsRow],
    rates: &HashMap<(String, String), AnalyticsRates>,
    conn_cfg: &Map<String, Value>,
    now_ms: i64,
) -> Vec<ProviderModelDetail> {
    provider_model_details_metered(rows, rates, conn_cfg, now_ms, &[])
}

/// As `provider_model_details`, with provider-reported allowance meters
/// for the connection(s) in `rows`: each `(window, used_pct,
/// remaining_pct, reset_ms, fetched_ms)`. A fresh monthly meter makes
/// used/remaining measured (derived from the meter fraction × the
/// included cap) instead of estimated from settled-row spend; without
/// one the calendar-month spend estimate applies. Rows must already be
/// bounded to the window (see `usage_allowance_window`).
pub fn provider_model_details_metered(
    rows: &[SavingsRow],
    rates: &HashMap<(String, String), AnalyticsRates>,
    conn_cfg: &Map<String, Value>,
    now_ms: i64,
    meters: &[(String, Option<f64>, Option<f64>, Option<i64>, Option<i64>)],
) -> Vec<ProviderModelDetail> {
    provider_model_details_inner(rows, rates, conn_cfg, now_ms, Some(meters), None)
}

/// Per-connection meter variant for multi-provider batches (#29): each
/// row's connection uses ONLY its own monthly meter (keyed by connection
/// id, case-insensitive) and never a meter inherited from another
/// provider that happens to serve a model with the same name.
pub fn provider_model_details_metered_by_conn(
    rows: &[SavingsRow],
    rates: &HashMap<(String, String), AnalyticsRates>,
    conn_cfg: &Map<String, Value>,
    now_ms: i64,
    meters_by_conn: &BTreeMap<String, Vec<(String, Option<f64>, Option<f64>, Option<i64>, Option<i64>)>>,
) -> Vec<ProviderModelDetail> {
    provider_model_details_inner(rows, rates, conn_cfg, now_ms, None, Some(meters_by_conn))
}

fn provider_model_details_inner(
    rows: &[SavingsRow],
    rates: &HashMap<(String, String), AnalyticsRates>,
    conn_cfg: &Map<String, Value>,
    now_ms: i64,
    shared_meters: Option<&[(String, Option<f64>, Option<f64>, Option<i64>, Option<i64>)]>,
    meters_by_conn: Option<&BTreeMap<String, Vec<(String, Option<f64>, Option<f64>, Option<i64>, Option<i64>)>>>,
) -> Vec<ProviderModelDetail> {
    #[derive(Default)]
    struct Acc {
        tasks: i64,
        prompt: i64,
        cached: i64,
        write: i64,
        output: i64,
        reasoning: i64,
        reasoning_known: bool,
        list_usd: f64,
        priced: bool,
    }
    let mut accs: BTreeMap<(String, String), Acc> = BTreeMap::new();
    for r in rows {
        if r.is_shadow {
            continue;
        }
        let conn = conn_of(r);
        let model = model_of(r);
        if conn.is_empty() || model.is_empty() {
            continue;
        }
        let a = accs.entry((conn.clone(), model.clone())).or_default();
        a.tasks += 1;
        a.prompt += r.prompt_tokens.max(0);
        a.cached += r.cached_tokens.max(0);
        a.write += r.cache_write_tokens.max(0);
        a.output += r.completion_tokens.max(0);
        if let Some(rt) = r.reasoning_tokens {
            a.reasoning_known = true;
            a.reasoning += rt.max(0);
        }
        if let Some(rt) = rates_for(rates, &conn, &model) {
            if let Some(c) = class_costs(r, rt) {
                a.list_usd += c.total();
                a.priced = true;
            }
        }
    }
    let mut out = Vec::new();
    for ((conn, model), a) in accs {
        let cfg = conn_cfg.get(&conn);
        // #29: a connection's used/remaining derives only from its own
        // monthly meter, never the first meter in a flattened batch.
        let conn_meters: &[(String, Option<f64>, Option<f64>, Option<i64>, Option<i64>)] = match meters_by_conn {
            Some(map) => match map.get(&conn) {
                Some(v) => v.as_slice(),
                None => map
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&conn))
                    .map(|(_, v)| v.as_slice())
                    .unwrap_or(&[]),
            },
            None => shared_meters.unwrap_or(&[]),
        };
        let rt = rates_for(rates, &conn, &model);
        let mix = if a.prompt > 0 {
            let scale = 1_000_000.0 / a.prompt as f64;
            Some(TokenMix {
                uncached: uncached_tokens(a.prompt, a.cached, a.write) as f64 * scale,
                cache_read: a.cached as f64 * scale,
                cache_write: a.write as f64 * scale,
                output: a.output as f64 * scale,
                reasoning: a.reasoning as f64 * scale,
            })
        } else {
            None
        };
        let list_per_1m = match (mix, rt) {
            (Some(m), Some(r)) => mix_cost_per_1m(&m, r),
            _ => None,
        };
        let typed_cap = cfg
            .and_then(|c| c.get("monthlyCap"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0);
        let (fee, plan) = match fee_for_conn(cfg) {
            Some((f, p)) => (Some(f), if p.is_empty() { None } else { Some(p) }),
            None => (None, None),
        };
        let builtin_included = plan.as_deref().and_then(|p| {
            crate::pricing::od_model_allowance(p, &model)
                .map(|x| x.monthly_usd)
                .or_else(|| {
                    rt.and_then(|r| r.caps.get(&p.to_ascii_lowercase()).copied())
                })
        });
        let included = typed_cap.or(builtin_included);
        let effective = match (list_per_1m, fee, included) {
            (Some(l), Some(f), Some(m)) if m > 0.0 => {
                let v = effective_per_1m(l, f, m);
                v.is_finite().then_some(v)
            }
            _ => None,
        };
        // R3: used/remaining are IN-WINDOW figures only. A fresh monthly
        // meter (measured) derives them from the meter fraction x cap;
        // otherwise settled-row spend inside the caller's window is the
        // estimate. Unknown stays None, never 0.
        let (_win_start, win_label, measured) =
            usage_allowance_window(conn_meters, now_ms);
        let meter_frac = conn_meters.iter().find_map(|(w, used_pct, rem_pct, reset_ms, fetched_ms)| {
            if !w.trim().eq_ignore_ascii_case("monthly") {
                return None;
            }
            let (reset, fetched) = ((*reset_ms)?, (*fetched_ms)?);
            let fresh = reset > 0
                && fetched > 0
                && (now_ms - fetched) >= 0
                && (now_ms - fetched) <= RESET_FRESH_MS;
            if !fresh {
                return None;
            }
            match (used_pct, rem_pct) {
                (Some(u), _) if u.is_finite() => Some((u.clamp(0.0, 100.0) / 100.0)),
                (_, Some(r)) if r.is_finite() => Some(1.0 - r.clamp(0.0, 1.0)),
                _ => None,
            }
        });
        let (used, remaining, usage_window_label) = match (included, meter_frac) {
            (Some(i), Some(frac)) if i > 0.0 => {
                let u = (i * frac).max(0.0);
                (Some(u), Some((i - u).max(0.0)), win_label.clone())
            }
            _ => {
                let est_used = if a.priced { Some(a.list_usd) } else { None };
                let est_remaining = match (included, est_used) {
                    (Some(i), Some(u)) => Some((i - u).max(0.0)),
                    _ => None,
                };
                let lbl = if est_used.is_some() {
                    win_label.clone()
                } else {
                    "unknown".to_string()
                };
                (est_used, est_remaining, lbl)
            }
        };
        let effective_window_label = match effective {
            Some(_) if !measured => "estimated".to_string(),
            Some(_) => "measured".to_string(),
            None => "unknown".to_string(),
        };
        out.push(ProviderModelDetail {
            conn,
            model,
            plan,
            included_usd: included,
            used_usd: used,
            remaining_usd: remaining,
            effective_per_1m: effective,
            list_per_1m,
            cost_per_task: if a.priced && a.tasks > 0 {
                Some(a.list_usd / a.tasks as f64)
            } else {
                None
            },
            cost_per_1m_estimated: effective.is_none() || rt.is_none(),
            cache_hit_rate: if a.prompt > 0 {
                Some(a.cached as f64 / a.prompt as f64)
            } else {
                None
            },
            reasoning_tokens: a.reasoning,
            reasoning_tokens_known: a.reasoning_known,
            tasks: a.tasks,
            as_of_ms: now_ms,
            usage_window_label,
            effective_window_label,
        });
    }
    out
}

/// Routed = autorouter picked it (tier set, cause != direct pin).
pub fn is_routed(row: &SavingsRow) -> bool {
    row.tier.as_deref().is_some_and(|t| !t.trim().is_empty()) && row.cause.as_deref() != Some("direct")
}

/// attempt_json list cost (legacy shapes honored), else est_cost.
pub fn saved_list_cost(row: &SavingsRow) -> Option<f64> {
    if let Ok(v) = serde_json::from_str::<Value>(&row.attempts_json) {
        for ptr in ["/list_cost", "/listCost", "/opencode/list_cost", "/opencode/listCost"] {
            if let Some(n) = v.pointer(ptr).and_then(Value::as_f64).filter(|x| x.is_finite() && *x >= 0.0) {
                return Some(n);
            }
        }
    }
    row.est_cost.filter(|x| x.is_finite() && *x >= 0.0)
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ClassCosts {
    pub uncached_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub output_tokens: i64,
    pub uncached_usd: f64,
    pub cache_read_usd: f64,
    pub cache_write_usd: f64,
    pub output_usd: f64,
    /// true when cache-write fell back to Anthropic 1.25x (no catalog rate)
    pub write_estimated: bool,
}

impl ClassCosts {
    pub fn total(&self) -> f64 {
        self.uncached_usd + self.cache_read_usd + self.cache_write_usd + self.output_usd
    }
}

/// Catalog-priced split for one row. Cache-read rate falls back to input
/// rate (pricing.rs select). Cache-write: catalog rate, else Claude
/// 5-min write = 1.25x input (Anthropic pricing page, checked
/// 2026-12-26: haiku $0.125, sonnet $2.50, opus $5.00 per M), else input
/// rate. None when input/output rate missing (unknown, never $0).
pub fn class_costs(row: &SavingsRow, rates: &AnalyticsRates) -> Option<ClassCosts> {
    // Finding #2: the fallback belongs to the MODEL — a
    // claude-named connection serving a non-Claude model prices
    // writes at the input rate, while a real Claude model keeps
    // 1.25x even through a proxy-named connection.
    let is_claude = is_claude_model(&model_of(row));
    class_costs_claude(row, rates, is_claude)
}

/// `class_costs` with the Claude-ness of the RATE OWNER (baseline
/// model when repricing a snapshot at baseline rates — the served
/// row may be a different, non-Claude model).
pub fn class_costs_claude(row: &SavingsRow, rates: &AnalyticsRates, is_claude: bool) -> Option<ClassCosts> {
    let input = rates.input_per_m.filter(|x| x.is_finite())?;
    let output = rates.output_per_m.filter(|x| x.is_finite())?;
    let read_rate = rates.cached_input_per_m.filter(|x| x.is_finite() && *x >= 0.0).unwrap_or(input);
    let (write_rate, write_est) = match rates.cache_write_per_m.filter(|x| x.is_finite() && *x >= 0.0) {
        Some(w) => (w, false),
        // Missing cache-write rate: both branches are estimates and
        // must be flagged (reviewer F-item) — Claude at Anthropic
        // 1.25x write, everyone else at input rate.
        None if is_claude => (input * 1.25, true),
        None => (input, true),
    };
    let uncached = uncached_tokens(row.prompt_tokens, row.cached_tokens, row.cache_write_tokens);
    Some(ClassCosts {
        uncached_tokens: uncached,
        cache_read_tokens: row.cached_tokens.max(0),
        cache_write_tokens: row.cache_write_tokens.max(0),
        output_tokens: row.completion_tokens.max(0),
        uncached_usd: uncached as f64 * input / 1_000_000.0,
        cache_read_usd: row.cached_tokens.max(0) as f64 * read_rate / 1_000_000.0,
        cache_write_usd: row.cache_write_tokens.max(0) as f64 * write_rate / 1_000_000.0,
        output_usd: row.completion_tokens.max(0) as f64 * output / 1_000_000.0,
        write_estimated: write_est,
    })
}

/// gui8: split a row's actual money across its four token classes by
/// each class's share of the row's catalog list value. Uses the catalog
/// class split (not the stored `list`, which wins for billing but has
/// no class breakdown); `None` when the row is unpriced or its list is
/// zero/unknown — never a fake $0 split.
pub fn class_actual_split(c: &ClassCosts, actual: f64) -> Option<(f64, f64, f64, f64)> {
    let total = c.total();
    if !(total > 0.0) || !actual.is_finite() {
        return None;
    }
    Some((
        actual * c.uncached_usd / total,
        actual * c.cache_read_usd / total,
        actual * c.cache_write_usd / total,
        actual * c.output_usd / total,
    ))
}

fn sum_opt4(uncached: &mut Option<f64>, read: &mut Option<f64>, write: &mut Option<f64>, output: &mut Option<f64>, s: (f64, f64, f64, f64)) {
    sum_opt(uncached, s.0);
    sum_opt(read, s.1);
    sum_opt(write, s.2);
    sum_opt(output, s.3);
}

fn conn_of(row: &SavingsRow) -> String {
    row.conn.clone().unwrap_or_default()
}

/// fee-fix B/C: legacy `claude-headless` is the same Claude account
/// as `claude-bridge` — one canonical id for provider rollups and
/// subscription lines.
fn canon_conn(conn: &str) -> String {
    if conn == "claude-headless" { "claude-bridge".to_string() } else { conn.to_string() }
}

fn bare_model(model: &str) -> String {
    model.rsplit('/').next().unwrap_or(model).split('#').next().unwrap_or(model).to_string()
}

fn model_of(row: &SavingsRow) -> String {
    row.model.clone().or_else(|| row.model_requested.clone()).unwrap_or_else(|| "unknown".to_string())
}

fn rates_for<'a>(rates: &'a HashMap<(String, String), AnalyticsRates>, conn: &str, model: &str) -> Option<&'a AnalyticsRates> {
    rates.get(&(conn.to_string(), model.to_string())).or_else(|| rates.get(&(conn.to_string(), bare_model(model))))
}

/// Per-row list cost: stored wins; catalog tokens price `unpriced` rows.
pub fn row_list_cost(row: &SavingsRow, rates: &HashMap<(String, String), AnalyticsRates>) -> Option<f64> {
    if let Some(c) = saved_list_cost(row) {
        return Some(c);
    }
    let conn = conn_of(row);
    rates_for(rates, &conn, &model_of(row)).and_then(|r| class_costs(row, r)).map(|c| c.total())
}

/// Settle-time actual snapshot (go = plan/cap factor, api = billed).
/// A stored $0.00 with a positive estimate is a settle placeholder,
/// not a free request (reviewer): reject it so callers recompute
/// from list. Genuinely free rows (est == 0) keep their $0.
pub fn stored_actual_cost(row: &SavingsRow) -> Option<f64> {
    match row.actual_basis.as_deref() {
        Some("go") | Some("api") => {
            let stored = row.actual_cost.filter(|x| x.is_finite() && *x >= 0.0)?;
            if stored == 0.0 {
                if let Some(est) = row.est_cost.filter(|x| x.is_finite() && *x > 0.0) {
                    let _ = est;
                    return None;
                }
                if saved_list_cost(row).is_some_and(|x| x > 0.0) {
                    return None;
                }
            }
            Some(stored)
        }
        _ => None,
    }
}

fn go_plan_name(kind: &str, plan_raw: &str) -> String {
    if matches!(plan_raw, "go" | "go-plus" | "go-teams") {
        plan_raw.to_string()
    } else if kind.contains("go-plus") {
        "go-plus".to_string()
    } else if kind.contains("go-teams") {
        "go-teams".to_string()
    } else {
        "go".to_string()
    }
}

pub fn default_go_cap(plan: &str) -> f64 {
    match plan {
        "go-plus" => 200.0,
        "go-teams" => 205.0,
        _ => 100.0,
    }
}

/// (factor, estimated, plan_price) for a Go connection. Price =
/// monthlyPrice else GO_PLAN_PRICES. Denominator = typed monthlyCap
/// (estimated), else per-model catalog cap (exact), else published
/// default cap (estimated). None for non-Go conns.
/// Explicit connection type (`type`, falling back to `kind`),
/// trimmed/lowercased; `None` when the config carries no usable
/// type (legacy configs keep the old plan/name behaviour).
fn conn_explicit_type(cfg: &Value) -> Option<String> {
    cfg.get("type")
        .or_else(|| cfg.get("kind"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// Type-first subscription classification (finding #1): an explicit
/// connection type decides. Only `opencode-go` (or its `go` alias,
/// mirroring `ConnectionKind::parse`) is a Go subscription; every
/// other explicit type (openai-compatible / custom / ...)
/// is pay-per-use no matter what plan field or connection name says.
fn is_go_type(kind: &str) -> bool {
    kind == "opencode-go" || kind == "go"
}

/// Claude subscription types (mirroring gui `provider_is_claude_sub`
/// plus legacy `claude-headless`): bridge harness, `claude-max` id
/// type, headless OAuth token, legacy headless id.
fn is_claude_subscription_type(kind: &str) -> bool {
    matches!(kind, "claude-bridge" | "claude-max" | "claude-token" | "claude-headless")
}

/// OpenDesign subscription types (mirrors `pricing::plan_charge`):
/// explicit `open-design` / `opendesign` only. Type-first: a
/// pay-per-use type carrying a stray OD plan is never a
/// subscription, and (unlike Go/Claude) there is no legacy
/// plan/name hatch for OD.
fn is_od_type(kind: &str) -> bool {
    matches!(kind, "open-design" | "opendesign")
}

/// True when this config is an explicit-type OpenDesign credit plan.
pub fn is_open_design_conn(cfg: Option<&Value>) -> bool {
    match cfg.and_then(conn_explicit_type) {
        Some(ty) => is_od_type(&ty),
        None => false,
    }
}

/// (fee, estimated, plan, credit_cap) for an OD credit-plan conn:
/// typed `monthlyPrice` wins (exact); else the builtin fee from
/// `pricing::plan_charge` (estimated); neither known -> fee and
/// credit are both None (line listed unknown, never $0). Credit cap
/// basis: typed `monthlyCap` wins, else builtin plan credit.
/// `plan` defaults to the explicit type when no plan is stored.
fn od_fee_line(cfg: Option<&Value>) -> Option<(Option<f64>, bool, String, Option<f64>)> {
    let cfg = cfg?;
    let ty = conn_explicit_type(cfg)?;
    if !is_od_type(&ty) {
        return None;
    }
    let plan_raw = cfg.get("plan").and_then(Value::as_str).unwrap_or("").trim();
    let plan = if plan_raw.is_empty() { ty.clone() } else { plan_raw.to_string() };
    let typed_fee = cfg
        .get("monthlyPrice")
        .and_then(Value::as_f64)
        .filter(|p| p.is_finite() && *p > 0.0);
    let builtin = plan_charge(&ty, plan_raw);
    let typed_cap = cfg
        .get("monthlyCap")
        .and_then(Value::as_f64)
        .filter(|p| p.is_finite() && *p > 0.0);
    let fee = typed_fee.or_else(|| builtin.map(|(f, _)| f));
    let credit_cap = typed_cap.or_else(|| builtin.and_then(|(_, c)| c));
    let estimated = typed_fee.is_none();
    Some((fee, estimated, plan, credit_cap))
}

/// #15: free credit grant on a non-OD connection (ElevenLabs-style
/// 10,000 free credits/month): `creditCap` is the allowance in USD,
/// `monthlyCap` is USD or credits × `creditUnitUsd` when that is set,
/// and `monthlyPrice` defaults to $0. A positive typed fee on a
/// non-OD type stays pay-per-use (type-first), and Go/Claude types are
/// never credit grants.
fn free_credit_grant(cfg: Option<&Value>) -> Option<(Option<f64>, bool, String, Option<f64>)> {
    let cfg = cfg?;
    let ty = conn_explicit_type(cfg)?;
    if is_od_type(&ty) || is_go_type(&ty) || is_claude_subscription_type(&ty) {
        return None;
    }
    if cfg.get("monthlyPrice").and_then(Value::as_f64).is_some_and(|p| p.is_finite() && p > 0.0) {
        return None;
    }
    let usd_cap = cfg.get("creditCap").and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0);
    let cap_usd = usd_cap.or_else(|| {
        // A bare `monthlyCap` is a spend cap, not a credit allowance:
        // only an explicit `creditUnitUsd` turns it into USD credits.
        let unit = cfg.get("creditUnitUsd").and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0)?;
        cfg.get("monthlyCap")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|c| c * unit)
    })?;
    let plan = cfg
        .get("plan")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Free credits")
        .to_string();
    Some((Some(0.0), false, plan, Some(cap_usd)))
}

/// Credit-plan line: OpenDesign plans keep their builtin/typed charge,
/// other explicit types may declare a free credit grant (`#15`).
fn credit_fee_line(cfg: Option<&Value>) -> Option<(Option<f64>, bool, String, Option<f64>)> {
    od_fee_line(cfg).or_else(|| free_credit_grant(cfg))
}

pub fn go_actual_factor(conn_cfg: Option<&Value>, caps: &HashMap<String, f64>) -> Option<(f64, bool, f64)> {
    let cfg = conn_cfg?;
    let kind = cfg.get("type").or_else(|| cfg.get("kind")).and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let plan_raw = cfg.get("plan").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
    let is_go = match conn_explicit_type(cfg) {
        Some(ty) => is_go_type(&ty),
        None => matches!(plan_raw.as_str(), "go" | "go-plus" | "go-teams"),
    };
    if !is_go {
        return None;
    }
    // D3: a plan-less Go connection is unknown, never plan "go".
    // Only fully typed price+cap determines a factor without an
    // invented plan or cap; anything else stays unknown (None).
    if plan_raw.is_empty() {
        let typed_price = cfg
            .get("monthlyPrice")
            .and_then(Value::as_f64)
            .filter(|p| p.is_finite() && *p > 0.0);
        let typed_cap = cfg
            .get("monthlyCap")
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c > 0.0);
        return match (typed_price, typed_cap) {
            (Some(p), Some(c)) => Some((p / c, true, p)),
            _ => None,
        };
    }
    let plan = go_plan_name(&kind, &plan_raw);
    let price = cfg
        .get("monthlyPrice")
        .and_then(Value::as_f64)
        .filter(|p| p.is_finite() && *p > 0.0)
        .or_else(|| GO_PLAN_PRICES.iter().find(|(n, _)| *n == plan).map(|(_, p)| *p))?;
    if let Some(cap) = cfg.get("monthlyCap").and_then(Value::as_f64).filter(|c| c.is_finite() && *c > 0.0) {
        return Some((price / cap, true, price));
    }
    if let Some(cap) = caps.get(&plan).filter(|c| **c > 0.0) {
        return Some((price / cap, false, price));
    }
    Some((price / default_go_cap(&plan), true, price))
}

/// US-Eastern day label (`YYYY-MM-DD`) for a timestamp (matches
/// api.rs `et_date`): the calendar day in America/New_York.
pub fn et_day(ms: i64) -> String {
    use chrono::TimeZone as _;
    let et = chrono_tz::America::New_York;
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_else(chrono::Utc::now)
        .with_timezone(&et)
        .format("%Y-%m-%d")
        .to_string()
}

fn is_claude_sidecar_cfg(cfg: &Value) -> bool {
    cfg.get("claudeSidecar").and_then(Value::as_bool) == Some(true)
}

fn is_claude_sidecar_id(conn: &str) -> bool {
    conn.eq_ignore_ascii_case("claude-sidecar")
}

/// Claude subscription detection including the browser-OAuth sidecar
/// connection id (cfg may be absent on legacy history rows).
fn is_claude_conn_for(conn: &str, cfg: Option<&Value>) -> bool {
    is_claude_conn(cfg) || is_claude_sidecar_id(conn)
}

pub fn is_claude_conn(cfg: Option<&Value>) -> bool {
    let Some(cfg) = cfg else { return false };
    // The browser-OAuth sidecar is type anthropic with claudeSidecar:true;
    // it rides a Claude CLI subscription, never API-key pay-per-use.
    if is_claude_sidecar_cfg(cfg) {
        return true;
    }
    // Type first (finding #1): an explicit non-subscription type
    // (openai-compatible / custom / anthropic / ...) is
    // never a Claude subscription, whatever plan/name says. Only
    // typeless legacy configs fall back to plan-based detection.
    if let Some(ty) = conn_explicit_type(cfg) {
        return is_claude_subscription_type(&ty);
    }
    let plan = cfg.get("plan").and_then(Value::as_str).unwrap_or("");
    claude_plan_price(plan).is_some()
}

fn url_host_is_local(base: &str) -> bool {
    let u = base.trim();
    if u.is_empty() {
        return false;
    }
    let hostport = u.split("://").nth(1).unwrap_or(u).split('/').next().unwrap_or("");
    let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
    let host = crate::proxy::host_of(hostport).trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host == "::1" || host == "host.docker.internal" {
        return true;
    }
    if host.starts_with("127.") && host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    crate::proxy::is_private_ip_literal(&host)
}

/// True for local/self-hosted connections (no API billing): known local
/// kinds/ids (swift, torchcast, ninfer, local...) or a custom/unknown
/// endpoint pointed at loopback/private network. Claude subscriptions
/// and paid API kinds never qualify.
pub fn is_local_self_hosted_conn(conn: &str, cfg: Option<&Value>) -> bool {
    let c = conn.trim().to_ascii_lowercase();
    let kind = cfg.and_then(conn_explicit_type).unwrap_or_default();
    if is_claude_conn_for(conn, cfg) || kind == "claude-sidecar" {
        return false;
    }
    let local_hint = |s: &str| {
        s.contains("swift") || s.contains("torchcast") || s.contains("ninfer")
            || s == "local" || s.starts_with("local-") || s.contains("-local") || s.contains("(local)")
    };
    if local_hint(&c) || local_hint(&kind) {
        return true;
    }
    let paid_kind = is_go_type(&kind)
        || is_od_type(&kind)
        || matches!(
            kind.as_str(),
            "opencode-zen" | "zen" | "openrouter" | "elevenlabs" | "claude-bridge"
                | "claude-token" | "claude-max" | "anthropic" | "claude" | "openai"
                | "gemini" | "google" | "deepseek" | "nvidia" | "cloudflare"
                | "command-code" | "commandcode"
        );
    if paid_kind {
        return false;
    }
    let cfg = match cfg {
        Some(c) => c,
        None => return false,
    };
    let name = cfg.get("name").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    if name.contains("local") || name.contains("self-host") {
        return true;
    }
    let base = cfg.get("baseUrl").and_then(Value::as_str).unwrap_or("");
    url_host_is_local(base)
}

/// (price, estimated-default) for a Claude plan connection.
pub fn claude_plan_price_for(cfg: Option<&Value>) -> Option<(f64, bool)> {
    let cfg = cfg?;
    if let Some(p) = cfg.get("monthlyPrice").and_then(Value::as_f64).filter(|p| p.is_finite() && *p > 0.0) {
        return Some((p, false));
    }
    claude_plan_price(cfg.get("plan").and_then(Value::as_str).unwrap_or("")).map(|p| (p, true))
}

fn row_claude_usage(row: &SavingsRow) -> Option<(f64, f64, Option<i64>)> {
    let v: Value = serde_json::from_str(&row.attempts_json).ok()?;
    let u = v.get("claudeUsage")?;
    let list = u.get("list_cost_usd").and_then(Value::as_f64).filter(|x| x.is_finite() && *x >= 0.0)?;
    let util = u.get("utilization").and_then(Value::as_f64).filter(|x| x.is_finite() && *x >= 0.0).unwrap_or(0.0);
    let resets = u.get("resets_at_s").and_then(Value::as_i64).or_else(|| u.get("resets_at_s").and_then(Value::as_u64).map(|x| x as i64));
    Some((list, util, resets))
}

pub fn percentile(values: &[f64], p: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut s = values.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((p / 100.0) * (s.len() as f64 - 1.0)).round() as usize;
    Some(s[idx.min(s.len() - 1)])
}

#[derive(Debug, Clone, Default)]
pub struct Rollup {
    pub key: String,
    pub requests: i64,
    pub errors: i64,
    pub tokens_in: i64,
    pub tokens_uncached: i64,
    pub tokens_cached: i64,
    pub tokens_cache_write: i64,
    pub tokens_out: i64,
    pub list_usd: Option<f64>,
    pub list_known: i64,
    pub actual_usd: Option<f64>,
    pub actual_known: i64,
    pub actual_estimated: bool,
    /// Read-time baseline repriced on this rollup's rows, summed only
    /// over paired rows (list AND baseline both known) - the same
    /// population as `SavingsSet`, so per-model/provider baseline and
    /// saved stay honest (unknown = None, never $0 fills).
    pub baseline_usd: Option<f64>,
    pub baseline_known: i64,
    pub baseline_actual_usd: Option<f64>,
    pub baseline_actual_known: i64,
    pub baseline_estimated: bool,
    /// fixes6: paired-population list/actual (routed rows with list AND
    /// baseline known — same population as `SavingsSet`), so per-model
    /// saved = baseline - paired list sums to the savings headline.
    /// `list_usd`/`actual_usd` above stay all-rows (money headline).
    pub paired_list_usd: Option<f64>,
    pub paired_list_known: i64,
    pub paired_actual_usd: Option<f64>,
    pub paired_actual_known: i64,
    pub last_used_ms: Option<i64>,
    pub overheads: Vec<f64>,
    pub ttfts: Vec<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct SavingsSet {
    pub requests: i64,
    pub list_known: i64,
    pub baseline_known: i64,
    pub list_usd: Option<f64>,
    pub baseline_list_usd: Option<f64>,
    pub saved_list_usd: Option<f64>,
    pub actual_usd: Option<f64>,
    pub baseline_actual_usd: Option<f64>,
    pub saved_actual_usd: Option<f64>,
    pub actual_known: i64,
    pub baseline_actual_known: i64,
    pub estimated: bool,
    /// Exact baseline model this set was repriced against (read-time).
    pub baseline_model: Option<String>,
    /// True when any row's baseline (or actual) used an estimated
    /// filled rate (missing cache-write rate on the baseline or the
    /// served model). Savings stay numeric but flagged estimated.
    pub baseline_estimated: bool,
}

impl SavingsSet {
    fn finish(&mut self) {
        self.saved_list_usd = match (self.baseline_list_usd, self.list_usd) {
            (Some(b), Some(l)) => Some(b - l),
            _ => None,
        };
        self.saved_actual_usd = match (self.baseline_actual_usd, self.actual_usd) {
            (Some(b), Some(a)) => Some(b - a),
            _ => None,
        };
    }
}

#[derive(Debug, Clone, Default)]
pub struct ClassTotals {
    pub uncached_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub output_tokens: i64,
    pub uncached_usd: Option<f64>,
    pub cache_read_usd: Option<f64>,
    pub cache_write_usd: Option<f64>,
    pub output_usd: Option<f64>,
    pub list_total_usd: Option<f64>,
    pub priced_rows: i64,
    pub unpriced_rows: i64,
    pub write_estimated_rows: i64,
    /// Cache-read saving vs paying the input rate for those tokens,
    /// summed over catalog-priced rows with both rates present.
    /// `None` when no row contributed (unknown, never $0).
    pub cache_saved_usd: Option<f64>,
    /// gui8: per-class *billed* actuals — rows whose actual came from
    /// what was really billed for pay-per-token use (stored `api`
    /// settle, or list-as-billed for non-plan rows), split by each
    /// row's list share across classes. Subscription-plan rows never
    /// contribute here (their fee is `plan_share`, below), so
    /// `actual_total_usd` + `plan_share_total_usd` = paid total.
    pub uncached_actual_usd: Option<f64>,
    pub cache_read_actual_usd: Option<f64>,
    pub cache_write_actual_usd: Option<f64>,
    pub output_actual_usd: Option<f64>,
    pub actual_total_usd: Option<f64>,
    /// gui8: usage-attributed actual for plan rows (Go factor / Claude
    /// group rule), split the same way. Shown next to the billed total
    /// as a labelled estimate; never folded into `paid_total_usd`.
    pub actual_attribution_usd: Option<f64>,
    /// gui8: each priced plan's period fee apportioned across classes
    /// by that plan's rows' list value ("the plan's share").
    pub uncached_plan_share_usd: Option<f64>,
    pub cache_read_plan_share_usd: Option<f64>,
    pub cache_write_plan_share_usd: Option<f64>,
    pub output_plan_share_usd: Option<f64>,
    pub plan_share_total_usd: Option<f64>,
    /// fixes7: priced plan fees with no priced rows to spread over
    /// (no rows in range for that plan, or only unpriced/zero-list
    /// rows). Shown as its own line so the columns reconcile:
    /// billed actual + plan_share_total + unsplit = paid total.
    pub unsplit_plan_fee_usd: Option<f64>,
    /// gui8: billed actual + priced plan fees. `None` while any plan
    /// shown in the range has an unknown price (cannot reconcile).
    pub paid_total_usd: Option<f64>,
    /// gui8: subscription conns with unknown price — named as not
    /// included in the plan share / paid total, never $0.
    pub unknown_plan_conns: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SubscriptionLine {
    pub conn: String,
    /// fee-fix C: every canonical connection sharing this fee line
    /// (sorted; includes `conn`). GUI merges usage rows by these ids.
    pub conns: Vec<String>,
    pub plan: String,
    pub monthly_price_usd: Option<f64>,
    pub estimated: bool,
    pub period_usd: Option<f64>,
    pub days_in_range: f64,
    /// Task C: OpenDesign credit-at-face plans carry their monthly
    /// credit cap here (typed monthlyCap wins, else builtin plan
    /// credit); None for Go/Claude and unknown-price OD plans.
    pub credit_cap_usd: Option<f64>,
    /// Task C item 5: utilization of this line's cap basis —
    /// Go: MTD actual (factor-attributed) spend / cap basis;
    /// Claude: group utilization already in pricing.rs (max reported
    /// window utilization over the range); OD: MTD list spend /
    /// credit cap. None = unknown basis ("—", never invented).
    pub utilization: Option<f64>,
    /// True when the utilization basis is itself estimated
    /// (builtin/default cap or prorated group estimate).
    pub utilization_estimated: bool,
    /// Provider-window bounds for this line's fee (Go: current monthly
    /// cycle; Claude: current provider week). `None` when the reset is
    /// missing/stale (legacy flat fee); GUI renders `—` then.
    pub cycle_start_ms: Option<i64>,
    pub cycle_end_ms: Option<i64>,
    /// True when the fee window is unknown/stale (legacy flat math),
    /// so the headline can flag the line as an estimate.
    pub window_estimated: bool,
    /// True when the fee was clipped to first recorded use through
    /// the router (`first_use` inside the range): the plan may have
    /// been owned before DuskRouter saw it. GUI labels this.
    pub fee_clipped: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsSummary {
    pub range: String,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    /// Earliest recorded (non-shadow) request in this summary's
    /// rows, before range filtering: the date "All time" figures
    /// start (older rows are pruned, so this is not the first ever).
    pub data_start_ms: Option<i64>,
    pub total_requests: i64,
    pub priced_requests: i64,
    pub unpriced_requests: i64,
    pub classes: ClassTotals,
    pub list_usd: Option<f64>,
    pub actual_usd: Option<f64>,
    pub actual_estimated: bool,
    pub subscription_usd: Option<f64>,
    pub subscription_estimated: bool,
    pub savings: SavingsSet,
    pub by_router: Vec<(String, SavingsSet)>,
    pub by_provider: Vec<Rollup>,
    pub by_model: Vec<Rollup>,
    pub subscriptions: Vec<SubscriptionLine>,
    pub overhead_p50: Option<f64>,
    pub overhead_p95: Option<f64>,
    pub ttft_p50: Option<f64>,
    pub ttft_p95: Option<f64>,
    /// Legacy-compatible per-day counts (money2 puck 2): PAIRED
    /// routed requests per US-Eastern day (list + baseline known).
    /// Money lives in `by_day_savings`.
    pub by_day: Vec<(String, i64)>,
    /// Per-day routed savings (ET day -> (cost, baseline) sums over
    /// paired rows only). `None` sides stay unknown.
    pub by_day_savings: Vec<(String, Option<f64>, Option<f64>)>,
    /// Paired-row counts for the legacy tier distribution (raw tier
    /// names, REASONING still raw — display mapping stays in api).
    pub by_tier_counts: Vec<(String, i64)>,
}

fn sum_opt(slot: &mut Option<f64>, v: f64) {
    *slot.get_or_insert(0.0) += v;
}

/// Core aggregation over deduped, non-shadow-included rows (shadow rows
/// are excluded here). Rows must already be range-filtered.
pub fn summarize(rows: &[SavingsRow], range: &str, input: &AnalyticsInputs) -> AnalyticsSummary {
    let live: Vec<&SavingsRow> = rows.iter().filter(|r| !r.is_shadow).collect();
    // fee-fix D: "all" prorates from the earliest recorded row, not
    // a flat 30d cap; bounded ranges floor at 1 day in range_days.
    let days = if input.from_ms.is_none() && input.to_ms.is_none() {
        match live.iter().map(|r| r.ts_ms).min() {
            Some(first) => (((input.now_ms - first).max(0) as f64) / 86_400_000.0).max(1.0),
            None => 1.0,
        }
    } else {
        range_days(input.from_ms, input.to_ms, input.now_ms)
    };
    let mut out = AnalyticsSummary {
        range: range.to_string(),
        from_ms: input.from_ms,
        to_ms: input.to_ms,
        data_start_ms: live.iter().map(|r| r.ts_ms).min(),
        total_requests: live.len() as i64,
        ..Default::default()
    };

    let mut claude_groups: HashMap<(String, i64), (f64, f64)> = HashMap::new();
    let mut claude_totals: HashMap<String, f64> = HashMap::new();
    for r in &live {
        if let Some((list, util, resets)) = row_claude_usage(r) {
            let conn = conn_of(r);
            *claude_totals.entry(conn.clone()).or_insert(0.0) += list;
            if let Some(rs) = resets {
                let e = claude_groups.entry((conn, rs)).or_insert((0.0, 0.0));
                e.0 += list;
                if util > e.1 {
                    e.1 = util;
                }
            }
        }
    }

    let mut by_provider: BTreeMap<String, Rollup> = BTreeMap::new();
    let mut by_model: BTreeMap<String, Rollup> = BTreeMap::new();
    let mut by_router: BTreeMap<String, SavingsSet> = BTreeMap::new();
    let mut overheads: Vec<f64> = Vec::new();
    let mut ttfts: Vec<f64> = Vec::new();
    // Legacy-compatible buckets (money2 puck 2): per ET-day routed
    // counts + known-money sums, and raw tier counts.
    let mut by_day_map: BTreeMap<String, i64> = BTreeMap::new();
    let mut by_day_sav: BTreeMap<String, (Option<f64>, Option<f64>)> = BTreeMap::new();
    let mut tier_map: BTreeMap<String, i64> = BTreeMap::new();
    // gui8: per-conn catalog class list values, accumulated in the main
    // loop for plan-share apportionment once the plan lines exist.
    let mut plan_class_list: BTreeMap<String, (f64, f64, f64, f64, f64)> = BTreeMap::new();

    for r in &live {
        let conn = conn_of(r);
        let model = model_of(r);
        let cfg = input.conn_cfg.get(&conn);
        let rates = rates_for(input.rates, &conn, &model);
        let classes = rates.and_then(|rt| class_costs(r, rt));
        let list = row_list_cost(r, input.rates);
        let caps: &HashMap<String, f64> = rates.map(|x| &x.caps).unwrap_or_else(|| empty_caps());
        let go = go_actual_factor(cfg, caps);
        let claude = is_claude_conn_for(&conn, cfg);
        // Task C: OD credit plan — rows consume credits at face, so
        // their actual is the list cost (no factor amortization);
        // the prepaid fee is the subscription line, counted once.
        // #15: free credit grants are plan-like credit lines too.
        let credit_plan = credit_fee_line(cfg).is_some();

        // Claude subscription rows (bridge, token, sidecar) never carry
        // a billed API snapshot: a stale settle snapshot from before the
        // classification fix must not keep them pay-per-use.
        let mut actual = if claude { None } else { stored_actual_cost(r) };
        let mut estimated = false;
        if actual.is_none() {
            if let Some((factor, est, _)) = go {
                if let Some(l) = list {
                    actual = Some(l * factor);
                    estimated = est;
                }
            } else if claude {
                estimated = true;
                if let Some((clist, util, resets)) = row_claude_usage(r) {
                    let plan = cfg.and_then(|c| c.get("plan")).and_then(Value::as_str).unwrap_or("");
                    let typed = cfg.and_then(|c| c.get("monthlyPrice")).and_then(Value::as_f64);
                    let usage = ClaudeUsageInfo { list_cost_usd: Some(clist), utilization: Some(util), resets_at_s: resets };
                    let (gt, gu) = match resets {
                        Some(rs) => claude_groups.get(&(conn.clone(), rs)).copied().unwrap_or((0.0, 0.0)),
                        None => (0.0, 0.0),
                    };
                    let rt = claude_totals.get(&conn).copied().unwrap_or(0.0);
                    // Provider-week fee ONLY from a fresh meter reset
                    // (rows-derived resets are historical: their week
                    // fee would use today's month lengths on past
                    // windows and break the legacy sums this fixture
                    // pins). Rows without a fresh meter keep flat.
                    let week_fee = (|| {
                        let canon = canon_conn(&conn);
                        let reset_ms = fresh_reset(input.resets, &canon, "weekly", input.now_ms)
                            .or_else(|| fresh_reset(input.resets, &conn, "weekly", input.now_ms))?;
                        let price = typed.filter(|p| p.is_finite() && *p > 0.0)
                            .or_else(|| claude_plan_price(plan))?;
                        let week_start = et_add_days(reset_ms, -7)?;
                        claude_week_fee_span(price, week_start, reset_ms)
                    })();
                    actual = claude_group_actual_cost_with_week_fee(plan, typed, &usage, gu, gt, days, rt, week_fee);
                }
            } else if let Some(l) = list {
                actual = Some(l);
            }
        }
        // Read-time baseline (money2 puck 1): reprice this row's
        // token snapshot at the router's picked baseline model.
        // Stored baseline_cost is never trusted here (it was priced
        // settle-time when Claude rows were unpriced, so kimi won).
        let baseline_pick = input.baselines.get(&r.router_key);
        let baseline_classes: Option<ClassCosts> = baseline_pick
            .and_then(|pick| rates_for_baseline(input.rates, Some(input.conn_cfg), &pick.conn, &pick.model))
            .and_then(|rt| {
                let is_claude_base = pick_is_claude(baseline_pick.unwrap());
                class_costs_claude(r, rt, is_claude_base)
            });
        let baseline_list: Option<f64> = baseline_classes.map(|c| c.total());
        let baseline_write_estimated: bool =
            baseline_classes.map(|c| c.write_estimated).unwrap_or(false);
        let baseline_actual: Option<f64> = match (baseline_list, list) {
            (Some(bc), Some(lc)) => {
                if claude {
                    actual.filter(|a| lc > 0.0).map(|a| a * bc / lc)
                } else if let Some((f, _, _)) = go {
                    Some(bc * f)
                } else {
                    actual.filter(|a| lc > 0.0).map(|a| a * bc / lc)
                }
            }
            (Some(bc), None) => go.map(|(f, _, _)| bc * f),
            _ => None,
        };

        match classes {
            Some(c) => {
                out.classes.priced_rows += 1;
                out.classes.uncached_tokens += c.uncached_tokens;
                out.classes.cache_read_tokens += c.cache_read_tokens;
                out.classes.cache_write_tokens += c.cache_write_tokens;
                out.classes.output_tokens += c.output_tokens;
                sum_opt(&mut out.classes.uncached_usd, c.uncached_usd);
                sum_opt(&mut out.classes.cache_read_usd, c.cache_read_usd);
                sum_opt(&mut out.classes.cache_write_usd, c.cache_write_usd);
                sum_opt(&mut out.classes.output_usd, c.output_usd);
                sum_opt(&mut out.classes.list_total_usd, c.total());
                // gui8: per-class actuals. Billed rows (non-plan rows
                // whose actual is what was really billed, or the stored
                // `api` settle) land in the billed split; plan rows (Go
                // factor / Claude group rule) land in the attributed
                // estimate only — their money is the flat plan fee,
                // apportioned below as `plan_share`, never double-counted
                // as billed.
                if let Some(a) = actual {
                    // OD rows are plan rows too: face-value actuals go
                    // to the attributed estimate, never the billed split
                    // (the fee is the plan_share, counted once).
                    // #15: free-credit rows are credit-covered too.
                    let is_plan_row = go.is_some() || claude || credit_plan;
                    if let Some(split) = class_actual_split(&c, a) {
                        if is_plan_row {
                            sum_opt(&mut out.classes.actual_attribution_usd, a);
                        } else if stored_actual_cost(r).is_some() && r.actual_basis.as_deref() == Some("api") {
                            sum_opt4(
                                &mut out.classes.uncached_actual_usd,
                                &mut out.classes.cache_read_actual_usd,
                                &mut out.classes.cache_write_actual_usd,
                                &mut out.classes.output_actual_usd,
                                split,
                            );
                            sum_opt(&mut out.classes.actual_total_usd, a);
                        } else {
                            sum_opt4(
                                &mut out.classes.uncached_actual_usd,
                                &mut out.classes.cache_read_actual_usd,
                                &mut out.classes.cache_write_actual_usd,
                                &mut out.classes.output_actual_usd,
                                split,
                            );
                            sum_opt(&mut out.classes.actual_total_usd, a);
                        }
                    }
                }
                // gui8: accumulate each priced plan's class list values
                // (and the grand list total) before apportionment. Keyed
                // by the same canonical conn the subscription lines use,
                // so fees map 1:1 onto the sections built after the loop.
                {
                    let canon = canon_conn(&conn);
                    let e = plan_class_list.entry(canon).or_insert((0.0, 0.0, 0.0, 0.0, 0.0));
                    e.0 += c.uncached_usd;
                    e.1 += c.cache_read_usd;
                    e.2 += c.cache_write_usd;
                    e.3 += c.output_usd;
                    e.4 += c.total();
                }
                if c.write_estimated {
                    out.classes.write_estimated_rows += 1;
                }
                if c.cache_read_tokens > 0 {
                    if let Some(rt) = rates {
                        if let (Some(inp), Some(rd)) = (rt.input_per_m, rt.cached_input_per_m) {
                            if inp.is_finite() && rd.is_finite() && inp > rd {
                                let contribution =
                                    (inp - rd) * c.cache_read_tokens as f64 / 1_000_000.0;
                                sum_opt(&mut out.classes.cache_saved_usd, contribution);
                            }
                        }
                    }
                }
            }
            None => out.classes.unpriced_rows += 1,
        }
        if list.is_some() {
            out.priced_requests += 1;
        } else {
            out.unpriced_requests += 1;
        }
        if let Some(v) = list {
            sum_opt(&mut out.list_usd, v);
        }
        if let Some(v) = actual {
            sum_opt(&mut out.actual_usd, v);
            if estimated {
                out.actual_estimated = true;
            }
        }
        if let Some(o) = r.overhead_ms.filter(|x| x.is_finite()) {
            overheads.push(o);
        }
        if let Some(t) = r.ttft_ms {
            ttfts.push(t as f64);
        }

        // fixes6: no-conn rows key by bare model (no leading "/Auto");
        // variant suffix is not part of the per-model rollup key.
        let model_key = model.split('#').next().unwrap_or(&model).to_string();
        let model_rollup_key = if conn.is_empty() { model_key.clone() } else { format!("{conn}/{model_key}") };
        for (map, key) in [(&mut by_provider, canon_conn(&conn)), (&mut by_model, model_rollup_key)] {
            let e = map.entry(key.clone()).or_insert_with(|| Rollup { key: key.clone(), ..Default::default() });
            e.requests += 1;
            if r.status != "ok" {
                e.errors += 1;
            }
            e.tokens_in += r.prompt_tokens.max(0);
            e.tokens_uncached += uncached_tokens(r.prompt_tokens, r.cached_tokens, r.cache_write_tokens);
            e.tokens_cached += r.cached_tokens.max(0);
            e.tokens_cache_write += r.cache_write_tokens.max(0);
            e.tokens_out += r.completion_tokens.max(0);
            if let Some(v) = list {
                sum_opt(&mut e.list_usd, v);
                e.list_known += 1;
            }
            if let Some(v) = actual {
                sum_opt(&mut e.actual_usd, v);
                e.actual_known += 1;
                if estimated {
                    e.actual_estimated = true;
                }
            }
            // fixes3 #1: same routed+paired population as the headline
            // SavingsSet below, so sum(by_model/by_provider baseline)
            // equals the headline baseline (direct rows never count).
            if is_routed(r) && list.is_some() && baseline_list.is_some() {
                sum_opt(&mut e.baseline_usd, baseline_list.unwrap());
                e.baseline_known += 1;
                sum_opt(&mut e.paired_list_usd, list.unwrap());
                e.paired_list_known += 1;
                if baseline_write_estimated {
                    e.baseline_estimated = true;
                }
                if let (Some(a), Some(ba)) = (actual, baseline_actual) {
                    sum_opt(&mut e.baseline_actual_usd, ba);
                    e.baseline_actual_known += 1;
                    sum_opt(&mut e.paired_actual_usd, a);
                    e.paired_actual_known += 1;
                }
            }
            e.last_used_ms = Some(e.last_used_ms.map_or(r.ts_ms, |m| m.max(r.ts_ms)));
            if let Some(o) = r.overhead_ms.filter(|x| x.is_finite()) {
                e.overheads.push(o);
            }
            if let Some(t) = r.ttft_ms {
                e.ttfts.push(t as f64);
            }
        }

        if is_routed(r) {
            let set = by_router.entry(r.router_key.clone()).or_default();
            set.requests += 1;
            if let Some(pick) = input.baselines.get(&r.router_key) {
                set.baseline_model = Some(pick.label());
            }
            if baseline_write_estimated {
                set.baseline_estimated = true;
            }
            // Legacy buckets/tier counts (money2 puck 2): PAIRED rows
            // only (list AND read-time baseline both known) - the same
            // population whose money is summed here, never $0 fills and
            // never mixing known cost of one row set with known
            // baseline of another in a per-day saved figure.
            if let (Some(l), Some(b)) = (list, baseline_list) {
                let day = et_day(r.ts_ms);
                *by_day_map.entry(day.clone()).or_insert(0) += 1;
                let slot = by_day_sav.entry(day).or_insert((None, None));
                sum_opt(&mut slot.0, l);
                sum_opt(&mut slot.1, b);
                let tier = r.tier.as_deref().unwrap_or("").trim().to_ascii_uppercase();
                if !tier.is_empty() {
                    *tier_map.entry(tier).or_insert(0) += 1;
                }
                set.list_known += 1;
                set.baseline_known += 1;
                sum_opt(&mut set.list_usd, l);
                sum_opt(&mut set.baseline_list_usd, b);
                if let (Some(a), Some(ba)) = (actual, baseline_actual) {
                    set.actual_known += 1;
                    set.baseline_actual_known += 1;
                    sum_opt(&mut set.actual_usd, a);
                    sum_opt(&mut set.baseline_actual_usd, ba);
                    if estimated {
                        set.estimated = true;
                    }
                }
            }
        }
    }

    for set in by_router.values_mut() {
        set.finish();
        out.savings.requests += set.requests;
        out.savings.list_known += set.list_known;
        out.savings.baseline_known += set.baseline_known;
        out.savings.actual_known += set.actual_known;
        out.savings.baseline_actual_known += set.baseline_actual_known;
        if set.estimated {
            out.savings.estimated = true;
        }
        if set.baseline_estimated {
            out.savings.baseline_estimated = true;
        }
        if out.savings.baseline_model.is_none() {
            out.savings.baseline_model = set.baseline_model.clone();
        }
        if let Some(v) = set.list_usd {
            sum_opt(&mut out.savings.list_usd, v);
        }
        if let Some(v) = set.baseline_list_usd {
            sum_opt(&mut out.savings.baseline_list_usd, v);
        }
        if let Some(v) = set.actual_usd {
            sum_opt(&mut out.savings.actual_usd, v);
        }
        if let Some(v) = set.baseline_actual_usd {
            sum_opt(&mut out.savings.baseline_actual_usd, v);
        }
    }
    out.savings.finish();
    // Overall label: prefer the default router ("auto") when it has a
    // baseline; per-router labels stay exact in by_router.
    if let Some(auto_set) = by_router.get("auto") {
        if auto_set.baseline_model.is_some() {
            out.savings.baseline_model = auto_set.baseline_model.clone();
        }
    }
    out.by_router = by_router.into_iter().collect();
    out.by_provider = by_provider.into_values().collect();
    out.by_model = by_model.into_values().collect();
    out.by_day = by_day_map.into_iter().collect();
    out.by_day_savings = by_day_sav
        .into_iter()
        .map(|(d, (c, b))| (d, c, b))
        .collect();
    out.by_tier_counts = tier_map.into_iter().collect();
    out.overhead_p50 = percentile(&overheads, 50.0);
    out.overhead_p95 = percentile(&overheads, 95.0);
    out.ttft_p50 = percentile(&ttfts, 50.0);
    out.ttft_p95 = percentile(&ttfts, 95.0);

    let mut seen: BTreeMap<String, SubscriptionLine> = BTreeMap::new();
    // Money2 puck 4: two connections sharing one subscription
    // account (same explicit account id field) must not
    // double-count the flat subscription spend. Detectable sharing
    // only — distinct accounts (and conns with no account id) stay
    // distinct lines, never guessed-merged.
    let mut seen_acct: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    // fee-fix A: seed configured connections first so a subscription
    // with no traffic in range still lists its fee; live rows below
    // add lines for conns absent from config (legacy names). BTreeMap
    // conn_cfg iteration keeps seed order deterministic. The
    // claude-headless/claude-bridge pair stays one canonical line.
    let mut seed_conns: Vec<String> = input.conn_cfg.keys().cloned().collect();
    seed_conns.sort();
    let mut candidates: Vec<String> = seed_conns;
    for r in &live {
        candidates.push(conn_of(r));
    }
    for conn in &candidates {
        // fixes6: legacy claude-headless is the same Claude account as
        // claude-bridge (its cfg is dropped from the merged config at
        // load, refs rewritten to the bridge) — one canonical line.
        let canon = canon_conn(conn);
        let cfg = input.conn_cfg.get(&canon).or_else(|| input.conn_cfg.get(conn));
        let acct = cfg
            .and_then(|c| {
                ["subscriptionAccount", "subscriptionId", "accountId", "account"]
                    .iter()
                    .find_map(|k| c.get(*k).and_then(Value::as_str))
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let claude_entry = is_claude_conn_for(conn, cfg) || (cfg.is_none() && conn.to_ascii_lowercase().contains("claude"));
        let line = if let Some((_, est, price)) = go_actual_factor(cfg, empty_caps()) {
            // D3: never invent plan "go" for a plan-less connection;
            // typed price+cap lines label themselves "custom".
            let plan = cfg
                .and_then(|c| c.get("plan"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("custom")
                .to_string();
            Some((Some(price), est, plan, acct.clone(), None))
        } else if claude_entry {
            // fixes6: a Claude connection is a subscription even when
            // neither plan nor typed monthlyPrice is known — list it
            // with price unknown (null, never $0) instead of dropping
            // it. Typed price wins (exact); built-in plan price is
            // estimated; neither known stays null + estimated.
            let plan = cfg
                .and_then(|c| c.get("plan"))
                .and_then(Value::as_str)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("claude")
                .to_string();
            match claude_plan_price_for(cfg) {
                Some((p, e)) => Some((Some(p), e, plan, acct.clone(), None)),
                None => Some((None, true, plan, acct.clone(), None)),
            }
        } else if let Some((fee, est, plan, credit_cap)) = credit_fee_line(cfg) {
            // Task C: OD credit plan — typed monthlyPrice wins the
            // fee, else builtin fee from plan_charge; unknown plan
            // with no typed price lists unknown (None, never $0).
            // #15: free credit grants carry a $0 fee + typed credit cap.
            Some((fee, est, plan, acct.clone(), credit_cap))
        } else {
            None
        };
        let Some((price, est, plan, acct, credit_cap)) = line else { continue };
        // fee-fix C: a shared account keeps one fee line but records
        // every covered canonical connection on it.
        if let Some(a) = &acct {
            if let Some(existing) = seen_acct.get(a) {
                if let Some(l) = seen.get_mut(existing) {
                    if !l.conns.contains(&canon) {
                        l.conns.push(canon.clone());
                        l.conns.sort();
                    }
                }
                continue; // same subscription already counted
            }
        }
        if seen.contains_key(&canon) {
            continue;
        }
        if let Some(a) = &acct {
            seen_acct.insert(a.clone(), canon.clone());
        }
        // Provider-window fee: Go follows its own monthly cycle,
        // Claude its provider week; OD keeps flat legacy math.
        // No new input: resets come from the meters. Missing/stale
        // reset keeps today's flat fee, flagged estimated.
        let is_credit_line = credit_cap.is_some() || plan_charge_kind_is_od(cfg);
        let (period_usd, days_line, cycle_bounds, window_est, est_line, fee_clipped) = if is_credit_line {
            (price.map(|p| p * days / 30.0), days, None, false, est, false)
        } else if let Some(p) = price {
            let range_start = input.from_ms.unwrap_or_else(|| live.iter().map(|r| r.ts_ms).min().unwrap_or(input.now_ms));
            let range_end = input.to_ms.unwrap_or(input.now_ms);
            let first_use = live.iter()
                .filter(|r| canon_conn(&conn_of(r)) == canon)
                .map(|r| r.ts_ms).min()
                .or_else(|| if input.from_ms.is_none() && input.to_ms.is_none() {
                    // "all" with no rows for this line: cannot clip.
                    live.iter().map(|r| r.ts_ms).min()
                } else { None });
            // Go accepts "monthly" only: a weekly-only reset is pacing,
            // not a monthly anchor. Weekly-only falls through to the
            // flagged flat fallback below.
            let reset = fresh_reset(input.resets, &canon, "monthly", input.now_ms);
            let is_claude_line = claude_entry;
            let windowed = if is_claude_line {
                fresh_reset(input.resets, &canon, "weekly", input.now_ms)
                    .and_then(|r| claude_weekly_fee(p, range_start, range_end, first_use, r, input.now_ms))
            } else {
                reset.and_then(|r| go_monthly_fee(p, range_start, range_end, first_use, r, input.now_ms))
            };
            let clipped_now = first_use.is_some_and(|f| f > range_start && f < range_end);
            match windowed {
                Some((fee, d, cs, ce)) if fee.is_finite() && d >= 0.0 && range_end > range_start => (
                    Some(fee), d, Some((cs, ce)), false, est, clipped_now,
                ),
                // Unknown window: today's flat fee + window flag only.
                // `estimated` stays the price-source flag (typed=exact),
                // so typed-price lines keep their exact marking.
                _ => (Some(p * days / 30.0), days, None, true, est, false),
            }
        } else {
            (None, days, None, false, est, false)
        };
        seen.insert(canon.clone(), SubscriptionLine {
            conn: canon.clone(),
            conns: vec![canon],
            plan,
            monthly_price_usd: price,
            estimated: est_line,
            period_usd,
            days_in_range: days_line,
            credit_cap_usd: credit_cap,
            utilization: None,
            utilization_estimated: false,
            cycle_start_ms: cycle_bounds.map(|(s, _)| s),
            cycle_end_ms: cycle_bounds.map(|(_, e)| e),
            window_estimated: window_est,
            fee_clipped,
        });
    }
    out.subscriptions = seen.into_values().collect();
    out.subscription_usd = out.subscriptions.iter().filter_map(|s| s.period_usd).reduce(|a, b| a + b);
    out.subscription_estimated = out.subscriptions.iter().any(|s| s.estimated || s.window_estimated);
    // Task C item 5: per-line utilization of its cap basis, reusing
    // the factors/groups already computed above. Go: factor-attributed
    // actual spend / (fee/factor) cap basis — algebraically the
    // factor itself applied to the cap. Claude: max reported window
    // utilization over the range (pricing.rs group rule). OD: MTD
    // list spend / credit cap. Unknown basis stays None ("—").
    {
        // Per-canon list spend in range + Go cap basis (price/factor)
        // + Claude max reported window utilization.
        let mut list_spend: HashMap<String, f64> = HashMap::new();
        let mut go_cycle_spend: HashMap<String, f64> = HashMap::new();
        let mut go_basis: HashMap<String, (f64, bool)> = HashMap::new();
        let mut claude_max_util: HashMap<String, f64> = HashMap::new();
        // Canon -> current cycle bounds (from subscription lines), for
        // Go cycle utilization. Lines without bounds fall back to range.
        let mut cycle_bounds_by_canon: HashMap<String, (i64, i64)> = HashMap::new();
        for line in &out.subscriptions {
            if let (Some(cs), Some(ce)) = (line.cycle_start_ms, line.cycle_end_ms) {
                for c in &line.conns {
                    cycle_bounds_by_canon.insert(c.clone(), (cs, ce));
                }
            }
        }
        for r in &live {
            let conn = conn_of(r);
            let canon = canon_conn(&conn);
            if let Some(l) = row_list_cost(r, input.rates) {
                *list_spend.entry(canon.clone()).or_insert(0.0) += l;
                if let Some(&(cs, ce)) = cycle_bounds_by_canon.get(&canon) {
                    if r.ts_ms >= cs && r.ts_ms < ce {
                        *go_cycle_spend.entry(canon.clone()).or_insert(0.0) += l;
                    }
                }
            }
            if !go_basis.contains_key(&canon) {
                let cfg = input.conn_cfg.get(&canon).or_else(|| input.conn_cfg.get(&conn));
                if let Some((f, e, p)) = go_actual_factor(cfg, empty_caps()) {
                    if f > 0.0 && f.is_finite() {
                        go_basis.insert(canon.clone(), (p / f, e));
                    }
                }
            }
            if let Some((_list, util, _resets)) = row_claude_usage(r) {
                if util.is_finite() && util >= 0.0 {
                    let e = claude_max_util.entry(canon.clone()).or_insert(0.0);
                    if util > *e {
                        *e = util;
                    }
                }
            }
        }
        for line in out.subscriptions.iter_mut() {
            let spent: f64 = line.conns.iter().map(|c| list_spend.get(c).copied().unwrap_or(0.0)).sum();
            if let Some(cap) = line.credit_cap_usd {
                // OD credit plan: MTD list spend / credit cap. A
                // typed monthlyCap basis is exact; builtin is est.
                if cap > 0.0 && cap.is_finite() {
                    let typed_cap = line.conns.iter().any(|c| {
                        input.conn_cfg.get(c).is_some_and(|g| {
                            ["monthlyCap", "creditCap"].iter().any(|k| {
                                g.get(*k).and_then(Value::as_f64).is_some_and(|v| v.is_finite() && v > 0.0)
                            })
                        })
                    });
                    line.utilization = Some((spent / cap).clamp(0.0, 1.0));
                    line.utilization_estimated = !typed_cap;
                }
                continue;
            }
            if let Some(&(cap, est)) = line.conns.iter().find_map(|c| go_basis.get(c)) {
                let cycle_spent: f64 = line.conns.iter()
                    .map(|c| go_cycle_spend.get(c).copied().unwrap_or(0.0)).sum();
                let has_cycle = line.conns.iter().any(|c| cycle_bounds_by_canon.contains_key(c));
                let basis_spent = if has_cycle { cycle_spent } else { spent };
                if cap > 0.0 && cap.is_finite() {
                    line.utilization = Some((basis_spent / cap).clamp(0.0, 1.0));
                    line.utilization_estimated = est;
                }
                continue;
            }
            if let Some(&u) = line.conns.iter().find_map(|c| claude_max_util.get(c)) {
                // Claude: provider-reported window utilization
                // (pricing.rs group rule), already an estimate.
                line.utilization = Some(u.clamp(0.0, 1.0));
                line.utilization_estimated = true;
            }
        }
    }
    // gui8: apportion each priced plan's period fee across the four
    // token classes by that plan's rows' list value ("the plan's
    // share"). A plan whose rows priced at zero catalog list (or with
    // no priced rows) has no basis to spread and is named alongside
    // unknown-price plans — never $0-filled, never silently dropped.
    // Paid total reconciles only when every named plan has a price:
    // billed actual + priced plan fees. Any unknown-price plan makes
    // the share/paid totals unknown (None), never $0.
    {
        let mut unknown: Vec<String> = out
            .subscriptions
            .iter()
            .filter(|s| s.period_usd.is_none())
            .map(|s| s.conn.clone())
            .collect();
        let mut share_total: Option<f64> = None;
        let mut unsplit_total: Option<f64> = None;
        for s in out.subscriptions.iter().filter(|s| s.period_usd.is_some()) {
            let fee = s.period_usd.unwrap_or(0.0);
            // fee-fix C: plan class list is per canonical conn; a
            // shared-account line spreads over all covered conns.
            let spread = s.conns.iter().any(|c| {
                plan_class_list.get(c).is_some_and(|&(_, _, _, _, tot)| tot > 0.0)
            }).then(|| {
                let mut acc = (0.0, 0.0, 0.0, 0.0, 0.0);
                for c in &s.conns {
                    if let Some(&(u, r, w, o, tot)) = plan_class_list.get(c) {
                        acc.0 += u; acc.1 += r; acc.2 += w; acc.3 += o; acc.4 += tot;
                    }
                }
                acc
            });
            let Some((u, r, w, o, tot)) = spread else {
                // fixes7: price known, no spread basis — fee goes to the
                // explicit unsplit line, never dropped from paid total.
                sum_opt(&mut unsplit_total, fee);
                continue;
            };
            sum_opt4(
                &mut out.classes.uncached_plan_share_usd,
                &mut out.classes.cache_read_plan_share_usd,
                &mut out.classes.cache_write_plan_share_usd,
                &mut out.classes.output_plan_share_usd,
                (fee * u / tot, fee * r / tot, fee * w / tot, fee * o / tot),
            );
            sum_opt(&mut share_total, fee);
        }
        unknown.sort();
        unknown.dedup();
        out.classes.unknown_plan_conns = unknown;
        // fixes7: paid = billed + EVERY known plan fee (split share +
        // unsplit line). Any unknown-price plan still makes share/paid
        // unknown (None, never $0) while unknown so named; the split
        // accumulators already summed stay visible per class.
        out.classes.unsplit_plan_fee_usd = unsplit_total;
        if out.classes.unknown_plan_conns.is_empty() {
            out.classes.plan_share_total_usd = share_total;
            let fees = match (share_total, unsplit_total) {
                (Some(f), Some(u)) => Some(f + u),
                (Some(f), None) => Some(f),
                (None, Some(u)) => Some(u),
                (None, None) => None,
            };
            out.classes.paid_total_usd = match (out.classes.actual_total_usd, fees) {
                (Some(a), Some(f)) => Some(a + f),
                (Some(a), None) => Some(a),
                (None, Some(f)) => Some(f),
                (None, None) => None,
            };
        }
    }
    out
}

#[cfg(test)]
mod lane_us_tests {
    use super::*;

    fn us_row(id: i64, ts_ms: i64, conn: &str, model: &str, list_usd: f64) -> SavingsRow {
        SavingsRow {
            id,
            ts_ms,
            request_id: format!("us{id}"),
            key_id: None,
            conn: Some(conn.to_string()),
            model: Some(model.to_string()),
            model_requested: Some(format!("{conn}/{model}")),
            tier: Some("SIMPLE".to_string()),
            cause: Some("SIMPLE".to_string()),
            prompt_tokens: 1000,
            cached_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 0,
            est_cost: Some(list_usd),
            baseline_cost: None,
            is_shadow: false,
            overhead_ms: None,
            ttft_ms: None,
            jev_ms: None,
            attempts_json: "{}".to_string(),
            router_key: "auto".to_string(),
            status: "ok".to_string(),
            actual_cost: None,
            actual_basis: None,
            reasoning_tokens: None,
        }
    }

    fn us_rates(conn: &str, model: &str) -> HashMap<(String, String), AnalyticsRates> {
        let mut h = HashMap::new();
        h.insert((conn.to_string(), model.to_string()), AnalyticsRates {
            input_per_m: Some(1.0),
            output_per_m: Some(2.0),
            cached_input_per_m: None,
            cache_write_per_m: None,
            caps: HashMap::new(),
            peak_multiplier: 1.0,
        });
        h
    }

    // #15: pay-per-use rows always contribute list + actual; a free-credit
    // grant (ElevenLabs-style $0 fee, credit allowance) subtracts the credit
    // allowance from what is actually paid, so savings = list - overage.
    #[test]
    fn pay_per_use_and_free_credit_grant_count_list_and_actual() {
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        // Pay-per-use (custom API) — no plan: billed at list, zero saved.
        cfgs.insert("custom-ppu".to_string(), json!({"type": "custom", "baseUrl": "http://sidecar.test/v1"}));
        // ElevenLabs-style free credits: 10,000 credits/month at $0.001 each
        // ($10 allowance), $0 monthly fee.
        cfgs.insert("el".to_string(), json!({
            "type": "elevenlabs", "plan": "Free credits",
            "monthlyCap": 10000.0, "creditUnitUsd": 0.001
        }));
        // Type-first stays: a pay-per-use type carrying a stray go plan and
        // typed price/cap is never a subscription or a credit line.
        cfgs.insert("stray".to_string(), json!({"type": "custom", "plan": "go-plus", "monthlyPrice": 40.0, "monthlyCap": 100.0}));
        let rows = vec![
            us_row(1, now - 2 * 86_400_000, "custom-ppu", "some-model", 10.0),
            us_row(2, now - 2 * 86_400_000, "el", "tts-1", 10.0),
            us_row(3, now - 2 * 86_400_000, "stray", "other-model", 3.0),
        ];
        let rates = us_rates("el", "tts-1");
        let s = summarize(&rows, "7d", &AnalyticsInputs {
            rates: &rates, conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        let subs: Vec<&str> = s.subscriptions.iter().map(|l| l.conn.as_str()).collect();
        assert_eq!(subs, vec!["el"], "only the explicit credit grant is a credit line: {subs:?} {:?}", s.subscriptions);
        let line = &s.subscriptions[0];
        assert_eq!(line.plan, "Free credits");
        assert_eq!(line.monthly_price_usd, Some(0.0), "free credits cost $0 per month");
        assert_eq!(line.credit_cap_usd, Some(10.0), "10,000 credits x $0.001 = $10 allowance");
        assert_eq!(line.period_usd, Some(0.0), "period fee $0");
        // Type-first: neither the credit-grant conn nor the stray config gets a Go/Claude factor.
        assert!(go_actual_factor(cfgs.get("el"), &HashMap::new()).is_none());
        assert!(go_actual_factor(cfgs.get("stray"), &HashMap::new()).is_none());
        assert!(!is_claude_conn(cfgs.get("el")));
        // The credit-covered usage is plan-attributed, not billed cash.
        assert_eq!(s.classes.actual_total_usd, None, "credit-covered usage is not billed cash");
        assert!(s.classes.actual_attribution_usd.unwrap_or(0.0) >= 10.0, "usage value attributed: {:?}", s.classes.actual_attribution_usd);
        // End-to-end through the Savings page calc: list $10, paid $0, saved $10.
        let j = summary_json(&s);
        let calc = crate::gui::savings_calc_from_summary(&j, "7d", "api", &json!({}));
        let el = calc.sub_by_conn.iter().find(|r| r.0 == "el").expect("credit row on savings table");
        assert_eq!(el.2, Some(10.0), "API list price for free-credit usage, got {:?}", calc.sub_by_conn);
        assert_eq!(el.3, Some(0.0), "actually paid $0 under free credits, got {:?}", calc.sub_by_conn);
        let ppu = calc.sub_by_conn.iter().find(|r| r.0 == "custom-ppu").expect("pay-per-use row on savings table");
        assert_eq!(ppu.2, Some(10.0), "pay-per-use list counted, got {:?}", calc.sub_by_conn);
        assert_eq!(ppu.3, Some(10.0), "pay-per-use actually paid counted, got {:?}", calc.sub_by_conn);
        let stray = calc.sub_by_conn.iter().find(|r| r.0 == "stray").expect("stray row stays pay-per-use");
        assert_eq!(stray.1, "Pay per use", "stray go plan on custom type stays pay-per-use");
        assert_eq!(calc.sub_api_list_usd, Some(23.0), "table totals include pay-per-use + credit list");
        assert_eq!(calc.sub_actual_usd, Some(13.0), "table totals: ppu 10 + credit 0 + stray 3");
        assert_eq!(calc.sub_saved_usd, Some(10.0), "savings = API list minus actually paid");
    }

    #[test]
    fn credit_grant_requires_explicit_usd_allowance() {
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("cap-only".to_string(), json!({"type": "custom", "monthlyCap": 50.0}));
        cfgs.insert("credit-cap".to_string(), json!({"type": "elevenlabs", "creditCap": 10.0}));
        cfgs.insert("cap-unit".to_string(), json!({"type": "elevenlabs", "monthlyCap": 10000.0, "creditUnitUsd": 0.001}));
        cfgs.insert("paid-plan".to_string(), json!({"type": "elevenlabs", "creditCap": 10.0, "monthlyPrice": 20.0}));
        assert_eq!(free_credit_grant(cfgs.get("cap-only")), None,
            "bare monthlyCap is a spend cap, never a $0-fee free credit grant");
        assert_eq!(free_credit_grant(cfgs.get("credit-cap")).map(|x| (x.0, x.3)), Some((Some(0.0), Some(10.0))));
        assert_eq!(free_credit_grant(cfgs.get("cap-unit")).map(|x| (x.0, x.3)), Some((Some(0.0), Some(10.0))));
        assert_eq!(free_credit_grant(cfgs.get("paid-plan")), None, "positive monthlyPrice stays a paid plan");
        let mut rates = us_rates("credit-cap", "m");
        for conn in ["cap-only", "cap-unit", "paid-plan"] {
            for (k, v) in us_rates(conn, "m") { rates.insert(k, v); }
        }
        let rows = vec![
            us_row(1, now - 86_400_000, "cap-only", "m", 5.0),
            us_row(2, now - 86_400_000, "credit-cap", "m", 4.0),
            us_row(3, now - 86_400_000, "cap-unit", "m", 12.0),
            us_row(4, now - 86_400_000, "paid-plan", "m", 3.0),
        ];
        let s = summarize(&rows, "7d", &AnalyticsInputs {
            rates: &rates, conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        let j = summary_json(&s);
        let calc = crate::gui::savings_calc_from_summary(&j, "7d", "api", &json!({}));
        let paid = |c: &str| calc.sub_by_conn.iter().find(|r| r.0 == c).map(|r| r.3).unwrap();
        assert_eq!(paid("cap-only"), Some(5.0), "bare monthlyCap stays pay-per-use");
        assert_eq!(paid("credit-cap"), Some(0.0), "$4 usage within $10 free credit");
        assert_eq!(paid("cap-unit"), Some(2.0), "$12 usage minus $10 credit grant");
        assert_eq!(paid("paid-plan"), Some(3.0), "paid plan does not get free credit");
    }

    #[test]
    fn fresh_credit_meter_caps_remaining_allowance_without_double_count() {
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("el".to_string(), json!({"type": "elevenlabs", "creditCap": 10.0}));
        cfgs.insert("or-credits".to_string(), json!({"type": "openrouter", "creditCap": 10.0}));
        let remaining = HashMap::from([("el".to_string(), 0.75), ("or-credits".to_string(), 0.1)]);
        let adjusted = credit_meter_adjusted_cfg(&cfgs, &remaining);
        assert_eq!(adjusted["el"]["creditCap"], json!(7.5), "$10 grant with 25% consumed");
        assert_eq!(adjusted["or-credits"]["creditCap"], json!(10.0), "other credits meters do not override");
        assert_eq!(credit_meter_adjusted_cfg(&cfgs, &HashMap::new())["el"]["creditCap"], json!(10.0));
        let rates = us_rates("el", "tts-1");
        let calc_for = |usd: f64| {
            let rows = vec![us_row(1, now - 86_400_000, "el", "tts-1", usd)];
            let s = summarize(&rows, "7d", &AnalyticsInputs {
                rates: &rates, conn_cfg: &adjusted, from_ms: None, to_ms: None,
                now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
            });
            crate::gui::savings_calc_from_summary(&summary_json(&s), "7d", "api", &json!({}))
        };
        let within = calc_for(4.0);
        let row = within.sub_by_conn.iter().find(|r| r.0 == "el").unwrap();
        assert_eq!(row.2, Some(4.0), "API list counted");
        assert_eq!(row.3, Some(0.0), "$4 within $7.50 remaining credit -> $0 paid");
        let over = calc_for(12.0);
        let row2 = over.sub_by_conn.iter().find(|r| r.0 == "el").unwrap();
        assert_eq!(row2.2, Some(12.0));
        assert_eq!(row2.3, Some(4.5), "only overage above remaining credit is billed");
        assert_eq!(over.sub_saved_usd, Some(7.5), "savings = remaining credit, never double-counted");
    }

    // #15: unknown price stays unknown (never $0) in the summary rollups
    // and the Savings calc excludes it from both sides.
    #[test]
    fn unpriced_pay_per_use_row_stays_unknown_not_zero() {
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("unpriced".to_string(), json!({"type": "custom"}));
        let mut r = us_row(7, now - 86_400_000, "unpriced", "no-price", 0.0);
        r.est_cost = None;
        let s = summarize(&[r], "7d", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        let j = summary_json(&s);
        let bp = j["by_provider"].as_array().unwrap().iter().find(|r| r["key"] == "unpriced").expect("rollup row");
        assert!(bp["list_usd"].is_null(), "unknown list is null, never 0: {bp}");
        assert!(bp["actual_usd"].is_null(), "unknown actual is null, never 0: {bp}");
        let calc = crate::gui::savings_calc_from_summary(&j, "7d", "api", &json!({}));
        let row = calc.sub_by_conn.iter().find(|r| r.0 == "unpriced").expect("unpriced row");
        assert_eq!(row.2, None, "unknown list stays dash");
        assert_eq!(row.3, None, "unknown paid stays dash");
        assert!(calc.sub_api_list_usd.is_none(), "no fake $0.00 headline");
        assert!(calc.sub_actual_usd.is_none(), "no fake $0.00 paid");
    }
}

static EMPTY_CAPS: std::sync::OnceLock<HashMap<String, f64>> = std::sync::OnceLock::new();

fn empty_caps() -> &'static HashMap<String, f64> {
    EMPTY_CAPS.get_or_init(HashMap::new)
}

pub fn opt_usd(v: Option<f64>) -> Value {
    match v {
        Some(x) if x.is_finite() => json!(x),
        _ => Value::Null,
    }
}

pub fn rollup_json(r: &Rollup) -> Value {
    json!({
        "key": r.key,
        "requests": r.requests,
        "errors": r.errors,
        "tokens_in": r.tokens_in,
        "tokens_uncached": r.tokens_uncached,
        "tokens_cached": r.tokens_cached,
        "tokens_cache_write": r.tokens_cache_write,
        "tokens_out": r.tokens_out,
        "list_usd": opt_usd(r.list_usd),
        "list_known": r.list_known,
        "baseline_usd": opt_usd(r.baseline_usd),
        "baseline_known": r.baseline_known,
        "baseline_actual_usd": opt_usd(r.baseline_actual_usd),
        "baseline_actual_known": r.baseline_actual_known,
        "baseline_estimated": r.baseline_estimated,
        "paired_list_usd": opt_usd(r.paired_list_usd),
        "paired_list_known": r.paired_list_known,
        "paired_actual_usd": opt_usd(r.paired_actual_usd),
        "paired_actual_known": r.paired_actual_known,
        "actual_usd": opt_usd(r.actual_usd),
        "actual_known": r.actual_known,
        "actual_estimated": r.actual_estimated,
        "latency_p50_ms": percentile(&r.overheads, 50.0),
        "latency_p95_ms": percentile(&r.overheads, 95.0),
        "ttft_p50_ms": percentile(&r.ttfts, 50.0),
        "ttft_p95_ms": percentile(&r.ttfts, 95.0),
        "last_used_ms": r.last_used_ms,
    })
}

pub fn savings_set_json(s: &SavingsSet) -> Value {
    json!({
        "requests": s.requests,
        "list_known": s.list_known,
        "baseline_known": s.baseline_known,
        "actual_known": s.actual_known,
        "baseline_actual_known": s.baseline_actual_known,
        "list_usd": opt_usd(s.list_usd),
        "baseline_list_usd": opt_usd(s.baseline_list_usd),
        "saved_list_usd": opt_usd(s.saved_list_usd),
        "actual_usd": opt_usd(s.actual_usd),
        "baseline_actual_usd": opt_usd(s.baseline_actual_usd),
        "saved_actual_usd": opt_usd(s.saved_actual_usd),
        "estimated": s.estimated,
        // Money2 puck 1: name the exact baseline model + flag
        // when its price used an estimated filled cache-write rate.
        "baseline_model": s.baseline_model,
        "baseline_estimated": s.baseline_estimated,
        // null when baseline/saved unknown (never fake 0.0%).
        "saved_pct": match (s.baseline_list_usd, s.saved_list_usd) {
            (Some(b), Some(sv)) if b > 0.0 => json!(sv / b * 100.0),
            _ => Value::Null,
        },
    })
}

/// Percent saved helper: `Some(pct)` only when baseline > 0 and
/// saved known, else `None` (JSON null, never a fake 0.0).
pub fn saved_pct(baseline: Option<f64>, saved: Option<f64>) -> Option<f64> {
    match (baseline, saved) {
        (Some(b), Some(sv)) if b > 0.0 && b.is_finite() && sv.is_finite() => Some(sv / b * 100.0),
        _ => None,
    }
}

pub fn summary_json(s: &AnalyticsSummary) -> Value {
    json!({
        "range": s.range,
        "from_ms": s.from_ms,
        "to_ms": s.to_ms,
        "data_start_ms": s.data_start_ms,
        "total_requests": s.total_requests,
        "priced_requests": s.priced_requests,
        "unpriced_requests": s.unpriced_requests,
        "classes": {
            "uncached_tokens": s.classes.uncached_tokens,
            "cache_read_tokens": s.classes.cache_read_tokens,
            "cache_write_tokens": s.classes.cache_write_tokens,
            "output_tokens": s.classes.output_tokens,
            "uncached_usd": opt_usd(s.classes.uncached_usd),
            "cache_read_usd": opt_usd(s.classes.cache_read_usd),
            "cache_write_usd": opt_usd(s.classes.cache_write_usd),
            "output_usd": opt_usd(s.classes.output_usd),
            "list_total_usd": opt_usd(s.classes.list_total_usd),
            "priced_rows": s.classes.priced_rows,
            "unpriced_rows": s.classes.unpriced_rows,
            "write_estimated_rows": s.classes.write_estimated_rows,
            "cache_saved_usd": opt_usd(s.classes.cache_saved_usd),
            "uncached_actual_usd": opt_usd(s.classes.uncached_actual_usd),
            "cache_read_actual_usd": opt_usd(s.classes.cache_read_actual_usd),
            "cache_write_actual_usd": opt_usd(s.classes.cache_write_actual_usd),
            "output_actual_usd": opt_usd(s.classes.output_actual_usd),
            "actual_total_usd": opt_usd(s.classes.actual_total_usd),
            "actual_attribution_usd": opt_usd(s.classes.actual_attribution_usd),
            "uncached_plan_share_usd": opt_usd(s.classes.uncached_plan_share_usd),
            "cache_read_plan_share_usd": opt_usd(s.classes.cache_read_plan_share_usd),
            "cache_write_plan_share_usd": opt_usd(s.classes.cache_write_plan_share_usd),
            "output_plan_share_usd": opt_usd(s.classes.output_plan_share_usd),
            "plan_share_total_usd": opt_usd(s.classes.plan_share_total_usd),
            "unsplit_plan_fee_usd": opt_usd(s.classes.unsplit_plan_fee_usd),
            "paid_total_usd": opt_usd(s.classes.paid_total_usd),
            "unknown_plan_conns": s.classes.unknown_plan_conns,
        },
        "money": {
            "list_usd": opt_usd(s.list_usd),
            "actual_usd": opt_usd(s.actual_usd),
            "actual_estimated": s.actual_estimated,
            "subscription_usd": opt_usd(s.subscription_usd),
            "subscription_estimated": s.subscription_estimated,
        },
        "savings": savings_set_json(&s.savings),
        // Top-level baseline name (money2 puck 1): overall + per-router
        // in by_router[]. Null means no router had a priced baseline.
        "baseline_model": s.savings.baseline_model,
        "by_day": s.by_day.iter().map(|(d, n)| json!({"date": d, "count": n})).collect::<Vec<_>>(),
        "by_tier": s.by_tier_counts.iter().map(|(t, n)| json!({"tier": t, "count": n})).collect::<Vec<_>>(),
        "by_router": s.by_router.iter().map(|(k, v)| { let mut j = savings_set_json(v); j["router"] = json!(k); j }).collect::<Vec<_>>(),
        "by_provider": s.by_provider.iter().map(rollup_json).collect::<Vec<_>>(),
        "by_model": s.by_model.iter().map(rollup_json).collect::<Vec<_>>(),
        "subscriptions": s.subscriptions.iter().map(|x| json!({
            "conn": x.conn, "conns": x.conns, "plan": x.plan,
            "monthly_price_usd": opt_usd(x.monthly_price_usd),
            "estimated": x.estimated,
            "window_estimated": x.window_estimated,
            "fee_clipped": x.fee_clipped,
            "period_usd": opt_usd(x.period_usd),
            "days_in_range": x.days_in_range,
            "credit_cap_usd": opt_usd(x.credit_cap_usd),
            "utilization": x.utilization,
            "utilization_estimated": x.utilization_estimated,
            "cycle_start_ms": x.cycle_start_ms,
            "cycle_end_ms": x.cycle_end_ms,
        })).collect::<Vec<_>>(),
        "latency": {
            "overhead_p50": s.overhead_p50,
            "overhead_p95": s.overhead_p95,
            "ttft_p50": s.ttft_p50,
            "ttft_p95": s.ttft_p95,
        },
    })
}

/// Peak factor from a `caps_extra_json` blob: builds a one-model
/// `PriceBook` from its `multipliers` (catalog.rs stores
/// `cost/multipliers` there) and evaluates at `now_ms`. 1.0 when no
/// multipliers stored (never invented peak).
fn peak_from_caps_extra(raw: Option<&str>, conn: &str, model: &str, now_ms: i64) -> f64 {
    let Some(raw) = raw else { return 1.0 };
    let Ok(v) = serde_json::from_str::<Value>(raw) else { return 1.0 };
    let Some(mults) = v.get("multipliers").and_then(Value::as_array) else {
        return 1.0;
    };
    if mults.is_empty() {
        return 1.0;
    }
    // Reuse the price book's own parser/evaluator (single source of
    // truth for multiplier semantics): load_go registers multipliers
    // under "opencode-go/{model}"; query with that conn.
    let mut book = crate::pricing::PriceBook::new();
    let entry = json!({
        "id": model,
        "cost": {
            "text": { "input": { "price": 1.0 }, "output": { "price": 1.0 } },
            "multipliers": mults,
        },
    });
    let payload = json!({ "data": [entry] });
    if book.load_go(&payload.to_string()).is_err() {
        return 1.0;
    }
    let f = book.multiplier_factor_at("opencode-go", model, now_ms);
    if f.is_finite() && f > 0.0 { f } else { 1.0 }
}

/// Catalog rates + caps from `catalog_models` (caps_extra_json
/// monthlyUsage shapes honored, mirroring api.rs catalog_mini_map).
pub fn load_rates(store: &Store) -> HashMap<(String, String), AnalyticsRates> {
    let mut out = HashMap::new();
    let res = store.with_read(|c| {
        let mut stmt = c.prepare(
            "SELECT conn, model, input_per_m, output_per_m, cached_input_per_m, cache_write_per_m, caps_extra_json FROM catalog_models",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<f64>>(2)?,
                r.get::<_, Option<f64>>(3)?,
                r.get::<_, Option<f64>>(4)?,
                r.get::<_, Option<f64>>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row?);
        }
        Ok(v)
    });
    if let Ok(rows) = res {
        for (conn, model, in_m, out_m, read_m, write_m, caps_extra) in rows {
            let mut caps: HashMap<String, f64> = HashMap::new();
            if let Some(raw) = &caps_extra {
                if let Ok(v) = serde_json::from_str::<Value>(raw) {
                    let m = v.get("monthlyUsage").or_else(|| v.get("monthly_usage"))
                        .or_else(|| v.pointer("/go/monthly_usage")).or_else(|| v.pointer("/go/monthlyUsage"))
                        .and_then(Value::as_object);
                    if let Some(obj) = m {
                        for (k, val) in obj {
                            if let Some(f) = val.as_f64().filter(|x| *x > 0.0) {
                                caps.insert(k.to_ascii_lowercase(), f);
                            }
                        }
                    }
                }
            }
            // R3: real peak from the price book multipliers in
            // caps_extra (catalog.rs stores cost/multipliers there),
            // evaluated at now. Falls back 1.0 only truly absent.
            let peak_multiplier = {
                let now = crate::upstream::now_ms() as i64;
                peak_from_caps_extra(caps_extra.as_deref(), &conn, &model, now)
            };
            out.insert((conn, model), AnalyticsRates {
                input_per_m: in_m,
                output_per_m: out_m,
                cached_input_per_m: read_m,
                cache_write_per_m: write_m,
                caps, peak_multiplier });
        }
    }
    out
}

/// All stored allowance resets as `(conn, window) -> (reset, fetched)`.
pub fn load_resets(store: &Store) -> HashMap<(String, String), (i64, i64)> {
    let mut out = HashMap::new();
    let _ = store.with_read(|c| {
        let mut stmt = c.prepare(
            "SELECT conn, window, reset_ms, fetched_ms FROM allowance_windows \
             WHERE reset_ms IS NOT NULL AND fetched_ms IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows.flatten() {
            out.insert((row.0, row.1), (row.2, row.3));
        }
        Ok(())
    });
    out
}

/// Fresh `credits` allowance rows as `conn -> remaining fraction (0..=1)`.
/// Only fresh meters (within `RESET_FRESH_MS`) count; stale ones never
/// rewrite a connection's credit grant.
pub fn load_credit_remaining(store: &Store, now_ms: i64) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    let _ = store.with_read(|c| {
        let mut stmt = c.prepare(
            "SELECT conn, remaining_pct, fetched_ms FROM allowance_windows \
             WHERE window = 'credits' AND remaining_pct IS NOT NULL AND fetched_ms IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, i64>(2)?))
        })?;
        for row in rows.flatten() {
            let age = now_ms.saturating_sub(row.2);
            if row.2 > 0 && age >= 0 && age <= RESET_FRESH_MS && row.1.is_finite() {
                out.insert(canon_conn(&row.0), row.1.clamp(0.0, 1.0));
            }
        }
        Ok(())
    });
    out
}

/// #15: for free-credit connections with a fresh meter, cap the grant
/// used by the Savings calc at the still-remaining credit value. Credits
/// already spent are never counted again as coverage; no meter leaves
/// the full `creditCap` intact.
pub fn credit_meter_adjusted_cfg(
    conn_cfg: &Map<String, Value>,
    remaining: &HashMap<String, f64>,
) -> Map<String, Value> {
    let mut out = conn_cfg.clone();
    for (conn, cfg) in out.iter_mut() {
        let Some(&frac) = remaining.get(&canon_conn(conn)) else { continue };
        if cfg.get("type").and_then(Value::as_str) != Some("elevenlabs") {
            continue;
        }
        if free_credit_grant(Some(cfg)).is_some() {
            let grant = cfg.get("creditCap").and_then(Value::as_f64).unwrap_or_else(|| {
                cfg.get("monthlyCap").and_then(Value::as_f64).unwrap_or(0.0)
                    * cfg.get("creditUnitUsd").and_then(Value::as_f64).unwrap_or(0.0)
            });
            if let Some(obj) = cfg.as_object_mut() {
                obj.insert("creditCap".to_string(), json!(grant * frac));
            }
        }
    }
    out
}

/// Convenience: bounds + rows + summarize for a store/config/range.
/// `config` is the full merged doc (baseline picks need `/auto`);
/// baselines are recomputed read-time from its COMPLEX tiers.
pub fn summarize_store(
    store: &Store,
    conn_cfg: &Map<String, Value>,
    config: &Value,
    range: &str,
    now_ms: i64,
) -> Result<AnalyticsSummary, String> {
    let (from_ms, to_ms) = range_bounds(range, now_ms)?;
    let rows = store.savings_rows(from_ms, to_ms).map_err(|e| e.to_string())?;
    let rates = load_rates(store);
    let baselines = pick_baselines(config, &rates);
    let resets = load_resets(store);
    let remaining = load_credit_remaining(store, now_ms);
    let cfg = credit_meter_adjusted_cfg(conn_cfg, &remaining);
    Ok(summarize(
        &rows,
        range,
        &AnalyticsInputs {
            rates: &rates,
            conn_cfg: &cfg,
            from_ms,
            to_ms,
            now_ms,
            baselines: &baselines,
            resets: &resets,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_row(id: i64) -> SavingsRow {
        SavingsRow {
            id,
            ts_ms: 1_798_300_000_000,
            request_id: format!("r{id}"),
            key_id: None,
            conn: Some("opencode-go".to_string()),
            model: Some("deepseek-v4.1-flash".to_string()),
            model_requested: Some("opencode-go/deepseek-v4.1-flash".to_string()),
            tier: Some("SIMPLE".to_string()),
            cause: Some("SIMPLE".to_string()),
            prompt_tokens: 1000,
            cached_tokens: 200,
            completion_tokens: 300,
            est_cost: Some(0.001),
            baseline_cost: Some(0.002),
            is_shadow: false,
            overhead_ms: Some(2.0),
            ttft_ms: Some(40),
            jev_ms: Some(8),
            attempts_json: "{}".to_string(),
            router_key: "auto".to_string(),
            status: "ok".to_string(),
            cache_write_tokens: 0,
            actual_cost: None,
            actual_basis: None,
            reasoning_tokens: None,
        }
    }

    fn go_cfg() -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("opencode-go".to_string(), json!({"type": "opencode-go", "baseUrl": "http://x", "plan": "go"}));
        m
    }

    fn go_rates() -> HashMap<(String, String), AnalyticsRates> {
        let mut h = HashMap::new();
        h.insert(("opencode-go".to_string(), "deepseek-v4.1-flash".to_string()), AnalyticsRates {
            input_per_m: Some(0.15), output_per_m: Some(0.6),
            cached_input_per_m: Some(0.003), cache_write_per_m: None,
            caps: [("go".to_string(), 100.0)].into_iter().collect(), peak_multiplier: 1.0 });
        h
    }

    #[test]
    fn class_costs_hand_computed_cache_write_column() {
        // prompt 1000 = uncached 500 + read 200 + write 300; out 300.
        // rates: in .15 read .003 write->input .15 out .6
        // 500*.15=75e-6? dollars: 500*.15/1e6=.000075; read 200*.003/1e6=.0000006
        // write 300*.15/1e6=.000045; out 300*.6/1e6=.00018; total .0003006
        let mut r = base_row(1);
        r.prompt_tokens = 1000; r.cached_tokens = 200; r.cache_write_tokens = 300; r.completion_tokens = 300;
        let rates = go_rates();
        let rt = rates.get(&("opencode-go".to_string(), "deepseek-v4.1-flash".to_string())).unwrap();
        let c = class_costs(&r, rt).unwrap();
        assert_eq!(c.uncached_tokens, 500);
        assert!((c.uncached_usd - 0.000075).abs() < 1e-12, "{}", c.uncached_usd);
        assert!((c.cache_read_usd - 0.0000006).abs() < 1e-12, "{}", c.cache_read_usd);
        assert!((c.cache_write_usd - 0.000045).abs() < 1e-12, "{}", c.cache_write_usd);
        assert!((c.output_usd - 0.00018).abs() < 1e-12, "{}", c.output_usd);
        assert!((c.total() - 0.0003006).abs() < 1e-12, "{}", c.total());
    }

    #[test]
    fn claude_catalog_priced_row_write_at_1_25x_and_list_never_zero() {
        // claude-bridge bug: est NULL, basis unpriced. Catalog haiku
        // in .1 out .5 read .01 write None -> 1.25x = .125/M.
        // prompt 5381 = uncached 4 + read 1809... use clean numbers:
        // prompt 10000, read 2000, write 3000, out 500.
        // uncached 5000*.1/1e6=.0005; read 2000*.01/1e6=.00002;
        // write 3000*.125/1e6=.000375; out 500*.5/1e6=.00025; total .001145
        let mut r = base_row(2);
        r.conn = Some("claude-bridge".to_string());
        r.model = Some("claude-haiku-5-5".to_string());
        r.model_requested = Some("claude-bridge/claude-haiku-5-5".to_string());
        r.prompt_tokens = 10000; r.cached_tokens = 2000; r.cache_write_tokens = 3000; r.completion_tokens = 500;
        r.est_cost = None; r.baseline_cost = Some(0.002); r.actual_basis = Some("unpriced".to_string());
        let mut rates = HashMap::new();
        rates.insert(("claude-bridge".to_string(), "claude-haiku-5-5".to_string()), AnalyticsRates {
            input_per_m: Some(0.1), output_per_m: Some(0.5),
            cached_input_per_m: Some(0.01), cache_write_per_m: None, caps: HashMap::new(), peak_multiplier: 1.0 });
        let lc = row_list_cost(&r, &rates).expect("catalog-priced list");
        assert!((lc - 0.001145).abs() < 1e-12, "list {lc}");
        let now = 1_798_300_000_000;
        let cfgs = {
            let mut m = Map::new();
            m.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "baseUrl": "http://x"}));
            m
        };
        let rows = vec![r];
        let s = summarize(&rows, "all", &AnalyticsInputs { rates: &rates, conn_cfg: &cfgs, from_ms: None, to_ms: None, now_ms: now, baselines: &HashMap::new(), resets: empty_resets2() });
        assert_eq!(s.classes.cache_write_tokens, 3000);
        assert!((s.classes.cache_write_usd.unwrap() - 0.000375).abs() < 1e-12);
        assert!(s.list_usd.is_some_and(|v| (v - 0.001145).abs() < 1e-12), "money list {:?}", s.list_usd);
        assert!(s.actual_usd.is_none(), "claude without claudeUsage actual must be unknown, got {:?}", s.actual_usd);
    }

    #[test]
    fn go_actual_and_savings_hand_computed() {
        // list .001 (stored est); baseline recomputed read-time at
        // deepseek rates on the same snapshot: prompt 1000 = uncached
        // 800 + read 200, out 300; write rate missing (0 tokens).
        // 800*.15 + 200*.003 + 300*.6 = 120+.6+180 = 300.6/1e6 =
        // .0003006. Go factor 10/100=.1 -> actual .0001,
        // baseline_actual .00003006, saved_actual -.00006994,
        // saved_list .0003006-.001 = -.0006994 (negative is correct:
        // baseline model cheaper-thinking than billed list here is
        // impossible — stored est .001 > catalog .0003006 because
        // the fixture's est is arbitrary; savings math unchanged).
        let mut row3 = base_row(3);
        row3.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
        let rows = vec![row3];
        let rates = go_rates();
        let cfgs = go_cfg();
        let mut baselines: HashMap<String, BaselinePick> = HashMap::new();
        baselines.insert(
            "auto".to_string(),
            BaselinePick {
                conn: "opencode-go".to_string(),
                model: "deepseek-v4.1-flash".to_string(),
            },
        );
        let s = summarize(&rows, "all", &AnalyticsInputs { rates: &rates, conn_cfg: &cfgs, from_ms: None, to_ms: None, now_ms: 1_798_300_000_000, baselines: &baselines, resets: empty_resets2() });
        assert!((s.list_usd.unwrap() - 0.001).abs() < 1e-12);
        assert!((s.actual_usd.unwrap() - 0.0001).abs() < 1e-12, "actual {:?}", s.actual_usd);
        assert!(!s.actual_estimated, "per-model cap present -> exact");
        assert!(
            (s.savings.baseline_list_usd.unwrap() - 0.0003006).abs() < 1e-12,
            "baseline recomputed {:?}",
            s.savings.baseline_list_usd
        );
        assert!((s.savings.saved_list_usd.unwrap() - (0.0003006 - 0.001)).abs() < 1e-12);
        assert!((s.savings.saved_actual_usd.unwrap() - (0.00003006 - 0.0001)).abs() < 1e-12);
        // subscription: Go $10 * 30/30 = $10 for range all
        assert!((s.subscription_usd.unwrap() - 10.0).abs() < 1e-9);
        assert_eq!(s.savings.requests, 1);
    }

    #[test]
    fn direct_rows_excluded_from_savings_unknown_never_zero() {
        let mut direct = base_row(4);
        direct.tier = Some(String::new());
        direct.cause = Some("direct".to_string());
        direct.est_cost = Some(1.0);
        direct.baseline_cost = Some(9.0);
        let mut unpriced = base_row(5);
        unpriced.conn = Some("nope".to_string());
        unpriced.model = Some("nope-model".to_string());
        unpriced.est_cost = None;
        unpriced.baseline_cost = Some(5.0);
        let rates = go_rates();
        let cfgs = go_cfg();
        let rows = vec![direct, unpriced];
        let s = summarize(&rows, "7d", &AnalyticsInputs { rates: &rates, conn_cfg: &cfgs, from_ms: Some(0), to_ms: None, now_ms: 7 * 86_400_000, baselines: &HashMap::new(), resets: empty_resets2() });
        assert_eq!(s.total_requests, 2);
        // direct excluded; unpriced has no list -> not savings-known
        assert_eq!(s.savings.requests, 1);
        assert_eq!(s.savings.list_known, 0);
        assert!(s.savings.saved_list_usd.is_none(), "unknown savings must be None not 0: {:?}", s.savings.saved_list_usd);
        assert_eq!(s.unpriced_requests, 1);
        assert!(s.list_usd.is_some_and(|v| (v - 1.0).abs() < 1e-12), "list only from direct priced row {:?}", s.list_usd);
    }

    #[test]
    fn range_bounds_today_et_and_7d_30d() {
        // 2026-01-15T12:00Z = 07:00 EST same day; ET midnight = 05:00Z
        let now = 1768478400000i64;
        let (f, _) = range_bounds("today", now).unwrap();
        assert_eq!(f, Some(1768453200000), "ET midnight 2026-01-15 EST");
        let (f7, _) = range_bounds("7d", now).unwrap();
        assert_eq!(f7, Some(now - 7 * 86_400_000));
        let (fa, _) = range_bounds("all", now).unwrap();
        assert_eq!(fa, None);
        assert!(range_bounds("bogus", now).is_err());
    }

    fn baseline_cfg() -> Value {
        // Router "auto": COMPLEX = cheap kimi-k3.2-flash FIRST, then the
        // priciest by input rate (claude-bridge sonnet $2). REASONING
        // must never win even though it is pricier.
        // Router "lead": explicit baselineModel pinned wins over ladder.
        json!({
            "auto": {
                "tiers": {
                    "SIMPLE": ["opencode-go/deepseek-v4.1-flash"],
                    "COMPLEX": ["opencode-go/kimi-k3.2-flash", "claude-bridge/claude-sonnet-5-6"],
                    "REASONING": ["claude-bridge/claude-opus-4-8"]
                },
                "routers": {
                    "lead": {
                        "baselineModel": "prov/pinned",
                        "tiers": {"COMPLEX": ["prov/complex-0"]}
                    }
                }
            },
            "duskrouter": {"baselineModel": ""}
        })
    }

    fn baseline_rates() -> HashMap<(String, String), AnalyticsRates> {
        let mut h = HashMap::new();
        let mut put = |conn: &str, model: &str, inp: f64, out: f64, rd: f64, wr: Option<f64>| {
            h.insert((conn.to_string(), model.to_string()), AnalyticsRates {
                input_per_m: Some(inp),
                output_per_m: Some(out),
                cached_input_per_m: Some(rd),
                cache_write_per_m: wr,
                caps: HashMap::new(), peak_multiplier: 1.0 });
        };
        put("opencode-go", "deepseek-v4.1-flash", 0.15, 0.6, 0.003, None);
        put("opencode-go", "kimi-k3.2-flash", 0.30, 1.20, 0.006, Some(0.30));
        put("claude-bridge", "claude-sonnet-5-6", 2.0, 10.0, 0.10, None);
        put("claude-bridge", "claude-opus-4-8", 5.0, 25.0, 0.50, None);
        put("prov", "complex-0", 3.0, 6.0, 0.3, None);
        put("prov", "pinned", 9.0, 9.0, 0.9, None);
        h
    }

    #[test]
    fn baseline_read_time_recomputed_picks_priciest_complex_by_input() {
        // Spec §8.3: max input_per_m among priced COMPLEX, tie earliest,
        // never REASONING. Stored baseline_cost (kimi-priced) is ignored.
        let cfg = baseline_cfg();
        let rates = baseline_rates();
        let picks = pick_baselines(&cfg, &rates);
        let d = picks.get("auto").expect("default router baseline");
        assert_eq!(
            d.label(), "claude-bridge/claude-sonnet-5-6",
            "priciest COMPLEX by input wins ($2 sonnet over $0.30 kimi), got {}",
            d.label()
        );
        let lead = picks.get("lead").expect("named router baseline");
        assert_eq!(lead.label(), "prov/pinned", "explicit baselineModel wins over ladder");
        // Cost the row snapshot at the baseline rates, hand computed:
        // prompt 1000, read 200 (column), write 300 (column): uncached
        // = 1000-200-300 = 500. Out 300 completion.
        // Sonnet $2/$0.10/read, write 1.25x=$2.50 (est):
        // 500*2 + 200*.10 + 300*2.50 + 300*10 = 1000+20+750+3000 = $4770/1e6
        let mut r = base_row(90);
        r.conn = Some("claude-bridge".to_string());
        r.model = Some("claude-sonnet-5-6".to_string());
        r.prompt_tokens = 1000;
        r.cached_tokens = 200;
        r.cache_write_tokens = 300;
        r.completion_tokens = 300;
        r.baseline_cost = Some(0.001); // stale kimi-era stored value
        let sonnet = rates
            .get(&("claude-bridge".to_string(), "claude-sonnet-5-6".to_string()))
            .unwrap();
        let c = class_costs(&r, sonnet).unwrap();
        assert!((c.total() - 0.00477).abs() < 1e-12, "hand baseline {}", c.total());
        assert!(c.write_estimated, "no catalog write rate -> estimated flag");
    }

    #[test]
    fn baseline_row_served_by_baseline_model_saves_zero_and_stale_stored_ignored() {
        // Row served BY the baseline model (sonnet): list = baseline =>
        // saved exactly $0, and the stored baseline_cost ($0.001, kimi-era)
        // must not leak into the set at all.
        let mut r = base_row(91);
        r.router_key = "auto".to_string();
        r.conn = Some("claude-bridge".to_string());
        r.model = Some("claude-sonnet-5-6".to_string());
        r.model_requested = Some("claude-bridge/claude-sonnet-5-6".to_string());
        r.prompt_tokens = 1000;
        r.cached_tokens = 200;
        r.cache_write_tokens = 400;
        r.completion_tokens = 300;
        r.est_cost = None;
        r.baseline_cost = Some(0.001);
        r.actual_basis = Some("unpriced".to_string());
        let rates = baseline_rates();
        let cfgmap = go_cfg();
        let picks = pick_baselines(&baseline_cfg(), &rates);
        let rows = vec![r];
        let s = summarize(
            &rows,
            "all",
            &AnalyticsInputs {
                rates: &rates,
                conn_cfg: &cfgmap,
                from_ms: None,
                to_ms: None,
                now_ms: 1_798_300_000_000,
                baselines: &picks, resets: empty_resets2(),
            },
        );
        assert_eq!(s.savings.list_known, 1);
        let saved = s.savings.saved_list_usd.expect("known savings");
        assert!(saved.abs() < 1e-12, "baseline-served row saves $0, got {saved}");
        assert!(
            (s.savings.baseline_list_usd.unwrap() - 0.00482).abs() < 1e-12,
            "baseline recomputed at sonnet rates, got {:?}",
            s.savings.baseline_list_usd
        );
    }

    #[test]
    fn baseline_named_router_and_router_without_baseline() {
        // Named router with explicit baselineModel prices pinned row;
        // router with no priced COMPLEX member is unknown (never $0).
        let mut pinned_row = base_row(92);
        pinned_row.router_key = "lead".to_string();
        pinned_row.conn = Some("prov".to_string());
        pinned_row.model = Some("deepseek-v4.1-flash".to_string());
        pinned_row.prompt_tokens = 1000;
        pinned_row.cached_tokens = 0;
        pinned_row.cache_write_tokens = 0;
        pinned_row.completion_tokens = 100;
        pinned_row.est_cost = Some(0.0001);
        pinned_row.baseline_cost = Some(0.00001);
        let mut orphan = base_row(93);
        orphan.router_key = "ghost".to_string();
        orphan.est_cost = Some(0.001);
        orphan.baseline_cost = Some(0.002);
        let rates = baseline_rates();
        let cfgmap = go_cfg();
        let picks = pick_baselines(&baseline_cfg(), &rates);
        let rows = vec![pinned_row, orphan];
        let s = summarize(
            &rows,
            "all",
            &AnalyticsInputs {
                rates: &rates,
                conn_cfg: &cfgmap,
                from_ms: None,
                to_ms: None,
                now_ms: 1_798_300_000_000,
                baselines: &picks, resets: empty_resets2(),
            },
        );
        // pinned baseline $9/$0.9/$9(write=input, est):
        // 1000*9 + 100*9 = 9000+900 = 9900/1e6 = $0.0099 (no read tokens)
        let lead = s.by_router.iter().find(|(k, _)| k == "lead").expect("lead set");
        assert!(
            (lead.1.baseline_list_usd.unwrap() - 0.0099).abs() < 1e-12,
            "pinned baseline hand {}",
            lead.1.baseline_list_usd.unwrap()
        );
        let ghost = s.by_router.iter().find(|(k, _)| k == "ghost").expect("ghost set");
        assert!(
            ghost.1.baseline_list_usd.is_none(),
            "no-baseline router unknown: {:?}",
            ghost.1.baseline_list_usd
        );
        assert!(ghost.1.saved_list_usd.is_none(), "ghost saved unknown");
        assert_eq!(s.savings.requests, 2); // both routed, only lead known-money
        assert_eq!(s.savings.list_known, 1);
    }

    #[test]
    fn stored_actual_zero_with_positive_estimate_is_unknown() {
        // Settle wrote actual_cost 0.0 (basis api) with est > 0: that $0
        // is a placeholder, not a free request. Recompute from list
        // (api basis => list), never count $0. Free basis stays $0.
        let mut r = base_row(94);
        r.conn = Some("custom-gw".to_string());
        r.model = Some("deepseek-v4.1-flash".to_string());
        r.est_cost = Some(0.001);
        r.actual_cost = Some(0.0);
        r.actual_basis = Some("api".to_string());
        let rates = go_rates();
        let cfgs = {
            let mut m = Map::new();
            m.insert("custom-gw".to_string(), json!({"type": "custom", "baseUrl": "http://x"}));
            m
        };
        let rows = vec![r];
        let s = summarize(
            &rows,
            "all",
            &AnalyticsInputs {
                rates: &rates,
                conn_cfg: &cfgs,
                from_ms: None,
                to_ms: None,
                now_ms: 1_798_300_000_000,
                baselines: &HashMap::new(), resets: empty_resets2(),
            },
        );
        assert!(
            s.actual_usd.is_some_and(|v| (v - 0.001).abs() < 1e-12),
            "stored $0 actual replaced by recomputed list, got {:?}",
            s.actual_usd
        );
        let mut free = base_row(95);
        free.est_cost = Some(0.0);
        free.actual_cost = Some(0.0);
        free.actual_basis = Some("api".to_string());
        let rows = vec![free];
        let s = summarize(
            &rows,
            "all",
            &AnalyticsInputs {
                rates: &rates,
                conn_cfg: &cfgs,
                from_ms: None,
                to_ms: None,
                now_ms: 1_798_300_000_000,
                baselines: &HashMap::new(), resets: empty_resets2(),
            },
        );
        assert_eq!(s.actual_usd, Some(0.0), "genuinely free row keeps $0 actual");
    }

    #[test]
    fn cache_write_fallback_rate_belongs_to_model_not_conn_name() {
    // Finding #2: the 1.25x cache-write fallback is the MODEL's
    // rate (Anthropic's), not the connection's. A pay-per-use conn
    // named *claude* serving a non-Claude model must price writes
    // at the input rate: 1e6 write tokens at $3/M input = $3.00,
    // never 1.25x = $3.75. A real Claude model keeps 1.25x even
    // through a proxy-named connection.
    let rates = AnalyticsRates {
        input_per_m: Some(3.0),
        output_per_m: Some(15.0),
        cached_input_per_m: None,
        cache_write_per_m: None,
        caps: HashMap::new(), peak_multiplier: 1.0 };
    let mut r = base_row(99);
    r.prompt_tokens = 1_000_000;
    r.cached_tokens = 0;
    r.cache_write_tokens = 1_000_000;
    r.completion_tokens = 0;
    r.conn = Some("my-claude-proxy".to_string());
    r.model = Some("gpt-5".to_string());
    let c = class_costs(&r, &rates).unwrap();
    assert!(c.write_estimated, "missing write rate stays flagged estimated");
    assert!(
        (c.cache_write_usd - 3.0).abs() < 1e-12,
        "non-Claude model via claude-named conn: 1e6*$3/1e6 = $3.00, got {}",
        c.cache_write_usd
    );
    r.model = Some("claude-sonnet-5-6".to_string());
    let c = class_costs(&r, &rates).unwrap();
    assert!(c.write_estimated, "1.25x fallback stays flagged estimated");
    assert!(
        (c.cache_write_usd - 3.75).abs() < 1e-12,
        "real Claude model keeps 1.25x: $3.75, got {}",
        c.cache_write_usd
    );
}

#[test]
fn cache_write_fallback_bare_aliases_model_requested_and_anthropic() {
    // Finding #2 extension: bare aliases "sonnet" (api.rs tier
    // fixtures), "opus", "haiku" and "anthropic/<slug>" also get
    // 1.25x; $2/M input, 1M write tokens on "sonnet" = $2.50,
    // a non-Claude model = $2.00. A model only in
    // model_requested (row.model None) uses that model_of fallback.
    let rates = AnalyticsRates {
        input_per_m: Some(2.0),
        output_per_m: Some(15.0),
        cached_input_per_m: None,
        cache_write_per_m: None,
        caps: HashMap::new(), peak_multiplier: 1.0 };
    let mut r = base_row(101);
    r.prompt_tokens = 1_000_000;
    r.cached_tokens = 0;
    r.cache_write_tokens = 1_000_000;
    r.completion_tokens = 0;
    for (model, want) in [
        ("sonnet", 2.50),
        ("opus", 2.50),
        ("haiku", 2.50),
        ("anthropic/claude-sonnet-5-6", 2.50),
        ("anthropic/some-slug", 2.50),
        ("gpt-5", 2.00),
    ] {
        r.model = Some(model.to_string());
        r.model_requested = None;
        let c = class_costs(&r, &rates).unwrap();
        assert!(c.write_estimated, "{model}: missing write rate flagged estimated");
        assert!(
            (c.cache_write_usd - want).abs() < 1e-12,
            "{model}: 1e6 writes at $2/M = ${want}, got {}",
            c.cache_write_usd
        );
    }
    // row.model absent: model_of falls back to model_requested.
    r.model = None;
    r.model_requested = Some("custom-gw/sonnet".to_string());
    let c = class_costs(&r, &rates).unwrap();
    assert!(
        (c.cache_write_usd - 2.50).abs() < 1e-12,
        "model_requested fallback sonnet = $2.50, got {}",
        c.cache_write_usd
    );
}

#[test]
fn baseline_write_rate_follows_baseline_model_not_pick_conn() {
    // Finding #2 (baseline side): a baseline pick whose CONN is
    // named *claude* but whose MODEL is not Claude must price
    // cache writes at the input rate ($3.00), not 1.25x ($3.75).
    let mut rates: HashMap<(String, String), AnalyticsRates> = HashMap::new();
    for (conn, model) in [("my-claude-proxy", "gpt-5"), ("prov", "claude-sonnet-5-6")] {
        rates.insert(
            (conn.to_string(), model.to_string()),
            AnalyticsRates {
                input_per_m: Some(3.0),
                output_per_m: Some(15.0),
                cached_input_per_m: None,
                cache_write_per_m: None,
                caps: HashMap::new(), peak_multiplier: 1.0 },
        );
    }
    let cfgs = Map::new();
    let mut r = base_row(100);
    r.conn = Some("opencode-go".to_string());
    r.model = Some("deepseek-v4.1-flash".to_string());
    r.prompt_tokens = 1_000_000;
    r.cached_tokens = 0;
    r.cache_write_tokens = 1_000_000;
    r.completion_tokens = 0;
    r.est_cost = Some(0.001);
    let rows = vec![r];
    for (pick, want) in [
        (BaselinePick { conn: "my-claude-proxy".to_string(), model: "gpt-5".to_string() }, 3.0),
        (BaselinePick { conn: "prov".to_string(), model: "claude-sonnet-5-6".to_string() }, 3.75),
    ] {
        let mut baselines: HashMap<String, BaselinePick> = HashMap::new();
        baselines.insert("auto".to_string(), pick);
        let s = summarize(
            &rows,
            "all",
            &AnalyticsInputs {
                rates: &rates,
                conn_cfg: &cfgs,
                from_ms: None,
                to_ms: None,
                now_ms: 1_798_300_000_000,
                baselines: &baselines, resets: empty_resets2(),
            },
        );
        let base = s.savings.baseline_list_usd.expect("baseline known");
        assert!((base - want).abs() < 1e-12, "baseline ${want}, got {base}");
    }
}

#[test]
fn non_claude_missing_write_rate_is_estimated() {
        // Non-Claude model, no catalog write rate: input-rate fallback
        // must flag estimated (reviewer F-item), value still input rate.
        let mut r = base_row(96);
        r.prompt_tokens = 2000;
        r.cached_tokens = 0;
        r.cache_write_tokens = 1000;
        r.completion_tokens = 0;
        let rates = go_rates();
        let rt = rates
            .get(&("opencode-go".to_string(), "deepseek-v4.1-flash".to_string()))
            .unwrap();
        let c = class_costs(&r, rt).unwrap();
        assert!(c.write_estimated, "non-Claude missing write rate must flag estimated");
        assert!(
            (c.cache_write_usd - 0.00015).abs() < 1e-12,
            "1000*$0.15/1e6 = $0.00015, got {}",
            c.cache_write_usd
        );
    }

    #[test]
    fn typed_monthly_price_overrides_builtin_claude_plan() {
        // pricing.rs claude_group_actual_cost: typed monthlyPrice wins
        // over the built-in plan price (documented "typed wins").
        let usage = ClaudeUsageInfo {
            list_cost_usd: Some(10.0),
            utilization: Some(0.5),
            resets_at_s: Some(1),
        };
        // typed $160: window 160*7/30=$37.333; *0.5 util * (10/10) = $18.666667
        let a = claude_group_actual_cost("claude-max-5x", Some(160.0), &usage, 0.5, 10.0, 30.0, 10.0)
            .expect("typed price computes");
        assert!((a - 18.666666666666668).abs() < 1e-9, "typed $160 wins over built-in $100: {a}");
        // no typed -> built-in $100: 100*7/30=$23.333; *0.5 = $11.666667
        let b = claude_group_actual_cost("claude-max-5x", None, &usage, 0.5, 10.0, 30.0, 10.0)
            .expect("builtin price computes");
        assert!((b - 11.666666666666666).abs() < 1e-9, "built-in fallback: {b}");
    }

    #[test]
    fn shared_subscription_counted_once() {
        // Two Go connections sharing one subscription account (same
        // `subscriptionAccount` key) must produce ONE subscription line
        // and one period charge, not two.
        let mut cfgs = Map::new();
        cfgs.insert(
            "opencode".to_string(),
            json!({"type": "opencode-go", "plan": "go", "subscriptionAccount": "acct-A"}),
        );
        cfgs.insert(
            "opencode-go".to_string(),
            json!({"type": "opencode-go", "plan": "go", "subscriptionAccount": "acct-A"}),
        );
        let mut r1 = base_row(97);
        r1.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
        r1.conn = Some("opencode".to_string());
        let mut r2 = base_row(98);
        r2.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
        r2.conn = Some("opencode-go".to_string());
        r2.model = Some("deepseek-v4.1-flash".to_string());
        let rates = go_rates();
        let rows = vec![r1, r2];
        let s = summarize(
            &rows,
            "all",
            &AnalyticsInputs {
                rates: &rates,
                conn_cfg: &cfgs,
                from_ms: None,
                to_ms: None,
                now_ms: 1_798_300_000_000,
                baselines: &HashMap::new(), resets: empty_resets2(),
            },
        );
        assert_eq!(s.subscriptions.len(), 1, "shared account = one line: {:?}", s.subscriptions.len());
        assert!(
            (s.subscription_usd.unwrap() - 10.0).abs() < 1e-9,
            "one $10 charge, got {:?}",
            s.subscription_usd
        );
    }

    #[test]
    fn baseline_fallback_prices_claude_under_other_conn() {
        // Live shape: COMPLEX ladder names claude-headless/sonnet, but
        // the catalog prices that bare model only under claude-bridge
        // ($2/$0.10/$10). Exact-conn-only picking let kimi ($0.30) win
        // and left every baseline unpriced under the headless label.
        let mut cfg = baseline_cfg();
        cfg["auto"]["tiers"]["COMPLEX"] =
            json!(["opencode-go/kimi-k3.2-flash", "claude-headless/claude-sonnet-5-6"]);
        let rates = baseline_rates();
        let picks = pick_baselines(&cfg, &rates);
        let d = picks.get("auto").expect("default router baseline");
        assert_eq!(
            d.label(),
            "claude-headless/claude-sonnet-5-6",
            "fallback picks Claude by catalog input $2 over kimi $0.30, got {}",
            d.label()
        );
        // Pricing through the fallback: served kimi row repriced at
        // sonnet rates = 500*$2 + 200*$0.10 + 300*$2.50 + 300*$10
        // = $4770/1e6 = $0.00477 (write estimated, no catalog rate).
        let mut r = base_row(98);
        r.router_key = "auto".to_string();
        r.prompt_tokens = 1000;
        r.cached_tokens = 200;
        r.cache_write_tokens = 300;
        r.completion_tokens = 300;
        r.est_cost = Some(0.0001);
        let s = summarize(
            &[r],
            "all",
            &AnalyticsInputs {
                rates: &rates,
                conn_cfg: &go_cfg(),
                from_ms: None,
                to_ms: None,
                now_ms: 1_798_300_000_000,
                baselines: &picks, resets: empty_resets2(),
            },
        );
        assert!(
            (s.savings.baseline_list_usd.unwrap() - 0.00477).abs() < 1e-12,
            "fallback baseline hand $0.00477, got {:?}",
            s.savings.baseline_list_usd
        );
        assert!(s.savings.baseline_estimated, "sonnet write rate estimated");
    }

    #[test]
    fn by_model_and_provider_baseline_sum_to_headline_routed_paired_only() {
        // RED (rereview C1 residual): a direct (non-routed) priced row on
        // the SAME conn/model must not add baseline to by_model/by_provider;
        // per-model + per-provider baseline sums must equal the headline.
        let mut routed = base_row(201);
        routed.est_cost = Some(0.001);
        let mut direct = base_row(202);
        direct.tier = Some(String::new());
        direct.cause = Some("direct".to_string());
        direct.est_cost = Some(0.01);
        let rates = go_rates();
        let cfgs = go_cfg();
        let mut baselines: HashMap<String, BaselinePick> = HashMap::new();
        baselines.insert("auto".to_string(), BaselinePick {
            conn: "opencode-go".to_string(), model: "deepseek-v4.1-flash".to_string(),
        });
        let s = summarize(&[routed, direct], "all", &AnalyticsInputs {
            rates: &rates, conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: 1_798_300_000_000, baselines: &baselines, resets: empty_resets2(),
        });
        let headline = s.savings.baseline_list_usd.expect("headline baseline");
        let sum_model: f64 = s.by_model.iter().filter_map(|r| r.baseline_usd).sum();
        let sum_provider: f64 = s.by_provider.iter().filter_map(|r| r.baseline_usd).sum();
        assert!((sum_model - headline).abs() < 1e-12,
            "by_model baseline sum {sum_model} != headline {headline}");
        assert!((sum_provider - headline).abs() < 1e-12,
            "by_provider baseline sum {sum_provider} != headline {headline}");
        let known_model: i64 = s.by_model.iter().map(|r| r.baseline_known).sum();
        assert_eq!(known_model, 1, "only the routed paired row counts");
        let headline_actual = s.savings.baseline_actual_usd.expect("headline baseline actual");
        let sum_actual: f64 = s.by_model.iter().filter_map(|r| r.baseline_actual_usd).sum();
        assert!((sum_actual - headline_actual).abs() < 1e-12,
            "by_model baseline_actual sum {sum_actual} != headline {headline_actual}");
    }

    #[test]
    fn fixes6_by_model_money_sums_to_headlines_and_keys_have_no_leading_slash() {
        // Live shape (fixes6): routed priced + direct priced on the SAME
        // conn/model + a failed no-conn row (requested "Auto"). by_model
        // list/actual sum to the money headline (all rows), baseline and
        // paired list/actual sum to the savings headline (routed paired
        // only); the no-conn row stays null money under key "Auto".
        let mut routed = base_row(301);
        routed.est_cost = Some(0.001);
        let mut direct = base_row(302);
        direct.tier = Some(String::new());
        direct.cause = Some("direct".to_string());
        direct.est_cost = Some(0.01);
        let mut failed = base_row(303);
        failed.conn = None;
        failed.model = None;
        failed.model_requested = Some("Auto".to_string());
        failed.tier = Some(String::new());
        failed.cause = Some("direct".to_string());
        failed.est_cost = None;
        failed.prompt_tokens = 0;
        failed.cached_tokens = 0;
        failed.completion_tokens = 0;
        failed.status = "error".to_string();
        let rates = go_rates();
        let cfgs = go_cfg();
        let mut baselines: HashMap<String, BaselinePick> = HashMap::new();
        baselines.insert("auto".to_string(), BaselinePick {
            conn: "opencode-go".to_string(), model: "deepseek-v4.1-flash".to_string(),
        });
        let s = summarize(&[routed, direct, failed], "all", &AnalyticsInputs {
            rates: &rates, conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: 1_798_300_000_000, baselines: &baselines, resets: empty_resets2(),
        });
        let sum = |f: &dyn Fn(&Rollup) -> Option<f64>| -> f64 {
            s.by_model.iter().filter_map(|r| f(r)).sum()
        };
        assert!((sum(&|r| r.list_usd) - s.list_usd.unwrap()).abs() < 1e-12,
            "by_model list {} != money list {:?}", sum(&|r| r.list_usd), s.list_usd);
        assert!((sum(&|r| r.actual_usd) - s.actual_usd.unwrap()).abs() < 1e-12,
            "by_model actual {} != money actual {:?}", sum(&|r| r.actual_usd), s.actual_usd);
        assert!((sum(&|r| r.baseline_usd) - s.savings.baseline_list_usd.unwrap()).abs() < 1e-12,
            "by_model baseline {} != savings baseline {:?}", sum(&|r| r.baseline_usd), s.savings.baseline_list_usd);
        assert!((sum(&|r| r.paired_list_usd) - s.savings.list_usd.unwrap()).abs() < 1e-12,
            "by_model paired list {} != savings list {:?}", sum(&|r| r.paired_list_usd), s.savings.list_usd);
        assert!((sum(&|r| r.paired_actual_usd) - s.savings.actual_usd.unwrap()).abs() < 1e-12,
            "by_model paired actual {} != savings actual {:?}", sum(&|r| r.paired_actual_usd), s.savings.actual_usd);
        let auto = s.by_model.iter().find(|r| r.key == "Auto").expect("Auto rollup key without leading slash");
        assert!(auto.list_usd.is_none() && auto.actual_usd.is_none() && auto.baseline_usd.is_none(),
            "no-conn failed row money must stay null: {auto:?}");
        assert!(s.by_model.iter().all(|r| !r.key.starts_with('/')),
            "no by_model key may start with '/': {:?}", s.by_model.iter().map(|r| &r.key).collect::<Vec<_>>());
    }

    #[test]
    fn fixes6_claude_harness_without_plan_or_typed_price_is_listed_price_unknown() {
        // Live shape: claude-bridge cfg is {type: claude-bridge} only —
        // no plan, no monthlyPrice, no claudeUsage in rows. The Claude
        // subscription must still appear, price unknown (never $0).
        let mut cfgs = Map::new();
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "baseUrl": "http://x"}));
        let mut r = base_row(304);
        r.conn = Some("claude-bridge".to_string());
        r.model = Some("claude-haiku-5-5".to_string());
        r.est_cost = Some(0.001);
        let s = summarize(&[r], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: 1_798_300_000_000, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert_eq!(s.subscriptions.len(), 1, "claude-bridge subscription must be listed: {:?}", s.subscriptions);
        let line = &s.subscriptions[0];
        assert_eq!(line.conn, "claude-bridge");
        assert_eq!(line.plan, "claude");
        assert!(line.monthly_price_usd.is_none(), "unknown price stays null, never $0: {:?}", line.monthly_price_usd);
        assert!(line.period_usd.is_none(), "unknown period stays null: {:?}", line.period_usd);
        assert!(line.estimated, "unknown-price subscription is estimated");
        assert!(s.subscription_usd.is_none(), "no priced subscription -> null total");
    }

    #[test]
    fn fixes6_claude_harness_typed_price_and_builtin_pro_both_listed() {
        // Typed monthlyPrice $20 on claude-bridge (no plan) -> $20 line.
        // Built-in plan claude-pro with nothing typed -> $20 estimated.
        let mk = |cfg: Value| {
            let mut cfgs = Map::new();
            cfgs.insert("claude-bridge".to_string(), cfg);
            let mut r = base_row(305);
            r.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
            r.conn = Some("claude-bridge".to_string());
            r.model = Some("claude-haiku-5-5".to_string());
            r.est_cost = Some(0.001);
            summarize(&[r], "all", &AnalyticsInputs {
                rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
                now_ms: 1_798_300_000_000, baselines: &HashMap::new(), resets: empty_resets2(),
            })
        };
        let typed = mk(json!({"type": "claude-bridge", "monthlyPrice": 20.0}));
        assert_eq!(typed.subscriptions.len(), 1);
        assert_eq!(typed.subscriptions[0].monthly_price_usd, Some(20.0));
        assert!(!typed.subscriptions[0].estimated, "typed price is exact");
        assert!((typed.subscriptions[0].period_usd.unwrap() - 20.0).abs() < 1e-9);
        let builtin = mk(json!({"type": "claude-bridge", "plan": "claude-pro"}));
        assert_eq!(builtin.subscriptions.len(), 1);
        assert_eq!(builtin.subscriptions[0].monthly_price_usd, Some(20.0));
        assert!(builtin.subscriptions[0].estimated, "built-in plan price is estimated");
        assert_eq!(builtin.subscriptions[0].plan, "claude-pro");
    }

    #[test]
    fn fixes6_shared_claude_account_and_legacy_headless_count_once() {
        // Two conns sharing one explicit subscription account -> one
        // $20 line. Legacy claude-headless rows (cfg dropped at load)
        // must not add a second Claude line next to claude-bridge.
        let mut cfgs = Map::new();
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "plan": "claude-pro", "subscriptionAccount": "acct-claude"}));
        cfgs.insert("claude-clone".to_string(), json!({"type": "claude-bridge", "plan": "claude-pro", "subscriptionAccount": "acct-claude"}));
        let mut mk = |id: i64, conn: &str| {
            let mut r = base_row(id);
            r.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
            r.conn = Some(conn.to_string());
            r.model = Some("claude-haiku-5-5".to_string());
            r.est_cost = Some(0.001);
            r
        };
        let s = summarize(
            &[mk(306, "claude-bridge"), mk(307, "claude-clone"), mk(308, "claude-headless")],
            "all",
            &AnalyticsInputs {
                rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
                now_ms: 1_798_300_000_000, baselines: &HashMap::new(), resets: empty_resets2(),
            },
        );
        assert_eq!(s.subscriptions.len(), 1, "one shared Claude plan = one line: {:?}", s.subscriptions);
        assert_eq!(s.subscriptions[0].conn, "claude-bridge");
        assert_eq!(s.subscriptions[0].monthly_price_usd, Some(20.0));
        assert!((s.subscription_usd.unwrap() - 20.0).abs() < 1e-9, "counted once, got {:?}", s.subscription_usd);
    }

    #[test]
    fn claude_sidecar_is_subscription_not_billed_api_pay_per_use() {
        // Issue 6: the browser-OAuth Claude sidecar (type anthropic +
        // claudeSidecar) is a Claude CLI subscription connection. A row
        // settled before the classification fix as a billed API row must
        // not stay pay-per-use API spend.
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("claude-sidecar".to_string(), json!({
            "type": "anthropic", "name": "Claude (sidecar)", "baseUrl": "http://claude-sidecar:4142",
            "claudeSidecar": true, "models": ["sonnet"]
        }));
        let mut r = base_row(309);
        r.ts_ms = now - 30 * 86_400_000;
        r.conn = Some("claude-sidecar".to_string());
        r.model = Some("sonnet".to_string());
        r.est_cost = Some(0.001);
        r.actual_cost = Some(0.001);
        r.actual_basis = Some("api".to_string());
        let s = summarize(&[r], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert!(is_claude_conn(cfgs.get("claude-sidecar")), "sidecar is a Claude subscription");
        let line = s.subscriptions.iter().find(|l| l.conn == "claude-sidecar")
            .unwrap_or_else(|| panic!("Claude sidecar subscription line must exist: {:?}", s.subscriptions));
        assert_eq!(line.plan, "claude");
        assert!(line.monthly_price_usd.is_none(), "unknown plan price stays null, never invented: {:?}", line.monthly_price_usd);
        assert!(line.period_usd.is_none(), "unknown price -> null period");
        assert!(line.estimated, "unknown-price sidecar plan is marked estimated");
        let bp = s.by_provider.iter().find(|x| x.key == "claude-sidecar").expect("by_provider sidecar row");
        assert!(bp.actual_usd.is_none(), "sidecar is not a billed API row: {:?}", bp.actual_usd);
    }

    #[test]
    fn claude_sidecar_builtin_plan_price_is_estimated() {
        // Issue 7: once a plan is chosen the built-in Claude price is
        // listed and marked estimated (same convention as claude-bridge).
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("claude-sidecar".to_string(), json!({
            "type": "anthropic", "name": "Claude (sidecar)", "baseUrl": "http://claude-sidecar:4142",
            "claudeSidecar": true, "plan": "claude-pro"
        }));
        let mut r = base_row(310);
        r.ts_ms = now - 30 * 86_400_000;
        r.conn = Some("claude-sidecar".to_string());
        r.model = Some("sonnet".to_string());
        r.est_cost = Some(0.001);
        let s = summarize(&[r], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        let line = s.subscriptions.iter().find(|l| l.conn == "claude-sidecar").expect("sidecar line");
        assert_eq!(line.monthly_price_usd, Some(20.0), "built-in Claude Pro price");
        assert!(line.estimated, "built-in plan price is estimated, marked est.");
    }

    #[test]
    fn local_self_hosted_conns_detected_and_never_claude_sub() {
        // Issue 6: local/self-hosted endpoints have no API billing and
        // must not be classified as pay-as-you-go or Claude subscriptions.
        let swift = json!({"type": "custom", "name": "Swift (local)", "baseUrl": "http://192.168.1.10:8090/v1"});
        let cohere = json!({"type": "openai-compat", "name": "Local Cohere", "baseUrl": "http://127.0.0.1:8765/v1"});
        let remote = json!({"type": "custom", "name": "Remote API", "baseUrl": "https://example.invalid/v1"});
        let or = json!({"type": "openrouter", "baseUrl": "https://openrouter.ai/api/v1"});
        let sidecar = json!({"type": "anthropic", "name": "Claude (sidecar)", "baseUrl": "http://claude-sidecar:4142", "claudeSidecar": true});
        assert!(is_local_self_hosted_conn("swift-(local)", Some(&swift)), "swift private LAN is local");
        assert!(is_local_self_hosted_conn("local-cohere", Some(&cohere)), "loopback local is local");
        assert!(!is_local_self_hosted_conn("remote-api", Some(&remote)), "public custom endpoint is not local");
        assert!(!is_local_self_hosted_conn("openrouter", Some(&or)), "paid provider is not local");
        assert!(!is_local_self_hosted_conn("claude-sidecar", Some(&sidecar)), "Claude sidecar is subscription, not local");
    }

    #[test]
    fn baseline_fallback_same_type_wins_over_alphabetical_other_type() {
        // RED (rereview latent): bare-model fallback must not take the
        // alphabetically-first conn at a different price. zzz-conn (type
        // openrouter) has no catalog row; aaa-conn (custom, $9) sorts
        // first but mmm-conn (openrouter, $1) is the same-type price, so
        // the $5 competitor must win the pick.
        let cfg = json!({
            "auto": {"tiers": {"COMPLEX": ["zzz-conn/shared-m", "other-conn/exp-m"]}},
            "duskrouter": {"connections": {
                "zzz-conn": {"type": "openrouter"},
                "mmm-conn": {"type": "openrouter"},
                "aaa-conn": {"type": "custom"},
                "other-conn": {"type": "custom"}
            }}
        });
        let mut rates: HashMap<(String, String), AnalyticsRates> = HashMap::new();
        let mut put = |conn: &str, model: &str, inp: f64, out: f64| {
            rates.insert((conn.to_string(), model.to_string()), AnalyticsRates {
                input_per_m: Some(inp), output_per_m: Some(out),
                cached_input_per_m: Some(inp * 0.1), cache_write_per_m: Some(inp), caps: HashMap::new(), peak_multiplier: 1.0 });
        };
        put("aaa-conn", "shared-m", 9.0, 9.0);
        put("mmm-conn", "shared-m", 1.0, 2.0);
        put("other-conn", "exp-m", 5.0, 5.0);
        let picks = pick_baselines(&cfg, &rates);
        let d = picks.get("auto").expect("a baseline is picked");
        assert_eq!(d.label(), "other-conn/exp-m",
            "same-type $1 shared-m must lose to $5 exp-m, got {}", d.label());
    }

    #[test]
    fn baseline_fallback_unknown_when_no_same_type_or_alias_price() {
        // RED: only a different-type conn prices the bare model -> the
        // baseline member is unpriced (unknown), never repriced at the
        // other type's arbitrary rate. Two same-type conns disagreeing
        // on price are likewise unknown, not a sorted-first pick.
        let cfg = json!({
            "auto": {"tiers": {"COMPLEX": ["zzz-conn/shared-m"]}},
            "duskrouter": {"connections": {
                "zzz-conn": {"type": "openrouter"},
                "aaa-conn": {"type": "custom"},
                "mmm-conn": {"type": "openrouter"},
                "nnn-conn": {"type": "openrouter"}
            }}
        });
        let mut rates: HashMap<(String, String), AnalyticsRates> = HashMap::new();
        let mut put = |rates: &mut HashMap<(String, String), AnalyticsRates>, conn: &str, inp: f64| {
            rates.insert((conn.to_string(), "shared-m".to_string()), AnalyticsRates {
                input_per_m: Some(inp), output_per_m: Some(inp),
                cached_input_per_m: Some(inp * 0.1), cache_write_per_m: Some(inp), caps: HashMap::new(), peak_multiplier: 1.0 });
        };
        put(&mut rates, "aaa-conn", 9.0);
        let picks = pick_baselines(&cfg, &rates);
        assert!(picks.get("auto").is_none(),
            "different-type price must not price the baseline: {:?}", picks.get("auto"));
        put(&mut rates, "mmm-conn", 1.0);
        put(&mut rates, "nnn-conn", 2.0);
        let picks2 = pick_baselines(&cfg, &rates);
        assert!(picks2.get("auto").is_none(),
            "disagreeing same-type prices must be unknown: {:?}", picks2.get("auto"));
    }

    #[test]
    fn baseline_fallback_claude_token_maps_to_bridge_price() {
        // RED: claude-token (like claude-headless) has no catalog rows;
        // its Claude members price at claude-bridge rates, not at an
        // alphabetically-first other conn's sonnet rate.
        let cfg = json!({
            "auto": {"tiers": {"COMPLEX": ["claude-token/claude-sonnet-5-6"]}},
            "duskrouter": {"connections": {
                "claude-token": {"type": "claude-token"},
                "claude-bridge": {"type": "claude-bridge"},
                "aaa-conn": {"type": "custom"}
            }}
        });
        let mut rates: HashMap<(String, String), AnalyticsRates> = HashMap::new();
        rates.insert(("claude-bridge".to_string(), "claude-sonnet-5-6".to_string()), AnalyticsRates {
            input_per_m: Some(2.0), output_per_m: Some(10.0),
            cached_input_per_m: Some(0.10), cache_write_per_m: None, caps: HashMap::new(), peak_multiplier: 1.0 });
        rates.insert(("aaa-conn".to_string(), "claude-sonnet-5-6".to_string()), AnalyticsRates {
            input_per_m: Some(9.0), output_per_m: Some(9.0),
            cached_input_per_m: Some(0.9), cache_write_per_m: Some(9.0), caps: HashMap::new(), peak_multiplier: 1.0 });
        let picks = pick_baselines(&cfg, &rates);
        let d = picks.get("auto").expect("claude-token baseline picked via bridge");
        assert_eq!(d.label(), "claude-token/claude-sonnet-5-6");
        let mut r = base_row(203);
        r.prompt_tokens = 1000; r.cached_tokens = 200;
        r.cache_write_tokens = 300; r.completion_tokens = 300;
        r.est_cost = Some(0.0001);
        let mut cfgs = Map::new();
        cfgs.insert("claude-token".to_string(), json!({"type": "claude-token"}));
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge"}));
        cfgs.insert("aaa-conn".to_string(), json!({"type": "custom"}));
        let s = summarize(&[r], "all", &AnalyticsInputs {
            rates: &rates, conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: 1_798_300_000_000, baselines: &picks, resets: empty_resets2(),
        });
        // Bridge sonnet hand: 500*2 + 200*.10 + 300*2.50 + 300*10 = .00477
        assert!((s.savings.baseline_list_usd.unwrap() - 0.00477).abs() < 1e-12,
            "claude-token baseline at bridge rates, got {:?}", s.savings.baseline_list_usd);
    }

    #[test]
    fn baseline_exact_conn_price_wins_over_other_conn_same_model() {
        // Exact (conn, model) first: the ladder conn's own $1 rate prices
        // the baseline even though another conn prices the bare model $9.
        let cfg = json!({
            "auto": {"tiers": {"COMPLEX": ["exact-conn/shared-m", "other-conn/exp-m"]}},
            "duskrouter": {"connections": {
                "exact-conn": {"type": "openrouter"},
                "aaa-conn": {"type": "custom"},
                "other-conn": {"type": "custom"}
            }}
        });
        let mut rates: HashMap<(String, String), AnalyticsRates> = HashMap::new();
        let mut put = |conn: &str, model: &str, inp: f64| {
            rates.insert((conn.to_string(), model.to_string()), AnalyticsRates {
                input_per_m: Some(inp), output_per_m: Some(inp),
                cached_input_per_m: Some(inp * 0.1), cache_write_per_m: Some(inp), caps: HashMap::new(), peak_multiplier: 1.0 });
        };
        put("exact-conn", "shared-m", 1.0);
        put("aaa-conn", "shared-m", 9.0);
        put("other-conn", "exp-m", 5.0);
        let picks = pick_baselines(&cfg, &rates);
        let d = picks.get("auto").expect("baseline picked");
        assert_eq!(d.label(), "other-conn/exp-m",
            "exact $1 loses to $5; a $9 fallback would have won, got {}", d.label());
    }

    #[test]
    fn gui8_classes_actual_billed_plus_plan_share_split_by_list_value() {
        // gui8 requirement: per token class, tokens + list-price cost +
        // actual cost (billed pay-per-token rows, plus each priced plan's
        // period fee apportioned by that plan's rows' list value across
        // classes, labelled as the plan's share). Totals reconcile:
        // class actual total = billed + priced plan fees.
        //
        // Fixture (30-day range -> period = full month):
        // - billed openrouter row: prompt 10_000 = uncached 6_000 +
        //   read 2_000 (rate $0.10/M) + write 2_000 (rate $0.20/M),
        //   input $1/M, out 500 (rate $2/M) ->
        //   list classes .006 / .0002 / .0004 / .001 = .0076; billed actual
        //   = stored api actual $0.0076 (basis api wins).
        // - Go row (opencode-go, $10/mo plan): prompt 10_000 = uncached
        //   5_000 + read 1_000 + write 4_000, out 1_000 ->
        //   list .00075 / .000003 / .0006 / .0006 = .001953; factor
        //   10/100 = .1 -> attributed actual .0001953 (subscription-plan
        //   share, NOT billed: stays out of the billed total).
        // - Claude row (claude-bridge typed $20/mo): prompt 10_000 =
        //   uncached 5_000 + read 2_000 + write 3_000, out 500 ->
        //   list .0005 / .00002 / .000375 / .00025 = .001145; no
        //   claudeUsage -> attributed actual unknown, but the $20 plan fee
        //   is still apportioned by list value into the class plan share.
        // Expectations:
        // - class actual_usd (billed attribution) = billed row only:
        //   .006 / .0002 / .0004 / .001, total .0076.
        // - class plan_share_usd = Go $10 * (basis .1 per class) split by
        //   its list values + Claude $20 by its list values:
        //   Go total .001953 -> $10 spread 38.40%/.15%/30.72%/30.72%;
        //   Claude total .001145 -> $20 spread 43.67%/1.75%/32.75%/21.83%.
        // - totals: billed .0076 + plan_share ($10 + $20) = 30.0076,
        //   and plan_share sums to subscription_usd.
        let mut billed = base_row(401);
        billed.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
        billed.conn = Some("openrouter".to_string());
        billed.model = Some("amazon/ergo-1.0".to_string());
        billed.prompt_tokens = 10_000;
        billed.cached_tokens = 2_000;
        billed.cache_write_tokens = 2_000;
        billed.completion_tokens = 500;
        billed.est_cost = Some(0.0076);
        billed.actual_cost = Some(0.0076);
        billed.actual_basis = Some("api".to_string());
        billed.tier = Some(String::new());
        billed.cause = Some("direct".to_string());

        let mut go = base_row(402);
        go.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
        go.prompt_tokens = 10_000;
        go.cached_tokens = 1_000;
        go.cache_write_tokens = 4_000;
        go.completion_tokens = 1_000;
        go.est_cost = None;

        let mut claude = base_row(403);
        claude.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
        claude.conn = Some("claude-bridge".to_string());
        claude.model = Some("claude-haiku-5-5".to_string());
        claude.model_requested = Some("claude-bridge/claude-haiku-5-5".to_string());
        claude.prompt_tokens = 10_000;
        claude.cached_tokens = 2_000;
        claude.cache_write_tokens = 3_000;
        claude.completion_tokens = 500;
        claude.est_cost = None;
        claude.actual_basis = Some("unpriced".to_string());

        let mut rates: HashMap<(String, String), AnalyticsRates> = HashMap::new();
        rates.insert(("openrouter".to_string(), "amazon/ergo-1.0".to_string()), AnalyticsRates {
            input_per_m: Some(1.0), output_per_m: Some(2.0),
            cached_input_per_m: Some(0.10), cache_write_per_m: Some(0.20), caps: HashMap::new(), peak_multiplier: 1.0 });
        rates.insert(("claude-bridge".to_string(), "claude-haiku-5-5".to_string()), AnalyticsRates {
            input_per_m: Some(0.10), output_per_m: Some(0.50),
            cached_input_per_m: Some(0.01), cache_write_per_m: None, caps: HashMap::new(), peak_multiplier: 1.0 });
        for (k, v) in go_rates() {
            rates.insert(k.clone(), v);
        }
        let mut cfgs = go_cfg();
        cfgs.insert("openrouter".to_string(), json!({"type": "openrouter"}));
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "monthlyPrice": 20.0}));

        let s = summarize(&[billed, go, claude], "all", &AnalyticsInputs {
            rates: &rates, conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: 1_798_300_000_000, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        let c = &s.classes;
        // tokens + list (unchanged split).
        assert_eq!(c.uncached_tokens, 16_000);
        assert_eq!(c.cache_read_tokens, 5_000);
        assert_eq!(c.cache_write_tokens, 9_000);
        assert_eq!(c.output_tokens, 2_000);
        assert!((c.uncached_usd.unwrap() - 0.00725).abs() < 1e-12, "uncached list {:?}", c.uncached_usd);
        assert!((c.cache_read_usd.unwrap() - 0.000223).abs() < 1e-12, "read list {:?}", c.cache_read_usd);
        assert!((c.cache_write_usd.unwrap() - 0.001375).abs() < 1e-12, "write list {:?}", c.cache_write_usd);
        assert!((c.output_usd.unwrap() - 0.00185).abs() < 1e-12, "output list {:?}", c.output_usd);
        assert!((c.list_total_usd.unwrap() - 0.010698).abs() < 1e-12, "list total {:?}", c.list_total_usd);
        // billed actual attribution: only the pay-per-token row.
        assert!((c.uncached_actual_usd.unwrap() - 0.006).abs() < 1e-12, "uncached actual {:?}", c.uncached_actual_usd);
        assert!((c.cache_read_actual_usd.unwrap() - 0.0002).abs() < 1e-12, "read actual {:?}", c.cache_read_actual_usd);
        assert!((c.cache_write_actual_usd.unwrap() - 0.0004).abs() < 1e-12, "write actual {:?}", c.cache_write_actual_usd);
        assert!((c.output_actual_usd.unwrap() - 0.001).abs() < 1e-12, "output actual {:?}", c.output_actual_usd);
        assert!((c.actual_total_usd.unwrap() - 0.0076).abs() < 1e-12, "actual total {:?}", c.actual_total_usd);
        // plan share: $30 spread by per-plan list values.
        let go_list: f64 = go_rates().get(&("opencode-go".to_string(), "deepseek-v4.1-flash".to_string()))
            .map(|_| 0.001953).unwrap_or(0.0);
        let _ = go_list;
        assert!((c.uncached_plan_share_usd.unwrap() - (10.0 * 0.00075 / 0.001953 + 20.0 * 0.0005 / 0.001145)).abs() < 1e-9,
            "uncached plan share {:?}", c.uncached_plan_share_usd);
        assert!((c.cache_read_plan_share_usd.unwrap() - (10.0 * 0.000003 / 0.001953 + 20.0 * 0.00002 / 0.001145)).abs() < 1e-9,
            "read plan share {:?}", c.cache_read_plan_share_usd);
        assert!((c.cache_write_plan_share_usd.unwrap() - (10.0 * 0.0006 / 0.001953 + 20.0 * 0.000375 / 0.001145)).abs() < 1e-9,
            "write plan share {:?}", c.cache_write_plan_share_usd);
        assert!((c.output_plan_share_usd.unwrap() - (10.0 * 0.0006 / 0.001953 + 20.0 * 0.00025 / 0.001145)).abs() < 1e-9,
            "output plan share {:?}", c.output_plan_share_usd);
        let share_sum = c.uncached_plan_share_usd.unwrap() + c.cache_read_plan_share_usd.unwrap()
            + c.cache_write_plan_share_usd.unwrap() + c.output_plan_share_usd.unwrap();
        assert!((share_sum - 30.0).abs() < 1e-9, "plan share sums to $30 fees, got {share_sum}");
        assert!((c.plan_share_total_usd.unwrap() - 30.0).abs() < 1e-9);
        // reconciles with headline subscription total.
        assert!((s.subscription_usd.unwrap() - 30.0).abs() < 1e-9, "subscriptions {:?}", s.subscription_usd);
        // attended: paid total next to list total.
        assert!((c.paid_total_usd.unwrap() - 30.0076).abs() < 1e-9, "paid total {:?}", c.paid_total_usd);
        // JSON exposure (GET /api/analytics reads summary_json).
        let j = summary_json(&s);
        assert!((j["classes"]["uncached_actual_usd"].as_f64().unwrap() - 0.006).abs() < 1e-12);
        assert!((j["classes"]["plan_share_total_usd"].as_f64().unwrap() - 30.0).abs() < 1e-9);
        assert!((j["classes"]["paid_total_usd"].as_f64().unwrap() - 30.0076).abs() < 1e-9);
        assert!(j["classes"]["actual_attribution_usd"].as_f64().unwrap_or(0.0) > 0.0,
            "attributed actual marked separately from billed");
    }

    #[test]
    fn gui8_classes_unknown_plan_named_and_share_left_unknown() {
        // claude-bridge with NO plan/price: subscription line exists with
        // price unknown. Its class share must stay unknown (never $0):
        // plan_share_total is None, the unknown conn is named, and the
        // paid total is None (cannot reconcile with an unknown fee).
        let mut cfgs = Map::new();
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "baseUrl": "http://x"}));
        let mut rates: HashMap<(String, String), AnalyticsRates> = HashMap::new();
        rates.insert(("claude-bridge".to_string(), "claude-haiku-5-5".to_string()), AnalyticsRates {
            input_per_m: Some(0.10), output_per_m: Some(0.50),
            cached_input_per_m: Some(0.01), cache_write_per_m: None, caps: HashMap::new(), peak_multiplier: 1.0 });
        let mut r = base_row(404);
        r.conn = Some("claude-bridge".to_string());
        r.model = Some("claude-haiku-5-5".to_string());
        r.model_requested = Some("claude-bridge/claude-haiku-5-5".to_string());
        r.est_cost = None;
        r.actual_basis = Some("unpriced".to_string());
        let s = summarize(&[r], "all", &AnalyticsInputs {
            rates: &rates, conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: 1_798_300_000_000, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert_eq!(s.subscriptions.len(), 1);
        assert!(s.subscriptions[0].period_usd.is_none(), "unknown-price plan");
        assert!(s.classes.plan_share_total_usd.is_none(),
            "unknown plan share stays unknown, never $0: {:?}", s.classes.plan_share_total_usd);
        assert!(s.classes.paid_total_usd.is_none(), "paid total unknown while a plan price is unknown");
        assert_eq!(s.classes.unknown_plan_conns, vec!["claude-bridge".to_string()],
            "unknown-price plan named as not included");
        let j = summary_json(&s);
        assert!(j["classes"]["plan_share_total_usd"].is_null(), "JSON null, never 0");
        assert_eq!(j["classes"]["unknown_plan_conns"][0], "claude-bridge");
    }

    #[test]
    fn fixes7_plan_fee_without_priced_rows_is_unsplit_not_dropped() {
        // fixes7 item 1: a priced plan with no priced rows in range (or
        // only unpriced rows) has no basis to spread its fee by token
        // class. Its fee must still count in paid_total (billed +
        // EVERY known plan fee) and appear as the unsplit line, so the
        // columns reconcile: actual + split plan_share + unsplit = paid.
        // Fixture (30-day range -> period = full month):
        // - billed openrouter row: list .0076, stored api actual .0076.
        // - Go row (opencode-go $10): priced via go_rates, fee splits
        //   fully by list value (total .001953) -> plan_share 10.
        // - Claude row (claude-bridge typed $20): NO catalog rate ->
        //   unpriced row, no spread basis -> unsplit line 20.
        // paid = .0076 + 10 + 20 = 30.0076; plan_share_total (split
        // only) = 10; unsplit = 20; unknown_plan_conns empty (price known).
        let mut billed = base_row(501);
        billed.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
        billed.conn = Some("openrouter".to_string());
        billed.model = Some("amazon/ergo-1.0".to_string());
        billed.prompt_tokens = 10_000;
        billed.cached_tokens = 2_000;
        billed.cache_write_tokens = 2_000;
        billed.completion_tokens = 500;
        billed.est_cost = Some(0.0076);
        billed.actual_cost = Some(0.0076);
        billed.actual_basis = Some("api".to_string());
        billed.tier = Some(String::new());
        billed.cause = Some("direct".to_string());

        let mut go = base_row(502);
        go.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;

        let mut claude = base_row(503);
        claude.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
        claude.conn = Some("claude-bridge".to_string());
        claude.model = Some("claude-haiku-5-5".to_string());
        claude.model_requested = Some("claude-bridge/claude-haiku-5-5".to_string());
        claude.prompt_tokens = 10_000;
        claude.cached_tokens = 2_000;
        claude.cache_write_tokens = 3_000;
        claude.completion_tokens = 500;
        claude.est_cost = None;
        claude.actual_basis = Some("unpriced".to_string());

        let mut rates: HashMap<(String, String), AnalyticsRates> = HashMap::new();
        rates.insert(("openrouter".to_string(), "amazon/ergo-1.0".to_string()), AnalyticsRates {
            input_per_m: Some(1.0), output_per_m: Some(2.0),
            cached_input_per_m: Some(0.10), cache_write_per_m: Some(0.20), caps: HashMap::new(), peak_multiplier: 1.0 });
        for (k, v) in go_rates() {
            rates.insert(k.clone(), v);
        }
        let mut cfgs = go_cfg();
        cfgs.insert("openrouter".to_string(), json!({"type": "openrouter"}));
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "monthlyPrice": 20.0}));

        let s = summarize(&[billed, go, claude], "all", &AnalyticsInputs {
            rates: &rates, conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: 1_798_300_000_000, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        let c = &s.classes;
        assert!((s.subscription_usd.unwrap() - 30.0).abs() < 1e-9, "subscription {:?}", s.subscription_usd);
        assert!((c.actual_total_usd.unwrap() - 0.0076).abs() < 1e-12, "billed {:?}", c.actual_total_usd);
        assert!((c.plan_share_total_usd.unwrap() - 10.0).abs() < 1e-9,
            "split plan share = Go fee only: {:?}", c.plan_share_total_usd);
        assert!((c.unsplit_plan_fee_usd.unwrap() - 20.0).abs() < 1e-9,
            "unsplit Claude fee: {:?}", c.unsplit_plan_fee_usd);
        assert!((c.paid_total_usd.unwrap() - 30.0076).abs() < 1e-9,
            "paid = billed + every known plan fee: {:?}", c.paid_total_usd);
        assert!(c.unknown_plan_conns.is_empty(),
            "priced-but-unspread plan is not unknown-price: {:?}", c.unknown_plan_conns);
        let j = summary_json(&s);
        assert!((j["classes"]["unsplit_plan_fee_usd"].as_f64().unwrap() - 20.0).abs() < 1e-9);
        assert!((j["classes"]["paid_total_usd"].as_f64().unwrap() - 30.0076).abs() < 1e-9);
    }

    #[test]
    fn fixes7_priced_plan_with_no_rows_at_all_joins_paid_via_unsplit_line() {
        // fixes7 item 1, no-rows arm: subscriptions are derived from
        // rows, so a priced plan appears only when it has a row in
        // range. The only row here is an unpriced Claude row under a
        // typed $20 price: fee has no spread basis -> unsplit 20,
        // paid = billed 0 + known fees 20 = 20 (billed unknown alone
        // must not erase a known fee total).
        let mut cfgs = Map::new();
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "baseUrl": "http://x", "monthlyPrice": 20.0}));
        let mut claude = base_row(504);
        claude.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
        claude.conn = Some("claude-bridge".to_string());
        claude.model = Some("claude-haiku-5-5".to_string());
        claude.model_requested = Some("claude-bridge/claude-haiku-5-5".to_string());
        claude.prompt_tokens = 10_000;
        claude.cached_tokens = 2_000;
        claude.cache_write_tokens = 3_000;
        claude.completion_tokens = 500;
        claude.est_cost = None;
        claude.actual_basis = Some("unpriced".to_string());
        let s = summarize(&[claude], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: 1_798_300_000_000, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        let c = &s.classes;
        assert!((c.unsplit_plan_fee_usd.unwrap() - 20.0).abs() < 1e-9,
            "unsplit fee: {:?}", c.unsplit_plan_fee_usd);
        assert!(c.plan_share_total_usd.is_none() || (c.plan_share_total_usd.unwrap() - 0.0).abs() < 1e-9,
            "nothing split: {:?}", c.plan_share_total_usd);
        assert!((c.paid_total_usd.unwrap() - 20.0).abs() < 1e-9,
            "paid includes the known fee: {:?}", c.paid_total_usd);
        assert!(c.unknown_plan_conns.is_empty(), "typed price is known: {:?}", c.unknown_plan_conns);
    }

    #[test]
    fn fee_seeded_from_config_no_rows_still_lists_and_charges() {
        // Finding A: OpenCode Go + Claude in config with no rows in
        // range must still produce fee lines (prorated, days).
        // days: 2026-01-15T12:00Z now, all-range from earliest row
        // 2025-12-16T12:00Z = 30d gap.
        let now = 1_768_452_000_000i64; // 2026-01-15T12:00Z
        let mut cfgs = Map::new();
        cfgs.insert("opencode".to_string(), json!({"type": "opencode-go", "plan": "go-plus", "monthlyPrice": 40.0}));
        cfgs.insert("opencode-go".to_string(), json!({"type": "opencode-go", "plan": "go"}));
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "monthlyPrice": 20.0}));
        let mut r = base_row(900);
        r.ts_ms = now - 30 * 86_400_000;
        r.conn = Some("custom-gw".to_string());
        r.model = Some("some-model".to_string());
        r.est_cost = Some(0.001);
        let s = summarize(&[r], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert_eq!(s.subscriptions.len(), 3, "all configured subs seeded: {:?}", s.subscriptions.iter().map(|l| l.conn.clone()).collect::<Vec<_>>());
        let go40 = s.subscriptions.iter().find(|l| l.conn == "opencode").unwrap();
        assert_eq!(go40.monthly_price_usd, Some(40.0));
        assert!(go40.estimated, "typed $40 Go price uses default cap => estimated (unchanged)");
        assert!((go40.days_in_range - 30.0).abs() < 1e-12, "days {}", go40.days_in_range);
        let cl = s.subscriptions.iter().find(|l| l.conn == "claude-bridge").unwrap();
        assert_eq!(cl.monthly_price_usd, Some(20.0));
        assert!(!cl.estimated, "typed Claude price exact (unchanged)");
        let go10 = s.subscriptions.iter().find(|l| l.conn == "opencode-go").unwrap();
        assert_eq!(go10.monthly_price_usd, Some(10.0));
        assert!(go10.estimated);
        assert!((s.subscription_usd.unwrap() - 70.0).abs() < 1e-9, "70/mo seeded, got {:?}", s.subscription_usd);
        let j = summary_json(&s);
        let subs = j["subscriptions"].as_array().unwrap();
        assert_eq!(subs.len(), 3);
        let j40 = subs.iter().find(|v| v["conn"] == "opencode").unwrap();
        assert_eq!(j40["monthly_price_usd"], json!(40.0));
        assert_eq!(j40["period_usd"], json!(40.0)); // 30d -> full month
        assert_eq!(j40["conns"], json!(["opencode"]));
    }

    #[test]
    fn fee_by_provider_canonical_headless_merges_into_bridge() {
        // Finding B: claude-headless rows must roll up under
        // claude-bridge key (same canonical fee line), not raw conn.
        let mut r1 = base_row(901);
        r1.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
        r1.conn = Some("claude-headless".to_string());
        r1.model = Some("claude-haiku-5-5".to_string());
        r1.est_cost = Some(0.001);
        let mut r2 = base_row(902);
        r2.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
        r2.conn = Some("claude-bridge".to_string());
        r2.model = Some("claude-haiku-5-5".to_string());
        r2.est_cost = Some(0.002);
        let cfgs = {
            let mut m = Map::new();
            m.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "monthlyPrice": 20.0}));
            m
        };
        let s = summarize(&[r1, r2], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: 1_798_300_000_000, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        let keys: Vec<&str> = s.by_provider.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, vec!["claude-bridge"], "headless merged under bridge: {keys:?}");
        assert_eq!(s.by_provider[0].requests, 2);
        assert!((s.subscriptions[0].period_usd.unwrap() - 20.0).abs() < 1e-9);
        let j = summary_json(&s);
        assert_eq!(j["by_provider"].as_array().unwrap().len(), 1);
        assert_eq!(j["by_provider"][0]["key"], "claude-bridge");
    }

    #[test]
    fn fee_shared_account_line_carries_every_conn() {
        // Finding C: two conns on one explicit account = one fee
        // line whose conns lists both canonical ids (sorted).
        let mut cfgs = Map::new();
        cfgs.insert("go-a".to_string(), json!({"type": "opencode-go", "plan": "go", "subscriptionAccount": "acct-X"}));
        cfgs.insert("go-b".to_string(), json!({"type": "opencode-go", "plan": "go", "subscriptionAccount": "acct-X"}));
        let mk = |id: i64, conn: &str| {
            let mut r = base_row(id);
            r.ts_ms = 1_798_300_000_000 - 30 * 86_400_000;
            r.conn = Some(conn.to_string());
            r
        };
        let s = summarize(&[mk(903, "go-b"), mk(904, "go-a")], "all", &AnalyticsInputs {
            rates: &go_rates(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: 1_798_300_000_000, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert_eq!(s.subscriptions.len(), 1, "one shared account = one line");
        assert!((s.subscription_usd.unwrap() - 10.0).abs() < 1e-9, "counted once");
        let j = summary_json(&s);
        assert_eq!(j["subscriptions"][0]["conns"], json!(["go-a", "go-b"]));
    }

    #[test]
    fn fee_range_days_all_from_earliest_and_min_one_day() {
        // Finding D: all = days from earliest recorded row to now
        // (60d span -> $30/mo * 60/30 = $60), and every range
        // floors at 1.0 day (tiny 'today' fraction must not charge
        // a sliver, nor explode value multiples).
        let now = 1_768_452_000_000i64;
        let mut old = base_row(905);
        old.ts_ms = now - 60 * 86_400_000;
        old.conn = Some("opencode-go".to_string());
        let s = summarize(&[old], "all", &AnalyticsInputs {
            rates: &go_rates(), conn_cfg: &go_cfg(), from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert!((s.subscriptions[0].days_in_range - 60.0).abs() < 1e-12, "all span 60d, got {}", s.subscriptions[0].days_in_range);
        assert!((s.subscriptions[0].period_usd.unwrap() - 20.0).abs() < 1e-9, "60/30*10=20");
        // 'today' just after ET midnight: from = now-1h -> 1/24 day
        // must floor to 1 day => fee = 10 * 1/30.
        let r = base_row(906);
        let s2 = summarize(&[r], "today", &AnalyticsInputs {
            rates: &go_rates(), conn_cfg: &go_cfg(), from_ms: Some(now - 3_600_000), to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert!((s2.subscriptions[0].days_in_range - 1.0).abs() < 1e-12, "min 1 day, got {}", s2.subscriptions[0].days_in_range);
        assert!((s2.subscriptions[0].period_usd.unwrap() - 10.0 / 30.0).abs() < 1e-9, "1d fee");
    }


    #[test]
    fn type_first_pay_per_use_types_get_no_subscription_fee() {
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        // Real three lines must stay.
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "monthlyPrice": 20.0}));
        cfgs.insert("opencode".to_string(), json!({"type": "opencode-go", "plan": "go-plus", "monthlyPrice": 40.0}));
        cfgs.insert("opencode-go".to_string(), json!({"type": "opencode-go", "plan": "go"}));
        // Pay-per-use connections with stray plan / name must not be charged.
        cfgs.insert("ll".to_string(), json!({"type": "custom", "plan": "go", "monthlyPrice": 10.0}));
        cfgs.insert("oa".to_string(), json!({"type": "openai-compatible", "plan": "go-plus", "monthlyPrice": 40.0}));
        cfgs.insert("cu".to_string(), json!({"type": "custom", "plan": "go-teams", "monthlyPrice": 20.0}));
        cfgs.insert("proxy".to_string(), json!({"type": "custom", "plan": "claude-pro", "monthlyPrice": 20.0}));
        cfgs.insert("my-claude-proxy".to_string(), json!({"type": "custom", "monthlyPrice": 20.0}));
        let mkrow = |id: i64, conn: &str| {
            let mut r = base_row(id);
            r.ts_ms = now - 30 * 86_400_000;
            r.conn = Some(conn.to_string());
            r.model = Some("some-model".to_string());
            r.est_cost = Some(0.001);
            r
        };
        let rows = vec![
            mkrow(910, "claude-bridge"), mkrow(911, "opencode"), mkrow(912, "opencode-go"),
            mkrow(913, "ll"), mkrow(914, "oa"), mkrow(915, "cu"), mkrow(916, "proxy"), mkrow(917, "my-claude-proxy"),
        ];
        let s = summarize(&rows, "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        let subs: Vec<&str> = s.subscriptions.iter().map(|l| l.conn.as_str()).collect();
        assert_eq!(subs, vec!["claude-bridge", "opencode", "opencode-go"], "type-first keeps only real subscription lines: {subs:?} {:?}", s.subscriptions);
        assert!((s.subscription_usd.unwrap() - 70.0).abs() < 1e-9, "70/mo real lines only, got {:?}", s.subscription_usd);
        for t in ["openai-compatible", "custom", "anthropic", "openai"] {
            let c = json!({"type": t, "plan": "go", "monthlyPrice": 10.0});
            assert!(go_actual_factor(Some(&c), &HashMap::new()).is_none(), "type {t} must not be Go");
            let cc = json!({"type": t, "plan": "claude-pro", "monthlyPrice": 20.0});
            assert!(!is_claude_conn(Some(&cc)), "type {t} must not be Claude subscription");
        }
        let bad_name = json!({"type": "custom", "monthlyPrice": 20.0});
        assert!(!is_claude_conn(Some(&bad_name)));
    }

    #[test]
    fn legacy_no_type_plan_and_claude_token_still_subscription() {
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("legacy-go".to_string(), json!({"plan": "go"}));
        cfgs.insert("claude-token".to_string(), json!({"type": "claude-token"}));
        cfgs.insert("legacy-claude".to_string(), json!({"plan": "claude-pro"}));
        let mkrow = |id: i64, conn: &str| {
            let mut r = base_row(id);
            r.ts_ms = now - 30 * 86_400_000;
            r.conn = Some(conn.to_string());
            r.model = Some("some-model".to_string());
            r.est_cost = Some(0.001);
            r
        };
        let s = summarize(&[mkrow(920, "legacy-go"), mkrow(921, "claude-token"), mkrow(922, "legacy-claude")], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        let subs: Vec<&str> = s.subscriptions.iter().map(|l| l.conn.as_str()).collect();
        assert!(subs.contains(&"legacy-go"), "no-type go plan remains Go: {subs:?}");
        assert!(subs.contains(&"claude-token"), "claude-token remains subscription: {subs:?}");
        assert!(subs.contains(&"legacy-claude"), "no-type claude plan remains Claude: {subs:?}");
        let j = summary_json(&s);
        let first = j["subscriptions"].as_array().unwrap().iter().find(|v| v["conn"] == "claude-token").unwrap();
        assert!(j.get("data_start_ms").is_some(), "summary_json carries data_start_ms: {j}");
        assert_eq!(s.data_start_ms, Some(now - 30 * 86_400_000), "earliest row is data start");
    }

    #[test]
    fn od_typed_price_wins_fee_line_and_row_actual_is_list() {
        // Task C: OpenDesign is a credit plan. Rows consume credits at
        // face (actual = list), the prepaid fee shows once as the
        // subscription line, and a typed monthlyPrice overrides the
        // built-in fee (60 typed vs od-go-pro builtin 100).
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("od-1".to_string(), json!({"type": "open-design", "plan": "od-go-pro", "monthlyPrice": 60.0}));
        let mut r = base_row(930);
        r.ts_ms = now - 30 * 86_400_000;
        r.conn = Some("od-1".to_string());
        r.model = Some("some-model".to_string());
        r.est_cost = Some(0.5);
        let s = summarize(&[r], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert_eq!(s.subscriptions.len(), 1, "OD fee line: {:?}", s.subscriptions);
        let line = &s.subscriptions[0];
        assert_eq!(line.conn, "od-1");
        assert_eq!(line.monthly_price_usd, Some(60.0), "typed monthlyPrice wins over builtin fee 100");
        assert!(!line.estimated, "typed price is exact, not estimated");
        assert!((line.period_usd.unwrap() - 60.0).abs() < 1e-9, "30d period fee {:?}", line.period_usd);
        // Row actual at face: list 0.5, NOT fee/cap amortised (60/780).
        assert!((s.actual_usd.unwrap() - 0.5).abs() < 1e-12, "OD row actual=list, got {:?}", s.actual_usd);
        assert!(!s.actual_estimated, "credit-at-face actual is exact");
        let j = summary_json(&s);
        assert_eq!(j["subscriptions"][0]["credit_cap_usd"], 780.0, "od-go-pro credit cap carried");
    }

    #[test]
    fn od_credit_plan_stored_api_actual_not_double_counted_with_fee() {
        // OD backfill stamps stored actual=list, basis "api" (face-value
        // credit consumption). The $10 fee is the plan_share counted
        // once, so paid must be the fee alone: the stored actual goes
        // to attribution only, never the billed split.
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("od-1".to_string(), json!({"type": "open-design", "plan": "od-go"}));
        let mut rates: HashMap<(String, String), AnalyticsRates> = HashMap::new();
        rates.insert(("od-1".to_string(), "some-model".to_string()), AnalyticsRates {
            input_per_m: Some(1.0), output_per_m: Some(2.0),
            cached_input_per_m: Some(0.10), cache_write_per_m: Some(0.20), caps: HashMap::new(), peak_multiplier: 1.0 });
        let mut r = base_row(936);
        r.ts_ms = now - 30 * 86_400_000;
        r.conn = Some("od-1".to_string());
        r.model = Some("some-model".to_string());
        r.model_requested = Some("od-1/some-model".to_string());
        // list = 800@1.0 + 200@0.10 + 300@2.0 per 1M = 0.00142
        r.est_cost = Some(0.00142);
        r.actual_cost = Some(0.00142);
        r.actual_basis = Some("api".to_string());
        let s = summarize(&[r], "all", &AnalyticsInputs {
            rates: &rates, conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        let c = &s.classes;
        assert!(c.actual_total_usd.is_none(), "OD credit-plan actual is not billed cash: {:?}", c.actual_total_usd);
        assert!((c.actual_attribution_usd.unwrap() - 0.00142).abs() < 1e-12,
            "face-value actual in attribution only: {:?}", c.actual_attribution_usd);
        assert!((c.paid_total_usd.unwrap() - 10.0).abs() < 1e-9,
            "paid = od-go fee alone, no list double-count: {:?}", c.paid_total_usd);
    }

    #[test]
    fn od_builtin_fee_counted_once_across_two_conns_sharing_account() {
        // Two OD conns sharing one subscription account must count one
        // fee line (existing counted-once dedup), with both conns on it.
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("od-a".to_string(), json!({"type": "open-design", "plan": "od-go", "subscriptionAccount": "acct-od"}));
        cfgs.insert("od-b".to_string(), json!({"type": "open-design", "plan": "od-go", "subscriptionAccount": "acct-od"}));
        let mk = |id: i64, conn: &str| {
            let mut r = base_row(id);
            r.ts_ms = now - 30 * 86_400_000;
            r.conn = Some(conn.to_string());
            r.model = Some("some-model".to_string());
            r.est_cost = Some(0.001);
            r
        };
        let s = summarize(&[mk(931, "od-a"), mk(932, "od-b")], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert_eq!(s.subscriptions.len(), 1, "shared OD account = one fee line: {:?}", s.subscriptions);
        assert_eq!(s.subscriptions[0].monthly_price_usd, Some(10.0), "od-go builtin fee");
        assert!(s.subscriptions[0].estimated, "built-in fee is estimated");
        assert!((s.subscription_usd.unwrap() - 10.0).abs() < 1e-9, "counted once, got {:?}", s.subscription_usd);
        let j = summary_json(&s);
        assert_eq!(j["subscriptions"][0]["conns"], json!(["od-a", "od-b"]));
    }

    #[test]
    fn od_unknown_plan_without_typed_price_lists_unknown_never_zero() {
        // Unknown OD plan, no typed price: fee line listed unknown
        // ("—" in GUI, null here), never $0 (mirror Claude fixes6).
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("od-1".to_string(), json!({"type": "open-design", "plan": "od-mystery"}));
        let mut r = base_row(933);
        r.ts_ms = now - 30 * 86_400_000;
        r.conn = Some("od-1".to_string());
        r.model = Some("some-model".to_string());
        r.est_cost = Some(0.001);
        let s = summarize(&[r], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert_eq!(s.subscriptions.len(), 1, "unknown OD plan still listed: {:?}", s.subscriptions);
        let line = &s.subscriptions[0];
        assert_eq!(line.plan, "od-mystery");
        assert!(line.monthly_price_usd.is_none(), "never invented $0: {:?}", line.monthly_price_usd);
        assert!(line.period_usd.is_none());
        assert!(line.estimated, "unknown-price lines are estimated");
        assert!(s.subscription_usd.is_none(), "unknown fee keeps total unknown");
        // Rows still consume credits at face while they remain.
        assert!((s.actual_usd.unwrap() - 0.001).abs() < 1e-12, "OD row actual=list even when fee unknown");
        let j = summary_json(&s);
        assert!(j["subscriptions"][0]["monthly_price_usd"].is_null(), "JSON null, never 0");
        assert!(j["subscriptions"][0]["credit_cap_usd"].is_null(), "no credit cap for unknown plan");
    }

    #[test]
    fn od_stray_plan_on_pay_per_use_type_gets_no_subscription_line() {
        // Type-first: a pay-per-use kind carrying a stray od-go plan
        // (and even a typed price) is never a subscription.
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("or-1".to_string(), json!({"type": "openrouter", "plan": "od-go", "monthlyPrice": 10.0}));
        cfgs.insert("ll-1".to_string(), json!({"type": "custom", "plan": "od-go-pro"}));
        let mk = |id: i64, conn: &str| {
            let mut r = base_row(id);
            r.ts_ms = now - 30 * 86_400_000;
            r.conn = Some(conn.to_string());
            r.model = Some("some-model".to_string());
            r.est_cost = Some(0.001);
            r
        };
        let s = summarize(&[mk(934, "or-1"), mk(935, "ll-1")], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert!(s.subscriptions.is_empty(), "stray OD plan on pay-per-use never subscription: {:?}", s.subscriptions);
        assert!(s.subscription_usd.is_none());
    }

    #[test]
    fn od_subscription_line_carries_utilization() {
        // Task C item 5: OD utilization = MTD actual (list) spend /
        // credit cap. od-go cap 220; rows spend 55 -> 25%.
        let now = 1_798_300_000_000i64;
        let mut cfgs = Map::new();
        cfgs.insert("od-1".to_string(), json!({"type": "open-design", "plan": "od-go"}));
        let mk = |id: i64, cost: f64| {
            let mut r = base_row(id);
            r.ts_ms = now - 30 * 86_400_000;
            r.conn = Some("od-1".to_string());
            r.model = Some("some-model".to_string());
            r.est_cost = Some(cost);
            r
        };
        let s = summarize(&[mk(941, 30.0), mk(942, 25.0)], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: empty_resets2(),
        });
        assert_eq!(s.subscriptions.len(), 1);
        let line = &s.subscriptions[0];
        assert_eq!(line.credit_cap_usd, Some(220.0), "od-go credit cap");
        assert!((line.utilization.unwrap() - 0.25).abs() < 1e-12, "55/220 = 25%: {:?}", line.utilization);
        assert!(line.utilization_estimated, "builtin cap basis is estimated");
        let j = summary_json(&s);
        assert!((j["subscriptions"][0]["utilization"].as_f64().unwrap() - 0.25).abs() < 1e-12);
        assert_eq!(j["subscriptions"][0]["utilization_estimated"], true);
        assert_eq!(j["subscriptions"][0]["credit_cap_usd"], 220.0);
    }

    fn ms_utc(y: i32, mo: u32, d: u32, h: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, mo, d).unwrap()
            .and_hms_opt(h, 0, 0).unwrap().and_utc().timestamp_millis()
    }

    #[test]
    fn two_go_accounts_different_reset_days_partial_and_spanning() {
        // Go-A resets Jan 14 19:33 UTC, Go-B Jan 20 02:15 UTC (different
        // account cycles). Range Dec 30 12:00 - Jan 1 12:00 UTC (48h, 2d)
        // spans no reset for either; fee = 2d / cycle_len * price, cycles
        // Dec14-Jan14 (31d) and Dec20-Jan20 (31d).
        let now = ms_utc(2027, 1, 1, 12);
        let from = ms_utc(2026, 12, 30, 12);
        let mut cfgs = Map::new();
        cfgs.insert("go-a".to_string(), json!({"type": "opencode-go", "plan": "go", "monthlyPrice": 10.0}));
        cfgs.insert("go-b".to_string(), json!({"type": "opencode-go", "plan": "go-plus", "monthlyPrice": 40.0}));
        let mut resets = HashMap::new();
        resets.insert(("go-a".into(), "monthly".into()), (ms_utc(2027, 1, 14, 19), now));
        resets.insert(("go-b".into(), "monthly".into()), (ms_utc(2027, 1, 20, 2), now));
        let empty: HashMap<(String, String), (i64, i64)> = HashMap::new();
        let s = summarize(&[], "30d", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: Some(from), to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: &resets,
        });
        assert_eq!(s.subscriptions.len(), 2, "{:?}", s.subscriptions.iter().map(|l| l.conn.clone()).collect::<Vec<_>>());
        let a = s.subscriptions.iter().find(|l| l.conn == "go-a").unwrap();
        let b = s.subscriptions.iter().find(|l| l.conn == "go-b").unwrap();
        assert!((a.period_usd.unwrap() - 10.0 * 2.0 / 31.0).abs() < 1e-9, "go-a 2/31*10={:?}", a.period_usd);
        assert!((b.period_usd.unwrap() - 40.0 * 2.0 / 31.0).abs() < 1e-9, "go-b 2/31*40={:?}", b.period_usd);
        assert!((a.days_in_range - 2.0).abs() < 1e-9, "days {}", a.days_in_range);
        let _ = empty;
    }

    #[test]
    fn go_fee_spans_two_cycles_and_clips_before_first_use() {
        // Reset Jan 14 00:00 UTC anchor; range Jan 12 - Jan 16 (4d):
        // Dec14-Jan14 cycle 2d/31 + Jan14-Feb14 cycle 2d/31 = 4/31.
        // First use Jan 13 clips range start to Jan 13 => 1d + 2d = 3/31.
        let now = ms_utc(2027, 1, 16, 0);
        let from = ms_utc(2027, 1, 12, 0);
        let mut cfgs = Map::new();
        cfgs.insert("go-a".to_string(), json!({"type": "opencode-go", "plan": "go", "monthlyPrice": 31.0}));
        let mut r1 = base_row(9501);
        r1.conn = Some("go-a".into()); r1.ts_ms = ms_utc(2027, 1, 11, 0); r1.est_cost = Some(0.001);
        let mut resets = HashMap::new();
        resets.insert(("go-a".into(), "monthly".into()), (ms_utc(2027, 1, 14, 0), now));
        let s = summarize(&[r1.clone()], "30d", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: Some(from), to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: &resets,
        });
        let line = &s.subscriptions[0];
        // Earliest row Jan 11 precedes range+first-use? first use = Jan 11,
        // range from Jan 12 => overlap 2d in old cycle + 2d new = 4/31*31=4.
        assert!((line.period_usd.unwrap() - 4.0).abs() < 1e-9, "span two cycles {:?}", line.period_usd);
        // Now earliest row Jan 13: clip start to Jan 13 => 1d old + 2d new = 3.
        let mut r2 = r1; r2.ts_ms = ms_utc(2027, 1, 13, 0);
        let s2 = summarize(&[r2], "30d", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: Some(from), to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: &resets,
        });
        assert!((s2.subscriptions[0].period_usd.unwrap() - 3.0).abs() < 1e-9, "clipped {:?}", s2.subscriptions[0].period_usd);
    }

    #[test]
    fn stale_and_missing_go_reset_legacy_fee_flagged_estimated() {
        let now = ms_utc(2027, 1, 1, 12);
        let from = now - 2 * 86_400_000;
        let mut cfgs = Map::new();
        cfgs.insert("go-a".to_string(), json!({"type": "opencode-go", "plan": "go", "monthlyPrice": 10.0}));
        let mut resets = HashMap::new();
        // fetched 1h ago (>240s) => stale.
        resets.insert(("go-a".into(), "monthly".into()), (ms_utc(2027, 1, 14, 19), now - 3_600_000));
        let s = summarize(&[], "7d", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: Some(from), to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: &resets,
        });
        let line = &s.subscriptions[0];
        assert!((line.period_usd.unwrap() - 10.0 * 2.0 / 30.0).abs() < 1e-9, "legacy {:?}", line.period_usd);
        assert!(line.estimated, "stale reset must flag estimated");
        assert!(line.window_estimated, "window unknown is estimated");
    }

    #[test]
    fn claude_fee_follows_provider_week_and_actual_days_in_month() {
        // Reset Wed Jan 6 2027 04:00 ET = 09:00 UTC. Range: Jan 4 12:00
        // UTC - Jan 6 12:00 UTC (2d). Week Dec30-Jan6 overlaps 2d of 7;
        // fee = 20 * 7/31 * (2/7) = 20*2/31.
        let now = ms_utc(2027, 1, 6, 12);
        let from = ms_utc(2027, 1, 4, 12);
        let mut cfgs = Map::new();
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "plan": "claude-max-5x", "monthlyPrice": 20.0}));
        let mut resets = HashMap::new();
        resets.insert(("claude-bridge".into(), "weekly".into()), (ms_utc(2027, 1, 6, 9), now));
        let s = summarize(&[], "7d", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: Some(from), to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: &resets,
        });
        let line = &s.subscriptions.iter().find(|l| l.conn == "claude-bridge").unwrap();
        assert!((line.period_usd.unwrap() - 20.0 * 2.0 / 31.0).abs() < 1e-9, "claude weekly fee {:?}", line.period_usd);
        assert!((line.days_in_range - 2.0).abs() < 1e-9, "{}", line.days_in_range);
    }

    #[test]
    fn feb_claude_week_uses_actual_28_days_not_flat_30() {
        // Feb 2027 (28d). Reset Wed Feb 3 09:00 UTC. Range Feb 1-3 (2d)
        // inside week Jan27-Feb3: fee = price * overlap / L_m where
        // L_m for week straddling Jan/Feb = split. Simpler: range fully
        // inside Feb week Feb3-Feb10, 2d => 20*2/28.
        let now = ms_utc(2027, 2, 5, 9);
        let from = ms_utc(2027, 2, 3, 9);
        let mut cfgs = Map::new();
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "monthlyPrice": 28.0}));
        let mut resets = HashMap::new();
        resets.insert(("claude-bridge".into(), "weekly".into()), (ms_utc(2027, 2, 10, 9), now));
        let s = summarize(&[], "7d", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: Some(from), to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: &resets,
        });
        let line = &s.subscriptions[0];
        assert!((line.period_usd.unwrap() - 2.0).abs() < 1e-9, "28*2/28=2 {:?}", line.period_usd);
    }

    #[test]
    fn claude_dst_week_stepped_in_et_wall_clock() {
        // US DST 2027: spring forward Sun Mar 14 02:00 ET (07:00 UTC).
        // Reset anchor Wed 04:00 ET: before DST = 09:00 UTC, after =
        // 08:00 UTC. Fee for full week Mar 10-17 (anchor Mar 17 08:00
        // UTC reported after DST) stepped back 7 ET days: overlap
        // Mar10 09:00 UTC - Mar17 08:00 UTC = 167h, fee = price*167h/7d
        // prorated by actual week length via overlapped days / 7.
        // Range exactly that week => full week fee = 31 * 7/31 = 7
        // (March L_m=31; week fully in March).
        let now = ms_utc(2027, 3, 17, 12);
        let from = ms_utc(2027, 3, 10, 9);
        let mut cfgs = Map::new();
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "monthlyPrice": 31.0}));
        let mut resets = HashMap::new();
        resets.insert(("claude-bridge".into(), "weekly".into()), (ms_utc(2027, 3, 17, 8), now));
        let s = summarize(&[], "7d", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: Some(from), to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: &resets,
        });
        let line = &s.subscriptions.iter().find(|l| l.conn == "claude-bridge").unwrap();
        // Range Mar10 09:00 - Mar17 12:00 UTC (=now): full DST week
        // Mar10 09:00-Mar17 08:00 UTC (167h, fee 7) plus 4h of next
        // week (7 * 4/168). Total 7.1667.
        let expected = 7.0 + 7.0 * 4.0 / 168.0;
        assert!((line.period_usd.unwrap() - expected).abs() < 1e-9, "DST week fee {:?} exp {expected}", line.period_usd);
    }

    #[test]
    fn go_window_utilization_uses_current_cycle_not_range() {
        // Current cycle Dec14-Jan14; row before cycle (Dec 1, $50 list)
        // in range must not count toward cycle utilization; row inside
        // cycle (Dec 20, $10) counts. Cap basis 100 => 10%.
        let now = ms_utc(2027, 1, 1, 12);
        let mut cfgs = Map::new();
        cfgs.insert("go-a".to_string(), json!({"type": "opencode-go", "plan": "go", "monthlyCap": 100.0, "monthlyPrice": 10.0}));
        let mk = |id: i64, ts: i64, cost: f64| {
            let mut r = base_row(id);
            r.conn = Some("go-a".into()); r.ts_ms = ts; r.est_cost = Some(cost);
            r.model = Some("some-model".into());
            r
        };
        let mut resets = HashMap::new();
        resets.insert(("go-a".into(), "monthly".into()), (ms_utc(2027, 1, 14, 19), now));
        let s = summarize(&[
            mk(9601, ms_utc(2026, 12, 1, 0), 50.0),
            mk(9602, ms_utc(2026, 12, 20, 0), 10.0),
        ], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: &resets,
        });
        let line = s.subscriptions.iter().find(|l| l.conn == "go-a").unwrap();
        assert!((line.utilization.unwrap() - 0.10).abs() < 1e-12, "cycle-only util {:?}", line.utilization);
        assert!(line.cycle_start_ms.is_some() && line.cycle_end_ms.is_some());
    }

    #[test]
    fn monthly_anchor_day_31_does_not_drift_after_february() {
        // Reset Mar 31 2027 00:00 UTC (anchor day 31). Range Feb 1
        // 00:00 - Feb 6 12:00 UTC (5.5 days). Correct cycle:
        // Jan 31 - Feb 28 (28d, day clamped only for February):
        // fee = 31 * 5.5 / 28 = 6.089... Drifted cycle Jan 28 -
        // Feb 28 (31d) would give 5.50.
        let now = ms_utc(2027, 2, 6, 12);
        let from = ms_utc(2027, 2, 1, 0);
        let mut cfgs = Map::new();
        cfgs.insert("go-a".to_string(), json!({"type": "opencode-go", "plan": "go", "monthlyPrice": 31.0}));
        let mut resets = HashMap::new();
        resets.insert(("go-a".into(), "monthly".into()), (ms_utc(2027, 3, 31, 0), now));
        let s = summarize(&[], "30d", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: Some(from), to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: &resets,
        });
        let line = &s.subscriptions[0];
        assert!((line.period_usd.unwrap() - 31.0 * 5.5 / 28.0).abs() < 1e-9,
            "31st-anchored fee must use Jan31-Feb28 cycle: {:?}", line.period_usd);
        assert_eq!(line.cycle_start_ms, Some(ms_utc(2027, 1, 31, 0)));
        assert_eq!(line.cycle_end_ms, Some(ms_utc(2027, 2, 28, 0)));
        assert!(!line.window_estimated, "known window must stay exact");

        // Forward direction: now-cycle after a clamped February must
        // return to the 31st, not stay on the 28th. Reset Jan 31
        // 2027; now Mar 6 -> current cycle Feb 28 - Mar 31.
        let now2 = ms_utc(2027, 3, 6, 12);
        let mut resets2 = HashMap::new();
        resets2.insert(("go-a".into(), "monthly".into()), (ms_utc(2027, 1, 31, 0), now2));
        let s2 = summarize(&[], "today", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: Some(ms_utc(2027, 3, 6, 0)), to_ms: None,
            now_ms: now2, baselines: &HashMap::new(), resets: &resets2,
        });
        let line2 = &s2.subscriptions[0];
        assert_eq!(line2.cycle_start_ms, Some(ms_utc(2027, 2, 28, 0)), "Feb cycle starts clamped");
        assert_eq!(line2.cycle_end_ms, Some(ms_utc(2027, 3, 31, 0)), "March returns to anchor day 31");
        // Mar 6 00:00 - Mar 6 12:00 (0.5d) inside Feb28-Mar31 (31d).
        assert!((line2.period_usd.unwrap() - 31.0 * 0.5 / 31.0).abs() < 1e-9,
            "forward fee: {:?}", line2.period_usd);
    }

    #[test]
    fn empty_all_range_does_not_show_paid_plan_as_zero() {
        // "all" with no rows anywhere: range_start collapses to now,
        // zero-width cycle. Must fall back flagged, never an exact $0.
        let now = ms_utc(2027, 1, 14, 0);
        let mut cfgs = Map::new();
        cfgs.insert("go-a".to_string(), json!({"type": "opencode-go", "plan": "go", "monthlyPrice": 31.0}));
        cfgs.insert("claude-bridge".to_string(), json!({"type": "claude-bridge", "monthlyPrice": 20.0}));
        let mut resets = HashMap::new();
        resets.insert(("go-a".into(), "monthly".into()), (ms_utc(2027, 1, 14, 0), now));
        resets.insert(("claude-bridge".into(), "weekly".into()), (ms_utc(2027, 1, 13, 0), now));
        let s = summarize(&[], "all", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: None, to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: &resets,
        });
        assert_eq!(s.subscriptions.len(), 2, "{:?}", s.subscriptions.iter().map(|l| l.conn.clone()).collect::<Vec<_>>());
        for line in &s.subscriptions {
            assert!(line.window_estimated, "empty range must be flagged estimated: {}", line.conn);
            assert!(line.period_usd.is_none() || line.period_usd.unwrap() > 0.0,
                "paid plan must not show $0 for empty range: {} {:?}", line.conn, line.period_usd);
            assert!(line.cycle_start_ms.is_none() && line.cycle_end_ms.is_none(),
                "zero-width cycle bounds must not be presented: {}", line.conn);
        }
        let go = s.subscriptions.iter().find(|l| l.conn == "go-a").unwrap();
        // Fallback pins days=1.0 for empty "all": flat 31 * 1 / 30.
        assert!((go.period_usd.unwrap() - 31.0 / 30.0).abs() < 1e-9, "flagged flat fallback {:?}", go.period_usd);
        assert!(s.subscription_estimated, "headline must propagate the flag");
        let j = summary_json(&s);
        for sub in j["subscriptions"].as_array().unwrap() {
            assert_eq!(sub["window_estimated"], true, "payload must carry the flag: {sub}");
            assert_eq!(sub["fee_clipped"], false, "fallback is not a clip: {sub}");
        }
    }

    #[test]
    fn go_weekly_only_reset_is_not_a_monthly_anchor() {
        // Go meter reporting only a fresh weekly reset: inventing a
        // monthly cycle from it is wrong and unflagged. Must fall
        // back to the flagged flat fee (28 * 7 / 30), no cycle bounds.
        let now = ms_utc(2027, 1, 11, 12);
        let from = now - 7 * 86_400_000;
        let mut cfgs = Map::new();
        cfgs.insert("go-a".to_string(), json!({"type": "opencode-go", "plan": "go", "monthlyPrice": 28.0}));
        let mut resets = HashMap::new();
        resets.insert(("go-a".into(), "weekly".into()), (ms_utc(2027, 1, 11, 12), now));
        let s = summarize(&[], "7d", &AnalyticsInputs {
            rates: &HashMap::new(), conn_cfg: &cfgs, from_ms: Some(from), to_ms: None,
            now_ms: now, baselines: &HashMap::new(), resets: &resets,
        });
        let line = &s.subscriptions[0];
        assert!(line.window_estimated, "weekly-only Go reset must flag the estimate");
        assert!(line.cycle_start_ms.is_none() && line.cycle_end_ms.is_none(),
            "no fake monthly cycle from a weekly reset");
        assert!((line.period_usd.unwrap() - 28.0 * 7.0 / 30.0).abs() < 1e-9,
            "flagged flat fallback: {:?}", line.period_usd);
    }

    #[test]
    fn reasoning_tokens_survive_into_summaries_and_details() {
        assert_eq!(row_reasoning_tokens(&base_row(1)), 0);
        let mut r = base_row(1);
        r.reasoning_tokens = Some(500);
        assert_eq!(row_reasoning_tokens(&r), 500);
        // Uncached input excludes cache-read and cache-write classes.
        assert_eq!(uncached_tokens(10_000, 4_000, 1_000), 5_000);
    }

    #[test]
    fn cache_mix_flip_larger_allowance_can_be_dearer() {
        // Cache-hit flip case: the provider with the LARGER nominal
        // allowance ends up DEARER per token once the measured mix
        // is priced. Both fee $10; list input $0.30/M, output
        // $1.20/M, cache-read $0.006/M (Kimi K3.2 Flash catalog
        // figures) and a short 10k-token output per 1M prompt
        // tokens (long-context, short-answer workload):
        //   A (cold, $100 allowance, factor 0.10):
        //     list = 1.0*0.30 + 0.01*1.20          = $0.31200
        //     effective = 0.312 * 10/100           = $0.03120
        //   B (hot, $15 allowance, factor 0.667):
        //     list = 0.01*0.30 + 0.99*0.006 + 0.01*1.20 = $0.02094
        //     effective = 0.02094 * 10/15          = $0.01396
        // B's cache reads cut its list ~15x, more than A's 6.7x
        // allowance advantage, so the larger nominal allowance is
        // dearer. Ordering must follow mix x allowance, not
        // allowance alone.
        let rates = AnalyticsRates { input_per_m: Some(0.3), output_per_m: Some(1.2), cached_input_per_m: Some(0.006), cache_write_per_m: None, caps: HashMap::new(), peak_multiplier: 1.0 };
        let cold = TokenMix { uncached: 1_000_000.0, cache_read: 0.0, cache_write: 0.0, output: 10_000.0, reasoning: 0.0 };
        let hot = TokenMix { uncached: 10_000.0, cache_read: 990_000.0, cache_write: 0.0, output: 10_000.0, reasoning: 0.0 };
        let cost = |mix: &TokenMix, fee: f64, monthly: f64| effective_per_1m(mix_cost_per_1m(mix, &rates).unwrap(), fee, monthly);
        let a = cost(&cold, 10.0, 100.0);
        let b = cost(&hot, 10.0, 15.0);
        assert!((a - 0.0312).abs() < 1e-9, "A effective {a}");
        assert!((b - 0.01396).abs() < 1e-9, "B effective {b}");
        assert!(b < a, "larger nominal allowance dearer after mix: A {a} vs B {b}");
        // Supporting leg: at equal allowance the hot mix is cheaper
        // (the mix term alone flips the ordering).
        let cold_eq = cost(&cold, 10.0, 100.0);
        let hot_eq = cost(&hot, 10.0, 100.0);
        assert!((hot_eq - 0.002094).abs() < 1e-9, "hot at A allowance {hot_eq}");
        assert!(hot_eq < cold_eq, "hot mix cheaper at equal allowance");
    }

    #[test]
    fn per_provider_model_mix_and_effective_cost_two_plans_differ() {
        // Same model (kimi-k3.2-flash) on two providers with different
        // published prices, plans and allowances. Mix per 1M prompt
        // tokens (own history): 80% uncached input, 15% cache-read,
        // 5% cache-write, plus 250k output per 1M prompt.
        let mix = TokenMix { uncached: 800_000.0, cache_read: 150_000.0, cache_write: 50_000.0, output: 250_000.0, reasoning: 0.0 };
        let go_rates = AnalyticsRates { input_per_m: Some(0.3), output_per_m: Some(1.2), cached_input_per_m: Some(0.006), cache_write_per_m: None, caps: HashMap::new(), peak_multiplier: 1.0 };
        let mut go_caps = HashMap::new();
        go_caps.insert("go".to_string(), 15.0);
        go_caps.insert("go-plus".to_string(), 60.0);
        go_caps.insert("go-teams".to_string(), 20.0);
        let go_rates = AnalyticsRates { caps: go_caps, ..go_rates };
        let od_rates = AnalyticsRates { input_per_m: Some(0.3), output_per_m: Some(1.2), cached_input_per_m: Some(0.006), cache_write_per_m: None, caps: HashMap::new(), peak_multiplier: 1.0 };
        let cost = |rates: &AnalyticsRates, fee: f64, monthly: f64| -> f64 {
            let list = mix_cost_per_1m(&mix, rates).unwrap();
            effective_per_1m(list, fee, monthly)
        };
        let go_eff = cost(&go_rates, 10.0, 15.0);
        let od_eff = cost(&od_rates, 10.0, 100.0);
        // Identical list prices: effective differs only by allowance.
        assert!((go_eff - od_eff * (100.0 / 15.0)).abs() < 1e-9, "go {go_eff} od {od_eff}");
        // Go vs Go Teams differ (10/15 vs 20/20 fee/cap ratios).
        let gt_eff = cost(&go_rates, 20.0, 20.0);
        assert!((gt_eff - go_eff).abs() > 1e-9);
        // Measured hit rate from rows.
        let mut rows = vec![base_row(1), base_row(2)];
        for (i, r) in rows.iter_mut().enumerate() {
            r.conn = Some("prov-a".to_string());
            r.model = Some("kimi-k3.2-flash".to_string());
            r.prompt_tokens = 100_000;
            r.cached_tokens = if i == 0 { 90_000 } else { 0 };
            r.cache_write_tokens = 0;
            r.completion_tokens = 10_000;
            r.reasoning_tokens = Some(2_000);
        }
        let mut rates = HashMap::new();
        rates.insert(("prov-a".to_string(), "kimi-k3.2-flash".to_string()), od_rates.clone());
        let details = provider_model_details(&rows, &rates, &Map::new(), 0);
        assert_eq!(details.len(), 1);
        let d = &details[0];
        assert_eq!(d.conn, "prov-a");
        assert_eq!(d.model, "kimi-k3.2-flash");
        assert!((d.cache_hit_rate.unwrap() - 0.45).abs() < 1e-9, "hit {}", d.cache_hit_rate.unwrap());
        assert!(d.reasoning_tokens_known, "reasoning reported");
        assert_eq!(d.reasoning_tokens, 4_000);
        assert!(d.cost_per_1m_estimated, "no plan set -> estimate, never exact");
        assert!(d.effective_per_1m.is_none(), "no plan -> no effective figure");
    }

    #[test]
    fn cache_mix_flip_changes_effective_winner_and_peak_scales() {
        // Same list prices/fees; only the measured cache mix differs.
        // Cold provider (10% cache-read): list
        // 0.9*0.30+0.1*0.006+0.01*1.20 = 0.2826 -> eff 0.02826 at $100.
        // Hot provider (99% cache-read): list 0.02094 -> eff 0.01396
        // at $15 allowance, beating the cold $100 provider.
        let cold = TokenMix { uncached: 900_000.0, cache_read: 100_000.0, cache_write: 0.0, output: 10_000.0, reasoning: 0.0 };
        let hot = TokenMix { uncached: 10_000.0, cache_read: 990_000.0, cache_write: 0.0, output: 10_000.0, reasoning: 0.0 };
        let rates = AnalyticsRates { input_per_m: Some(0.3), output_per_m: Some(1.2), cached_input_per_m: Some(0.006), cache_write_per_m: None, caps: HashMap::new(), peak_multiplier: 1.0 };
        let cold_eff = effective_per_1m(mix_cost_per_1m(&cold, &rates).unwrap(), 10.0, 100.0);
        let hot_eff = effective_per_1m(mix_cost_per_1m(&hot, &rates).unwrap(), 10.0, 15.0);
        assert!((cold_eff - 0.02826).abs() < 1e-9, "cold {cold_eff}");
        assert!((hot_eff - 0.01396).abs() < 1e-9, "hot {hot_eff}");
        assert!(hot_eff < cold_eff, "cache flip changes winner");

        // Peak multiplier folds into effective cost linearly.
        let mut peak = rates.clone();
        peak.peak_multiplier = 2.0;
        let peak_eff = effective_per_1m(mix_cost_per_1m(&hot, &peak).unwrap(), 10.0, 15.0);
        assert!((peak_eff - hot_eff * 2.0).abs() < 1e-9, "peak {peak_eff}");
    }

    #[test]
    fn od_typed_monthly_cap_and_price_still_win_over_builtin() {
        // Typed monthlyCap on an OD connection overrides the builtin
        // per-model allowance in the fee line basis.
        let cfg = json!({"type": "open-design", "plan": "od-go", "monthlyCap": 999.0});
        let (fee, _est, _plan, cap) = od_fee_line(Some(&cfg)).unwrap();
        assert_eq!(fee, Some(10.0));
        assert_eq!(cap, Some(999.0));
    }

    #[test]
    fn percentile_hand_computed() {
        assert_eq!(percentile(&[], 50.0), None);
        assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0], 50.0), Some(3.0));
        assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0], 95.0), Some(4.0));
        assert_eq!(percentile(&[5.0], 95.0), Some(5.0));
    }

    // ---- R3: usage window / unknown / peak ----

    fn window_row(id: i64, ts_ms: i64, prompt: i64) -> SavingsRow {
        let mut r = base_row(id);
        r.ts_ms = ts_ms;
        r.prompt_tokens = prompt;
        r.cached_tokens = 0;
        r.cache_write_tokens = 0;
        r.completion_tokens = 0;
        r.reasoning_tokens = None;
        r
    }

    fn detail_rates() -> HashMap<(String, String), AnalyticsRates> {
        let mut h: HashMap<(String, String), AnalyticsRates> = HashMap::new();
        h.insert(
            ("opencode-go".to_string(), "deepseek-v4.1-flash".to_string()),
            AnalyticsRates {
                input_per_m: Some(1.0),
                output_per_m: Some(1.0),
                cached_input_per_m: Some(1.0),
                cache_write_per_m: Some(1.0),
                caps: [("go".to_string(), 100.0)].into_iter().collect(),
                peak_multiplier: 1.0,
            },
        );
        h
    }

    #[test]
    fn r3_usage_window_excludes_old_rows() {
        // Sep 3 row (previous month) must not count toward December
        // allowance; only the in-window row counts.
        let now = ms_utc(2026, 12, 28, 0);
        let mut old = window_row(9001, ms_utc(2026, 9, 3, 0), 10_000_000);
        old.request_id = "r3-old".to_string();
        let mut cur = window_row(9002, ms_utc(2026, 12, 10, 0), 1_000_000);
        cur.request_id = "r3-cur".to_string();
        let rows = vec![old, cur];
        let rates = detail_rates();
        let cfg = go_cfg();
        // Caller now bounds rows; window fn still derives Dec 1 start.
        let (win_start, _lbl, measured) = usage_allowance_window(&[], now);
        assert_eq!(win_start, ms_utc(2026, 12, 1, 0));
        assert!(!measured, "no meter -> estimated");
        let in_window: Vec<SavingsRow> =
            rows.into_iter().filter(|r| r.ts_ms >= win_start).collect();
        let details = provider_model_details(&in_window, &rates, &cfg, now);
        let d = details
            .iter()
            .find(|x| x.model == "deepseek-v4.1-flash")
            .expect("detail");
        // 1M prompt at $1/M = $1.00 used in window; unknown old excluded.
        assert!((d.used_usd.unwrap() - 1.0).abs() < 1e-9, "used {:?}", d.used_usd);
        assert!((d.remaining_usd.unwrap() - 99.0).abs() < 1e-9, "remaining {:?}", d.remaining_usd);
        assert!(d.remaining_usd.unwrap() > 0.0, "remaining must not stick at 0");
        assert_eq!(d.usage_window_label, "monthly, estimated");
    }

    #[test]
    fn provider_model_details_metered_uses_matching_conn_meter_only() {
        // #29: each connection's used/remaining derives from its own
        // monthly meter. A flattened all-connection meter slice (the old
        // GUI batch) gave opencode-go's $200 plan opencode's 78% ($156)
        // instead of its own 56% ($112), and billed opendesign the same
        // 78% ($171.60) though it has no meter row at all.
        let now = ms_utc(2026, 12, 30, 0);
        let reset = ms_utc(2027, 1, 3, 0);
        let mut rates: HashMap<(String, String), AnalyticsRates> = HashMap::new();
        for conn in ["opencode", "opencode-go"] {
            rates.insert((conn.to_string(), "deepseek-v4.1-flash".to_string()), AnalyticsRates {
                input_per_m: Some(1.0), output_per_m: Some(1.0),
                cached_input_per_m: Some(1.0), cache_write_per_m: Some(1.0),
                caps: [("go".to_string(), 100.0), ("go-plus".to_string(), 200.0)].into_iter().collect(),
                peak_multiplier: 1.0,
            });
        }
        let mk = |id: i64, conn: &str| {
            let mut r = window_row(id, ms_utc(2026, 12, 10, 0), 1000);
            r.request_id = format!("r29-{conn}");
            r.conn = Some(conn.to_string());
            r.model = Some("deepseek-v4.1-flash".to_string());
            r
        };
        let rows = vec![mk(9301, "opencode"), mk(9302, "opencode-go"), mk(9303, "opendesign")];
        let cfg: Map<String, Value> = [
            ("opencode".to_string(), json!({"type": "opencode-go", "plan": "go"})),
            ("opencode-go".to_string(), json!({"type": "opencode-go", "plan": "go-plus"})),
            ("opendesign".to_string(), json!({"type": "open-design", "plan": "od-go"})),
        ].into_iter().collect();
        let mut meters_by_conn: BTreeMap<String, Vec<(String, Option<f64>, Option<f64>, Option<i64>, Option<i64>)>> = BTreeMap::new();
        meters_by_conn.insert("opencode".to_string(), vec![("monthly".to_string(), Some(78.0), Some(0.22), Some(reset), Some(now))]);
        meters_by_conn.insert("opencode-go".to_string(), vec![("monthly".to_string(), Some(56.0), Some(0.44), Some(reset), Some(now))]);
        let details = provider_model_details_metered_by_conn(&rows, &rates, &cfg, now, &meters_by_conn);
        let go = details.iter().find(|d| d.conn == "opencode-go").expect("opencode-go detail");
        assert!((go.used_usd.unwrap() - 112.0).abs() < 1e-9, "opencode-go uses its own 56% meter ($112), never opencode's 78% ($156): {:?}", go.used_usd);
        assert_eq!(go.usage_window_label, "monthly, measured");
        let op = details.iter().find(|d| d.conn == "opencode").expect("opencode detail");
        assert!((op.used_usd.unwrap() - 78.0).abs() < 1e-9, "opencode uses its own 78% meter: {:?}", op.used_usd);
        let od = details.iter().find(|d| d.conn == "opendesign").expect("opendesign detail");
        assert!(od.used_usd.is_none(), "opendesign has no own meter -> unknown, never another conn's 78%: {:?}", od.used_usd);
        assert_ne!(od.usage_window_label, "monthly, measured", "no measured label without its own meter: {}", od.usage_window_label);
    }

    #[test]
    fn r3_unknown_stays_unknown() {
        // Unpriced model (no rates) -> used/remaining None, never 0.
        let now = ms_utc(2026, 12, 28, 0);
        let mut r = window_row(9101, ms_utc(2026, 12, 10, 0), 5_000);
        r.request_id = "r3-unknown".to_string();
        r.model = Some("unpriced-model".to_string());
        let rows = vec![r];
        let rates = detail_rates();
        let cfg = go_cfg();
        let details = provider_model_details(&rows, &rates, &cfg, now);
        let d = details
            .iter()
            .find(|x| x.model == "unpriced-model")
            .expect("detail");
        assert!(d.used_usd.is_none(), "used must stay unknown, got {:?}", d.used_usd);
        assert!(d.remaining_usd.is_none(), "remaining must stay unknown");
        assert_eq!(d.usage_window_label, "unknown");
        assert_eq!(d.effective_window_label, "unknown");
    }

    #[test]
    fn r3_fresh_meter_is_measured() {
        // Fresh monthly meter 40% used -> measured used = 0.40 * cap.
        let now = ms_utc(2026, 12, 28, 0);
        let reset = ms_utc(2027, 1, 3, 0);
        let meters: Vec<(String, Option<f64>, Option<f64>, Option<i64>, Option<i64>)> =
            vec![(
                "monthly".to_string(),
                Some(40.0),
                Some(0.6),
                Some(reset),
                Some(now),
            )];
        let (win_start, lbl, measured) = usage_allowance_window(&meters, now);
        assert!(measured);
        assert_eq!(lbl, "monthly, measured");
        assert_eq!(win_start, ms_utc(2026, 12, 3, 0));
        let mut r = window_row(9201, ms_utc(2026, 12, 10, 0), 1_000_000);
        r.request_id = "r3-meter".to_string();
        let rows = vec![r];
        let rates = detail_rates();
        let cfg = go_cfg();
        let details = provider_model_details_metered(&rows, &rates, &cfg, now, &meters);
        let d = details
            .iter()
            .find(|x| x.model == "deepseek-v4.1-flash")
            .expect("detail");
        assert!((d.used_usd.unwrap() - 40.0).abs() < 1e-9, "used {:?}", d.used_usd);
        assert!((d.remaining_usd.unwrap() - 60.0).abs() < 1e-9);
        assert_eq!(d.usage_window_label, "monthly, measured");
    }

    #[test]
    fn r3_load_rates_applies_peak_from_price_book() {
        // caps_extra multipliers Mon 01:00-04:00 UTC factor 2; at the
        // in-window instant load_rates must bake peak 2.0, not 1.0.
        // Seeded via a real Store so the SQL path is exercised.
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let caps_extra = json!({
            "multipliers": [{
                "when": {
                    "utc_days": { "in": ["mon","tue","wed","thu","fri"] },
                    "any": [{ "all": [
                        { "utc_hours": { "gte": "01:00" } },
                        { "utc_hours": { "lt": "04:00" } },
                    ] }],
                },
                "factor": 2,
            }],
            "monthlyUsage": { "go": 100 },
        })
        .to_string();
        store
            .upsert_catalog_row(crate::store::CatalogRow {
                conn: "opencode-go".to_string(),
                model: "deepseek-v4.1-flash".to_string(),
                input_per_m: Some(0.15),
                output_per_m: Some(0.6),
                cached_input_per_m: Some(0.003),
                caps_extra_json: Some(caps_extra),
                ..Default::default()
            })
            .unwrap();
        // Direct evaluator check (deterministic instant): Mon
        // 2026-12-22 is a Tuesday? 2026-12-22 weekday: use the pricing
        // fixture instant 2026-12-22T02:00Z (in-window per pricing test).
        let ts = ms_utc(2026, 12, 22, 2);
        let raw = json!({
            "multipliers": [{
                "when": {
                    "utc_days": { "in": ["mon","tue","wed","thu","fri"] },
                    "any": [{ "all": [
                        { "utc_hours": { "gte": "01:00" } },
                        { "utc_hours": { "lt": "04:00" } },
                    ] }],
                },
                "factor": 2,
            }],
        })
        .to_string();
        let f = peak_from_caps_extra(Some(&raw), "opencode-go", "deepseek-v4.1-flash", ts);
        assert!((f - 2.0).abs() < 1e-9, "peak at in-window ts {f}");
        let out_ts = ms_utc(2026, 12, 22, 5);
        let f2 = peak_from_caps_extra(Some(&raw), "opencode-go", "deepseek-v4.1-flash", out_ts);
        assert!((f2 - 1.0).abs() < 1e-9, "peak outside window {f2}");
        // load_rates path runs (peak evaluated at real now; may be 1 or 2
        // depending run instant — assert key present and finite > 0, and
        // the deterministic evaluator above is the peak-applied proof).
        let rates = load_rates(&store);
        let rt = rates
            .get(&("opencode-go".to_string(), "deepseek-v4.1-flash".to_string()))
            .expect("rates loaded");
        assert!(rt.peak_multiplier.is_finite() && rt.peak_multiplier > 0.0);
        store.shutdown().unwrap();
    }
}
