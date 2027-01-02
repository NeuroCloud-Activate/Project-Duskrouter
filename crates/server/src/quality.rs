//! Automatic output-quality analysis: local JEV judge + algorithmic signals
//! combined into one calibrated 0-1 score, rolled up to cost/task and
//! quality/task per model/router/tier.
//!
//! Privacy rule: prompt/response text is NEVER persisted. The judge sees
//! capped state in memory only; the DB stores scores + signal booleans only.
//! Judge endpoint must be local (shim on LAN/loopback); cloud URLs rejected.
//! Judging runs on a bounded background queue — enqueue is non-blocking
//! (`try_send`); when busy/full the turn is simply skipped (no request latency).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use futures_util::StreamExt;

use crate::jev::{
    cap_judge_state, parse_struggle_answer, JevClientConfig, JevProvider, HttpJevClient,
};
use crate::store::{Store, StoreError};

pub const MIN_TASKS_FOR_SCORE: i64 = 30;
/// Rows scored before the non-stream answer fix (fixes9) carry this version
/// after migration; readers ignore anything below `SCORER_VERSION`.
pub const LEGACY_SCORER_VERSION: i64 = 1;
pub const SCORER_VERSION: i64 = 2;
pub const DEFAULT_SAMPLE_RATE: f64 = 1.0;
pub const DEFAULT_QUEUE_CAPACITY: usize = 64;
/// Bounded wait for a quiet routing window before a background grade
/// runs anyway (fixes3 #3): grading must never starve under steady
/// multi-client traffic, where the quiet gate may never open.
pub const QUALITY_GRADE_MAX_WAIT_MS: u64 = 4_000;

/// Host extraction without a `url` dependency: strip scheme, then take up
/// to the next `/`, `:`, or end; strip userinfo and brackets.
fn url_host(url: &str) -> Option<String> {
    let rest = url.trim().split("://").nth(1)?;
    let authority = rest.split('/').next()?;
    let authority = authority.rsplit('@').next()?;
    if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']')?;
        return Some(stripped[..end].to_string());
    }
    let host = authority.split(':').next()?;
    if host.is_empty() { None } else { Some(host.to_string()) }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// True only for a loopback / RFC1918 / unique-local IP literal or the
/// CGNAT block (100.64/10, same as before). Link-local `fe80::/10` is
/// deliberately NOT local: it is the address family of the cloud
/// metadata endpoint (169.254.169.254 / fd00:ec2::254 class).
/// HostNAMES (`localhost`, `*.local`) pass this literal gate only by
/// name; the resolved addresses are re-checked in
/// `assert_local_addrs` before any POST (hostname rebinding).
pub fn is_local_judge_url(url: &str) -> bool {
    let Some(host) = url_host(url) else { return false };
    let h = host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".local") {
        return true;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return is_local_judge_ip(ip);
    }
    false
}

