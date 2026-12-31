//! Published benchmark scores by model (AA Intelligence Index, AA-Omniscience,
//! DeepSWE, Terminal-Bench 4.1). Bundled snapshot in `data/benchmarks.json`;
//! a runtime override file `<data-dir>/benchmarks.json` (same shape, `models`
//! array) replaces bundled rows by normalized model id so numbers can be
//! updated without a rebuild. Only published numbers are stored; missing
//! scores stay `None` and render blank.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq)]
pub struct BenchScores {
    pub model: String,
    pub aa_intelligence_index: Option<f64>,
    pub aa_omniscience_net: Option<f64>,
    pub aa_omniscience_accuracy: Option<f64>,
    pub aa_omniscience_hallucination_rate: Option<f64>,
    pub deepswe_pass_at_1: Option<f64>,
    pub deepswe_effort: Option<String>,
    pub terminal_bench_4_1: Option<f64>,
    pub effort: Option<String>,
    pub source_url: Option<String>,
    pub deepswe_source_url: Option<String>,
    pub as_of: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BenchFile {
    #[serde(default)]
    models: Vec<RawModel>,
}

#[derive(Debug, Deserialize)]
struct RawModel {
    model: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    aa_intelligence_index: Option<f64>,
    #[serde(default)]
    aa_omniscience: Option<RawOmni>,
    #[serde(default)]
    deepswe: Option<RawDeepswe>,
    #[serde(default)]
    terminal_bench_4_1: Option<f64>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    source_url: Option<String>,
    #[serde(default)]
    deepswe_source_url: Option<String>,
    #[serde(default)]
    as_of: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawOmni {
    #[serde(default)]
    net: Option<f64>,
    #[serde(default)]
    accuracy: Option<f64>,
    #[serde(default)]
    hallucination_rate: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RawDeepswe {
    #[serde(default)]
    pass_at_1: Option<f64>,
    #[serde(default)]
    effort: Option<String>,
}

/// Strip provider prefix (`opencode-go/…`, `claude-bridge/…`), `#effort`
/// suffix (`…#high`), surrounding whitespace/quotes, then lowercase.
/// `Auto`, `lead-agent-router`, `sub-agent-router` have no published row.
pub fn normalize_model_id(id: &str) -> String {
    let mut s = id.trim().trim_matches('"').trim();
    if let Some((head, _)) = s.split_once('#') {
        s = head.trim();
    }
    if let Some((_, tail)) = s.rsplit_once('/') {
        if !tail.is_empty() {
            s = tail;
        }
    }
    let s = s.trim().to_ascii_lowercase();
    // Same explicit alias as config_store::normalized_model_key.
    if s == "hy4.1-flash" {
        "hy4-flash".to_string()
    } else {
        s
    }
}

fn finite(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite())
}

fn raw_to_scores(raw: &RawModel) -> BenchScores {
    let omni = raw.aa_omniscience.as_ref();
    let deep = raw.deepswe.as_ref();
    BenchScores {
        model: normalize_model_id(&raw.model),
        aa_intelligence_index: finite(raw.aa_intelligence_index),
        aa_omniscience_net: omni.and_then(|o| finite(o.net)),
        aa_omniscience_accuracy: omni.and_then(|o| finite(o.accuracy)),
        aa_omniscience_hallucination_rate: omni.and_then(|o| finite(o.hallucination_rate)),
        deepswe_pass_at_1: deep.and_then(|d| finite(d.pass_at_1)),
        deepswe_effort: deep.and_then(|d| d.effort.clone()).filter(|s| !s.is_empty()),
        terminal_bench_4_1: finite(raw.terminal_bench_4_1),
        effort: raw.effort.clone().filter(|s| !s.is_empty()),
        source_url: raw.source_url.clone().filter(|s| !s.is_empty()),
        deepswe_source_url: raw.deepswe_source_url.clone().filter(|s| !s.is_empty()),
        as_of: raw.as_of.clone().filter(|s| !s.is_empty()),
    }
}

fn parse_bench_file(text: &str) -> BTreeMap<String, BenchScores> {
    let mut out: BTreeMap<String, BenchScores> = BTreeMap::new();
    let Ok(file) = serde_json::from_str::<BenchFile>(text) else {
        return out;
    };
    for raw in &file.models {
        let key = normalize_model_id(&raw.model);
        if key.is_empty() {
            continue;
        }
        let scores = raw_to_scores(raw);
        out.entry(key).or_insert_with(|| scores.clone());
        for alias in &raw.aliases {
            let akey = normalize_model_id(alias);
            if !akey.is_empty() {
                out.entry(akey).or_insert_with(|| scores.clone());
            }
        }
    }
    out
}

static BUNDLED: OnceLock<BTreeMap<String, BenchScores>> = OnceLock::new();

fn bundled() -> &'static BTreeMap<String, BenchScores> {
    BUNDLED.get_or_init(|| parse_bench_file(include_str!("../data/benchmarks.json")))
}

/// Bundled scores for `model_id` (provider/`#effort`-insensitive).
pub fn lookup(model_id: &str) -> Option<&'static BenchScores> {
    let key = normalize_model_id(model_id);
    if key.is_empty() {
        return None;
    }
    // ponytail: leak-free static lookup; override rows never merged here.
    bundled().get(&key)
}

