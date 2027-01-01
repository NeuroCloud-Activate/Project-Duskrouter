//! Allowance snapshot math (Task 3, spec §5): pure JSON in/out, no I/O,
//! no clock reads — `now_ms` is always supplied by the caller. Mirrors the
//! JS source of truth (`allowance.mjs`: `tightestRemaining`, `isFresh`,
//! `isExhausted`, `weightFor`, `isFreeRef`, `parseGoUsage`,
//! `parseAllowanceDoc`, `applyUsageEntry`, `envVarForProvider`).

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

/// Two poll intervals (2 × 120 s): a snapshot older than this is unknown.
pub const FRESH_WINDOW_MS: i64 = 240_000;

fn clamp01(v: f64) -> f64 {
    v.clamp(0.0, 1.0)
}

fn finite_f64(v: &Value) -> Option<f64> {
    v.as_f64().filter(|x| x.is_finite())
}

fn plain_obj(v: &Value) -> Option<&Map<String, Value>> {
    v.as_object()
}

// --- civil date conversion (no chrono in this crate) ---

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z_in: i64) -> (i64, u32, u32) {
    let z = z_in + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn two_digits(b: &[u8], i: usize) -> Option<i64> {
    let hi = *b.get(i)?;
    let lo = *b.get(i + 1)?;
    if hi.is_ascii_digit() && lo.is_ascii_digit() {
        Some(((hi - b'0') as i64) * 10 + (lo - b'0') as i64)
    } else {
        None
    }
}

/// Parse an ISO-8601-ish timestamp to epoch ms. Accepts
/// `YYYY-MM-DD[('T'|' '|'t')HH[:MM[:SS[.frac]]]][Z|±HH[:MM]|±HHMM|±HH]`.
/// A zone-less datetime is treated as UTC: this crate is pure and has no
/// local-timezone source, and real allowance timestamps carry `Z`.
fn parse_iso_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 10 {
        return None;
    }
    let year: i64 = {
        let mut v: i64 = 0;
        for &c in &b[0..4] {
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + (c - b'0') as i64;
        }
        v
    };
    if b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let month = two_digits(b, 5)?;
    let day = two_digits(b, 8)?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let mut idx = 10usize;
    let mut time_ms: i64 = 0;
    if idx < b.len() && matches!(b[idx], b'T' | b't' | b' ') {
        idx += 1;
        let hh = two_digits(b, idx)?;
        idx += 2;
        let (mut mm, mut ss, mut frac_ms) = (0i64, 0i64, 0i64);
        if idx < b.len() && b[idx] == b':' {
            mm = two_digits(b, idx + 1)?;
            idx += 3;
            if idx < b.len() && b[idx] == b':' {
                ss = two_digits(b, idx + 1)?;
                idx += 3;
                if idx < b.len() && b[idx] == b'.' {
                    idx += 1;
                    let start = idx;
                    let mut digits = String::new();
                    while idx < b.len() && b[idx].is_ascii_digit() {
                        digits.push(b[idx] as char);
                        idx += 1;
                    }
                    if idx == start {
                        return None;
                    }
                    while digits.len() < 3 {
                        digits.push('0');
                    }
                    frac_ms = digits[..3].parse().ok()?;
                }
            }
        }
        if hh > 23 || mm > 59 || ss > 59 {
            return None;
        }
        time_ms = ((hh * 60 + mm) * 60 + ss) * 1000 + frac_ms;
    }
    let mut offset_min: i64 = 0;
    if idx < b.len() {
        match b[idx] {
            b'Z' | b'z' => idx += 1,
            b'+' | b'-' => {
                let sign: i64 = if b[idx] == b'-' { -1 } else { 1 };
                idx += 1;
                let oh = two_digits(b, idx)?;
                idx += 2;
                let mut om: i64 = 0;
                if idx < b.len() && b[idx] == b':' {
                    om = two_digits(b, idx + 1)?;
                    idx += 3;
                } else if idx + 1 < b.len() {
                    om = two_digits(b, idx)?;
                    idx += 2;
                }
                if oh > 23 || om > 59 {
                    return None;
                }
                offset_min = sign * (oh * 60 + om);
            }
            _ => return None,
        }
    }
    if idx != b.len() {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400_000 + time_ms - offset_min * 60_000)
}

