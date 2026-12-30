//! Within-tier ranking vectors (cost-per-task §2 + expiry §3, with overrides):
//! strict free>subscription>PAYG classes, cold-start trusted, unknown price
//! after priced, stale meter neutral, fresh zero = ban, warm pin immune,
//! 15% hysteresis, never cross tiers (this fn only ever sees one tier).

use autorouter_core_impl::ranking::{
    at_risk, clean_shrunk, is_demoted, rank_within_tier, scarcity_multiplier, BalanceProfile,
    MeterWindow, RankCandidate, RankClass, RankContext,
};

const NOW: i64 = 1_800_000_000_000;
const DAY: i64 = 86_400_000;

fn win(name: &str, remaining: f64, resets_in_ms: i64, period_ms: i64) -> MeterWindow {
    MeterWindow {
        name: name.to_string(),
        remaining,
        resets_at_ms: NOW + resets_in_ms,
        period_ms,
        cap_fraction: None,
    }
}

fn cand(
    ref_str: &str,
    ladder_pos: usize,
    class: RankClass,
    base: Option<f64>,
) -> RankCandidate {
    RankCandidate {
        ref_str: ref_str.to_string(),
        ladder_pos,
        class,
        base_cost_per_clean: base,
        eff_n: 0.0,
        eff_clean: 0.0,
        unknown_share: 0.0,
        meter_fresh: true,
        tightest_remaining: None,
        windows: Vec::new(),
        accumulates_monthly: false,
    }
}

fn ctx() -> RankContext {
    RankContext {
        tier_prior_clean: 0.75,
        incumbent_pos: None,
        now_ms: NOW,
        profile: BalanceProfile::Balanced,
    }
}

fn proven(c: &mut RankCandidate, eff_n: f64, eff_clean: f64) {
    c.eff_n = eff_n;
    c.eff_clean = eff_clean;
}

fn names(out: &[autorouter_core_impl::ranking::RankedCandidate]) -> Vec<&str> {
    out.iter().map(|r| r.ref_str.as_str()).collect()
}

#[test]
fn expiry_boost_suppressed_for_accumulating_plans_except_month_end() {
    use autorouter_core_impl::ranking::{at_risk_accumulating, at_risk_free_window, MONTH_END_WINDOW_MS};
    // Accumulating plan (Go-like): expiring weekly window alone gives
    // NO boost mid-month; only near monthly period end.
    let mut go = cand("go/g", 0, RankClass::Subscription, Some(0.0025));
    go.windows = vec![
        win("weekly", 0.50, 1 * DAY, 7 * DAY),
        win("monthly", 0.50, 20 * DAY, 30 * DAY),
    ];
    go.tightest_remaining = Some(0.50);
    go.accumulates_monthly = true;
    let a_mid = at_risk_accumulating(&go.windows, NOW);
    assert_eq!(a_mid, 0.0, "mid-month short-window expiry must not boost accumulating plan: {a_mid}");
    // Near monthly end (within MONTH_END_WINDOW_MS): unused monthly
    // allowance would be lost, so it strands like a free window.
    let mut go_end = go.clone();
    go_end.windows = vec![
        win("weekly", 0.50, 1 * DAY, 7 * DAY),
        win("monthly", 0.50, MONTH_END_WINDOW_MS / 2, 30 * DAY),
    ];
    let a_end = at_risk_accumulating(&go_end.windows, NOW);
    assert!(a_end > 0.5, "month-end unused allowance strands: {a_end}");
    assert!(a_end <= 1.0);
    // Non-accumulating plan keeps use-it-first boost for expiring windows.
    let mut free = cand("free-plan/x", 1, RankClass::Subscription, Some(0.002));
    free.windows = vec![win("weekly", 0.50, 1 * DAY, 7 * DAY)];
    free.tightest_remaining = Some(0.50);
    free.accumulates_monthly = false;
    let a_free = at_risk_free_window(&free.windows, NOW);
    assert!(a_free > 0.5, "free window expiry boosts: {a_free}");
    // Ranking: accumulating mid-month Go must NOT beat a cheaper rival
    // on expiry alone; at month end it does use-it-first.
    let mut rival = cand("go/rival", 1, RankClass::Subscription, Some(0.0020));
    rival.accumulates_monthly = true;
    rival.windows = vec![
        win("weekly", 0.90, 6 * DAY, 7 * DAY),
        win("monthly", 0.90, 25 * DAY, 30 * DAY),
    ];
    rival.tightest_remaining = Some(0.90);
    let out = rank_within_tier(&[go.clone(), rival.clone()], &ctx());
    assert_eq!(names(&out)[0], "go/rival", "mid-month: cheaper rival wins, no expiry boost: {:?}", out.iter().map(|r| (r.ref_str.clone(), r.s, r.at_risk)).collect::<Vec<_>>());
    let out_end = rank_within_tier(&[go_end, rival], &ctx());
    assert_eq!(names(&out_end)[0], "go/g", "month-end: stranding allowance used first");
    // Named constant is the single month-end threshold.
    assert_eq!(MONTH_END_WINDOW_MS, 2 * DAY);
}

