//! Plan Task 5: Pricing - per-token price map, steps, inheritance, cost math.
//!
//! Two price bases (spec §8.2, decisions §23): the **API** basis is the
//! list token price; the **Actual** basis is `list × factor`, where the
//! factor for OpenCode Go comes from the published per-model monthly caps
//! (`go.monthly_usage.{go,go-plus,go-teams}`) divided into the plan price
//! (Go $10, Go Plus $40, Go Teams $20). Per-token `*_cost_per_token` values
//! are USD per token; `*_above_<N>k_tokens` become ascending price steps
//! (`priceSteps(N * 1000)`). Bare-model step inheritance: a Go conn model
//! that lacks its own steps inherits the bare model's steps and is
//! flagged `step_inherited`. Go `cost.multipliers` (UTC day/hour windows)
//! and `cost.text.*.overrides[].when.context.gt` tiers are parsed from the
//! payload, never hard-coded.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// Compatibility alias for consumers that expected `Pricing`.
pub type Pricing = PriceBook;

/// The sole 1,000× conversion site: per-1M USD rate -> brain per-1k rate.
pub fn core_cost_per_1k(input_per_m: f64) -> f64 {
    input_per_m / 1000.0
}

/// One ascending price step: rates apply to the whole request once the
/// prompt crosses `above_tokens` (highest step wins).
#[derive(Debug, Clone, PartialEq)]
pub struct PriceStep {
    pub above_tokens: u64,
    pub input_per_m: f64,
    pub output_per_m: f64,
    pub cached_input_per_m: f64,
    pub cache_write_per_m: f64,
}

/// List rates for one conn/model, with steps and inheritance flag.
#[derive(Debug, Clone)]
pub struct ModelRates {
    pub input_per_m: f64,
    pub output_per_m: f64,
    pub cached_input_per_m: Option<f64>,
    pub cache_write_per_m: Option<f64>,
    pub steps: Vec<PriceStep>,
    pub step_inherited: bool,
}

/// One parsed `cost.multipliers` entry: weekday set + UTC hour windows +
/// factor. Windows are inclusive-start, exclusive-end minute-of-day pairs.
#[derive(Debug, Clone)]
struct Multiplier {
    days: Option<Vec<String>>,
    windows: Vec<(i64, i64)>,
    factor: f64,
}

const DAY_NAMES: [&str; 7] = ["thu", "fri", "sat", "sun", "mon", "tue", "wed"];

/// Plan monthly prices (USD) for the built-in Go plans (decisions §23).
pub const GO_PLAN_PRICES: [(&str, f64); 3] = [("go", 10.0), ("go-plus", 40.0), ("go-teams", 20.0)];

/// Monthly prices (USD) for the built-in Claude subscription plans.
/// Source: Anthropic's official pricing page, https://claude.com/pricing
/// (fetched 2026-12-23, ET): Pro $20/mo billed monthly ($17/mo billed
/// annually up front), Max $100/mo (the former "Max 5x"), Ultra $200/mo
/// (the former "Max 20x"). Monthly-billed Pro is the default here because
/// the other plans are monthly; a typed `monthlyPrice` override wins.
/// R9: window burn forecast from trailing served actual costs.
/// `samples` = (ts_ms, actual_cost_usd) already converted (Go via
/// per-model caps factor, Claude via group-rule share).
/// `budget_usd` = window budget denominator (monthly cap / plan
/// price). Returns (burn_pct_per_hour, n_samples, span_hours,
/// exhausted_at_ms). Constant-rate assumption; `exhausted_at_ms`
/// is `None` when projected to survive to reset (or no reset).
pub fn forecast_burn(
    samples: &[(i64, f64)],
    remaining_frac: f64,
    budget_usd: f64,
    reset_ms: Option<i64>,
    now_ms: i64,
) -> (Option<f64>, usize, f64, Option<i64>) {
    if samples.len() < 3 {
        return (None, samples.len(), 0.0, None);
    }
    let (mn, mx) = (
        samples.iter().map(|s| s.0).min().unwrap_or(now_ms),
        samples.iter().map(|s| s.0).max().unwrap_or(now_ms),
    );
    let span_h = ((mx - mn).max(0) as f64) / 3_600_000.0;
    if span_h < 1.0 || !budget_usd.is_finite() || budget_usd <= 0.0 {
        return (None, samples.len(), span_h, None);
    }
    let total: f64 = samples.iter().filter(|s| s.1.is_finite() && s.1 >= 0.0).map(|s| s.1).sum();
    if !total.is_finite() || total <= 0.0 || !remaining_frac.is_finite() || remaining_frac < 0.0 {
        return (None, samples.len(), span_h, None);
    }
    let per_h = total / span_h;
    // Minor: clamp so a tiny budget cannot print inf%/hr (raw can exceed
    // 1e308 only via non-finite total, guarded above; still cap display).
    let burn_pct_h = (per_h / budget_usd * 100.0).min(10_000.0);
    let exhausted = match reset_ms {
        Some(reset) if burn_pct_h > 0.0 => {
            let hrs = (remaining_frac * 100.0) / burn_pct_h;
            let at = now_ms + (hrs * 3_600_000.0) as i64;
            if at < reset { Some(at) } else { None }
        }
        _ => None,
    };
    (Some(burn_pct_h), samples.len(), span_h, exhausted)
}

/// Monthly prices (USD) for built-in Claude subscription plans.
/// Source: Anthropic's official pricing page, https://claude.com/pricing
/// (fetched 2026-12-23, ET): Pro $20/mo billed monthly ($17/mo billed
/// annually up front), Max $100/mo (the former "Max 5x"), Ultra $200/mo
/// (the former "Max 20x"). Monthly-billed Pro is the default here because
/// other plans are monthly; a typed `monthlyPrice` override wins.
pub const CLAUDE_PLAN_PRICES: [(&str, f64); 3] = [
    ("claude-pro", 20.0),
    ("claude-max-5x", 100.0),
    ("claude-max-20x", 200.0),
];

/// The window a Claude plan price is spread over for the primary
/// actual-cost estimate: the CLI's `seven_day` window (the real
/// budget; `resetsAt` epochs). Kept as a named constant so the rule
/// is visible in one place.
pub const CLAUDE_WINDOW_DAYS: f64 = 7.0;

/// One request's Claude usage evidence, relayed by the bridge from the
/// CLI result / `rate_limit_event` stream-json records. All fields are
/// optional in the wild: a missing field simply means that route cannot
/// be computed, never a fabricated zero.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeUsageInfo {
    /// CLI `result.total_cost_usd`: this request's list-price cost.
    pub list_cost_usd: Option<f64>,
    /// `rate_limit_info.unifiedWindows.<type>.utilization` (0..=1+).
    pub utilization: Option<f64>,
    /// `rate_limit_info.unifiedWindows.<type>.resetsAt` (epoch seconds).
    pub resets_at_s: Option<i64>,
}

/// Built-in Claude plan price by id (case-insensitive); `None` for
/// unknown plans so callers fall back to typed config or nothing.
pub fn claude_plan_price(plan: &str) -> Option<f64> {
    CLAUDE_PLAN_PRICES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(plan.trim()))
        .map(|(_, price)| *price)
}

/// True for the three built-in Claude subscription plan ids.
pub fn is_claude_plan(plan: &str) -> bool {
    claude_plan_price(plan).is_some()
}

/// One built-in OpenDesign Go subscription plan: monthly fee plus
/// credit-at-face monthly credit cap (USD at face value), the
/// Coding-Plan / Top-Model split, and the published sub-monthly
/// window caps. Sources: open-design.ai/pricing and
/// open-design.ai/model-credits (fetched 2026-12-27, ET); regular
/// monthly prices (intro/annual discounts not represented).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OpenDesignPlan {
    pub id: &'static str,
    pub label: &'static str,
    pub fee: f64,
    /// Total monthly credit cap at face (coding credit + top-up).
    pub credit_cap: f64,
    /// Coding Plan monthly maximum (USD face of Coding credits).
    pub coding_cap: f64,
    /// Top Model Credits monthly grant (USD face); Coding calls draw
    /// Coding credits first, then Top; Top calls draw Top directly.
    pub top_cap: f64,
    /// Maximum credits per 7-day window (rolling from subscription
    /// start); applies to Coding credits only.
    pub seven_day_cap: f64,
    /// Maximum credits per 5-hour window; only `od-go` publishes one
    /// ($18, Coding credits only). `None` = no published 5h cap.
    pub five_hour_cap: Option<f64>,
}

/// Built-in OpenDesign plans. Credit caps are totals at face:
/// Go $220; Go Plus $290 coding + $20 top-up = $310; Go Pro
/// $660 + $120 = $780; Go Max $1110 + $300 = $1410; Ultra-200
/// $2500 + $700 = $3200; Ultra-300 $4200 + $1200 = $5400;
/// Ultra-400 $6000 + $2000 = $8000.
pub const OPEN_DESIGN_PLANS: [OpenDesignPlan; 7] = [
    OpenDesignPlan { id: "od-go", label: "OD Go", fee: 10.0, credit_cap: 220.0, coding_cap: 220.0, top_cap: 0.0, seven_day_cap: 55.0, five_hour_cap: Some(18.0) },
    OpenDesignPlan { id: "od-go-plus", label: "OD Go Plus", fee: 20.0, credit_cap: 310.0, coding_cap: 290.0, top_cap: 20.0, seven_day_cap: 74.0, five_hour_cap: None },
    OpenDesignPlan { id: "od-go-pro", label: "OD Go Pro", fee: 100.0, credit_cap: 780.0, coding_cap: 660.0, top_cap: 120.0, seven_day_cap: 107.0, five_hour_cap: None },
    OpenDesignPlan { id: "od-go-max", label: "OD Go Max", fee: 200.0, credit_cap: 1410.0, coding_cap: 1110.0, top_cap: 300.0, seven_day_cap: 178.0, five_hour_cap: None },
    OpenDesignPlan { id: "od-go-ultra-200", label: "OD Go Ultra ($200)", fee: 500.0, credit_cap: 3200.0, coding_cap: 2500.0, top_cap: 700.0, seven_day_cap: 625.0, five_hour_cap: None },
    OpenDesignPlan { id: "od-go-ultra-300", label: "OD Go Ultra ($300)", fee: 750.0, credit_cap: 5400.0, coding_cap: 4200.0, top_cap: 1200.0, seven_day_cap: 1050.0, five_hour_cap: None },
    OpenDesignPlan { id: "od-go-ultra-400", label: "OD Go Ultra ($400)", fee: 1000.0, credit_cap: 8000.0, coding_cap: 6000.0, top_cap: 2000.0, seven_day_cap: 1500.0, five_hour_cap: None },
];

/// Monthly prices (USD) of the built-in OpenDesign plans, mirroring
/// [`CLAUDE_PLAN_PRICES`] / [`GO_PLAN_PRICES`].
pub const OPEN_DESIGN_PLAN_PRICES: [(&str, f64); 7] = [
    ("od-go", 10.0),
    ("od-go-plus", 20.0),
    ("od-go-pro", 100.0),
    ("od-go-max", 200.0),
    ("od-go-ultra-200", 500.0),
    ("od-go-ultra-300", 750.0),
    ("od-go-ultra-400", 1000.0),
];

/// Built-in OpenDesign plan by id (case-insensitive, trimmed).
pub fn open_design_plan(plan: &str) -> Option<&'static OpenDesignPlan> {
    OPEN_DESIGN_PLANS
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(plan.trim()))
}

/// Built-in OpenDesign plan price by id (case-insensitive); `None`
/// for unknown plans. Mirrors [`claude_plan_price`].
pub fn open_design_plan_price(plan: &str) -> Option<f64> {
    open_design_plan(plan).map(|p| p.fee)
}

/// Built-in OpenDesign plan monthly credit cap at face (USD);
/// `None` for unknown plans.
pub fn open_design_plan_credit(plan: &str) -> Option<f64> {
    open_design_plan(plan).map(|p| p.credit_cap)
}

/// True for the four built-in OpenDesign plan ids.
pub fn is_open_design_plan(plan: &str) -> bool {
    open_design_plan(plan).is_some()
}

/// Built-in plan charge for a connection type string: `(monthly fee,
/// credit cap at face)`. Credit is `Some` only for OpenDesign plans
/// (credit-at-face semantics); Go/Claude return `None` credit.
/// Unknown kind or plan: `None`, never an invented price.
pub fn plan_charge(kind_type: &str, plan: &str) -> Option<(f64, Option<f64>)> {
    match kind_type.trim().to_ascii_lowercase().as_str() {
        "claude-bridge" | "claude-token" | "claude-max" | "claude-headless" => {
            claude_plan_price(plan).map(|fee| (fee, None))
        }
        "opencode-go" | "go" => GO_PLAN_PRICES
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(plan.trim()))
            .map(|(_, fee)| (*fee, None)),
        "open-design" | "opendesign" => {
            open_design_plan(plan).map(|p| (p.fee, Some(p.credit_cap)))
        }
        _ => None,
    }
}

/// Provenance of a per-model included-usage figure: a published
/// per-model row, or the plan-level total used because the model
/// (or the plan's per-model values) is not published. Callers/UI
/// must show `PlanTotal` as such, never as a per-model fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OdAllowanceSource {
    PerModel,
    PlanTotal,
}

/// One window's budget for a (plan, model): published cap minus
/// observed spend in that window. `remaining_usd` clamps at zero.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowBudget {
    pub window: &'static str,
    pub cap_usd: f64,
    pub used_usd: f64,
    pub remaining_usd: f64,
}

/// Observed spend in one named window (USD, provider-priced face).
/// Window names: Go `"5h" | "weekly" | "monthly"`; OpenDesign
/// `"5h" | "7day" | "monthly"`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowUsed {
    pub window: &'static str,
    pub used_usd: f64,
}

fn used_for<'a>(used: &'a [WindowUsed], window: &str) -> f64 {
    used.iter()
        .filter(|u| u.window.eq_ignore_ascii_case(window))
        .map(|u| u.used_usd)
        .filter(|v| v.is_finite() && *v > 0.0)
        .sum()
}

fn window_budget(window: &'static str, cap_usd: f64, used: &[WindowUsed]) -> WindowBudget {
    let used_usd = used_for(used, window);
    WindowBudget {
        window,
        cap_usd,
        used_usd,
        remaining_usd: (cap_usd - used_usd).max(0.0),
    }
}

/// OpenCode Go per-model window caps derived from the live
/// `go.monthly_usage` payload: monthly = published cap,
/// 5-hour = 20% of monthly, weekly = 50% of monthly (plan doc:
/// 5h window starts on first use, weekly resets Mon 00:00 UTC,
/// monthly resets on the billing cycle).
#[derive(Debug, Clone, PartialEq)]
pub struct GoWindows {
    pub plan: String,
    pub model: String,
    pub fee_usd: f64,
    pub monthly_usd: f64,
    pub five_hour_usd: f64,
    pub weekly_usd: f64,
    pub used: Vec<WindowUsed>,
}

impl GoWindows {
    /// Attach observed per-window spend (provider-priced USD face).
    pub fn with_used(mut self, used: &[WindowUsed]) -> Self {
        self.used = used.to_vec();
        self
    }

