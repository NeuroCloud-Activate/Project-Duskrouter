//! Within-tier ranking rule (cost-per-task design §2 + expiry map §3,
//! with the user's overrides):
//!
//! - Cost classes are strict: free first, subscription second, PAYG last.
//!   PAYG never gets a share while a free or subscription candidate is
//!   eligible; ECPC shares apply only among same-class candidates (balanced
//!   profile). The failover account profile keeps plain ladder order.
//! - Cold start: every candidate the user put in a tier is trusted good
//!   enough until evidence says otherwise, so cold candidates compete on
//!   predicted cost straight away. Demotion lives in [`is_demoted`] alone
//!   so it can be flipped to "keep user ladder order until proven" there.
//! - Unknown price is never treated as free: it ranks after priced
//!   candidates WITHIN its class only (class-major), in ladder order.
//!   NaN/negative/infinite cost is unknown price, never free $0.
//!   Shares are finite and sum to 1 whenever any candidate is
//!   eligible; if the top eligible class has only unknown-price rows
//!   they split equally inside that class (lower classes get 0).
//!   15% hysteresis holds both order and shares and says so.
//! - Only Claude and OpenCode Go subscriptions exist, so only they carry
//!   estimate meters; other providers are meterless (s = 1.0).
//! - Expiry/scarcity multiplier `s_i`: weekly AND monthly both enter —
//!   the tightest (binding) window prices up, the longest window decides
//!   what strands (expires unused). Claude has no monthly window, so its
//!   weekly window is its longest. Stale/missing meter => s = 1.0 and
//!   never banned. Fresh zero-tightest => banned.
//!   15% hysteresis keeps the incumbent on top. This function only ever
//!   sees one tier, so it can never cross tiers.
//!
//! Pure: plain input structs in, ranked rows out. No I/O, no clock reads
//! (`now_ms` is supplied by the caller), no server dependencies.

/// Shrinkage weight K for [`clean_shrunk`] (code const, not a setting).
pub const SHRINK_K: f64 = 20.0;
/// Cold-start gate: below this effective n a candidate is trusted.
pub const DEMOTE_MIN_EFF_N: f64 = 10.0;
/// Shrunk clean rate below this (at eff_n >= 10) demotes.
pub const DEMOTE_MIN_CLEAN: f64 = 0.70;
/// Shrunk clean rate more than this below the best (at eff_n >= 10) demotes.
pub const DEMOTE_MARGIN: f64 = 0.10;
/// Hysteresis deadband: a challenger must be < 0.85x the incumbent's ECPC.
pub const HYSTERESIS_FACTOR: f64 = 0.85;
/// Share-weight ratio cap within a class (4:1, no starvation).
pub const MAX_SHARE_RATIO: f64 = 4.0;

/// Strict cost class of a candidate. Order is the rank order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RankClass {
    Free = 0,
    Subscription = 1,
    Payg = 2,
}

/// Which account profile the caller is balancing. `FailoverAccount`
/// keeps today's first-eligible ladder behaviour untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalanceProfile {
    Balanced,
    FailoverAccount,
}

/// One reported allowance window (weekly AND monthly matter; a provider
/// that has no monthly window simply does not report one).
#[derive(Debug, Clone)]
pub struct MeterWindow {
    /// Meter name: "5h" / "rolling", "weekly*" (incl. weekly-sonnet/opus),
    /// "monthly".
    pub name: String,
    /// Remaining fraction of this window's cap, 0..=1.
    pub remaining: f64,
    /// Reset instant, epoch ms.
    pub resets_at_ms: i64,
    /// Window period in ms (7d weekly, ~30d monthly); <=0 = unknown.
    pub period_ms: i64,
    /// Cap of this window as a fraction of the longest window's cap
    /// (Go: weekly 0.50, 5h 0.20). None = unknown: the capacity term
    /// is skipped, never invented.
    pub cap_fraction: Option<f64>,
}