#[test]
fn ranking_orders_by_cost_gate_only_pin_ttl_lives_in_decide() {
    let cheap = cand("go/cheap", 0, RankClass::Subscription, Some(0.001));
    let pricey = cand("go/pricey", 1, RankClass::Subscription, Some(0.010));
    let out = rank_within_tier(&[cheap, pricey], &ctx());
    assert_eq!(names(&out)[0], "go/cheap", "ranking has no pin stickiness");
}

#[test]
fn ex1_free_subscription_payg_strict_classes() {
    // Design Ex1 numbers: F free $0; G Go $0.0012 base x1.33 att/clean;
    // P PAYG $0.012 x1.25. Override 1: PAYG gets NO residual share.
    let g = cand("go/g", 1, RankClass::Subscription, Some(0.0012 * 1.33));
    let p = cand("payg/p", 2, RankClass::Payg, Some(0.012 * 1.25));
    let f = cand("free/f", 0, RankClass::Free, Some(0.0));
    let out = rank_within_tier(&[g, p, f], &ctx());
    assert_eq!(names(&out), vec!["free/f", "go/g", "payg/p"]);
    assert!((out[0].ecpc.unwrap() - 0.0).abs() < 1e-12);
    assert!((out[1].ecpc.unwrap() - 0.001596).abs() < 1e-9, "G ecpc {:?}", out[1].ecpc);
    assert!((out[2].ecpc.unwrap() - 0.015).abs() < 1e-9);
    assert_eq!(out[0].share, 1.0);
    assert_eq!(out[1].share, 0.0, "free eligible => subscription gets no share");
    assert_eq!(out[2].share, 0.0, "PAYG last: no residual share (override 1)");
    assert!(out.iter().all(|r| r.gate_pass));
}

#[test]
fn payg_never_shares_even_when_cheapest_while_subscription_eligible() {
    let sub = cand("go/s", 0, RankClass::Subscription, Some(0.005));
    let payg = cand("payg/p", 1, RankClass::Payg, Some(0.0001));
    let out = rank_within_tier(&[payg, sub], &ctx());
    assert_eq!(names(&out), vec!["go/s", "payg/p"]);
    assert_eq!(out[0].share, 1.0);
    assert_eq!(out[1].share, 0.0);
}

#[test]
fn ex2_expiring_claude_beats_go_late_week_and_loses_early() {
    // Late week (expiry Ex2): Claude R_week=.50, 1d to reset => A=.714,
    // s_exp=.357; base .0020x1.25=.0025 => ~$0.00090/clean. Go deferrable s=1.
    let mut claude = cand("claude/sonnet", 1, RankClass::Subscription, Some(0.0020 * 1.25));
    claude.windows = vec![win("weekly", 0.50, DAY, 7 * DAY)];
    claude.tightest_remaining = Some(0.50);
    let mut go = cand("go/g", 0, RankClass::Subscription, Some(0.0012 * 1.19));
    go.windows = vec![
        win("weekly", 0.50, 5 * DAY, 7 * DAY),
        win("monthly", 0.60, 20 * DAY, 30 * DAY),
    ];
    go.tightest_remaining = Some(0.50);
    let out = rank_within_tier(&[go.clone(), claude.clone()], &ctx());
    assert_eq!(names(&out)[0], "claude/sonnet", "expiring allowance wins late week");
    assert!((out[0].at_risk - 0.7142857).abs() < 1e-6, "A={}", out[0].at_risk);
    assert!((out[0].s - 0.3571429).abs() < 1e-6, "s={}", out[0].s);
    assert!((out[0].ecpc.unwrap() - 0.0008929).abs() < 1e-6, "ecpc={:?}", out[0].ecpc);
    assert!(out[0].reason.contains("expiring"), "reason={}", out[0].reason);
    assert!((out[1].ecpc.unwrap() - 0.001428).abs() < 1e-9);

    // Early week: Claude R=1.00, 6.96d left => A~.006, s~.995 => Go wins.
    let mut early = claude.clone();
    early.windows = vec![win("weekly", 1.00, (6.96 * DAY as f64) as i64, 7 * DAY)];
    early.tightest_remaining = Some(1.00);
    let out2 = rank_within_tier(&[early, go], &ctx());
    assert_eq!(names(&out2)[0], "go/g", "early week: deferrable Go wins");
}