    /// Remaining budget per window, tightest first in declaration
    /// order 5h → weekly → monthly (effective = min of these).
    pub fn usable_budgets(&self) -> Vec<WindowBudget> {
        vec![
            window_budget("5h", self.five_hour_usd, &self.used),
            window_budget("weekly", self.weekly_usd, &self.used),
            window_budget("monthly", self.monthly_usd, &self.used),
        ]
    }

    /// Tightest remaining budget across windows: how much of this
    /// model the plan can still buy before a window binds.
    pub fn effective_monthly_usd(&self) -> f64 {
        self.usable_budgets()
            .iter()
            .map(|b| b.remaining_usd)
            .fold(f64::INFINITY, f64::min)
    }
}

/// Effective plan cost of one model: plan fee against included
/// usage. `factor` converts list-priced cost to plan cost
/// (`actual = list × factor`); two plans pricing the same model
/// give different factors whenever fee/cap ratios differ.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveCost {
    pub fee_usd: f64,
    pub monthly_usd: f64,
    pub factor: f64,
    pub source: OdAllowanceSource,
}

/// OpenDesign Coding-Plan per-model monthly usage (USD) + credit
/// multiplier (Coding credits only). Published rows:
/// open-design.ai/pricing "Coding Plan usage" table and the
/// model-credits multiplier list (fetched 2026-12-27, ET).
/// Columns: od-go, od-go-plus, od-go-pro, od-go-max,
/// od-go-ultra-200 (Ultra-300/400 per-model values not published).
/// `None` entry = not published for that plan.
#[derive(Debug, Clone, Copy)]
struct OdModelRow {
    /// Normalized provider-listed id / display name (lowercased,
    /// punctuation collapsed) — see `od_normalize_model`.
    key: &'static str,
    caps: [Option<f64>; 5],
    multiplier: f64,
}

const OD_MODEL_ROWS: &[OdModelRow] = &[
    OdModelRow { key: "deepseek v4 pro", caps: [Some(60.0), Some(80.0), Some(180.0), Some(300.0), Some(1600.0)], multiplier: 1.0 },
    OdModelRow { key: "kimi k2 7 code", caps: [Some(60.0), Some(80.0), Some(180.0), Some(300.0), Some(1600.0)], multiplier: 1.0 },
    OdModelRow { key: "hy4 preview", caps: [Some(60.0), Some(80.0), Some(180.0), Some(300.0), Some(1600.0)], multiplier: 1.0 },
    OdModelRow { key: "claude haiku 5 5", caps: [Some(15.0), Some(20.0), Some(45.0), Some(75.0), Some(400.0)], multiplier: 4.0 },
    OdModelRow { key: "mimo v2 6 pro", caps: [Some(15.0), Some(20.0), Some(45.0), Some(75.0), Some(400.0)], multiplier: 4.0 },
    OdModelRow { key: "gpt 6 luna", caps: [Some(15.0), Some(20.0), Some(45.0), Some(75.0), Some(400.0)], multiplier: 4.0 },
    OdModelRow { key: "minimax m4", caps: [Some(60.0), Some(80.0), Some(180.0), Some(300.0), None], multiplier: 1.0 },
    OdModelRow { key: "minimax m3 1 flash", caps: [Some(60.0), Some(80.0), Some(180.0), Some(300.0), None], multiplier: 1.0 },
    OdModelRow { key: "glm 5 3 flash", caps: [Some(60.0), Some(80.0), Some(180.0), Some(300.0), None], multiplier: 1.0 },
    OdModelRow { key: "deepseek v4 flash vision exp", caps: [Some(60.0), Some(80.0), Some(180.0), Some(300.0), None], multiplier: 1.0 },
    OdModelRow { key: "mimo v2 6 flash", caps: [Some(15.0), Some(20.0), Some(45.0), Some(75.0), None], multiplier: 4.0 },
    OdModelRow { key: "deepseek v4 flash", caps: [Some(60.0), Some(80.0), Some(180.0), Some(300.0), None], multiplier: 1.0 },
    OdModelRow { key: "hunyuan 4 flash", caps: [Some(60.0), Some(80.0), Some(180.0), Some(300.0), None], multiplier: 1.0 },
    OdModelRow { key: "hunyuan hy4 1 flash", caps: [Some(60.0), Some(80.0), Some(180.0), Some(300.0), None], multiplier: 1.0 },
    OdModelRow { key: "kimi k3 2 flash", caps: [Some(100.0), Some(130.0), Some(300.0), Some(500.0), None], multiplier: 0.6 },
    OdModelRow { key: "kimi k3 2 flash eco", caps: [Some(140.0), Some(190.0), None, None, None], multiplier: 0.42 },
    OdModelRow { key: "deepseek v4 1 flash 1214", caps: [Some(140.0), Some(190.0), Some(425.0), Some(710.0), None], multiplier: 0.42 },
    OdModelRow { key: "deepseek v4 1 flash eco", caps: [Some(220.0), Some(290.0), Some(660.0), Some(1110.0), None], multiplier: 0.27 },
];

/// Normalize a provider-listed model id/name for OD table lookup:
/// lowercased, every run of non-alphanumerics collapsed to one
/// space, trimmed. So `deepseek-v4-pro`, `DeepSeek V4 Pro` and
/// `deepseek_v4/pro` all land on `"deepseek v4 pro"`.
pub fn od_normalize_model(model: &str) -> String {
    let mut out = String::with_capacity(model.len());
    let mut last_space = true; // trims leading punctuation
    for ch in model.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

fn od_plan_index(plan: &OpenDesignPlan) -> Option<usize> {
    OPEN_DESIGN_PLANS.iter().position(|p| p.id == plan.id)
}

/// Included monthly usage (USD) for `model` on OpenDesign `plan`.
/// Published per-model rows win; a model (or plan column) with no
/// published value falls back to the plan's total monthly maximum,
/// marked `PlanTotal` — never a guessed per-model number. Unknown
/// plan: `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct OdModelAllowance {
    pub plan: String,
    pub model: String,
    pub monthly_usd: f64,
    pub multiplier: f64,
    pub source: OdAllowanceSource,
}

pub fn od_model_allowance(plan: &str, model: &str) -> Option<OdModelAllowance> {
    let p = open_design_plan(plan)?;
    let idx = od_plan_index(p)?;
    let key = od_normalize_model(model);
    let row = OD_MODEL_ROWS.iter().find(|r| r.key == key);
    let (monthly_usd, multiplier, source) = match (row, idx) {
        (Some(r), i) if i < 5 => match r.caps[i] {
            Some(cap) => (cap, r.multiplier, OdAllowanceSource::PerModel),
            None => (p.credit_cap, r.multiplier, OdAllowanceSource::PlanTotal),
        },
        _ => (p.credit_cap, 1.0, OdAllowanceSource::PlanTotal),
    };
    let monthly_usd = if monthly_usd.is_finite() && monthly_usd > 0.0 {
        monthly_usd
    } else {
        return None;
    };
    Some(OdModelAllowance {
        plan: p.id.to_string(),
        model: model.trim().to_string(),
        monthly_usd,
        multiplier,
        source,
    })
}

/// Effective plan cost of an OpenDesign model: fee / included
/// usage (per-model when published, else plan total).
pub fn od_effective_cost(plan: &str, model: &str) -> Option<EffectiveCost> {
    let p = open_design_plan(plan)?;
    let a = od_model_allowance(plan, model)?;
    Some(EffectiveCost {
        fee_usd: p.fee,
        monthly_usd: a.monthly_usd,
        factor: p.fee / a.monthly_usd,
        source: a.source,
    })
}

/// OpenDesign usable budgets for `model` on `plan`: monthly =
/// per-model (or plan-total) cap; the 7-day and 5-hour windows
/// scale by their published share of the plan total
/// (`window_cap / credit_cap × monthly`). Spend in each window
/// reduces that window's remaining budget.
pub fn od_usable_budgets(
    plan: &str,
    model: &str,
    used: &[WindowUsed],
) -> Option<Vec<WindowBudget>> {
    let p = open_design_plan(plan)?;
    let a = od_model_allowance(plan, model)?;
    if !(p.credit_cap > 0.0) {
        return None;
    }
    let share = |window_cap: f64| a.monthly_usd * (window_cap / p.credit_cap);
    let mut out = vec![window_budget("monthly", a.monthly_usd, used)];
    out.push(window_budget("7day", share(p.seven_day_cap), used));
    if let Some(five_h) = p.five_hour_cap {
        out.push(window_budget("5h", share(five_h), used));
    }
    Some(out)
}

/// Candidate A (preferred when the CLI reported the seven_day
/// window utilization): estimate this request's actual cost as its
/// list-price share of the group's used window budget.
///
/// Math (intentionally simple): window_price = plan_price * 7/30.
/// The caller groups a plan connection's requests by the window's
/// resets_at, takes utilization as the highest reading in the group
/// and group_list_total as the sum of the group's list costs, then
/// actual(request) = window_price * utilization
///                    * request_list_cost / group_list_total.
/// So a whole group sums to window_price * utilization regardless
/// of how many requests it holds (the previous per-request
/// list / utilization capacity made every request cost
/// window_price * utilization on its own).
///
/// Bias, stated on purpose: utilization counts ALL account use in
/// the window, including the user's own Claude Code use outside
/// DuskRouter in the same window. Outside use raises the group's
/// utilization, so the DuskRouter estimate is biased UP (it
/// overstates actual cost and never inflates savings). Missing
/// utilization/group data returns None, never a fabricated \.00.
pub fn claude_window_actual_cost(
    plan_price: f64,
    list_cost_usd: f64,
    utilization: Option<f64>,
    group_list_total: f64,
) -> Option<f64> {
    let utilization = utilization?;
    if !plan_price.is_finite() || plan_price <= 0.0 {
        return None;
    }
    if !list_cost_usd.is_finite() || list_cost_usd <= 0.0 {
        return None;
    }
    if !utilization.is_finite() || utilization <= 0.0 {
        return None;
    }
    if !group_list_total.is_finite() || group_list_total < list_cost_usd {
        return None;
    }
    let window_price = plan_price * CLAUDE_WINDOW_DAYS / 30.0;
    let actual = window_price * utilization * (list_cost_usd / group_list_total);
    actual.is_finite().then_some(actual)
}

/// Actual days in a UTC calendar month (28-31, leap-aware). Invalid
/// month degrades to 30 so a bad caller never divides by zero.
pub fn days_in_month_utc(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            if leap { 29 } else { 28 }
        }
        _ => 30,
    }
}

/// Fee for one provider week `[week_start_ms, week_end_ms)`
/// (UTC calendar months): `price * 7 / L_m`, splitting at month
/// boundaries when the week straddles them. Returns None for a
/// non-positive/non-finite price or start. `week_end_ms` is the
/// provider-stepped end (ET calendar week may be 167/169h at DST);
/// pass `week_start + 7d` for a plain UTC week.
pub fn claude_week_fee(plan_price: f64, week_start_ms: i64) -> Option<f64> {
    claude_week_fee_span(plan_price, week_start_ms, week_start_ms.checked_add(7 * 86_400_000)?)
}

/// As `claude_week_fee` but with an explicit (possibly DST-shortened)
/// week end. The 7 in the formula is scaled to the actual span so a
/// 167h spring-forward week prices as 167/168 of a normal week.
pub fn claude_week_fee_span(plan_price: f64, week_start_ms: i64, week_end_ms: i64) -> Option<f64> {
    if !plan_price.is_finite() || plan_price <= 0.0 || week_end_ms <= week_start_ms {
        return None;
    }
    // One week's fee regardless of its clock length: an ET week that
    // is 167h (spring-forward) still covers 7 calendar days, so the
    // fee is price*7/L_m split at month boundaries by *calendar*
    // days — seg_days below counts 167h as 6.958d; rescale segments
    // to 7 calendar days so a full week always prices as one week.
    let week_end = week_end_ms;
    let mut fee = 0.0f64;
    let mut seg_start = week_start_ms;
    while seg_start < week_end {
        let dt = chrono::DateTime::from_timestamp_millis(seg_start)?;
        let (next_year, next_month) = if dt.format("%m").to_string() == "12" {
            (dt.format("%Y").to_string().parse::<i32>().ok()? + 1, 1u32)
        } else {
            (dt.format("%Y").to_string().parse::<i32>().ok()?, dt.format("%m").to_string().parse::<u32>().ok()? + 1)
        };
        let month_end = chrono::NaiveDate::from_ymd_opt(next_year, next_month, 1)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .map(|n| n.and_utc().timestamp_millis())
            .unwrap_or(week_end);
        let seg_end = week_end.min(month_end);
        let seg_days = (seg_end - seg_start) as f64 / 86_400_000.0;
        if seg_days <= 0.0 {
            break;
        }
        let l_m = days_in_month_utc(
            dt.format("%Y").to_string().parse::<i32>().ok()?,
            dt.format("%m").to_string().parse::<u32>().ok()?,
        ) as f64;
        // Calendar-day share: a full ET week (incl. 167h/169h DST
        // weeks) is 7 days, so scale clock days to the week's clock
        // span / 7d. For a plain UTC week scale is exactly 1.
        let clock_span_days = (week_end - week_start_ms) as f64 / 86_400_000.0;
        let cal_days = if clock_span_days > 0.0 { seg_days * 7.0 / clock_span_days } else { seg_days };
        fee += plan_price * cal_days / l_m;
        seg_start = seg_end;
    }
    fee.is_finite().then_some(fee)
}

/// Candidate A with an explicit per-week fee (provider week price
/// already computed from actual month lengths). Identical validation
/// to `claude_window_actual_cost`, window price supplied by caller.
pub fn claude_window_actual_cost_at_week_fee(
    week_fee: f64,
    list_cost_usd: f64,
    utilization: Option<f64>,
    group_list_total: f64,
) -> Option<f64> {
    let utilization = utilization?;
    if !week_fee.is_finite() || week_fee <= 0.0 {
        return None;
    }
    if !list_cost_usd.is_finite() || list_cost_usd <= 0.0 {
        return None;
    }
    if !utilization.is_finite() || utilization <= 0.0 {
        return None;
    }
    if !group_list_total.is_finite() || group_list_total < list_cost_usd {
        return None;
    }
    let actual = week_fee * utilization * (list_cost_usd / group_list_total);
    actual.is_finite().then_some(actual)
}

/// `claude_group_actual_cost` with an optional provider-week fee.
/// `Some(fee)` uses `fee` for the group rule (candidate A);
/// `None` keeps today's flat `price*7/30` (missing/stale reset).
pub fn claude_group_actual_cost_with_week_fee(
    plan: &str,
    typed_price: Option<f64>,
    usage: &ClaudeUsageInfo,
    group_utilization: f64,
    group_list_total: f64,
    days: f64,
    range_list_total: f64,
    week_fee: Option<f64>,
) -> Option<f64> {
    let price = typed_price
        .filter(|p| p.is_finite() && *p > 0.0)
        .or_else(|| claude_plan_price(plan))?;
    if let Some(list) = usage.list_cost_usd {
        if group_utilization > 0.0 {
            let via = match week_fee {
                Some(fee) => claude_window_actual_cost_at_week_fee(fee, list, Some(group_utilization), group_list_total),
                None => claude_window_actual_cost(price, list, Some(group_utilization), group_list_total),
            };
            if let Some(actual) = via {
                return Some(actual);
            }
        }
        return claude_prorated_actual_cost(price, days, list, range_list_total);
    }
    None
}