fn format_iso_ms(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        (rem % 3_600_000) / 60_000,
        (rem % 60_000) / 1000,
        rem % 1000
    )
}

fn to_ms(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else {
                let f = n.as_f64()?;
                if f.is_finite() && f.abs() <= 9.0e15 {
                    Some(f as i64)
                } else {
                    None
                }
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                parse_iso_ms(t)
            }
        }
        _ => None,
    }
}

fn min_window_remaining(map: &Map<String, Value>) -> Option<f64> {
    let mut min: Option<f64> = None;
    for v in map.values() {
        if let Some(f) = finite_f64(v) {
            let c = clamp01(f);
            if min.is_none_or(|m| c < m) {
                min = Some(c);
            }
        }
    }
    min
}

/// Tightest (minimum, clamped to [0,1]) remaining fraction for a usage
/// entry: an explicit finite `tightestRemaining` field wins (JS
/// `entryTightest`), else the min over `remaining` windows. A bare
/// remaining-windows map is also accepted. `None` when no window has data.
pub fn tightest_remaining(entry: &Value) -> Option<f64> {
    let obj = plain_obj(entry)?;
    if obj.contains_key("tightestRemaining") || obj.contains_key("remaining") {
        if let Some(t) = obj.get("tightestRemaining").and_then(finite_f64) {
            return Some(clamp01(t));
        }
        return obj.get("remaining").and_then(plain_obj).and_then(min_window_remaining);
    }
    min_window_remaining(obj)
}

/// Fresh iff `fetchedAt` is within `FRESH_WINDOW_MS` of `now_ms` and
/// `resetsAt` (when parseable) is still in the future. A future
/// `fetchedAt` (clock skew) counts as fresh, mirroring the JS.
pub fn is_fresh(entry: &Value, now_ms: i64) -> bool {
    let Some(obj) = plain_obj(entry) else { return false };
    let Some(fetched) = obj.get("fetchedAt").and_then(to_ms) else {
        return false;
    };
    if now_ms.saturating_sub(fetched) > FRESH_WINDOW_MS {
        return false;
    }
    if let Some(resets) = obj.get("resetsAt").and_then(to_ms) {
        if now_ms >= resets {
            return false;
        }
    }
    true
}

/// Exhaustion is a fresh-snapshot predicate only: fresh AND (status is
/// `exhausted`/`rate_limited` OR tightest remaining <= 0). Stale data is
/// unknown, never exhausted.
pub fn is_exhausted(entry: &Value, now_ms: i64) -> bool {
    if !is_fresh(entry, now_ms) {
        return false;
    }
    let status = entry.get("status").and_then(Value::as_str);
    if status == Some("exhausted") || status == Some("rate_limited") {
        return true;
    }
    tightest_remaining(entry).is_some_and(|t| t <= 0.0)
}

fn positive_scale(v: Option<&Value>) -> Option<f64> {
    v.and_then(finite_f64).filter(|x| *x > 0.0)
}

/// Plan scale chain: `providers[id].planScale` (finite > 0), else the usage
/// entry's copied `planScale`, else 1.0. A bare providers subtree passed as
/// `doc` is also accepted (no `providers`/`usage` keys at top level).
pub fn plan_scale_for(doc: &Value, provider: &str) -> f64 {
    let Some(obj) = plain_obj(doc) else { return 1.0 };
    let entry_scale = |section: &str| {
        positive_scale(
            obj.get(section)
                .and_then(plain_obj)
                .and_then(|m| m.get(provider))
                .and_then(|e| e.get("planScale")),
        )
    };
    if obj.contains_key("providers") || obj.contains_key("usage") {
        if let Some(s) = entry_scale("providers") {
            return s;
        }
        if let Some(s) = entry_scale("usage") {
            return s;
        }
        return 1.0;
    }
    positive_scale(obj.get(provider).and_then(|e| e.get("planScale"))).unwrap_or(1.0)
}

