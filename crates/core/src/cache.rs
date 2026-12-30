use std::collections::{HashMap, HashSet};

use crate::{canon_variant, ModelRef};

/// Headroom-share threshold under which the cheapest provider in a
/// same-model group spills to the next cheapest. One named
/// threshold; matches the adapter's near-empty window share.
pub const CHEAPEST_SPILL_THRESHOLD: f64 = 0.15;

// lean-ctx: earlier own-plan-family helpers removed — the refined
// Dynamic Weighting design gates purely on per-provider Auto-group
// checkboxes (unchecked_providers), so family matching is dead code.

/// Per-ref effective cost lookup (bare `provider/model` first, then
/// bare provider), same shape as weights.
fn cost_of<'a>(costs: &'a HashMap<String, f64>, m: &ModelRef) -> Option<f64> {
    costs
        .get(&format!("{}/{}", m.provider, m.model))
        .or_else(|| costs.get(&m.provider))
        .copied()
}

/// Cheapest-first winner among already-partitioned group rows.
/// `shares` are (row, partition share/magnitude) in ladder order;
/// the magnitude doubles as headroom signal for subscription rows
/// (tightest×planScale) and relative weight for payg rows, but only
/// the stamped headroom share decides spillover (see callers).
/// Returns None when no row carries a finite cost (unknown plan —
/// caller keeps today's deficit round-robin byte-identical).
fn cheapest_provider_pick<'a>(
    rows: &[(&'a ModelRef, f64)],
    costs: &HashMap<String, f64>,
    _first: &'a ModelRef,
) -> Option<&'a ModelRef> {
    cheapest_provider_pick_at(rows, costs, CHEAPEST_SPILL_THRESHOLD)
}

fn cheapest_provider_pick_at<'a>(
    rows: &[(&'a ModelRef, f64)],
    costs: &HashMap<String, f64>,
    switch_away: f64,
) -> Option<&'a ModelRef> {
    if costs.is_empty() {
        return None;
    }
    // Distinct providers in ladder order with their cheapest row cost.
    let mut by_provider: Vec<(&'a str, f64, &'a ModelRef)> = Vec::new();
    for (m, _w) in rows {
        let Some(c) = cost_of(costs, m).filter(|c| c.is_finite() && *c >= 0.0) else {
            continue;
        };
        if !by_provider.iter().any(|(p, _, _)| *p == m.provider.as_str()) {
            by_provider.push((m.provider.as_str(), c, m));
        }
    }
    if by_provider.is_empty() {
        return None;
    }
    // Unknown-cost provider present in the group: unknown plan keeps
    // today's behaviour (deficit round-robin over weights). A priced
    // provider never wins over an unknown one by invented numbers.
    let distinct_providers: std::collections::HashSet<&str> =
        rows.iter().map(|(m, _)| m.provider.as_str()).collect();
    if by_provider.len() < distinct_providers.len() {
        return None;
    }
    // Cheapest priced provider; unknown-cost providers never win
    // (never invented $0), they only serve via the fallback below.
    let mut sorted = by_provider.clone();
    sorted.sort_by(|a, b| {
        a.1.partial_cmp(&b.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                rows.iter()
                    .position(|(m, _)| m.provider == a.0)
                    .cmp(&rows.iter().position(|(m, _)| m.provider == b.0))
            })
    });
    // Equal cheapest costs (e.g. two accounts on the same plan):
    // keep sharing via deficit round-robin.
    if sorted.len() > 1 && (sorted[0].1 - sorted[1].1).abs() <= f64::EPSILON {
        return None;
    }
    let (winner_prov, _, _) = sorted[0];
    // Spillover check: the winner's headroom share. Subscription
    // magnitudes are tightest×planScale (≤ ~2); payg weights are
    // arbitrary positives. Only treat small shares (< threshold)
    // as "window nearly used" for subscription-style magnitudes;
    // callers stamp payg costs only when no subscription is active.
    let winner_share = rows
        .iter()
        .find(|(m, _)| m.provider == winner_prov)
        .map(|(_, w)| *w)
        .unwrap_or(f64::INFINITY);
    if winner_share < switch_away && sorted.len() > 1 {
        // Cheapest window nearly used: next cheapest priced provider.
        // (If every provider is below threshold the cheapest still
        // serves — failover as today via the fallback path below
        // would pick the same row anyway.)
        // Walk down cheapest-first to the first priced provider
        // clearly healthier (share at or above the threshold).
        for (p, _, m) in sorted.iter().skip(1) {
            let share = rows
                .iter()
                .find(|(mm, _)| mm.provider == *p)
                .map(|(_, w)| *w)
                .unwrap_or(f64::INFINITY);
            if share >= switch_away {
                return Some(m);
            }
        }
    }
    Some(sorted[0].2)
}