/// Fee-share helper: price prorated over `[range_start, range_end)`
/// intersected with `[cycle_start, cycle_end)`, scaled by cycle length.
/// `None` for an empty/non-finite overlap.
pub fn fee_for_overlap(
    price: f64,
    range_start: i64,
    range_end: i64,
    cycle_start: i64,
    cycle_end: i64,
) -> Option<f64> {
    if !price.is_finite() || price <= 0.0 || cycle_end <= cycle_start {
        return None;
    }
    let overlap = range_end.min(cycle_end) - range_start.max(cycle_start);
    if overlap <= 0 {
        return None;
    }
    let v = price * overlap as f64 / (cycle_end - cycle_start) as f64;
    v.is_finite().then_some(v)
}

/// Candidate B (fallback when no utilization was reported): the plan
/// price prorated over the selected range — `days` of a 30-day month —
/// split across this plan's requests in the range by list-price share.
/// `range_list_total` is the sum of list costs for this plan's requests
/// in the same range/window the caller is aggregating; a non-positive
/// total (or a missing own list cost) returns `None`, never $0.00 or an
/// invented share.
pub fn claude_prorated_actual_cost(
    plan_price: f64,
    days: f64,
    list_cost_usd: f64,
    range_list_total: f64,
) -> Option<f64> {
    if !plan_price.is_finite() || plan_price <= 0.0 || days <= 0.0 {
        return None;
    }
    if !list_cost_usd.is_finite() || list_cost_usd < 0.0 {
        return None;
    }
    if !range_list_total.is_finite() || range_list_total <= 0.0 {
        return None;
    }
    let prorated = plan_price * days / 30.0;
    let actual = prorated * (list_cost_usd / range_list_total);
    actual.is_finite().then_some(actual)
}

/// The simplest honest per-request estimate for a Claude subscription
/// plan: the seven_day group rule (candidate A) when the group has a
/// utilization reading, else the plan price prorated over days and
/// split by list share (candidate B). Always an estimate - callers
/// must flag it as such. A typed monthlyCap/monthlyPrice override in
/// config still wins over this function (the caller checks config
/// first).
pub fn claude_group_actual_cost(
    plan: &str,
    typed_price: Option<f64>,
    usage: &ClaudeUsageInfo,
    group_utilization: f64,
    group_list_total: f64,
    days: f64,
    range_list_total: f64,
) -> Option<f64> {
    // Typed monthlyPrice wins over the built-in plan price (spec:
    // "typed monthlyPrice override wins" — reviewer F-item).
    let price = typed_price
        .filter(|p| p.is_finite() && *p > 0.0)
        .or_else(|| claude_plan_price(plan))?;
    if let Some(list) = usage.list_cost_usd {
        if group_utilization > 0.0 {
            if let Some(actual) =
                claude_window_actual_cost(price, list, Some(group_utilization), group_list_total)
            {
                return Some(actual);
            }
        }
        return claude_prorated_actual_cost(price, days, list, range_list_total);
    }
    None
}

/// The price book: list prices, Go model costs + caps, and
/// `duskrouter.priceOverrides` applied on top.
#[derive(Debug, Default, Clone)]
pub struct PriceBook {
    /// Key `"conn/model"`.
    models: HashMap<String, ModelRates>,
    /// Key `"conn/model"` -> parsed peak multipliers.
    multipliers: HashMap<String, Vec<Multiplier>>,
    /// Key bare model id -> {plan -> monthly cap USD}.
    caps: HashMap<String, HashMap<String, f64>>,
    /// Keys whose current rates came from catalog-row seeding
    /// (`seed_catalog_rates`), so a later catalog seed may refresh
    /// them while payload-loaded (authoritative) rates are never
    /// clobbered by a catalog row.
    catalog_seeded: HashSet<String>,
}

/// OpenRouter `/models` `pricing` object (per-token USD strings). Shared by
/// the catalog parser and this PriceBook loader so units cannot drift.
#[derive(Debug, Clone, Default)]
pub(crate) struct OrPricing {
    pub input_per_m: Option<f64>,
    pub output_per_m: Option<f64>,
    pub cached_input_per_m: Option<f64>,
    pub cache_write_per_m: Option<f64>,
    pub request_usd: Option<f64>,
    pub image_usd: Option<f64>,
    pub image_output_usd: Option<f64>,
    pub image_token_usd: Option<f64>,
    pub audio_usd: Option<f64>,
    pub audio_output_usd: Option<f64>,
    pub input_audio_cache_usd: Option<f64>,
    pub web_search_usd: Option<f64>,
    pub internal_reasoning_usd: Option<f64>,
    pub dynamic: bool,
    pub audio_basis: bool,
    pub basis: &'static str,
    pub raw_prompt: Option<String>,
    pub raw_completion: Option<String>,
    /// (above_tokens, input_per_m, output_per_m, cached_per_m, cache_write_per_m)
    pub steps: Vec<(u64, f64, f64, f64, f64)>,
}

fn or_num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
    .filter(|x| x.is_finite())
}

fn or_nonneg(v: Option<&Value>) -> Option<f64> {
    or_num(v).filter(|x| *x >= 0.0)
}

pub(crate) fn parse_openrouter_pricing(entry: &Value) -> Option<OrPricing> {
    let pricing = entry.get("pricing")?;
    if !pricing.is_object() {
        return None;
    }
    let raw = |k: &str| match pricing.get(k) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let tok = |k: &str| or_nonneg(pricing.get(k)).map(|v| v * 1_000_000.0);
    let mut p = OrPricing::default();
    p.raw_prompt = raw("prompt");
    p.raw_completion = raw("completion");
    p.request_usd = or_nonneg(pricing.get("request"));
    p.image_usd = or_nonneg(pricing.get("image"));
    p.image_output_usd = or_nonneg(pricing.get("image_output"));
    p.image_token_usd = or_nonneg(pricing.get("image_token"));
    p.audio_usd = or_nonneg(pricing.get("audio"));
    p.audio_output_usd = or_nonneg(pricing.get("audio_output"));
    p.input_audio_cache_usd = or_nonneg(pricing.get("input_audio_cache"));
    p.web_search_usd = or_nonneg(pricing.get("web_search"));
    p.internal_reasoning_usd = or_nonneg(pricing.get("internal_reasoning"));
    let prompt = tok("prompt");
    let completion = tok("completion");
    let cached = tok("input_cache_read");
    let write = tok("input_cache_write").or_else(|| tok("input_cache_write_1h"));
    let negative = ["prompt", "completion", "request", "image", "image_output", "audio", "audio_output"]
        .iter()
        .any(|k| or_num(pricing.get(*k)).is_some_and(|x| x < 0.0));
    let audio_model = entry
        .pointer("/architecture/output_modalities")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| matches!(v.as_str(), Some("speech") | Some("transcription"))));
    let unit_nonzero = |x: Option<f64>| x.is_some_and(|v| v > 0.0);
    let has_unit = unit_nonzero(p.request_usd)
        || unit_nonzero(p.image_usd)
        || unit_nonzero(p.image_output_usd)
        || unit_nonzero(p.image_token_usd)
        || unit_nonzero(p.audio_usd)
        || unit_nonzero(p.audio_output_usd);
    let unit_basis = if unit_nonzero(p.request_usd) {
        "request"
    } else if unit_nonzero(p.image_usd) || unit_nonzero(p.image_output_usd) || unit_nonzero(p.image_token_usd) {
        "image"
    } else {
        "audio"
    };
    let parse_steps = |base_in: f64, base_out: f64, base_cached: Option<f64>, base_write: Option<f64>| -> Vec<(u64, f64, f64, f64, f64)> {
        let mut steps = Vec::new();
        let Some(arr) = pricing.get("overrides").and_then(Value::as_array) else {
            return steps;
        };
        for ov in arr {
            let Some(above) = or_nonneg(ov.get("min_prompt_tokens")).map(|x| x as u64) else {
                continue;
            };
            let input = or_nonneg(ov.get("prompt")).map(|v| v * 1_000_000.0).unwrap_or(base_in);
            let output = or_nonneg(ov.get("completion")).map(|v| v * 1_000_000.0).unwrap_or(base_out);
            let step_cached = or_nonneg(ov.get("input_cache_read")).map(|v| v * 1_000_000.0).or(base_cached).unwrap_or(0.0);
            let step_write = or_nonneg(ov.get("input_cache_write")).map(|v| v * 1_000_000.0).or(base_write).unwrap_or(0.0);
            steps.push((above, input, output, step_cached, step_write));
        }
        steps.sort_by_key(|s| s.0);
        steps
    };
    if negative {
        p.dynamic = true;
        p.basis = "dynamic";
        return Some(p);
    }
    if audio_model {
        p.audio_basis = true;
        p.basis = "audio";
        return Some(p);
    }
    let prompt_zero = prompt == Some(0.0);
    let completion_zero = completion == Some(0.0);
    if prompt_zero && (completion_zero || completion.is_none()) && has_unit {
        p.basis = unit_basis;
        return Some(p);
    }
    if prompt_zero && completion_zero {
        p.input_per_m = Some(0.0);
        p.output_per_m = Some(0.0);
        p.cached_input_per_m = cached;
        p.cache_write_per_m = write;
        p.basis = "free";
        p.steps = parse_steps(0.0, 0.0, cached, write);
        return Some(p);
    }
    if prompt.is_some() || completion.is_some() {
        p.input_per_m = prompt;
        p.output_per_m = completion;
        p.cached_input_per_m = cached;
        p.cache_write_per_m = write;
        p.basis = "token";
        p.steps = parse_steps(prompt.unwrap_or(0.0), completion.unwrap_or(0.0), cached, write);
        return Some(p);
    }
    if has_unit {
        p.basis = unit_basis;
        return Some(p);
    }
    p.basis = "";
    Some(p)
}