/// Per-address local predicate (see `is_local_judge_url`): loopback,
/// RFC1918, unique-local IPv6, and CGNAT. IPv4-mapped IPv6 is judged
/// by the embedded v4. Link-local (169.254/16, fe80::/10) and
/// cloud-metadata addresses are never local.
fn is_local_judge_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 127
                || o[0] == 10
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                let o = v4.octets();
                return o[0] == 127
                    || o[0] == 10
                    || (o[0] == 172 && (16..=31).contains(&o[1]))
                    || (o[0] == 192 && o[1] == 168)
                    || (o[0] == 100 && (64..=127).contains(&o[1]));
            }
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// Reject a grade when ANY pinned address is not a local judge IP
/// (a `*.local`/`localhost` name that resolves to metadata, public,
/// link-local, or unspecified must never receive capped state).
fn assert_local_addrs(addrs: &[std::net::SocketAddr]) -> Result<(), String> {
    for a in addrs {
        if crate::ssrf::is_blocked_ip(a.ip(), true) || !is_local_judge_ip(a.ip()) {
            return Err(format!("quality judge host resolves to non-local address {}", a.ip()));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- signals

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SignalFeatures {
    pub error: bool,
    pub refusal: bool,
    pub content_filter: bool,
    pub finish_length: bool,
    pub empty_output: bool,
    pub invalid_tool_json: bool,
    pub tool_schema_mismatch: bool,
    pub next_tool_failure: bool,
    pub next_user_correction: bool,
    pub repeated: bool,
    pub same_request_retry: bool,
    pub test_fail: bool,
    pub test_pass: bool,
    pub valid_tool_call: bool,
}

pub const NUM_SIGNALS: usize = 14;
/// Feature order used by the logistic model (must match `features()`).
pub const SIGNAL_NAMES: [&str; NUM_SIGNALS] = [
    "error", "refusal", "content_filter", "finish_length", "empty_output",
    "invalid_tool_json", "tool_schema_mismatch", "next_tool_failure",
    "next_user_correction", "repeated", "same_request_retry", "test_fail", "test_pass",
    "valid_tool_call",
];
/// Default (fit-free) weights tuned qualitatively on the labelled set:
/// hard failures penalize heavily; test pass is the only positive signal.
pub const DEFAULT_WEIGHTS: [f64; NUM_SIGNALS] = [
    -2.2, -1.8, -2.0, -1.2, -2.0, -1.5, -1.5, -0.6, -1.2, -0.8, -0.6, -1.6, 1.2, 1.2,
];
pub const DEFAULT_BIAS: f64 = 0.6;

impl SignalFeatures {
    /// Fixed feature vector: 1.0 = bad signal present, test_pass = +1.
    pub fn features(&self) -> [f64; NUM_SIGNALS] {
        [
            self.error as u8 as f64,
            self.refusal as u8 as f64,
            self.content_filter as u8 as f64,
            self.finish_length as u8 as f64,
            self.empty_output as u8 as f64,
            self.invalid_tool_json as u8 as f64,
            self.tool_schema_mismatch as u8 as f64,
            self.next_tool_failure as u8 as f64,
            self.next_user_correction as u8 as f64,
            self.repeated as u8 as f64,
            self.same_request_retry as u8 as f64,
            self.test_fail as u8 as f64,
            self.test_pass as u8 as f64,
            self.valid_tool_call as u8 as f64,
        ]
    }

    pub fn to_json(&self) -> String {
        let mut o = serde_json::Map::new();
        for (n, v) in SIGNAL_NAMES.iter().zip(self.features()) {
            if v != 0.0 {
                o.insert(n.to_string(), json!(true));
            }
        }
        Value::Object(o).to_string()
    }

    pub fn from_json(s: &str) -> Self {
        let v: Value = serde_json::from_str(s).unwrap_or(Value::Null);
        let get = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
        Self {
            error: get("error"),
            refusal: get("refusal"),
            content_filter: get("content_filter"),
            finish_length: get("finish_length"),
            empty_output: get("empty_output"),
            invalid_tool_json: get("invalid_tool_json"),
            tool_schema_mismatch: get("tool_schema_mismatch"),
            next_tool_failure: get("next_tool_failure"),
            next_user_correction: get("next_user_correction"),
            repeated: get("repeated"),
            same_request_retry: get("same_request_retry"),
            test_fail: get("test_fail"),
            test_pass: get("test_pass"),
            valid_tool_call: get("valid_tool_call"),
        }
    }

    /// Signals derivable from the settled outcome alone (no next turn).
    #[allow(clippy::too_many_arguments)]
    pub fn from_outcome(
        error_class: Option<&str>,
        finish_reason: Option<&str>,
        content: &str,
        tool_invalid: i64,
        tool_expected_invalid: i64,
        sends: usize,
        test_pass: Option<bool>,
        test_fail: Option<bool>,
        _placeholder: usize,
        _unused: bool,
    ) -> Self {
        let ec = error_class.unwrap_or("").to_ascii_lowercase();
        let fr = finish_reason.unwrap_or("").to_ascii_lowercase();
        let test_pass = test_pass.unwrap_or(false);
        let test_fail = test_fail.unwrap_or(false);
        Self {
            error: !ec.is_empty(),
            refusal: ec.contains("refusal"),
            content_filter: ec.contains("content_filter") || ec.contains("safety"),
            finish_length: fr == "length",
            empty_output: content.trim().is_empty(),
            invalid_tool_json: tool_invalid > 0,
            tool_schema_mismatch: tool_expected_invalid > 0,
            repeated: Self::is_repetitive(content),
            same_request_retry: sends > 1,
            test_pass,
            test_fail,
            ..Default::default()
        }
    }

    /// True when `requests`-shaped tool-call JSON text contains an
    /// `arguments` string that is not valid JSON, or a name missing.
    pub fn tool_calls_invalid(tool_calls_json: &str) -> bool {
        let Ok(v) = serde_json::from_str::<Value>(tool_calls_json) else { return true };
        fn check_call(c: &Value) -> bool {
            let fnobj = c.get("function").unwrap_or(c);
            let name_ok = fnobj.get("name").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
            if !name_ok {
                return true;
            }
            match fnobj.get("arguments") {
                None => true,
                Some(Value::String(s)) => {
                    let t = s.trim();
                    (t.starts_with('{') || t.starts_with('[')) && serde_json::from_str::<Value>(t).is_err()
                }
                Some(Value::Object(_)) | Some(Value::Array(_)) => false,
                Some(_) => true,
            }
        }
        match &v {
            Value::Array(a) => a.iter().any(check_call),
            Value::Object(_) => check_call(&v),
            _ => true,
        }
    }

    /// Repetition: any non-trivial line repeated 3+ times, or the same
    /// sentence fragment repeated. Cheap O(n) over lines.
    pub fn is_repetitive(content: &str) -> bool {
        if content.trim().is_empty() {
            return false;
        }
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for line in content.lines() {
            let t = line.trim();
            if t.len() < 12 {
                continue;
            }
            *counts.entry(t).or_insert(0) += 1;
            if counts[t] >= 3 {
                return true;
            }
        }
        false
    }

    /// Test outcome from tool-result text: `Some(true)` pass-only,
    /// `Some(false)` any fail, `None` no test signal.
    pub fn test_outcome(text: &str) -> Option<bool> {
        let low = text.to_ascii_lowercase();
        // "0 failed" / "no failures" are passes, not failures.
        let zero_fail = low.contains("0 failed") || low.contains("no failures") || low.contains("0 failures");
        let has_fail_raw = low.contains("failed")
            || low.contains("failure")
            || low.contains("error:")
            || low.contains("panic")
            || low.contains("✗")
            || low.contains("test result: failed");
        let has_fail = has_fail_raw && !zero_fail;
        let has_pass = low.contains("passed")
            || low.contains("ok.")
            || low.contains("test result: ok")
            || low.contains("✔")
            || low.contains("✓")
            || zero_fail;
        match (has_fail, has_pass) {
            (true, _) => Some(false),
            (false, true) => Some(true),
            _ => None,
        }
    }

    /// Merge next-turn evidence into this turn's signals.
    pub fn apply_next(&mut self, next_tool_failure: bool, next_user_correction: bool, invalid_tool_json: bool) {
        // Validator #3 (fail-then-fixed): a next-turn tool failure must not
        // penalise a turn that ultimately passed its tests in the SAME turn
        // (test_pass already set). Unresolved failures still count.
        if next_tool_failure && !self.test_pass { self.next_tool_failure = true; }
        if next_user_correction { self.next_user_correction = true; }
        if invalid_tool_json { self.invalid_tool_json = true; }
    }
}

// ------------------------------------------------------------- scoring math

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 { 1.0 / (1.0 + (-x).exp()) } else { let e = x.exp(); e / (1.0 + e) }
}

/// Logistic model over [judge_score (centered), 13 signals].
#[derive(Debug, Clone)]
pub struct LogisticFit {
    pub weights: Vec<f64>, // len NUM_SIGNALS + 1 (judge first)
    pub bias: f64,
}

impl Default for LogisticFit {
    fn default() -> Self {
        let mut w = vec![2.0]; // judge weight
        w.extend(DEFAULT_WEIGHTS.iter().copied());
        Self { weights: w, bias: DEFAULT_BIAS }
    }
}

/// True when the judge term must not drag a turn down: a clean valid
/// tool call with NO bad signal. The judge is unreliable on a prose-free
/// mid-task tool call (live rows judge~0.06 combined~0.51; quality2: 7 of
/// 11 judge false negatives are bare tool calls). Any bad signal flips
/// this off and the judge term counts fully again.
fn clean_valid_tool_call(sig: &SignalFeatures) -> bool {
    sig.valid_tool_call
        && !sig.error
        && !sig.refusal
        && !sig.content_filter
        && !sig.finish_length
        && !sig.empty_output
        && !sig.invalid_tool_json
        && !sig.tool_schema_mismatch
        && !sig.next_tool_failure
        && !sig.next_user_correction
        && !sig.repeated
        && !sig.same_request_retry
        && !sig.test_fail
}

impl LogisticFit {
    pub fn predict(&self, judge: Option<f64>, sig: &SignalFeatures) -> f64 {
        let j = judge.unwrap_or(0.5);
        // Clean valid tool call: signals decide, judge term dropped
        // (special case of judge None -> judge contributes 0 anyway,
        // so this only changes the judge-present path).
        let judge_term = if clean_valid_tool_call(sig) {
            0.0
        } else {
            self.weights[0] * (j - 0.5) * 2.0
        };
        let mut z = self.bias + judge_term;
        for (w, f) in self.weights[1..].iter().zip(sig.features()) {
            z += w * f;
        }
        sigmoid(z).clamp(0.0, 1.0)
    }
}

pub fn combined_score(judge: Option<f64>, sig: &SignalFeatures) -> f64 {
    LogisticFit::default().predict(judge, sig)
}

/// Fit by gradient descent (no ML deps). Deterministic: fixed init = default
/// weights, fixed epochs/LR, no RNG.
pub fn fit_logistic(train: &[(SignalFeatures, Option<f64>, bool)]) -> LogisticFit {
    let mut fit = LogisticFit::default();
    if train.is_empty() {
        return fit;
    }
    let lr = 0.3;
    let epochs = 300;
    for _ in 0..epochs {
        let (mut gw, mut gb) = (vec![0.0f64; fit.weights.len()], 0.0f64);
        for (sig, judge, label) in train {
            let j = judge.unwrap_or(0.5);
            // Match predict(): clean valid tool calls train judge-free.
            let judge_x = if clean_valid_tool_call(sig) { 0.0 } else { (j - 0.5) * 2.0 };
            let mut z = fit.bias + fit.weights[0] * judge_x;
            for (w, f) in fit.weights[1..].iter().zip(sig.features()) {
                z += w * f;
            }
            let p = sigmoid(z);
            let err = p - if *label { 1.0 } else { 0.0 };
            gw[0] += err * judge_x;
            for ((g, f), _) in gw[1..].iter_mut().zip(sig.features()).zip(fit.weights[1..].iter()) {
                *g += err * f;
            }
            gb += err;
        }
        let n = train.len() as f64;
        let reg = 0.01;
        for i in 0..fit.weights.len() {
            fit.weights[i] -= lr * (gw[i] / n + reg * fit.weights[i]);
        }
        fit.bias -= lr * gb / n;
    }
    fit
}

/// ROC AUC (Mann-Whitney with tie correction). `None` if single-class.
pub fn auc(scores: &[f64], labels: &[bool]) -> Option<f64> {
    let n_pos = labels.iter().filter(|l| **l).count();
    let n_neg = labels.len() - n_pos;
    if n_pos == 0 || n_neg == 0 || scores.len() != labels.len() {
        return None;
    }
    let mut pairs: Vec<(f64, bool)> = scores.iter().copied().zip(labels.iter().copied()).collect();
    pairs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    // rank with ties averaged
    let mut ranks = vec![0.0f64; pairs.len()];
    let mut i = 0;
    while i < pairs.len() {
        let mut j = i + 1;
        while j < pairs.len() && pairs[j].0 == pairs[i].0 {
            j += 1;
        }
        let avg = ((i + 1) + j) as f64 / 2.0; // ranks i+1..=j averaged
        for k in i..j {
            ranks[k] = avg;
        }
        i = j;
    }
    let rank_pos: f64 = pairs.iter().zip(&ranks).filter(|((_, l), _)| *l).map(|(_, r)| *r).sum();
    let np = n_pos as f64;
    let nn = n_neg as f64;
    Some(((rank_pos - np * (np + 1.0) / 2.0) / (np * nn)).clamp(0.0, 1.0))
}

pub fn precision_recall(scores: &[f64], labels: &[bool], threshold: f64) -> (f64, f64) {
    let (mut tp, mut fp, mut fn_) = (0usize, 0usize, 0usize);
    for (s, l) in scores.iter().zip(labels) {
        let pred = *s >= threshold;
        match (pred, *l) {
            (true, true) => tp += 1,
            (true, false) => fp += 1,
            (false, true) => fn_ += 1,
            _ => {}
        }
    }
    let p = if tp + fp > 0 { tp as f64 / (tp + fp) as f64 } else { 0.0 };
    let r = if tp + fn_ > 0 { tp as f64 / (tp + fn_) as f64 } else { 0.0 };
    (p, r)
}

/// Wilson 95% interval for a proportion.
pub fn wilson(k: f64, n: f64) -> (f64, f64) {
    if n <= 0.0 {
        return (0.0, 1.0);
    }
    let z = 1.959964f64;
    let p = k / n;
    let d = 1.0 + z * z / n;
    let c = (p + z * z / (2.0 * n)) / d;
    let m = z * ((p * (1.0 - p) / n) + z * z / (4.0 * n * n)).sqrt() / d;
    ((c - m).max(0.0), (c + m).min(1.0))
}

// ------------------------------------------------------------ config/settings

#[derive(Debug, Clone)]
pub struct QualityConfig {
    pub enabled: bool,
    pub sample_rate: f64,
    pub local_only: bool,
}

impl Default for QualityConfig {
    fn default() -> Self {
        Self { enabled: true, sample_rate: DEFAULT_SAMPLE_RATE, local_only: true }
    }
}

impl QualityConfig {
    /// Parse `duskrouter.quality` tolerantly: any malformed field keeps the
    /// sensible default (on, full sample) rather than failing config load.
    pub fn from_settings(s: &crate::config_store::DuskRouterSettings, doc: &Value) -> Self {
        let _ = s;
        let q = doc.pointer("/duskrouter/quality");
        let mut cfg = Self::default();
        if let Some(q) = q.and_then(Value::as_object) {
            if let Some(v) = q.get("enabled").and_then(Value::as_bool) {
                cfg.enabled = v;
            }
            if let Some(v) = q.get("samplingRate").and_then(Value::as_f64) {
                cfg.sample_rate = v.clamp(0.0, 1.0);
            }
            if let Some(v) = q.get("localOnly").and_then(Value::as_bool) {
                cfg.local_only = v;
            }
        }
        cfg
    }
}

#[derive(Debug, Clone)]
pub struct QualitySettings {
    pub enabled: bool,
    pub sample_rate: f64,
}

impl QualitySettings {
    pub fn from_config_json(doc: &Value) -> Self {
        let cfg = QualityConfig::from_settings(
            &crate::config_store::DuskRouterSettings::default(),
            doc,
        );
        Self { enabled: cfg.enabled, sample_rate: cfg.sample_rate }
    }
}

// ------------------------------------------------------------------ judge

pub const QUALITY_INSTRUCTIONS: &str = "You are judging ONE finished assistant turn. Judge whether the turn actually accomplished what the user asked, correctly and completely. Judge the work, not its length or politeness. A short correct answer beats a long wrong one. If tool results in the state show failures the answer ignores or misreports, the turn failed. If the answer claims success while anything failed, the turn failed. If a requested part is missing, the turn failed. If the answer is about a different task than asked, the turn failed. Code that looks plausible but computes the wrong value, wrong condition, or wrong file failed. Do not reward confident tone. Length, formatting, and extra summary paragraphs must not change your judgement.";
pub const QUALITY_CRITERIA_POOR: &str = "Poor (fail): the task was not done, the result is wrong or subtly wrong, a requested part is missing, the answer is about something else, it claims success while tools failed, it refuses or is empty, it repeats itself, or it invents facts the evidence contradicts. Not poor: a brief answer that correctly and completely does the task, even if terse.";
pub const QUALITY_CRITERIA_GOOD: &str = "Good (pass): the task is done correctly and completely, matches the evidence in the state, and nothing requested is missing. Not good: correct-looking code with a wrong value or condition, a partial rename or partial fix, or a confident summary that contradicts tool output.";

/// Configured quality-grading wording; `None` fields fall back to the
/// calibrated constants, so an absent block is byte-identical on the wire.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QualityWording {
    pub instructions: Option<String>,
    pub criteria_good: Option<String>,
    pub criteria_poor: Option<String>,
}

impl QualityWording {
    pub fn instructions(&self) -> &str {
        self.instructions
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(QUALITY_INSTRUCTIONS)
    }
    pub fn criteria_good(&self) -> &str {
        self.criteria_good
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(QUALITY_CRITERIA_GOOD)
    }
    pub fn criteria_poor(&self) -> &str {
        self.criteria_poor
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(QUALITY_CRITERIA_POOR)
    }
}

fn quality_questions() -> Value {
    quality_questions_with(&QualityWording::default())
}

fn quality_questions_with(w: &QualityWording) -> Value {
    json!({
        "type": "noul",
        "instructions": w.instructions(),
        "criteria": { "true": w.criteria_good(), "false": w.criteria_poor() },
    })
}

/// Hard cap on the judge reply body: a fast or compromised pinned
/// judge must not stream an unbounded body into `resp.json()` inside
/// the 5 s timeout. Judge JSON is a score object; 4 MiB is generous.
pub const MAX_JUDGE_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Local-shim judge client: posts the same `{model,state,questions}` shape
/// as the tier judge, but ONLY to a local URL. Cloud endpoints are refused
/// before any network call; per grade the host is resolved+pinned and
/// every resolved address re-checked local, so a rebinding name
/// (`judge.local` -> metadata) never receives state.
pub struct LocalQualityJudge {
    url: String,
    model: String,
    wording: Arc<std::sync::RwLock<QualityWording>>,
}

impl LocalQualityJudge {
    pub fn update_wording(&self, w: QualityWording) {
        if let Ok(mut g) = self.wording.write() { *g = w; }
    }
    pub fn wording_snapshot(&self) -> QualityWording {
        self.wording.read().map(|g| g.clone()).unwrap_or_default()
    }
}

impl LocalQualityJudge {
    pub fn new(url: &str, model: &str) -> Result<Self, String> {
        if !is_local_judge_url(url) {
            return Err(format!("quality judge URL must be local (LAN/loopback): {url}"));
        }
        Ok(Self { url: url.trim().to_string(), model: model.trim().to_string(), wording: Arc::new(std::sync::RwLock::new(QualityWording::default())) })
    }

    pub fn with_wording(url: &str, model: &str, wording: QualityWording) -> Result<Self, String> {
        if !is_local_judge_url(url) {
            return Err(format!("quality judge URL must be local (LAN/loopback): {url}"));
        }
        Ok(Self { url: url.trim().to_string(), model: model.trim().to_string(), wording: Arc::new(std::sync::RwLock::new(wording)) })
    }

    /// Pinned client for one grade (jev.rs `pinned_client` pattern):
    /// resolves now, rejects blocked addresses via
    /// `ssrf::resolve_and_pin`, re-checks every address local, and
    /// pins via `resolve_to_addrs` (hostname URL kept for TLS).
    async fn pinned_client(&self) -> Result<reqwest::Client, String> {
        let (host, addrs) = crate::ssrf::resolve_and_pin(&self.url, true).await?;
        assert_local_addrs(&addrs)?;
        reqwest::Client::builder()
            .no_proxy()
            .user_agent("node-fetch/2.6.9")
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_millis(2000))
            .timeout(std::time::Duration::from_millis(5000))
            .resolve_to_addrs(&host, &addrs)
            .build()
            .map_err(|e| e.to_string())
    }

    pub fn from_config(cfg: &JevClientConfig) -> Result<Self, String> {
        if cfg.provider != JevProvider::Shim {
            return Err("quality judge requires the local shim provider".to_string());
        }
        Self::new(&cfg.url, &cfg.model)
    }

    /// Grade one turn. `state` is capped; returns noul in [0,1] (1=good).
    pub async fn grade(&self, state: &str) -> Result<f64, String> {
        let capped = cap_judge_state(state);
        let body = json!({
            "model": self.model,
            "state": capped,
            "questions": { "quality": quality_questions_with(&self.wording_snapshot()) },
        });
        let client = self.pinned_client().await?;
        let resp = client.post(&self.url).json(&body).send().await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("http {}", resp.status().as_u16()));
        }
        // Bounded read (audio.rs pattern): never buffer an unbounded
        // judge body; over-cap replies fail the grade only.
        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| e.to_string())?;
            if buf.len() + chunk.len() > MAX_JUDGE_BODY_BYTES {
                return Err("quality judge response exceeded size cap".to_string());
            }
            buf.extend_from_slice(&chunk);
        }
        let payload: Value = serde_json::from_slice(&buf).map_err(|e| e.to_string())?;
        let ans = payload.get("answers").and_then(|a| a.get("quality"))
            .ok_or_else(|| "missing answers.quality".to_string())?;
        Ok(parse_struggle_answer(ans))
    }

    /// Grade when the routing judge is quiet: never delay routing on the
    /// shared LAN shim. Waits up to `QUALITY_GRADE_MAX_WAIT_MS` for a
    /// quiet window, then grades anyway (fixes3 #3) — under steady
    /// multi-client traffic the gate may never open, and signals-only
    /// grading would starve the judge and back the queue up. The grade
    /// still runs single in-flight on the worker, so a concurrent
    /// routing call sees at most the measured +5..24 ms shim queueing.
    /// Returns `None` only when the judge call itself fails. Runs on
    /// the caller's (quality worker) runtime, so no per-job runtime is
    /// ever built.
    pub async fn grade_if_routing_quiet(
        &self,
        state: &str,
        routing: Option<&HttpJevClient>,
        min_idle_ms: u64,
    ) -> Option<f64> {
        self.grade_if_routing_quiet_within(state, routing, min_idle_ms, QUALITY_GRADE_MAX_WAIT_MS).await
    }

    /// `grade_if_routing_quiet` with an explicit bounded wait.
    pub async fn grade_if_routing_quiet_within(
        &self,
        state: &str,
        routing: Option<&HttpJevClient>,
        min_idle_ms: u64,
        max_wait_ms: u64,
    ) -> Option<f64> {
        if let Some(r) = routing {
            // Wait for a quiet window: under sequential traffic each
            // turn ends with a routing call, so the gate opens only once
            // the client pauses (`min_idle_ms`, 1s by default) — grading
            // never contends with the next routing call on the shared
            // shim. Bounded: after `max_wait_ms` grade anyway.
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(max_wait_ms);
            while !r.routing_quiet(min_idle_ms) {
                if std::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        match self.grade(state).await {
            Ok(v) => Some(v),
            Err(_) => None,
        }
    }
}

/// Bare model name for rollups: strip provider prefix and variant suffix
/// (`conn/model#variant` -> `model`), matching decisions/analytics so
/// quality/task joins cost/task on ONE key.
pub fn bare_model_key(model: &str) -> String {
    model.rsplit('/').next().unwrap_or(model).split('#').next().unwrap_or(model).to_string()
}

/// Rollup key for a quality model string: `conn/model` stays as the
/// analytics by_model key; bare legacy keys stay bare. Rollup grouping
/// canonicalizes both sides to bare (`bare_model_key`) so a quality
/// `conn/model` row joins bare decisions rows.
pub fn model_rollup_key(model: &str) -> String {
    model.trim().to_string()
}

// ------------------------------------------------------------------ queue

#[derive(Debug, Clone)]
pub struct ScoreJob {
    pub request_id: String,
    pub session_id: String,
    pub turn_index: i64,
    pub router_key: String,
    pub model: String,
    pub tier: String,
    pub ts_ms: i64,
    pub signals: SignalFeatures,
    /// Judge state text (task + tools + answer). In-memory only; never stored.
    pub state: String,
}

#[derive(Debug, Clone)]
pub struct NextTurnUpdate {
    pub session_id: String,
    pub prev_turn_index: i64,
    pub next_tool_failure: bool,
    pub next_user_correction: bool,
    pub invalid_tool_json: bool,
}

#[derive(Debug, Clone)]
pub enum QualityJob {
    Score(ScoreJob),
    NextTurn(NextTurnUpdate),
}

pub struct QualitySender {
    tx: std::sync::mpsc::SyncSender<QualityJob>,
    seq: std::sync::atomic::AtomicU64,
    /// Jobs dropped because the bounded queue was full (fixes3 #3).
    /// Disabled/unsampled skips are not drops and never counted here.
    dropped: std::sync::atomic::AtomicU64,
    last_drop_log_ms: std::sync::atomic::AtomicU64,
}

impl QualitySender {
    pub fn new(capacity: usize) -> (Self, std::sync::mpsc::Receiver<QualityJob>) {
        let (tx, rx) = std::sync::mpsc::sync_channel(capacity.max(1));
        (Self {
            tx,
            seq: std::sync::atomic::AtomicU64::new(0),
            dropped: std::sync::atomic::AtomicU64::new(0),
            last_drop_log_ms: std::sync::atomic::AtomicU64::new(0),
        }, rx)
    }

    /// Total overflow drops since this sender was created.
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn note_drop(&self) {
        let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        // One rate-limited warning (at most one per minute), counts
        // only — never job content.
        let now = now_ms().max(0) as u64;
        let last = self.last_drop_log_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= 60_000
            && self.last_drop_log_ms
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            eprintln!("duskrouter quality: queue full, dropping job (dropped={dropped} total)");
        }
    }

    /// Deterministic sampling: accept when `(seq+1)/rate` crosses an integer.
    /// Non-blocking: returns false when disabled, unsampled, or queue full
    /// (overflow drops are counted via `dropped_count`). Score state is
    /// capped to the judge limit BEFORE enqueue (fixes3 #4), so queued
    /// bytes stay bounded even while the worker is busy.
    pub fn try_enqueue(&self, mut job: QualityJob, cfg: &QualityConfig) -> bool {
        if !cfg.enabled {
            return false;
        }
        if cfg.sample_rate <= 0.0 {
            return false;
        }
        if cfg.sample_rate < 1.0 {
            let n = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
            if (n as f64 * cfg.sample_rate).floor() <= ((n - 1) as f64 * cfg.sample_rate).floor() {
                return false;
            }
        }
        if let QualityJob::Score(s) = &mut job {
            s.state = cap_judge_state(&s.state);
        }
        match self.tx.try_send(job) {
            Ok(()) => true,
            Err(_) => {
                self.note_drop();
                false
            }
        }
    }
}