#[test]
fn ex3_scarce_but_stranding_go() {
    // Expiry Ex3: R_m=.30 (2d left), R_w=.20 => A_pace=.778 binds over
    // A_cap=.667. s_exp=.30, s_scarce=1+2(.25-.20)=1.10, s=.33.
    let mut go = cand("go/g", 0, RankClass::Subscription, Some(0.0012 * 1.33));
    go.windows = vec![
        win("weekly", 0.20, 2 * DAY, 7 * DAY),
        win("monthly", 0.30, 2 * DAY, 30 * DAY),
    ];
    go.tightest_remaining = Some(0.20);
    let mut rival = cand("go/r", 1, RankClass::Subscription, Some(0.0012 * 1.19));
    rival.windows = vec![win("monthly", 0.90, 25 * DAY, 30 * DAY)];
    rival.tightest_remaining = Some(0.90);
    let out = rank_within_tier(&[rival, go], &ctx());
    assert_eq!(names(&out)[0], "go/g");
    assert!((out[0].at_risk - 0.7777778).abs() < 1e-6, "A={}", out[0].at_risk);
    assert!((out[0].s - 0.33).abs() < 1e-9, "s={}", out[0].s);
    assert!((out[0].ecpc.unwrap() - 0.00052668).abs() < 1e-9, "ecpc={:?}", out[0].ecpc);
    assert!(out[0].reason.contains("scarce"), "reason={}", out[0].reason);
}

#[test]
fn cold_cheapest_wins_straight_away() {
    // Override 2: eff_n=4, shrunk .67 (<.70) is trusted cold, competes on
    // predicted cost — NOT trial-only as in the original design Ex3.
    let mut proven_c = cand("go/proven", 0, RankClass::Subscription, Some(0.005));
    proven(&mut proven_c, 100.0, 85.0);
    let mut cold = cand("go/cold", 1, RankClass::Subscription, Some(0.001));
    proven(&mut cold, 4.0, 1.0);
    let out = rank_within_tier(&[proven_c, cold], &ctx());
    assert_eq!(names(&out)[0], "go/cold");
    assert!(out[0].gate_pass);
    assert!(out[0].reason.contains("cold"), "reason={}", out[0].reason);
    assert!(out[0].share > out[1].share);
}

#[test]
fn demotion_only_at_eff_n_10_with_bad_shrunk_rate() {
    // One-function thresholds (override 2).
    assert!(!is_demoted(0.60, 9.0, 0.90), "cold <10 never demoted");
    assert!(is_demoted(0.60, 10.0, 0.90), "<0.70 at eff_n>=10 demotes");
    assert!(is_demoted(0.75, 50.0, 0.90), ">10pts below best demotes");
    assert!(!is_demoted(0.80, 50.0, 0.90), "0.80 vs best .90 passes");
    assert!(!is_demoted(0.95, 50.0, 0.90));
    // Shrunk rate: (eff_clean + K*prior)/(eff_n+K), K=20.
    assert!((clean_shrunk(1.0, 4.0, 0.75) - 16.0 / 24.0).abs() < 1e-12);

    let mut best = cand("go/best", 0, RankClass::Subscription, Some(0.004));
    proven(&mut best, 200.0, 190.0);
    let mut bad = cand("go/bad", 1, RankClass::Subscription, Some(0.0001));
    proven(&mut bad, 50.0, 25.0);
    let mut margin = cand("go/margin", 2, RankClass::Subscription, Some(0.0002));
    proven(&mut margin, 100.0, 75.0);
    let out = rank_within_tier(&[bad, margin, best], &ctx());
    assert_eq!(names(&out)[0], "go/best");
    let bad_r = out.iter().find(|r| r.ref_str == "go/bad").unwrap();
    let margin_r = out.iter().find(|r| r.ref_str == "go/margin").unwrap();
    assert!(!bad_r.gate_pass && bad_r.demoted && bad_r.share == 0.0);
    assert!(!margin_r.gate_pass && margin_r.demoted && margin_r.share == 0.0);
    assert!(bad_r.reason.contains("demoted"), "reason={}", bad_r.reason);
}