impl PriceBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn models_len(&self) -> usize {
        self.models.len()
    }

    /// Insert payload-authoritative rates (payload loaders only):
    /// the key stops counting as catalog-seeded, so catalog seeding
    /// can never overwrite payload rates afterwards.
    fn insert_payload_rates(&mut self, key: String, rates: ModelRates) {
        self.catalog_seeded.remove(&key);
        self.models.insert(key, rates);
    }

    /// Seed rates for one priced `catalog_models` row under the exact
    /// `"{conn}/{model}"` key `lookup` resolves. Covers providers
    /// whose `/models` payload carries no token prices (e.g.
    /// OpenDesign) but whose catalog rows were priced by the
    /// models.dev fill: the fill writes rows only, so without this
    /// the book stays empty and every settled decision is unpriced.
    ///
    /// Both input and output per-1M rates must be present, finite
    /// and >= 0 (0/0 is a legitimate priced-free model); anything
    /// else stays unpriced (`None` cost, never $0). A key holding
    /// payload-loaded rates is left untouched; a key previously
    /// seeded from the catalog is refreshed. Returns true when a
    /// rate was inserted/refreshed.
    #[allow(clippy::too_many_arguments)]
    pub fn seed_catalog_rates(
        &mut self,
        conn: &str,
        model: &str,
        input_per_m: Option<f64>,
        output_per_m: Option<f64>,
        cached_input_per_m: Option<f64>,
        cache_write_per_m: Option<f64>,
        price_steps_json: Option<&str>,
        step_inherited: bool,
    ) -> bool {
        let valid = |v: Option<f64>| v.filter(|x| x.is_finite() && *x >= 0.0);
        let (Some(input), Some(output)) = (valid(input_per_m), valid(output_per_m)) else {
            return false;
        };
        let conn = conn.trim().to_ascii_lowercase();
        let model = model.trim().to_ascii_lowercase();
        if conn.is_empty() || model.is_empty() {
            return false;
        }
        let key = format!("{conn}/{model}");
        if self.models.contains_key(&key) && !self.catalog_seeded.contains(&key) {
            return false;
        }
        // Stored step JSON (`aboveTokens` + per-side `*PerM` rates,
        // missing sides fall back to the base rate; missing cache
        // sides stay 0.0 so `select` falls back to the step input).
        let mut steps: Vec<PriceStep> = Vec::new();
        if let Some(json) = price_steps_json {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(json) {
                for s in &arr {
                    let Some(above) = s.get("aboveTokens").and_then(Value::as_u64) else {
                        continue;
                    };
                    let num = |k: &str, base: f64| {
                        s.get(k)
                            .and_then(Value::as_f64)
                            .filter(|v| v.is_finite() && *v >= 0.0)
                            .unwrap_or(base)
                    };
                    steps.push(PriceStep {
                        above_tokens: above,
                        input_per_m: num("inputPerM", input),
                        output_per_m: num("outputPerM", output),
                        cached_input_per_m: num("cachedInputPerM", 0.0),
                        cache_write_per_m: num("cacheWritePerM", 0.0),
                    });
                }
                steps.sort_by_key(|s| s.above_tokens);
            }
        }
        self.models.insert(
            key.clone(),
            ModelRates {
                input_per_m: input,
                output_per_m: output,
                cached_input_per_m: valid(cached_input_per_m),
                cache_write_per_m: valid(cache_write_per_m),
                steps,
                step_inherited,
            },
        );
        self.catalog_seeded.insert(key);
        true
    }

    /// Seed prices for one connection from its `/models` payload:
    /// per-entry `*_cost_per_token` fields
    /// (top-level or under `model_info`) become `conn/model` rates.
    /// Entries without both input+output prices stay unpriced.
    pub fn load_from_models_payload(&mut self, conn: &str, payload: &Value) {
        let conn = conn.to_ascii_lowercase();
        let data: Vec<Value> = payload
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| payload.get("models").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        for entry in &data {
            let Some(model) = entry
                .get("id")
                .or_else(|| entry.get("model_name"))
                .or_else(|| entry.get("model"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let src = |name: &str| -> Option<f64> {
                entry
                    .get(name)
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .or_else(|| {
                        entry
                            .get("model_info")
                            .and_then(|i| i.get(name))
                            .and_then(Value::as_f64)
                            .filter(|v| v.is_finite())
                    })
            };
            if let (Some(input), Some(output)) = (src("input_cost_per_token"), src("output_cost_per_token")) {
                let cached = src("cache_read_input_token_cost");
                let write = src("cache_creation_input_token_cost");
                self.insert_payload_rates(
                    format!("{conn}/{}", model.to_ascii_lowercase()),
                    ModelRates {
                        input_per_m: input * 1_000_000.0,
                        output_per_m: output * 1_000_000.0,
                        cached_input_per_m: cached.map(|c| c * 1_000_000.0),
                        cache_write_per_m: write.map(|c| c * 1_000_000.0),
                        steps: Vec::new(),
                        step_inherited: false,
                    },
                );
                continue;
            }
            // OpenRouter string pricing: seed only token/free bases; request/
            // image/audio/dynamic stay unpriced (None cost, never $0).
            if let Some(p) = parse_openrouter_pricing(entry) {
                let usable = matches!(p.basis, "token" | "free")
                    && (p.input_per_m.is_some() || p.output_per_m.is_some());
                if !usable {
                    continue;
                }
                let steps = p
                    .steps
                    .iter()
                    .map(|&(above_tokens, input_per_m, output_per_m, cached, write)| PriceStep {
                        above_tokens,
                        input_per_m,
                        output_per_m,
                        cached_input_per_m: cached,
                        cache_write_per_m: write,
                    })
                    .collect();
                self.insert_payload_rates(
                    format!("{conn}/{}", model.to_ascii_lowercase()),
                    ModelRates {
                        input_per_m: p.input_per_m.unwrap_or(0.0),
                        output_per_m: p.output_per_m.unwrap_or(0.0),
                        cached_input_per_m: p.cached_input_per_m,
                        cache_write_per_m: p.cache_write_per_m,
                        steps,
                        step_inherited: false,
                    },
                );
            }
        }
    }

    /// Parse a per-token price map.
    /// Keys are `"provider/model"` or bare model names; `*_cost_per_token`
    /// become per-1M rates (×1e6) and `*_above_<N>k_tokens` become steps.
    pub fn load_per_token_map(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let map: serde_json::Map<String, Value> = serde_json::from_str(json)?;
        for (key, entry) in map {
            // Finding 6: lookup lowercases the model, so store lowercased
            // — a mixed-case key must still match.
            let (conn, model) = match key.split_once('/') {
                Some((conn, model)) => (conn.to_ascii_lowercase(), model.to_ascii_lowercase()),
                None => ("custom".to_owned(), key.to_ascii_lowercase()),
            };
            let input = num(&entry, "input_cost_per_token");
            let output = num(&entry, "output_cost_per_token");
            let (input, output) = match (input, output) {
                (Some(i), Some(o)) => (i, o),
                _ => continue,
            };
            let cached = num(&entry, "cache_read_input_token_cost");
            let write = num(&entry, "cache_creation_input_token_cost");
            let mut steps: Vec<PriceStep> = Vec::new();
            for (name, value) in entry.as_object().into_iter().flatten() {
                if let Some((side, above)) = parse_above_key(name) {
                    let rate = value.as_f64().unwrap_or(0.0) * 1_000_000.0;
                    upsert_step(&mut steps, above, side, rate);
                }
            }
            steps.sort_by_key(|step| step.above_tokens);
            self.insert_payload_rates(
                format!("{conn}/{model}"),
                ModelRates {
                    input_per_m: input * 1_000_000.0,
                    output_per_m: output * 1_000_000.0,
                    cached_input_per_m: cached.map(|c| c * 1_000_000.0),
                    cache_write_per_m: write.map(|c| c * 1_000_000.0),
                    steps,
                    step_inherited: false,
                },
            );
        }
        Ok(())
    }

    /// Parse the OpenCode Go model list (`GET /inference/go/v1/models`,
    /// `{object, data: [...]}`): per-1M `cost.text` prices, context-tier
    /// overrides, peak multipliers, and `go.monthly_usage` caps.
    /// As `load_go`, keyed under the actual connection the payload came
    /// from (finding 3: sibling Go conns `opencode-go-a1`/`-a2` must get
    /// their own Go rates, not the `opencode-go` default or the bare
    /// custom fallback). The plain `opencode-go/{model}` key is always
    /// written too, so sibling lookups resolve Go prices even before
    /// their own refresh lands.
    pub fn load_go_with_conn(&mut self, conn_id: &str, json: &str) -> Result<(), serde_json::Error> {
        self.load_go_inner(json, Some(conn_id))
    }

    pub fn load_go(&mut self, json: &str) -> Result<(), serde_json::Error> {
        self.load_go_inner(json, None)
    }

    fn load_go_inner(&mut self, json: &str, conn_id: Option<&str>) -> Result<(), serde_json::Error> {
        let payload: Value = serde_json::from_str(json)?;
        let data = payload
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in data {
            if !crate::decision_models::go_plan_includes(&entry) {
                continue;
            }
            let model = entry
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            if model.is_empty() {
                continue;
            }
            let text = entry.pointer("/cost/text");
            let (input_per_m, cached, write) = go_side_rates(text, "input");
            let output_per_m = go_side_rates(text, "output").0;
            let mut steps = go_steps(text);
            let mut rates = ModelRates {
                input_per_m,
                output_per_m,
                cached_input_per_m: cached,
                cache_write_per_m: write,
                steps: std::mem::take(&mut steps),
                step_inherited: false,
            };
            // Bare-model step inheritance: a Go entry without its own
            // steps inherits the bare model's steps.
            if rates.steps.is_empty() {
                if let Some(bare) = self.models.get(&format!("custom/{model}")) {
                    if !bare.steps.is_empty() {
                        rates.steps = bare.steps.clone();
                        rates.step_inherited = true;
                    }
                }
            }
            // Finding 3: key under the actual connection when given
            // (sibling ids), and always under the default key so
            // sibling lookups resolve Go prices via `lookup`.
            self.insert_payload_rates(format!("opencode-go/{model}"), rates.clone());
            if let Some(cid) = conn_id {
                let key = format!("{}/{model}", cid.to_ascii_lowercase());
                if key != format!("opencode-go/{model}") {
                    self.insert_payload_rates(key, rates);
                }
            }
            if let Some(mults) = entry.pointer("/cost/multipliers").and_then(Value::as_array) {
                let parsed: Vec<Multiplier> = mults.iter().filter_map(parse_multiplier).collect();
                if !parsed.is_empty() {
                    self.multipliers
                        .insert(format!("opencode-go/{model}"), parsed);
                }
            }
            if let Some(go) = entry.get("go").and_then(Value::as_object) {
                let usage = go.get("monthly_usage").and_then(Value::as_object);
                let mut caps = HashMap::new();
                for (plan, value) in usage.into_iter().flatten() {
                    if let Some(cap) = value.as_f64().filter(|c| *c > 0.0) {
                        caps.insert(plan.clone(), cap);
                    }
                }
                if !caps.is_empty() {
                    self.caps.insert(model.clone(), caps);
                }
            }
        }
        Ok(())
    }

    /// Apply `duskrouter.priceOverrides`: `{"conn/model": {inputPerM?,
    /// outputPerM?, cachedInputPerM?, cacheWritePerM?}}`.
    pub fn apply_price_overrides(&mut self, overrides: &Value) {
        let Some(map) = overrides.as_object() else { return };
        for (key, patch) in map {
            // An override patch makes the entry authoritative again:
            // drop any catalog-seeded mark so catalog seeding cannot
            // clobber the patched rates on a later refresh.
            let patched = {
                let Some(entry) = self.models.get_mut(key) else {
                    continue;
                };
                let mut patched = false;
                if let Some(v) = patch.get("inputPerM").and_then(Value::as_f64) {
                    entry.input_per_m = v;
                    patched = true;
                }
                if let Some(v) = patch.get("outputPerM").and_then(Value::as_f64) {
                    entry.output_per_m = v;
                    patched = true;
                }
                if let Some(v) = patch.get("cachedInputPerM").and_then(Value::as_f64) {
                    entry.cached_input_per_m = Some(v);
                    patched = true;
                }
                if let Some(v) = patch.get("cacheWritePerM").and_then(Value::as_f64) {
                    entry.cache_write_per_m = Some(v);
                    patched = true;
                }
                patched
            };
            if patched {
                self.catalog_seeded.remove(key);
            }
        }
    }

    /// Resolve rates for `conn/model`, falling back to the bare model id
    /// (any conn) when the exact key is absent.
    fn lookup(&self, conn: &str, model: &str) -> Option<&ModelRates> {
        let model = model.to_ascii_lowercase();
        let exact = format!("{}/{model}", conn.to_ascii_lowercase());
        self.models
            .get(&exact)
            // Finding 3: a sibling Go conn (`opencode-go-a*`) resolves
            // the default Go key before the bare-custom fallback.
            .or_else(|| {
                if exact.starts_with("opencode-go") {
                    self.models.get(&format!("opencode-go/{model}"))
                } else {
                    None
                }
            })
            .or_else(|| self.models.get(&format!("custom/{model}")))
    }

    /// Peak factor for `conn/model` at `ts_ms` (1.0 when none). Pub for
    /// analytics (load_rates): the real price-book multiplier at now,
    /// not a hardcoded 1.0.
    pub fn multiplier_factor_at(&self, conn: &str, model: &str, ts_ms: i64) -> f64 {
        self.multiplier_factor(conn, model, ts_ms)
    }

    fn multiplier_factor(&self, conn: &str, model: &str, ts_ms: i64) -> f64 {
        let Some(mults) = self.multipliers.get(&format!("{}/{model}", conn.to_ascii_lowercase()))
        else {
            return 1.0;
        };
        let millis = ts_ms.rem_euclid(86_400_000);
        let day = DAY_NAMES[(ts_ms / 86_400_000).rem_euclid(7) as usize];
        let minutes = (millis / 60_000) as i64;
        let mut factor = 1.0;
        for multiplier in mults {
            if let Some(days) = &multiplier.days {
                if !days.iter().any(|d| d.eq_ignore_ascii_case(day)) {
                    continue;
                }
            }
            if multiplier.windows.is_empty()
                || multiplier
                    .windows
                    .iter()
                    .any(|&(start, end)| minutes >= start && minutes < end)
            {
                factor *= multiplier.factor;
            }
        }
        factor
    }

    /// Selected step for `prompt_tokens`: highest `above_tokens <= prompt`,
    /// whole-request rates; base rates when no step applies.
    fn select(&self, conn: &str, model: &str, prompt_tokens: u64, ts_ms: i64) -> Option<(f64, f64, f64, f64)> {
        let rates = self.lookup(conn, model)?;
        let factor = self.multiplier_factor(conn, model, ts_ms);
        let step = rates
            .steps
            .iter()
            .rev()
            .find(|step| step.above_tokens <= prompt_tokens);
        let (input, output, cached, write) = match step {
            Some(step) => {
                // Cached rate falls back to the step's input rate when the
                // payload carries no cached rate for the step.
                let cached = if step.cached_input_per_m > 0.0 {
                    step.cached_input_per_m
                } else {
                    step.input_per_m
                };
                // Cache-write rate falls back to the step's input rate when
                // the payload carries no write rate for the step.
                let write = if step.cache_write_per_m > 0.0 {
                    step.cache_write_per_m
                } else {
                    step.input_per_m
                };
                (step.input_per_m, step.output_per_m, cached, write)
            }
            None => (
                rates.input_per_m,
                rates.output_per_m,
                rates.cached_input_per_m.unwrap_or(rates.input_per_m),
                rates.cache_write_per_m.unwrap_or(rates.input_per_m),
            ),
        };
        Some((input * factor, output * factor, cached * factor, write * factor))
    }

    /// Brain per-1k input rate for the step at `ctx_tokens` (NOT divided
    /// by 1,000 again; the free `core_cost_per_1k` does that for the
    /// per-1M list rate).
    pub fn core_cost_per_1k(&self, conn: &str, model: &str, ctx_tokens: u64) -> Option<f64> {
        let (input, _, _, _) = self.select(conn, model, ctx_tokens, now_ms())?;
        Some(core_cost_per_1k(input))
    }

    /// USD cost from real usage. `input_tokens` is uncached input; cached
    /// tokens price at `cachedInputPerM` when present, else the input
    /// rate. Uses the current UTC time for peak windows.
    pub fn usd_cost(&self, input_tokens: u64, cached_tokens: u64, completion_tokens: u64, conn: &str, model: &str) -> f64 {
        self.usd_cost_opt(input_tokens, cached_tokens, completion_tokens, conn, model).unwrap_or(0.0)
    }

    /// As `usd_cost`, but `None` when the model is unpriced.
    pub fn usd_cost_opt(&self, input_tokens: u64, cached_tokens: u64, completion_tokens: u64, conn: &str, model: &str) -> Option<f64> {
        self.usd_cost_at(input_tokens, cached_tokens, completion_tokens, conn, model, now_ms())
    }

    /// `usd_cost` with an explicit UTC timestamp (injectable time for
    /// peak-window tests).
    pub fn usd_cost_at(&self, input_tokens: u64, cached_tokens: u64, completion_tokens: u64, conn: &str, model: &str, ts_ms: i64) -> Option<f64> {
        self.usd_cost_at_w(input_tokens, cached_tokens, 0, completion_tokens, conn, model, ts_ms)
    }

    /// USD cost including cache-write tokens (B50). `input_tokens` is
    /// uncached input excluding cached and cache-write tokens; write
    /// tokens price at the step-selected `cache_write_per_m`, falling
    /// back to the step's input rate when the model carries no write
    /// price. Step selection uses the full prompt (input + cached +
    /// write); peak multipliers apply as to every other rate.
    pub fn usd_cost_w(&self, input_tokens: u64, cached_tokens: u64, cache_write_tokens: u64, completion_tokens: u64, conn: &str, model: &str) -> Option<f64> {
        self.usd_cost_at_w(input_tokens, cached_tokens, cache_write_tokens, completion_tokens, conn, model, now_ms())
    }

    /// As `usd_cost_w`, but with an explicit UTC timestamp.
    pub fn usd_cost_at_w(&self, input_tokens: u64, cached_tokens: u64, cache_write_tokens: u64, completion_tokens: u64, conn: &str, model: &str, ts_ms: i64) -> Option<f64> {
        let prompt = input_tokens.saturating_add(cached_tokens).saturating_add(cache_write_tokens);
        let (input, output, cached, write) = self.select(conn, model, prompt, ts_ms)?;
        Some(
            input_tokens as f64 * input / 1_000_000.0
                + cached_tokens as f64 * cached / 1_000_000.0
                + cache_write_tokens as f64 * write / 1_000_000.0
                + completion_tokens as f64 * output / 1_000_000.0,
        )
    }

    /// Actual-basis factor for a Go plan: plan monthly price divided by
    /// the model's published monthly cap. `None` for unknown plans/models
    /// or non-Go (API-key-only) connections.
    /// R6 helper: (input_per_m, output_per_m) for `conn/model` at
    /// full prompt context (step-selected). `None` unpriced.
    pub fn rates_per_m(&self, conn: &str, model: &str, prompt_tokens: u64) -> Option<(f64, f64)> {
        self.select(conn, model, prompt_tokens, now_ms()).map(|(i, o, _, _)| (i, o))
    }

    /// Full step-selected rates (input, output, cache-read, cache-write)
    /// per 1M at `prompt_tokens`, peak multiplier applied. `None` when
    /// unpriced. B1: lets the router price a measured token mix with the
    /// same fallback rules as `usd_cost_w` (cache rates fall back to the
    /// input rate when unpublished).
    pub fn rates_per_m_full(&self, conn: &str, model: &str, prompt_tokens: u64) -> Option<(f64, f64, f64, f64)> {
        self.select(conn, model, prompt_tokens, now_ms())
    }

    /// Per-model Go monthly caps for `model` (plan -> cap USD).
    /// Empty when the model carries no published caps (R8).
    pub fn caps_for(&self, model: &str) -> std::collections::HashMap<String, f64> {
        self.caps.get(&model.to_ascii_lowercase()).cloned().unwrap_or_default()
    }

    pub fn actual_factor(&self, plan: &str, model: &str) -> Option<f64> {
        let price = GO_PLAN_PRICES
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(plan))
            .map(|(_, price)| *price)?;
        let caps = self.caps.get(&model.to_ascii_lowercase())?;
        let cap = caps.get(plan)?;
        (*cap > 0.0).then_some(price / cap)
    }

    /// Per-model Go window caps for `plan`/`model` from the live
    /// `go.monthly_usage` payload (never hardcoded): monthly =
    /// published cap, 5-hour = 20%, weekly = 50%. `None` for an
    /// unset/unknown plan or a model with no published cap (the
    /// brief's "plan unset today" state stays safe, never invented).
    pub fn go_windows(&self, plan: &str, model: &str) -> Option<GoWindows> {
        let plan = plan.trim();
        if plan.is_empty() {
            return None;
        }
        let fee = GO_PLAN_PRICES
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(plan))
            .map(|(_, price)| *price)?;
        let caps = self.caps.get(&model.to_ascii_lowercase())?;
        let monthly_key = GO_PLAN_PRICES
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(plan))
            .map(|(name, _)| *name)?;
        let monthly = caps.get(monthly_key).copied().filter(|c| *c > 0.0 && c.is_finite())?;
        Some(GoWindows {
            plan: plan.to_ascii_lowercase(),
            model: model.to_ascii_lowercase(),
            fee_usd: fee,
            monthly_usd: monthly,
            five_hour_usd: monthly * 0.20,
            weekly_usd: monthly * 0.50,
            used: Vec::new(),
        })
    }

    /// Effective plan cost for `plan`/`model`: fee against the
    /// model's included monthly usage (`factor = fee / cap`).
    pub fn go_effective_cost(&self, plan: &str, model: &str) -> Option<EffectiveCost> {
        let w = self.go_windows(plan, model)?;
        Some(EffectiveCost {
            fee_usd: w.fee_usd,
            monthly_usd: w.monthly_usd,
            factor: w.fee_usd / w.monthly_usd,
            source: OdAllowanceSource::PerModel,
        })
    }

    /// Actual-basis USD cost: list cost × the Go plan factor.
    pub fn actual_usd_cost(&self, plan: &str, input_tokens: u64, cached_tokens: u64, completion_tokens: u64, conn: &str, model: &str) -> Option<f64> {
        let factor = self.actual_factor(plan, model)?;
        Some(self.usd_cost(input_tokens, cached_tokens, completion_tokens, conn, model) * factor)
    }

    /// As `actual_usd_cost`, including cache-write tokens (B50).
    pub fn actual_usd_cost_w(&self, plan: &str, input_tokens: u64, cached_tokens: u64, cache_write_tokens: u64, completion_tokens: u64, conn: &str, model: &str) -> Option<f64> {
        let factor = self.actual_factor(plan, model)?;
        Some(self.usd_cost_w(input_tokens, cached_tokens, cache_write_tokens, completion_tokens, conn, model)? * factor)
    }

    /// Estimated actual-basis USD cost for a Claude subscription plan:
    /// list cost (CLI total_cost_usd when relayed, else the priced
    /// token cost) times the seven_day group estimate (see
    /// claude_group_actual_cost). group_utilization is the highest
    /// utilization reading in this resets_at group (0.0 = none, so the
    /// prorated fallback applies). None when the plan is unknown or
    /// no list cost is available - never \.00.
    pub fn claude_group_usd_cost(
        &self,
        plan: &str,
        typed_price: Option<f64>,
        usage: &ClaudeUsageInfo,
        group_utilization: f64,
        group_list_total: f64,
        input_tokens: u64,
        cached_tokens: u64,
        completion_tokens: u64,
        conn: &str,
        model: &str,
        days: f64,
        range_list_total: f64,
        priced_group_list_total: f64,
    ) -> Option<f64> {
        let list = usage
            .list_cost_usd
            .filter(|c| c.is_finite() && *c >= 0.0)
            .or_else(|| self.usd_cost_opt(input_tokens, cached_tokens, completion_tokens, conn, model))?;
        let priced_usage = ClaudeUsageInfo {
            list_cost_usd: Some(list),
            utilization: usage.utilization,
            resets_at_s: usage.resets_at_s,
        };
        let effective_group_total = if usage.list_cost_usd.is_some() {
            group_list_total
        } else {
            priced_group_list_total
        };
        claude_group_actual_cost(plan, typed_price, &priced_usage, group_utilization, effective_group_total, days, range_list_total)
    }

    /// As `claude_group_usd_cost`, including cache-write tokens (B50):
    /// the token-priced fallback list cost prices writes at the
    /// model's cache-write rate (input rate when unpriced).
    pub fn claude_group_usd_cost_w(
        &self,
        plan: &str,
        typed_price: Option<f64>,
        usage: &ClaudeUsageInfo,
        group_utilization: f64,
        group_list_total: f64,
        input_tokens: u64,
        cached_tokens: u64,
        cache_write_tokens: u64,
        completion_tokens: u64,
        conn: &str,
        model: &str,
        days: f64,
        range_list_total: f64,
        priced_group_list_total: f64,
    ) -> Option<f64> {
        let list = usage
            .list_cost_usd
            .filter(|c| c.is_finite() && *c >= 0.0)
            .or_else(|| {
                self.usd_cost_w(input_tokens, cached_tokens, cache_write_tokens, completion_tokens, conn, model)
            })?;
        let priced_usage = ClaudeUsageInfo {
            list_cost_usd: Some(list),
            utilization: usage.utilization,
            resets_at_s: usage.resets_at_s,
        };
        let effective_group_total = if usage.list_cost_usd.is_some() {
            group_list_total
        } else {
            priced_group_list_total
        };
        claude_group_actual_cost(plan, typed_price, &priced_usage, group_utilization, effective_group_total, days, range_list_total)
    }

    /// True when the chosen step crossed an `above_tokens` threshold
    /// (the `priceStepWarning` flag; never drives compaction or pin moves).
    pub fn price_step_warning(&self, conn: &str, model: &str, prompt_tokens: u64) -> bool {
        let Some(rates) = self.lookup(conn, model) else {
            return false;
        };
        rates.steps.iter().any(|step| step.above_tokens <= prompt_tokens && step.above_tokens > 0)
    }

    /// Priciest priced member of the highest non-empty tier below
    /// REASONING (COMPLEX baseline, decisions §23); `None` when nothing
    /// is priced. Ladders are aligned with core `TIER_NAMES` order.
    pub fn baseline_cost_per_1k(tiers: &[Vec<autorouter_core_impl::ModelRef>]) -> Option<f64> {
        for tier in (0..tiers.len().saturating_sub(1)).rev() {
            let priced = tiers[tier]
                .iter()
                .filter_map(|model| model.cost_per_1k)
                .fold(None::<f64>, |best: Option<f64>, candidate| Some(best.map_or(candidate, |b| b.max(candidate))));
            if priced.is_some() {
                return priced;
            }
        }
        None
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn num(entry: &Value, key: &str) -> Option<f64> {
    entry.get(key).and_then(Value::as_f64)
}

/// `"input_cost_per_token_above_100k_tokens"` -> `("input", 100_000)`;
/// also `output_cost_per_token_above_*` and `cache_read_input_token_cost_above_*`.
fn parse_above_key(name: &str) -> Option<(&'static str, u64)> {
    let (side, rest) = if let Some(rest) = name.strip_prefix("input_cost_per_token_above_") {
        ("input", rest)
    } else if let Some(rest) = name.strip_prefix("output_cost_per_token_above_") {
        ("output", rest)
    } else if let Some(rest) = name.strip_prefix("cache_read_input_token_cost_above_") {
        ("cached", rest)
    } else if let Some(rest) = name.strip_prefix("cache_creation_input_token_cost_above_") {
        ("write", rest)
    } else {
        return None;
    };
    let kilo = rest.strip_suffix("_tokens")?;
    let kilo = kilo.strip_suffix("_batches").unwrap_or(kilo);
    let above: u64 = kilo.strip_suffix('k')?.parse().ok()?;
    Some((side, above.saturating_mul(1_000)))
}

fn upsert_step(steps: &mut Vec<PriceStep>, above: u64, side: &str, rate: f64) {
    if let Some(step) = steps.iter_mut().find(|step| step.above_tokens == above) {
        match side {
            "input" => step.input_per_m = rate,
            "output" => step.output_per_m = rate,
            "write" => step.cache_write_per_m = rate,
            _ => step.cached_input_per_m = rate,
        }
        return;
    }
    steps.push(PriceStep {
        above_tokens: above,
        input_per_m: if side == "input" { rate } else { 0.0 },
        output_per_m: if side == "output" { rate } else { 0.0 },
        cached_input_per_m: if side == "cached" { rate } else { 0.0 },
        cache_write_per_m: if side == "write" { rate } else { 0.0 },
    });
}

fn go_side_rates(text: Option<&Value>, side: &str) -> (f64, Option<f64>, Option<f64>) {
    let node = text.and_then(|text| text.get(side));
    let price = node.and_then(|node| node.get("price")).and_then(Value::as_f64).unwrap_or(0.0);
    let cached = node
        .and_then(|node| node.pointer("/cache/read"))
        .and_then(Value::as_f64);
    // `cache.write` may be an object ({"30m":..,"12h":..}) or a number;
    // take the first numeric value, like @opencode/ai cost.js.
    let write = match node.and_then(|node| node.pointer("/cache/write")) {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::Object(map)) => map.values().filter_map(Value::as_f64).next(),
        _ => None,
    };
    (price, cached, write)
}