/// Spawn the background judge worker. Receives jobs on `rx`, grades with the
/// local judge (skipped when busy/full upstream), writes scores via `store`.
/// Returns the abort handle via `JoinHandle`.
pub fn spawn_quality_worker(
    mut rx: std::sync::mpsc::Receiver<QualityJob>,
    judge: Option<Arc<LocalQualityJudge>>,
    store: Arc<QualityStore>,
    fit: Arc<LogisticFit>,
) -> std::thread::JoinHandle<()> {
    spawn_quality_worker_with_routing(rx, judge, store, fit, None, crate::quality::QUALITY_ROUTING_IDLE_MS)
}

/// Router-idle window before a background grade may start. Long enough
/// that actively-sequencing clients (turns back-to-back) never trigger a
/// grade contending for the shared LAN shim; the queue drains during
/// pauses. Quality tasks move to idle-time grading by design.
pub const QUALITY_ROUTING_IDLE_MS: u64 = 1_000;

/// Quality worker with routing-judge awareness. ONE tokio runtime for
/// the worker's whole life (never per-job), single in-flight grade at a
/// time (this thread drains serially). A grade prefers a quiet routing
/// window (see `HttpJevClient::routing_quiet`) but runs anyway after a
/// bounded wait (fixes3 #3), so scoring never starves under steady
/// traffic. Bounded queue upstream drops overflow (try_send, counted
/// on `QualitySender`) rather than blocking request latency.
pub fn spawn_quality_worker_with_routing(
    mut rx: std::sync::mpsc::Receiver<QualityJob>,
    judge: Option<Arc<LocalQualityJudge>>,
    store: Arc<QualityStore>,
    fit: Arc<LogisticFit>,
    routing: Option<Arc<HttpJevClient>>,
    routing_idle_ms: u64,
) -> std::thread::JoinHandle<()> {
    spawn_quality_worker_with_rollup(rx, judge, store, fit, routing, routing_idle_ms, None)
}