/// Does an `unavailable` entry ban `member`? Provider+model must match;
/// an entry with no variant bans every variant of that model, an entry
/// with a variant bans only that exact variant. Cost is ignored.
pub fn is_unavailable(member: &ModelRef, unavailable: &[ModelRef]) -> bool {
    unavailable.iter().any(|u| {
        u.provider == member.provider
            && u.model == member.model
            && (canon_variant(&u.variant).is_none()
                || canon_variant(&u.variant) == canon_variant(&member.variant))
    })
}

/// Canonical ref string: `provider/model[#variant]`, `default` ≡ absent.
pub fn canon_ref(m: &ModelRef) -> String {
    match canon_variant(&m.variant) {
        Some(v) => format!("{}/{}#{v}", m.provider, m.model),
        None => format!("{}/{}", m.provider, m.model),
    }
}

/// Normalize a ref string from `Input` the same way (`#default` ≡ absent).
pub fn norm_ref_str(s: &str) -> String {
    s.strip_suffix("#default").unwrap_or(s).to_string()
}

/// Bare `provider/model` key: variant suffix ignored. Free matching is
/// variant-blind (B-RR3-1), so a stamped ref and a ladder rung name the
/// same model regardless of `#variant` spelling.
fn bare_ref_str(s: &str) -> String {
    norm_ref_str(s).split('#').next().unwrap_or(s).to_string()
}

/// Free-ref set keyed bare (variant ignored): one shared predicate for
/// every free lookup, so no site can drift back to exact matching.
pub fn free_ref_set(free_refs: &[String]) -> HashSet<String> {
    free_refs.iter().map(|r| bare_ref_str(r)).collect()
}

/// Is `m` a known-free rung? Variant-blind bare match against a set
/// built by [`free_ref_set`].
pub fn is_free_ref(m: &ModelRef, free_set: &HashSet<String>) -> bool {
    free_set.contains(&bare_ref_str(&canon_ref(m)))
}

/// Index of the tier whose ladder contains `pin` exactly, if any.
pub fn tier_of(tiers: &[Vec<ModelRef>], pin: &ModelRef) -> Option<usize> {
    tiers.iter().position(|ladder| ladder.iter().any(|m| m == pin))
}

/// Walk a tier's ordered ladder, skipping unavailable members: exact pin
/// wins (warm cache); otherwise the first rung with the pin's
/// provider+model (effort before pricier model); otherwise the first
/// available rung. None when no member is available.
/// With no share groups this is byte-identical to the historical walk.
pub fn choose_rung<'a>(
    ladder: &'a [ModelRef],
    pin: Option<&ModelRef>,
    unavailable: &[ModelRef],
) -> Option<&'a ModelRef> {
    choose_rung_share(
        ladder,
        pin,
        unavailable,
        &[],
        &HashMap::new(),
        &[],
        &HashMap::new(),
        0,
        &HashMap::new(),
        &HashMap::new(),
    )
}

/// `choose_rung` plus the allowance-weighted fallback leg (spec §8).
/// Pin branches run first and unchanged. The first-available leg becomes
/// a weighted pick only when the first available row sits in a share
/// group of this tier (plan Task 4 "Produces" clause; rank order above
/// the group is preserved): eligibility (unavailable dropped) → free
/// partition (any eligible free member ⇒ free-only, equal weights) →
/// subscription-active partition (negative weight ⇒ member, magnitude
/// = share; an unknown-but-stamped member carries -1.0) → pay-as-you-go
/// pool (positive finite weights, deficit RR; unsigned 0.0 = exhausted
/// subscription excluded here and ranked with the pool) →
/// distinct-provider deficit round-robin
/// (`deficit_p = share_p × (counter+1) − served_p`, argmax, ties →
/// earliest provider in ladder order) → first eligible row of the
/// winning provider. No usable candidate (no free member, no active
/// subscription, no payg member with data) ⇒ first eligible row;
/// used-up members are removed by the caller before this walk, so
/// leaving the group happens by itself.
#[allow(clippy::too_many_arguments)]
pub fn choose_rung_share<'a>(
    ladder: &'a [ModelRef],
    pin: Option<&ModelRef>,
    unavailable: &[ModelRef],
    tier_groups: &[Vec<String>],
    weights: &HashMap<String, f64>,
    free_refs: &[String],
    costs: &HashMap<String, f64>,
    tier_idx: usize,
    counters: &HashMap<String, f64>,
    served: &HashMap<String, f64>,
) -> Option<&'a ModelRef> {
    choose_rung_share_dw_tier_order(
        ladder, pin, unavailable, tier_groups, weights, free_refs, costs, tier_idx, counters, served, None, CHEAPEST_SPILL_THRESHOLD, true,
    )
    // None here means "defaults apply inside decide()" — the plain
    // rung walker keeps historical behaviour for direct callers,
    // except own-plan blocked heads handled by decide()'s path.
}