/// All bundled rows keyed by normalized model id (aliases included).
pub fn all() -> &'static BTreeMap<String, BenchScores> {
    bundled()
}

/// Load override rows from `<data_dir>/benchmarks.json` (`models` array,
/// same shape as the bundled file). Rows replace bundled rows by
/// normalized model id. Returns the merged map (bundled + overrides);
/// missing/invalid file yields bundled rows only.
pub fn load_with_override(data_dir: &Path) -> BTreeMap<String, BenchScores> {
    let mut merged = bundled().clone();
    let path = data_dir.join("benchmarks.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return merged;
    };
    for (key, scores) in parse_bench_file(&text) {
        merged.insert(key, scores);
    }
    merged
}

/// Override-aware lookup: checks `<data_dir>/benchmarks.json` first,
/// falls back to the bundled snapshot. Call the `lookup` static for
/// the hot path; use this only when a data dir is available.
pub fn lookup_with_override(model_id: &str, data_dir: &Path) -> Option<BenchScores> {
    let key = normalize_model_id(model_id);
    if key.is_empty() {
        return None;
    }
    load_with_override(data_dir).get(&key).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_strips_provider_and_effort() {
        let a = lookup("opencode-go/claude-opus-5-6#high").expect("opus row");
        assert_eq!(a.model, "claude-opus-5-6");
        assert_eq!(a.aa_intelligence_index, Some(65.0));
        assert_eq!(a.terminal_bench_4_1, Some(73.7));
        // 5-6 must not borrow the DeepSWE score published for claude-opus-5.
        assert_eq!(a.deepswe_pass_at_1, None);
        let bare = lookup("claude-opus-5-6").expect("bare");
        assert_eq!(bare.aa_intelligence_index, Some(65.0));
        assert!(lookup("claude-bridge/claude-sonnet-5-6#max").is_some());
    }

    #[test]
    fn lookup_resolves_aliases() {
        // Hy4 Flash: live id is bare hy4-flash, AA slug is tencent-hy4-flash.
        assert_eq!(lookup("opencode-go/hy4-flash").unwrap().aa_intelligence_index, Some(22.0));
        assert_eq!(lookup("tencent-hy4-flash").unwrap().aa_intelligence_index, Some(22.0));
    }

    #[test]
    fn claude_5_6_ids_do_not_receive_claude_5_deepswe_scores() {
        // DeepSWE publishes claude-opus-5 / claude-sonnet-5; the 5-6 versions
        // are different models and must not borrow those scores.
        let opus56 = lookup("claude-opus-5-6").expect("opus-5-6 row");
        assert_eq!(opus56.deepswe_pass_at_1, None);
        assert_eq!(opus56.deepswe_effort, None);
        assert_eq!(opus56.aa_intelligence_index, Some(65.0));
        let sonnet56 = lookup("claude-sonnet-5-6").expect("sonnet-5-6 row");
        assert_eq!(sonnet56.deepswe_pass_at_1, None);
        assert_eq!(sonnet56.deepswe_effort, None);
        assert_eq!(sonnet56.aa_intelligence_index, Some(59.0));
        // Via provider/#effort forms too.
        assert_eq!(
            lookup("anthropic/claude-opus-5.6").unwrap().deepswe_pass_at_1,
            None
        );
        assert_eq!(
            lookup("anthropic/claude-sonnet-5.6#max").unwrap().deepswe_pass_at_1,
            None
        );
    }

    #[test]
    fn claude_5_ids_keep_their_own_scores() {
        let opus5 = lookup("claude-opus-5").expect("opus-5 row");
        assert_eq!(opus5.model, "claude-opus-5");
        assert_eq!(opus5.deepswe_pass_at_1, Some(73.65));
        assert_eq!(opus5.aa_omniscience_accuracy, Some(60.87));
        let sonnet5 = lookup("claude-sonnet-5").expect("sonnet-5 row");
        assert_eq!(sonnet5.model, "claude-sonnet-5");
        assert_eq!(sonnet5.deepswe_pass_at_1, Some(53.85));
        assert_eq!(sonnet5.terminal_bench_4_1, Some(14.6));
    }

    #[test]
    fn openrouter_and_deepswe_coverage_resolves() {
        // OpenRouter id forms resolve onto the same rows.
        assert_eq!(lookup("anthropic/claude-opus-5").unwrap().deepswe_pass_at_1, Some(73.65));
        assert_eq!(lookup("openai/gpt-5.5").unwrap().deepswe_pass_at_1, Some(67.04));
        assert_eq!(lookup("qwen/qwen3.8-max").unwrap().deepswe_pass_at_1, Some(57.46));
        assert_eq!(lookup("google/gemini-3.8-flash").unwrap().deepswe_pass_at_1, Some(73.83));
        assert_eq!(lookup("x-ai/grok-4.6").unwrap().deepswe_pass_at_1, Some(67.48));
        assert_eq!(lookup("z-ai/glm-5.3").unwrap().deepswe_pass_at_1, Some(68.96));
        assert_eq!(lookup("deepseek/deepseek-v4-flash").unwrap().deepswe_pass_at_1, Some(53.32));
        // DeepSeek v4.1 flash is a different version: no DeepSWE score.
        assert_eq!(lookup("deepseek/deepseek-v4.1-flash").unwrap().deepswe_pass_at_1, None);
    }

    #[test]
    fn missing_scores_stay_none() {
        let h = lookup("claude-haiku-5-5").unwrap();
        assert_eq!(h.deepswe_pass_at_1, None);
        let d = lookup("deepseek-v4.1-flash").unwrap();
        assert_eq!(d.deepswe_pass_at_1, None);
        // Net score is chart-only; never derived from accuracy/hallucination.
        assert_eq!(d.aa_omniscience_net, None);
        assert_eq!(d.aa_omniscience_accuracy, Some(38.77));
        assert_eq!(d.aa_omniscience_hallucination_rate, Some(64.18));
    }

    #[test]
    fn routers_and_unknown_return_none() {
        assert!(lookup("Auto").is_none());
        assert!(lookup("lead-agent-router").is_none());
        assert!(lookup("sub-agent-router").is_none());
        assert!(lookup("gpt-9-ultra").is_none());
        assert!(lookup("").is_none());
    }

    #[test]
    fn normalize_cases() {
        assert_eq!(normalize_model_id("  Opencode-Go/GLM-5.3-Flash#MAX "), "glm-5.3-flash");
        assert_eq!(normalize_model_id("\"claude-opus-5-6\""), "claude-opus-5-6");
        assert_eq!(normalize_model_id("claude-opus-5-6#"), "claude-opus-5-6");
    }

    #[test]
    fn lookup_resolves_hy4_dot1_flash_to_hy4_flash() {
        let aliased = lookup("opendesign/hy4.1-flash").expect("opendesign hy4.1-flash resolves");
        let canonical = lookup("opencode-go/hy4-flash#high").expect("hy4-flash resolves");
        assert_eq!(aliased.model, "hy4-flash");
        assert_eq!(aliased.aa_intelligence_index, canonical.aa_intelligence_index);
        assert_eq!(lookup("hy4.1-flash").unwrap().model, "hy4-flash");
    }

    #[test]
    fn override_replaces_bundled_row() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("benchmarks.json"),
            r#"{"models":[{"model":"claude-opus-5-6","aa_intelligence_index":99,"aa_omniscience":{"accuracy":50.0},"terminal_bench_4_1":1.5}]}"#,
        )
        .unwrap();
        let got = lookup_with_override("opencode-go/claude-opus-5-6#high", dir.path()).unwrap();
        assert_eq!(got.aa_intelligence_index, Some(99.0));
        assert_eq!(got.terminal_bench_4_1, Some(1.5));
        // Bundled static lookup is untouched by the override.
        assert_eq!(lookup("claude-opus-5-6").unwrap().aa_intelligence_index, Some(65.0));
    }

    #[test]
    fn override_missing_file_falls_back_to_bundled() {
        let dir = tempfile::tempdir().unwrap();
        let got = lookup_with_override("kimi-k3.2-flash", dir.path()).unwrap();
        assert_eq!(got.aa_intelligence_index, Some(44.0));
    }
}