/// Plain per-candidate input for [`rank_within_tier`]. The server layer
/// builds these from its rollups/prices/meters; this crate stays pure.
#[derive(Debug, Clone)]
pub struct RankCandidate {
    /// Canonical ref string, e.g. "opencode-go/muse-ember-1.1".
    pub ref_str: String,
    /// Position in the user's ladder for this tier (0 = first).
    pub ladder_pos: usize,
    pub class: RankClass,
    /// Predicted marginal cost per clean task BEFORE the expiry/scarcity
    /// multiplier `s`: token rates x factor x attempts-per-clean,
    /// already blended with observed cost by the caller. `None` =
    /// unknown price (never treated as free/$0). NaN/negative/infinite
    /// values are sanitized to unknown price here, never free.
    pub base_cost_per_clean: Option<f64>,
    /// Decay-weighted effective task count (evidence weight).
    pub eff_n: f64,
    /// Decay-weighted effective clean count (<= eff_n).
    pub eff_clean: f64,
    /// Share of episodes with unknown clean outcome, 0..=1.
    /// Carried for display only; NOT gated (override 2 replaced the
    /// design's unknown>0.50 rule). Never demotes by itself.
    pub unknown_share: f64,
    /// False = stale/missing meter: s = 1.0, never banned, no expiry move.
    pub meter_fresh: bool,
    /// Tightest (binding) remaining fraction over ALL windows, if the
    /// meter reports one. Fresh 0 => banned.
    pub tightest_remaining: Option<f64>,
    /// Reported windows (weekly and monthly where they exist).
    pub windows: Vec<MeterWindow>,
    /// True when this plan's usage accumulates against a monthly
    /// limit (OpenCode Go, OpenDesign: the 5-hour/7-day windows sit
    /// inside the monthly pool). Such plans get NO use-it-first
    /// boost for an expiring short window — only near the monthly
    /// period end, when unused monthly allowance would be lost.
    /// Plans with no accumulated monthly limit keep the boost
    /// (see `MONTH_END_WINDOW_MS`). Default (legacy) false.
    pub accumulates_monthly: bool,
}

/// Tier-level context for [`rank_within_tier`].
#[derive(Debug, Clone)]
pub struct RankContext {
    /// Tier incumbent clean rate: the shrinkage prior for cold candidates.
    pub tier_prior_clean: f64,
    /// Ladder position of the warm incumbent (hysteresis), if any.
    pub incumbent_pos: Option<usize>,
    pub now_ms: i64,
    pub profile: BalanceProfile,
}

/// One ranked output row. Plain data; the server stamps `ecpc`,
/// `gate_pass`, `reason` and `s` onto the decision/why fields.
#[derive(Debug, Clone)]
pub struct RankedCandidate {
    pub ref_str: String,
    pub ladder_pos: usize,
    pub class: RankClass,
    /// Final expected cost per clean task: base x s. `None` = unknown
    /// price (never $0).
    pub ecpc: Option<f64>,
    /// Expiry/scarcity multiplier actually applied (1.0 = neutral;
    /// also every non-subscription candidate).
    pub s: f64,
    /// Fraction of stranded longest-window allowance, 0..=1 (0 for
    /// free/PAYG/stale/missing meters).
    pub at_risk: f64,
    /// Passed the clean gate (or is a trusted cold candidate).
    /// False = demoted or banned below.
    pub gate_pass: bool,
    pub demoted: bool,
    pub banned: bool,
    /// Deficit-RR share within the winning class; 0 outside the top
    /// eligible class and for unknown-price/demoted/banned rows.
    pub share: f64,
    /// One-line human reason for the Why/activity column.
    pub reason: String,
}

/// Shrunk clean rate `(eff_clean + K*prior) / (eff_n + K)`, K = 20.
/// Inputs are clamped to sane ranges; non-finite counts read as 0.
/// Sanitized priced base cost: finite and `>= 0` is priced; NaN,
/// infinite or negative is unknown price (never free $0).
fn priced_base(b: Option<f64>) -> Option<f64> {
    b.filter(|v| v.is_finite() && *v >= 0.0)
}

/// Fresh meter with zero tightest remaining (explicit field or any
/// reported window at 0) is banned. Stale meters never banned.
fn candidate_banned(c: &RankCandidate) -> bool {
    if !c.meter_fresh {
        return false;
    }
    if c.tightest_remaining.is_some_and(|t| t <= 0.0) {
        return true;
    }
    c.windows
        .iter()
        .any(|w| w.remaining.is_finite() && w.remaining.clamp(0.0, 1.0) <= 0.0)
}