/// Fresh ? tightest × plan_scale : unknown (`None`). A non-finite or
/// non-positive scale falls back to 1.0 so a bad scale can never zero a
/// non-exhausted account's weight (the chain itself lives in
/// `plan_scale_for`).
pub fn weight_for(entry: &Value, plan_scale: f64, now_ms: i64) -> Option<f64> {
    if !is_fresh(entry, now_ms) {
        return None;
    }
    let scale = if plan_scale.is_finite() && plan_scale > 0.0 { plan_scale } else { 1.0 };
    tightest_remaining(entry).map(|t| t * scale)
}

/// Named Go plan for a provider: `providers[id].plan` when it is exactly
/// "go", "go-plus", or "go-teams" (trimmed, lowercased). Absent, "custom",
/// or anything else means today's behaviour (tightest x planScale).
pub fn go_plan(doc: &Value, provider: &str) -> Option<String> {
    let raw = doc
        .get("providers")
        .and_then(plain_obj)
        .and_then(|m| m.get(provider))
        .and_then(|e| e.get("plan"))
        .and_then(Value::as_str)?;
    let p = raw.trim().to_lowercase();
    match p.as_str() {
        "go" | "go-plus" | "go-teams" => Some(p),
        _ => None,
    }
}

fn limits_models(limits: &Value) -> Option<&Map<String, Value>> {
    limits
        .get("models")
        .and_then(plain_obj)
        .or_else(|| plain_obj(limits))
}

/// Per-model plan factor `M(plan, model) / M("go", model)` from the Go
/// limits cache (`{models: {id: {"go"|"go-plus"|"go-teams": monthly}}}`).
/// Unlisted model, missing data, or no limits yet: fallback 1 / 4 / 1.1
/// for go / go-plus / go-teams (and 1.0 for any unnamed plan).
pub fn go_plan_factor(plan: &str, model: &str, limits: Option<&Value>) -> f64 {
    let fallback = match plan {
        "go-plus" => 4.0,
        "go-teams" => 1.1,
        _ => 1.0,
    };
    if plan == "go" {
        return 1.0;
    }
    if !matches!(plan, "go-plus" | "go-teams") {
        return 1.0;
    }
    let Some(map) = limits.and_then(limits_models) else {
        return fallback;
    };
    let Some(entry) = map.get(model).and_then(plain_obj) else {
        return fallback;
    };
    let (Some(plan_v), Some(go_v)) = (
        entry.get(plan).and_then(go_to_number),
        entry.get("go").and_then(go_to_number),
    ) else {
        return fallback;
    };
    if plan_v > 0.0 && go_v > 0.0 {
        plan_v / go_v
    } else {
        fallback
    }
}

/// Headroom for a named-plan Go account: the tightest (minimum,
/// clamped to [0,1]) remaining fraction over the usage entry's named
/// remaining windows (absent/non-finite windows ignored; `None` when
/// none carry data). No per-window scaling.
pub fn go_headroom(entry: &Value) -> Option<f64> {
    let remaining = entry.get("remaining").and_then(plain_obj)?;
    let mut head: Option<f64> = None;
    for key in ["5h", "weekly", "monthly"] {
        if let Some(f) = remaining.get(key).and_then(finite_f64) {
            let c = clamp01(f);
            head = Some(match head {
                None => c,
                Some(h) => h.min(c),
            });
        }
    }
    head
}

/// One window's reset time (epoch ms): `windows[name].resetsAtMs`
/// (number) or `resetsAt` (ISO/number), else entry-level `resetsAt`
/// for the single-window shape. Past/unparsable = no usable reset.
fn window_reset_ms(entry: &Value, name: &str) -> Option<i64> {
    let w = entry.get("windows").and_then(plain_obj).and_then(|m| m.get(name));
    let v = w
        .and_then(|wv| wv.get("resetsAtMs").or_else(|| wv.get("resetsAt")))
        .or_else(|| entry.get("resetsAt"));
    v.and_then(to_ms)
}