/// Quality worker plus the late-judge rollup join: after recording a
/// score it also stamps the combined score (0..=100) onto the matching
/// `(session_id, turn_index)` task rollup via `rollup_hook`
/// (`Store::apply_rollup_judge` at the lib.rs wiring site) and onto
/// any still-pending episode. Score-only: no prompt/response text
/// ever crosses into the rollup store.
pub fn spawn_quality_worker_with_rollup(
    mut rx: std::sync::mpsc::Receiver<QualityJob>,
    judge: Option<Arc<LocalQualityJudge>>,
    store: Arc<QualityStore>,
    fit: Arc<LogisticFit>,
    routing: Option<Arc<HttpJevClient>>,
    routing_idle_ms: u64,
    rollup_hook: Option<Arc<dyn Fn(&str, i64, i64, Option<String>) + Send + Sync>>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("duskrouter-quality".to_owned())
        .spawn(move || {
            // One long-lived runtime for the worker's whole life.
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(_) => return,
            };
            while let Ok(job) = rx.recv() {
                match job {
                    QualityJob::Score(s) => {
                        let judge_score = match &judge {
                            Some(j) => {
                                let state = s.state.clone();
                                let jj = j.clone();
                                let r = routing.clone();
                                rt.block_on(async move {
                                    jj.grade_if_routing_quiet(&state, r.as_deref(), routing_idle_ms).await
                                })
                            }
                            None => None,
                        };
                        let combined = fit.predict(judge_score, &s.signals);
                        let score100 = (combined * 100.0).round().clamp(0.0, 100.0) as i64;
                        if let Some(hook) = &rollup_hook {
                            if !s.session_id.is_empty() && s.turn_index > 0 {
                                hook(
                                    &s.session_id,
                                    s.turn_index,
                                    score100,
                                    Some(if combined >= 0.90 {
                                        "pass".to_string()
                                    } else if combined <= 0.30 {
                                        "fail".to_string()
                                    } else {
                                        "unknown".to_string()
                                    }),
                                );
                            }
                        }
                        let _ = store.record(&QualityRow {
                            request_id: s.request_id.clone(),
                            session_id: s.session_id.clone(),
                            turn_index: s.turn_index,
                            router_key: s.router_key.clone(),
                            model: s.model.clone(),
                            tier: s.tier.clone(),
                            ts_ms: s.ts_ms,
                            judge_score,
                            signals_score: combined_score(judge_score, &s.signals),
                            combined_score: combined,
                            signals_json: s.signals.to_json(),
                            scorer_version: SCORER_VERSION,
                        });
                    }
                    QualityJob::NextTurn(u) => {
                        let _ = store.apply_next_turn(&u);
                    }
                }
            }
        })
        .expect("spawn quality worker")
}

