use crate::decide::Mechanical;

/// Default struggle threshold when the caller supplies none (or a
/// non-finite one). 0.35 is the original auto-router's calibrated
/// value and matches `RouterCfg::default()`; keep the two in sync.
/// Mechanical signals below decide on their own.
pub const DEFAULT_STRUGGLE_THRESHOLD: f64 = 0.35;

/// Mechanical evidence, or JEV struggle noul >= threshold backed by >= 1
/// failure. The Jev leg is an OR-branch only: a score alone NEVER
/// escalates (fail_count >= 1 required), and mechanical legs fire
/// regardless of the score. `threshold` is the caller's configured
/// value; absent or non-finite falls back to 0.35.
pub fn struggle_escalates(struggle_noul: f64, m: &Mechanical, threshold: Option<f64>) -> bool {
    let threshold = threshold
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_STRUGGLE_THRESHOLD);
    m.repeat_count >= 3
        || m.graded_repeat_count >= 3
        || m.fail_count >= 3
        || m.edit_fail_loop
        || (struggle_noul >= threshold && m.fail_count >= 1)
}