/// [`choose_rung_share`] plus Dynamic Weighting rules:
/// `unchecked_providers` — providers whose Auto-group box is off.
/// Their models are never grouped, never load balanced, and never
/// fail over to the same model elsewhere: when such a provider's
/// plan is exhausted the pick moves to a different model. Checked
/// providers group and balance as before. `switch_away` is the
/// fraction under which the cheapest-first winner spills to the
/// next cheapest (default [`CHEAPEST_SPILL_THRESHOLD`]).
#[allow(clippy::too_many_arguments)]
pub fn choose_rung_share_dw<'a>(
    ladder: &'a [ModelRef],
    pin: Option<&ModelRef>,
    unavailable: &[ModelRef],
    tier_groups: &[Vec<String>],
    weights: &HashMap<String, f64>,
    free_refs: &[String],
    costs: &HashMap<String, f64>,
    tier_idx: usize,
    counters: &HashMap<String, f64>,
    served: &HashMap<String, f64>,
    unchecked_providers: Option<&[String]>,
    switch_away: f64,
) -> Option<&'a ModelRef> {
    choose_rung_share_dw_tier_order(
        ladder, pin, unavailable, tier_groups, weights, free_refs, costs, tier_idx, counters, served, unchecked_providers, switch_away, true,
    )
}

/// [`choose_rung_share_dw`] plus the tier-order setting:
/// `tier_order_cheapest == true` = cheapest first (a fresh pick
/// takes the best ranked/class cheapest available, unblocked model
/// in the tier); `false` = my order (list order kept, no cross-model
/// cost reorder — the only place the setting changes a pick).
#[allow(clippy::too_many_arguments)]
pub fn choose_rung_share_dw_tier_order<'a>(
    ladder: &'a [ModelRef],
    pin: Option<&ModelRef>,
    unavailable: &[ModelRef],
    tier_groups: &[Vec<String>],
    weights: &HashMap<String, f64>,
    free_refs: &[String],
    costs: &HashMap<String, f64>,
    tier_idx: usize,
    counters: &HashMap<String, f64>,
    served: &HashMap<String, f64>,
    unchecked_providers: Option<&[String]>,
    switch_away: f64,
    tier_order_cheapest: bool,
) -> Option<&'a ModelRef> {
    choose_rung_share_dw_tier_ranked(
        ladder,
        pin,
        unavailable,
        tier_groups,
        weights,
        free_refs,
        costs,
        tier_idx,
        counters,
        served,
        unchecked_providers,
        switch_away,
        tier_order_cheapest,
        None,
        None,
    )
}