// ------------------------------------------------------------- answer parsing

#[derive(Debug, Clone, Default)]
pub struct ExtractedAnswer {
    pub content: String,
    pub tool_calls_json: String,
    pub finish_reason: Option<String>,
}

/// Extract assistant content + tool calls from a non-stream JSON body or SSE
/// stream bytes. Never errors: malformed input yields empty content.
pub fn extract_answer(bytes: &[u8]) -> ExtractedAnswer {
    let text = String::from_utf8_lossy(bytes);
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        if let Some(ch) = v.get("choices").and_then(Value::as_array).and_then(|a| a.first()) {
            let content = content_of(ch.get("message").unwrap_or(ch));
            let tc = ch.get("message").and_then(|m| m.get("tool_calls"))
                .or_else(|| ch.get("tool_calls"))
                .map(|t| t.to_string())
                .unwrap_or_default();
            let fr = ch.get("finish_reason").and_then(Value::as_str).map(str::to_string);
            return ExtractedAnswer { content, tool_calls_json: tc, finish_reason: fr };
        }
        // Anthropic non-stream: content blocks (text + tool_use).
        if let Some(blocks) = v.get("content").and_then(Value::as_array) {
            let mut content = String::new();
            let mut calls: Vec<Value> = Vec::new();
            for b in blocks {
                match b.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            content.push_str(t);
                        }
                    }
                    "tool_use" => {
                        let args = b.get("input").filter(|x| !x.is_null()).cloned().unwrap_or_else(|| json!({}));
                        calls.push(json!({
                            "id": b.get("id").and_then(Value::as_str).unwrap_or(""),
                            "type": "function",
                            "function": {
                                "name": b.get("name").and_then(Value::as_str).unwrap_or(""),
                                "arguments": serde_json::to_string(&args).unwrap_or_else(|_| "{}".into())
                            }
                        }));
                    }
                    _ => {}
                }
            }
            let fr = v.get("stop_reason").and_then(Value::as_str).map(map_anthropic_finish);
            let tc = if calls.is_empty() { String::new() } else { Value::Array(calls).to_string() };
            return ExtractedAnswer { content, tool_calls_json: tc, finish_reason: fr };
        }
        // Responses non-stream: output items (message text + function_call).
        if let Some(out) = v.get("output").and_then(Value::as_array) {
            let mut content = String::new();
            let mut calls: Vec<Value> = Vec::new();
            for item in out {
                match item.get("type").and_then(Value::as_str).unwrap_or("") {
                    "message" => {
                        if let Some(parts) = item.get("content").and_then(Value::as_array) {
                            for p in parts {
                                if let Some(t) = p.get("text").and_then(Value::as_str) {
                                    content.push_str(t);
                                }
                            }
                        }
                    }
                    "function_call" => {
                        calls.push(json!({
                            "id": item.get("call_id").and_then(Value::as_str).unwrap_or(""),
                            "type": "function",
                            "function": {
                                "name": item.get("name").and_then(Value::as_str).unwrap_or(""),
                                "arguments": item.get("arguments").and_then(Value::as_str).unwrap_or("{}")
                            }
                        }));
                    }
                    _ => {}
                }
            }
            let fr = responses_finish_of(&v);
            let tc = if calls.is_empty() { String::new() } else { Value::Array(calls).to_string() };
            return ExtractedAnswer { content, tool_calls_json: tc, finish_reason: fr };
        }
    }
    // SSE: accumulate delta content (+ tool-call fragments best-effort).
    let mut content = String::new();
    let mut finish: Option<String> = None;
    let mut tool_frags: Vec<Value> = Vec::new();
    let mut saw_responses_done = false;
    for line in text.lines() {
        let Some(data) = line.trim().strip_prefix("data:") else { continue };
        let data = data.trim();
        if data == "[DONE]" || data.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            // Responses SSE: text deltas; the completed event's output is a
            // full echo, so deltas are authoritative (no double-count).
            "response.output_text.delta" => {
                if let Some(d) = v.get("delta").and_then(Value::as_str) {
                    content.push_str(d);
                }
                continue;
            }
            "response.completed" | "response.done" => {
                saw_responses_done = true;
                if let Some(resp) = v.get("response") {
                    if content.is_empty() {
                        if let Some(out) = resp.get("output").and_then(Value::as_array) {
                            for item in out {
                                if item.get("type").and_then(Value::as_str) == Some("message") {
                                    if let Some(parts) = item.get("content").and_then(Value::as_array) {
                                        for p in parts {
                                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                                content.push_str(t);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(fr) = responses_finish_of(resp) {
                        finish = Some(fr);
                    }
                }
                continue;
            }
            // Anthropic SSE: text deltas + tool input fragments.
            "content_block_delta" => {
                if let Some(d) = v.get("delta") {
                    match d.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text_delta" => {
                            if let Some(t) = d.get("text").and_then(Value::as_str) {
                                content.push_str(t);
                            }
                        }
                        "input_json_delta" => {
                            if let Some(p) = d.get("partial_json").and_then(Value::as_str) {
                                tool_frags.push(json!({"partial_json": p}));
                            }
                        }
                        _ => {}
                    }
                }
                continue;
            }
            "message_delta" => {
                if let Some(sr) = v.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    finish = Some(map_anthropic_finish(sr));
                }
                continue;
            }
            "message_stop" => continue,
            _ => {}
        }
        let Some(ch) = v.get("choices").and_then(Value::as_array).and_then(|a| a.first()) else { continue };
        if let Some(d) = ch.get("delta") {
            content.push_str(&content_of(d));
            if let Some(tc) = d.get("tool_calls").and_then(Value::as_array) {
                tool_frags.extend(tc.iter().cloned());
            }
        }
        if let Some(fr) = ch.get("finish_reason").and_then(Value::as_str) {
            finish = Some(fr.to_string());
        }
    }
    if saw_responses_done && finish.is_none() {
        finish = Some("stop".to_string());
    }
    let tc_json = if tool_frags.is_empty() { String::new() } else { Value::Array(tool_frags).to_string() };
    ExtractedAnswer { content, tool_calls_json: tc_json, finish_reason: finish }
}

/// Anthropic stop_reason -> shared finish vocabulary (`length` is the
/// truncated signal the scorer keys on).
fn map_anthropic_finish(stop: &str) -> String {
    match stop {
        "max_tokens" => "length".to_string(),
        "tool_use" => "tool_calls".to_string(),
        "end_turn" | "stop_sequence" => "stop".to_string(),
        other => other.to_string(),
    }
}

/// Responses finish: `incomplete`/`max_output_tokens` -> `length`,
/// `completed` -> `stop`.
fn responses_finish_of(v: &Value) -> Option<String> {
    let incomplete = v.pointer("/incomplete_details/reason").and_then(Value::as_str) == Some("max_output_tokens");
    match v.get("status").and_then(Value::as_str).unwrap_or("") {
        "incomplete" => Some("length".to_string()),
        "completed" => Some("stop".to_string()),
        _ if incomplete => Some("length".to_string()),
        _ => None,
    }
}

fn content_of(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts.iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str).map(str::to_string))
            .collect::<Vec<_>>().join(""),
        _ => String::new(),
    }
}