fn go_steps(text: Option<&Value>) -> Vec<PriceStep> {
    let mut steps: Vec<PriceStep> = Vec::new();
    let Some(text) = text else { return steps };
    for (side, base) in [("input", text), ("output", text)] {
        let Some(overrides) = base.get(side).and_then(|node| node.get("overrides")).and_then(Value::as_array) else {
            continue;
        };
        for override_ in overrides {
            let Some(gt) = override_.pointer("/when/context/gt").and_then(Value::as_f64) else {
                continue;
            };
            let above = gt as u64;
            let price = override_.get("price").and_then(Value::as_f64).unwrap_or(0.0);
            let cached = override_.pointer("/cache/read").and_then(Value::as_f64);
            let write = match override_.pointer("/cache/write") {
                Some(Value::Number(n)) => n.as_f64(),
                Some(Value::Object(map)) => map.values().filter_map(Value::as_f64).next(),
                _ => None,
            };
            if !steps.iter().any(|step| step.above_tokens == above) {
                steps.push(PriceStep {
                    above_tokens: above,
                    input_per_m: 0.0,
                    output_per_m: 0.0,
                    cached_input_per_m: 0.0,
                    cache_write_per_m: 0.0,
                });
            }
            let step = steps.iter_mut().find(|step| step.above_tokens == above).unwrap();
            if side == "input" {
                step.input_per_m = price;
                if let Some(cached) = cached {
                    step.cached_input_per_m = cached;
                }
                if let Some(write) = write {
                    step.cache_write_per_m = write;
                }
            } else {
                step.output_per_m = price;
            }
        }
    }
    steps.sort_by_key(|step| step.above_tokens);
    steps
}

fn parse_multiplier(value: &Value) -> Option<Multiplier> {
    let factor = value.get("factor").and_then(Value::as_f64)?;
    let when = value.get("when")?;
    let days = when
        .get("utc_days")
        .or_else(|| when.get("utcDays"))
        .and_then(|node| node.get("in"))
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(|day| day.to_ascii_lowercase())
                .collect::<Vec<String>>()
        });
    let groups = when
        .get("any")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_else(|| vec![when.clone()]);
    let mut windows: Vec<(i64, i64)> = Vec::new();
    for group in groups {
        let conditions = group
            .get("all")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| vec![group.clone()]);
        let mut start: Option<i64> = None;
        let mut end: Option<i64> = None;
        for condition in conditions {
            let hours = condition.get("utc_hours").or_else(|| condition.get("utcHours"));
            if let Some(node) = hours {
                if let Some(gte) = node.get("gte").and_then(Value::as_str) {
                    start = parse_hhmm(gte);
                }
                if let Some(lt) = node.get("lt").and_then(Value::as_str) {
                    end = parse_hhmm(lt);
                }
            }
        }
        if let (Some(start), Some(end)) = (start, end) {
            windows.push((start, end));
        }
    }
    Some(Multiplier {
        days,
        windows,
        factor,
    })
}

fn parse_hhmm(value: &str) -> Option<i64> {
    let (hour, minute) = value.split_once(':')?;
    let hour: i64 = hour.parse().ok()?;
    let minute: i64 = minute.parse().ok()?;
    Some(hour * 60 + minute)
}

#[cfg(test)]
mod tests {
    use super::*;
    use autorouter_core_impl::ModelRef;

    // RED for B50: cache-write tokens were priced $0 (subtracted from
    // uncached input in pipeline.rs but never passed to pricing).
    // Price-map haiku fixture: input $0.10/M, cache-write $0.125/M above
    // 100k, $0.625/M. gpt-5-test has no cache-write price -> input rate.
    #[test]
    fn cache_write_tokens_priced_at_write_rate_with_input_fallback() {
        let b = book();
        // 150k prompt crosses the 100k step; step-selection prompt =
        // uncached + cached + write (1k + 0 + 149k = 150k).
        // uncached 1k × $0.50/M = $0.0005; write 149k × $0.625/M = $0.093125.
        let stepped = b
            .usd_cost_w(1_000, 0, 149_000, 0, "custom", "claude-haiku-5-5")
            .unwrap();
        assert!(
            (stepped - 0.093625).abs() < 1e-9,
            "step cache-write cost {stepped} expected 0.093625"
        );
        // Base rates below the step (prompt 99k < 100k threshold):
        // write 99k × $0.125/M = $0.012375.
        let base = b
            .usd_cost_w(0, 0, 99_000, 0, "custom", "claude-haiku-5-5")
            .unwrap();
        assert!(
            (base - 0.012375).abs() < 1e-9,
            "base cache-write cost {base} expected 0.012375"
        );
        // No cache-write price on the model -> charged at input rate ($3/M).
        let fallback = b
            .usd_cost_w(0, 0, 100_000, 0, "openai", "gpt-5-test")
            .unwrap();
        assert!(
            (fallback - 0.30).abs() < 1e-9,
            "input-rate fallback cost {fallback} expected 0.30"
        );
        // Zero cache-write spend identical to the legacy three-token cost.
        let zero = b
            .usd_cost_w(10_000, 5_000, 0, 2_000, "openai", "gpt-5-test")
            .unwrap();
        let legacy = b.usd_cost(10_000, 5_000, 2_000, "openai", "gpt-5-test");
        assert!(
            (zero - legacy).abs() < 1e-12,
            "zero-write cost {zero} must equal legacy {legacy}"
        );
    }