/// Month-end window for accumulating plans: only inside the final
/// 2 days of the monthly period does unused monthly allowance
/// earn the use-it-first boost. Single named threshold.
pub const MONTH_END_WINDOW_MS_CORE: i64 = 2 * 86_400_000;

/// Does this entry's monthly window reset inside the month-end
/// window? (Accumulating plans only.)
pub fn in_month_end_window(entry: &Value, now_ms: i64) -> bool {
    window_reset_ms(entry, "monthly")
        .is_some_and(|r| r > now_ms && r - now_ms <= MONTH_END_WINDOW_MS_CORE)
}

/// Expiry boost factor (1.0 = none, up to 2.0) for one usage entry.
/// Plans WITHOUT an accumulated monthly limit earn use-it-before-reset
/// from any expiring window. Plans WITH one earn it only inside the
/// month-end window. Stale entries get 1.0 (neutral).
pub fn plan_expiry_boost(entry: &Value, now_ms: i64, accumulates_monthly: bool) -> f64 {
    if !is_fresh(entry, now_ms) {
        return 1.0;
    }
    if accumulates_monthly && !in_month_end_window(entry, now_ms) {
        return 1.0;
    }
    let plain = tightest_remaining(entry).unwrap_or(0.0);
    if plain <= 0.0 {
        return 1.0;
    }
    let boosted = balanced_headroom_weight(entry, now_ms).unwrap_or(plain);
    (boosted / plain).clamp(1.0, 2.0)
}