/// [`choose_rung_share_dw_tier_order`] plus the server-stamped
/// within-tier ranking (B1b). When `ranked_refs` is present (rank
/// order restricted to this tier), a fresh "cheapest first" pick
/// follows that order over available, unblocked ladder rows —
/// free > subscription with allowance > payg, cheapest effective
/// cost within a class, expiring short-window allowance boosted
/// per ranking.rs — and the same class order decides the
/// grouped-winner vs different-model comparison. Absent, the
/// class-then-price fallback applies. Warm pin, "my order",
/// exhaustion and unticked-provider rules are unchanged.
#[allow(clippy::too_many_arguments)]
pub fn choose_rung_share_dw_tier_ranked<'a>(
    ladder: &'a [ModelRef],
    pin: Option<&ModelRef>,
    unavailable: &[ModelRef],
    tier_groups: &[Vec<String>],
    weights: &HashMap<String, f64>,
    free_refs: &[String],
    costs: &HashMap<String, f64>,
    tier_idx: usize,
    counters: &HashMap<String, f64>,
    served: &HashMap<String, f64>,
    unchecked_providers: Option<&[String]>,
    switch_away: f64,
    tier_order_cheapest: bool,
    ranked_refs: Option<&[String]>,
    last_resort_providers: Option<&[String]>,
) -> Option<&'a ModelRef> {
    let available = |m: &ModelRef| !is_unavailable(m, unavailable);
    if let Some(pin) = pin {
        if let Some(m) = ladder.iter().find(|m| available(m) && *m == pin) {
            return Some(m);
        }
        if let Some(m) = ladder
            .iter()
            .find(|m| available(m) && m.provider == pin.provider && m.model == pin.model)
        {
            return Some(m);
        }
    }
    // Dynamic Weighting unchecked providers: their models are
    // never grouped and never fail over to the same model
    // elsewhere. When an unchecked provider's plan is exhausted
    // (stamped weight 0, or banned by decide's used-up step), every
    // other provider's copy of that model is blocked for this
    // pick — the request moves to a different model. The
    // unchecked row itself keeps its place while healthy.
    let weight_of_early = |m: &ModelRef| {
        weights
            .get(&format!("{}/{}", m.provider, m.model))
            .or_else(|| weights.get(&m.provider))
            .copied()
    };
    let is_unchecked = |provider: &str| {
        unchecked_providers.is_some_and(|list| list.iter().any(|u| u == provider))
    };
    let own_blocked_models: Vec<String> = if unchecked_providers.is_some() {
        let mut blocked: Vec<String> = Vec::new();
        for g in tier_groups {
            // Model ids (bare) in this group, by family.
            let mut fams: Vec<String> = Vec::new();
            for r in g {
                let bare = r.split('#').next().unwrap_or(r.as_str());
                let model = bare.split_once('/').map(|(_, m)| m).unwrap_or(bare);
                if let Some((provider, _)) = bare.split_once('/') {
                    if unchecked_providers.is_some_and(|list| list.iter().any(|u| u == provider))
                        && !blocked.iter().any(|b| b == model)
                    {
                        fams.push(model.to_string());
                    }
                }
            }
            for model in fams {
                // Own member rows in the ladder for this model.
                let own_rows: Vec<&ModelRef> = ladder
                    .iter()
                    .filter(|m| m.model == model && is_unchecked(&m.provider))
                    .collect();
                if own_rows.is_empty() {
                    continue;
                }
                let own_healthy = own_rows.iter().any(|m| {
                    available(m)
                        && matches!(weight_of_early(m), Some(w) if w.is_finite() && w != 0.0)
                });
                let _ = &own_rows;
                if !own_healthy {
                    blocked.push(model);
                }
            }
        }
        blocked
    } else {
        Vec::new()
    };
    let is_blocked = |m: &ModelRef| {
        !own_blocked_models.is_empty()
            && own_blocked_models.iter().any(|b| b == &m.model)
            && !is_unchecked(&m.provider)
    };
    // B1b class fallback (no stamped ranking): strict order
    // free > subscription-active (negative weight, or a stamped
    // subscription row in the ranked set) > payg. Ref-level
    // weight wins over provider-level, same as cost_of.
    let free_set = free_ref_set(free_refs);
    let class_of = |m: &ModelRef| -> u8 {
        if is_free_ref(m, &free_set) {
            0
        } else if matches!(weights
            .get(&format!("{}/{}", m.provider, m.model))
            .or_else(|| weights.get(&m.provider))
            .copied(), Some(w) if w.is_finite() && w < 0.0)
        {
            1
        } else {
            2
        }
    };
    // Cheapest priced row in the best available class; equal
    // prices keep ladder order. Unpriced rows never price-win.
    let class_price_pick = |pred: &dyn Fn(&ModelRef) -> bool| -> Option<&'a ModelRef> {
        ladder
            .iter()
            .filter(|m| available(m) && !is_blocked(m) && pred(m))
            .filter_map(|m| {
                cost_of(costs, m)
                    .filter(|c| c.is_finite() && *c >= 0.0)
                    .map(|c| (class_of(m), c, m))
            })
            .min_by(|a, b| {
                a.0.cmp(&b.0).then_with(|| {
                    a.1.partial_cmp(&b.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
            })
            .map(|(_, _, m)| m)
    };
    // Stamped-rank pick restricted to this tier's ladder:
    // available, unblocked rows appearing (in rank order) in the
    // server ranking for the resolved tier. Ranked rows not in
    // the ladder (other tiers) never match a ladder row.
    let ranked_pick = |pred: &dyn Fn(&ModelRef) -> bool| -> Option<&'a ModelRef> {
        let refs = ranked_refs?;
        refs.iter().find_map(|r| {
            ladder
                .iter()
                .find(|m| available(m) && !is_blocked(m) && pred(m) && canon_ref(m) == norm_ref_str(r))
        })
    };
    let first = ladder.iter().find(|m| available(m))?;
    // Blocked ladder head: move to the first available different
    // model; if none exists, fall through (own row serves/errors).
    if is_blocked(first) {
        if let Some(diff) = ladder.iter().find(|m| available(m) && !is_blocked(m) && m.model != first.model) {
            return Some(diff);
        }
        // No different model: return the own-plan row (even when it
        // is banned as exhausted) so callers surface a clear limit
        // error instead of silently buying the model elsewhere.
        if let Some(own) = ladder.iter().find(|m| {
            m.model == first.model && is_unchecked(&m.provider)
        }) {
            return Some(own);
        }
        return Some(first);
    }
    // Own-plan head present but exhausted by stamped weight (direct
    // callers that did not ban it): move to a different model when
    // one exists; otherwise the own row below serves/errors.
    // Decide() callers ban exhausted rows before the walk, so this
    // only fires for direct rung picks.
    if own_blocked_models.iter().any(|b| b == &first.model) && !is_blocked(first) {
        let own_dead = matches!(weight_of_early(first), Some(w) if !w.is_finite() || w == 0.0);
        if own_dead {
            if let Some(diff) = ladder.iter().find(|m| available(m) && !is_blocked(m) && m.model != first.model) {
                return Some(diff);
            }
        }
    }
    // Tier cost rule (Dynamic Weighting): within the tier compare
    // actual cost across the listed models AND their grouped
    // copies — the cheaper one wins. When the head's group winner
    // is dearer than a different model in the tier, serve that
    // cheaper different model instead; when the copy is cheaper,
    // stay with the grouped pick below. Unknown cost (any side)
    // never invents a number: list order stands.
    // Tier cost comparison only applies to fresh (unpinned) picks:
    // a warm pin, a struggle escalation, or a keyword tier must
    // never be pulled back down by a cheaper rung.
    let tier_cost_winner = |group_winner: &ModelRef| -> Option<&'a ModelRef> {
        // Fresh picks only: never when pinned (warm pin rides),
        // and "my order" keeps the user's list order.
        if pin.is_some() || !tier_order_cheapest {
            return None;
        }
        // Ranked order first (B1b): when the server stamped this
        // tier's ranking, an earlier-ranked different model wins
        // over the group winner regardless of raw price; a
        // later-ranked one never does.
        if let Some(challenger) = ranked_pick(&|m: &ModelRef| m.model != group_winner.model) {
            let refs = ranked_refs.unwrap_or(&[]);
            let gw_pos = refs
                .iter()
                .position(|r| norm_ref_str(r) == canon_ref(group_winner));
            let ch_pos = refs
                .iter()
                .position(|r| norm_ref_str(r) == canon_ref(challenger));
            return match (gw_pos, ch_pos) {
                (Some(g), Some(c)) if c < g => Some(challenger),
                (None, Some(_)) => Some(challenger),
                _ => None,
            };
        }
        // No stamp: the class order decides before raw price.
        // A priced challenger in a strictly better class always
        // wins; same class needs a strictly cheaper price. An
        // unpriced group winner (unknown plan price) still yields
        // to a same-or-better class priced challenger.
        let gw_class = class_of(group_winner);
        let gw_cost = cost_of(costs, group_winner).filter(|c| c.is_finite() && *c >= 0.0);
        ladder
            .iter()
            .filter(|m| available(m) && !is_blocked(m) && m.model != group_winner.model)
            .filter_map(|m| {
                cost_of(costs, m)
                    .filter(|c| c.is_finite() && *c >= 0.0)
                    .map(|c| (class_of(m), c, m))
            })
            .min_by(|a, b| {
                a.0.cmp(&b.0).then_with(|| {
                    a.1.partial_cmp(&b.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
            })
            .and_then(|(c_class, c_cost, m)| {
                let wins = c_class < gw_class
                    || (c_class == gw_class
                        && gw_cost.is_none_or(|gc| c_cost < gc));
                if wins { Some(m) } else { None }
            })
    };
    let first_ref = canon_ref(first);
    let Some((group_idx, group)) = tier_groups
        .iter()
        .enumerate()
        .find(|(_, g)| g.iter().any(|r| norm_ref_str(r) == first_ref))
    else {
        // Tier head is not grouped itself. The tier cost rule
        // still applies when a later listed model is grouped: the
        // winner below is that model (its cheapest copy by cost),
        // and tier_cost_winner compares it against every other
        // listed model — so a better-ranked / better-class
        // different model (incl. the head) beats a worse grouped
        // copy, and a better grouped copy beats a worse head. Both
        // are the same comparison: ranked order when stamped,
        // else class-then-price; unknown cost keeps list order.
        if costs.is_empty() || pin.is_some() || !tier_order_cheapest {
            return Some(first);
        }
        let mut grouped_winner: Option<&ModelRef> = None;
        for g in tier_groups.iter() {
            let grefs: HashSet<String> = g.iter().map(|r| norm_ref_str(r)).collect();
            for m in ladder.iter().filter(|m| available(m) && grefs.contains(&canon_ref(m))) {
                match (grouped_winner, cost_of(costs, m)) {
                    (None, Some(_)) => grouped_winner = Some(m),
                    (Some(cur), Some(c)) => {
                        if cost_of(costs, cur).map_or(false, |cc| c < cc) {
                            grouped_winner = Some(m);
                        }
                    }
                    _ => {}
                }
            }
        }
        return match grouped_winner {
            Some(gw) => tier_cost_winner(gw).or(Some(gw)),
            None => {
                // No model in this tier is grouped: a fresh pick
                // follows the server-stamped tier ranking when
                // present (B1b — free > subscription with
                // allowance > payg, cheapest effective cost within
                // a class); otherwise class-then-price. Unknown
                // cost is never invented $0, and with no priced row
                // at all list order stands.
                if let Some(m) = ranked_pick(&|_| true) {
                    return Some(m);
                }
                match class_price_pick(&|_| true) {
                    Some(m) => {
                        // Class is primary even without a stamp: an
                        // unpriced row in a strictly better class beats
                        // the best priced row (priced row keeps its
                        // class-major win otherwise).
                        let better = ladder
                            .iter()
                            .filter(|x| available(x) && !is_blocked(x))
                            .filter(|x| class_of(x) < class_of(m))
                            .filter(|x| !matches!(cost_of(costs, x), Some(c) if c.is_finite() && c >= 0.0))
                            .next();
                        match better {
                            Some(u) => Some(u),
                            None => Some(m),
                        }
                    }
                    None => Some(first),
                }
            }
        };
    };
    // Eligible group rows in ladder order, first occurrence per ref.
    let group_refs: HashSet<String> = group.iter().map(|r| norm_ref_str(r)).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let rows: Vec<&ModelRef> = ladder
        .iter()
        .filter(|m| available(m))
        .filter(|m| {
            let r = canon_ref(m);
            group_refs.contains(&r) && seen.insert(r)
        })
        .collect();
    if rows.is_empty() {
        return Some(first);
    }
    // Per-ref weight first (`weights["provider/model"]`), then provider.
    let weight_of = |m: &ModelRef| {
        weights
            .get(&format!("{}/{}", m.provider, m.model))
            .or_else(|| weights.get(&m.provider))
            .copied()
    };
    // Blocked non-own rows never enter the weighted pick either.
    let rows: Vec<&ModelRef> = rows.into_iter().filter(|m| !is_blocked(m)).collect();
    if rows.is_empty() {
        return Some(first);
    }
    let free_set = free_ref_set(free_refs);
    // Free-first: free members not carrying an exhausted (== 0.0 or
    // non-finite) weight. A negative weight is never exhausted: it is
    // the subscription-active marker (magnitude = share, below).
    let free_rows: Vec<&ModelRef> = rows
        .iter()
        .copied()
        .filter(|m| {
            is_free_ref(m, &free_set)
                && !matches!(weight_of(m), Some(w) if !w.is_finite() || w == 0.0)
        })
        .collect();
    // Partitions, in order (Task B cost-first):
    //   free (genuinely $0, equal shares) >
    //   subscription-active (negative weight, magnitude = share) >
    //   pay-as-you-go pool (positive fresh weights, deficit RR as before).
    // An exhausted subscription stamps unsigned 0.0 and lands in the
    // payg pool (excluded while any positive weight exists; the caller
    // bans it outright via decide()'s used-up step). Unknown members
    // carry no weight: they only serve via the first-eligible fallback.
    // Last-resort partition (before free/subscription/payg choice
    // below): when any primary exists, last-resort rows are removed
    // from the weighted pool entirely; when only last-resort rows
    // carry data, run the same logic over them. tier_cost_winner,
    // the grouped-winner cost pre-scan, and ranked/class picks above
    // ignore this flag, so a genuinely cheapest last-resort provider
    // can still win actual-cost tier selection.
    let cand_shares: Vec<(&ModelRef, f64)> = if !free_rows.is_empty() {
        free_rows.iter().map(|m| (*m, 1.0)).collect()
    } else {
        let subs: Vec<(&ModelRef, f64)> = rows
            .iter()
            .copied()
            .filter_map(|m| {
                weight_of(m)
                    .filter(|w| w.is_finite() && *w < 0.0)
                    .map(|w| (m, -w))
            })
            .collect();
        if !subs.is_empty() {
            subs
        } else {
            rows.iter()
                .copied()
                .filter_map(|m| {
                    weight_of(m)
                        .filter(|w| w.is_finite() && *w > 0.0)
                        .map(|w| (m, w))
                })
                .collect()
        }
    };
    let cand_shares: Vec<(&ModelRef, f64)> = match last_resort_providers {
        Some(lr) if !lr.is_empty() => {
            let primary: Vec<(&ModelRef, f64)> = cand_shares
                .iter()
                .copied()
                .filter(|(m, _)| !lr.iter().any(|p| p == &m.provider))
                .collect();
            if primary.is_empty() {
                cand_shares
            } else {
                primary
            }
        }
        _ => cand_shares,
    };
    if cand_shares.is_empty() {
        // No eligible free member, no active subscription, and no payg
        // member with data: take the first eligible row. Used-up members
        // were already removed by the caller, so moving past the group
        // happens by itself.
        return Some(first);
    }
    // Distinct providers in ladder order (share from the provider's
    // first candidate row, per-ref first).
    let mut providers: Vec<(&str, f64)> = Vec::new();
    for (m, w) in &cand_shares {
        if !providers.iter().any(|(p, _)| *p == m.provider.as_str()) {
            providers.push((m.provider.as_str(), *w));
        }
    }
    let total: f64 = providers.iter().map(|(_, w)| w).sum();
    if !(total > 0.0) || providers.is_empty() {
        return Some(first);
    }
    // Cost-first (same model, several providers): with stamped
    // per-ref costs the cheapest provider serves until its window
    // is nearly used (headroom share < CHEAPEST_SPILL_THRESHOLD,
    // one named threshold), then the next cheapest. Equal costs
    // fall through to the deficit round-robin below (keep sharing).
    // No costs stamped (unknown plan) = today's behaviour.
    if let Some(winner_ref) = cheapest_provider_pick_at(&cand_shares, costs, switch_away) {
        if let Some(cheaper) = tier_cost_winner(winner_ref) {
            return Some(cheaper);
        }
        return Some(winner_ref);
    }
    let counter = counters
        .get(&format!("{tier_idx}.{group_idx}"))
        .copied()
        .unwrap_or(0.0);
    let mut best: Option<(&str, f64)> = None;
    for (provider, w) in &providers {
        let served_p = served
            .get(&format!("{tier_idx}.{group_idx}|{provider}"))
            .copied()
            .unwrap_or(0.0);
        let deficit = (w / total) * (counter + 1.0) - served_p;
        if best.is_none_or(|(_, b)| deficit > b) {
            best = Some((provider, deficit));
        }
    }
    let winner = best?.0;
    let grouped_pick = cand_shares
        .iter()
        .find(|(m, _)| m.provider == winner)
        .map(|(m, _)| *m)
        .or(Some(first));
    match grouped_pick {
        Some(gp) => tier_cost_winner(gp).or(Some(gp)),
        None => Some(first),
    }
}