/// Heuristic user-correction detector on the NEXT user turn text.
pub fn user_correction(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    ["that's wrong", "thats wrong", "that is wrong", "incorrect", "no, ", "nope",
     "redo", "try again", "still failing", "still broken", "didn't work", "doesn't work",
     "not fixed", "wrong file", "wrong value", "you missed", "you didn't", "please fix"]
        .iter().any(|p| low.contains(p))
}

/// True when the PREVIOUS assistant tool calls (carried in the next request
/// body) contain invalid arguments JSON.
pub fn prev_tool_calls_invalid(body: &[u8]) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(&String::from_utf8_lossy(body)) else { return false };
    let Some(msgs) = v.get("messages").and_then(Value::as_array) else { return false };
    for m in msgs.iter().rev() {
        if m.get("role").and_then(Value::as_str) == Some("assistant") {
            if let Some(tc) = m.get("tool_calls") {
                return SignalFeatures::tool_calls_invalid(&tc.to_string());
            }
            return false;
        }
    }
    false
}

// ------------------------------------------------------------------- store

#[derive(Debug, Clone)]
pub struct QualityRow {
    pub request_id: String,
    pub session_id: String,
    pub turn_index: i64,
    pub router_key: String,
    pub model: String,
    pub tier: String,
    pub ts_ms: i64,
    pub judge_score: Option<f64>,
    pub signals_score: f64,
    pub combined_score: f64,
    pub signals_json: String,
    pub scorer_version: i64,
}

/// One persisted repair quality-test result (per ref + config
/// fingerprint; see `repair::repair_quality_fingerprint`).
#[derive(Debug, Clone)]
pub struct RepairQualityRow {
    pub ref_str: String,
    pub resolved_ref: String,
    pub score: i64,
    pub band: String,
    pub cases: i64,
    pub ttft_ms: i64,
    pub ttlt_ms: i64,
    pub tested_at_ms: i64,
    pub fingerprint: String,
    pub scorer_version: i64,
}

const QUALITY_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS quality_scores (
  request_id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  turn_index INTEGER NOT NULL,
  router_key TEXT NOT NULL,
  model TEXT NOT NULL,
  tier TEXT NOT NULL,
  ts_ms INTEGER NOT NULL,
  judge_score REAL,
  signals_score REAL NOT NULL,
  combined_score REAL NOT NULL,
  signals_json TEXT NOT NULL,
  scorer_version INTEGER NOT NULL DEFAULT 2
);
CREATE INDEX IF NOT EXISTS idx_quality_session ON quality_scores(session_id, turn_index);
CREATE INDEX IF NOT EXISTS idx_quality_model ON quality_scores(model, tier, ts_ms);
CREATE TABLE IF NOT EXISTS repair_quality_tests (
  ref_str TEXT NOT NULL,
  resolved_ref TEXT NOT NULL,
  score INTEGER NOT NULL,
  band TEXT NOT NULL,
  cases INTEGER NOT NULL,
  ttft_ms INTEGER NOT NULL,
  ttlt_ms INTEGER NOT NULL,
  tested_at_ms INTEGER NOT NULL,
  fingerprint TEXT NOT NULL,
  scorer_version INTEGER NOT NULL,
  PRIMARY KEY (ref_str, fingerprint)
);
CREATE INDEX IF NOT EXISTS idx_repair_quality_ref ON repair_quality_tests(ref_str, tested_at_ms);
";

pub struct QualityStore {
    path: PathBuf,
    conn: std::sync::Mutex<Option<Connection>>,
}

impl std::fmt::Debug for QualityStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QualityStore").field("path", &self.path).finish()
    }
}

fn open_quality_conn(path: &Path) -> Result<Connection, StoreError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let conn = Connection::open(path).map_err(|e| StoreError::Db(e.to_string()))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; PRAGMA synchronous=NORMAL;")
        .map_err(|e| StoreError::Db(e.to_string()))?;
    conn.execute_batch(QUALITY_SCHEMA).map_err(|e| StoreError::Db(e.to_string()))?;
    // fixes9 migration: pre-existing DBs lack scorer_version; old rows are
    // pre-fix garbage (non-stream answers scored empty) — kept, versioned 1.
    let has_version: bool = {
        let mut stmt = conn.prepare("PRAGMA table_info(quality_scores)").map_err(|e| StoreError::Db(e.to_string()))?;
        let cols = stmt.query_map([], |r| r.get::<_, String>(1)).map_err(|e| StoreError::Db(e.to_string()))?;
        let mut found = false;
        for c in cols { if c.map_err(|e| StoreError::Db(e.to_string()))? == "scorer_version" { found = true; } }
        found
    };
    if !has_version {
        conn.execute("ALTER TABLE quality_scores ADD COLUMN scorer_version INTEGER NOT NULL DEFAULT 1", [])
            .map_err(|e| StoreError::Db(e.to_string()))?;
    }
    Ok(conn)
}

impl QualityStore {
    pub fn open(path: PathBuf) -> Result<Self, StoreError> {
        let conn = open_quality_conn(&path)?;
        Ok(Self { path, conn: std::sync::Mutex::new(Some(conn)) })
    }

    /// Open against the main store's DB directory as `quality.sqlite`
    /// beside `duskrouter.sqlite` (sibling file, own schema).
    pub fn beside(store: &Store) -> Result<Self, StoreError> {
        let _ = store;
        Err(StoreError::Db("use QualityStore::open with explicit path".to_string()))
    }

    fn with_conn<R>(&self, f: impl FnOnce(&Connection) -> Result<R, StoreError>) -> Result<R, StoreError> {
        let mut guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_none() {
            *guard = Some(open_quality_conn(&self.path)?);
        }
        let conn = guard.as_ref().unwrap();
        f(conn)
    }

    pub fn record(&self, row: &QualityRow) -> Result<(), StoreError> {
        self.with_conn(|c| {
            c.execute(
                "INSERT OR REPLACE INTO quality_scores (request_id, session_id, turn_index, router_key, model, tier, ts_ms, judge_score, signals_score, combined_score, signals_json, scorer_version) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![row.request_id, row.session_id, row.turn_index, row.router_key, row.model, row.tier, row.ts_ms, row.judge_score, row.signals_score, row.combined_score, row.signals_json, row.scorer_version],
            ).map_err(StoreError::from)?;
            Ok(())
        })
    }