#[test]
fn stale_meter_is_neutral_and_never_banned() {
    let mut stale = cand("go/stale", 0, RankClass::Subscription, Some(0.001));
    stale.meter_fresh = false;
    stale.tightest_remaining = Some(0.0);
    stale.windows = vec![win("weekly", 0.0, DAY, 7 * DAY)];
    let mut fresh = cand("go/fresh", 1, RankClass::Subscription, Some(0.002));
    fresh.windows = vec![win("weekly", 0.50, 5 * DAY, 7 * DAY)];
    fresh.tightest_remaining = Some(0.50);
    let out = rank_within_tier(&[fresh, stale], &ctx());
    let s = out.iter().find(|r| r.ref_str == "go/stale").unwrap();
    assert!(!s.banned && s.gate_pass && s.share > 0.0);
    assert_eq!(s.s, 1.0);
    assert_eq!(names(&out)[0], "go/stale");
}

#[test]
fn zero_remaining_fresh_meter_bans() {
    let mut dead = cand("go/dead", 0, RankClass::Subscription, Some(0.0001));
    dead.windows = vec![win("weekly", 0.0, DAY, 7 * DAY)];
    dead.tightest_remaining = Some(0.0);
    let alive = cand("go/alive", 1, RankClass::Subscription, Some(0.005));
    let out = rank_within_tier(&[dead, alive], &ctx());
    assert_eq!(names(&out), vec!["go/alive", "go/dead"]);
    assert!(out[1].banned && !out[1].gate_pass && out[1].share == 0.0);
    assert!(out[1].reason.contains("banned"), "reason={}", out[1].reason);
    assert_eq!(out[0].share, 1.0);
}

#[test]
fn demoted_row_is_not_immune_in_ranking_pin_lives_in_decide() {
    let mut cand_row = cand("go/cand", 1, RankClass::Subscription, Some(0.010));
    proven(&mut cand_row, 100.0, 40.0);
    let free = cand("free/f", 0, RankClass::Free, Some(0.0));
    let out = rank_within_tier(&[free, cand_row], &ctx());
    assert_eq!(names(&out)[0], "free/f", "free class wins; no ranking pin immunity");
}

#[test]
fn no_pass_falls_back_to_ladder_order() {
    let mut a = cand("go/a", 0, RankClass::Subscription, Some(0.001));
    proven(&mut a, 50.0, 20.0);
    let mut b = cand("go/b", 1, RankClass::Subscription, Some(0.0001));
    proven(&mut b, 50.0, 25.0);
    let out = rank_within_tier(&[b, a], &ctx());
    assert_eq!(names(&out), vec!["go/a", "go/b"], "no pass => ladder, not ECPC");
    assert!(out.iter().all(|r| !r.gate_pass && r.share == 0.0));
}

#[test]
fn unknown_price_ranks_after_priced_in_its_class() {
    let unknown = cand("go/unknown", 0, RankClass::Subscription, None);
    let mut priced = cand("go/priced", 1, RankClass::Subscription, Some(0.010));
    proven(&mut priced, 100.0, 90.0);
    let out = rank_within_tier(&[unknown, priced], &ctx());
    assert_eq!(names(&out), vec!["go/priced", "go/unknown"]);
    assert_eq!(out[0].ecpc, Some(0.010));
    assert_eq!(out[1].ecpc, None, "unknown price is never treated as free/$0");
    assert_eq!(out[1].share, 0.0);
    assert!(out[1].reason.contains("unknown price"), "reason={}", out[1].reason);
}