pub fn clean_shrunk(eff_clean: f64, eff_n: f64, prior: f64) -> f64 {
    let n = if eff_n.is_finite() { eff_n.max(0.0) } else { 0.0 };
    // clean clamped to <= n: eff_clean > eff_n is caller error and
    // would inflate shrunk rates past 1.0, corrupting the demotion bar.
    let clean = if eff_clean.is_finite() { eff_clean.clamp(0.0, n) } else { 0.0 };
    let p = if prior.is_finite() { prior.clamp(0.0, 1.0) } else { 0.0 };
    (clean + SHRINK_K * p) / (n + SHRINK_K)
}

/// The ONE demotion decision (override 2): a candidate is demoted only
/// when it has real evidence (eff_n >= 10) AND its shrunk clean rate is
/// below 0.70 or more than 10 points below the best shrunk rate in the
/// tier. Flip this function to "keep user ladder order until proven"
/// (e.g. raise the eff_n bar) without touching anything else.
pub fn is_demoted(clean_shrunk_rate: f64, eff_n: f64, best_clean_shrunk: f64) -> bool {
    if !eff_n.is_finite() || eff_n < DEMOTE_MIN_EFF_N {
        return false;
    }
    let rate = if clean_shrunk_rate.is_finite() { clean_shrunk_rate } else { 0.0 };
    let best = if best_clean_shrunk.is_finite() { best_clean_shrunk } else { rate };
    rate < DEMOTE_MIN_CLEAN || rate < best - DEMOTE_MARGIN
}

fn window_kind(name: &str) -> u8 {
    // 0 = 5h/rolling (burst sub-window), 1 = weekly*, 2 = monthly.
    let n = name.to_ascii_lowercase();
    if n == "monthly" {
        2
    } else if n == "5h" || n == "rolling" {
        0
    } else if n.starts_with("weekly") {
        1
    } else {
        1
    }
}

fn default_period_ms(kind: u8) -> i64 {
    match kind {
        0 => 5 * 3_600_000,
        2 => 30 * 86_400_000,
        _ => 7 * 86_400_000,
    }
}

/// Fraction `A` in 0..=1 of the LONGEST window's remaining allowance
/// that strands (expires unused): the worse of the capacity term
/// (shorter windows' caps cannot absorb it before the longest reset)
/// and the even-pace term (it cannot be spent by even pacing before
/// the longest reset). Subscription meters only; caller gates that.
/// Fresh meters only — stale/missing returns 0.
pub fn at_risk(windows: &[MeterWindow], now_ms: i64) -> f64 {
    let longest = windows
        .iter()
        .filter(|w| w.remaining.is_finite())
        .max_by_key(|w| {
            (
                window_kind(&w.name),
                if w.period_ms > 0 { w.period_ms } else { default_period_ms(window_kind(&w.name)) },
                // Tie-break: plain "weekly"/"monthly" name wins over
                // variants like weekly-sonnet (deterministic, not
                // vector-order dependent).
                w.name.to_ascii_lowercase() == "weekly"
                    || w.name.to_ascii_lowercase() == "monthly",
            )
        });
    let Some(longest) = longest else { return 0.0 };
    let r_long = longest.remaining.clamp(0.0, 1.0);
    if r_long <= 0.0 {
        return 0.0;
    }
    // Capacity term: C = min over shorter windows of consumable-before-
    // longest-reset, capped at R_longest. Unknown cap fractions skip
    // the term entirely (never invent a ratio).
    let mut a_cap = 0.0f64;
    for w in windows {
        if std::ptr::eq(w, longest) || window_kind(&w.name) == 0 || window_kind(&w.name) == 2 {
            continue;
        }
        let (Some(f), period_i) = (w.cap_fraction, w.period_ms) else { continue };
        if !f.is_finite() || !(f > 0.0) || f > 1.0 || period_i <= 0 {
            continue;
        }
        let mut resets_before: i64 = 0;
        let mut t = w.resets_at_ms;
        loop {
            t += period_i;
            if t < longest.resets_at_ms { resets_before += 1; } else { break; }
            if resets_before > 10_000 { break; }
        }
        let consumable = (w.remaining.clamp(0.0, 1.0) * f + f * resets_before as f64).min(r_long);
        a_cap = a_cap.max(((r_long - consumable) / r_long).clamp(0.0, 1.0));
    }
    // Even-pace term on the longest window: spendable by reset at an
    // even pace is T/P of a full window.
    let period = if longest.period_ms > 0 {
        longest.period_ms
    } else {
        default_period_ms(window_kind(&longest.name))
    };
    // Expired reset: nothing strands in the past; no expiry urgency.
    if longest.resets_at_ms <= now_ms {
        return 0.0;
    }
    let t_left = (longest.resets_at_ms - now_ms).max(0) as f64;
    let pace = (t_left / period as f64).min(r_long);
    let a_pace = ((r_long - pace) / r_long).clamp(0.0, 1.0);
    a_cap.max(a_pace)
}