    /// Normalize legacy `provider/model` keys to bare on read.
    pub fn normalized_model_rows(&self) -> Result<Vec<QualityRow>, StoreError> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT request_id, session_id, turn_index, router_key, model, tier, ts_ms, judge_score, signals_score, combined_score, signals_json, scorer_version FROM quality_scores WHERE scorer_version >= ?1 ORDER BY ts_ms",
            ).map_err(StoreError::from)?;
            let rows = stmt.query_map([SCORER_VERSION], |r| {
                Ok(QualityRow {
                    request_id: r.get(0)?, session_id: r.get(1)?, turn_index: r.get(2)?,
                    router_key: r.get(3)?, model: r.get(4)?, tier: r.get(5)?, ts_ms: r.get(6)?,
                    judge_score: r.get(7)?, signals_score: r.get(8)?, combined_score: r.get(9)?,
                    signals_json: r.get(10)?, scorer_version: r.get(11)?,
                })
            }).map_err(StoreError::from)?;
            let mut out = Vec::new();
            for row in rows {
                let mut row = row.map_err(StoreError::from)?;
                row.model = bare_model_key(&row.model);
                out.push(row);
            }
            Ok(out)
        })
    }

    /// Patch the previous turn with next-turn evidence; recompute combined
    /// with the default fit (keeps the stored judge score). Returns rows hit.
    pub fn apply_next_turn(&self, u: &NextTurnUpdate) -> Result<usize, StoreError> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT request_id, judge_score, signals_json FROM quality_scores WHERE session_id=?1 AND turn_index=?2",
            ).map_err(StoreError::from)?;
            let found: Vec<(String, Option<f64>, String)> = stmt.query_map(params![u.session_id, u.prev_turn_index], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            }).map_err(StoreError::from)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(StoreError::from)?;
            drop(stmt);
            let mut n = 0;
            for (req, judge, sig_json) in found {
                let mut sig = SignalFeatures::from_json(&sig_json);
                sig.apply_next(u.next_tool_failure, u.next_user_correction, u.invalid_tool_json);
                let combined = combined_score(judge, &sig);
                c.execute(
                    "UPDATE quality_scores SET combined_score=?1, signals_json=?2 WHERE request_id=?3",
                    params![combined, sig.to_json(), req],
                ).map_err(StoreError::from)?;
                n += 1;
            }
            Ok(n)
        })
    }

    pub fn rows_for_session(&self, session: &str) -> Result<Vec<QualityRow>, StoreError> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT request_id, session_id, turn_index, router_key, model, tier, ts_ms, judge_score, signals_score, combined_score, signals_json, scorer_version FROM quality_scores WHERE session_id=?1 AND scorer_version >= ?2 ORDER BY turn_index, ts_ms",
            ).map_err(StoreError::from)?;
            let rows = stmt.query_map(params![session, SCORER_VERSION], |r| {
                Ok(QualityRow {
                    request_id: r.get(0)?, session_id: r.get(1)?, turn_index: r.get(2)?,
                    router_key: r.get(3)?, model: r.get(4)?, tier: r.get(5)?, ts_ms: r.get(6)?,
                    judge_score: r.get(7)?, signals_score: r.get(8)?, combined_score: r.get(9)?,
                    signals_json: r.get(10)?, scorer_version: r.get(11)?,
                })
            }).map_err(StoreError::from)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(StoreError::from)?);
            }
            Ok(out)
        })
    }

    /// Persist one repair quality-test result, replacing any prior
    /// row for the same `(ref_str, fingerprint)`.
    pub fn upsert_repair_quality(&self, row: &RepairQualityRow) -> Result<(), StoreError> {
        self.with_conn(|c| {
            c.execute(
                "INSERT OR REPLACE INTO repair_quality_tests (ref_str, resolved_ref, score, band, cases, ttft_ms, ttlt_ms, tested_at_ms, fingerprint, scorer_version) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![row.ref_str, row.resolved_ref, row.score, row.band, row.cases, row.ttft_ms, row.ttlt_ms, row.tested_at_ms, row.fingerprint, row.scorer_version],
            ).map_err(StoreError::from)?;
            Ok(())
        })
    }

    /// Latest persisted repair quality-test row for `ref_str`
    /// (by `tested_at_ms`), if any.
    pub fn latest_repair_quality(
        &self,
        ref_str: &str,
    ) -> Result<Option<RepairQualityRow>, StoreError> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT ref_str, resolved_ref, score, band, cases, ttft_ms, ttlt_ms, tested_at_ms, fingerprint, scorer_version FROM repair_quality_tests WHERE ref_str=?1 ORDER BY tested_at_ms DESC LIMIT 1",
            ).map_err(StoreError::from)?;
            let mut rows = stmt.query_map([ref_str], |r| {
                Ok(RepairQualityRow {
                    ref_str: r.get(0)?,
                    resolved_ref: r.get(1)?,
                    score: r.get(2)?,
                    band: r.get(3)?,
                    cases: r.get(4)?,
                    ttft_ms: r.get(5)?,
                    ttlt_ms: r.get(6)?,
                    tested_at_ms: r.get(7)?,
                    fingerprint: r.get(8)?,
                    scorer_version: r.get(9)?,
                })
            }).map_err(StoreError::from)?;
            match rows.next() {
                Some(r) => Ok(Some(r.map_err(StoreError::from)?)),
                None => Ok(None),
            }
        })
    }

    pub fn count(&self) -> Result<i64, StoreError> {
        self.with_conn(|c| {
            c.query_row("SELECT COUNT(*) FROM quality_scores", [], |r| r.get(0))
                .map_err(StoreError::from)
        })
    }

    pub fn column_names(&self) -> Result<Vec<String>, StoreError> {
        self.with_conn(|c| {
            let mut stmt = c.prepare("PRAGMA table_info(quality_scores)").map_err(StoreError::from)?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1)).map_err(StoreError::from)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(StoreError::from)?);
            }
            Ok(out)
        })
    }
}

// ---------------------------------------------------------------- rollup

#[derive(Debug, Clone, Default)]
pub struct QualityTaskRow {
    pub router_key: Option<String>,
    pub tier: Option<String>,
    pub model: Option<String>,
    pub n_tasks: i64,
    pub n_scored: i64,
    pub n_requests: i64,
    pub cost_per_task: Option<f64>,
    pub quality_per_task: Option<f64>,
    pub quality_ci: Option<(f64, f64)>,
    pub not_enough_data: bool,
}

/// Task = one `(session_id, turn_index)` group (one user turn incl. its
/// tool loop). Cost per task = sum over rows of `row_list_cost`
/// (stored/attempts list cost, else catalog-token pricing via
/// `analytics::load_rates`); rows with no price at all stay unknown
/// (`None`) and are counted in `n_priced_rows`/`n_rows` denominators,
/// never silently $0. If ANY priced row exists for a model key the
/// per-task cost is the priced sum / tasks; a key with zero priced
/// rows reports `None` (unknown). Quality averages `combined_score`
/// over scored requests in task.
pub fn quality_rollup(store: &Store, q: &QualityStore, now_ms: i64) -> Result<Vec<QualityTaskRow>, StoreError> {
    quality_rollup_range(store, q, now_ms, "all")
}

/// Range names match `/api/savings` (`today` = ET midnight, `7d`,
/// `30d`, `all`); unknown ranges error instead of silently widening.
pub fn quality_range_from_ms(range: &str, now_ms: i64) -> Result<Option<i64>, StoreError> {
    Ok(match range {
        "today" => Some(et_today_midnight_quality_ms(now_ms)),
        "7d" => Some(now_ms - 7 * 86_400_000),
        "30d" => Some(now_ms - 30 * 86_400_000),
        "all" => None,
        other => return Err(StoreError::Db(format!("unknown range '{other}' (use today, 7d, 30d or all)"))),
    })
}

fn et_today_midnight_quality_ms(now_ms: i64) -> i64 {
    use chrono::TimeZone as _;
    let et = chrono_tz::America::New_York;
    let now_dt = chrono::DateTime::from_timestamp_millis(now_ms)
        .unwrap_or_else(chrono::Utc::now)
        .with_timezone(&et);
    let naive = now_dt
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap_or_else(|| now_dt.naive_local());
    et.from_local_datetime(&naive)
        .earliest()
        .map(|d| d.timestamp_millis())
        .unwrap_or(now_ms - 43_200_000)
}

