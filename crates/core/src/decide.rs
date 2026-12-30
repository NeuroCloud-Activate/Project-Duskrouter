use std::collections::{HashMap, HashSet};

use crate::cache::{
    canon_ref, choose_rung_share_dw_tier_order, choose_rung_share_dw_tier_ranked, free_ref_set,
    is_free_ref, is_unavailable, norm_ref_str, tier_of,
};
use crate::struggle::struggle_escalates;
use crate::{canon_variant_owned, Cause, ModelRef, Pin};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Mechanical {
    pub repeat_count: u32,
    pub fail_count: u32,
    pub edit_fail_loop: bool,
    /// Graded repeats: same tool + same coarse error kind, args may
    /// vary. Absent in legacy JSON => 0 (serde default).
    #[serde(default)]
    pub graded_repeat_count: u32,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TierProbs {
    pub simple: Option<f64>,
    pub medium: Option<f64>,
    pub complex: Option<f64>,
    pub reasoning: Option<f64>,
}

impl TierProbs {
    /// Argmax tier index (SIMPLE=0..REASONING=3); first max wins ties.
    /// None when every entry is missing, non-finite, or <= 0.
    pub fn argmax(&self) -> Option<usize> {
        let values = [self.simple, self.medium, self.complex, self.reasoning];
        let mut best: Option<(usize, f64)> = None;
        for (i, v) in values.iter().enumerate() {
            if let Some(v) = v {
                if v.is_finite() && *v > 0.0 && best.is_none_or(|(_, b)| *v > b) {
                    best = Some((i, *v));
                }
            }
        }
        best.map(|(i, _)| i)
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Input {
    pub tier_probs: Option<TierProbs>,
    pub struggle_noul: f64,
    pub mechanical: Mechanical,
    pub pin: Option<Pin>,
    /// User text scanned for escalation keywords (plan's Input omits it;
    /// the keyword rule cannot work without it).
    pub prompt: Option<String>,
    pub context_tokens: u32,
    pub ttl_cold: bool,
    /// Caller's struggle threshold (JS `struggleThreshold`); absent or
    /// non-finite => 0.35 (see struggle::struggle_escalates).
    pub struggle_threshold: Option<f64>,
    /// Models to skip this turn (provider+model+variant; an entry with no
    /// variant bans every variant of that model). See cache::is_unavailable.
    pub unavailable: Option<Vec<ModelRef>>,
    /// Ordered ladders: [SIMPLE, MEDIUM, COMPLEX, REASONING].
    pub tiers: Vec<Vec<ModelRef>>,
    /// Allowance share groups (Task 0 frozen contract): `[tier][group]` =
    /// canonical ref strings, kept order. Absent/empty = ungrouped = today.
    pub share_tier_groups: Vec<Vec<Vec<String>>>,
    /// Per-provider weight (`tightestRemaining × planScale`); absent
    /// provider = unknown (excluded from weighted picks). 0.0 = exhausted.
    pub share_weights: HashMap<String, f64>,
    /// Per-ref effective cost (cache included, measured when enough
    /// data else marked estimate). Absent = unknown cost: today's
    /// behaviour, never $0. Same-model groups only; never crosses models.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub share_costs: HashMap<String, f64>,
    /// Last-use prompt-cache clock, decided at the machine:
    /// `true` when the pin's cache is still alive (now - last use
    /// <= ttl), `Some(false)` only from a direct last-use stamp.
    /// `None` = no decided clock; the cost release then falls back
    /// to `ttl_cold` (today's switched-at behaviour).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_last_use_cold: Option<bool>,
    /// Canonical refs classified free (free-first partition).
    pub share_free_refs: Vec<String>,
    /// Per-group pick counters, key `"<tierIdx>.<groupIdx>"`.
    pub share_counters: HashMap<String, f64>,
    /// Per-group served counts, key `"<tierIdx>.<groupIdx>|<providerID>"`.
    pub share_served: HashMap<String, f64>,
    /// Affinity warmth (spec §9.1): `Some(false)` withholds a grouped pin
    /// for this pick so a cold chat rebalances; absent/`true` = pin as today.
    pub pin_warm: Option<bool>,
    /// Smart-move (prompt events only): this conversation's account is
    /// nearly used up (tightest remaining < 10% of its allowance, as a
    /// fraction) while a same-group sibling has clearly more (tightest
    /// remaining >= 25%). `Some(_)` arms the move; the weighted leg still
    /// decides the destination. Absent = no move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_near_empty: Option<NearEmptyMove>,
    /// Per-provider tightest-remaining fractions (fresh meters only,
    /// as stamped by the adapter's `usageWeights` event field). A
    /// decided-tier rung whose plan is nearly empty (<10% tightest)
    /// or exhausted (<=0) is skipped for the next rung on a plan with
    /// clearly more headroom (>=25%); stale/unknown plans are absent
    /// here and never skipped. Grouped (same-model) near-empty moves
    /// keep the `pin_near_empty` signal above; this covers the
    /// ladder-head (cold / ungrouped-cross-model) case.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub plan_headroom: HashMap<String, f64>,
    /// Dynamic Weighting unchecked providers (Auto-group off):
    /// their models never group and never fail over to the same
    /// model elsewhere. Empty/absent = nobody unchecked (every
    /// provider groups). The server stamps the effective list
    /// from each connection's Auto-group checkbox.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unchecked_providers: Vec<String>,
    /// Dynamic Weighting "always rank last fallback" providers:
    /// grouped weighted pick serves them only after primaries in
    /// every group. Empty/absent = nobody last-resort. The server
    /// stamps the effective list from each connection's checkbox;
    /// tier-cost / ranked picks ignore it entirely (actual-cost
    /// authorouting still picks a genuinely cheapest last-resort).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub last_resort_providers: Vec<String>,
    /// Dynamic Weighting switch-away fraction for this profile
    /// (0.15 by default): cheapest-first winner spills under it.
    /// Absent/non-finite/out-of-range = default 0.15.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_away: Option<f64>,
    /// Dynamic Weighting "order within a tier": `Some(true)` =
    /// cheapest first (ranked/class cheapest available model in the
    /// tier wins a fresh pick); `Some(false)` = my order (list
    /// order kept). Absent = cheapest first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_order_cheapest: Option<bool>,
    /// Server-stamped within-tier ranking (B1b): rows in rank
    /// order for the resolved tier. The fresh "cheapest first"
    /// pick follows this order (free > subscription with
    /// allowance > payg, cheapest effective cost within a class,
    /// expiring short-window allowance boosted per ranking.rs)
    /// instead of raw price alone. Absent/empty = class-then-price
    /// fallback in cache. Never used for warm pins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tier_ranked: Vec<TierRankedRow>,
}

/// One ranked row the server stamped on the event (`tierRankings`):
/// identity + class + effective cost + gate flags. `class` mirrors
/// ranking.rs `RankClass` names ("free"/"subscription"/"payg").
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TierRankedRow {
    pub tier_idx: usize,
    pub ref_str: String,
    pub ladder_pos: usize,
    pub class: String,
    pub ecpc: Option<f64>,
    pub gate_pass: bool,
    pub demoted: bool,
    pub banned: bool,
}

/// Prompt-event near-empty signal (see `Input.pin_near_empty`).
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NearEmptyMove {
    pub pin_tightest: f64,
    pub best_sibling_tightest: f64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    pub model: ModelRef,
    pub cause: Cause,
    /// "switch" | "stay"
    pub cache_action: String,
    pub est_cost: f64,
    /// Savings baseline: context_tokens/1000 * cost_per_1k of the first
    /// member of the highest non-empty tier (0.0 when that member has no
    /// price, or no tier is non-empty). Compare against `est_cost`.
    pub baseline_cost: f64,
}

const KEYWORDS: [&str; 3] = [
    "escalate to reasoning",
    "escalate reasoning",
    "escalate_reasoning",
];

fn keyword_override(prompt: Option<&str>) -> bool {
    let Some(p) = prompt else { return false };
    let lower = p.to_ascii_lowercase();
    KEYWORDS.iter().any(|k| lower.contains(k))
}

fn clamp_tier(tiers: &[Vec<ModelRef>], idx: usize) -> Option<usize> {
    if tiers.get(idx).is_some_and(|l| !l.is_empty()) {
        return Some(idx);
    }
    // Nearest lower non-empty, else nearest higher (empty desired tier).
    (0..idx.min(tiers.len()))
        .rev()
        .find(|&i| !tiers[i].is_empty())
        .or_else(|| {
            (idx + 1..tiers.len()).find(|&i| !tiers[i].is_empty())
        })
}

/// Tier to actually pick from, availability-aware: `desired` when it has
/// an available member, else the next higher tier with one, else the
/// nearest lower. None when nothing in any tier is available.
fn resolve_available_tier(
    tiers: &[Vec<ModelRef>],
    desired: usize,
    unavailable: &[ModelRef],
) -> Option<usize> {
    let has_available = |i: usize| {
        tiers[i]
            .iter()
            .any(|m| !is_unavailable(m, unavailable))
    };
    if desired < tiers.len() && has_available(desired) {
        return Some(desired);
    }
    (desired + 1..tiers.len())
        .find(|&i| has_available(i))
        .or_else(|| (0..desired.min(tiers.len())).rev().find(|&i| has_available(i)))
}

pub fn decide(mut input: Input) -> Decision {
    // Canonicalize "default" -> None on every ref arriving via the
    // typed/JSON decide input (pin, unavailable, tier members), which
    // bypasses config/step-event parsing.
    if let Some(pin) = &mut input.pin {
        pin.variant = canon_variant_owned(pin.variant.take());
    }
    for ladder in &mut input.tiers {
        for m in ladder {
            m.variant = canon_variant_owned(m.variant.take());
        }
    }
    if let Some(unavailable) = &mut input.unavailable {
        for u in unavailable {
            u.variant = canon_variant_owned(u.variant.take());
        }
    }
    let pin_ref: Option<ModelRef> = input.pin.as_ref().map(ModelRef::from);
    // Effective unavailable (spec §8 step 1): the caller's list plus every
    // share-group member whose provider weight is used up (== 0.0 or
    // non-finite; a negative weight is the subscription-active marker,
    // never exhausted), pushed with variant None so every effort level of
    // that account is banned. Pick-time only; never a cooldown write.
    let mut effective_unavailable: Vec<ModelRef> =
        input.unavailable.clone().unwrap_or_default();
    // B1b: server-ranked banned rows ban their rung regardless of
    // grouping (a spent plan model in the ladder must never win a
    // fresh pick; stale/unknown meters never rank banned).
    for row in input.tier_ranked.iter().filter(|row| row.banned) {
        let bare = row.ref_str.split('#').next().unwrap_or(&row.ref_str);
        let Some((provider, model)) = bare.split_once('/') else { continue };
        let entry = ModelRef {
            provider: provider.to_string(),
            model: model.to_string(),
            variant: None,
            cost_per_1k: None,
        };
        if !effective_unavailable
            .iter()
            .any(|u| u.provider == entry.provider && u.model == entry.model && u.variant.is_none())
        {
            effective_unavailable.push(entry);
        }
    }
    for group in input.share_tier_groups.iter().flatten() {
        for r in group {
            let Some((provider, rest)) = r.split_once('/') else {
                continue;
            };
            let model = rest.split('#').next().unwrap_or(rest);
            // Per-ref weight first (`weights["provider/model"]`), then
            // the provider weight (share-go per-model split).
            let w = input
                .share_weights
                .get(&format!("{provider}/{model}"))
                .or_else(|| input.share_weights.get(provider));
            // B1b: a server-ranked banned row (fresh zero allowance)
            // bans the same rung even when no share weight stamps
            // the exhaustion (cross-model plans carry headroom in
            // `plan_headroom`, not `share_weights`).
            let ranked_banned = input
                .tier_ranked
                .iter()
                .any(|row| row.banned && norm_ref_str(&row.ref_str) == format!("{provider}/{model}"));
            if !matches!(w, Some(w) if !w.is_finite() || *w == 0.0) && !ranked_banned {
                continue;
            }
            let entry = ModelRef {
                provider: provider.to_string(),
                model: model.to_string(),
                variant: None,
                cost_per_1k: None,
            };
            if !effective_unavailable
                .iter()
                .any(|u| u.provider == entry.provider && u.model == entry.model && u.variant.is_none())
            {
                effective_unavailable.push(entry);
            }
        }
    }
    // Usage-weighted rung skip (any plan with live windows): in the
    // DECIDED tier, a rung on a nearly-empty plan (<10% tightest fresh)
    // yields to another AVAILABLE rung in that tier on a clearly
    // healthier plan (>=25% fresh) — ban this pick's nearly-empty rungs
    // so work lands on the healthier rung (and returns after reset).
    // Scoped to the decided tier only: never another tier, never a
    // sentinel for usage alone; if no healthy rung is actually
    // available, nothing is banned and normal order serves the low plan.
    // Fresh-only map, so stale/unknown never bans. Grouped same-model
    // picks already handle their near-empty case; this rung ban is what
    // moves an ungrouped cross-model ladder (cold head or warm pin).
    // `usage_weights_skip` flags the row cause below; it is stamped only
    // when the ban actually changed the pick (checked at the end).
    let mut usage_weights_skip = false;
    let mut decided_tier: Option<usize> = None;
    let mut usage_take: Option<ModelRef> = None;
    if !input.plan_headroom.is_empty() {
        // Resolve the tier this pick will come from (availability-aware)
        // BEFORE banning, using the same rule the final pick uses, so
        // the skip stays inside the tier that will actually serve.
        let base_desired = if keyword_override(input.prompt.as_deref()) {
            3usize
        } else if let Some(t) = input.tier_probs.as_ref().and_then(TierProbs::argmax) {
            t
        } else {
            // Heuristic: pin tier if pinned, else MEDIUM. An unavailable
            // pin never anchors (mirrors the pin_unavailable rule below,
            // computed against the pre-ban list).
            let pin_unavail_pre = pin_ref
                .as_ref()
                .is_some_and(|p| is_unavailable(p, &effective_unavailable));
            let pt = if pin_unavail_pre {
                None
            } else {
                pin_ref.as_ref().and_then(|p| tier_of(&input.tiers, p))
            };
            pt.unwrap_or(1)
        };
        let mut d = clamp_tier(&input.tiers, base_desired).unwrap_or(base_desired);
        // Escalation / warm-pin hold can move the serving tier at most one
        // step; mirror those here so the ban targets the tier that will
        // actually serve (keyword never escalates/holds).
        if !keyword_override(input.prompt.as_deref())
            && struggle_escalates(input.struggle_noul, &input.mechanical, input.struggle_threshold)
        {
            if let Some(up) = clamp_tier(&input.tiers, d + 1) {
                if up != d {
                    d = up;
                }
            }
        }
        if !keyword_override(input.prompt.as_deref()) {
            let pu = pin_ref
                .as_ref()
                .is_some_and(|p| is_unavailable(p, &effective_unavailable));
            if !pu {
                if let Some(pt) = pin_ref.as_ref().and_then(|p| tier_of(&input.tiers, p)) {
                    if pt > d && !input.ttl_cold {
                        d = pt;
                    }
                }
            }
        }
        let resolved_pre = resolve_available_tier(&input.tiers, d, &effective_unavailable);
        if let Some(t) = resolved_pre {
            decided_tier = Some(t);
            let ladder = &input.tiers[t];
            // The rung this pick would otherwise take: computed with
            // the SAME pick the final choice uses (ranked/class
            // order, pin/cold handling), so the ban below aims at the
            // row that would actually serve, never the old ladder head.
            // Only a low-plan take yields.
            let avail = |m: &ModelRef| !is_unavailable(m, &effective_unavailable);
            let has_finite = input.share_costs.values().any(|c| c.is_finite());
            let cold_clock = input.pin_last_use_cold.unwrap_or(input.ttl_cold);
            let withheld_now = (input.pin_warm == Some(false)
                || (cold_clock && has_finite)
                || input.pin_near_empty.is_some_and(|m| {
                    m.pin_tightest < 0.10 && m.best_sibling_tightest >= 0.25
                }))
                && pin_ref.as_ref().is_some_and(|p| {
                    input.share_tier_groups.get(t).is_some_and(|groups| {
                        groups.iter().any(|g| {
                            g.iter()
                                .any(|r| norm_ref_str(r) == canon_ref(p))
                        })
                    })
                });
            let pre_pin: Option<&ModelRef> = if withheld_now {
                None
            } else {
                pin_ref.as_ref()
            };
            let class_rank = |c: &str| match c {
                "free" => 0u8,
                "subscription" => 1,
                _ => 2,
            };
            let mut pre_rows: Vec<TierRankedRow> = input
                .tier_ranked
                .iter()
                .filter(|r| r.tier_idx == t)
                .cloned()
                .collect();
            let mut keyed_pre: Vec<(u8, bool, usize, TierRankedRow)> = pre_rows
                .drain(..)
                .enumerate()
                .map(|(a, r)| (class_rank(&r.class), r.demoted, a, r))
                .collect();
            keyed_pre.sort_by_key(|(c, d, a, _)| (*c, *d, *a));
            let pre_refs: Vec<String> = keyed_pre
                .into_iter()
                .map(|(_, _, _, r)| r)
                .filter(|r| !r.banned)
                .map(|r| r.ref_str)
                .collect();
            let take = choose_rung_share_dw_tier_ranked(
                ladder,
                pre_pin,
                &effective_unavailable,
                input.share_tier_groups.get(t).map_or(&[], Vec::as_slice),
                &input.share_weights,
                &input.share_free_refs,
                &input.share_costs,
                t,
                &input.share_counters,
                &input.share_served,
                if input.unchecked_providers.is_empty() {
                    None
                } else {
                    Some(&input.unchecked_providers)
                },
                input
                    .switch_away
                    .filter(|v| v.is_finite() && *v >= 0.0 && *v < 1.0)
                    .unwrap_or(crate::cache::CHEAPEST_SPILL_THRESHOLD),
                input.tier_order_cheapest.unwrap_or(true),
                if pre_refs.is_empty() {
                    None
                } else {
                    Some(&pre_refs)
                },
                if input.last_resort_providers.is_empty() {
                    None
                } else {
                    Some(&input.last_resort_providers)
                },
            )
            .cloned()
            .or_else(|| {
                pin_ref
                    .as_ref()
                    .filter(|p| !withheld_now && avail(p))
                    .cloned()
            });
            if let Some(take) = take {
                let low = input
                    .plan_headroom
                    .get(take.provider.as_str())
                    .is_some_and(|f| f.is_finite() && *f < 0.10);
                if low {
                    // A healthier, actually-available rung (different
                    // provider, >=25% fresh) must exist before banning.
                    // A free rung (never has plan headroom) is a valid
                    // witness too: free > included plan > pay-as-you-go.
                    let free_set = free_ref_set(&input.share_free_refs);
                    let better = ladder.iter().any(|n| {
                        avail(n)
                            && n.provider != take.provider
                            && (is_free_ref(n, &free_set)
                                || input
                                    .plan_headroom
                                    .get(n.provider.as_str())
                                    .is_some_and(|f| f.is_finite() && *f >= 0.25))
                    });
                    if better {
                        // Ban every low rung, the would-be take
                        // itself when its provider is low, and any
                        // rung without a fresh (finite) meter: the
                        // skip must land on a proven-healthy rung,
                        // never an unknown-meter one that merely
                        // outranks the witness. Unknown meters still
                        // never *trigger* a ban (this fires only off a
                        // known-low take with a >=25% witness).
                        let mut banned_any = false;
                        for n in ladder.iter() {
                            let is_take = n.provider == take.provider
                                && n.model == take.model;
                            let is_low = input
                                .plan_headroom
                                .get(n.provider.as_str())
                                .is_some_and(|f| f.is_finite() && *f < 0.10);
                            let unknown_meter = !input
                                .plan_headroom
                                .get(n.provider.as_str())
                                .is_some_and(|f| f.is_finite());
                            // Free rungs never have plan headroom, so
                            // they must never be banned as unknown-meter:
                            // a free model should win over a paid witness.
                            let is_free = is_free_ref(n, &free_set);
                            if (is_low || is_take || unknown_meter)
                                && !is_free
                                && !effective_unavailable.iter().any(|u| {
                                    u.provider == n.provider
                                        && u.model == n.model
                                        && u.variant.is_none()
                                })
                            {
                                effective_unavailable.push(ModelRef {
                                    provider: n.provider.clone(),
                                    model: n.model.clone(),
                                    variant: None,
                                    cost_per_1k: None,
                                });
                                banned_any = true;
                            }
                        }
                        if banned_any {
                            usage_weights_skip = true;
                            usage_take = Some(take.clone());
                        }
                    }
                }
            }
        }
    }
    let unavailable: &[ModelRef] = &effective_unavailable;
    // An unavailable pin is treated as no pin for tier purposes: it never
    // anchors the heuristic tier, never keeps a warm pin above desired,
    // and never counts as "stay" below.
    let pin_unavailable = pin_ref
        .as_ref()
        .is_some_and(|p| is_unavailable(p, unavailable));
    // A pin banned by this turn's usage ban (it was the would-be take,
    // hence available pre-ban) keeps its tier as the anchor: the pick
    // moves WITHIN that tier to the healthy rung instead of falling to
    // desired/lower. A pin unavailable before the ban anchors nothing.
    let pin_banned_by_usage = usage_weights_skip
        && pin_ref.as_ref().is_some_and(|p| {
            usage_take
                .as_ref()
                .is_some_and(|u| u.provider == p.provider && u.model == p.model)
        });
    let pin_tier = if pin_unavailable && !pin_banned_by_usage {
        None
    } else {
        pin_ref.as_ref().and_then(|p| tier_of(&input.tiers, p))
    };

    // Base tier: keyword > JEV argmax (trusted as-is) > heuristic (pin tier
    // if pinned, else MEDIUM).
    let (mut desired, mut cause) = if keyword_override(input.prompt.as_deref()) {
        (3usize, Cause::Keyword)
    } else if let Some(t) = input.tier_probs.as_ref().and_then(TierProbs::argmax) {
        (t, Cause::JeV)
    } else {
        (pin_tier.unwrap_or(1), Cause::Heuristic)
    };

    desired = clamp_tier(&input.tiers, desired).unwrap_or(desired);
    // Cause is stamped at the end, only if the ban actually moved the
    // pick off the would-be take (`usage_take`) to a different rung.

    // Escalation: max one tier up per turn, never past the top available tier.
    if cause != Cause::Keyword
        && struggle_escalates(input.struggle_noul, &input.mechanical, input.struggle_threshold)
    {
        if let Some(up) = clamp_tier(&input.tiers, desired + 1) {
            if up != desired {
                desired = up;
                cause = Cause::Escalate;
            }
        }
    }

    // De-escalation only when ttl_cold; a warm pin above desired is kept
    // (this is also the never-A->B->A-inside-a-TTL guard: while warm we
    // never move down, and cache::choose_rung never moves sideways).
    if cause != Cause::Keyword {
        if let Some(pt) = pin_tier {
            if pt > desired {
                if input.ttl_cold {
                    if cause != Cause::Escalate {
                        cause = Cause::Deescalate;
                    }
                } else {
                    desired = pt;
                }
            }
        }
    }

    // Availability-aware final pick. When no tier member is available the
    // pin is returned only if the pin itself is not unavailable (today's
    // empty-tiers fallback); otherwise the model is the empty sentinel
    // (provider "" / model "") with cache_action "switch" — that empty
    // provider+model is how the caller detects "nothing available: do
    // not switch". An unavailable pin never counts as "stay".
    // Cold grouped pin (spec §9.1): when the pin is cold and sits in a
    // share group of the resolved tier, withhold it for this pick so the
    // weighted leg may rebalance; warm/absent keeps today's pin branches.
    // Smart-move: a prompt-event near-empty signal (pin <10% left, best
    // sibling >=25% left) withholds the warm pin the same way, so the
    // conversation moves before it hits the limit. Tool-loop inputs never
    // carry the signal, so a move never lands inside a tool loop.
    let resolved_tier = resolve_available_tier(&input.tiers, desired, unavailable);
    let has_finite_costs = input.share_costs.values().any(|c| c.is_finite());
    let cost_clock_cold = input.pin_last_use_cold.unwrap_or(input.ttl_cold);
    let pin_withheld = (input.pin_warm == Some(false)
        || (cost_clock_cold && has_finite_costs)
        || input.pin_near_empty.is_some_and(|m| {
            m.pin_tightest < 0.10 && m.best_sibling_tightest >= 0.25
        }))
        && resolved_tier.is_some_and(|t| {
            pin_ref.as_ref().is_some_and(|p| {
                let pin_ref_str = canon_ref(p);
                input.share_tier_groups.get(t).is_some_and(|groups| {
                    groups
                        .iter()
                        .any(|g| g.iter().any(|r| norm_ref_str(r) == pin_ref_str))
                })
            })
        });
    let pick_pin: Option<&ModelRef> = if pin_withheld {
        None
    } else {
        pin_ref.as_ref()
    };
    // Dynamic Weighting: unchecked providers are stamped by the
    // server (per-connection Auto-group checkbox); empty = all
    // providers grouped. Switch-away defaults to 15% below.
    // B1b: server-stamped tier ranking for the RESOLVED tier
    // only (rows for other tiers never leak into this pick).
    let ranked_rows: Vec<TierRankedRow> = input
        .tier_ranked
        .iter()
        .filter(|r| resolved_tier.is_some_and(|t| t == r.tier_idx))
        .cloned()
        .collect();
    // Class is primary *before* the passing/demoted gate: a demoted
    // included-plan row (allowance left, only quality-gated) still
    // beats a passing pay-as-you-go row; within one class the gate
    // and then ladder_pos-rank order apply. ladder_pos is the rank
    // position the row arrived at (server emits rank order), so
    // rows keep their stamped order inside one class.
    let rank_class_of = |r: &TierRankedRow| match r.class.as_str() {
        "free" => 0u8,
        "subscription" => 1,
        _ => 2,
    };
    let mut keyed: Vec<(u8, bool, usize, TierRankedRow)> = ranked_rows
        .into_iter()
        .enumerate()
        .map(|(arrival, r)| (rank_class_of(&r), r.demoted, arrival, r))
        .collect();
    keyed.sort_by_key(|(class, demoted, arrival, _)| (*class, *demoted, *arrival));
    let ranked_rows: Vec<TierRankedRow> = keyed.into_iter().map(|(_, _, _, r)| r).collect();
    let ranked_refs: Vec<String> = ranked_rows
        .iter()
        .filter(|r| !r.banned)
        .map(|r| r.ref_str.clone())
        .collect();
    let model = resolved_tier
        .and_then(|t| {
            choose_rung_share_dw_tier_ranked(
                &input.tiers[t],
                pick_pin,
                unavailable,
                input.share_tier_groups.get(t).map_or(&[], Vec::as_slice),
                &input.share_weights,
                &input.share_free_refs,
                &input.share_costs,
                t,
                &input.share_counters,
                &input.share_served,
                if input.unchecked_providers.is_empty() { None } else { Some(&input.unchecked_providers) },
                input
                    .switch_away
                    .filter(|v| v.is_finite() && *v >= 0.0 && *v < 1.0)
                    .unwrap_or(crate::cache::CHEAPEST_SPILL_THRESHOLD),
                input.tier_order_cheapest.unwrap_or(true),
                if ranked_refs.is_empty() {
                    None
                } else {
                    Some(&ranked_refs)
                },
                if input.last_resort_providers.is_empty() {
                    None
                } else {
                    Some(&input.last_resort_providers)
                },
            )
            .cloned()
        })
        .or_else(|| match &pin_ref {
            Some(p) if !pin_unavailable && !pin_withheld => Some(p.clone()),
            _ => None,
        })
        .unwrap_or_default();

    let cache_action = if !pin_unavailable && pin_ref.as_ref() == Some(&model) {
        "stay"
    } else {
        "switch"
    }
    .to_string();
    // Usage-weights cause only when the ban actually changed the pick:
    // the would-be take was banned and the served rung is a different
    // rung in the decided tier. Keyword/escalate keep their precedence
    // (they fire after the ban and own the tier decision).
    if usage_weights_skip && cause != Cause::Keyword && cause != Cause::Escalate {
        let went_to_better = decided_tier.is_some_and(|t| {
            input.tiers.get(t).is_some_and(|ladder| {
                ladder.iter().any(|n| n == &model)
            })
        });
        let moved_off = usage_take.as_ref().is_some_and(|u| u != &model);
        if went_to_better && moved_off && !model.provider.is_empty() {
            // Keep Deescalate/Hueristic/JeV precedence only when the move
            // came from those paths without the ban changing the rung.
            cause = Cause::UsageWeights;
        }
    }
    let est_cost = model.cost_per_1k.unwrap_or(0.0) * (input.context_tokens as f64 / 1000.0);
    let baseline_cost = input
        .tiers
        .iter()
        .rev()
        .find(|ladder| !ladder.is_empty())
        .and_then(|ladder| ladder.first())
        .map(|m| m.cost_per_1k.unwrap_or(0.0) * (input.context_tokens as f64 / 1000.0))
        .unwrap_or(0.0);

    Decision {
        model,
        cause,
        cache_action,
        est_cost,
        baseline_cost,
    }
}