    const PRICE_MAP_FIXTURE: &str = r#"{
      "claude-haiku-5-5": {
        "input_cost_per_token": 1e-7,
        "output_cost_per_token": 5e-7,
        "cache_read_input_token_cost": 1e-8,
        "cache_creation_input_token_cost": 1.25e-7,
        "input_cost_per_token_above_100k_tokens": 5e-7,
        "output_cost_per_token_above_100k_tokens": 2.5e-6,
        "cache_read_input_token_cost_above_100k_tokens": 5e-8,
        "cache_creation_input_token_cost_above_100k_tokens": 6.25e-7
      },
      "openai/gpt-5-test": {
        "input_cost_per_token": 3e-6,
        "output_cost_per_token": 1.2e-5
      }
    }"#;

    const GO_FIXTURE: &str = r#"{
      "object": "list",
      "data": [
        {
          "id": "deepseek-v4.1-flash",
          "go": { "monthly_usage": { "go": 100, "go-plus": 200, "go-teams": 105 } },
          "cost": {
            "text": {
              "input": { "price": 0.15, "cache": { "read": 0.003 } },
              "output": { "price": 0.6 }
            },
            "multipliers": [
              {
                "when": {
                  "utc_days": { "in": ["mon", "tue", "wed", "thu", "fri"] },
                  "any": [
                    { "all": [ { "utc_hours": { "gte": "01:00" } }, { "utc_hours": { "lt": "04:00" } } ] },
                    { "all": [ { "utc_hours": { "gte": "06:00" } }, { "utc_hours": { "lt": "10:00" } } ] }
                  ]
                },
                "factor": 2
              }
            ]
          }
        },
        {
          "id": "deepseek-v4-pro",
          "go": { "monthly_usage": { "go": 15, "go-plus": 60, "go-teams": 20 } },
          "cost": {
            "text": {
              "input": { "price": 0.66, "cache": { "read": 0.022 } },
              "output": { "price": 1.98 }
            }
          }
        },
        {
          "id": "grok-4.7",
          "cost": {
            "text": {
              "input": { "price": 2, "cache": { "read": 0.5 }, "overrides": [ { "when": { "context": { "gt": 200000 } }, "price": 4, "cache": { "read": 1 } } ] },
              "output": { "price": 6, "overrides": [ { "when": { "context": { "gt": 200000 } }, "price": 12 } ] }
            }
          }
        },
        {
          "id": "claude-haiku-5-5",
          "cost": {
            "text": {
              "input": { "price": 0.1, "cache": { "read": 0.01 } },
              "output": { "price": 0.5 }
            }
          }
        }
      ]
    }"#;

    fn book() -> PriceBook {
        let mut book = PriceBook::new();
        book.load_per_token_map(PRICE_MAP_FIXTURE).unwrap();
        book.load_go(GO_FIXTURE).unwrap();
        book
    }

    /// Tuesday 2026-12-22T02:00:00Z (in the 01:00-04:00 peak window).
    fn ts(iso: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(iso)
            .unwrap()
            .timestamp_millis()
    }

    #[test]
    fn price_unit_1000x_conversion() {
        let book = book();
        // Sole conversion site: per-1M rate -> brain per-1k rate.
        assert!((core_cost_per_1k(3.0) - 0.003).abs() < 1e-12);
        // Hydration denominator is 1,000,000, never 1,000: $3/M list.
        assert!((book.lookup("openai", "gpt-5-test").unwrap().input_per_m - 3.0).abs() < 1e-12);
        // 10k input x $3/M -> $0.03.
        let cost = book.usd_cost(10_000, 0, 0, "openai", "gpt-5-test");
        assert!((cost - 0.03).abs() < 1e-9, "cost was {cost}");
        // Brain hydration: costPer1k = 3.0 / 1000 = 0.003; est = 0.003 * 10 = 0.03.
        let per_1k = book.core_cost_per_1k("openai", "gpt-5-test", 10_000).unwrap();
        assert!((per_1k - 0.003).abs() < 1e-12, "per_1k was {per_1k}");
        assert!((per_1k * 10.0 - 0.03).abs() < 1e-9);
    }

    #[test]
    fn haiku_100k_step_and_opencode_go_inheritance() {
        let book = book();
        // 50k tokens at $0.10/M -> $0.005.
        let low = book.usd_cost(50_000, 0, 0, "opencode-go", "claude-haiku-5-5");
        assert!((low - 0.005).abs() < 1e-9, "50k cost was {low}");
        // 150k tokens at the >100k step $0.50/M -> $0.075.
        let high = book.usd_cost(150_000, 0, 0, "opencode-go", "claude-haiku-5-5");
        assert!((high - 0.075).abs() < 1e-9, "150k cost was {high}");
        // The Go entry lacks its own steps -> inherits bare steps.
        let rates = book.lookup("opencode-go", "claude-haiku-5-5").unwrap();
        assert!(rates.step_inherited, "step_inherited must be true");
        assert_eq!(rates.steps.len(), 1);
        assert_eq!(rates.steps[0].above_tokens, 100_000);
        // Warning fires once the prompt crosses the step.
        assert!(book.price_step_warning("opencode-go", "claude-haiku-5-5", 150_000));
        assert!(!book.price_step_warning("opencode-go", "claude-haiku-5-5", 50_000));
    }

    #[test]
    fn actual_factor_from_go_caps() {
        let book = book();
        // Go $10 / cap $100 -> 0.10x.
        let go = book.actual_factor("go", "deepseek-v4.1-flash").unwrap();
        assert!((go - 0.10).abs() < 1e-9, "go factor was {go}");
        // Go Plus $40 / cap $200 -> 0.20x.
        let plus = book.actual_factor("go-plus", "deepseek-v4.1-flash").unwrap();
        assert!((plus - 0.20).abs() < 1e-9, "go-plus factor was {plus}");
        // DeepSeek V4 Pro on Go cap $15 -> 10/15 = 0.67x.
        let pro = book.actual_factor("go", "deepseek-v4-pro").unwrap();
        assert!((pro - 0.67).abs() < 0.01, "pro factor was {pro}");
        // Unknown plan/model -> None (API-key-only has no Actual figure).
        assert!(book.actual_factor("go", "unknown-model").is_none());
        assert!(book.actual_factor("enterprise", "deepseek-v4-pro").is_none());
    }

    #[test]
    fn forecast_burn_constant_rate() {
        // 4 samples over 4h, $10 total actual on $100 budget =
        // 2.5%/hr burn; 50% left -> exhausts in 20h.
        let now = 1_700_000_000_000i64;
        let samples: Vec<(i64, f64)> = (0..4).map(|i| (now + i * 3_600_000, 2.5)).collect();
        let reset = now + 48 * 3_600_000;
        let (burn, n, span, ex) = forecast_burn(&samples, 0.5, 100.0, Some(reset), now + 3 * 3_600_000);
        assert_eq!(n, 4);
        assert!((span - 3.0).abs() < 1e-9);
        assert!((burn.unwrap() - 3.3333333).abs() < 0.01, "burn {burn:?}");
        assert!(ex.is_some() && ex.unwrap() < reset);
        // Insufficient data.
        let (b2, _, _, _) = forecast_burn(&samples[..2], 0.5, 100.0, Some(reset), now);
        assert!(b2.is_none());
        // Will not exhaust before reset when burn slow.
        let slow: Vec<(i64, f64)> = (0..4).map(|i| (now + i * 3_600_000, 0.1)).collect();
        let (_, _, _, ex2) = forecast_burn(&slow, 0.9, 100.0, Some(now + 5 * 3_600_000), now + 3 * 3_600_000);
        assert!(ex2.is_none());
        // Tiny budget must not print inf%/hr: burn stays finite & clamped.
        let tiny: Vec<(i64, f64)> = (0..4).map(|i| (now + i * 3_600_000, 1.0)).collect();
        let (b3, _, _, _) = forecast_burn(&tiny, 0.5, 0.001, Some(now + 5 * 3_600_000), now);
        let b3 = b3.expect("burn present");
        assert!(b3.is_finite() && b3 <= 10_000.0, "clamped finite burn: {b3}");
    }

    #[test]
    fn go_peak_multiplier_applies_in_window() {
        let book = book();
        let conn = "opencode-go";
        let model = "deepseek-v4.1-flash";
        // In-window (Tuesday 02:00 UTC, 01:00-04:00): 2x list $0.15/M -> $0.30/M.
        let in_window = book.usd_cost_at(1_000_000, 0, 0, conn, model, ts("2026-12-22T02:00:00Z"));
        assert!((in_window.unwrap() - 0.30).abs() < 1e-9, "in-window cost was {in_window:?}");
        // Second in-window band (Tuesday 07:00 UTC, 06:00-10:00): also 2x.
        let second = book.usd_cost_at(1_000_000, 0, 0, conn, model, ts("2026-12-22T07:00:00Z"));
        assert!((second.unwrap() - 0.30).abs() < 1e-9, "second-band cost was {second:?}");
        // Outside the window (Tuesday 05:00 UTC): 1x list -> $0.15.
        let outside = book.usd_cost_at(1_000_000, 0, 0, conn, model, ts("2026-12-22T05:00:00Z"));
        assert!((outside.unwrap() - 0.15).abs() < 1e-9, "outside cost was {outside:?}");
        // Weekend (Saturday 02:00 UTC): 1x -> $0.15.
        let weekend = book.usd_cost_at(1_000_000, 0, 0, conn, model, ts("2026-12-26T02:00:00Z"));
        assert!((weekend.unwrap() - 0.15).abs() < 1e-9, "weekend cost was {weekend:?}");
    }

    #[test]
    fn go_context_tier_step() {
        let book = book();
        let conn = "opencode-go";
        // grok-4.7: $2/M below 200k, $4/M above (parsed from overrides).
        let below = book.usd_cost_at(150_000, 0, 0, conn, "grok-4.7", ts("2026-12-22T05:00:00Z"));
        assert!((below.unwrap() - 0.30).abs() < 1e-9, "below-tier cost was {below:?}");
        let above = book.usd_cost_at(250_000, 0, 0, conn, "grok-4.7", ts("2026-12-22T05:00:00Z"));
        assert!((above.unwrap() - 1.00).abs() < 1e-9, "above-tier cost was {above:?}");
        // Cached tokens use the step's cached rate ($1/M above tier).
        let cached = book.usd_cost_at(250_000, 100_000, 0, conn, "grok-4.7", ts("2026-12-22T05:00:00Z"));
        assert!((cached.unwrap() - 1.10).abs() < 1e-9, "cached cost was {cached:?}");
        // Own steps -> not inherited.
        assert!(!book.lookup(conn, "grok-4.7").unwrap().step_inherited);
    }

    #[test]
    fn baseline_is_priciest_complex_member() {
        let tiers = vec![
            vec![ModelRef { provider: "opencode-go".into(), model: "cheap".into(), variant: None, cost_per_1k: Some(0.001) }],
            vec![ModelRef { provider: "anthropic".into(), model: "sonnet".into(), variant: None, cost_per_1k: Some(0.003) }],
            vec![
                ModelRef { provider: "anthropic".into(), model: "haiku".into(), variant: None, cost_per_1k: Some(0.0001) },
                ModelRef { provider: "openai".into(), model: "gpt-5-test".into(), variant: None, cost_per_1k: Some(0.003) },
                ModelRef { provider: "xai".into(), model: "unpriced".into(), variant: None, cost_per_1k: None },
            ],
            vec![ModelRef { provider: "anthropic".into(), model: "opus".into(), variant: None, cost_per_1k: Some(0.015) }],
        ];
        // REASONING (index 3) excluded; COMPLEX (index 2) priciest priced = 0.003.
        let baseline = PriceBook::baseline_cost_per_1k(&tiers).unwrap();
        assert!((baseline - 0.003).abs() < 1e-12, "baseline was {baseline}");
    }

    fn usage(list: Option<f64>, util: Option<f64>) -> ClaudeUsageInfo {
        ClaudeUsageInfo { list_cost_usd: list, utilization: util, resets_at_s: None }
    }

    #[test]
    fn claude_plan_prices_verified_and_matched_case_insensitively() {
        // Source cited at CLAUDE_PLAN_PRICES: claude.com/pricing (2026-12-23).
        assert_eq!(claude_plan_price("claude-pro"), Some(20.0));
        assert_eq!(claude_plan_price("Claude-Max-5X"), Some(100.0));
        assert_eq!(claude_plan_price(" claude-max-20x "), Some(200.0));
        assert!(is_claude_plan("claude-max-5x"));
        assert!(!is_claude_plan("go"));
        assert_eq!(claude_plan_price("claude-ultra"), None);
        assert_eq!(claude_plan_price(""), None);
    }

    #[test]
    fn open_design_plan_prices_verified_case_insensitive_and_credits() {
        assert_eq!(open_design_plan_price("od-go"), Some(10.0));
        assert_eq!(open_design_plan_price("OD-Go-Plus"), Some(20.0));
        assert_eq!(open_design_plan_price(" od-go-pro "), Some(100.0));
        assert_eq!(open_design_plan_price("od-go-max"), Some(200.0));
        assert!(is_open_design_plan("od-go-max"));
        assert!(!is_open_design_plan("go"));
        assert_eq!(open_design_plan_price("od-ultra"), None);
        assert_eq!(open_design_plan_price(""), None);
        // Credit-at-face totals (coding + top-up).
        assert_eq!(open_design_plan_credit("od-go"), Some(220.0));
        assert_eq!(open_design_plan_credit("od-go-plus"), Some(310.0));
        assert_eq!(open_design_plan_credit("od-go-pro"), Some(780.0));
        assert_eq!(open_design_plan_credit("od-go-max"), Some(1410.0));
        assert_eq!(open_design_plan_credit("nope"), None);
        // Generic accessor: fee+credit for go/claude/open-design, None otherwise.
        assert_eq!(plan_charge("opencode-go", "go-plus"), Some((40.0, None)));
        assert_eq!(plan_charge("claude-bridge", "claude-pro"), Some((20.0, None)));
        assert_eq!(plan_charge("open-design", "od-go-pro"), Some((100.0, Some(780.0))));
        assert_eq!(plan_charge("openrouter", "go"), None);
        assert_eq!(plan_charge("open-design", "nope"), None);
    }

    #[test]
    fn days_in_month_utc_actual_lengths() {
        // Actual calendar lengths incl. leap Feb.
        assert_eq!(days_in_month_utc(2027, 2), 28);
        assert_eq!(days_in_month_utc(2028, 2), 29);
        assert_eq!(days_in_month_utc(2027, 1), 31);
        assert_eq!(days_in_month_utc(2027, 4), 30);
        assert_eq!(days_in_month_utc(2027, 13), 30, "invalid month degrades to flat 30");
    }

    #[test]
    fn claude_week_fee_uses_actual_month_days_and_splits_straddle() {
        // Week fully in Feb 2027 (28d): fee = 28*7/28 = 7.
        let feb_week_start = chrono::NaiveDate::from_ymd_opt(2027, 2, 3).unwrap()
            .and_hms_opt(9, 0, 0).unwrap().and_utc().timestamp_millis();
        let v = claude_week_fee(28.0, feb_week_start).unwrap();
        assert!((v - 7.0).abs() < 1e-9, "feb week fee {v}");
        // Week straddling Jan31/Feb1: Jan29 09:00 UTC +7d = Feb5.
        // Jan part Jan29 09:00-Feb1 00:00 = 2.625d at L=31, Feb part
        // 4.375d at L=28 (UTC months): fee = p*(2.625/31+4.375/28).
        let start = chrono::NaiveDate::from_ymd_opt(2027, 1, 29).unwrap()
            .and_hms_opt(9, 0, 0).unwrap().and_utc().timestamp_millis();
        let v = claude_week_fee(31.0, start).unwrap();
        let feb1 = chrono::NaiveDate::from_ymd_opt(2027, 2, 1).unwrap()
            .and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis();
        let jan_days = (feb1 - start) as f64 / 86_400_000.0;
        let expected = 31.0 * (jan_days / 31.0 + (7.0 - jan_days) / 28.0);
        assert!((v - expected).abs() < 1e-9, "straddle {v} exp {expected}");
    }

    #[test]
    fn claude_actual_with_week_fee_uses_supplied_fee() {
        // With week fee $7 (28 price, Feb): req $2 of $10 at 10% util
        // => 7 * 0.10 * 0.2 = 0.14. Legacy flat would be 28*7/30*0.1*0.2.
        let a = claude_window_actual_cost_at_week_fee(7.0, 2.0, Some(0.10), 10.0).unwrap();
        assert!((a - 0.14).abs() < 1e-9, "{a}");
        assert!(claude_window_actual_cost_at_week_fee(0.0, 2.0, Some(0.1), 10.0).is_none());
        let usage = crate::pricing::ClaudeUsageInfo { list_cost_usd: Some(2.0), utilization: Some(0.10), resets_at_s: Some(1_800_000_000) };
        let b = claude_group_actual_cost_with_week_fee("claude-pro", Some(28.0), &usage, 0.10, 10.0, 7.0, 10.0, Some(7.0)).unwrap();
        assert!((b - 0.14).abs() < 1e-9, "group week fee {b}");
        // None week fee falls back to legacy flat window price.
        let c = claude_group_actual_cost_with_week_fee("claude-pro", Some(28.0), &usage, 0.10, 10.0, 7.0, 10.0, None).unwrap();
        assert!((c - 28.0 * 7.0 / 30.0 * 0.10 * 0.2).abs() < 1e-9, "legacy fallback {c}");
    }

    #[test]
    fn claude_seven_day_window_sums_to_window_price_times_group_utilization() {
        // Max 5x $100: seven_day window price = 100 * 7/30 = $23.3333.
        // Group list total $10, highest utilization 0.10:
        // actual(req $2) = 23.3333 * 0.10 * 2/10 = $0.466667.
        let a = claude_window_actual_cost(100.0, 2.0, Some(0.10), 10.0).unwrap();
        assert!((a - 0.4666666667).abs() < 1e-9, "window estimate was {a}");
        // Same share at 100% utilization: whole window price split
        // by list share: 23.3333 * 2/10 = $4.666667.
        let full = claude_window_actual_cost(100.0, 2.0, Some(1.0), 10.0).unwrap();
        assert!((full - 4.6666666667).abs() < 1e-9, "full-window estimate was {full}");
        // Pro $20: window = 20 * 7/30 = $4.6667; req $1 of $10 at
        // 20% (group max) -> 4.6667 * 0.20 * 0.1 = $0.0933333.
        let pro = claude_window_actual_cost(20.0, 1.0, Some(0.20), 10.0).unwrap();
        assert!((pro - 0.0933333333).abs() < 1e-9, "pro estimate was {pro}");
        // The whole group sums to window_price * utilization.
        let b = claude_window_actual_cost(100.0, 8.0, Some(0.10), 10.0).unwrap();
        assert!((a + b - 100.0 * 7.0 / 30.0 * 0.10).abs() < 1e-9, "group sum was {}", a + b);
    }

    #[test]
    fn claude_window_estimate_is_none_without_data_never_zero() {
        assert!(claude_window_actual_cost(100.0, 2.0, None, 10.0).is_none());
        assert!(claude_window_actual_cost(100.0, 2.0, Some(0.0), 10.0).is_none());
        assert!(claude_window_actual_cost(100.0, 0.0, Some(0.10), 10.0).is_none());
        assert!(claude_window_actual_cost(0.0, 2.0, Some(0.10), 10.0).is_none());
        assert!(claude_window_actual_cost(100.0, f64::NAN, Some(0.10), 10.0).is_none());
        assert!(claude_window_actual_cost(100.0, 2.0, Some(0.10), 0.0).is_none());
        assert!(claude_window_actual_cost(100.0, 2.0, Some(0.10), 1.0).is_none());
    }

    #[test]
    fn claude_prorated_fallback_splits_range_price_by_list_share() {
        // 7 days of Max $100 = $23.333; this request $2 of $10 range
        // list total -> $4.6667.
        let b = claude_prorated_actual_cost(100.0, 7.0, 2.0, 10.0).unwrap();
        assert!((b - 4.6666666667).abs() < 1e-9, "prorated estimate was {b}");
        // 30 days, sole request: full plan price.
        let sole = claude_prorated_actual_cost(100.0, 30.0, 5.0, 5.0).unwrap();
        assert!((sole - 100.0).abs() < 1e-9, "sole-request estimate was {sole}");
        // Missing range total -> None, never $0.00 or invented share.
        assert!(claude_prorated_actual_cost(100.0, 7.0, 2.0, 0.0).is_none());
        assert!(claude_prorated_actual_cost(100.0, 0.0, 2.0, 10.0).is_none());
    }

    #[test]
    fn claude_estimated_prefers_window_then_prorated_and_requires_list() {
        let with_util = usage(Some(2.0), Some(0.10));
        let a = claude_group_actual_cost("claude-max-5x", None, &with_util, 0.10, 10.0, 7.0, 10.0).unwrap();
        assert!((a - 0.4666666667).abs() < 1e-9, "window-first estimate was {a}");
        // No utilization -> prorated fallback (7 days, $2 of $10).
        let no_util = usage(Some(2.0), None);
        let b = claude_group_actual_cost("claude-max-5x", None, &no_util, 0.0, 10.0, 7.0, 10.0).unwrap();
        assert!((b - 4.6666666667).abs() < 1e-9, "fallback estimate was {b}");
        // No list cost at all -> None (never $0.00).
        let no_list = usage(None, Some(0.10));
        assert!(claude_group_actual_cost("claude-max-5x", None, &no_list, 0.10, 10.0, 7.0, 10.0).is_none());
        // Unknown plan without a typed price -> None.
        assert!(claude_group_actual_cost("mystery-plan", None, &with_util, 0.10, 10.0, 7.0, 10.0).is_none());
        // A typed price still prices an unknown-named plan.
        let typed = claude_group_actual_cost("mystery-plan", Some(100.0), &with_util, 0.10, 10.0, 7.0, 10.0).unwrap();
        assert!((typed - 0.4666666667).abs() < 1e-9, "typed-price estimate was {typed}");
    }

    #[test]
    fn claude_book_cost_falls_back_to_priced_tokens() {
        let b = book();
        // Relayed CLI list cost wins over token pricing: Pro $20,
        // window = 20*7/30, group max utilization 20%, group list
        // total $10, this request $1 -> 4.6667 * 0.20 * 0.1.
        let relayed = b
            .claude_group_usd_cost("claude-pro", None, &usage(Some(1.0), Some(0.20)), 0.20, 10.0, 0, 0, 0, "openai", "gpt-5-test", 7.0, 10.0, 10.0)
            .unwrap();
        assert!((relayed - 0.0933333333).abs() < 1e-9, "relayed estimate was {relayed}");
        // Without a relayed cost, priced tokens supply the list cost:
        // 10k input at $3/M = $0.03; sole group member (group total
        // $0.03) at 20% -> whole window share * 0.20 * 1.0.
        let priced = b
            .claude_group_usd_cost("claude-pro", None, &usage(None, Some(0.20)), 0.20, 0.03, 10_000, 0, 0, "openai", "gpt-5-test", 7.0, 10.0, 0.03)
            .unwrap();
        assert!((priced - 0.9333333333).abs() < 1e-9, "priced estimate was {priced}");
        // Unknown plan + unpriced model -> None.
        assert!(b
            .claude_group_usd_cost("mystery-plan", None, &usage(None, Some(0.20)), 0.20, 0.03, 10_000, 0, 0, "openai", "nope", 7.0, 10.0, 0.03)
            .is_none());
    }

    #[test]
    fn go_prices_load_under_actual_connection_id() {
        // Sibling Go conns (opencode-go-a1/a2) must get their own Go rates,
        // not the bare-custom fallback or null. load_go(conn_id) keys the
        // book by the connection the payload came from.
        let mut b = PriceBook::new();
        b.load_per_token_map(r#"{"deepseek-v4.1-flash": {"input_cost_per_token": 0.000003, "output_cost_per_token": 0.000006}}"#).unwrap();
        b.load_go_with_conn("opencode-go-a1", GO_FIXTURE).unwrap();
        // Outside the peak window (Tue 05:00 UTC): Go input $0.15/M,
        // not the price-map $3/M. Use usd_cost_at so the peak multiplier
        // (2x in-window) cannot flake the expectation.
        let out_ts = ts("2026-12-22T05:00:00Z");
        let c = b.usd_cost_at(1_000_000, 0, 0, "opencode-go-a1", "deepseek-v4.1-flash", out_ts).unwrap();
        assert!((c - 0.15).abs() < 1e-9, "a1 must price at Go rates, got {c}");
        // The unsuffixed conn still resolves through the default key.
        let c0 = b.usd_cost_at(1_000_000, 0, 0, "opencode-go", "deepseek-v4.1-flash", out_ts).unwrap();
        assert!((c0 - 0.15).abs() < 1e-9, "opencode-go must keep Go rates, got {c0}");
        // Load under plain opencode-go (load_go) prices a2 via default key too.
        let mut b2 = PriceBook::new();
        b2.load_per_token_map(r#"{"deepseek-v4.1-flash": {"input_cost_per_token": 0.000003, "output_cost_per_token": 0.000006}}"#).unwrap();
        b2.load_go(GO_FIXTURE).unwrap();
        let c2 = b2.usd_cost_at(1_000_000, 0, 0, "opencode-go-a2", "deepseek-v4.1-flash", out_ts).unwrap();
        assert!((c2 - 0.15).abs() < 1e-9, "a2 must resolve Go rates via default key, got {c2}");
    }

    #[test]
    fn go_pricing_skips_decision_and_embedding_entries() {
        // Only plan (chat / no-type) Go entries enter the PriceBook;
        // decision and embedding listing entries get no opencode-go key.
        let mut b = PriceBook::new();
        b.load_go(r#"{"data":[
            {"id":"go-decider","type":"decision","cost":{"text":{"input":{"price":1},"output":{"price":2}}}},
            {"id":"go-embed","type":"embedding","cost":{"text":{"input":{"price":1},"output":{"price":2}}}},
            {"id":"go-chat","type":"chat","cost":{"text":{"input":{"price":1},"output":{"price":2}}}},
            {"id":"go-legacy","cost":{"text":{"input":{"price":1},"output":{"price":2}}}}
        ]}"#).unwrap();
        assert!(b.lookup("opencode-go", "go-decider").is_none(), "decision entry must not price");
        assert!(b.lookup("opencode-go", "go-embed").is_none(), "embedding entry must not price");
        assert!(b.lookup("opencode-go", "go-chat").is_some(), "chat entry must price");
        assert!(b.lookup("opencode-go", "go-legacy").is_some(), "no-type legacy entry must price");
    }

    #[test]
    fn go_windows_are_20pct_5h_and_50pct_weekly_of_monthly_cap() {
        let book = book();
        // deepseek-v4.1-flash Go caps: go=100, go-plus=200, go-teams=105.
        let w = book.go_windows("go", "deepseek-v4.1-flash").unwrap();
        assert!((w.monthly_usd - 100.0).abs() < 1e-9, "go monthly {w:?}");
        assert!((w.five_hour_usd - 20.0).abs() < 1e-9, "5h = 20% of 100: {w:?}");
        assert!((w.weekly_usd - 50.0).abs() < 1e-9, "weekly = 50%: {w:?}");
        let p = book.go_windows("go-plus", "deepseek-v4.1-flash").unwrap();
        assert!((p.monthly_usd - 200.0).abs() < 1e-9 && (p.five_hour_usd - 40.0).abs() < 1e-9 && (p.weekly_usd - 100.0).abs() < 1e-9, "{p:?}");
        let t = book.go_windows("go-teams", "deepseek-v4.1-flash").unwrap();
        assert!((t.monthly_usd - 105.0).abs() < 1e-9 && (t.five_hour_usd - 21.0).abs() < 1e-9 && (t.weekly_usd - 52.5).abs() < 1e-9, "{t:?}");
        // Unset/unknown plan or model: never invented.
        assert!(book.go_windows("", "deepseek-v4.1-flash").is_none());
        assert!(book.go_windows("enterprise", "deepseek-v4.1-flash").is_none());
        assert!(book.go_windows("go", "no-such-model").is_none());
        // Case-insensitive plan match.
        assert!(book.go_windows(" GO-PLUS ", "deepseek-v4.1-flash").is_some());
    }

    #[test]
    fn go_window_caps_usable_budgets_limit_by_tightest_window() {
        let book = book();
        let w = book.go_windows("go", "deepseek-v4.1-flash").unwrap();
        let full = w.usable_budgets();
        assert_eq!(full.len(), 3);
        assert!((full[0].remaining_usd - 20.0).abs() < 1e-9 && full[0].window == "5h", "{full:?}");
        assert!((full[1].remaining_usd - 50.0).abs() < 1e-9 && full[1].window == "weekly", "{full:?}");
        assert!((full[2].remaining_usd - 100.0).abs() < 1e-9 && full[2].window == "monthly", "{full:?}");
        // Tightest window binds: at full allowance the 5h window (20) is
        // the amount usable right now, not the monthly 100.
        assert!((w.effective_monthly_usd() - 20.0).abs() < 1e-9);
        // Windows exhausted by usage shrink the usable budget to the tightest.
        let spent = w.clone().with_used(&[WindowUsed { window: "weekly", used_usd: 40.0 }, WindowUsed { window: "monthly", used_usd: 10.0 }]);
        let b = spent.usable_budgets();
        assert!((b[1].remaining_usd - 10.0).abs() < 1e-9, "weekly 50-40: {b:?}");
        assert!((spent.effective_monthly_usd() - 10.0).abs() < 1e-9, "tightest is weekly 10");
        // Overdrawn window clamps at zero, never negative.
        let over = w.with_used(&[WindowUsed { window: "5h", used_usd: 999.0 }]);
        assert!((over.usable_budgets()[0].remaining_usd).abs() < 1e-9, "clamp zero: {:?}", over.usable_budgets());
        assert!(over.effective_monthly_usd().abs() < 1e-9);
    }

    #[test]
    fn effective_cost_two_plans_differ_for_same_model() {
        let book = book();
        let go = book.go_effective_cost("go", "deepseek-v4.1-flash").unwrap();
        let plus = book.go_effective_cost("go-plus", "deepseek-v4.1-flash").unwrap();
        assert!((go.fee_usd - 10.0).abs() < 1e-9 && (go.monthly_usd - 100.0).abs() < 1e-9 && (go.factor - 0.10).abs() < 1e-9, "go {go:?}");
        assert!((plus.fee_usd - 40.0).abs() < 1e-9 && (plus.monthly_usd - 200.0).abs() < 1e-9 && (plus.factor - 0.20).abs() < 1e-9, "plus {plus:?}");
        assert!((go.factor - plus.factor).abs() > 1e-9, "same model, two plans must differ");
        assert!(book.go_effective_cost("", "deepseek-v4.1-flash").is_none());
        assert!(book.go_effective_cost("go", "no-such-model").is_none());
    }

    #[test]
    fn od_ultra_plans_windows_and_split_verified() {
        for (id, fee, total, coding, top, seven) in [
            ("od-go-ultra-200", 500.0, 3200.0, 2500.0, 700.0, 625.0),
            ("od-go-ultra-300", 750.0, 5400.0, 4200.0, 1200.0, 1050.0),
            ("od-go-ultra-400", 1000.0, 8000.0, 6000.0, 2000.0, 1500.0),
        ] {
            let p = open_design_plan(id).unwrap_or_else(|| panic!("{id} missing"));
            assert!((p.fee - fee).abs() < 1e-9, "{id} fee {}", p.fee);
            assert!((p.credit_cap - total).abs() < 1e-9, "{id} total {}", p.credit_cap);
            assert!((p.coding_cap - coding).abs() < 1e-9, "{id} coding {}", p.coding_cap);
            assert!((p.top_cap - top).abs() < 1e-9, "{id} top {}", p.top_cap);
            assert!((p.seven_day_cap - seven).abs() < 1e-9, "{id} 7day {}", p.seven_day_cap);
            assert!(p.five_hour_cap.is_none(), "{id} has no 5h cap");
            assert_eq!(open_design_plan_price(id), Some(fee));
            assert_eq!(open_design_plan_credit(id), Some(total));
            assert!(is_open_design_plan(id));
        }
        // Include the three Ultra plans in the public price table.
        assert_eq!(OPEN_DESIGN_PLAN_PRICES.len(), 7);
        assert_eq!(OPEN_DESIGN_PLANS.len(), 7);
        // Existing plans gain their split/window fields too.
        let go = open_design_plan("od-go").unwrap();
        assert!((go.coding_cap - 220.0).abs() < 1e-9 && (go.top_cap).abs() < 1e-9 && (go.seven_day_cap - 55.0).abs() < 1e-9);
        assert_eq!(go.five_hour_cap, Some(18.0));
        let plus = open_design_plan("od-go-plus").unwrap();
        assert!((plus.coding_cap - 290.0).abs() < 1e-9 && (plus.top_cap - 20.0).abs() < 1e-9 && (plus.seven_day_cap - 74.0).abs() < 1e-9 && plus.five_hour_cap.is_none());
        assert_eq!(plan_charge("open-design", "od-go-ultra-300"), Some((750.0, Some(5400.0))));
    }

    #[test]
    fn od_per_model_table_maps_provider_ids_and_never_guesses() {
        // Published Coding-Plan rows (pricing page, fetched 2026-12-27):
        // (provider-listed id forms covering both id and display-name spellings)
        let cases: &[(&str, f64, f64, f64)] = &[
            ("deepseek-v4-pro", 60.0, 300.0, 1.0),
            ("DeepSeek V4 Pro", 60.0, 300.0, 1.0),
            ("kimi-k2.7-code", 60.0, 300.0, 1.0),
            ("hy4-preview", 60.0, 300.0, 1.0),
            ("claude-haiku-5-5", 15.0, 75.0, 4.0),
            ("Claude Haiku 5.5", 15.0, 75.0, 4.0),
            ("mimo-v2.6-pro", 15.0, 75.0, 4.0),
            ("gpt-6-luna", 15.0, 75.0, 4.0),
            ("GPT-6 Luna", 15.0, 75.0, 4.0),
            ("minimax-m4", 60.0, 300.0, 1.0),
            ("minimax-m3.1-flash", 60.0, 300.0, 1.0),
            ("glm-5.3-flash", 60.0, 300.0, 1.0),
            ("deepseek-v4-flash-vision-exp", 60.0, 300.0, 1.0),
            ("mimo-v2.6-flash", 15.0, 75.0, 4.0),
            ("deepseek-v4-flash", 60.0, 300.0, 1.0),
            ("hunyuan-4-flash", 60.0, 300.0, 1.0),
            ("hunyuan-hy4.1-flash", 60.0, 300.0, 1.0),
            ("kimi-k3.2-flash", 100.0, 500.0, 0.6),
            ("kimi-k3.2-flash-eco", 140.0, 1410.0, 0.42),
            ("deepseek-v4.1-flash-1214", 140.0, 710.0, 0.42),
            ("deepseek-v4.1-flash-eco", 220.0, 1110.0, 0.27),
            ("DeepSeek V4.1 Flash Eco", 220.0, 1110.0, 0.27),
        ];
        for &(model, go_usd, max_usd, mult) in cases {
            let a = od_model_allowance("od-go", model).unwrap_or_else(|| panic!("od-go {model} unmapped"));
            assert_eq!(a.source, OdAllowanceSource::PerModel, "{model} must be per-model");
            assert!((a.monthly_usd - go_usd).abs() < 1e-9, "od-go {model}: {} want {go_usd}", a.monthly_usd);
            assert!((a.multiplier - mult).abs() < 1e-9, "{model} mult {} want {mult}", a.multiplier);
            let b = od_model_allowance("od-go-max", model).unwrap();
            assert!((b.monthly_usd - max_usd).abs() < 1e-9, "od-go-max {model}: {} want {max_usd}", b.monthly_usd);
        }
        // Ultra-200 published only for the first six rows; Ultra-300/400 per-model
        // values were not published (plan-allowances.md) so they stay plan totals.
        let u = od_model_allowance("od-go-ultra-200", "claude-haiku-5-5").unwrap();
        assert_eq!(u.source, OdAllowanceSource::PerModel);
        assert!((u.monthly_usd - 400.0).abs() < 1e-9);
        let u3 = od_model_allowance("od-go-ultra-300", "claude-haiku-5-5").unwrap();
        assert_eq!(u3.source, OdAllowanceSource::PlanTotal, "ultra-300 per-model unpublished");
        assert!((u3.monthly_usd - 5400.0).abs() < 1e-9);
        // Unmapped model on a known plan: plan total, marked, never a guessed row.
        let un = od_model_allowance("od-go", "some-brand-new-model").unwrap();
        assert_eq!(un.source, OdAllowanceSource::PlanTotal);
        assert!((un.monthly_usd - 220.0).abs() < 1e-9);
        assert!((un.multiplier - 1.0).abs() < 1e-9);
        // Unknown plan: unknown stays unknown.
        assert!(od_model_allowance("od-nope", "deepseek-v4-pro").is_none());
        assert!(od_model_allowance("", "deepseek-v4-pro").is_none());
    }

    #[test]
    fn od_effective_cost_and_usable_budget_use_per_model_allowance() {
        // Haiku on od-go: $10 fee / $15 per-model = 0.667; DeepSeek V4 Pro
        // on od-go: $10 / $60 = 0.167. Same plan, different models differ.
        let h = od_effective_cost("od-go", "claude-haiku-5-5").unwrap();
        assert_eq!(h.source, OdAllowanceSource::PerModel);
        assert!((h.factor - 10.0 / 15.0).abs() < 1e-9, "haiku factor {}", h.factor);
        let d = od_effective_cost("od-go", "deepseek-v4-pro").unwrap();
        assert!((d.factor - 10.0 / 60.0).abs() < 1e-9, "deepseek factor {}", d.factor);
        assert!((h.factor - d.factor).abs() > 1e-9);
        // Two plans give different figures for the same model.
        let hmax = od_effective_cost("od-go-max", "claude-haiku-5-5").unwrap();
        assert!((hmax.factor - 200.0 / 75.0).abs() < 1e-9, "haiku max factor {}", hmax.factor);
        // Usable budget: monthly per-model cap, scaled by the 7-day cap share
        // when the plan publishes one (55/220 on od-go).
        let b = od_usable_budgets("od-go", "deepseek-v4-pro", &[]).unwrap();
        assert!(b.iter().any(|x| x.window == "monthly" && (x.remaining_usd - 60.0).abs() < 1e-9), "{b:?}");
        assert!(b.iter().any(|x| x.window == "7day" && (x.remaining_usd - 15.0).abs() < 1e-9), "7day 55/220*60=15: {b:?}");
        assert!(b.iter().any(|x| x.window == "5h" && (x.remaining_usd - 4.909090909).abs() < 1e-6), "5h 18/220*60: {b:?}");
        // Spend reduces the budget dollar for dollar.
        let used = od_usable_budgets("od-go", "deepseek-v4-pro", &[WindowUsed { window: "monthly", used_usd: 25.0 }]).unwrap();
        assert!(used.iter().any(|x| x.window == "monthly" && (x.remaining_usd - 35.0).abs() < 1e-9), "{used:?}");
        assert!(od_effective_cost("", "deepseek-v4-pro").is_none());
    }

    #[test]
    fn price_map_mixed_case_keys_match_lowercased_lookup() {
        let mut b = PriceBook::new();
        b.load_per_token_map(r#"{"OpenAI/GPT-5-Test": {"input_cost_per_token": 0.000003, "output_cost_per_token": 0.000012}, "GPT-5-TEST": {"input_cost_per_token": 0.000001, "output_cost_per_token": 0.000002}}"#).unwrap();
        let c = b.usd_cost_opt(1_000_000, 0, 0, "openai", "gpt-5-test").unwrap();
        assert!((c - 3.0).abs() < 1e-9, "mixed-case conn/model key must match, got {c}");
        let bare = b.usd_cost_opt(1_000_000, 0, 0, "custom", "gpt-5-test").unwrap();
        assert!((bare - 1.0).abs() < 1e-9, "mixed-case bare key must match, got {bare}");
    }

    #[test]
    fn catalog_seed_does_not_clobber_payload_or_override_rates() {
        let mut book = PriceBook::new();
        assert!(book.seed_catalog_rates("conn", "model", Some(1.0), Some(2.0), None, None, None, false));
        let rates = book.lookup("conn", "model").unwrap();
        assert!((rates.input_per_m - 1.0).abs() < 1e-9 && (rates.output_per_m - 2.0).abs() < 1e-9);

        // Payload-authoritative rates win over the catalog seed...
        book.load_from_models_payload(
            "conn",
            &serde_json::json!({"data": [{"id": "model", "input_cost_per_token": 2e-6, "output_cost_per_token": 4e-6}]}),
        );
        let rates = book.lookup("conn", "model").unwrap();
        assert!((rates.input_per_m - 2.0).abs() < 1e-9 && (rates.output_per_m - 4.0).abs() < 1e-9);
        // ...and a later catalog seed must not overwrite them.
        assert!(!book.seed_catalog_rates("conn", "model", Some(10.0), Some(20.0), None, None, None, false));
        let rates = book.lookup("conn", "model").unwrap();
        assert!((rates.input_per_m - 2.0).abs() < 1e-9 && (rates.output_per_m - 4.0).abs() < 1e-9);

        // Config overrides are equally authoritative vs. catalog seeding.
        book.apply_price_overrides(&serde_json::json!({"conn/model": {"inputPerM": 3.0, "outputPerM": 6.0}}));
        assert!(!book.seed_catalog_rates("conn", "model", Some(10.0), Some(20.0), None, None, None, false));
        let rates = book.lookup("conn", "model").unwrap();
        assert!((rates.input_per_m - 3.0).abs() < 1e-9 && (rates.output_per_m - 6.0).abs() < 1e-9);
    }
}

#[cfg(test)]
mod lane_cat_pricing_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn openrouter_pricing_strings_seed_price_book() {
        let fixture = json!({"data": [
            {"id":"anthropic/claude-opus-4.5",
             "pricing":{"prompt":"0.000005","completion":"0.000025",
                        "input_cache_read":"0.0000005","input_cache_write":"0.00000625"}},
            {"id":"some/free-model:free","pricing":{"prompt":"0","completion":"0"}},
            {"id":"openrouter/auto","pricing":{"prompt":"-1","completion":"-1"}},
            {"id":"google/lyria-4","pricing":{"prompt":"0","completion":"0","request":"0.1"}},
            {"id":"elevenlabs/eleven-v4",
             "architecture":{"output_modalities":["speech"]},
             "pricing":{"prompt":"0.00004","completion":"0"}},
            {"id":"img/model","pricing":{"prompt":"0","completion":"0","image_output":"0.02"}},
            {"id":"openai/gpt-6.2-cyber",
             "pricing":{"prompt":"0.00004","completion":"0.0002",
                        "overrides":[{"min_prompt_tokens":272000,"prompt":"0.00008","completion":"0.0003"}]}}
        ]});
        let mut book = PriceBook::new();
        book.load_from_models_payload("openrouter", &fixture);
        let c = book.usd_cost_w(1_000_000, 0, 0, 0, "openrouter", "anthropic/claude-opus-4.5");
        assert_eq!(c, Some(5.0), "prompt per-1M from string pricing");
        assert_eq!(core_cost_per_1k(5.0), 0.005);
        assert_eq!(
            book.usd_cost_w(0, 1_000_000, 0, 0, "openrouter", "anthropic/claude-opus-4.5"),
            Some(0.5),
            "cache read rate seeded"
        );
        assert_eq!(
            book.usd_cost_w(0, 0, 0, 1_000_000, "openrouter", "anthropic/claude-opus-4.5"),
            Some(25.0),
            "completion rate seeded"
        );
        assert_eq!(
            book.usd_cost_w(1_000_000, 0, 0, 0, "openrouter", "some/free-model:free"),
            Some(0.0),
            "free model seeds a 0.0 entry"
        );
        assert_eq!(
            book.usd_cost_w(1_000_000, 0, 0, 0, "openrouter", "openrouter/auto"),
            None,
            "dynamic -1 sentinel is unpriced"
        );
        assert_eq!(
            book.usd_cost_w(1_000_000, 0, 0, 0, "openrouter", "google/lyria-4"),
            None,
            "request-only model is unpriced"
        );
        assert_eq!(
            book.usd_cost_w(1_000_000, 0, 0, 0, "openrouter", "elevenlabs/eleven-v4"),
            None,
            "speech model token rate is metadata, not token cost"
        );
        assert_eq!(
            book.usd_cost_w(1_000_000, 0, 0, 0, "openrouter", "img/model"),
            None,
            "image-priced model is unpriced"
        );
        // Override applies at >= min_prompt_tokens; base below it.
        assert_eq!(
            book.usd_cost_w(100_000, 0, 0, 0, "openrouter", "openai/gpt-6.2-cyber"),
            Some(4.0),
            "base rate below override threshold"
        );
        assert_eq!(
            book.usd_cost_w(300_000, 0, 0, 0, "openrouter", "openai/gpt-6.2-cyber"),
            Some(24.0),
            "override rate at 300k prompt tokens"
        );
    }
}