#[test]
fn hysteresis_incumbent_keeps_top_within_15_percent() {
    let incumbent = cand("go/inc", 0, RankClass::Subscription, Some(0.0100));
    let mut c = ctx();
    c.incumbent_pos = Some(0);
    // Challenger only 8% cheaper (>0.85x): incumbent keeps top.
    let chal = cand("go/chal", 1, RankClass::Subscription, Some(0.0092));
    let out = rank_within_tier(&[chal, incumbent.clone()], &c);
    assert_eq!(names(&out)[0], "go/inc", "within 15% deadband incumbent stays");
    // Challenger 20% cheaper (<0.85x): challenger takes top.
    let chal2 = cand("go/chal", 1, RankClass::Subscription, Some(0.0080));
    let out2 = rank_within_tier(&[chal2, incumbent], &c);
    assert_eq!(names(&out2)[0], "go/chal", "beyond 15% deadband challenger wins");
    assert!(out2[0].share > out2[1].share);
}

#[test]
fn shares_capped_4_to_1_within_class() {
    let cheap = cand("go/cheap", 0, RankClass::Subscription, Some(0.001));
    let dear = cand("go/dear", 1, RankClass::Subscription, Some(0.010));
    let out = rank_within_tier(&[dear, cheap], &ctx());
    assert!((out[0].share - 0.8).abs() < 1e-9, "share={}", out[0].share);
    assert!((out[1].share - 0.2).abs() < 1e-9, "share={}", out[1].share);
}

// --- Review probes 1-10: failing vectors first (RED before fix) ---

fn cap_win(name: &str, remaining: f64, resets_in_ms: i64, period_ms: i64, f: f64) -> MeterWindow {
    MeterWindow {
        name: name.to_string(),
        remaining,
        resets_at_ms: NOW + resets_in_ms,
        period_ms,
        cap_fraction: Some(f),
    }
}

fn assert_share_invariants(out: &[autorouter_core_impl::ranking::RankedCandidate]) {
    assert!(
        out.iter().all(|r| r.share.is_finite()),
        "shares must be finite: {:?}",
        out.iter().map(|r| r.share).collect::<Vec<_>>()
    );
    let total: f64 = out.iter().map(|r| r.share).sum();
    if out.iter().any(|r| r.gate_pass) {
        assert!(
            (total - 1.0).abs() < 1e-9,
            "eligible shares must sum to 1, got {}",
            total
        );
    }
}

#[test]
fn f1_mixed_zero_and_priced_shares_finite_sum_one() {
    // $0 beside priced beside $0.001: weights capped 4:1 via eps, never inf/NaN.
    let zero = cand("go/zero", 0, RankClass::Subscription, Some(0.0));
    let tiny = cand("go/tiny", 1, RankClass::Subscription, Some(0.001));
    let out = rank_within_tier(&[zero, tiny], &ctx());
    assert_share_invariants(&out);
    assert_eq!(names(&out)[0], "go/zero");
    assert!(out.iter().all(|r| r.share >= 0.0 && r.share <= 1.0));

    // Three-way: free $0 plus two priced sub rows (no free class row).
    let z = cand("s/z", 0, RankClass::Subscription, Some(0.0));
    let t = cand("s/t", 1, RankClass::Subscription, Some(0.001));
    let d = cand("s/d", 2, RankClass::Subscription, Some(0.010));
    let out = rank_within_tier(&[z, t, d], &ctx());
    assert_share_invariants(&out);
}

#[test]
fn f2_nan_negative_inf_base_is_unknown_never_free() {
    for bad in [f64::NAN, -5.0, f64::INFINITY, f64::NEG_INFINITY] {
        let bad_c = cand("go/bad", 0, RankClass::Subscription, Some(bad));
        let ok = cand("go/ok", 1, RankClass::Subscription, Some(0.010));
        let out = rank_within_tier(&[bad_c, ok], &ctx());
        let bad_r = out.iter().find(|r| r.ref_str == "go/bad").unwrap();
        assert_eq!(bad_r.ecpc, None, "base {} must be unknown price", bad);
        assert_eq!(names(&out)[0], "go/ok", "base {} must not win as free", bad);
        assert_share_invariants(&out);
    }
    // scarcity_multiplier: NaN a_risk must not propagate NaN s.
    let s = scarcity_multiplier(RankClass::Subscription, true, Some(0.5), f64::NAN);
    assert!(s.is_finite() && s > 0.0, "s={}", s);
}