/// Balanced-profile provider headroom with the expiry preference:
/// unused allowance that expires soon is worth serving first
/// (Claude's weekly window does not accumulate; Go counts BOTH its
/// weekly and monthly windows via the tightest minimum). The
/// weight is `tightest * boost`, where the boost is the relative
/// time left in the tightest window: `(1 - time_left / window_len)
/// + 1`, so it runs 1.0 (just reset) to 2.0 (about to reset) and
/// the result never exceeds `2 * tightest` — a nearly-spent plan
/// stays nearly-spent. The tightest window is the one with the
/// smallest remaining fraction (ties: soonest reset); a window
/// with no known reset contributes no boost. Unknown/past reset =
/// no boost (plain tightest value). Stale entries return `None`.
pub fn balanced_headroom_weight(entry: &Value, now_ms: i64) -> Option<f64> {
    if !is_fresh(entry, now_ms) {
        return None;
    }
    // Candidate windows: named `windows` rows first (they carry
    // resets), else the legacy `remaining` map (no resets known).
    let mut cands: Vec<(f64, Option<i64>, &'static str)> = Vec::new();
    if let Some(w) = entry.get("windows").and_then(plain_obj) {
        for key in ["5h", "weekly", "monthly"] {
            if let Some(wv) = w.get(key).and_then(plain_obj) {
                if let Some(f) = wv.get("remaining").and_then(finite_f64) {
                    cands.push((clamp01(f), window_reset_ms(entry, key), key));
                }
            }
        }
    }
    if cands.is_empty() {
        if let Some(rem) = entry.get("remaining").and_then(plain_obj) {
            for key in ["5h", "weekly", "monthly"] {
                if let Some(f) = rem.get(key).and_then(finite_f64) {
                    cands.push((clamp01(f), window_reset_ms(entry, key), key));
                }
            }
        }
    }
    // Fall back to the stamped scalar when no named windows exist
    // (bare `tightestRemaining`-only entries keep plain scaling).
    let tightest = match cands.iter().map(|c| c.0).fold(None::<f64>, |a, f| Some(a.map_or(f, |x| x.min(f)))) {
        Some(t) => t,
        None => return tightest_remaining(entry),
    };
    // Tightest-capping scalar: a stale scalar claiming more than
    // the windows allows never overstates headroom.
    let tightest = match tightest_remaining(entry) {
        Some(s) => s.min(tightest),
        None => tightest,
    };
    if tightest <= 0.0 {
        return Some(0.0);
    }
    // Accumulating plans (monthly window present): no short-window
    // boost outside the month-end window. Entries carrying a monthly
    // window are accumulating by shape; month-end itself still boosts
    // via the monthly candidate below.
    let has_monthly = cands.iter().any(|c| c.2 == "monthly");
    if has_monthly && !in_month_end_window(entry, now_ms) {
        return Some(tightest);
    }
    // Boost from the tightest window that has a known future reset
    // (soonest among the tightest ties).
    let mut boost = 1.0f64;
    let t_cands: Vec<&(f64, Option<i64>, &'static str)> =
        cands.iter().filter(|c| c.0 <= tightest + f64::EPSILON).collect();
    for c in &t_cands {
        let Some(reset) = c.1 else { continue };
        if reset <= now_ms {
            continue;
        }
        let period = window_len_ms(c.2);
        let frac_left = ((reset - now_ms) as f64 / period).clamp(0.0, 1.0);
        boost = boost.max(2.0 - frac_left);
    }
    Some(tightest * boost)
}

fn window_len_ms(name: &str) -> f64 {
    match name {
        "5h" => 5.0 * 3_600_000.0,
        "monthly" => 30.0 * 86_400_000.0,
        _ => 7.0 * 86_400_000.0,
    }
}

/// Per provider/model weight for a named-plan Go account:
/// headroom x factor. `None` = not applicable/unknown (callers fall back
/// to the provider weight); exhausted weighs 0, exhaustion unchanged.
pub fn ref_weight_for(
    doc: &Value,
    provider: &str,
    entry: &Value,
    model: &str,
    limits: Option<&Value>,
    now_ms: i64,
) -> Option<f64> {
    if !is_fresh(entry, now_ms) {
        return None;
    }
    let plan = go_plan(doc, provider)?;
    if is_exhausted(entry, now_ms) {
        return Some(0.0);
    }
    let head = go_headroom(entry)?;
    Some(head * go_plan_factor(&plan, model, limits))
}

/// OpenCode connection family for the shared Go/Zen classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpencodeKind {
    None,
    Go,
    Zen,
}

impl OpencodeKind {
    pub fn tag(self) -> &'static str {
        match self {
            Self::Go => "go",
            Self::Zen => "zen",
            Self::None => "",
        }
    }

    pub fn from_tag(tag: &str) -> Self {
        match tag.trim().to_ascii_lowercase().as_str() {
            "go" => Self::Go,
            "zen" => Self::Zen,
            _ => Self::None,
        }
    }

    pub fn is_opencode(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Unified OpenCode Go/Zen classification (allowance free-kind, server
/// Go helpers, GUI toggles, auto-include): explicit `type` wins, then
/// `connectionType`; absent both, a named Go plan (`go`/`go-plus`/
/// `go-teams`) or an `opencode-go`/`opencode-zen` id prefix decides.
pub fn opencode_kind(provider: &str, entry: Option<&Value>) -> OpencodeKind {
    let marker = |key: &str| {
        entry
            .and_then(|e| e.get(key))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
    };
    for key in ["type", "connectionType"] {
        if let Some(ty) = marker(key) {
            return match ty.as_str() {
                "opencode-go" | "go" => OpencodeKind::Go,
                "opencode-zen" | "zen" => OpencodeKind::Zen,
                _ => OpencodeKind::None,
            };
        }
    }
    if marker("plan").is_some_and(|p| matches!(p.as_str(), "go" | "go-plus" | "go-teams")) {
        return OpencodeKind::Go;
    }
    if provider.starts_with("opencode-go") {
        return OpencodeKind::Go;
    }
    if provider.starts_with("opencode-zen") {
        return OpencodeKind::Zen;
    }
    OpencodeKind::None
}

/// Free-kind derivation core: explicit `providers[id].kind` wins
/// ("free"/"paid"; anything else counts as unset), else provider
/// `opencode` or a modelID ending `-free` is free. A provider marked
/// Go by [`opencode_kind`] is plan-metered, never free-first — except
/// its `-free` models, which stay free-first on a Go account; the bare
/// `opencode` id as a type-Go second account deficit-shares paid models
/// by paid weights (explicit `kind` still wins, including `kind: "paid"`
/// forcing a `-free` model paid).
pub fn is_free_ref_parts(provider: &str, model: &str, providers: Option<&Value>) -> bool {
    if provider.is_empty() || model.is_empty() {
        return false;
    }
    let entry_val = providers
        .and_then(plain_obj)
        .and_then(|m| m.get(provider));
    let entry = entry_val.and_then(plain_obj);
    let kind = entry.and_then(|e| e.get("kind")).and_then(Value::as_str);
    match kind {
        Some("free") => return true,
        Some("paid") => return false,
        _ => {}
    }
    if opencode_kind(provider, entry_val) == OpencodeKind::Go {
        // Go quota models are plan-metered, never free-first, except
        // `-free` models which are free-first on a Go account (explicit
        // `kind` above still wins; `kind: "paid"` stays paid).
        return model.ends_with("-free");
    }
    provider == "opencode" || model.ends_with("-free")
}

/// `is_free_ref` over a `"provider/model[#variant]"` ref string.
pub fn is_free_ref(r: &str, providers: Option<&Value>) -> bool {
    let Some((provider, rest)) = r.split_once('/') else { return false };
    let model = rest.split('#').next().unwrap_or(rest);
    is_free_ref_parts(provider, model, providers)
}

/// `is_free_ref` over a ref string or a `{providerID|provider,
/// modelID|model}` object value.
pub fn is_free_ref_value(r: &Value, providers: Option<&Value>) -> bool {
    if let Some(s) = r.as_str() {
        return is_free_ref(s, providers);
    }
    let Some(obj) = plain_obj(r) else { return false };
    let provider = obj
        .get("providerID")
        .or_else(|| obj.get("provider"))
        .and_then(Value::as_str);
    let model = obj
        .get("modelID")
        .or_else(|| obj.get("model"))
        .and_then(Value::as_str);
    match (provider, model) {
        (Some(p), Some(m)) => is_free_ref_parts(p, m, providers),
        _ => false,
    }
}

/// Result of mapping a Go usage payload: per-window remaining fractions
/// plus the `resetsAt` ISO string of the tightest window (`None` = no data).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GoUsage {
    pub remaining: BTreeMap<String, f64>,
    pub resets_at: Option<String>,
}

fn go_to_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(_) => finite_f64(v),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            t.parse::<f64>().ok().filter(|x| x.is_finite())
        }
        _ => None,
    }
}