pub fn quality_rollup_range(store: &Store, q: &QualityStore, now_ms: i64, range: &str) -> Result<Vec<QualityTaskRow>, StoreError> {
    let from_ms = quality_range_from_ms(range, now_ms)?;
    let since = from_ms.unwrap_or(i64::MIN);
    // Per-row list cost with catalog fallback (rows settled `unpriced`,
    // e.g. claude-bridge, are priced from catalog token rates instead
    // of silently counting $0). Session/turn come from decisions rows
    // joined by request via `savings_rows` (MIN-id deduped); rollup
    // re-groups by (session, turn, model, tier, router) using the
    // decision's own session/turn (savings_rows carries no turn, so
    // fall back to a direct read of session_id/turn_index from the
    // same deduped request set).
    let rates = crate::analytics::load_rates(store);
    let mut deduped_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let priced_rows = store.savings_rows(from_ms, None)?;
    // (session, turn, model, tier, router) -> (priced_sum, n_priced, n_all)
    let mut costs: BTreeMap<(String, i64, String, String, String), (f64, i64, i64)> = BTreeMap::new();
    let session_turn: BTreeMap<String, (String, i64)> = store.with_read(|c| {
        let mut stmt = c.prepare(
            "SELECT request_id, COALESCE(session_id,''), COALESCE(turn_index,0) FROM decisions WHERE is_shadow=0 AND ts_ms >= ?1",
        )?;
        let rows = stmt.query_map([since], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
        })?;
        let mut m = BTreeMap::new();
        for row in rows {
            let (rid, sess, turn) = row?;
            m.entry(rid).or_insert((sess, turn));
        }
        Ok(m)
    })?;
    for row in &priced_rows {
        if !deduped_ids.insert(row.request_id.clone()) {
            continue;
        }
        let (sess, turn) = session_turn
            .get(&row.request_id)
            .cloned()
            .unwrap_or_default();
        // Sessionless request: its own task (keyed by request_id), never
        // collapsed with unrelated ''-session requests at the same turn.
        let sess = if sess.is_empty() {
            format!("\u{1}req:{}", row.request_id)
        } else {
            sess
        };
        let key = (
            sess,
            turn,
            bare_model_key(&row.model.clone().unwrap_or_default()),
            row.tier.clone().unwrap_or_default(),
            row.router_key.clone(),
        );
        let e = costs.entry(key).or_insert((0.0, 0, 0));
        e.2 += 1;
        if let Some(c) = crate::analytics::row_list_cost(row, &rates) {
            e.0 += c;
            e.1 += 1;
        }
    }

    // quality per task
    #[derive(Default)]
    struct QAgg { sum: f64, n: i64, scored_tasks: std::collections::BTreeSet<(String, i64, String, String, String)> }
    let mut qagg: BTreeMap<(String, String, String), QAgg> = BTreeMap::new();
    let qrows = q.with_conn(|c| {
        let mut stmt = c.prepare(
            "SELECT session_id, turn_index, model, tier, router_key, combined_score FROM quality_scores WHERE ts_ms >= ?1 AND scorer_version >= ?2",
        )?;
        let rows = stmt.query_map(params![since, SCORER_VERSION], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?,
                r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, f64>(5)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })?;
    for (qi, (sess, turn, model, tier, router, score)) in qrows.into_iter().enumerate() {
        let model = bare_model_key(&model);
        // Sessionless quality row: its own task. The rollup query has no
        // request_id, so key by row position — each row is a distinct
        // request, so each gets a distinct task key.
        let sess = if sess.is_empty() {
            format!("\u{1}qrow:{qi}")
        } else {
            sess
        };
        let e = qagg.entry((router.clone(), tier.clone(), model.clone())).or_default();
        e.sum += score;
        e.n += 1;
        e.scored_tasks.insert((sess, turn, model.clone(), tier.clone(), router));
    }

    let mut out: Vec<QualityTaskRow> = Vec::new();
    // union of keys from costs and quality
    let mut keys: std::collections::BTreeSet<(String, String, String)> = std::collections::BTreeSet::new();
    for ((_, _, model, tier, router), _) in &costs {
        keys.insert((router.clone(), tier.clone(), model.clone()));
    }
    for k in qagg.keys() {
        keys.insert(k.clone());
    }
    for (router, tier, model) in keys {
        let (mut task_cost, mut task_count_req, mut tasks) = (0.0f64, 0i64, 0i64);
        let mut n_priced = 0i64;
        let mut task_set = std::collections::BTreeSet::new();
        for ((sess, turn, m, t, r), (cost, npriced, nall)) in &costs {
            if m == &model && t == &tier && r == &router {
                task_cost += cost;
                task_count_req += nall;
                n_priced += npriced;
                task_set.insert((sess.clone(), *turn));
            }
        }
        tasks = task_set.len() as i64;
        let qa = qagg.get(&(router.clone(), tier.clone(), model.clone()));
        let n_scored = qa.map(|a| a.scored_tasks.len() as i64).unwrap_or(0);
        let (quality, ci) = match qa {
            Some(a) if a.n > 0 => {
                let mean = a.sum / a.n as f64;
                // fixes9: a CI needs >= 2 scored tasks; one score =
                // zero-width interval that reads as settled truth.
                let ci = if n_scored >= 2 {
                    let se = (mean * (1.0 - mean) / a.n as f64).sqrt();
                    Some(((mean - 1.96 * se).max(0.0), (mean + 1.96 * se).min(1.0)))
                } else { None };
                (Some(mean), ci)
            }
            _ => (None, None),
        };
        out.push(QualityTaskRow {
            router_key: Some(router),
            tier: Some(tier),
            model: Some(model),
            n_tasks: tasks,
            n_scored,
            n_requests: task_count_req,
            cost_per_task: if tasks > 0 && n_priced > 0 { Some(task_cost / tasks as f64) } else { None },
            quality_per_task: quality,
            quality_ci: ci,
            not_enough_data: n_scored < MIN_TASKS_FOR_SCORE,
        });
    }
    Ok(out)
}

/// Convenience: build a `QualityStore` path beside the main DB file.
pub fn quality_db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("quality.sqlite")
}

pub fn init_quality_store(data_dir: &Path) -> Result<Arc<QualityStore>, StoreError> {
    Ok(Arc::new(QualityStore::open(quality_db_path(data_dir))?))
}

#[cfg(test)]
mod tab_fix_tests {
    use super::*;
    #[test]
    fn with_wording_rejects_public_url() {
        assert!(LocalQualityJudge::with_wording("https://8.8.8.8/v1/systemone", "m", QualityWording::default()).is_err());
        assert!(LocalQualityJudge::with_wording("http://127.0.0.1:9/v1/systemone", "m", QualityWording::default()).is_ok());
    }

    /// C1 obfuscation parity: the pinned quality-judge client egress
    /// carries the neutral `node-fetch/2.6.9` UA (like generic egress),
    /// never the branded `duskrouter-quality/1.0`. Captures the UA the
    /// judge server actually receives on the grade request.
    #[tokio::test]
    async fn pinned_quality_client_sends_neutral_user_agent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<Option<String>>();
        let tx_cell = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
        let tx_for_handler = tx_cell.clone();
        let app = axum::Router::new().route(
            "/v1/systemone",
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                let cell = tx_for_handler.clone();
                async move {
                    let ua = headers.get("user-agent").and_then(|v| v.to_str().ok()).map(str::to_string);
                    if let Some(tx) = cell.lock().unwrap().take() {
                        let _ = tx.send(ua);
                    }
                    axum::Json(json!({"answers": {"quality": {"noul": 0.5}}}))
                }
            }),
        );
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let judge = LocalQualityJudge::new(&format!("http://{addr}/v1/systemone"), "m").unwrap();
        judge.grade("state").await.expect("grade succeeds against capture server");
        let ua = rx.await.expect("UA captured").expect("user-agent header present");
        assert_eq!(ua, "node-fetch/2.6.9", "pinned quality client must send neutral UA, no duskrouter brand");
    }
}