/// "Near the end" of the monthly period for accumulating plans:
/// the final 2 days. Inside this window, unused monthly allowance
/// about to be lost still earns the use-it-first boost; outside
/// it, accumulating plans get none for short windows. Single
/// named constant — change the threshold here only.
pub const MONTH_END_WINDOW_MS: i64 = 2 * 86_400_000;

/// Stranded fraction for a plan with NO accumulated monthly limit:
/// its longest window expiring unused earns the use-it-first boost
/// (today's `at_risk` semantics).
pub fn at_risk_free_window(windows: &[MeterWindow], now_ms: i64) -> f64 {
    at_risk(windows, now_ms)
}

/// Stranded fraction for a plan WITH an accumulated monthly limit
/// (Go/OpenDesign): the 5-hour/7-day windows sit inside the
/// monthly pool, so an expiring short window strands nothing —
/// spend just draws the same pool later. Only near the monthly
/// period end (`MONTH_END_WINDOW_MS`) does unused monthly
/// allowance strand; then the plain `at_risk` figure applies.
pub fn at_risk_accumulating(windows: &[MeterWindow], now_ms: i64) -> f64 {
    let monthly_near_end = windows.iter().any(|w| {
        window_kind(&w.name) == 2
            && w.remaining.is_finite()
            && w.remaining.clamp(0.0, 1.0) > 0.0
            && w.resets_at_ms > now_ms
            && w.resets_at_ms - now_ms <= MONTH_END_WINDOW_MS
    });
    if monthly_near_end {
        at_risk(windows, now_ms)
    } else {
        0.0
    }
}

/// Effective stranded fraction for one candidate: accumulating
/// plans follow `at_risk_accumulating`, others `at_risk_free_window`.
pub fn candidate_at_risk(c: &RankCandidate, now_ms: i64) -> f64 {
    if c.accumulates_monthly {
        at_risk_accumulating(&c.windows, now_ms)
    } else {
        at_risk_free_window(&c.windows, now_ms)
    }
}

// Prompt-cache TTL stickiness is not a ranking concern: the
// decide/machine path owns the last-use clock (ttlTable) and
// releases the pin there. Ranking ranks cost/gate only.

/// Scarcity/expiry multiplier `s_i` = clamp(s_exp * s_scarce, 0.1, 2.0):
/// `s_exp = 1 - 0.9*A` (allowance dying unused is nearly free to use now),
/// `s_scarce = 1 + 2*max(0, 0.25 - R_tightest)` (the binding short window
/// prices up; weekly AND monthly both feed R_tightest). Free/PAYG,
/// meterless providers and stale meters are neutral 1.0.
pub fn scarcity_multiplier(
    class: RankClass,
    meter_fresh: bool,
    tightest_remaining: Option<f64>,
    a_risk: f64,
) -> f64 {
    if class != RankClass::Subscription || !meter_fresh {
        return 1.0;
    }
    let a = if a_risk.is_finite() { a_risk.clamp(0.0, 1.0) } else { 0.0 };
    let s_exp = 1.0 - 0.9 * a;
    let s_scarce = match tightest_remaining {
        Some(r) if r.is_finite() => 1.0 + 2.0 * (0.25 - r.clamp(0.0, 1.0)).max(0.0),
        _ => 1.0,
    };
    (s_exp * s_scarce).clamp(0.1, 2.0)
}