fn go_to_timestamp_ms(v: &Value) -> Option<i64> {
    match v {
        Value::Number(_) => {
            let f = finite_f64(v)?;
            if f == 0.0 {
                return None; // JS mirror: falsy values carry no reset
            }
            let ms = if f < 1e12 { f * 1000.0 } else { f };
            if ms.abs() > 8.64e15 {
                return None; // outside the JS Date range
            }
            Some(ms as i64)
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                parse_iso_ms(t)
            }
        }
        _ => None,
    }
}

/// Go usage payload -> per-window remaining fractions + tightest window's
/// `resetsAt`. Windows need a valid percent and reset (rolling = "5h",
/// weekly, monthly); percent is clamped to [0,100] before inverting.
pub fn parse_go_usage(payload: &Value) -> GoUsage {
    let mut out = GoUsage::default();
    let Some(usage) = payload.get("usage").and_then(plain_obj) else {
        return out;
    };
    let mut tightest: Option<(f64, i64)> = None;
    for (key, field) in [("5h", "rolling"), ("weekly", "weekly"), ("monthly", "monthly")] {
        let Some(entry) = usage.get(field).and_then(plain_obj) else { continue };
        let (Some(percent), Some(reset_ms)) = (
            entry.get("percent").and_then(go_to_number),
            entry.get("resetsAt").and_then(go_to_timestamp_ms),
        ) else {
            continue;
        };
        let value = clamp01((100.0 - percent.clamp(0.0, 100.0)) / 100.0);
        out.remaining.insert(key.to_string(), value);
        if tightest.is_none_or(|(t, _)| value < t) {
            tightest = Some((value, reset_ms));
        }
    }
    out.resets_at = tightest.map(|(_, ms)| format_iso_ms(ms));
    out
}