#[test]
fn f3_unknown_subscription_beats_priced_payg() {
    let unk_sub = cand("go/unknown-sub", 0, RankClass::Subscription, None);
    let payg = cand("payg/p", 1, RankClass::Payg, Some(0.0001));
    let out = rank_within_tier(&[payg, unk_sub], &ctx());
    assert_eq!(names(&out), vec!["go/unknown-sub", "payg/p"]);
    assert_eq!(out[1].share, 0.0, "PAYG gets no share while subscription eligible");
    // Only unknown-price rows in top eligible class: equal split inside class.
    assert!((out[0].share - 1.0).abs() < 1e-9, "share={}", out[0].share);
    assert_share_invariants(&out);
}

#[test]
fn f3b_two_unknown_subscriptions_split_equally() {
    let a = cand("go/a", 0, RankClass::Subscription, None);
    let b = cand("go/b", 1, RankClass::Subscription, None);
    let payg = cand("payg/p", 2, RankClass::Payg, Some(0.001));
    let out = rank_within_tier(&[payg, a, b], &ctx());
    assert_eq!(names(&out)[0], "go/a");
    assert!((out[0].share - 0.5).abs() < 1e-9, "share={}", out[0].share);
    assert!((out[1].share - 0.5).abs() < 1e-9, "share={}", out[1].share);
    assert_eq!(out[2].share, 0.0);
}

#[test]
fn f4_banned_row_does_not_set_demotion_bar() {
    // Banned historical star must not demote a good-enough candidate.
    let mut banned_star = cand("go/banned-star", 0, RankClass::Subscription, Some(0.001));
    proven(&mut banned_star, 200.0, 190.0);
    banned_star.tightest_remaining = Some(0.0);
    let mut good = cand("go/good", 1, RankClass::Subscription, Some(0.005));
    proven(&mut good, 11.0, 8.0); // shrunk ~0.738 >= 0.70, but < best-0.10 if banned counts
    let mut other = cand("go/other", 2, RankClass::Subscription, Some(0.006));
    proven(&mut other, 11.0, 8.0);
    let out = rank_within_tier(&[banned_star, good, other], &ctx());
    let good_r = out.iter().find(|r| r.ref_str == "go/good").unwrap();
    assert!(good_r.gate_pass && !good_r.demoted, "banned row set the bar: {:?}", good_r);
    assert_share_invariants(&out);
}

#[test]
fn f5_hysteresis_holds_shares_and_says_so() {
    let mut inc = cand("go/inc", 0, RankClass::Subscription, Some(0.0100));
    proven(&mut inc, 100.0, 90.0);
    let mut chal = cand("go/chal", 1, RankClass::Subscription, Some(0.0092));
    proven(&mut chal, 100.0, 90.0);
    let mut c = ctx();
    c.incumbent_pos = Some(0);
    let out = rank_within_tier(&[chal, inc], &c);
    assert_eq!(names(&out)[0], "go/inc");
    let inc_r = out.iter().find(|r| r.ref_str == "go/inc").unwrap();
    let chal_r = out.iter().find(|r| r.ref_str == "go/chal").unwrap();
    assert!(
        inc_r.share >= chal_r.share,
        "hysteresis must hold shares: inc={} chal={}",
        inc_r.share,
        chal_r.share
    );
    assert!(inc_r.reason.contains("hysteresis"), "reason={}", inc_r.reason);
    assert_share_invariants(&out);
}