struct Scored {
    cand: RankCandidate,
    ecpc: Option<f64>,
    s: f64,
    a: f64,
    banned: bool,
    demoted: bool,
    /// Passed the gate and carries a price (free $0 counts): the only
    /// rows that can win shares.
    priced_pass: bool,
    /// Passed the gate but price unknown: fallback only, after priced.
    passing_unknown: bool,
}

/// Rank one tier's eligible candidates. Never crosses tiers (the caller
/// passes exactly one tier's ladder). Prompt-cache stickiness is the
/// decide/machine path's job, not ranking's.
///
/// Caller contract (server supplies, this fn sanitizes defensively):
/// - `base_cost_per_clean`: finite base cost per clean task already
///   blended obs/pred by the caller, or `None` for unknown price.
///   NaN/negative/infinite is treated as unknown price, never free.
/// - Cap fractions in `(0, 1]` or `None` (pace-only); fractions
///   outside that range are ignored by `at_risk`.
/// - Meter freshness: `meter_fresh=false` for stale/missing meters
///   (neutral `s=1`, never banned). Expired resets give no urgency.
/// - One row per account: two accounts on one model need distinct
///   rows AND distinct meters; the same account passed twice
///   double-counts its expiring allowance.
///
/// Ordering: eligible rows class-major
/// (free > subscription > PAYG): within a class priced passing rows
/// by ECPC (15% hysteresis holds order AND shares for the incumbent,
/// capped-4:1 inverse-ECPC shares), then unknown-price rows in
/// ladder order; then demoted rows; banned rows. If nobody passes,
/// fall back to class order then ladder order (today's behaviour).
/// Returns rows in rank order, best first. Shares are finite and
/// sum to 1 whenever any candidate is eligible.
pub fn rank_within_tier(candidates: &[RankCandidate], ctx: &RankContext) -> Vec<RankedCandidate> {
    // Failover account profile: unchanged ladder ORDER, but stamped
    // fields still report real ban/demote/ecpc for display (never lie
    // healthy). Shares stay 0 (failover picks first eligible).
    if ctx.profile == BalanceProfile::FailoverAccount {
        let best = candidates
            .iter()
            .filter(|c| {
                c.eff_n.is_finite()
                    && c.eff_n >= DEMOTE_MIN_EFF_N
                    && !candidate_banned(c)
            })
            .map(|c| clean_shrunk(c.eff_clean, c.eff_n, ctx.tier_prior_clean))
            .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |m: f64| m.max(v))));
        let best_bar = best.unwrap_or(0.0);
        let mut rows: Vec<&RankCandidate> = candidates.iter().collect();
        rows.sort_by_key(|c| c.ladder_pos);
        return rows
            .into_iter()
            .map(|c| {
                let tightest = c.tightest_remaining.or_else(|| {
                    c.windows
                        .iter()
                        .filter(|w| w.remaining.is_finite())
                        .map(|w| w.remaining.clamp(0.0, 1.0))
                        .fold(None::<f64>, |acc, r| Some(acc.map_or(r, |m: f64| m.min(r))))
                });
                let banned = c.meter_fresh && tightest.is_some_and(|t| t <= 0.0);
                let a = if c.meter_fresh && c.class == RankClass::Subscription {
                    candidate_at_risk(c, ctx.now_ms)
                } else {
                    0.0
                };
                let s = scarcity_multiplier(c.class, c.meter_fresh, tightest, a);
                let ecpc = priced_base(c.base_cost_per_clean).map(|b| (b * s).min(b * 2.0));
                let shrunk = clean_shrunk(c.eff_clean, c.eff_n, ctx.tier_prior_clean);
                let demoted = !banned && is_demoted(shrunk, c.eff_n, best_bar);
                let gate_pass = !banned && !demoted;
                let reason = if banned {
                    "banned: fresh meter zero remaining; failover profile: ladder order unchanged".to_string()
                } else if demoted {
                    "demoted: below clean gate (eff_n>=10); failover profile: ladder order unchanged".to_string()
                } else {
                    "failover profile: ladder order unchanged".to_string()
                };
                RankedCandidate {
                    ref_str: c.ref_str.clone(),
                    ladder_pos: c.ladder_pos,
                    class: c.class,
                    ecpc,
                    s,
                    at_risk: a,
                    gate_pass,
                    demoted,
                    banned,
                    share: 0.0,
                    reason,
                }
            })
            .collect();
    }

    // Demotion bar: best shrunk rate among rows that could actually
    // pass (eff_n >= 10 and not banned). A banned historical star must
    // not demote good-enough live candidates.
    let best_shrunk = candidates
        .iter()
        .filter(|c| {
            c.eff_n.is_finite()
                && c.eff_n >= DEMOTE_MIN_EFF_N
                && !candidate_banned(c)
        })
        .map(|c| clean_shrunk(c.eff_clean, c.eff_n, ctx.tier_prior_clean))
        .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |m: f64| m.max(v))));
    let best_shrunk = best_shrunk.unwrap_or(0.0);

    let scored: Vec<Scored> = candidates
        .iter()
        .map(|c| {
            let tightest = c.tightest_remaining.or_else(|| {
                c.windows
                    .iter()
                    .filter(|w| w.remaining.is_finite())
                    .map(|w| w.remaining.clamp(0.0, 1.0))
                    .fold(None::<f64>, |acc, r| Some(acc.map_or(r, |m: f64| m.min(r))))
            });
            let banned = c.meter_fresh && tightest.is_some_and(|t| t <= 0.0);
            let a = if c.meter_fresh && c.class == RankClass::Subscription {
                candidate_at_risk(c, ctx.now_ms)
            } else {
                0.0
            };
            let s = scarcity_multiplier(c.class, c.meter_fresh, tightest, a);
            let base = priced_base(c.base_cost_per_clean);
            let ecpc = base.map(|b| (b * s).min(b * 2.0));
            let shrunk = clean_shrunk(c.eff_clean, c.eff_n, ctx.tier_prior_clean);
            let demoted = !banned && is_demoted(shrunk, c.eff_n, best_shrunk);
            let priced_pass = !banned && !demoted && base.is_some();
            let passing_unknown = !banned && !demoted && base.is_none();
            Scored { cand: c.clone(), ecpc, s, a, banned, demoted, priced_pass, passing_unknown }
        })
        .collect();

    let pin_idx: Option<usize> = None; // ranking holds no pin; decide owns TTL stickiness

    // Top eligible class: the strictest class (free > subscription >
    // PAYG) with ANY passing row, priced or unknown-price. Unknown
    // ranks after priced only WITHIN its class, so an unknown-price
    // subscription still suppresses PAYG entirely.
    let top_class = scored
        .iter()
        .filter(|s| s.priced_pass || s.passing_unknown)
        .map(|s| s.cand.class)
        .min();

    // --- ordering ---
    let mut ordered: Vec<usize> = Vec::with_capacity(scored.len());
    let mut placed = vec![false; scored.len()];
    let place = |i: usize, ordered: &mut Vec<usize>, placed: &mut Vec<bool>| {
        if !placed[i] {
            placed[i] = true;
            ordered.push(i);
        }
    };

    if let Some(pi) = pin_idx {
        place(pi, &mut ordered, &mut placed);
    }

    // Priced passing rows: top class first. Within a class: ECPC, then
    // ladder. Hysteresis: an incumbent inside the 15% deadband keeps
    // the top of its class.
    let mut passing: Vec<usize> = (0..scored.len())
        .filter(|&i| scored[i].priced_pass && Some(i) != pin_idx)
        .collect();
    passing.sort_by(|&x, &y| {
        scored[x]
            .cand
            .class
            .cmp(&scored[y].cand.class)
            .then_with(|| {
                scored[x]
                    .ecpc
                    .partial_cmp(&scored[y].ecpc)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| scored[x].cand.ladder_pos.cmp(&scored[y].cand.ladder_pos))
    });
    let mut hysteresis_held: Option<usize> = None;
    if let Some(inc_pos) = ctx.incumbent_pos {
        if let Some(inc) = passing.iter().copied().find(|&i| scored[i].cand.ladder_pos == inc_pos) {
            let first_same_class = passing
                .iter()
                .copied()
                .find(|&i| scored[i].cand.class == scored[inc].cand.class);
            if let Some(chal) = first_same_class {
                if chal != inc {
                    let (e_inc, e_chal) = (scored[inc].ecpc, scored[chal].ecpc);
                    let survives = match (e_inc, e_chal) {
                        (Some(a), Some(b)) => !(b < HYSTERESIS_FACTOR * a),
                        _ => false,
                    };
                    if survives {
                        hysteresis_held = Some(inc);
                        passing.retain(|&i| i != inc);
                        let at = passing.iter().position(|&i| i == chal).unwrap_or(0);
                        passing.insert(at, inc);
                    }
                }
            }
        }
    }
    let any_priced_pass = !passing.is_empty();
    // Class-major eligible ordering: priced rows of a class first
    // (ECPC order), then unknown-price rows of THAT class, before any
    // lower class. Interleave unknown rows by class so an
    // unknown-price subscription beats priced PAYG.
    let mut unknown_sorted: Vec<usize> = (0..scored.len())
        .filter(|&i| scored[i].passing_unknown && Some(i) != pin_idx)
        .collect();
    unknown_sorted.sort_by_key(|&i| (scored[i].cand.class, scored[i].cand.ladder_pos));
    // Rebuild eligible rows class-major (simple, always correct).
    let mut eligible_ordered: Vec<usize> = Vec::new();
    for cls in [RankClass::Free, RankClass::Subscription, RankClass::Payg] {
        for &i in passing.iter().filter(|&&i| scored[i].cand.class == cls) {
            eligible_ordered.push(i);
        }
        for &i in unknown_sorted.iter().filter(|&&i| scored[i].cand.class == cls) {
            eligible_ordered.push(i);
        }
    }
    for i in eligible_ordered {
        place(i, &mut ordered, &mut placed);
    }

    if any_priced_pass {
        // Demoted then banned groups (unknown-price passing rows are
        // already placed class-major above).
        for group in 0..3 {
            let mut idx: Vec<usize> = (0..scored.len())
                .filter(|&i| !placed[i])
                .filter(|&i| match group {
                    0 => scored[i].passing_unknown,
                    1 => scored[i].demoted && !scored[i].banned,
                    _ => scored[i].banned,
                })
                .collect();
            idx.sort_by_key(|&i| (scored[i].cand.class, scored[i].cand.ladder_pos));
            for i in idx {
                place(i, &mut ordered, &mut placed);
            }
        }
    } else {
        // No priced pass: unknown-price passing rows (if any) keep
        // class+ladder order, then demoted, then banned; with nobody
        // passing at all this is pure class+ladder fallback.
        for group in 0..3 {
            let mut idx: Vec<usize> = (0..scored.len())
                .filter(|&i| !placed[i])
                .filter(|&i| match group {
                    0 => scored[i].passing_unknown,
                    1 => scored[i].demoted && !scored[i].banned,
                    _ => scored[i].banned,
                })
                .collect();
            idx.sort_by_key(|&i| (scored[i].cand.class, scored[i].cand.ladder_pos));
            for i in idx {
                place(i, &mut ordered, &mut placed);
            }
        }
    }
    for i in 0..scored.len() {
        place(i, &mut ordered, &mut placed);
    }

    // --- shares: top eligible class only; finite, sum to 1 whenever
    // any candidate is eligible ---
    // Priced top-class rows share by capped inverse-ECPC (zero ECPC
    // capped via eps, never inf/NaN weights). If the top eligible
    // class has ONLY unknown-price rows, split equally inside it.
    let top_unknown_only = top_class.is_some_and(|tc| {
        scored.iter().any(|s| s.passing_unknown && s.cand.class == tc)
            && !scored
                .iter()
                .any(|s| s.priced_pass && s.cand.class == tc)
    });
    let mut shares = vec![0.0f64; scored.len()];
    if let Some(tc) = top_class {
        let members: Vec<usize> = (0..scored.len())
            .filter(|&i| scored[i].priced_pass && scored[i].cand.class == tc && Some(i) != pin_idx)
            .collect();
        if pin_idx.is_some() {
            shares[pin_idx.unwrap()] = 1.0;
        } else if top_unknown_only {
            let unk: Vec<usize> = (0..scored.len())
                .filter(|&i| scored[i].passing_unknown && scored[i].cand.class == tc)
                .collect();
            if !unk.is_empty() {
                let w = 1.0 / unk.len() as f64;
                for &i in &unk {
                    shares[i] = w;
                }
            }
        } else if members.len() == 1 {
            shares[members[0]] = 1.0;
        } else if !members.is_empty() {
            // Free ($0 ECPC) members share equally; priced members get
            // 1/(ecpc+eps) with weights capped at a 4:1 ratio.
            let all_zero = members.iter().all(|&i| scored[i].ecpc == Some(0.0));
            let weights: Vec<f64> = if all_zero {
                members.iter().map(|_| 1.0).collect()
            } else {
                let min_pos = members
                    .iter()
                    .filter_map(|&i| scored[i].ecpc.filter(|e| *e > 0.0))
                    .fold(f64::INFINITY, f64::min);
                let eps = if min_pos.is_finite() { 0.1 * min_pos } else { 0.0 };
                let raw: Vec<f64> = members
                    .iter()
                    .map(|&i| match scored[i].ecpc {
                        // Zero ECPC as 1/(0+eps), never INFINITY:
                        // INFINITY/INFINITY = NaN poisoned shares.
                        Some(e) => 1.0 / (e + eps).max(1e-300),
                        None => 0.0,
                    })
                    .collect();
                let wmax = raw
                    .iter()
                    .copied()
                    .filter(|w| w.is_finite())
                    .fold(0.0f64, f64::max);
                let floor = if wmax > 0.0 { wmax / MAX_SHARE_RATIO } else { 0.0 };
                let mut weights: Vec<f64> = raw
                    .iter()
                    .map(|w| {
                        let v = if w.is_finite() { *w } else { wmax };
                        v.max(floor)
                    })
                    .collect();
                // Hysteresis: held incumbent carries at least the
                // challenger's weight (holds shares, not just order).
                if let Some(h) = hysteresis_held {
                    if let Some(hk) = members.iter().position(|&i| i == h) {
                        let chal_w = weights.iter().copied().fold(0.0f64, f64::max);
                        if weights[hk] < chal_w {
                            weights[hk] = chal_w;
                        }
                    }
                }
                weights
            };
            let total: f64 = weights.iter().sum();
            if total > 0.0 {
                for (k, &i) in members.iter().enumerate() {
                    shares[i] = weights[k] / total;
                }
            }
        }
    }

    // --- rows ---
    ordered
        .iter()
        .map(|&i| {
            let s = &scored[i];
            let gate_pass = !s.banned && !s.demoted;
            let reason = if s.banned {
                "banned: fresh meter zero remaining".to_string()
            } else if s.demoted {
                "demoted: below clean gate (eff_n>=10)".to_string()
            } else if s.ecpc.is_none() {
                let _ = top_class;
                "unknown price: ranks after priced candidates in class".to_string()
            } else {
                let mut parts: Vec<String> = Vec::new();
                if hysteresis_held == Some(i) {
                    parts.push("hysteresis: incumbent held".to_string());
                }
                let cold = !(s.cand.eff_n.is_finite() && s.cand.eff_n >= DEMOTE_MIN_EFF_N);
                if cold {
                    parts.push("cold-start trusted: cheapest predicted clean cost".to_string());
                } else {
                    parts.push("cheapest clean in tier".to_string());
                }
                if s.cand.class == RankClass::Free {
                    parts.push("free (strict class: free > subscription > PAYG)".to_string());
                }
                if s.a >= 0.10 {
                    parts.push(format!("expiring allowance (A={:.2})", s.a));
                }
                let s_scarce = s.s / (1.0 - 0.9 * s.a).max(1e-9);
                if s_scarce > 1.0 + 1e-9 && s.cand.class == RankClass::Subscription && s.cand.meter_fresh {
                    parts.push("scarce binding window".to_string());
                }
                parts.join("; ")
            };
            RankedCandidate {
                ref_str: s.cand.ref_str.clone(),
                ladder_pos: s.cand.ladder_pos,
                class: s.cand.class,
                ecpc: s.ecpc,
                s: s.s,
                at_risk: s.a,
                gate_pass,
                demoted: s.demoted,
                banned: s.banned,
                share: shares[i],
                reason,
            }
        })
        .collect()
}