/// Allowance doc from file text: BOM stripped; `None` when unparseable or
/// not a JSON object. (A missing file is the caller's ENOENT case, never
/// this function's — it only sees text.)
pub fn parse_allowance_doc(text: &str) -> Option<Value> {
    let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let parsed: Value = serde_json::from_str(stripped).ok()?;
    if parsed.is_object() {
        Some(parsed)
    } else {
        None
    }
}

/// New doc with `usage[provider]` replaced; `providers` and every other
/// key preserved (a missing/null `providers` becomes `{}`).
pub fn apply_usage_entry(doc: &Value, provider: &str, entry: &Value) -> Value {
    let mut out: Map<String, Value> = doc.as_object().cloned().unwrap_or_default();
    match out.get("providers") {
        None | Some(Value::Null) => {
            out.insert("providers".to_string(), json!({}));
        }
        Some(_) => {}
    }
    let mut usage: Map<String, Value> =
        out.get("usage").and_then(plain_obj).cloned().unwrap_or_default();
    usage.insert(provider.to_string(), entry.clone());
    out.insert("usage".to_string(), Value::Object(usage));
    Value::Object(out)
}

/// `ALLOWANCE_KEY_<PROVIDER>`: uppercased, every non-[A-Z0-9] char -> `_`.
pub fn env_var_for_provider(provider: &str) -> String {
    let mut s = String::from("ALLOWANCE_KEY_");
    for c in provider.chars() {
        for u in c.to_uppercase() {
            if u.is_ascii_uppercase() || u.is_ascii_digit() {
                s.push(u);
            } else {
                s.push('_');
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_account_free_models_are_free_first_unless_explicit_paid() {
        let go = json!({"goacct": {"type": "opencode-go", "plan": "go"}});
        assert!(
            is_free_ref_parts("goacct", "deepseek-v4.1-flash-free", Some(&go)),
            "Go-account -free model is free-first"
        );
        let paid = json!({"goacct": {"type": "opencode-go", "plan": "go", "kind": "paid"}});
        assert!(
            !is_free_ref_parts("goacct", "deepseek-v4.1-flash-free", Some(&paid)),
            "explicit kind:paid still wins"
        );
        let other = json!({"other": {"type": "custom"}});
        assert!(
            is_free_ref_parts("other", "some-model-free", Some(&other)),
            "non-Go -free model stays free-first"
        );
        assert!(
            !is_free_ref_parts("goacct", "deepseek-v4.1-flash", Some(&go)),
            "non-free Go model stays metered"
        );
    }

    #[test]
    fn unified_opencode_classifier_accepts_plan_connection_type_and_prefix() {
        let by_conn_type = json!({"connectionType": "opencode-go"});
        let by_plan = json!({"plan": "go-plus"});
        let by_zen = json!({"connectionType": "opencode-zen"});
        assert_eq!(opencode_kind("acct", Some(&by_conn_type)), OpencodeKind::Go);
        assert_eq!(opencode_kind("acct", Some(&by_plan)), OpencodeKind::Go);
        assert_eq!(opencode_kind("acct", Some(&by_zen)), OpencodeKind::Zen);
        assert_eq!(opencode_kind("opencode-go-a", None), OpencodeKind::Go);
        assert_eq!(opencode_kind("opencode-zen-a", None), OpencodeKind::Zen);
        assert_eq!(
            opencode_kind(
                "opencode-go-legacy",
                Some(&json!({"type": "custom", "plan": "go"}))
            ),
            OpencodeKind::None,
            "explicit non-OpenCode type wins over plan and id prefix"
        );
        assert!(
            is_free_ref_parts(
                "acct",
                "m-free",
                Some(&json!({"acct": {"connectionType": "opencode-go"}}))
            ),
            "connectionType-only Go keeps -free free-first"
        );
        assert!(
            !is_free_ref_parts(
                "acct",
                "m-paid",
                Some(&json!({"acct": {"plan": "go"}}))
            ),
            "plan-only Go keeps paid models metered"
        );
    }
}