#[test]
fn f6_expired_reset_and_impossible_cap_fraction() {
    // Expired reset => no expiry urgency.
    let past = vec![win("weekly", 0.9, -5 * DAY, 7 * DAY)];
    assert_eq!(at_risk(&past, NOW), 0.0);
    // cap_fraction must be in (0,1]: f=2.0 rejected (capacity term skipped).
    let wins = vec![
        cap_win("weekly", 1.0, 6 * DAY, 7 * DAY, 2.0),
        cap_win("monthly", 1.0, 20 * DAY, 30 * DAY, 1.0),
    ];
    // pace term also applies; compare against same windows with f=1.0 accepted:
    // with f=2.0 the capacity term must behave as if cap unknown.
    let wins_none = vec![
        win("weekly", 1.0, 6 * DAY, 7 * DAY),
        win("monthly", 1.0, 20 * DAY, 30 * DAY),
    ];
    assert_eq!(at_risk(&wins, NOW), at_risk(&wins_none, NOW));
    // Tie: plain weekly preferred over weekly-sonnet for longest pick.
    let tie = vec![
        cap_win("weekly-sonnet", 0.2, 6 * DAY, 7 * DAY, 1.0),
        cap_win("weekly", 0.8, 6 * DAY, 7 * DAY, 1.0),
    ];
    // Plain weekly picked: R_long=0.8, capacity from sonnet window
    // (rem 0.2, f=1) => A_cap=(0.8-0.2)/0.8=0.75. If sonnet were
    // picked instead A would be 0. So 0.75 proves the tie-break.
    assert!((at_risk(&tie, NOW) - 0.75).abs() < 1e-9, "A={}", at_risk(&tie, NOW));
}

#[test]
fn f7_failover_reports_real_ban_demote_and_sanitized_ecpc() {
    let mut dead = cand("go/dead", 0, RankClass::Subscription, Some(0.001));
    dead.tightest_remaining = Some(0.0);
    dead.windows = vec![win("weekly", 0.0, DAY, 7 * DAY)];
    let mut bad = cand("go/bad", 1, RankClass::Subscription, Some(f64::NAN));
    proven(&mut bad, 50.0, 20.0);
    let mut c = ctx();
    c.profile = BalanceProfile::FailoverAccount;
    let out = rank_within_tier(&[bad, dead], &c);
    assert_eq!(names(&out), vec!["go/dead", "go/bad"], "ladder order untouched");
    let dead_r = out.iter().find(|r| r.ref_str == "go/dead").unwrap();
    assert!(dead_r.banned && !dead_r.gate_pass, "failover must still report ban");
    let bad_r = out.iter().find(|r| r.ref_str == "go/bad").unwrap();
    assert_eq!(bad_r.ecpc, None, "NaN base sanitized in failover too");
    assert!(bad_r.demoted && !bad_r.gate_pass, "failover must still report demotion");
}

#[test]
fn f8_clean_shrunk_clamps_clean_to_n() {
    let v = clean_shrunk(27.0, 10.0, 0.75); // would be 1.357 unclamped
    assert!(v <= 1.0 && v.is_finite(), "shrunk={}", v);
    assert!((v - (10.0 + 20.0 * 0.75) / 30.0).abs() < 1e-12, "shrunk={}", v);
}

#[test]
fn f9_unknown_share_does_not_gate() {
    // Carried for display only (override 2): high unknown_share never demotes.
    let mut hot = cand("go/hot", 0, RankClass::Subscription, Some(0.001));
    hot.unknown_share = 0.99;
    proven(&mut hot, 5.0, 5.0);
    let other = cand("go/other", 1, RankClass::Subscription, Some(0.005));
    let out = rank_within_tier(&[hot, other], &ctx());
    let hot_r = out.iter().find(|r| r.ref_str == "go/hot").unwrap();
    assert!(hot_r.gate_pass && hot_r.share > 0.0, "unknown_share gated: {:?}", hot_r);
}

#[test]
fn f10_share_invariants_across_scenarios() {
    // Mixed class scenario.
    let free = cand("free/f", 0, RankClass::Free, Some(0.0));
    let sub = cand("go/s", 1, RankClass::Subscription, Some(0.001));
    let payg = cand("payg/p", 2, RankClass::Payg, Some(0.001));
    assert_share_invariants(&rank_within_tier(&[payg, sub, free], &ctx()));
    // All priced sub.
    let a = cand("s/a", 0, RankClass::Subscription, Some(0.0));
    let b = cand("s/b", 1, RankClass::Subscription, Some(0.002));
    assert_share_invariants(&rank_within_tier(&[a, b], &ctx()));
    // All unknown sub + priced PAYG.
    let u = cand("s/u", 0, RankClass::Subscription, None);
    let p = cand("p/p", 1, RankClass::Payg, Some(0.001));
    assert_share_invariants(&rank_within_tier(&[u, p], &ctx()));
}
