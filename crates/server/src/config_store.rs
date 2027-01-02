//! Plan Task 3: Config store — atomic save, mtime poll, ArcSwap, last-good.
//! Plan Task 8: config validation + panel-save preservation.
//!
//! Single write path (9.2): validate → build `RuntimeConfig` →
//! `config.json.tmp` → fsync file+dir → `.bak-<ts>` copy → rename over
//! `config.json` → `ArcSwap::store`. External edits are picked up by a
//! 2 s `(mtime,size)` poll; a bad external file keeps the last-good
//! snapshot serving and sets the GUI banner flag (`last_error`).
//! 22 shape: the `duskrouter` namespace is flat (one nesting level);
//! the inherited model-selector shape stays exactly as core parses it.
//! Runtime is multi-threaded (21): readers take lock-free `ArcSwap`
//! snapshots; the poll runs on its own spawned task.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use autorouter_core_impl::config::{parse_config_value, Mode, TIER_NAMES};
use autorouter_core_impl::merged_config::parse_merged_config;
use autorouter_core_impl::panel_save::merge_panel_save;
use autorouter_core_impl::selector::validate_selector_config;
use autorouter_core_impl::ModelRef;
use serde_json::{json, Map, Value};

/// One ordered judge fallback (`duskrouter.jevFallbacks[i]`): a
/// provider-kind id, a model id (no `#` variant separator here —
/// variant ids carry one `#` already shaped by the picker), and an
/// optional display name. Never carries keys (those stay on the
/// connection the provider resolves through).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JevFallback {
    pub provider: String,
    pub model: String,
    pub name: String,
    /// Reasoning effort (`""` = unset; allowlist in
    /// [`parse_jev_fallbacks`]); sent as `reasoning_effort` only on
    /// non-shim (never local-judge) fallback attempts.
    pub reasoning: String,
}

/// Max `duskrouter.jevFallbacks` entries (ordering is position).
pub const MAX_JEV_FALLBACKS: usize = 8;

/// Parse `duskrouter.jevFallbacks` (absent/null/empty -> empty).
/// Strict shape: array of objects with exactly `provider`/`model`/
/// optional `name`/`reasoning`; provider one of `local-judge`,
/// `openrouter`, `opencode-zen` (exact match); model trimmed
/// non-empty, <=200 chars, no `#`; name trimmed, <=80 chars;
/// reasoning (absent/null -> `""`) one of
/// `""`/`low`/`medium`/`high`/`xhigh`/`max`, case-insensitive,
/// stored lowercase. Every error starts `duskrouter.jevFallbacks:`.
pub fn parse_jev_fallbacks(raw: Option<&Value>) -> Result<Vec<JevFallback>, String> {
    let err = |msg: String| Err(format!("duskrouter.jevFallbacks: {msg}"));
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(arr) = raw.as_array() else {
        return err(format!("must be an array, got {raw}"));
    };
    if arr.len() > MAX_JEV_FALLBACKS {
        return err(format!(
            "must have at most {MAX_JEV_FALLBACKS} entries, got {}",
            arr.len()
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return err(format!("entry {i} must be an object, got {item}"));
        };
        for key in obj.keys() {
            if !matches!(key.as_str(), "provider" | "model" | "name" | "reasoning") {
                return err(format!("entry {i} has unknown key \"{key}\""));
            }
        }
        let bad = |what: &str| err(format!("entry {i}: {what}"));
        let Some(provider) = obj.get("provider").and_then(Value::as_str).filter(|s| {
            matches!(*s, "local-judge" | "openrouter" | "opencode-zen")
        }) else {
            return bad("provider must be one of \"local-judge\", \"openrouter\", \"opencode-zen\"");
        };
        let Some(model) = obj.get("model").and_then(Value::as_str) else {
            return bad("model must be a string");
        };
        let model = model.trim();
        if model.is_empty() {
            return bad("model must be non-empty");
        }
        if model.chars().count() > 200 {
            return bad("model must be at most 200 characters");
        }
        if model.contains('#') {
            return bad("model must not contain '#'");
        }
        let name = match obj.get("name") {
            None | Some(Value::Null) => String::new(),
            Some(v) => {
                let Some(n) = v.as_str() else {
                    return bad("name must be a string");
                };
                let n = n.trim();
                if n.chars().count() > 80 {
                    return bad("name must be at most 80 characters");
                }
                n.to_string()
            }
        };
        let reasoning = match obj.get("reasoning") {
            None | Some(Value::Null) => String::new(),
            Some(v) => {
                let Some(r) = v.as_str() else {
                    return bad("reasoning must be string");
                };
                let r = r.trim().to_ascii_lowercase();
                if !matches!(r.as_str(), "" | "low" | "medium" | "high" | "xhigh" | "max") {
                    return bad(
                        "reasoning must be one of \"\", \"low\", \"medium\", \"high\", \"xhigh\", \"max\"",
                    );
                }
                r
            }
        };
        out.push(JevFallback {
            provider: provider.to_string(),
            model: model.to_string(),
            name,
            reasoning,
        });
    }
    Ok(out)
}

/// Keys that may never name a `duskrouter.routers` router: the chat
/// "auto" surface and the decision endpoints' own identities (a
/// router so named would collide with request-model matching).
pub const RESERVED_ROUTER_KEYS: [&str; 4] =
    ["auto", "systemone", "judge", "duskrouter-judge"];

/// Validate `duskrouter.routers` named decision/transcription/speech/repair
/// routers. Entries without a `kind` are legacy per-router chat
/// overrides (repick/baseline/connections extras read elsewhere)
/// and pass untouched; an entry carrying `kind` opts into the
/// named-router contract and is strict:
/// - key is a valid slug (`gui::is_valid_router_key`: slugify == key)
///   and not reserved ([`RESERVED_ROUTER_KEYS`]);
/// - no duplicate with an `auto.routers` key (one slug namespace);
/// - `kind` is `decision`, `transcription`, `speech`, or `repair`;
/// - `chain` (when present) is an ordered array of refs: audio kinds
///   must parse via `AudioRef::parse` (conn/model, the
///   `duskrouter.audio` rule); decision allows conn/model and bare
///   grouped keys (`parse_ref_string`, grouped-only design);
/// - `judge` is decision-only; when present it carries a strict
///   provider/model(/name/url) block plus at most
///   [`MAX_JEV_FALLBACKS`] `fallbacks` (same shape/cap as
///   `duskrouter.jevFallbacks`).
pub fn validate_named_routers(doc: &Value) -> Result<(), String> {
    let err = |msg: String| Err(format!("duskrouter.routers: {msg}"));
    let Some(routers) = doc
        .get("duskrouter")
        .and_then(|d| d.get("routers"))
        .filter(|v| !v.is_null())
    else {
        return Ok(());
    };
    let Some(routers) = routers.as_object() else {
        return err(format!("must be an object map key -> router, got {routers}"));
    };
    let auto_keys: std::collections::HashSet<String> = doc
        .get("auto")
        .and_then(|a| a.get("routers"))
        .and_then(|r| r.as_object())
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    for (key, entry) in routers {
        let label = format!("duskrouter.routers.{key}");
        let Some(obj) = entry.as_object() else {
            return Err(format!("{label}: router must be an object, got {entry}"));
        };
        let Some(kind) = obj.get("kind").filter(|v| !v.is_null()) else {
            // Legacy per-router override (no kind): untouched.
            continue;
        };
        if !crate::gui::is_valid_router_key(key) {
            return Err(format!(
                "{label}: router key is not slug-safe (must match slugify_router_id)"
            ));
        }
        if RESERVED_ROUTER_KEYS.contains(&key.as_str()) {
            return Err(format!("{label}: router key is reserved"));
        }
        if auto_keys.contains(key) {
            return Err(format!(
                "{label}: router key duplicates auto.routers.{key} (one slug namespace)"
            ));
        }
        let Some(kind) = kind.as_str() else {
            return Err(format!("{label}.kind: must be a string, got {kind}"));
        };
        if !matches!(kind, "decision" | "transcription" | "speech" | "repair") {
            return Err(format!(
                "{label}.kind: must be \"decision\", \"transcription\", \"speech\", or \"repair\", got {kind:?}"
            ));
        }
        if let Some(chain) = obj.get("chain").filter(|v| !v.is_null()) {
            let Some(arr) = chain.as_array() else {
                return Err(format!("{label}.chain: must be an array of refs, got {chain}"));
            };
            for (i, item) in arr.iter().enumerate() {
                let bad = format!("{label}.chain[{i}]: must be a parseable ref, got {item}");
                let Some(s) = item.as_str() else {
                    return Err(bad);
                };
                let ok = if kind == "decision" {
                    autorouter_core_impl::config::parse_ref_string(s).is_some()
                } else if kind == "repair" {
                    // Repair chains also accept bare grouped keys.
                    repair_ref_ok(s)
                } else {
                    crate::audio::AudioRef::parse(s).is_some()
                };
                if !ok {
                    return Err(bad);
                }
            }
        }
        let judge = obj.get("judge").filter(|v| !v.is_null());
        if kind != "decision" && judge.is_some() {
            return Err(format!(
                "{label}.judge: only decision routers carry a judge block"
            ));
        }
        if let Some(judge) = judge {
            validate_named_router_judge(&label, judge)?;
        }
    }
    Ok(())
}

/// Whether `name` may serve as the legacy transcription chain's
/// custom callable name (`duskrouter.audio.transcriptionName`):
/// trimmed non-empty, no `/` or whitespace, not a reserved router
/// key, and no case-insensitive collision with a
/// `duskrouter.routers` key.
pub(crate) fn valid_audio_callable_name(config: &Value, name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    if RESERVED_ROUTER_KEYS.iter().any(|k| k.eq_ignore_ascii_case(trimmed)) {
        return false;
    }
    match config.pointer("/duskrouter/routers").and_then(Value::as_object) {
        Some(routers) => !routers.keys().any(|k| k.eq_ignore_ascii_case(trimmed)),
        None => true,
    }
}

/// Whether `name` may serve as the repair profile's custom callable
/// name (`duskrouter.audio.repairName`): the `valid_audio_callable_name`
/// rules plus no case-insensitive collision with the explicit
/// `transcriptionName` override (two aliases must never resolve to
/// different endpoints).
pub(crate) fn valid_repair_callable_name(config: &Value, name: &str) -> bool {
    if !valid_audio_callable_name(config, name) {
        return false;
    }
    let trimmed = name.trim();
    match config
        .pointer("/duskrouter/audio/transcriptionName")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        Some(existing) if !existing.is_empty() => !existing.eq_ignore_ascii_case(trimmed),
        _ => true,
    }
}

/// Repair refs accept `conn/model` **or** a bare grouped key
/// (no `/`), which resolves to live group members at request time.
fn repair_ref_ok(s: &str) -> bool {
    crate::audio::AudioRef::parse(s).is_some() || crate::repair::is_bare_group_key(s)
}

/// Validate the transcription-repair config: the
/// `duskrouter.audio.repair` chain (`conn/model` refs or bare
/// grouped keys) and the optional `duskrouter.repair`
/// profile object `{tiers, allowThinkingOnly, ttftPollIntervalSecs,
/// screening}`. Absent profile is fine (runtime derives the default
/// from the chain); a present profile is strict: `tiers` an array of
/// `{name (non-empty), models}` with parseable refs,
/// `allowThinkingOnly` a bool, `ttftPollIntervalSecs` an integer
/// 0..=3600 (0 disables cloud TTFT polling), `screening` an object of
/// non-negative integers (`tieMarginP90`, `simpleMaxWords`).
pub fn validate_repair_profile(doc: &Value) -> Result<(), String> {
    // Optional custom callable name for the repair profile: absent/
    // null is fine; present (even empty) must be valid, so the GUI
    // clears by removing the key (mirrors transcriptionName).
    if let Some(raw) = doc.pointer("/duskrouter/audio/repairName") {
        if !raw.is_null()
            && !raw
                .as_str()
                .is_some_and(|s| valid_repair_callable_name(doc, s))
        {
            return Err(format!(
                "duskrouter.audio.repairName: must be a non-empty callable name with no '/' or whitespace, not reserved and not a named router key, got {raw}"
            ));
        }
    }
    if let Some(chain) = doc.pointer("/duskrouter/audio/repair").filter(|v| !v.is_null()) {
        let Some(arr) = chain.as_array() else {
            return Err(format!("duskrouter.audio.repair: must be array of strings, got {chain}"));
        };
        for (i, item) in arr.iter().enumerate() {
            match item.as_str() {
                Some(s) if repair_ref_ok(s) => {}
                _ => {
                    return Err(format!(
                        "duskrouter.audio.repair[{i}]: must be \"<connection>/<model>\" ref or bare grouped model key, got {item}"
                    ))
                }
            }
        }
    }
    let Some(profile) = doc.pointer("/duskrouter/repair").filter(|v| !v.is_null()) else {
        return Ok(());
    };
    let Some(obj) = profile.as_object() else {
        return Err(format!("duskrouter.repair: must be object, got {profile}"));
    };
    for k in obj.keys() {
        if !matches!(k.as_str(), "tiers" | "allowThinkingOnly" | "ttftPollIntervalSecs" | "screening") {
            return Err(format!("duskrouter.repair: unknown key \"{k}\""));
        }
    }
    if let Some(tiers) = obj.get("tiers").filter(|v| !v.is_null()) {
        let Some(arr) = tiers.as_array() else {
            return Err(format!("duskrouter.repair.tiers: must be an array, got {tiers}"));
        };
        for (i, tier) in arr.iter().enumerate() {
            let label = format!("duskrouter.repair.tiers[{i}]");
            let Some(tobj) = tier.as_object() else {
                return Err(format!("{label}: must be an object, got {tier}"));
            };
            for k in tobj.keys() {
                if !matches!(k.as_str(), "name" | "models") {
                    return Err(format!("{label}: unknown key \"{k}\""));
                }
            }
            let Some(name) = tobj.get("name").and_then(Value::as_str) else {
                return Err(format!("{label}.name: must be a non-empty string"));
            };
            if name.trim().is_empty() {
                return Err(format!("{label}.name: must be a non-empty string"));
            }
            if let Some(models) = tobj.get("models").filter(|v| !v.is_null()) {
                let Some(marr) = models.as_array() else {
                    return Err(format!("{label}.models: must be an array of refs, got {models}"));
                };
                for (j, item) in marr.iter().enumerate() {
                    match item.as_str() {
                        Some(s) if repair_ref_ok(s) => {}
                        _ => {
                            return Err(format!(
                                "{label}.models[{j}]: must be \"<connection>/<model>\" ref or bare grouped model key, got {item}"
                            ))
                        }
                    }
                }
            }
        }
    }
    if let Some(v) = obj.get("allowThinkingOnly").filter(|v| !v.is_null()) {
        if !v.is_boolean() {
            return Err(format!("duskrouter.repair.allowThinkingOnly: must be a bool, got {v}"));
        }
    }
    if let Some(v) = obj.get("ttftPollIntervalSecs").filter(|v| !v.is_null()) {
        match v.as_u64() {
            Some(n) if n <= 3600 => {}
            _ => {
                return Err(format!(
                    "duskrouter.repair.ttftPollIntervalSecs: must be an integer 0..=3600, got {v}"
                ))
            }
        }
    }
    if let Some(screening) = obj.get("screening").filter(|v| !v.is_null()) {
        let Some(sobj) = screening.as_object() else {
            return Err(format!("duskrouter.repair.screening: must be an object, got {screening}"));
        };
        for k in sobj.keys() {
            if !matches!(k.as_str(), "tieMarginP90" | "simpleMaxWords") {
                return Err(format!("duskrouter.repair.screening: unknown key \"{k}\""));
            }
        }
        for k in ["tieMarginP90", "simpleMaxWords"] {
            if let Some(v) = sobj.get(k).filter(|v| !v.is_null()) {
                if v.as_u64().is_none() {
                    return Err(format!("duskrouter.repair.screening.{k}: must be a non-negative integer, got {v}"));
                }
            }
        }
    }
    Ok(())
}

/// Strict shape for one named decision router's `judge` block:
/// provider one of shim/openrouter/custom (the `jevFallbacks`
/// provider tokens local-judge/openrouter/opencode-zen are accepted
/// only via the legacy `duskrouter.jevFallbacks` list, not here —
/// the judge block materializes into `jev*` singletons whose
/// vocabulary is shim/openrouter/custom), model trimmed non-empty,
/// <=200 chars, no `#`; optional name <=80 chars and optional url
/// string <=512 chars; optional `fallbacks` array validated by
/// [`parse_jev_fallbacks`] (<=8, same entry shape).
fn validate_named_router_judge(label: &str, judge: &Value) -> Result<(), String> {
    let bad = |what: &str| Err(format!("{label}.judge: {what}"));
    let Some(obj) = judge.as_object() else {
        return Err(format!("{label}.judge: must be an object, got {judge}"));
    };
    for k in obj.keys() {
        if !matches!(k.as_str(), "provider" | "model" | "name" | "url" | "fallbacks") {
            return Err(format!("{label}.judge: unknown key \"{k}\""));
        }
    }
    let Some(provider) = obj.get("provider").and_then(Value::as_str) else {
        return bad("provider must be string");
    };
    if crate::jev::JevProvider::parse_strict(provider).is_none() {
        return bad("provider must be one of \"shim\", \"openrouter\", \"custom\"");
    }
    let Some(model) = obj.get("model").and_then(Value::as_str) else {
        return bad("model must be string");
    };
    let model = model.trim();
    if model.is_empty() {
        return bad("model must be non-empty");
    }
    if model.chars().count() > 200 {
        return bad("model must be at most 200 characters");
    }
    if model.contains('#') {
        return bad("model must not contain '#'");
    }
    if let Some(name) = obj.get("name").filter(|v| !v.is_null()) {
        let Some(n) = name.as_str() else {
            return bad("name must be string");
        };
        if n.trim().chars().count() > 80 {
            return bad("name must be at most 80 characters");
        }
    }
    if let Some(url) = obj.get("url").filter(|v| !v.is_null()) {
        let Some(u) = url.as_str() else {
            return bad("url must be string");
        };
        if u.trim().chars().count() > 512 {
            return bad("url must be at most 512 characters");
        }
    }
    if let Some(fb) = obj.get("fallbacks") {
        parse_jev_fallbacks(Some(fb))
            .map_err(|e| format!("{label}.judge: fallbacks: {}", e.trim_start_matches("duskrouter.jevFallbacks:")))?;
    }
    Ok(())
}

/// Designate the named decision router `key` as DuskRouter's active
/// judge: copy its `judge` block into the `duskrouter.jev*`
/// singletons (`jevProvider`/`jevModel`, plus `jevName`/`jevUrl`/
/// `jevFallbacks` from the block) and set
/// `duskrouter.jevRouterKey = key`. Absent `name`/`url`/`fallbacks`
/// clear the saved singletons (a stale name/endpoint/list from the
/// previous judge must not survive designation); unrelated fields
/// (`jevTimeoutMs` etc.) are preserved, so
/// `decision_models::active_judge` resolves to the named router's
/// judge afterwards with no runtime-path change. Errors (missing
/// router, non-decision kind, no judge block, bad provider/model)
/// leave `doc` unmodified.
pub fn materialize_jev_router(doc: &mut Value, key: &str) -> Result<(), String> {
    let label = format!("duskrouter.routers.{key}");
    let judge = doc
        .pointer(&format!("/duskrouter/routers/{key}/judge"))
        .cloned()
        .ok_or_else(|| format!("{label}: no judge block to materialize"))?;
    let kind = doc
        .pointer(&format!("/duskrouter/routers/{key}/kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind != "decision" {
        return Err(format!("{label}: only decision routers can be judge (kind is {kind:?})"));
    }
    // Validate before mutating so a bad block never half-copies.
    validate_named_router_judge(&label, &judge)?;
    let get = |k: &str| judge.as_object().and_then(|o| o.get(k)).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let provider = get("provider").ok_or_else(|| format!("{label}.judge: provider missing"))?;
    let model = get("model").ok_or_else(|| format!("{label}.judge: model missing"))?;
    let dr = doc
        .get_mut("duskrouter")
        .and_then(|d| d.as_object_mut())
        .ok_or_else(|| "duskrouter: must be an object".to_string())?;
    dr.insert("jevProvider".to_string(), json!(provider));
    dr.insert("jevModel".to_string(), json!(model));
    // Absent name/url clear the saved singletons: a stale endpoint
    // from the previous judge (e.g. a public URL kept while
    // designating a LAN custom judge) must not survive.
    match get("name") {
        Some(name) => {
            dr.insert("jevName".to_string(), json!(name));
        }
        None => {
            dr.remove("jevName");
        }
    }
    match get("url") {
        Some(url) => {
            dr.insert("jevUrl".to_string(), json!(url));
        }
        None => {
            dr.remove("jevUrl");
        }
    }
    match judge.as_object().and_then(|o| o.get("fallbacks")) {
        Some(fb) => {
            dr.insert("jevFallbacks".to_string(), fb.clone());
        }
        None => {
            dr.remove("jevFallbacks");
        }
    }
    dr.insert("jevRouterKey".to_string(), json!(key));
    Ok(())
}

/// Flat `duskrouter` namespace settings (10.2) parsed from the merged
/// document's top-level `duskrouter` object. Unknown keys inside it are
/// preserved in `RuntimeConfig::merged`, never dropped.
#[derive(Debug, Clone)]
pub struct DuskRouterSettings {
    /// `duskrouter.jevProvider`: `"shim"` (default, local TorchCast),
    /// `"openrouter"` (OpenRouter Decisions API), or `"custom"` (generic
    /// endpoint; `jevUrl` posted verbatim). B43 dropdown field.
    pub jev_provider: String,
    /// `duskrouter.jevName`: display label for the judge (GUI + status).
    /// Never a secret; never used for routing.
    pub jev_name: String,
    pub jev_url: String,
    /// `duskrouter.localJudgeUrl`: the local TorchCast shim endpoint used
    /// for the local-judge listing and fallback target even when
    /// `jevProvider` is `openrouter` (whose `jevUrl` is OpenRouter's
    /// public base). Defaults to `DEFAULT_JEV_URL`.
    pub local_judge_url: String,
    pub jev_model: String,
    pub jev_timeout_ms: u64,
    pub jev_max_in_flight: u64,
    /// `duskrouter.jevFallbackTier`: `"Medium"` (default) | `"Simple"` |
    /// `"Complex"` | `"Maximum"` — tier used when the JEV judge fails.
    pub jev_fallback_tier: String,
    /// `duskrouter.jevFallbacks` (default []): ordered judge fallbacks
    /// tried after the primary judge fails. Validated in
    /// `validate_duskrouter` (max `MAX_JEV_FALLBACKS`).
    pub jev_fallbacks: Vec<JevFallback>,
    pub allow_remote_jev: bool,
    /// `duskrouter.forceZdr` (default TRUE): force zero-data-retention
    /// routing on every applicable outbound request (Command Code
    /// `x-cmd-zdr` header; OpenRouter body `provider.zdr`). Explicit
    /// `false` in the flat key disables both; a per-connection
    /// `forceZdr` bool override wins (`connections::connection_force_zdr`).
    pub force_zdr: bool,
    /// `duskrouter.contextCap` (default 400_000): global advertised-context
    /// cap. Only applied when `context_cap_enabled` is true.
    pub context_cap: u64,
    /// `duskrouter.contextCapEnabled` (default false).
    pub context_cap_enabled: bool,
    pub context_limit: u64,
    pub output_limit: u64,
    pub max_failover_attempts: u32,
    /// `duskrouter.localLaneCap` (default 0 = no cap; issue 12):
    /// per-model active-lane cap for local/private upstream models.
    /// Per-model overrides in `duskrouter.models["conn/model"].laneCap`
    /// or `duskrouter.connections.<id>.models.<model>.laneCap` win.
    pub local_lane_cap: u64,
    pub first_chunk_timeout_ms: u64,
    pub image_token_estimate: u64,
    pub retention_rows: u64,
    /// `duskrouter.priceOverrides`: "conn/model" -> price map (object,
    /// default {}). Typed by pricing; preserved verbatim here.
    pub price_overrides: Value,
    /// Explicit `auto.shareGoAccounts` when present in the document.
    pub share_go_accounts_configured: Option<bool>,
    /// `duskrouter.loadBalanceProfile`: `"balanced"` (default) |
    /// `"failover"` (decisions 34; legacy `usage-first`/`capacity-first`
    /// load as `failover`; validated in `validate_duskrouter`).
    pub load_balance_profile: String,
    /// `duskrouter.failoverAccount`: chosen first account for the
    /// failover profile; absent/empty = first Go connection.
    pub failover_account: Option<String>,
    /// `duskrouter.dynamicWeighting`: sharing switch resolved
    /// against the legacy `auto.shareGoAccounts` (both kept; the
    /// new block wins when present). Defaults: sharing on when
    /// any sharing-eligible accounts exist (existing behaviour),
    /// cheapest-first order, switch-away 15%, own-plan-only
    /// Claude + Gemini, all subscription accounts participate.
    pub dw_sharing: Option<bool>,
    pub dw_balanced_order: String,
    pub dw_balanced_switch_away: f64,
    pub dw_failover_order: String,
    pub dw_failover_switch_away: f64,
    pub dw_auto_group: bool,
    /// `None` = key absent (kind defaults); `Some([])` = explicit
    /// nobody-checked (DW2 fix 2). Absence must survive reload
    /// distinctly from an explicit empty list.
    pub dw_auto_group_providers: Option<Vec<String>>,
    /// `duskrouter.dynamicWeighting.lastResortProviders`: `None` =
    /// key absent (nobody marked last-resort); `Some([])` = explicit
    /// nobody. Mirrors `dw_auto_group_providers` presence semantics.
    pub dw_last_resort_providers: Option<Vec<String>>,
    /// `duskrouter.advertisedProviders`: `None` key absent → every
    /// provider advertised on `/v1/models`; `Some([])` → none;
    /// `Some(list)` → only those. Mirrors `dw_auto_group_providers`.
    pub advertised_providers: Option<Vec<String>>,
    /// `duskrouter.advertisedModels`: per-key explicit override
    /// (`conn/model` or bare normalized group key); absent entry
    /// follows the provider tick.
    pub advertised_models: std::collections::HashMap<String, bool>,
    /// `duskrouter.efficiency` knobs (5.6/5.4): win margin (points),
    /// min clean-rate floor, priced-coverage floor, unknown-share block,
    /// gate thresholds, primary ledger. Defaults: margin 10, floor 0.70,
    /// priced floor 0.80, unknown block 0.50, gates 30/200, ledger list.
    pub efficiency_margin_points: f64,
    pub efficiency_min_clean_rate: f64,
    pub efficiency_priced_share_floor: f64,
    pub efficiency_unknown_share_block: f64,
    pub efficiency_provisional_min: f64,
    pub efficiency_suggest_min: f64,
    pub efficiency_primary_ledger: String,
    /// Step-up (struggle) wording override (`duskrouter.jevStruggle`);
    /// absent = calibrated defaults in `jev.rs`.
    pub jev_struggle: Option<crate::jev::StruggleWording>,
    /// Quality-grading wording override (`duskrouter.jevQuality`);
    /// absent = calibrated defaults in `quality.rs`.
    pub jev_quality: Option<crate::quality::QualityWording>,
    /// `duskrouter.quality` (quality scoring): background local-judge +
    /// signals. Default on, full sample; `localOnly` is enforced in code
    /// (cloud judge URLs are always rejected for quality grading).
    pub quality_enabled: bool,
    pub quality_sampling_rate: f64,
    pub quality_local_only: bool,
    /// `connections`: id → {type, name, baseUrl, ...} (non-secret only).
    pub connections: BTreeMap<String, Value>,
    /// Per-router `duskrouter` overrides keyed by router slug.
    pub routers: BTreeMap<String, Value>,
    /// `duskrouter.jevRouterKey`: slug of the designated named
    /// decision router whose judge was materialized into the `jev*`
    /// singletons (empty = no named judge designated; legacy only).
    pub jev_router_key: String,
}

impl DuskRouterSettings {
    /// Effective judge endpoint: OpenRouter posts to `{jev_url}/decisions`;
    /// shim and custom post `jev_url` verbatim (it IS the full endpoint).
    pub fn jev_endpoint_url(&self) -> String {
        match crate::jev::JevProvider::parse(&self.jev_provider) {
            crate::jev::JevProvider::OpenRouter => {
                crate::jev::openrouter_decisions_url(&self.jev_url)
            }
            crate::jev::JevProvider::Shim | crate::jev::JevProvider::Custom => self.jev_url.clone(),
        }
    }

    /// Typed judge provider (`"shim"` default / `"openrouter"`).
    pub fn jev_provider_kind(&self) -> crate::jev::JevProvider {
        crate::jev::JevProvider::parse(&self.jev_provider)
    }
}

impl Default for DuskRouterSettings {
    fn default() -> Self {
        Self {
            jev_provider: "shim".to_string(),
            jev_name: String::new(),
            jev_url: "http://127.0.0.1:8013/v1/systemone".to_string(),
            local_judge_url: crate::jev::DEFAULT_JEV_URL.to_string(),
            jev_model: "torchcast-decision-4b-v1.3".to_string(),
            jev_timeout_ms: 2000,
            jev_max_in_flight: 4,
            jev_fallback_tier: "Medium".to_string(),
            jev_fallbacks: Vec::new(),
            allow_remote_jev: false,
            force_zdr: true,
            context_cap: 400_000,
            context_cap_enabled: false,
            context_limit: 256_000,
            output_limit: 32_768,
            max_failover_attempts: 4,
            // 0 = opt-in: local lane capping is off until configured.
            local_lane_cap: 0,
            first_chunk_timeout_ms: 60_000,
            image_token_estimate: 2000,
            retention_rows: 100_000,
            price_overrides: json!({}),
            share_go_accounts_configured: None,
            load_balance_profile: "balanced".to_string(),
            failover_account: None,
            dw_sharing: None,
            dw_balanced_order: "cheapest".to_string(),
            dw_balanced_switch_away: 0.15,
            dw_failover_order: "order".to_string(),
            dw_failover_switch_away: 0.0,
            dw_auto_group: true,
            dw_auto_group_providers: None,
            dw_last_resort_providers: None,
            advertised_providers: None,
            advertised_models: std::collections::HashMap::new(),
            efficiency_margin_points: 10.0,
            efficiency_min_clean_rate: 0.70,
            efficiency_priced_share_floor: 0.80,
            efficiency_unknown_share_block: 0.50,
            efficiency_provisional_min: 30.0,
            efficiency_suggest_min: 200.0,
            efficiency_primary_ledger: "list".to_string(),
            jev_struggle: None,
            jev_quality: None,
            quality_enabled: true,
            quality_sampling_rate: 1.0,
            quality_local_only: true,
            connections: BTreeMap::new(),
            routers: BTreeMap::new(),
            jev_router_key: String::new(),
        }
    }
}

/// One validated, normalized config generation. `merged` is the
/// `parse_merged_config` output (version/cooldown pinned, auto block
/// normalized, unknowns preserved).
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub merged: Value,
    pub duskrouter: DuskRouterSettings,
}

/// File stamp used by the 2 s poll: `(mtime, size)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    mtime: SystemTime,
    size: u64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let md = std::fs::metadata(path).ok()?;
    Some(Stamp {
        mtime: md.modified().ok()?,
        size: md.len(),
    })
}

#[derive(Debug)]
struct Inner {
    dir: PathBuf,
    inner: ArcSwap<RuntimeConfig>,
    last_error: Mutex<Option<String>>,
    stamp: Mutex<Option<Stamp>>,
}

/// Hot-reloadable config handle. `snapshot()` is lock-free (ArcSwap).
/// Clone shares the same underlying store (poll task holds a clone).
#[derive(Debug, Clone)]
pub struct ConfigStore {
    inner: Arc<Inner>,
}

impl ConfigStore {
    /// Open the store at `dir`, loading `config.json` (defaults when
    /// missing/empty). Spawn the 2 s mtime poll task.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let dir = dir.to_path_buf();
        let cfg = load_dir(&dir)?;
        let initial_error = validate_duskrouter(&cfg).err();
        if let Some(e) = &initial_error {
            // First load has no last-good to fall back to: serve the raw
            // parsed doc (engine points where the user configured) and
            // surface the rejection in GUI banner + log instead of
            // discarding the doc. SSRF/secret checks still hard-reject
            // all later reloads and writes; only enforce-mode tier
            // emptiness is deferred (validated on writes).
            tracing::warn!(
                "config.json rejected on first load, serving raw doc: {e}"
            );
        }
        let store = ConfigStore {
            inner: Arc::new(Inner {
                stamp: Mutex::new(stamp(&dir.join("config.json"))),
                dir: dir.clone(),
                inner: ArcSwap::new(Arc::new(cfg)),
                last_error: Mutex::new(initial_error),
            }),
        };
        let poll_store = store.clone();
        // Spawn the poll only inside a runtime (sync unit tests open
        // the store without one; the server always runs under tokio).
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::spawn(poll_loop(poll_store));
        }
        Ok(store)
    }

    /// Current generation (lock-free). In-flight requests keep the
    /// prior `Arc` across a swap.
    pub fn snapshot(&self) -> Arc<RuntimeConfig> {
        self.inner.inner.load_full()
    }

    /// GUI banner flag: last reload/validation error, if any.
    pub fn last_error(&self) -> Option<String> {
        self.inner.last_error.lock().ok().and_then(|g| g.clone())
    }

    fn set_error(&self, e: Option<String>) {
        if let Ok(mut g) = self.inner.last_error.lock() {
            *g = e;
        }
    }

    fn refresh_stamp(&self) {
        if let Ok(mut s) = self.inner.stamp.lock() {
            *s = stamp(&self.inner.dir.join("config.json"));
        }
    }

    /// Validate + atomically write `text` as the new `config.json`,
    /// then swap the snapshot. On any failure the file and the
    /// serving snapshot are untouched (9.2 rename-failure rule).
    pub fn save_text(&self, text: &str) -> Result<(), String> {
        let cfg = build_runtime(text)?;
        validate_duskrouter(&cfg)?;
        // IMP-4 (healed-on-save) WITHOUT freezing inheritance or
        // dropping unknown keys: re-run the legacy migration over
        // the CALLER's text (drops/heals removed-provider refs,
        // trial candidates, emptied enforce tiers) and persist THAT
        // sparse healed doc — never the normalized snapshot (which
        // materializes inherited router fields and drops unknowns).
        let healed_text = match serde_json::from_str::<Value>(text) {
            Ok(mut doc) => {
                migrate_legacy_gateway_refs(&mut doc);
                migrate_claude_headless_to_bridge(&mut doc);
                // SEC2 B2: secret-named fields never persist via the
                // seeding path either (name strip converges in
                // `save_atomic` too; repeated only to keep the
                // snapshot consistent with disk).
                strip_secret_named_fields(&mut doc, &mut Vec::new());
                serde_json::to_string_pretty(&doc)
                    .map_err(|e| format!("config invalid: {e}"))?
            }
            Err(_) => text.to_string(),
        };
        save_atomic(&self.inner.dir, &healed_text)?;
        // Serve the stripped/healed doc actually on disk, not the
        // pre-gate snapshot.
        let served = build_runtime(&healed_text).unwrap_or(cfg);
        self.inner.inner.store(Arc::new(served));
        self.set_error(None);
        self.refresh_stamp();
        Ok(())
    }

    /// Force a re-read of `config.json` (POST /api/config/reload path).
    /// Parse failure keeps last-good serving and sets `last_error`.
    pub fn reload(&self) -> Result<(), String> {
        match load_dir(&self.inner.dir).and_then(|cfg| {
            // FIX-D1: polled on-disk edits must clear the same SSRF
            // gate as PUT /api/config — otherwise a hand-edited
            // config.json naming a metadata host swaps in unvalidated.
            // Full validation keeps last-good on any rejection.
            validate_duskrouter(&cfg)?;
            Ok(cfg)
        }) {
            Ok(cfg) => {
                self.inner.inner.store(Arc::new(cfg));
                self.set_error(None);
                self.refresh_stamp();
                Ok(())
            }
            Err(e) => {
                self.set_error(Some(e.clone()));
                Err(e)
            }
        }
    }
}

/// Poll loop: every 2 s compare `(mtime,size)`; on change run the same
/// validate→swap pipeline. Bad external files keep last-good serving.
async fn poll_loop(store: ConfigStore) {
    let path = store.inner.dir.join("config.json");
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let cur = stamp(&path);
        let known = store.inner.stamp.lock().ok().and_then(|g| *g);
        if cur != known {
            let _ = store.reload();
            // Mark seen even on failure so a corrupt file does not
            // retry every 2 s; fixing the file changes the stamp again.
            if let Ok(mut g) = store.inner.stamp.lock() {
                *g = cur;
            }
        }
    }
}

/// Parse + normalize merged text into a `RuntimeConfig`.
/// Pipeline (9.2 steps 1–2 + duskrouter parse).
pub fn build_runtime(text: &str) -> Result<RuntimeConfig, String> {
    // Slice 5 (5.9): raw-shape gate for `auto.trial` BEFORE
    // normalization (core drops wrong shapes silently; the config
    // write path must reject them with the field named).
    validate_trial_shape(text)?;
    // Per-router JEV raw-shape gate (mirrors trial): core drops wrong
    // shapes silently, so the write path rejects them here.
    validate_jev_shape(text)?;
    let clamped = validate_context_window_shape(text)?;
    let text = clamped.as_deref().unwrap_or(text);
    validate_numeric_shape(text)?;
    // Claude migration on load: saved `claude-headless/*` refs become
    // `claude-bridge/*` and the dead headless connection is dropped
    // (idempotent; no-op when no bridge connection exists). The
    // removed gateway kind is migrated the same way: claude refs move
    // to the bridge, other stray refs are dropped with a warning, and
    // a legacy connection entry is retyped generic — never stop load
    // or save.
    let migrated = match serde_json::from_str::<Value>(text) {
        Ok(mut doc) => {
            let legacy_changed = migrate_legacy_gateway_refs(&mut doc);
            let headless_changed = migrate_claude_headless_to_bridge(&mut doc);
            if legacy_changed || headless_changed {
                serde_json::to_string(&doc).ok()
            } else {
                None
            }
        }
        Err(_) => None,
    };
    let text = migrated.as_deref().unwrap_or(text);
    let merged = parse_merged_config(text)?;
    let duskrouter = parse_duskrouter_settings(&merged);
    Ok(RuntimeConfig { merged, duskrouter })
}

/// Slice 5 (5.9): `auto.trial` / `auto.routers.*.trial` raw-shape
/// validation. Absent/`null` = unconfigured (allowed). Present must be
/// an object `{enabled: bool, candidate:
/// "provider/model[#variant]" | bare grouped key (empty provider,
/// core `parse_ref_string` bare-ref branch, as tier entries allow),
/// every: int >= 2}` (legacy `task_split` accepted alone; `taskSplit`
/// and both-keys-present are rejected — never silently merged).
/// Errors name the offending path.
fn validate_trial_shape(text: &str) -> Result<(), String> {
    let Ok(doc) = serde_json::from_str::<Value>(text) else {
        return Ok(());
    };
    fn check(label: &str, trial: &Value) -> Result<(), String> {
        if trial.is_null() {
            return Ok(());
        }
        let Some(obj) = trial.as_object() else {
            return Err(format!("{label}.trial: must be an object {{enabled, candidate, every}}"));
        };
        if let Some(en) = obj.get("enabled") {
            if !en.is_boolean() {
                return Err(format!("{label}.trial.enabled: must be a boolean, got {en}"));
            }
        }
        if let Some(cand) = obj.get("candidate").filter(|c| !c.is_null()) {
            let ok = cand
                .as_str()
                .and_then(|s| autorouter_core_impl::config::parse_ref_string(s))
                .is_some_and(|r| !r.model.is_empty());
            if !ok {
                return Err(format!(
                    "{label}.trial.candidate: must be a parseable provider/model[#variant] ref, got {cand}"
                ));
            }
        }
        if obj.contains_key("taskSplit") {
            return Err(format!("{label}.trial.taskSplit: unsupported spelling (use every or legacy task_split)"));
        }
        let has_every = obj.contains_key("every");
        let has_legacy = obj.contains_key("task_split");
        if has_every && has_legacy {
            return Err(format!("{label}.trial: every and task_split are both present; keep one"));
        }
        if let Some(ev) = obj.get("every") {
            if ev.as_u64().filter(|n| *n >= 2).is_none() || ev.as_f64().map(|f| f.fract() != 0.0).unwrap_or(false) {
                return Err(format!("{label}.trial.every: must be an integer >= 2, got {ev}"));
            }
        }
        if let Some(ev) = obj.get("task_split") {
            if ev.as_u64().filter(|n| *n >= 2).is_none() || ev.as_f64().map(|f| f.fract() != 0.0).unwrap_or(false) {
                return Err(format!("{label}.trial.task_split: must be an integer >= 2, got {ev}"));
            }
        }
        Ok(())
    }
    if let Some(t) = doc.pointer("/auto/trial") {
        check("auto", t)?;
    }
    if let Some(routers) = doc.pointer("/auto/routers").and_then(|v| v.as_object()) {
        for (key, router) in routers {
            if let Some(t) = router.get("trial") {
                check(&format!("auto.routers.{key}"), t)?;
            }
        }
    }
    Ok(())
}

/// Per-router JEV raw-shape validation (`auto.jev` /
/// `auto.routers.*.jev`): absent/`null` unconfigured (allowed).
/// Present must be an object `{instructions?: string 10..2000,
/// criteria?: {SIMPLE..REASONING?: string 10..2000}, fallbackTier?:
/// tier label}` (the global `jevPrompt` 10..2000 rule, api.rs).
/// Errors name the offending path.
fn validate_jev_shape(text: &str) -> Result<(), String> {
    let Ok(doc) = serde_json::from_str::<Value>(text) else {
        return Ok(());
    };
    fn check(label: &str, jev: &Value) -> Result<(), String> {
        if jev.is_null() {
            return Ok(());
        }
        let Some(obj) = jev.as_object() else {
            return Err(format!("{label}.jev: must be an object {{instructions, criteria, fallbackTier}}"));
        };
        if let Some(v) = obj.get("instructions") {
            if !v.is_null() {
                let Some(s) = v.as_str() else {
                    return Err(format!("{label}.jev.instructions: must be string"));
                };
                // Blank-string legacy wording = absent (runtime falls back).
                if !s.trim().is_empty() {
                    let n = s.trim().chars().count();
                    if !(10..=2000).contains(&n) {
                        return Err(format!("{label}.jev.instructions: must be 10..2000 characters (got {n})"));
                    }
                }
            }
        }
        if let Some(crit) = obj.get("criteria") {
            if !crit.is_null() {
                let Some(cobj) = crit.as_object() else {
                    return Err(format!("{label}.jev.criteria: must be an object of per-tier strings"));
                };
                for (k, val) in cobj {
                    if val.is_null() {
                        continue;
                    }
                    let Some(s) = val.as_str() else {
                        return Err(format!("{label}.jev.criteria.{k}: must be string"));
                    };
                    if s.trim().is_empty() { continue; }
                    let n = s.trim().chars().count();
                    if !(10..=2000).contains(&n) {
                        return Err(format!("{label}.jev.criteria.{k}: must be 10..2000 characters (got {n})"));
                    }
                }
            }
        }
        if let Some(v) = obj.get("fallbackTier").or_else(|| obj.get("fallback_tier")) {
            if !v.is_null() {
                let Some(s) = v.as_str() else {
                    return Err(format!("{label}.jev.fallbackTier: must be a tier label string"));
                };
                if crate::pipeline::canonical_tier_name(Some(s)).is_none() {
                    // Accept GUI labels too ("Maximum" canonicalizes above).
                    return Err(format!("{label}.jev.fallbackTier: unknown tier {s:?}"));
                }
            }
        }
        Ok(())
    }
    if let Some(j) = doc.pointer("/auto/jev") {
        check("auto", j)?;
    }
    if let Some(routers) = doc.pointer("/auto/routers").and_then(|v| v.as_object()) {
        for (key, router) in routers {
            if let Some(j) = router.get("jev") {
                check(&format!("auto.routers.{key}"), j)?;
            }
        }
    }
    for (label, ptr, keys) in [
        ("duskrouter.jevStruggle", "/duskrouter/jevStruggle", ["instructions", "criteriaTrue", "criteriaFalse"]),
        ("duskrouter.jevQuality", "/duskrouter/jevQuality", ["instructions", "criteriaGood", "criteriaPoor"]),
    ] {
        if let Some(v) = doc.pointer(ptr) {
            if !v.is_null() {
                let Some(o) = v.as_object() else {
                    return Err(format!("{label}: must be an object"));
                };
                for k in keys {
                    if let Some(f) = o.get(k).filter(|f| !f.is_null()) {
                        let Some(s) = f.as_str() else {
                            return Err(format!("{label}.{k}: must be a string"));
                        };
                        if s.trim().is_empty() { continue; }
                        let n = s.trim().chars().count();
                        if !(10..=2000).contains(&n) {
                            return Err(format!("{label}.{k}: must be 10..2000 characters (got {n})"));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Per-router advertised-context raw-shape validation
/// (`auto.contextWindow` / `auto.routers.*.contextWindow`, also accepting
/// the `context_window` spelling): absent/`null` unconfigured (allowed).
/// A finite non-negative number is required; legacy out-of-range values
/// (1..1023 or >10_000_000) are clamped with a warning instead of blocking
/// config load. Returns clamped text when any value changed.
fn validate_context_window_shape(text: &str) -> Result<Option<String>, String> {
    let Ok(mut doc) = serde_json::from_str::<Value>(text) else {
        return Ok(None);
    };
    let mut changed = false;
    fn check(label: &str, obj: &mut Value, changed: &mut bool) -> Result<(), String> {
        let Some(map) = obj.as_object_mut() else {
            return Ok(());
        };
        for key in ["contextWindow", "context_window"] {
            let Some(v) = map.get(key) else { continue; };
            if v.is_null() {
                continue;
            }
            let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f >= 0.0) else {
                return Err(format!(
                    "{label}.{key}: must be a non-negative number, got {v}"
                ));
            };
            let clamped = if f == 0.0 {
                None
            } else if f < 1024.0 {
                Some(1024u64)
            } else if f > 10_000_000.0 {
                Some(10_000_000u64)
            } else {
                None
            };
            if let Some(c) = clamped {
                tracing::warn!("{label}.{key}: legacy contextWindow {v} clamped to {c}");
                map.insert(key.to_string(), json!(c));
                *changed = true;
            }
        }
        Ok(())
    }
    if let Some(auto) = doc.pointer_mut("/auto") {
        check("auto", auto, &mut changed)?;
    }
    if let Some(routers) = doc.pointer_mut("/auto/routers").and_then(|v| v.as_object_mut()) {
        for (key, router) in routers {
            check(&format!("auto.routers.{key}"), router, &mut changed)?;
        }
    }
    Ok(if changed { serde_json::to_string(&doc).ok() } else { None })
}

/// Raw-shape gate for numeric fields core silently drops or replaces during
/// normalization (`localLaneCap`, `laneCap`, per-router `cooldownMs` and
/// `maxFailoverAttempts`). Must run on the raw text before `parse_merged_config`.
fn validate_numeric_shape(text: &str) -> Result<(), String> {
    let Ok(doc) = serde_json::from_str::<Value>(text) else {
        return Ok(());
    };
    fn check(label: &str, v: &Value) -> Result<(), String> {
        if !v.is_null() && v.as_u64().is_none() {
            return Err(format!("{label}: must be a non-negative integer, got {v}"));
        }
        Ok(())
    }
    if let Some(dr) = doc.get("duskrouter").and_then(Value::as_object) {
        for (key, label) in [
            ("localLaneCap", "duskrouter.localLaneCap"),
            ("maxFailoverAttempts", "duskrouter.maxFailoverAttempts"),
        ] {
            if let Some(v) = dr.get(key) {
                check(label, v)?;
            }
        }
        if let Some(models) = dr.get("models").and_then(Value::as_object) {
            for (k, entry) in models {
                if let Some(v) = entry.get("laneCap") {
                    check(&format!("duskrouter.models.{k}.laneCap"), v)?;
                }
            }
        }
        if let Some(conns) = dr.get("connections").and_then(Value::as_object) {
            for (id, conn) in conns {
                if let Some(models) = conn.get("models").and_then(Value::as_object) {
                    for (m, entry) in models {
                        if let Some(v) = entry.get("laneCap") {
                            check(&format!("duskrouter.connections.{id}.models.{m}.laneCap"), v)?;
                        }
                    }
                }
            }
        }
    }
    fn check_router(label: &str, obj: &Value) -> Result<(), String> {
        let Some(o) = obj.as_object() else { return Ok(()); };
        for (field, aliases) in [
            ("cooldownMs", &["cooldownMs", "cooldown_ms"][..]),
            ("maxFailoverAttempts", &["maxFailoverAttempts", "max_failover_attempts"][..]),
        ] {
            for alias in aliases {
                if let Some(v) = o.get(*alias) {
                    check(&format!("{label}.{field}"), v)?;
                }
            }
        }
        Ok(())
    }
    if let Some(auto) = doc.get("auto") {
        check_router("auto", auto)?;
    }
    if let Some(routers) = doc.pointer("/auto/routers").and_then(Value::as_object) {
        for (key, router) in routers {
            check_router(&format!("auto.routers.{key}"), router)?;
        }
    }
    Ok(())
}

fn parse_duskrouter_settings(merged: &Value) -> DuskRouterSettings {
    let mut s = DuskRouterSettings::default();
    let Some(dr) = merged.get("duskrouter").and_then(|v| v.as_object()) else {
        // Still read shareGoAccounts: it lives under `auto`.
        s.share_go_accounts_configured = merged
            .get("auto")
            .and_then(|v| v.as_object())
            .and_then(|o| o.get("shareGoAccounts"))
            .and_then(|v| v.as_bool());
        return s;
    };
    let get_str = |k: &str| dr.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let get_u64 = |k: &str| dr.get(k).and_then(|v| v.as_u64());
    // Keep raw (unvalidated) provider text: validate_duskrouter rejects
    // anything but "shim"/"openrouter"/"custom", so an unknown string
    // must survive parsing to be reported. Normalization happens below.
    if let Some(v) = get_str("jevProvider") {
        s.jev_provider = v;
    }
    if let Some(v) = get_str("jevName") {
        s.jev_name = v;
    }
    let has_url = dr.get("jevUrl").and_then(|v| v.as_str()).is_some();
    let has_model = dr.get("jevModel").and_then(|v| v.as_str()).is_some();
    if let Some(v) = get_str("jevUrl") {
        s.jev_url = v;
    }
    if let Some(v) = get_str("localJudgeUrl") {
        s.local_judge_url = v;
    }
    if let Some(v) = get_str("jevModel") {
        s.jev_model = v;
    }
    // OpenRouter defaults apply only when the keys are absent (explicit
    // values always win): base https://openrouter.ai/api/v1 + pinned
    // canonical pplx-decider slug.
    if s.jev_provider.eq_ignore_ascii_case("openrouter") {
        s.jev_provider = "openrouter".to_string();
        if !has_url {
            s.jev_url = crate::jev::DEFAULT_OPENROUTER_JEV_URL.to_string();
        }
        if !has_model {
            s.jev_model = crate::jev::DEFAULT_OPENROUTER_JEV_MODEL.to_string();
        }
    } else if s.jev_provider.eq_ignore_ascii_case("shim") {
        s.jev_provider = "shim".to_string();
    } else if s.jev_provider.eq_ignore_ascii_case("custom") {
        s.jev_provider = "custom".to_string();
    }
    if let Some(v) = get_u64("jevTimeoutMs") {
        s.jev_timeout_ms = v;
    }
    if let Some(v) = get_u64("jevMaxInFlight") {
        s.jev_max_in_flight = v;
    }
    if let Some(v) = get_str("jevFallbackTier") {
        s.jev_fallback_tier = v;
    }
    // Tolerant: bad shapes stay empty here; validate_duskrouter
    // (raw merged value) rejects them naming the field.
    if let Ok(fb) = parse_jev_fallbacks(dr.get("jevFallbacks")) {
        s.jev_fallbacks = fb;
    }
    if let Some(v) = get_str("jevRouterKey") {
        s.jev_router_key = v;
    }
    if let Some(v) = dr.get("allowRemoteJev").and_then(|v| v.as_bool()) {
        s.allow_remote_jev = v;
    }
    if let Some(v) = dr.get("forceZdr").and_then(|v| v.as_bool()) {
        s.force_zdr = v;
    }
    if let Some(v) = dr.get("contextCapEnabled").and_then(|v| v.as_bool()) {
        s.context_cap_enabled = v;
    }
    // get_u64 refuses floats; validation guarantees finite in-range, cast truncates.
    if let Some(v) = dr.get("contextCap").and_then(|v| v.as_f64()) {
        s.context_cap = v as u64;
    }
    if let Some(v) = get_u64("contextLimit") {
        s.context_limit = v;
    }
    if let Some(v) = get_u64("outputLimit") {
        s.output_limit = v;
    }
    if let Some(v) = get_u64("maxFailoverAttempts") {
        s.max_failover_attempts = v as u32;
    }
    if let Some(v) = get_u64("localLaneCap") {
        s.local_lane_cap = v;
    }
    if let Some(v) = get_u64("firstChunkTimeoutMs") {
        s.first_chunk_timeout_ms = v;
    }
    if let Some(v) = get_u64("imageTokenEstimate") {
        s.image_token_estimate = v;
    }
    if let Some(v) = get_u64("retentionRows") {
        s.retention_rows = v;
    }
    if let Some(v) = dr.get("priceOverrides").cloned() {
        s.price_overrides = v;
    }
    if let Some(v) = get_str("loadBalanceProfile") {
        s.load_balance_profile = crate::connections::normalize_load_balance_profile(&v).to_string();
    }
    if let Some(v) = get_str("failoverAccount") {
        let v = v.trim().to_string();
        s.failover_account = if v.is_empty() { None } else { Some(v) };
    }
    // Dynamic Weighting block (defaults when absent: cheapest-first
    // balanced, my-order failover, switch-away 15% balanced / 0%
    // failover, auto-group on with Claude/Gemini sign-in unchecked).
    if let Some(dw) = dr.get("dynamicWeighting").and_then(Value::as_object) {
        s.dw_sharing = dw.get("sharing").and_then(Value::as_bool);
        s.dw_auto_group = dw.get("autoGroup").and_then(Value::as_bool).unwrap_or(true);
        let str_list = |v: Option<&Value>| -> Vec<String> {
            v.and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect())
                .unwrap_or_default()
        };
        // Key present (even `[]`) = explicit list; absent = None (kind defaults).
        s.dw_auto_group_providers = if dw.get("autoGroupProviders").is_some() {
            Some(str_list(dw.get("autoGroupProviders")))
        } else {
            None
        };
        s.dw_last_resort_providers = if dw.get("lastResortProviders").is_some() {
            Some(str_list(dw.get("lastResortProviders")))
        } else {
            None
        };
        for (key, order, away) in [
            ("balanced", &mut s.dw_balanced_order, &mut s.dw_balanced_switch_away),
            ("failover", &mut s.dw_failover_order, &mut s.dw_failover_switch_away),
        ] {
            if let Some(p) = dw.get(key).and_then(Value::as_object) {
                if let Some(o) = p.get("order").and_then(Value::as_str) {
                    *order = o.trim().to_string();
                }
                if let Some(a) = p.get("switchAway").and_then(Value::as_f64) {
                    *away = a.clamp(0.0, 0.9);
                }
            }
        }
    }
    // Model advertisement (see design spec): same present-vs-absent
    // semantics as `autoGroupProviders` — absent = all advertised,
    // explicit `[]` = none. `advertisedModels` entries that are
    // non-bool are dropped here; validation rejects them on write.
    {
        let str_list = |v: Option<&Value>| -> Vec<String> {
            v.and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect())
                .unwrap_or_default()
        };
        s.advertised_providers = if dr.get("advertisedProviders").is_some() {
            Some(str_list(dr.get("advertisedProviders")))
        } else {
            None
        };
        if let Some(obj) = dr.get("advertisedModels").and_then(Value::as_object) {
            s.advertised_models = obj
                .iter()
                .filter_map(|(k, v)| v.as_bool().map(|b| (k.clone(), b)))
                .collect();
        }
    }
    if let Some(eff) = dr.get("efficiency").and_then(|v| v.as_object()) {
        let get_f = |k: &str| eff.get(k).and_then(|v| v.as_f64());
        if let Some(v) = get_f("marginPoints") { s.efficiency_margin_points = v; }
        if let Some(v) = get_f("minCleanRate") { s.efficiency_min_clean_rate = v; }
        if let Some(v) = get_f("pricedShareFloor") { s.efficiency_priced_share_floor = v; }
        if let Some(v) = get_f("unknownShareBlock") { s.efficiency_unknown_share_block = v; }
        if let Some(v) = get_f("provisionalMin") { s.efficiency_provisional_min = v; }
        if let Some(v) = get_f("suggestMin") { s.efficiency_suggest_min = v; }
        if let Some(v) = eff.get("primaryLedger").and_then(|v| v.as_str()) { s.efficiency_primary_ledger = v.to_string(); }
}
    // Decision-tab wording overrides (absent block = defaults;
    // validation in validate_jev_shape gates writes).
    if let Some(o) = dr.get("jevStruggle").and_then(Value::as_object) {
        let w = crate::jev::StruggleWording {
            instructions: o.get("instructions").and_then(Value::as_str).map(str::to_string),
            criteria_true: o.get("criteriaTrue").and_then(Value::as_str).map(str::to_string),
            criteria_false: o.get("criteriaFalse").and_then(Value::as_str).map(str::to_string),
        };
        s.jev_struggle = Some(w);
    }
    if let Some(o) = dr.get("jevQuality").and_then(Value::as_object) {
        let w = crate::quality::QualityWording {
            instructions: o.get("instructions").and_then(Value::as_str).map(str::to_string),
            criteria_good: o.get("criteriaGood").and_then(Value::as_str).map(str::to_string),
            criteria_poor: o.get("criteriaPoor").and_then(Value::as_str).map(str::to_string),
        };
        s.jev_quality = Some(w);
    }
if let Some(q) = dr.get("quality").and_then(|v| v.as_object()) {
if let Some(v) = q.get("enabled").and_then(|v| v.as_bool()) { s.quality_enabled = v; }
if let Some(v) = q.get("samplingRate").and_then(|v| v.as_f64()) { s.quality_sampling_rate = v; }
if let Some(v) = q.get("localOnly").and_then(|v| v.as_bool()) { s.quality_local_only = v; }
    }
    s.share_go_accounts_configured = merged
        .get("auto")
        .and_then(|v| v.as_object())
        .and_then(|o| o.get("shareGoAccounts"))
        .and_then(|v| v.as_bool());
    if let Some(conns) = dr.get("connections").and_then(|v| v.as_object()) {
        for (id, v) in conns {
            s.connections.insert(id.clone(), v.clone());
        }
    }
    if let Some(routers) = dr.get("routers").and_then(|v| v.as_object()) {
        for (id, v) in routers {
            s.routers.insert(id.clone(), v.clone());
        }
    }
    s
}

/// Load `config.json` from `dir` (defaults when missing/empty) and
/// normalize via `parse_merged_config`. Task 3 interface.
pub fn load_dir(dir: &Path) -> Result<RuntimeConfig, String> {
    let text = match std::fs::read_to_string(dir.join("config.json")) {
        Ok(t) if !t.trim().is_empty() => t,
        _ => "{}".to_string(),
    };
    let cfg = build_runtime(&with_seed_routers(&text))?;
    // FIX-D1: SSRF/secret checks run on every load so an on-disk
    // config naming a metadata/link-local host can never become
    // the serving snapshot. LAN/loopback literals pass. Tier
    // emptiness in enforce mode is validated on writes only: on
    // first load with no last-good, the raw doc must still serve
    // (ConfigStore::open records the rejection), else a partial
    // user config silently falls back to production defaults.
    validate_duskrouter_first_load(&cfg)?;
    Ok(cfg)
}

/// Normalized grouping key for one model id (shared by seeding here
/// and derived-group inference in `adapter::share_groups_of`):
/// lowercase; any vendor prefix segment(s) stripped (everything up to
/// the last `/` — `anthropic/claude-sonnet-5-6` and
/// `claude-sonnet-5-6` are one model); at most ONE trailing suffix
/// removed: `-free`, `-YYYYMMDD` (exactly 8 digits), or `-MMDD`
/// (exactly 4 digits, e.g. DeepSeek's `-1214`). `-eco` is a distinct
/// published pricing tier, not a folding suffix, so
/// `deepseek-v4.1-flash-eco-1214` folds to
/// `deepseek-v4.1-flash-eco`, never to flash. `grok-4` and `grok-4.1`
/// keep distinct keys — only the exact suffixes above fold. One narrow
/// explicit alias: `hy4.1-flash` folds to `hy4-flash` (same model on
/// OpenCode Go), applied after suffix stripping so its `-free` variant
/// folds too; `hy4`, `hy4.1` and `:tee` variants stay distinct. Pure
/// function over the id string.
pub fn normalized_model_key(model: &str) -> String {
    let mut s = model.trim().to_ascii_lowercase();
    if let Some((_, tail)) = s.rsplit_once('/') {
        if !tail.is_empty() {
            s = tail.to_string();
        }
    }
    // Review IMP-7: strip at most ONE suffix (-free XOR -YYYYMMDD
    // XOR -MMDD) so genuinely distinct free/date variants never
    // false-merge. The 8-digit check runs first: a 4-digit tail of an
    // 8-digit date must not fold leaving a dangling `-YYYY`.
    let mut stripped_any = false;
    if let Some(stripped) = s.strip_suffix("-free") {
        if !stripped.is_empty() {
            s = stripped.to_string();
            stripped_any = true;
        }
    }
    if !stripped_any && s.len() > 9 {
        let (head, tail) = s.split_at(s.len() - 9);
        if tail.starts_with('-') && tail[1..].bytes().all(|b| b.is_ascii_digit()) && !head.is_empty() {
            s = head.to_string();
            stripped_any = true;
        }
    }
    if !stripped_any && s.len() > 5 {
        // `-MMDD` date stamp (DeepSeek `-1214`). `s.len() > 5` keeps
        // short ids (`gpt-4`, `grok-4`) intact; `-eco` never matches.
        let (head, tail) = s.split_at(s.len() - 5);
        if tail.starts_with('-') && tail[1..].bytes().all(|b| b.is_ascii_digit()) && !head.is_empty() {
            s = head.to_string();
        }
    }
    // OpenCode Go serves hy4.1-flash as hy4-flash; explicit alias only.
    if s == "hy4.1-flash" {
        return "hy4-flash".to_string();
    }
    s
}

/// Bare `"<conn>/<model>"` refs for models `models_by_conn` serves on
/// more than one connection, grouped per normalized model key.
/// Grouping rules (default): subscription providers only —
/// pay-as-you-go connections are skipped unless
/// `duskrouter.grouping.includePayAsYouGo` is on (or the provider is
/// in `includeProviders`); excluded/split/join overrides apply via
/// [`crate::grouping::grouped_keys`]. Existing explicit shareGroups
/// are never rewritten by seeding (union-only merge below).
/// ([`normalized_model_key`]: `anthropic/claude-sonnet-5-6`,
/// `claude-sonnet-5-6` and its `-YYYYMMDD`-dated or `-free` variants
/// are one group, as is the explicit `hy4.1-flash` -> `hy4-flash`
/// alias; distinct versions never merge otherwise). Deterministic:
/// model key ascending, connections ascending within a group (the
/// input map and model lists are sorted before grouping, so the
/// result does not depend on caller ordering). Only parseable refs
/// are kept.
fn shared_model_groups(
    models_by_conn: &std::collections::BTreeMap<String, Vec<String>>,
) -> Vec<Vec<String>> {
    let mut by_model: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for (conn, models) in models_by_conn {
        let mut models: Vec<&String> = models.iter().filter(|m| !m.trim().is_empty()).collect();
        models.sort();
        models.dedup();
        for model in models {
            let r = format!("{conn}/{model}");
            if autorouter_core_impl::config::parse_ref_string(&r).is_some() {
                let entry = by_model.entry(normalized_model_key(model)).or_default();
                if !entry.contains(&r) {
                    entry.push(r);
                }
            }
        }
    }
    by_model
        .into_values()
        .filter(|refs| refs.len() >= 2)
        .collect()
}

/// Seed `shareGroups` for every router in `auto` (the default router and
/// each `auto.routers.*`): models served by >=2 connections
/// (`models_by_conn`, from the catalog) become one share group of bare
/// `"<conn>/<model>"` refs per tier. A group lands in a tier only when
/// every member ref is already in that tier's ladder — core
/// (`validate_share_groups`) and `check_router` both require group
/// members to be ladder refs, so groups are never seeded for refs no
/// ladder carries; those models group only once a ladder holds them.
/// MERGE is idempotent and lossless: existing groups (including
/// user-authored, variant-carrying ones) are kept verbatim, seeded
/// groups append only when an identical group is not already present,
/// and nothing is ever deleted. Named routers without their own tiers
/// inherit the default tiers for the check, matching core parse.
/// Task 3 (grouped-only selection): map saved auto-router tier refs
/// (`conn/model[#variant]`, string or object form) to the bare
/// `normalized_model_key(model)` ONLY when that key has >=1 groupable
/// catalog member (`grouping::grouped_members`); non-groupable or
/// off-catalog provider-qualified refs stay verbatim (never silently
/// deleted). Refs dedupe per line and multi-cell share-group lines
/// collapse to one bare cell when members share a key; tier/line
/// order preserved; each router's `shareGroups` cleared to `{}` (bare
/// expansion supersedes them). Idempotent; `changed` only when
/// something actually changed. Pure: caller supplies `by_conn`
/// (`catalog.models_by_conn()`); empty map ⇒ no mutation.
pub fn migrate_router_tiers_to_grouped_keys(
    doc: &Value,
    by_conn: &BTreeMap<String, Vec<String>>,
) -> (Value, bool) {
    if by_conn.is_empty() {
        return (doc.clone(), false);
    }
    let mut out = doc.clone();
    // Bare key a ref maps to, or the ref's own canonical string when
    // it must stay verbatim. `bare` marks the groupable-key mapping.
    fn mapped_ref(
        doc: &Value,
        by_conn: &BTreeMap<String, Vec<String>>,
        value: &Value,
    ) -> Option<(String, bool)> {
        let r = autorouter_core_impl::config::parse_ref_value(value)?;
        // #21: never drop `#effort` when mapping to a bare grouped key.
        let suffix = match &r.variant {
            Some(v) if !v.is_empty() && !v.eq_ignore_ascii_case("default") => format!("#{v}"),
            _ => String::new(),
        };
        if r.provider.is_empty() {
            return Some((format!("{}{}", r.model, suffix), true));
        }
        let key = normalized_model_key(&r.model);
        match crate::grouping::grouped_members(doc, by_conn, &key) {
            Some(members) if !members.is_empty() => Some((format!("{key}{suffix}"), true)),
            _ => Some((format!("{}/{}{}", r.provider, r.model, suffix), false)),
        }
    }
    // One ladder: map refs, dedupe keeping first occurrence. Any
    // non-string/non-object entries pass through verbatim. Returns
    // (changed, any_ref_mapped_to_bare_key).
    fn migrate_ladder(
        doc: &Value,
        by_conn: &BTreeMap<String, Vec<String>>,
        ladder: &mut Vec<Value>,
    ) -> (bool, bool) {
        let mut changed = false;
        let mut mapped_any = false;
        let mut seen: Vec<String> = Vec::new();
        let mut next: Vec<Value> = Vec::with_capacity(ladder.len());
        for item in ladder.iter() {
            match mapped_ref(doc, by_conn, item) {
                Some((s, bare)) => {
                    mapped_any |= bare;
                    if item.as_str() != Some(s.as_str()) {
                        changed = true;
                    }
                    if seen.contains(&s) {
                        changed = true;
                        continue;
                    }
                    seen.push(s.clone());
                    next.push(Value::String(s));
                }
                None => next.push(item.clone()),
            }
        }
        if next.len() != ladder.len() {
            changed = true;
        }
        *ladder = next;
        (changed, mapped_any)
    }
    fn migrate_router(
        doc: &Value,
        by_conn: &BTreeMap<String, Vec<String>>,
        router: &mut Map<String, Value>,
    ) -> bool {
        let mut changed = false;
        let mut mapped_any = false;
        if let Some(tiers) = router.get_mut("tiers").and_then(Value::as_object_mut) {
            for ladder in tiers.values_mut() {
                if let Some(items) = ladder.as_array_mut() {
                    // shortcut: multi-cell share-group lines collapse via
                    // the same dedupe once shareGroups are cleared below.
                    let (lad_changed, lad_mapped) = migrate_ladder(doc, by_conn, items);
                    changed |= lad_changed;
                    mapped_any |= lad_mapped;
                }
            }
        }
        // Clear only when a ref actually mapped to a bare key: with no
        // mapping (autoGroup off / all refs non-groupable) no bare
        // expansion supersedes the user's groups, so wiping them
        // would silently lose groups seeding never restores.
        if mapped_any {
            if let Some(sg) = router.get_mut("shareGroups") {
                if !sg.as_object().is_some_and(|o| o.is_empty()) {
                    *sg = json!({});
                    changed = true;
                }
            }
        }
        changed
    }
    let Some(auto) = out.get_mut("auto").and_then(Value::as_object_mut) else {
        return (out, false);
    };
    let mut changed = migrate_router(doc, by_conn, auto);
    if let Some(routers) = auto.get_mut("routers").and_then(Value::as_object_mut) {
        for router in routers.values_mut() {
            if let Some(obj) = router.as_object_mut() {
                changed |= migrate_router(doc, by_conn, obj);
            }
        }
    }
    (out, changed)
}

/// Per-connection enabled flag (`duskrouter.connections.<id>.enabled`,
/// default true when absent). A disabled connection stays in config
/// (secrets untouched) but serves nothing: no catalog, no candidates.
pub fn connection_enabled(conn: &Value) -> bool {
    conn.get("enabled").and_then(Value::as_bool).unwrap_or(true)
}

/// Per-connection auto-include flag (`duskrouter.connections.<id>.autoIncludeFree`,
/// default false). Only meaningful on opencode-go connections: when true the
/// connection's `-free` models join the grouped catalog while it is active.
pub fn connection_auto_include_free(conn: &Value) -> bool {
    conn.get("autoIncludeFree").and_then(Value::as_bool).unwrap_or(false)
}

pub fn seed_share_groups_from_connections(
    doc: &mut Value,
    models_by_conn: &std::collections::BTreeMap<String, Vec<String>>,
) {
    // Grouping rules: subscription-only by default; pay-as-you-go
    // joins only when configured. AutoGroup off ⇒ no seeding (own
    // ids only). Existing explicit shareGroups never rewritten
    // (union-only merge below).
    if !crate::grouping::grouping_of(doc).auto_group {
        return;
    }
    let seeded: Vec<Vec<String>> = crate::grouping::grouped_keys(doc, models_by_conn)
        .into_iter()
        .map(|g| {
            g.members
                .iter()
                .map(|(c, m)| format!("{c}/{m}"))
                .collect::<Vec<String>>()
        })
        .collect();
    if seeded.is_empty() {
        return;
    }
    fn merge_into(router: &mut Map<String, Value>, fallback_tiers: Option<&Map<String, Value>>, seeded: &[Vec<String>]) {
        let ladder_of = |tier: &str| -> Vec<String> {
            let tiers = router
                .get("tiers")
                .and_then(Value::as_object)
                .and_then(|t| t.get(tier))
                .or_else(|| fallback_tiers.and_then(|t| t.get(tier)));
            tiers
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| match v {
                            // Ladders may carry object-form refs; normalise
                            // both forms to the canonical bare string.
                            Value::String(s) => autorouter_core_impl::config::parse_ref_string(s.as_str())
                                .map(|m| match (m.variant.as_deref(), m.provider.is_empty()) {
                                    (Some(var), true) => format!("{}#{var}", m.model),
                                    (Some(var), false) => format!("{}/{}#{var}", m.provider, m.model),
                                    (None, true) => m.model.clone(),
                                    (None, false) => format!("{}/{}", m.provider, m.model),
                                }),
                            Value::Object(o) => {
                                let provider = o.get("provider").and_then(Value::as_str).unwrap_or("");
                                let model = o.get("model").and_then(Value::as_str)?;
                                if model.is_empty() {
                                    return None;
                                }
                                match o.get("variant").and_then(Value::as_str) {
                                    Some(var) if !var.is_empty() && var != "default" && !provider.is_empty() => {
                                        Some(format!("{provider}/{model}#{var}"))
                                    }
                                    Some(var) if !var.is_empty() && var != "default" => Some(format!("{model}#{var}")),
                                    _ if provider.is_empty() => Some(model.to_string()),
                                    _ => Some(format!("{provider}/{model}")),
                                }
                            }
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut additions: Map<String, Value> = Map::new();
        for tier in TIER_NAMES {
            let ladder = ladder_of(tier);
            let fresh: Vec<Value> = seeded
                .iter()
                .filter_map(|g| {
                    // Seeded members are bare `conn/model` refs; ladder
                    // refs may carry `#variant` and may spell the model
                    // differently from the catalog (e.g. ladder
                    // `opencode/muse-ember-1.1-free#xhigh` vs catalog
                    // `opencode/muse-ember-1.1`). Map each ladder ref
                    // by (provider, normalized_model_key(model)) — strip
                    // `#variant`, split on the first `/`, normalize the
                    // model — so the seeded group lands with the exact
                    // ladder refs. Members in ladder order, deduped;
                    // group kept only when >=2 ladder refs map into it.
                    let mut ordered: Vec<String> = Vec::new();
                    for r in &ladder {
                        let base = r.split_once('#').map(|(b, _)| b).unwrap_or(r.as_str());
                        let Some((rprov, rmodel)) = base.split_once('/') else {
                            continue;
                        };
                        let rkey = normalized_model_key(rmodel);
                        let hit = g.iter().any(|m| {
                            let Some((mprov, mmodel)) = m.split_once('/') else {
                                return false;
                            };
                            mprov == rprov && normalized_model_key(mmodel) == rkey
                        });
                        if hit && !ordered.contains(r) {
                            ordered.push(r.clone());
                        }
                    }
                    if ordered.len() >= 2 {
                        Some(json!(ordered))
                    } else {
                        None
                    }
                })
                .collect();
            if !fresh.is_empty() {
                additions.insert(tier.to_string(), Value::Array(fresh));
            }
        }
        if additions.is_empty() {
            return;
        }
        let entry = router
            .entry("shareGroups".to_string())
            .or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        let groups = entry.as_object_mut().unwrap();
        for (tier, fresh) in additions {
            let list = groups
                .entry(tier)
                .or_insert_with(|| json!([]));
            if !list.is_array() {
                *list = json!([]);
            }
            let arr = list.as_array_mut().unwrap();
            for g in fresh.as_array().unwrap() {
                if arr.contains(g) {
                    continue;
                }
                // Union-only: a seeded group whose members overlap an
                // existing group (same normalized model key) extends
                // that group with its missing members instead of
                // landing beside it as a duplicate. Existing member
                // order and variant spellings are preserved verbatim;
                // nothing is ever removed or reordered. Disjoint
                // groups (existing user groups for other models) are
                // untouched and never merged into.
                let members: Vec<String> = g
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                let seed_key = members.first().map(|m| {
                    normalized_model_key(m.split_once('/').map(|(_, rest)| rest).unwrap_or(m.as_str()))
                });
                let mut extended = false;
                if let Some(key) = seed_key {
                    for existing in arr.iter_mut() {
                        let Some(ex_arr) = existing.as_array_mut() else { continue };
                        let ex_key = ex_arr.iter().filter_map(Value::as_str).next().map(|m| {
                            normalized_model_key(m.split_once('/').map(|(_, rest)| rest).unwrap_or(m))
                        });
                        if ex_key.as_deref() == Some(key.as_str()) {
                            for m in &members {
                                if !ex_arr.iter().any(|v| v.as_str() == Some(m.as_str())) {
                                    ex_arr.push(json!(m));
                                }
                            }
                            extended = true;
                            break;
                        }
                    }
                }
                if !extended {
                    arr.push(g.clone());
                }
            }
        }
    }
    let Some(auto) = doc.get_mut("auto").and_then(Value::as_object_mut) else {
        return;
    };
    let default_tiers: Option<Map<String, Value>> = auto
        .get("tiers")
        .and_then(Value::as_object)
        .cloned();
    // Default router: shareGroups live beside `tiers` at the top level.
    merge_into(auto, None, &seeded);
    if let Some(routers) = auto.get_mut("routers").and_then(Value::as_object_mut) {
        for router in routers.values_mut() {
            if let Some(obj) = router.as_object_mut() {
                merge_into(obj, default_tiers.as_ref(), &seeded);
            }
        }
    }
}

/// One canonical Claude connection: every legacy-gateway or
/// `claude-bridge` ref whose model is a `claude-*` model moves to the
/// single `claude-bridge` connection. Model and variant are
/// unchanged and position is preserved (1:1 swap, so the max-7 ladder
/// rule is unaffected). Walks `auto.tiers`, `auto.routers.*.tiers`,
/// `shareGroups` at both levels, and the scalar `auto.shadowBaseline`
/// string. Object-form refs
/// (`{provider, model, variant?}`) rewrite `provider`; string refs
/// (`"provider/model#variant"`) and share-group members rewrite the
/// provider prefix. Null/other entries are left untouched, as are
/// non-Claude models on the legacy provider. No-op (returns false)
/// unless a `claude-bridge` connection is configured — refs never
/// point at a missing connection. Idempotent; returns whether
/// anything changed. (Legacy values are matched via `concat!` so the
/// removed kind name appears only in the migration.)
pub fn canonicalize_claude_refs(doc: &mut Value) -> bool {
    fn is_canonical_target(doc: &Value) -> bool {
        // The harness (claude-bridge) is the one Claude subscription
        // provider now. Refs are only ever pointed at a configured
        // bridge connection, never a missing one.
        doc.get("duskrouter")
            .and_then(|dr| dr.get("connections"))
            .and_then(|c| c.get("claude-bridge"))
            .is_some()
    }
    fn rewrite_object(obj: &mut Map<String, Value>) -> bool {
        let applies = obj
            .get("provider")
            .and_then(Value::as_str)
            .is_some_and(|p| p.eq_ignore_ascii_case("litellm") || p.eq_ignore_ascii_case("claude-bridge"))
            && obj
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|m| m.to_ascii_lowercase().starts_with("claude-"));
        if applies {
            obj.insert(
                "provider".to_string(),
                Value::String("claude-bridge".to_string()),
            );
            true
        } else {
            false
        }
    }
    fn rewrite_string(s: &str) -> Option<String> {
        let r = autorouter_core_impl::config::parse_ref_string(s)?;
        if (r.provider.eq_ignore_ascii_case("litellm") || r.provider.eq_ignore_ascii_case("claude-bridge"))
            && r.model.to_ascii_lowercase().starts_with("claude-")
        {
            Some(match &r.variant {
                Some(v) => format!("claude-bridge/{}#{v}", r.model),
                None => format!("claude-bridge/{}", r.model),
            })
        } else {
            None
        }
    }
    fn rewrite_tier(items: &mut Vec<Value>) -> bool {
        let mut changed = false;
        for item in items.iter_mut() {
            match item {
                Value::Object(o) => changed |= rewrite_object(o),
                Value::String(s) => {
                    if let Some(new) = rewrite_string(s) {
                        *s = new;
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        changed
    }
    fn rewrite_tiers(router: &mut Map<String, Value>) -> bool {
        let mut changed = false;
        if let Some(tiers) = router.get_mut("tiers").and_then(Value::as_object_mut) {
            for ladder in tiers.values_mut() {
                if let Some(items) = ladder.as_array_mut() {
                    changed |= rewrite_tier(items);
                }
            }
        }
        changed
    }
    fn rewrite_share_groups(router: &mut Map<String, Value>) -> bool {
        let mut changed = false;
        if let Some(groups) = router
            .get_mut("shareGroups")
            .and_then(Value::as_object_mut)
        {
            for tier_groups in groups.values_mut() {
                if let Some(tier_groups) = tier_groups.as_array_mut() {
                    for group in tier_groups.iter_mut() {
                        if let Some(members) = group.as_array_mut() {
                            changed |= rewrite_tier(members);
                        }
                    }
                }
            }
        }
        changed
    }

    if !is_canonical_target(doc) {
        return false;
    }
    let Some(auto) = doc.get_mut("auto").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut changed = rewrite_tiers(auto) | rewrite_share_groups(auto);
    // Baselines live on each router too (auto.routers.*.shadowBaseline):
    // rewrite every one, not just the top-level default.
    let mut baselines: Vec<String> = Vec::new();
    baselines.push("".to_string());
    if let Some(routers) = auto.get("routers").and_then(Value::as_object) {
        baselines.extend(routers.keys().cloned());
    }
    for key in &baselines {
        let slot: Option<&mut Value> = if key.is_empty() {
            auto.get_mut("shadowBaseline")
        } else {
            auto.get_mut("routers")
                .and_then(Value::as_object_mut)
                .and_then(|r| r.get_mut(key))
                .and_then(Value::as_object_mut)
                .and_then(|o| o.get_mut("shadowBaseline"))
        };
        if let Some(slot) = slot {
            if let Some(s) = slot.as_str().and_then(rewrite_string) {
                *slot = Value::String(s);
                changed = true;
            }
        }
    }
    let baseline = auto.get("shadowBaseline").and_then(Value::as_str).and_then(rewrite_string);
    if let Some(baseline) = baseline {
        auto.insert("shadowBaseline".to_string(), Value::String(baseline));
        changed = true;
    }
    if let Some(routers) = auto.get_mut("routers").and_then(Value::as_object_mut) {
        for router in routers.values_mut() {
            if let Some(router) = router.as_object_mut() {
                changed |= rewrite_tiers(router);
                changed |= rewrite_share_groups(router);
            }
        }
    }
    changed
}

/// Load-time Claude migration: every `claude-headless/*` ref (tiers,
/// routers, share groups, shadow baselines) becomes `claude-bridge/*`
/// and the dead `claude-headless` connection is removed. Runs only
/// when a `claude-bridge` connection is configured (refs never point
/// at a missing connection); idempotent.
pub fn migrate_claude_headless_to_bridge(doc: &mut Value) -> bool {
    fn has_bridge(doc: &Value) -> bool {
        doc.get("duskrouter")
            .and_then(|dr| dr.get("connections"))
            .and_then(|c| c.get("claude-bridge"))
            .is_some()
    }
    fn rewrite_obj(obj: &mut Map<String, Value>) -> bool {
        if obj.get("provider").and_then(Value::as_str) == Some("claude-headless") {
            obj.insert("provider".to_string(), Value::String("claude-bridge".to_string()));
            true
        } else {
            false
        }
    }
    fn rewrite_str(s: &str) -> Option<String> {
        let r = autorouter_core_impl::config::parse_ref_string(s)?;
        if r.provider == "claude-headless" {
            Some(match &r.variant {
                Some(v) => format!("claude-bridge/{}#{v}", r.model),
                None => format!("claude-bridge/{}", r.model),
            })
        } else {
            None
        }
    }
    fn walk_items(items: &mut [Value]) -> bool {
        let mut changed = false;
        for item in items {
            match item {
                Value::Object(o) => changed |= rewrite_obj(o),
                Value::String(s) => {
                    if let Some(n) = rewrite_str(s) {
                        *s = n;
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        changed
    }
    fn walk_router(router: &mut Map<String, Value>) -> bool {
        let mut changed = false;
        if let Some(tiers) = router.get_mut("tiers").and_then(Value::as_object_mut) {
            for ladder in tiers.values_mut() {
                if let Some(items) = ladder.as_array_mut() {
                    changed |= walk_items(items);
                }
            }
        }
        if let Some(groups) = router.get_mut("shareGroups").and_then(Value::as_object_mut) {
            for tier_groups in groups.values_mut() {
                if let Some(gs) = tier_groups.as_array_mut() {
                    for g in gs {
                        if let Some(members) = g.as_array_mut() {
                            changed |= walk_items(members);
                        }
                    }
                }
            }
        }
        changed
    }
    if !has_bridge(doc) {
        return false;
    }
    let mut changed = false;
    if let Some(conns) = doc
        .get_mut("duskrouter")
        .and_then(|dr| dr.get_mut("connections"))
        .and_then(Value::as_object_mut)
    {
        if conns.remove("claude-headless").is_some() {
            changed = true;
        }
    }
    let Some(auto) = doc.get_mut("auto").and_then(Value::as_object_mut) else {
        return changed;
    };
    changed |= walk_router(auto);
    if let Some(b) = auto.get_mut("shadowBaseline") {
        if let Some(s) = b.as_str().and_then(rewrite_str) {
            *b = Value::String(s);
            changed = true;
        }
    }
    if let Some(routers) = auto.get_mut("routers").and_then(Value::as_object_mut) {
        for router in routers.values_mut() {
            if let Some(obj) = router.as_object_mut() {
                changed |= walk_router(obj);
                if let Some(b) = obj.get_mut("shadowBaseline") {
                    if let Some(s) = b.as_str().and_then(rewrite_str) {
                        *b = Value::String(s);
                        changed = true;
                    }
                }
            }
        }
    }
    changed
}

/// Load-time migration for the removed gateway connection kind.
///
/// Legacy `litellm/claude-*` refs become `claude-bridge/claude-*` when
/// a bridge connection exists (shared with `canonicalize_claude_refs`);
/// every other `litellm/<model>` ref is dropped with a warning (no
/// canonical home). A connection entry still typed with the removed
/// kind is retyped to the generic OpenAI-compatible kind so it loads
/// as a normal endpoint, with a warning. Idempotent; returns whether
/// anything changed. Never errors — stale configs must still load and
/// save.
pub fn migrate_legacy_gateway_refs(doc: &mut Value) -> bool {
    // Matches only on-disk legacy values; the kind itself is gone.
    const LEGACY: &str = "litellm";
    let mut changed = false;
    // 1) Connection entries typed with the removed kind -> generic.
    if let Some(conns) = doc
        .get_mut("duskrouter")
        .and_then(|d| d.get_mut("connections"))
        .and_then(|c| c.as_object_mut())
    {
        // Vec so the map is not borrowed while renaming below.
        let conn_ids: Vec<String> = conns.keys().cloned().collect();
        for id in &conn_ids {
            let Some(conn) = conns.get_mut(id) else { continue };
            let legacy_type = conn
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case(LEGACY));
            if legacy_type {
                tracing::warn!(
                    "config migration: connection {id:?} retyped from removed gateway kind to generic (openai-compat)"
                );
                if let Some(obj) = conn.as_object_mut() {
                    obj.insert(
                        "type".to_string(),
                        Value::String("openai-compat".to_string()),
                    );
                }
                changed = true;
            }
        }
        // A connection id spelled like the removed kind still names it on
        // disk after retype; rename it (refs to it were dropped/moved above
        // or below, so nothing points at the old id).
        let legacy_ids: Vec<String> = conns
            .keys()
            .filter(|id| id.eq_ignore_ascii_case(LEGACY))
            .cloned()
            .collect();
        for old in legacy_ids {
            let new_id = "legacy-gateway".to_string();
            if conns.contains_key(&new_id) {
                continue;
            }
            if let Some(entry) = conns.remove(&old) {
                tracing::warn!(
                    "config migration: connection id {old:?} renamed to {new_id:?} (removed gateway name)"
                );
                conns.insert(new_id, entry);
                changed = true;
            }
        }
    }
    // 1b) Judge provider on the removed kind -> shim (same endpoint fields,
    //     never silently repointed at another backend). Case-insensitive;
    //     absent/other values untouched.
    if let Some(dr) = doc.get_mut("duskrouter").and_then(Value::as_object_mut) {
        let jev_legacy = dr.get("jevProvider").and_then(Value::as_str)
            .is_some_and(|p| p.eq_ignore_ascii_case(LEGACY));
        if jev_legacy {
            tracing::warn!(
                "config migration: duskrouter.jevProvider was removed gateway kind; migrated to \"shim\" (jevUrl/jevName/jevModel kept, review them)"
            );
            dr.insert("jevProvider".to_string(), Value::String("shim".to_string()));
            changed = true;
        }
    }
    // 2) Claude refs move to the bridge when one exists.
    if canonicalize_claude_refs(doc) {
        changed = true;
    }
    // 3) Drop any remaining stray refs on the removed provider.
    fn drop_stray(items: &mut Vec<Value>, legacy: &str) -> bool {
        let mut changed = false;
        let mut kept: Vec<Value> = Vec::with_capacity(items.len());
        for item in items.iter() {
            let stray = match item {
                Value::Object(o) => {
                    o.get("provider")
                        .and_then(Value::as_str)
                        .is_some_and(|p| p.eq_ignore_ascii_case(legacy))
                }
                Value::String(s) => autorouter_core_impl::config::parse_ref_string(s.as_str())
                    .is_some_and(|r| r.provider.eq_ignore_ascii_case(legacy)),
                _ => false,
            };
            if stray {
                tracing::warn!(
                    "config migration: dropped stray ref on removed gateway provider: {item}"
                );
                changed = true;
            } else {
                kept.push(item.clone());
            }
        }
        *items = kept;
        changed
    }
    fn heal_trial(router: &mut Map<String, Value>, legacy: &str) -> bool {
        // CRIT-2: trial.candidate on the removed provider can never
        // validate (unknown connection). Migrate a claude candidate
        // to the bridge when the move applies; otherwise disable
        // trials (enabled=false, candidate key removed) with a warning so
        // the save unblocks instead of failing forever.
        let Some(trial) = router.get_mut("trial").and_then(Value::as_object_mut) else {
            return false;
        };
        let Some(cand) = trial.get("candidate").and_then(Value::as_str).map(str::to_string) else {
            return false;
        };
        let Some(r) = autorouter_core_impl::config::parse_ref_string(&cand) else {
            return false;
        };
        if !r.provider.eq_ignore_ascii_case(legacy) {
            return false;
        }
        tracing::warn!(
            "config migration: healed trial.candidate on removed gateway provider: {cand}"
        );
        trial.insert("enabled".to_string(), Value::Bool(false));
        // Remove the key: a null candidate is rejected by the raw-shape
        // gate on the next load, so the healed doc must omit it.
        trial.remove("candidate");
        true
    }
    fn drop_router(router: &mut Map<String, Value>, legacy: &str) -> bool {
        let mut changed = false;
        changed |= heal_trial(router, legacy);
        if let Some(tiers) = router.get_mut("tiers").and_then(Value::as_object_mut) {
            for ladder in tiers.values_mut() {
                if let Some(items) = ladder.as_array_mut() {
                    changed |= drop_stray(items, legacy);
                }
            }
        }
        if let Some(groups) = router.get_mut("shareGroups").and_then(Value::as_object_mut) {
            for tg in groups.values_mut() {
                if let Some(gs) = tg.as_array_mut() {
                    for g in gs.iter_mut() {
                        if let Some(members) = g.as_array_mut() {
                            changed |= drop_stray(members, LEGACY);
                        }
                    }
                }
            }
        }
        changed
    }
    // No connection-based fallback: never invent a model from a
    // connection id, and never pick a pay-as-you-go or retyped-legacy
    // (now openai-compat) connection. Empty enforce tiers fill only
    // from this router's other tiers or (named) the default router's
    // same tier; otherwise the tier stays empty and the router is
    // forced observe-only (shadow) with a persisted warning.
    if let Some(auto) = doc.get_mut("auto").and_then(Value::as_object_mut) {
        changed |= drop_router(auto, LEGACY);
        // Default router's tiers, for named-router same-tier fallback only.
        let default_tiers: std::collections::BTreeMap<String, Value> = auto
            .get("tiers")
            .and_then(Value::as_object)
            .map(|tiers| {
                tiers
                    .iter()
                    .filter_map(|(t, v)| v.as_array().and_then(|a| a.first()).map(|f| (t.clone(), f.clone())))
                    .collect()
            })
            .unwrap_or_default();
        // Baselines on the removed provider cannot survive: clear them.
        if let Some(b) = auto.get("shadowBaseline").and_then(Value::as_str) {
            if autorouter_core_impl::config::parse_ref_string(b)
                .is_some_and(|r| r.provider.eq_ignore_ascii_case(LEGACY))
            {
                tracing::warn!(
                    "config migration: dropped shadowBaseline on removed gateway provider: {b}"
                );
                auto.insert("shadowBaseline".to_string(), Value::Null);
                changed = true;
            }
        }
        if let Some(routers) = auto.get_mut("routers").and_then(Value::as_object_mut) {
            let keys: Vec<String> = routers.keys().cloned().collect();
            for k in keys {
                if let Some(r) = routers.get_mut(&k).and_then(Value::as_object_mut) {
                    changed |= drop_router(r, LEGACY);
                    // Named routers carry their own shadowBaseline; a
                    // removed-provider baseline cannot survive either.
                    let named_legacy = r.get("shadowBaseline").and_then(Value::as_str)
                        .is_some_and(|b| {
                            autorouter_core_impl::config::parse_ref_string(b)
                                .is_some_and(|x| x.provider.eq_ignore_ascii_case(LEGACY))
                        });
                    if named_legacy {
                        tracing::warn!(
                            "config migration: dropped shadowBaseline on removed gateway provider in router {k}"
                        );
                        r.insert("shadowBaseline".to_string(), Value::Null);
                        changed = true;
                    }
                    changed |= heal_empty_router(r, &default_tiers);
                }
            }
        }
        // Empty enforce tier: fill only from this router's other tiers
        // or (named) the default router's same tier. Never invented.
        // If any tier stays empty, force observe-only (shadow) and
        // persist `migrationWarning` for the Routers page.
        fn heal_empty_router(
            auto: &mut Map<String, Value>,
            default_tiers: &std::collections::BTreeMap<String, Value>,
        ) -> bool {
            heal_empty_inner(auto, "", Some(default_tiers))
        }
        fn heal_empty(auto: &mut Map<String, Value>) -> bool {
            heal_empty_inner(auto, "enforce", None)
        }
        fn heal_empty_inner(
            auto: &mut Map<String, Value>,
            required_mode: &str,
            default_tiers: Option<&std::collections::BTreeMap<String, Value>>,
        ) -> bool {
            let mode = auto.get("mode").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            if !required_mode.is_empty() && mode != required_mode {
                return false;
            }
            if required_mode.is_empty() && mode == "shadow" {
                return false;
            }
            let Some(tiers) = auto.get_mut("tiers").and_then(Value::as_object_mut) else {
                return false;
            };
            let first_survivor: Option<Value> = tiers
                .values()
                .filter_map(Value::as_array)
                .find(|a| !a.is_empty())
                .and_then(|a| a.first().cloned());
            let mut healed = false;
            let mut unfilled: Vec<String> = Vec::new();
            for (tier, ladder) in tiers.iter_mut() {
                if !ladder.as_array().is_some_and(|a| a.is_empty()) {
                    continue;
                }
                let fill = first_survivor
                    .clone()
                    .or_else(|| default_tiers.and_then(|d| d.get(tier).cloned()));
                match fill {
                    Some(f) => {
                        tracing::warn!("config migration: enforce tier {tier} emptied by removed-gateway refs; restored fallback {f}");
                        *ladder = Value::Array(vec![f]);
                        healed = true;
                    }
                    None => unfilled.push(tier.clone()),
                }
            }
            if unfilled.is_empty() {
                return healed;
            }
            unfilled.sort();
            let msg = format!(
                "No surviving model for tier(s) {} after removed-gateway migration; tier left empty and router set to observe-only (shadow). Add a model to each empty tier, then set Live again.",
                unfilled.join(", ")
            );
            tracing::warn!("config migration: {msg}");
            auto.insert("mode".to_string(), Value::String("shadow".to_string()));
            auto.insert("migrationWarning".to_string(), Value::String(msg));
            true
        }
        changed |= heal_empty(auto);
    }
    // IMP-2: top-level selector routes on the removed provider are dropped
    // (claude route entries already became claude-bridge above). A role
    // left empty keeps its key with an empty array; validate_selector_config
    // rejects empty routes on the next load, so drop the role instead.
    if let Some(routes) = doc.get_mut("routes").and_then(Value::as_object_mut) {
        let mut emptied: Vec<String> = Vec::new();
        for (role, entries) in routes.iter_mut() {
            if let Some(items) = entries.as_array_mut() {
                if drop_stray(items, LEGACY) {
                    changed = true;
                }
                if items.is_empty() {
                    emptied.push(role.clone());
                }
            }
        }
        for role in emptied {
            tracing::warn!(
                "config migration: routes.{role} emptied by removed-gateway refs; role dropped"
            );
            routes.remove(&role);
            changed = true;
        }
    }
    changed
}

/// Seed the default (Auto) router tiers from the configured connections
/// when Auto has no tiers of its own: every tier gets the first model
/// known for each connection (from `catalog_page`). Connections with no
/// known model are skipped — a ref is never invented from the connection
/// id. Rewrites only empty tiers — a user-edited Auto is never touched.
/// Share-group seeding runs first, so models served by >=2 connections
/// group even when tiers already exist.
pub fn seed_auto_tiers_from_connections(
    doc: &mut Value,
    models_by_conn: &std::collections::BTreeMap<String, Vec<String>>,
) {
    // Migrate legacy headless refs onto the bridge, then
    // canonicalize: share-group seeding and tier seeding below
    // see (and keep) only canonical refs. No-op without the connection.
    migrate_claude_headless_to_bridge(doc);
    canonicalize_claude_refs(doc);
    // Runs before the has_refs early return so existing tiers still gain
    // share groups for shared models on the next seed pass.
    seed_share_groups_from_connections(doc, models_by_conn);
    let Some(auto) = doc.get_mut("auto") else {
        return;
    };
    if !auto.is_object() {
        return;
    }
    if auto.get("deleted").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let has_refs = auto
        .get("tiers")
        .and_then(Value::as_object)
        .map(|o| {
            o.values().any(|v| {
                v.as_array()
                    .map(|a| {
                        !a.is_empty()
                            && autorouter_core_impl::config::parse_ref_value(&a[0]).is_some()
                    })
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    if has_refs {
        return;
    }
    let mut ladder: Vec<Value> = Vec::new();
    for (conn, models) in models_by_conn {
        let Some(model) = models.first() else {
            continue; // never invent `conn/conn` from the connection id
        };
        let r = format!("{conn}/{model}");
        if autorouter_core_impl::config::parse_ref_string(&r).is_some() {
            ladder.push(json!(r));
        }
    }
    if ladder.is_empty() {
        return;
    }
    let obj = auto.as_object_mut().unwrap();
    let tiers_entry = obj
        .entry("tiers".to_string())
        .or_insert_with(|| json!({}));
    if !tiers_entry.is_object() {
        *tiers_entry = json!({});
    }
    let tiers_obj = tiers_entry.as_object_mut().unwrap();
    for t in TIER_NAMES {
        let entry = tiers_obj.entry(t.to_string()).or_insert_with(|| json!([]));
        let empty = entry.as_array().map(|a| a.is_empty()).unwrap_or(true);
        if empty {
            *entry = Value::Array(ladder.clone());
        }
    }
}

/// Default named seed routers (26 Sub-Agent unchanged, 33 Lead-Agent).
/// Single source for both persisted first-run seeding and the GUI
/// starter rows (see `gui::default_seed_tiers`).
pub fn default_seed_routers() -> Value {
    // REASONING tier is shown to users as "Maximum"; the internal
    // config key stays REASONING and every ref there carries #max.
    let sub_muse = "opencode-go/muse-ember-1.1#max";
    let sub_deepseek = "opencode-go/deepseek-v4.1-flash#max";
    let sub_hy4 = "opencode-go/hy4-flash#high";
    let sub_haiku = "claude-bridge/claude-haiku-5-5#high";
    let sub_simple = json!([
        "opencode/muse-ember-1.1-free#xhigh",
        "opencode/deepseek-v4.1-flash-free#max",
        sub_muse,
        sub_hy4,
        sub_deepseek,
        sub_haiku,
    ]);
    let sub_medium = json!([
        sub_muse,
        sub_deepseek,
        sub_hy4,
        sub_haiku,
    ]);
    let sub_complex = json!([
        sub_muse,
        "opencode-go/kimi-k3.2-flash#max",
        "claude-bridge/claude-sonnet-5-6#high",
    ]);
    let sub_reasoning = json!([
        sub_muse,
        "opencode-go/kimi-k3.2-flash#max",
        "claude-bridge/claude-opus-5-6#max",
    ]);
    json!({
        "lead-agent-router": {
            "name": "Lead-Agent-Router",
            "mode": "shadow",
            "tiers": {
                "SIMPLE": [
                    "local/swift-qwen4-35b#xhigh",
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "opencode-go/glm-5.3-flash#high",
                    "claude-bridge/claude-haiku-5-5#xhigh",
                ],
                "MEDIUM": [
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "claude-bridge/claude-sonnet-5-6#high",
                    "opencode-go/kimi-k3.2-flash#high",
                ],
                "COMPLEX": [
                    "claude-bridge/claude-sonnet-5-6#xhigh",
                    "claude-bridge/claude-opus-5-6#medium",
                    "opencode-go/kimi-k3.2-flash#max",
                ],
                "REASONING": [
                    "claude-bridge/claude-opus-5-6#max",
                    "opencode-go/kimi-k3.2-flash#max",
                    "opencode-go/minimax-m4#max",
                ],
            },
        },
        "sub-agent-router": {
            "name": "Sub-Agent-Router",
            "mode": "shadow",
            "tiers": {
                "SIMPLE": sub_simple,
                "MEDIUM": sub_medium,
                "COMPLEX": sub_complex,
                "REASONING": sub_reasoning,
            },
        },
    })
}

/// Insert default named routers only when the document has never declared an
/// `auto.routers` map (first-run or pre-router config). An explicit `routers` map
/// — including `{}` after deleting every router — is never reseeded (26).
fn with_seed_routers(text: &str) -> String {
    let Ok(mut raw) = serde_json::from_str::<Value>(text) else {
        return text.to_string();
    };
    if raw.get("auto").and_then(|a| a.get("routers")).is_some() {
        return text.to_string();
    }
    let Some(obj) = raw.as_object_mut() else {
        return text.to_string();
    };
    match obj.entry("auto".to_string()) {
        serde_json::map::Entry::Vacant(v) => {
            v.insert(json!({"routers": default_seed_routers()}));
        }
        serde_json::map::Entry::Occupied(mut o) => {
            let Some(auto_obj) = o.get_mut().as_object_mut() else {
                return text.to_string();
            };
            auto_obj.insert("routers".to_string(), default_seed_routers());
        }
    }
    serde_json::to_string(&raw).unwrap_or_else(|_| text.to_string())
}

/// `load(dir)` per Task 3 interface: read `dir/config.json`.
pub fn load(dir: &Path) -> Result<RuntimeConfig, String> {
    load_dir(dir)
}

/// Atomic write: `config.json.tmp` → fsync file+dir → `.bak-<ts>`
/// copy of previous → rename over `config.json`. `config.json` is
/// never partial; rename failure leaves the old file serving.
/// Task 8 note: text written here is the already-validated document;
/// callers at the API layer go through `save_text`/`save_panel`.
/// SEC2 B1/B2 root-cause gate: every config write converges here, so
/// the literal-secret write gate + secret-named-field strip live here
/// (moved from `api.rs`, which only one of six production callers
/// invoked — GUI `persist_doc`, `lib.rs` seeding, and `save_text`
/// seeding all bypassed it). Known-key literals are read from this
/// dir's `secrets.json` (encrypted at rest; decrypted in memory only,
/// never logged). Secret-named fields are stripped silently so a
/// `apiKey`-named field never reaches disk or a `.bak` copy. Restore's
/// separate `secrets` block is not gated here (not part of this doc).
pub(crate) fn gate_config_write(
    dir: &Path,
    doc: &Value,
) -> Result<Value, String> {
    let secrets = known_secret_literals_in_dir(dir);
    if let Some(path) = find_secret_literal(doc, &secrets, "") {
        return Err(format!(
            "config contains a known secret value at '{path}' (value redacted)"
        ));
    }
    Ok(doc.clone())
}

/// Known provider-key literals stored in this data dir. Best-effort:
/// a store that cannot be read (no `secrets.json` yet, unreadable in
/// tests) contributes none — the pattern check in `validate_duskrouter`
/// still applies, and named-field stripping is independent of this.
pub(crate) fn known_secret_literals_in_dir(dir: &Path) -> Vec<String> {
    let Ok(blob) = crate::auth::load_secrets_file(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(pks) = blob.get("providerKeys").and_then(Value::as_object) {
        for v in pks.values() {
            if let Some(k) = v.as_str() {
                if !k.is_empty() {
                    out.push(k.to_string());
                }
            }
        }
    }
    out
}

/// Find a known-secret literal anywhere in a config value (keys or
/// string values, any field name). Returns a path naming parent fields
/// only — never the secret or the offending key.
/// Minimum length for a stored key to take part in the known-literal
/// write gate. Shorter keys (e.g. a local provider's `x` or `medium`)
/// are substrings of ordinary config text and would make every save
/// fail; the pattern check (`is_secret_looking`) still covers real
/// key shapes. Shared by both gate copies; redaction is unaffected.
pub(crate) const MIN_LITERAL_SECRET_LEN: usize = 8;

/// Literal-gate predicate: only stored keys at least
/// [`MIN_LITERAL_SECRET_LEN`] chars long gate the write.
pub(crate) fn is_literal_secret(sec: &str) -> bool {
    sec.len() >= MIN_LITERAL_SECRET_LEN
}

pub(crate) fn find_secret_literal(
    v: &Value,
    secrets: &[String],
    path: &str,
) -> Option<String> {
    match v {
        Value::String(s) => secrets
            .iter()
            .find(|sec| is_literal_secret(sec) && s.contains(sec.as_str()))
            .map(|_| path.to_string()),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .find_map(|(i, item)| {
                find_secret_literal(item, secrets, &format!("{path}[{i}]"))
            }),
        Value::Object(o) => o.iter().find_map(|(k, val)| {
            if secrets
                .iter()
                .any(|sec| is_literal_secret(sec) && k.contains(sec.as_str()))
            {
                // Stop at the parent path: the key itself may carry it.
                return Some(if path.is_empty() {
                    "<field>".to_string()
                } else {
                    path.to_string()
                });
            }
            let p = if path.is_empty() {
                k.clone()
            } else {
                format!("{path}.{k}")
            };
            find_secret_literal(val, secrets, &p)
        }),
        _ => None,
    }
}

/// Secret-named field predicate (shared write + read paths).
pub(crate) fn is_secret_named_field(key: &str) -> bool {
    // FIX4: normalize (lowercase, strip non-alnum) so variants like
    // `secretKey` / `bearerToken` / `Authorization` / `api-key` match.
    // `token` alone is too broad (maxTokens, tokenBudget), so it only
    // counts as the whole field or a suffix (`...token`).
    let norm: String = key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect();
    if norm.is_empty() {
        return false;
    }
    norm.contains("apikey")
        || norm.contains("jevkey")
        || norm.contains("secret")
        || norm.contains("password")
        || norm.contains("passwd")
        || norm.contains("bearer")
        || norm.contains("authorization")
        || norm == "token"
        || norm.ends_with("token")
}

/// Remove secret-named fields in place, recording dropped names.
pub(crate) fn strip_secret_named_fields(
    v: &mut Value,
    dropped: &mut Vec<Value>,
) {
    match v {
        Value::Object(o) => {
            let keys: Vec<String> = o
                .keys()
                .filter(|k| is_secret_named_field(k))
                .cloned()
                .collect();
            for k in keys {
                o.remove(&k);
                dropped.push(json!(k));
            }
            for val in o.values_mut() {
                strip_secret_named_fields(val, dropped);
            }
        }
        Value::Array(a) => {
            for item in a.iter_mut() {
                strip_secret_named_fields(item, dropped);
            }
        }
        _ => {}
    }
}

pub fn save_atomic(dir: &Path, text: &str) -> Result<(), String> {
    // Validate before touching disk when the text parses as a merged
    // doc (Task 8: validation on every save before touching disk).
    // Plain-text atomic writes from tests/tools that do not parse as
    // a full config still go through the atomic path unchanged.
    //
    // SEC2 B1/B2: parseable docs pass the converged write gate
    // (known-literal refusal + secret-named-field strip) here so
    // every writer — api `persist_*`, GUI `persist_doc`, `lib.rs`
    // seeding, `save_text` seeding — is gated by construction. The
    // stripped text is what reaches disk; callers serving a live
    // snapshot from their pre-save doc re-derive from the stripped
    // text (see `api.rs`/`lib.rs` callers).
    let mut effective_text: Option<String> = None;
    if let Ok(cfg) = build_runtime(text) {
        validate_duskrouter(&cfg)?;
        if let Ok(mut doc) = serde_json::from_str::<Value>(text) {
            let mut dropped: Vec<Value> = Vec::new();
            strip_secret_named_fields(&mut doc, &mut dropped);
            let gated = gate_config_write(dir, &doc)?;
            effective_text = Some(
                serde_json::to_string_pretty(&gated)
                    .map_err(|e| format!("config invalid: {e}"))?,
            );
        }
    }
    let text = effective_text.as_deref().unwrap_or(text);
    std::fs::create_dir_all(dir).map_err(|e| format!("create data dir: {e}"))?;
    let target = dir.join("config.json");
    let tmp = dir.join("config.json.tmp");

    let mut pretty = text.to_string();
    if !pretty.ends_with('\n') {
        pretty.push('\n');
    }
    {
        // FIX3: config.json can carry no keys, but keep the same 0600
        // discipline as secrets.json on Unix (data-dir ACL on Windows).
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(|e| format!("create tmp: {e}"))?;
        f.write_all(pretty.as_bytes())
            .map_err(|e| format!("write tmp: {e}"))?;
        f.sync_all().map_err(|e| format!("fsync tmp: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
    }
    fsync_dir(dir);

    // Keep previous file as config.json.bak-<ts> (and plain .bak alias).
    if target.exists() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = std::fs::copy(&target, dir.join(format!("config.json.bak-{ts}")));
        let _ = std::fs::copy(&target, dir.join("config.json.bak"));
    }

    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename tmp over config.json: {e}")
    })?;
    fsync_dir(dir);
    Ok(())
}

fn fsync_dir(dir: &Path) {
    // Best-effort directory fsync (no-op where unsupported, e.g. some
    // Windows volumes); the file fsync above is the hard guarantee.
    if let Ok(f) = std::fs::File::open(dir) {
        let _ = f.sync_all();
    }
}

/// Reject a raw model id containing '#' on catalog import so
/// `lib::parse_ref` never sees `MultipleVariantSeparators` from a
/// model id that itself carries a hash (Task 8 T1).
pub fn reject_raw_hash_model_id(model_id: &str) -> Result<(), String> {
    if model_id.contains('#') {
        return Err(format!(
            "model id {model_id:?} contains '#': raw-hash model ids are rejected on catalog import (use provider/model#variant refs)"
        ));
    }
    Ok(())
}

/// Panel-save (Task 8): full-map merge via core `merge_panel_save`,
/// shallow-merge any top-level `duskrouter` edits, validate, atomic
/// write, swap snapshot. `edits` for one-router tier edits is
/// `{"auto":{"routers":<full surviving map>}}` (missing key = deleted).
pub fn save_panel(
    store: &ConfigStore,
    tab: &str,
    fresh_text: &str,
    edits_json: &str,
) -> Result<(), String> {
    let merged_doc = merge_panel_save(tab, fresh_text, edits_json)?;
    let final_doc = if let Ok(edits) = serde_json::from_str::<Value>(edits_json) {
        if let Some(dr) = edits.get("duskrouter").cloned() {
            let mut out = merged_doc.as_object().cloned().unwrap_or_default();
            match (out.get_mut("duskrouter"), &dr) {
                (Some(Value::Object(cur)), Value::Object(new)) => {
                    for (k, v) in new {
                        cur.insert(k.clone(), v.clone());
                    }
                }
                _ => {
                    out.insert("duskrouter".to_string(), dr);
                }
            }
            Value::Object(out)
        } else {
            merged_doc
        }
    } else {
        merged_doc
    };
    let text = serde_json::to_string_pretty(&final_doc)
        .map_err(|e| format!("merged doc not serializable: {e}"))?;
    store.save_text(&text)
}

fn is_secret_looking(s: &str) -> bool {
    let t = s.trim();
    let low = t.to_ascii_lowercase();
    low.starts_with("sk-")
        || low.starts_with("oc_sk_")
        || low.starts_with("sk-ant-")
        || low.contains("api_key=")
        || low.contains("api_key:")
        || low.contains("apikey=")
}

/// Task 8 validation (9.2 steps 2–4 + 10.2 ranges):
/// - selector roles shape via core `validate_selector_config` (when
///   `routes` present)
/// - ladders ≤7 refs/line, every ref parses, group members in ladder
/// - slug-safe named-router keys (`slugify_router_id(k) == k`)
/// - no secret-looking strings anywhere in the doc (value redacted)
/// - every ladder ref provider resolves to a known
///   `duskrouter.connections` id (fail-closed when connections are
///   configured; unknown → Err naming the provider)
/// - `jevTimeoutMs` 100..=5000, `jevMaxInFlight` 1..=16
/// - tiers non-empty when mode=enforce
/// - every `connections[*].baseUrl` and `jevUrl` passes
///   `ssrf::validate_connection_url` (FIX-D1: PUT /api/config and
///   on-disk polls are write paths too, not just provider CRUD)
/// Errors name the offending tier/index/provider (spec T4 → 400).
/// `duskrouter.advertisedProviders` as a set: `None` when the key is
/// absent (all providers advertised); `Some(set)` otherwise — an
/// empty set advertises none. Same present-vs-absent semantics as
/// `dw_auto_group_providers`.
pub fn advertised_provider_ids(doc: &Value) -> Option<std::collections::HashSet<String>> {
    let dr = doc.get("duskrouter")?;
    let v = dr.get("advertisedProviders")?;
    if v.is_null() {
        return None;
    }
    // Present but non-array (malformed config) fails closed: the key
    // was meant to restrict advertisement, so advertise none.
    let Some(v) = v.as_array() else {
        return Some(std::collections::HashSet::new());
    };
    Some(
        v.iter()
            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
    )
}

/// Is provider `conn` advertised on `/v1/models`? Absent
/// `advertisedProviders` advertises every provider.
pub fn provider_advertised(doc: &Value, conn: &str) -> bool {
    advertised_provider_ids(doc).map_or(true, |s| s.contains(conn))
}

/// Explicit per-model advertisement override for `key`
/// (`conn/model`, bare normalized group key, or GUI ungrouped row
/// key `m:conn:model` — normalized to `conn/model` first, falling
/// back to the literal key for legacy `m:`-keyed entries):
/// `Some(bool)` wins, `None` (absent / non-bool entry) follows the
/// provider tick.
pub fn advertised_model_override(doc: &Value, key: &str) -> Option<bool> {
    let dr = doc.get("duskrouter")?;
    let models = dr.get("advertisedModels")?.as_object()?;
    if let Some(rest) = key.strip_prefix("m:") {
        if let Some((conn, model)) = rest.split_once(':') {
            let direct = format!("{conn}/{model}");
            if let Some(b) = models.get(&direct).and_then(Value::as_bool) {
                return Some(b);
            }
        }
    }
    models.get(key).and_then(Value::as_bool)
}

/// Direct `conn/model` row: an explicit override for
/// `format!("{conn}/{model}")` wins, else the provider tick.
pub fn direct_row_advertised(doc: &Value, conn: &str, model: &str) -> bool {
    advertised_model_override(doc, &format!("{conn}/{model}"))
        .unwrap_or_else(|| provider_advertised(doc, conn))
}

/// GUI/group row: an explicit override for `row_key`
/// (bare normalized group key, `conn/model` for a direct row, or
/// `m:conn:model` for an ungrouped row)
/// wins; otherwise every offering provider must be advertised
/// (empty `providers` = true).
pub fn gui_row_advertised(doc: &Value, row_key: &str, providers: &[String]) -> bool {
    if let Some(b) = advertised_model_override(doc, row_key) {
        return b;
    }
    providers.iter().all(|p| provider_advertised(doc, p))
}

pub fn validate_duskrouter(cfg: &RuntimeConfig) -> Result<(), String> {
    validate_duskrouter_inner(cfg, true)
}

/// First-load validation: identical to [`validate_duskrouter`] except
/// an empty enforce-mode tier ladder is tolerated (see `load_dir`).
/// SSRF, secret-string, provider, and shape checks remain hard.
fn validate_duskrouter_first_load(cfg: &RuntimeConfig) -> Result<(), String> {
    validate_duskrouter_inner(cfg, false)
}

fn validate_duskrouter_inner(
    cfg: &RuntimeConfig,
    enforce_tier_nonempty: bool,
) -> Result<(), String> {
    let merged = &cfg.merged;

    // `duskrouter.grouping`: strict shape (autoGroup on,
    // pay-as-you-go excluded by default; see grouping.rs).
    crate::grouping::validate_grouping(merged)?;
    crate::connections::validate_dynamic_weighting(merged)?;

    // `duskrouter.exposeDirectModels` (spec 1.5): boolean-or-absent.
    if let Some(v) = merged.get("duskrouter").and_then(|d| d.get("exposeDirectModels")) {
        if !v.is_null() && v.as_bool().is_none() {
            return Err(format!(
                "duskrouter.exposeDirectModels: must be a boolean, got {v}"
            ));
        }
    }

    // `duskrouter.forceZdr`: boolean-or-absent (mirror above); non-bool
    // must never silently flip the privacy floor.
    if let Some(v) = merged.get("duskrouter").and_then(|d| d.get("forceZdr")) {
        if !v.is_null() && v.as_bool().is_none() {
            return Err(format!(
                "duskrouter.forceZdr: must be a boolean, got {v}"
            ));
        }
    }

    // `duskrouter.contextCapEnabled`: boolean-or-absent (mirror forceZdr).
    if let Some(v) = merged.get("duskrouter").and_then(|d| d.get("contextCapEnabled")) {
        if !v.is_null() && v.as_bool().is_none() {
            return Err(format!(
                "duskrouter.contextCapEnabled: must be a boolean, got {v}"
            ));
        }
    }

    // `duskrouter.advertisedProviders` / `advertisedModels` (model
    // advertisement): absent/null tolerated. Present must be an array
    // of non-empty strings / a string→bool map; unknown provider ids
    // and bare model keys are tolerated.
    {
        let dr = merged.get("duskrouter");
        if let Some(v) = dr.and_then(|d| d.get("advertisedProviders")) {
            if !v.is_null() {
                let bad = match v.as_array() {
                    Some(a) => a
                        .iter()
                        .any(|x| x.as_str().is_none_or(|s| s.trim().is_empty())),
                    None => true,
                };
                if bad {
                    return Err(format!(
                        "duskrouter.advertisedProviders: must be an array of non-empty strings, got {v}"
                    ));
                }
            }
        }
        if let Some(v) = dr.and_then(|d| d.get("advertisedModels")) {
            if !v.is_null() {
                let bad = match v.as_object() {
                    Some(o) => o.values().any(|x| x.as_bool().is_none()),
                    None => true,
                };
                if bad {
                    return Err(format!(
                        "duskrouter.advertisedModels: must be an object mapping string → bool, got {v}"
                    ));
                }
            }
        }
    }

    // `duskrouter.contextCap`: present non-null must be a finite number in
    // 1024..=10_000_000 (rejected even when disabled: the field is
    // meaningless otherwise).
    if let Some(v) = merged.get("duskrouter").and_then(|d| d.get("contextCap")) {
        if !v.is_null() {
            let ok = v.as_f64().is_some_and(|f| {
                f.is_finite() && (1024.0..=10_000_000.0).contains(&f)
            });
            if !ok {
                return Err(format!(
                    "duskrouter.contextCap: must be a number in 1024..=10000000, got {v}"
                ));
            }
        }
    }
    fn walk(v: &Value) -> Result<(), String> {
        match v {
            Value::String(s) => {
                if is_secret_looking(s) {
                    return Err(
                        "config contains a secret-looking string (value redacted)".to_string()
                    );
                }
                Ok(())
            }
            Value::Array(a) => {
                for x in a {
                    walk(x)?;
                }
                Ok(())
            }
            Value::Object(o) => {
                for x in o.values() {
                    walk(x)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
    walk(merged)?;

    // FIX-D1: SSRF gate on the config write path. Every connection
    // baseUrl and the judge URL must pass the literal check here;
    // hostname resolution is pinned at fetch time (upstream.rs).
    // Errors name the offending field path.
    if let Some(conns) = merged
        .get("duskrouter")
        .and_then(|v| v.get("connections"))
        .and_then(|v| v.as_object())
    {
        for (id, conn) in conns {
            if let Some(base) = conn.get("baseUrl").and_then(|v| v.as_str()) {
                if !base.trim().is_empty() {
                    crate::ssrf::validate_connection_url(base).map_err(|e| {
                        format!("duskrouter.connections.{id}.baseUrl: {e}")
                    })?;
                }
            }
        }
    }
    // Audio chains: `duskrouter.audio.{transcription,speech}` each
    // absent/null or an array of "<connection>/<model>" refs (parsed
    // by the same AudioRef rule the audio handlers use); the repair
    // chain additionally accepts bare grouped keys. A present
    // but wrong-shaped block must never load (same posture as trial).
    if let Some(audio) = merged.get("duskrouter").and_then(|v| v.get("audio")) {
        if !audio.is_null() {
            if !audio.is_object() {
                return Err(format!("duskrouter.audio: must be object, got {audio}"));
            }
            for key in ["transcription", "speech", "repair"] {
                if let Some(chain) = audio.get(key) {
                    if chain.is_null() {
                        continue;
                    }
                    let Some(arr) = chain.as_array() else {
                        return Err(format!(
                            "duskrouter.audio.{key}: must be array of strings, got {chain}"
                        ));
                    };
                    for (i, item) in arr.iter().enumerate() {
                        match item.as_str() {
                            Some(s)
                                if crate::audio::AudioRef::parse(s).is_some()
                                    || (key == "repair" && crate::repair::is_bare_group_key(s)) => {}
                            _ => {
                                return Err(format!(
                                    "duskrouter.audio.{key}[{i}]: must be \"<connection>/<model>\" ref, got {item}"
                                ))
                            }
                        }
                    }
                }
            }
            // Per-ref default speech voice ids:
            // `duskrouter.audio.speechVoices` maps a canonical
            // "<connection>/<model>" ref to an ElevenLabs voice id.
            if let Some(voices) = audio.get("speechVoices") {
                if !voices.is_null() {
                    let Some(map) = voices.as_object() else {
                        return Err(format!(
                            "duskrouter.audio.speechVoices: must be object, got {voices}"
                        ));
                    };
                    for (k, v) in map {
                        if !crate::audio::AudioRef::parse(k)
                            .is_some_and(|r| r.display() == k.as_str())
                        {
                            return Err(format!(
                                "duskrouter.audio.speechVoices: key {k:?} must be a canonical \"<connection>/<model>\" ref"
                            ));
                        }
                        if !v.as_str().is_some_and(crate::audio::voice_ok) {
                            return Err(format!(
                                "duskrouter.audio.speechVoices[{k:?}]: must be a voice id of letters, digits, '-' or '_' (up to {} chars), got {v}",
                                crate::audio::MAX_VOICE_ID_LEN
                            ));
                        }
                    }
                }
            }
            // Optional custom callable names: absent/null is fine;
            // present (even empty) must be valid, so the GUI clears
            // by removing the key. Repair name first so a
            // transcriptionName/repairName collision is reported
            // against repairName.
            if let Some(raw) = audio.get("repairName") {
                if !raw.is_null()
                    && !raw
                        .as_str()
                        .is_some_and(|s| valid_repair_callable_name(merged, s))
                {
                    return Err(format!(
                        "duskrouter.audio.repairName: must be a non-empty callable name with no '/' or whitespace, not reserved and not a named router key, got {raw}"
                    ));
                }
            }
            if let Some(raw) = audio.get("transcriptionName") {
                if !raw.is_null()
                    && !raw.as_str().is_some_and(|s| {
                        valid_audio_callable_name(merged, s)
                            && !audio
                                .get("repairName")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .is_some_and(|existing| {
                                    !existing.is_empty()
                                        && existing.eq_ignore_ascii_case(s.trim())
                                })
                    })
                {
                    return Err(format!(
                        "duskrouter.audio.transcriptionName: must be a non-empty callable name with no '/' or whitespace, not reserved and not a named router key, got {raw}"
                    ));
                }
            }
        }
    }
    if let Some(jev) = merged
        .get("duskrouter")
        .and_then(|v| v.get("jevUrl"))
        .and_then(|v| v.as_str())
    {
        if !jev.trim().is_empty() {
            // Judge-grade gate, not connection-grade: a public jevUrl
            // without allowRemoteJev must never persist to config.json
            // (the OpenRouter provider keeps its public-host waiver).
            let judge_ok = if cfg.duskrouter.jev_provider_kind() == crate::jev::JevProvider::OpenRouter {
                crate::ssrf::validate_connection_url(jev)
            } else {
                crate::ssrf::validate_jev_url(jev, cfg.duskrouter.allow_remote_jev)
            };
            judge_ok.map_err(|e| format!("duskrouter.jevUrl: {e}"))?;
        }
    }
    // Local-judge endpoint (used for the local listing and the
    // local-judge fallback even when jevProvider is openrouter).
    if let Some(raw) = merged
        .get("duskrouter")
        .and_then(|v| v.get("localJudgeUrl"))
        .filter(|v| !v.is_null())
    {
        let Some(val) = raw.as_str() else {
            return Err(format!(
                "duskrouter.localJudgeUrl: must be a string, got {raw}"
            ));
        };
        if !val.trim().is_empty() {
            crate::ssrf::validate_jev_url(val, cfg.duskrouter.allow_remote_jev)
                .map_err(|e| format!("duskrouter.localJudgeUrl: {e}"))?;
        }
    }

    // Cloudflare Access keys: when present each must be a non-empty
    // string; team domain must be a bare hostname or https URL.
    // Absent = LAN mode (skip). Non-string/empty rejected.
    if let Some(v) = merged.get("duskrouter").and_then(|d| d.get("accessTeamDomain")) {
        if v.is_null() {
            // null = absent (LAN mode), skip
        } else if let Some(s) = v.as_str() {
            if !crate::api::valid_access_team_domain(s) {
                return Err(format!(
                    "duskrouter.accessTeamDomain: must be a non-empty bare hostname or https URL, got {:?}",
                    s
                ));
            }
        } else {
            return Err(format!(
                "duskrouter.accessTeamDomain: must be a non-empty string, got {v}"
            ));
        }
    }
    if let Some(v) = merged.get("duskrouter").and_then(|d| d.get("accessAud")) {
        if v.is_null() {
            // null = absent (LAN mode), skip
        } else if let Some(s) = v.as_str() {
            if s.trim().is_empty() {
                return Err(
                    "duskrouter.accessAud: must be a non-empty string".to_string()
                );
            }
        } else {
            return Err(format!(
                "duskrouter.accessAud: must be a non-empty string, got {v}"
            ));
        }
    }

    // Selector roles shape (only when routes present; core requires
    // version==1 which parse_merged_config pins).
    if merged.get("routes").is_some() {
        validate_selector_config(&merged.to_string())
            .map_err(|e| format!("selector shape invalid: {e}"))?;
    }

    // Judge provider: only "shim" | "openrouter" | "custom" (B43 dropdown
    // values). Unknown strings fail closed here; never default to shim.
    if let Some(raw) = merged
        .get("duskrouter")
        .and_then(|v| v.get("jevProvider"))
        .filter(|v| !v.is_string())
    {
        return Err(format!(
            "duskrouter.jevProvider: must be one \"shim\", \"openrouter\", \"custom\", got {raw}"
        ));
    }
    if crate::jev::JevProvider::parse_strict(&cfg.duskrouter.jev_provider).is_none() {
        return Err(format!(
            "duskrouter.jevProvider: must be one \"shim\", \"openrouter\", \"custom\", got {:?}",
            cfg.duskrouter.jev_provider
        ));
    }
    // Judge label: display-only string, ≤100 chars when present.
    if let Some(raw) = merged
        .get("duskrouter")
        .and_then(|v| v.get("jevName"))
        .filter(|v| !v.is_string())
    {
        return Err(format!(
            "duskrouter.jevName: must be a string label (<=100 chars), got {raw}"
        ));
    }
    if cfg.duskrouter.jev_name.chars().count() > 100 {
        return Err(
            "duskrouter.jevName: must be a string label (<=100 chars)".to_string()
        );
    }

    let dto = cfg.duskrouter.jev_timeout_ms;
    if !(100..=5000).contains(&dto) {
        return Err(format!(
            "duskrouter.jevTimeoutMs: must be in 100..5000, got {dto}"
        ));
    }
    let mf = cfg.duskrouter.jev_max_in_flight;
    if !(1..=16).contains(&mf) {
        return Err(format!(
            "duskrouter.jevMaxInFlight: must be in 1..16, got {mf}"
        ));
    }
    // 36: JEV fallback tier must be one of the four display labels.
    if let Some(raw) = merged
        .get("duskrouter")
        .and_then(|v| v.get("jevFallbackTier"))
        .filter(|v| !v.is_string())
    {
        return Err(format!(
            "duskrouter.jevFallbackTier: must be one of \"Simple\", \"Medium\", \"Complex\", \"Maximum\", got {raw}"
        ));
    }
    if !matches!(
        cfg.duskrouter.jev_fallback_tier.as_str(),
        "Simple" | "Medium" | "Complex" | "Maximum"
    ) {
        return Err(format!(
            "duskrouter.jevFallbackTier: must be one of \"Simple\", \"Medium\", \"Complex\", \"Maximum\", got {:?}",
            cfg.duskrouter.jev_fallback_tier
        ));
    }
    // `duskrouter.jevFallbacks`: strict shape (parser is the single
    // predicate; parse above keeps bad raw empty, so re-validate here).
    parse_jev_fallbacks(
        merged
            .get("duskrouter")
            .and_then(|d| d.get("jevFallbacks")),
    )?;
    // Named decision/transcription/speech routers (kind-carrying
    // `duskrouter.routers` entries; kind-less legacy overrides pass).
    validate_named_routers(merged)?;
    // Transcription-repair profile + chain (strict when present).
    validate_repair_profile(merged)?;
    // SSRF gate for named-router judge URLs (same judge-grade rule
    // as `duskrouter.jevUrl` above): only materialized once the
    // router is designated, but never persist an unsafe judge URL.
    if let Some(routers) = merged
        .get("duskrouter")
        .and_then(|d| d.get("routers"))
        .and_then(|v| v.as_object())
    {
        for (key, entry) in routers {
            let Some(url) = entry
                .get("judge")
                .and_then(|j| j.get("url"))
                .and_then(Value::as_str)
                .filter(|u| !u.trim().is_empty())
            else {
                continue;
            };
            let provider = entry
                .get("judge")
                .and_then(|j| j.get("provider"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let judge_ok =
                if crate::jev::JevProvider::parse_strict(provider) == Some(crate::jev::JevProvider::OpenRouter) {
                    crate::ssrf::validate_connection_url(url)
                } else {
                    crate::ssrf::validate_jev_url(url, cfg.duskrouter.allow_remote_jev)
                };
            judge_ok.map_err(|e| format!("duskrouter.routers.{key}.judge.url: {e}"))?;
        }
    };
    // B3 keys (tolerant defaults in parse; strict only on clear abuse):
    // retentionRows 1000..=1000000; priceOverrides object; per-connection
    // plan string|null, monthlyPrice/monthlyCap number|null.
    let rr = cfg.duskrouter.retention_rows;
    if !(1000..=1_000_000).contains(&rr) {
        return Err(format!(
            "duskrouter.retentionRows: must be in 1000..1000000, got {rr}"
        ));
    }
    if let Some(raw) = merged
        .get("duskrouter")
        .and_then(|v| v.get("loadBalanceProfile"))
        .filter(|v| !v.is_string())
    {
        return Err(format!(
            "duskrouter.loadBalanceProfile: must be one of \"balanced\", \"failover\", got {raw}"
        ));
    }
    // Parse normalizes legacy values to `failover` and unknown strings to
    // `balanced`, so judge the raw saved string here.
    let raw_profile = merged
        .get("duskrouter")
        .and_then(|v| v.get("loadBalanceProfile"))
        .and_then(Value::as_str);
    if let Some(raw) = raw_profile {
        if !matches!(raw, "balanced" | "failover" | "usage-first" | "capacity-first") {
            return Err(format!(
                "duskrouter.loadBalanceProfile: must be one of \"balanced\", \"failover\", got {:?}",
                raw
            ));
        }
    }
    // Efficiency knobs (5.6): ranges keep stats sane, never GUI-edited.
    {
        let d = &cfg.duskrouter;
        let bad = |k: &str, v: f64, lo: f64, hi: f64| -> Option<String> {
            if !v.is_finite() || v < lo || v > hi {
                Some(format!("duskrouter.efficiency.{k}: must be in {lo}..{hi}, got {v}"))
            } else { None }
        };
        for (k, v, lo, hi) in [
            ("marginPoints", d.efficiency_margin_points, 1.0, 30.0),
            ("minCleanRate", d.efficiency_min_clean_rate, 0.0, 1.0),
            ("pricedShareFloor", d.efficiency_priced_share_floor, 0.0, 1.0),
            ("unknownShareBlock", d.efficiency_unknown_share_block, 0.0, 1.0),
            ("provisionalMin", d.efficiency_provisional_min, 1.0, 200.0),
            ("suggestMin", d.efficiency_suggest_min, 1.0, 1000.0),
        ] {
            if let Some(e) = bad(k, v, lo, hi) { return Err(e); }
        }
        if d.efficiency_suggest_min < d.efficiency_provisional_min {
            return Err("duskrouter.efficiency.suggestMin: must be >= provisionalMin".to_string());
        }
        if !matches!(d.efficiency_primary_ledger.as_str(), "list" | "quota" | "actual") {
            return Err(format!(
                "duskrouter.efficiency.primaryLedger: must be one of \"list\", \"quota\", \"actual\", got {:?}",
                d.efficiency_primary_ledger
            ));
        }
        if let Some(raw) = merged.get("duskrouter").and_then(|v| v.get("efficiency")) {
            if !raw.is_object() {
                let _ = raw;
                return Err("duskrouter.efficiency: must be an object".to_string());
            }
        }
    }
    // Quality knobs: samplingRate 0..=1 (finite); enabled/localOnly bool when present.
{
let d = &cfg.duskrouter;
if !d.quality_sampling_rate.is_finite() || !(0.0..=1.0).contains(&d.quality_sampling_rate) {
return Err(format!(
"duskrouter.quality.samplingRate: must be in 0..=1, got {}",
d.quality_sampling_rate
));
}
if let Some(q) = merged.get("duskrouter").and_then(|v| v.get("quality")) {
if !q.is_object() {
return Err("duskrouter.quality: must be an object {enabled?, samplingRate?, localOnly?}".to_string());
}
for k in ["enabled", "localOnly"] {
if let Some(v) = q.get(k) {
if !v.is_boolean() {
return Err(format!("duskrouter.quality.{k}: must be boolean"));
}
}
}
}
}
if let Some(po) = merged.get("duskrouter").and_then(|v| v.get("priceOverrides")) {
        if !po.is_object() {
            return Err("duskrouter.priceOverrides: must be an object map \"conn/model\" -> {inputPerM?,outputPerM?,cachedInputPerM?,cacheWritePerM?}".to_string());
        }
    }
    if let Some(conns) = merged.get("duskrouter").and_then(|v| v.get("connections")).and_then(|v| v.as_object()) {
        for (id, conn) in conns {
            let obj = conn.as_object().ok_or_else(|| format!("duskrouter.connections.{id}: must be an object"))?;
            if let Some(en) = obj.get("enabled") {
                if !en.is_boolean() {
                    return Err(format!("duskrouter.connections.{id}.enabled: must be boolean"));
                }
            }
            if let Some(aif) = obj.get("autoIncludeFree") {
                if !aif.is_boolean() {
                    return Err(format!("duskrouter.connections.{id}.autoIncludeFree: must be boolean"));
                }
            }
            if let Some(f) = obj.get("funded") {
                if !f.is_boolean() {
                    return Err(format!("duskrouter.connections.{id}.funded: must be boolean"));
                }
            }
            if let Some(p) = obj.get("plan") {
                if !p.is_null() && !p.is_string() {
                    return Err(format!("duskrouter.connections.{id}.plan: must be string|null"));
                }
            }
            for k in ["monthlyPrice", "monthlyCap"] {
                if let Some(n) = obj.get(k) {
                    if !n.is_null() && !n.is_number() {
                        return Err(format!("duskrouter.connections.{id}.{k}: must be number|null"));
                    }
                }
            }
            for k in ["creditCap", "creditUnitUsd"] {
                if let Some(n) = obj.get(k) {
                    if !n.is_null()
                        && !n.as_f64().is_some_and(|v| v.is_finite() && v >= 0.0)
                    {
                        return Err(format!("duskrouter.connections.{id}.{k}: must be non-negative finite number|null"));
                    }
                }
            }
            // Slice A: declared served models. Array of non-empty
            // strings, or comma/newline string (trim, drop empties;
            // at least one name when the string is non-blank). The
            // legacy object form (per-model capability map) stays
            // legal and untouched; any other shape is rejected.
            if let Some(m) = obj.get("models") {
                match m {
                    Value::Array(list) => {
                        for item in list {
                            let Some(s) = item.as_str() else {
                                return Err(format!(
                                    "duskrouter.connections.{id}.models: entries must be strings"
                                ));
                            };
                            if s.trim().is_empty() {
                                return Err(format!(
                                    "duskrouter.connections.{id}.models: entries must be non-empty"
                                ));
                            }
                        }
                    }
                    Value::String(s) => {
                        if !s.trim().is_empty()
                            && !s.split([',', '\n', '\r']).any(|p| !p.trim().is_empty())
                        {
                            return Err(format!(
                                "duskrouter.connections.{id}.models: must name at least one model"
                            ));
                        }
                    }
                    Value::Object(_) => {}
                    _ => {
                        return Err(format!(
                            "duskrouter.connections.{id}.models: must be array of strings or comma/newline string"
                        ));
                    }
                }
            }
        }
    }

    let auto = merged.get("auto").cloned().unwrap_or_else(|| json!({}));
    let parsed =
        parse_config_value(&auto).map_err(|e| format!("auto block invalid: {e}"))?;

    let known: std::collections::HashSet<String> =
        cfg.duskrouter.connections.keys().cloned().collect();

    fn check_router(
        label: &str,
        tiers: &[Vec<ModelRef>],
        groups: &[Vec<Vec<ModelRef>>],
        enforce: bool,
        enforce_nonempty: bool,
        known: &std::collections::HashSet<String>,
    ) -> Result<(), String> {
        for (ti, ladder) in tiers.iter().enumerate() {
            let tier = TIER_NAMES[ti];
            if ladder.len() > 7 {
                return Err(format!(
                    "{label}.tiers.{tier}: ladder has {} refs, max 7 (index 7)",
                    ladder.len()
                ));
            }
            if enforce_nonempty && enforce && ladder.is_empty() {
                return Err(format!(
                    "{label}.tiers.{tier}: tier must be non-empty in enforce mode"
                ));
            }
            for (i, r) in ladder.iter().enumerate() {
                // Bare grouped ref: empty provider, model = group key.
                if r.model.is_empty() || (r.provider.is_empty() && r.model.contains('/')) {
                    return Err(format!(
                        "{label}.tiers.{tier}[{i}]: invalid model ref (missing provider/model)"
                    ));
                }
                if r.provider.is_empty() {
                    continue;
                }
                // Built-in seed connection ids (26/33) stay valid on partial
                // configs (ineligible candidates until configured); arbitrary
                // unknown providers still fail closed.
                let builtin_conn = matches!(
                    r.provider.as_str(),
                    "local" | "claude-bridge" | "claude-headless" | "opencode-go" | "opencode"
                );
                if !known.is_empty() && !known.contains(&r.provider) && !builtin_conn {
                    return Err(format!(
                        "{label}.tiers.{tier}[{i}]: unknown connection {:?} (not in duskrouter.connections)",
                        r.provider
                    ));
                }
            }
            for (gi, g) in groups[ti].iter().enumerate() {
                if g.len() < 2 {
                    return Err(format!(
                        "{label}.shareGroups.{tier}[{gi}]: group has {} refs, min 2",
                        g.len()
                    ));
                }
                for m in g {
                    if !ladder.contains(m) {
                        return Err(format!(
                            "{label}.shareGroups.{tier}[{gi}]: group ref {}/{} not in tier ladder",
                            m.provider, m.model
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    // 5.9 item 1: the trial candidate's provider must be a configured
    // connection (the tier-check rule, no builtin exemption — a builtin
    // id with no connection configured can never serve a trial).
    fn check_trial_candidate(
        label: &str,
        candidate: &Option<ModelRef>,
        known: &std::collections::HashSet<String>,
    ) -> Result<(), String> {
        if let Some(c) = candidate {
            // Bare grouped ref (empty provider): like the tier ladder
            // above, skip the connection check — the empty string is
            // never a configured connection.
            if !c.provider.is_empty() && !known.contains(&c.provider) {
                return Err(format!(
                    "{label}.trial.candidate: unknown connection {:?} (not in duskrouter.connections)",
                    c.provider
                ));
            }
        }
        Ok(())
    }
    // Per-router JEV length gate on the parsed blocks too (10..2000,
    // jevPrompt rule): build_runtime's raw-shape gate catches write
    // docs, but a RuntimeConfig built by other paths must fail here.
    fn check_jev_len(label: &str, j: &autorouter_core_impl::config::RouterJevCfg) -> Result<(), String> {
        if let Some(s) = &j.instructions {
            let n = s.chars().count();
            if !(10..=2000).contains(&n) {
                return Err(format!("{label}.jev.instructions: must be 10..2000 characters (got {n})"));
            }
        }
        for (i, tier) in TIER_NAMES.iter().enumerate() {
            if let Some(s) = &j.criteria[i] {
                let n = s.chars().count();
                if !(10..=2000).contains(&n) {
                    return Err(format!("{label}.jev.criteria.{tier}: must be 10..2000 characters (got {n})"));
                }
            }
        }
        if let Some(s) = &j.fallback_tier
            && crate::pipeline::canonical_tier_name(Some(s)).is_none()
        {
            return Err(format!("{label}.jev.fallbackTier: unknown tier {s:?}"));
        }
        Ok(())
    }
    if let Some(j) = &parsed.default_router.jev {
        check_jev_len("auto", j)?;
    }
    for (key, r) in &parsed.routers {
        if let Some(j) = &r.jev {
            check_jev_len(&format!("auto.routers.{key}"), j)?;
        }
    }

    check_trial_candidate("auto", &parsed.default_router.trial_candidate, &known)?;

    let enforce = parsed.default_router.mode == Mode::Enforce;
    check_router("auto", &parsed.default_router.tiers, &parsed.default_router.share_groups, enforce, enforce_tier_nonempty, &known)?;
    for (key, r) in &parsed.routers {
        if autorouter_core_impl::config::slugify_router_id(key) != *key {
            return Err(format!(
                "auto.routers.{key:?}: router key is not slug-safe (must match slugify_router_id)"
            ));
        }
        check_trial_candidate(&format!("auto.routers.{key}"), &r.trial_candidate, &known)?;
        let named_enforce = r.mode == Mode::Enforce;
        check_router(
            &format!("auto.routers.{key}"),
            &r.tiers,
            &r.share_groups,
            named_enforce,
            enforce_tier_nonempty,
            &known,
        )?;
    }

    // Regex fields must compile (9.2 step 4).
    for field in [
        "titlePatterns",
        "auxiliaryPatterns",
        "compactionPatterns",
        "contextOverflowPatterns",
        "toolFailurePatterns",
    ] {
        if let Some(arr) = merged
            .get("duskrouter")
            .and_then(|v| v.get(field))
            .and_then(|v| v.as_array())
        {
            for (i, p) in arr.iter().enumerate() {
                if let Some(pat) = p.as_str() {
                    regex::Regex::new(pat).map_err(|e| {
                        format!("duskrouter.{field}[{i}]: bad regex: {e}")
                    })?;
                }
            }
        }
    }

    Ok(())
}

/// Effective `shareGoAccounts` (20): configured value when set, else
/// defaulted true when ≥2 Go connections serve the same model; forced
/// false when <2 Go connections exist. Go connections are those whose
/// `duskrouter.connections[id].type` is `opencode-go` (legacy id
/// prefix only when type absent; see
/// `connections::connection_entry_is_go`).
pub fn effective_share_go_accounts(cfg: &RuntimeConfig) -> bool {
    let go_ids: Vec<&String> = cfg
        .duskrouter
        .connections
        .iter()
        .filter(|(id, v)| crate::connections::connection_entry_is_go(id, v))
        .map(|(id, _)| id)
        .collect();
    if go_ids.len() < 2 {
        return false;
    }
    // ≥2 Go connections: default true only when they serve a common
    // model (provider differs, model id overlaps).
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut shared = false;
    if let Some(tiers) = cfg
        .merged
        .get("auto")
        .and_then(|v| v.get("tiers"))
        .and_then(|v| v.as_object())
    {
        'outer: for ladder in tiers.values() {
            let Some(items) = ladder.as_array() else { continue };
            for item in items {
                let (p, m) = match item {
                    Value::Object(o) => (
                        o.get("provider").and_then(|x| x.as_str()).unwrap_or(""),
                        o.get("model").and_then(|x| x.as_str()).unwrap_or(""),
                    ),
                    Value::String(s) => match s.split_once('/') {
                        Some((p, rest)) => (p, rest.split('#').next().unwrap_or("")),
                        None => continue,
                    },
                    _ => continue,
                };
                if go_ids.iter().any(|g| *g == p) && !m.is_empty() {
                    if !seen.insert(m.to_string()) {
                        shared = true;
                        break 'outer;
                    }
                }
            }
        }
    }
    cfg.duskrouter.share_go_accounts_configured.unwrap_or(shared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({
            "version": 1,
            "cooldownMs": 240000,
            "customThing": {"keep": "me"},
            "duskrouter": {
                "connections": {
                    "opencode-go": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go", "plan": "go", "monthlyPrice": 10.0, "monthlyCap": 100.0},
                    "custom-gw": {"type": "custom", "baseUrl": "http://127.0.0.1:9000/v1"}
                },
                "jevTimeoutMs": 2000,
                "priceOverrides": {"opencode-go/claude-haiku-5-5": {"inputPerM": 1.25}}
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["opencode-go/deepseek-v4.1-flash"],
                    "MEDIUM": ["opencode-go/kimi-k2.5"],
                    "COMPLEX": ["opencode-go/kimi-k2.5"],
                    "REASONING": ["opencode-go/deepseek-reasoner"]
                }
            }
        })
    }

    #[test]
    fn credit_cap_and_credit_unit_usd_validate_numeric_nonnegative() {
        let mut doc = sample();
        doc["duskrouter"]["connections"]["el"] = json!({"type": "elevenlabs", "creditCap": 10.0, "creditUnitUsd": 0.001});
        assert!(validate_duskrouter(&build_runtime(&doc.to_string()).unwrap()).is_ok());
        for bad in [json!("abc"), json!(-1.0), json!(-0.01)] {
            for k in ["creditCap", "creditUnitUsd"] {
                let mut d = doc.clone();
                d["duskrouter"]["connections"]["el"][k] = bad.clone();
                let err = validate_duskrouter(&build_runtime(&d.to_string()).unwrap()).unwrap_err();
                assert!(err.contains(&format!("duskrouter.connections.el.{k}")), "{err}");
            }
        }
        for k in ["creditCap", "creditUnitUsd"] {
            let mut d = doc.clone();
            d["duskrouter"]["connections"]["el"][k] = Value::Null;
            assert!(validate_duskrouter(&build_runtime(&d.to_string()).unwrap()).is_ok());
            d["duskrouter"]["connections"]["el"].as_object_mut().unwrap().remove(k);
            assert!(validate_duskrouter(&build_runtime(&d.to_string()).unwrap()).is_ok());
        }
    }

    #[test]
    fn effective_share_go_accounts_counts_type_go_bare_opencode_id() {
        // Second Go account: id `opencode`, type `opencode-go`, no plan.
        // >=2 type-Go connections serving a common model defaults on;
        // an explicit non-Go type on a legacy prefix id does not count.
        let text = json!({
            "version": 1,
            "duskrouter": {"connections": {
                "opencode-go": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"},
                "opencode": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"}
            }},
            "auto": {"mode": "shadow", "tiers": {
                "SIMPLE": ["opencode-go/shared-m", "opencode/shared-m"],
                "MEDIUM": ["opencode-go/shared-m"],
                "COMPLEX": ["opencode-go/shared-m"],
                "REASONING": ["opencode-go/shared-m"]
            }}
        })
        .to_string();
        let cfg = build_runtime(&text).unwrap();
        assert!(
            effective_share_go_accounts(&cfg),
            "bare type-Go id + canonical serve the same model"
        );

        let legacy_text = json!({
            "version": 1,
            "duskrouter": {"connections": {
                "opencode-go": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"},
                "opencode-go-fake": {"type": "openai-compat", "baseUrl": "https://example.invalid"}
            }},
            "auto": {"mode": "shadow", "tiers": {
                "SIMPLE": ["opencode-go/shared-m", "opencode-go-fake/shared-m"],
                "MEDIUM": ["opencode-go/shared-m"],
                "COMPLEX": ["opencode-go/shared-m"],
                "REASONING": ["opencode-go/shared-m"]
            }}
        })
        .to_string();
        let cfg = build_runtime(&legacy_text).unwrap();
        assert!(
            !effective_share_go_accounts(&cfg),
            "explicit non-Go type beats legacy prefix id"
        );
    }

    /// Seed fixture with pay-as-you-go explicitly included, so the
    /// pre-grouping expectations (custom-gw groups) hold under the
    /// new default (subscription-only). Default behaviour is covered
    /// by grouping tests + the new seed test below.
    fn seed_doc_grouped() -> Value {
        let mut doc = sample();
        doc["duskrouter"]["grouping"] = json!({"includePayAsYouGo": true});
        // DW2: the legacy flag alone no longer makes payg groupable;
        // seeding follows the Auto-group tick, so tick the payg
        // providers these fixtures exercise.
        doc["duskrouter"]["dynamicWeighting"] =
            json!({"autoGroupProviders": ["custom-gw", "openrouter", "opencode", "closed", "opencode-go"]});
        doc
    }

    fn seed_models() -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([
            (
                "opencode-go".to_string(),
                vec![
                    "deepseek-v4.1-flash".to_string(),
                    "only-here".to_string(),
                    "shared-not-laddered".to_string(),
                ],
            ),
            (
                "custom-gw".to_string(),
                vec![
                    "deepseek-v4.1-flash".to_string(),
                    "shared-not-laddered".to_string(),
                ],
            ),
        ])
    }

    #[test]
    fn seed_share_groups_autogroups_laddered_shared_models_and_skips_rest() {
        // sample() ladders opencode-go/deepseek-v4.1-flash in SIMPLE (and
        // opencode-go/kimi-k2.5 in MEDIUM/COMPLEX); custom-gw/deepseek is
        // added to SIMPLE here so the shared model is laddered on both
        // connections and may group. The shared-not-laddered model is
        // laddered nowhere and must not group (its refs are not ladder
        // refs, so core/config_store would reject/drop such a group).
        let mut doc = seed_doc_grouped();
        doc["auto"]["tiers"]["SIMPLE"] = json!(["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]);
        let once = doc.clone();
        seed_auto_tiers_from_connections(&mut doc, &seed_models());
        assert_eq!(
            doc["auto"]["shareGroups"]["SIMPLE"],
            json!([["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]]),
            "shared model laddered on both conns groups; unique/not-laddered models do not"
        );
        // Seeding never rewrites tiers once refs exist.
        assert_eq!(doc["auto"]["tiers"], once["auto"]["tiers"]);
        // Second pass is a byte-identical no-op.
        let first = doc.to_string();
        seed_auto_tiers_from_connections(&mut doc, &seed_models());
        assert_eq!(doc.to_string(), first, "second seed must be byte-identical");
    }

    #[test]
    fn seed_share_groups_preserves_user_group_and_merges_new() {
        // Pre-existing user group (variant-carrying members) must survive
        // verbatim; a newly laddered shared model merges in beside it.
        let mut doc = seed_doc_grouped();
        doc["auto"]["tiers"]["SIMPLE"] = json!(["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]);
        doc["auto"]["shareGroups"] = json!({"SIMPLE": [["opencode-go/deepseek-v4.1-flash#max", "custom-gw/deepseek-v4.1-flash#max"]]});
        seed_share_groups_from_connections(&mut doc, &seed_models());
        let groups = doc["auto"]["shareGroups"]["SIMPLE"].as_array().unwrap();
        assert_eq!(groups.len(), 2, "user group kept + seeded group merged: {doc}");
        assert_eq!(
            groups[0],
            json!(["opencode-go/deepseek-v4.1-flash#max", "custom-gw/deepseek-v4.1-flash#max"]),
            "user-authored group preserved verbatim"
        );
        assert_eq!(
            groups[1],
            json!(["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]),
            "bare seeded group appended"
        );
    }

    #[test]
    fn seed_share_groups_normalized_ids_merge_variants_but_keep_distinct() {
        // Normalized grouping key: lowercase, vendor prefix stripped,
        // trailing date (-YYYYMMDD) and trailing "-free" removed.
        // anthropic/claude-sonnet-5-6 == claude-sonnet-5-6 == dated ==
        // "-free" variant, but grok-4 and grok-4.1 stay distinct groups.
        let mut doc = seed_doc_grouped();
        doc["auto"]["tiers"]["SIMPLE"] = json!([
            "closed/claude-sonnet-5-6",
            "openrouter/anthropic/claude-sonnet-5-6",
            "opencode-go/claude-sonnet-5-6-20260211",
            "opencode/muse-ember-1.1-free",
            "opencode-go/muse-ember-1.1",
            "opencode-go/Grok-4",
            "custom-gw/grok-4.1",
        ]);
        let by_conn = BTreeMap::from([
            (
                "closed".to_string(),
                vec!["claude-sonnet-5-6".to_string()],
            ),
            (
                "openrouter".to_string(),
                vec!["anthropic/claude-sonnet-5-6".to_string()],
            ),
            (
                "opencode-go".to_string(),
                vec![
                    "claude-sonnet-5-6-20260211".to_string(),
                    "muse-ember-1.1".to_string(),
                    "Grok-4".to_string(),
                ],
            ),
            (
                "opencode".to_string(),
                vec!["muse-ember-1.1-free".to_string()],
            ),
            ("custom-gw".to_string(), vec!["grok-4.1".to_string()]),
        ]);
        seed_auto_tiers_from_connections(&mut doc, &by_conn);
        let groups = doc["auto"]["shareGroups"]["SIMPLE"].as_array().unwrap();
        assert_eq!(
            groups.len(),
            2,
            "sonnet + muse normalized groups only; grok-4/4.1 stay apart: {doc}"
        );
        let sonnet = groups
            .iter()
            .find(|g| g.to_string().contains("sonnet"))
            .expect("sonnet group");
        assert_eq!(
            sonnet.as_array().unwrap().len(),
            3,
            "vendor-prefixed + dated sonnet siblings merge: {sonnet}"
        );
        let muse = groups
            .iter()
            .find(|g| g.to_string().contains("muse"))
            .expect("muse group");
        assert_eq!(
            muse.as_array().unwrap().len(),
            2,
            "-free variant merges with the paid sibling: {muse}"
        );
        // Idempotent: a second pass changes nothing.
        let first = doc.to_string();
        seed_auto_tiers_from_connections(&mut doc, &by_conn);
        assert_eq!(doc.to_string(), first, "second seed must be byte-identical");
    }

    #[test]
    fn normalized_model_key_suffix_order_insensitive() {
        // Review IMP-7: at most one suffix folds; distinct -free variants
        // stay split; grok-4 != grok-4.1 preserved.
        assert_eq!(normalized_model_key("model-free-20260211"), "model-free", "only the date suffix folds first; -free stays distinct");
        assert_eq!(normalized_model_key("x/model-20260211-free"), "model-20260211", "only -free folds; dated variant stays distinct");
        assert_eq!(normalized_model_key("model-free"), "model");
        assert_eq!(normalized_model_key("model-20260211"), "model");
        // I2: trailing -MMDD (4 digits) folds like the 8-digit date;
        // -eco is a distinct published tier and stays, so the dated
        // eco variant folds to -eco only, never to flash.
        assert_eq!(normalized_model_key("deepseek-v4.1-flash-1214"), "deepseek-v4.1-flash");
        assert_eq!(normalized_model_key("deepseek-v4.1-flash-eco-1214"), "deepseek-v4.1-flash-eco");
        assert_eq!(normalized_model_key("deepseek-v4.1-flash-eco"), "deepseek-v4.1-flash-eco");
        assert_ne!(
            normalized_model_key("deepseek-v4.1-flash-eco-1214"),
            normalized_model_key("deepseek-v4.1-flash-1214")
        );
        assert_eq!(normalized_model_key("gpt-4"), "gpt-4", "short names are never mangled by the -MMDD guard");
        assert_eq!(normalized_model_key("grok-4"), "grok-4");
        assert_eq!(normalized_model_key("grok-4.1"), "grok-4.1");
        assert_ne!(normalized_model_key("grok-4"), normalized_model_key("grok-4.1"));
    }

    #[test]
    fn normalized_model_key_hy41_flash_alias_only() {
        // OpenCode Go serves hy4.1-flash as hy4-flash; explicit narrow
        // alias only, no general version folding.
        assert_eq!(normalized_model_key("hy4.1-flash"), "hy4-flash");
        assert_eq!(normalized_model_key("opendesign/hy4.1-flash"), "hy4-flash");
        assert_eq!(normalized_model_key("tencent/hy4.1-flash"), "hy4-flash");
        assert_eq!(normalized_model_key("hy4.1-flash-free"), "hy4-flash");
        assert_eq!(normalized_model_key("hy4-flash"), "hy4-flash");
        assert_eq!(normalized_model_key("hy4"), "hy4");
        assert_ne!(normalized_model_key("hy4"), normalized_model_key("hy4-flash"));
        assert_eq!(normalized_model_key("hy4.1"), "hy4.1");
        assert_eq!(normalized_model_key("tencent/hy4.1-flash:tee"), "hy4.1-flash:tee");
        assert_ne!(normalized_model_key("tencent/hy4.1-flash:tee"), normalized_model_key("hy4-flash"));
    }

    #[test]
    fn grouped_catalog_rows_hy41_flash_merges_into_hy4_flash() {
        let doc = json!({
            "duskrouter": {
                "connections": {
                    "opencode-go": {"type": "opencode-go"},
                    "opendesign": {"type": "opendesign", "plan": "od-go"},
                },
                "grouping": {},
                "dynamicWeighting": {"autoGroupProviders": ["opencode-go", "opendesign"]},
            }
        });
        let by_conn: BTreeMap<String, Vec<String>> = [
            ("opencode-go".to_string(), vec!["hy4-flash".to_string()]),
            ("opendesign".to_string(), vec!["hy4.1-flash".to_string(), "hy4".to_string()]),
        ].into_iter().collect();
        let rows = crate::grouping::grouped_catalog_rows(&doc, &by_conn);
        let keys: Vec<&str> = rows.iter().filter_map(|r| r.get("ref").and_then(Value::as_str)).collect();
        assert!(!keys.contains(&"hy4.1-flash"), "alias key must disappear: {rows:?}");
        assert_eq!(keys, vec!["hy4", "hy4-flash"]);
        let flash = rows.iter().find(|r| r["ref"] == "hy4-flash").expect("hy4-flash row");
        let members: Vec<&str> = flash["groupMembers"].as_array().expect("groupMembers")
            .iter().filter_map(Value::as_str).collect();
        assert_eq!(members, vec!["opencode-go/hy4-flash", "opendesign/hy4.1-flash"]);
        let plain = rows.iter().find(|r| r["ref"] == "hy4").expect("hy4 row");
        assert_eq!(plain["groupMembers"], json!(["opendesign/hy4"]));
    }

    #[test]
    fn seed_share_groups_no_shared_noop_and_named_router_inherits() {
        // No model served on >=2 conns: document untouched.
        let mut plain = sample();
        let before = plain.to_string();
        seed_share_groups_from_connections(
            &mut plain,
            &BTreeMap::from([("opencode-go".to_string(), vec!["a".to_string()])]),
        );
        assert_eq!(plain.to_string(), before);

        // Named router without tiers inherits default ladders for the
        // ladder check (core parse inheritance), so its groups seed too.
        let mut doc = seed_doc_grouped();
        doc["auto"]["tiers"]["SIMPLE"] = json!(["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]);
        doc["auto"]["routers"] = json!({"lead": {"mode": "shadow"}});
        seed_share_groups_from_connections(&mut doc, &seed_models());
        assert_eq!(
            doc["auto"]["routers"]["lead"]["shareGroups"]["SIMPLE"],
            json!([["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]])
        );
        assert_eq!(
            doc["auto"]["shareGroups"]["SIMPLE"],
            json!([["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]])
        );
    }

    /// R1: variant-carrying ladder refs must seed shareGroups with the
    /// exact ladder refs (bare seeded members strip `#variant` to match).
    #[test]
    fn seed_share_groups_variant_ladder_seeds_exact_refs() {
        let mut doc = seed_doc_grouped();
        doc["duskrouter"]["connections"]["opencode"] =
            json!({"type": "opencode-go", "baseUrl": "https://opencode.ai/inference"});
        doc["duskrouter"]["dynamicWeighting"]["autoGroupProviders"] =
            json!(["custom-gw", "opencode-go", "opencode"]);
        doc["auto"]["tiers"]["SIMPLE"] = json!([
            "opencode/muse-ember-1.1-free#xhigh",
            "opencode-go/muse-ember-1.1#max"
        ]);
        let by_conn = BTreeMap::from([
            (
                "opencode".to_string(),
                vec!["muse-ember-1.1-free".to_string()],
            ),
            ("opencode-go".to_string(), vec!["muse-ember-1.1".to_string()]),
        ]);
        seed_share_groups_from_connections(&mut doc, &by_conn);
        assert_eq!(
            doc["auto"]["shareGroups"]["SIMPLE"],
            json!([["opencode/muse-ember-1.1-free#xhigh", "opencode-go/muse-ember-1.1#max"]]),
            "variant ladder seeds exact ladder refs in ladder order"
        );
        // Second pass byte-identical no-op.
        let first = doc.to_string();
        seed_share_groups_from_connections(&mut doc, &by_conn);
        assert_eq!(doc.to_string(), first, "second pass must be byte-identical");
    }

    #[test]
    fn seed_share_groups_live_shaped_catalog_spelling_maps_to_free_ladder() {
        // Live shape: catalog carries bare spellings
        // (`opencode` -> `muse-ember-1.1`), but the ladder carries
        // the `-free` spelling (`opencode/muse-ember-1.1-free#xhigh`).
        // Seeded members are bare `conn/model`, so the mapper must
        // match ladder refs by (provider, normalized_model_key(model))
        // rather than exact base-string equality.
        let mut doc = seed_doc_grouped();
        doc["duskrouter"]["connections"]["opencode"] =
            json!({"type": "opencode-go", "baseUrl": "https://opencode.ai/inference"});
        doc["duskrouter"]["dynamicWeighting"]["autoGroupProviders"] =
            json!(["custom-gw", "opencode-go", "opencode"]);
        doc["auto"]["tiers"]["SIMPLE"] = json!([
            "opencode/muse-ember-1.1-free#xhigh",
            "opencode-go/muse-ember-1.1#max"
        ]);
        let by_conn = BTreeMap::from([
            ("opencode".to_string(), vec!["muse-ember-1.1".to_string()]),
            ("opencode-go".to_string(), vec!["muse-ember-1.1".to_string()]),
        ]);
        seed_share_groups_from_connections(&mut doc, &by_conn);
        assert_eq!(
            doc["auto"]["shareGroups"]["SIMPLE"],
            json!([["opencode/muse-ember-1.1-free#xhigh", "opencode-go/muse-ember-1.1#max"]]),
            "live-shaped catalog/ladder spelling mismatch must still seed"
        );
        // Second pass byte-identical no-op.
        let first = doc.to_string();
        seed_share_groups_from_connections(&mut doc, &by_conn);
        assert_eq!(doc.to_string(), first, "second pass must be byte-identical");
    }

    #[test]
    fn seed_share_groups_variant_named_router_and_subset() {
        // (b) Named router with its own variant ladder gets its own group.
        let mut doc = seed_doc_grouped();
        doc["duskrouter"]["connections"]["opencode"] =
            json!({"type": "opencode-go", "baseUrl": "https://opencode.ai/inference"});
        doc["duskrouter"]["dynamicWeighting"]["autoGroupProviders"] =
            json!(["custom-gw", "opencode-go", "opencode"]);
        doc["auto"]["routers"] = json!({"sub": {"mode": "shadow", "tiers": {
            "SIMPLE": ["opencode/muse-ember-1.1-free#xhigh", "opencode-go/muse-ember-1.1#max"]
        }}});
        let by_conn = BTreeMap::from([
            (
                "opencode".to_string(),
                vec!["muse-ember-1.1-free".to_string()],
            ),
            ("opencode-go".to_string(), vec!["muse-ember-1.1".to_string()]),
            ("custom-gw".to_string(), vec!["muse-ember-1.1".to_string()]),
        ]);
        seed_share_groups_from_connections(&mut doc, &by_conn);
        assert_eq!(
            doc["auto"]["routers"]["sub"]["shareGroups"]["SIMPLE"],
            json!([["opencode/muse-ember-1.1-free#xhigh", "opencode-go/muse-ember-1.1#max"]]),
            "named router variant ladder seeds its own group"
        );
        // (c) Ladder holding only 2 of 3 groupable providers groups those 2.
        let mut doc2 = seed_doc_grouped();
        doc2["duskrouter"]["connections"]["opencode"] =
            json!({"type": "opencode-go", "baseUrl": "https://opencode.ai/inference"});
        doc2["duskrouter"]["dynamicWeighting"]["autoGroupProviders"] =
            json!(["custom-gw", "opencode-go", "opencode"]);
        doc2["auto"]["tiers"]["SIMPLE"] = json!([
            "opencode-go/muse-ember-1.1#max",
            "custom-gw/muse-ember-1.1#high"
        ]);
        seed_share_groups_from_connections(&mut doc2, &by_conn);
        assert_eq!(
            doc2["auto"]["shareGroups"]["SIMPLE"],
            json!([["opencode-go/muse-ember-1.1#max", "custom-gw/muse-ember-1.1#high"]]),
            "subset ladder groups the 2 present refs"
        );
    }

    /// Task 3: only refs whose normalized key has groupable members
    /// collapse to the bare key; others stay verbatim; shareGroups cleared.
    #[test]
    fn migrate_tiers_only_groupable_refs() {
        let mut doc = json!({
            "duskrouter": {
                "connections": {
                    "opencode-go": {"type": "opencode-go"},
                    "opencode": {"type": "opencode-go"},
                    "opendesign": {"type": "opendesign", "plan": "od-go"},
                    "claude-bridge": {"type": "claude-bridge"}
                }
            },
            "auto": {
                "tiers": {
                    "SIMPLE": [
                        "opencode/muse-ember-1.1-free#xhigh",
                        "opencode-go/muse-ember-1.1#max",
                        "opendesign/muse-ember-1.1#high",
                        "opencode-go/claude-haiku-5-5#high",
                        "claude-bridge/claude-sonnet-5-6#xhigh",
                        "local/swift-qwen4-35b#xhigh",
                    ],
                    "MEDIUM": ["opencode-go/muse-ember-1.1#max"],
                },
                "shareGroups": {"SIMPLE": [["opencode/muse-ember-1.1-free#xhigh", "opencode-go/muse-ember-1.1#max"]]},
                "routers": {
                    "sub": {
                        "tiers": {
                            "SIMPLE": [
                                "opencode/muse-ember-1.1-free#xhigh",
                                "opencode-go/muse-ember-1.1#max",
                                "opencode-go/claude-haiku-5-5#high",
                            ],
                            "MEDIUM": ["claude-bridge/claude-sonnet-5-6#xhigh"],
                        },
                        "shareGroups": {"SIMPLE": [["opencode/muse-ember-1.1-free#xhigh", "opencode-go/muse-ember-1.1#max"]]},
                    }
                },
            }
        });
        let by_conn = BTreeMap::from([
            ("opencode-go".to_string(), vec!["muse-ember-1.1".to_string(), "claude-haiku-5-5".to_string()]),
            ("opencode".to_string(), vec!["muse-ember-1.1-free".to_string(), "claude-haiku-5-5".to_string()]),
            ("opendesign".to_string(), vec!["muse-ember-1.1".to_string()]),
            ("claude-bridge".to_string(), vec!["claude-sonnet-5-6".to_string()]),
        ]);
        let (out, changed) = migrate_router_tiers_to_grouped_keys(&doc, &by_conn);
        assert!(changed, "first pass must report a change");
        // #21: bare grouped mapping preserves #effort, so different
        // effort variants never collapse into one bare key.
        assert_eq!(
            out["auto"]["tiers"]["SIMPLE"].as_array().unwrap().len(),
            6,
            "6 refs keep distinct #effort variants: {:?}",
            out["auto"]["tiers"]["SIMPLE"]
        );
        assert_eq!(out["auto"]["tiers"]["SIMPLE"][0], json!("muse-ember-1.1#xhigh"), "groupable ref maps to bare key with effort");
        assert_eq!(out["auto"]["tiers"]["SIMPLE"][1], json!("muse-ember-1.1#max"), "distinct effort kept");
        assert_eq!(out["auto"]["tiers"]["SIMPLE"][2], json!("muse-ember-1.1#high"), "distinct effort kept");
        assert_eq!(out["auto"]["tiers"]["SIMPLE"][3], json!("claude-haiku-5-5#high"), "groupable ref maps to bare key with effort");
        assert_eq!(
            out["auto"]["tiers"]["SIMPLE"][4],
            json!("claude-bridge/claude-sonnet-5-6#xhigh"),
            "ref with no groupable member stays verbatim"
        );
        assert_eq!(
            out["auto"]["tiers"]["SIMPLE"][5],
            json!("local/swift-qwen4-35b#xhigh"),
            "off-catalog ref stays verbatim"
        );
        assert_eq!(out["auto"]["tiers"]["MEDIUM"], json!(["muse-ember-1.1#max"]));
        assert_eq!(out["auto"]["shareGroups"], json!({}), "top-level shareGroups cleared");
        assert_eq!(
            out["auto"]["routers"]["sub"]["tiers"]["SIMPLE"],
            json!(["muse-ember-1.1#xhigh", "muse-ember-1.1#max", "claude-haiku-5-5#high"]),
            "named router ladder migrates + preserves effort"
        );
        assert_eq!(
            out["auto"]["routers"]["sub"]["tiers"]["MEDIUM"],
            json!(["claude-bridge/claude-sonnet-5-6#xhigh"]),
            "non-groupable named-router ref stays verbatim"
        );
        assert_eq!(out["auto"]["routers"]["sub"]["shareGroups"], json!({}), "named-router shareGroups cleared");
        let (out2, changed2) = migrate_router_tiers_to_grouped_keys(&out, &by_conn);
        assert!(!changed2, "second pass must be a no-op (idempotent)");
        assert_eq!(out2, out, "second pass must be byte-identical");
    }

    fn canonical_doc() -> Value {
        json!({
            "duskrouter": {"connections": {
                "claude-headless": {"type": "claude-token", "baseUrl": "https://api.anthropic.com"},
                "litellm": {"type": "litellm", "baseUrl": "http://192.168.1.10:4000/v1"},
                "claude-bridge": {"type": "claude-bridge"},
                "opencode-go": {"type": "opencode-go"},
            }},
            "auto": {
                "tiers": {
                    "COMPLEX": ["litellm/claude-sonnet-5-6#high", "litellm/agentic-lead-complex#max", "litellm/Private-Lead"],
                    "MEDIUM": ["claude-headless/claude-sonnet-5-6#high"],
                    "REASONING": [{"provider": "litellm", "model": "claude-opus-5-6", "variant": "max"}, null, "opencode-go/muse-ember-1.1#max"],
                },
                "routers": {
                    "lead-agent-router": {"tiers": {
                        "SIMPLE": ["claude-bridge/claude-haiku-5-5#xhigh"],
                        "COMPLEX": ["litellm/claude-sonnet-5-6#xhigh", "claude-bridge/claude-opus-5-6#medium"],
                    }},
                },
                "shareGroups": {"COMPLEX": [["litellm/claude-sonnet-5-6#high", "claude-bridge/claude-opus-5-6#medium"]]},
            },
        })
    }

    /// F1: a router whose refs never map to a bare key (autoGroup off, or
    /// every ref non-groupable) must keep its shareGroups — clearing them
    /// would silently lose user groups no bare expansion supersedes.
    #[test]
    fn migrate_preserves_share_groups_when_no_refs_mapped() {
        let by_conn = BTreeMap::from([
            ("opencode-go".to_string(), vec!["muse-ember-1.1".to_string()]),
            ("opencode".to_string(), vec!["muse-ember-1.1-free".to_string()]),
        ]);
        // autoGroup off: grouped_members returns None, tiers stay conn refs.
        let doc_off = json!({
            "duskrouter": {
                "connections": {
                    "opencode-go": {"type": "opencode-go"},
                    "opencode": {"type": "opencode-go"}
                },
                "grouping": {"autoGroup": false}
            },
            "auto": {
                "tiers": {"SIMPLE": ["opencode/muse-ember-1.1-free#xhigh", "opencode-go/muse-ember-1.1#max"]},
                "shareGroups": {"SIMPLE": [["opencode/muse-ember-1.1-free#xhigh", "opencode-go/muse-ember-1.1#max"]]}
            }
        });
        let (out, changed) = migrate_router_tiers_to_grouped_keys(&doc_off, &by_conn);
        assert!(!changed, "autoGroup off: nothing may change");
        assert_eq!(out, doc_off, "autoGroup off: tiers and shareGroups untouched");
        assert_eq!(
            out["auto"]["shareGroups"],
            json!({"SIMPLE": [["opencode/muse-ember-1.1-free#xhigh", "opencode-go/muse-ember-1.1#max"]]}),
            "autoGroup off: user shareGroups preserved"
        );
        // All refs non-groupable (off-catalog): no bare mapping either.
        let doc_offcatalog = json!({
            "duskrouter": {
                "connections": {
                    "opencode-go": {"type": "opencode-go"},
                    "opencode": {"type": "opencode-go"}
                }
            },
            "auto": {
                "tiers": {"SIMPLE": ["local/swift-qwen4-35b#xhigh"]},
                "shareGroups": {"SIMPLE": [["local/swift-qwen4-35b#xhigh", "local/swift-qwen4-35b#xhigh"]]}
            }
        });
        let (out, changed) = migrate_router_tiers_to_grouped_keys(&doc_offcatalog, &by_conn);
        assert!(!changed, "all non-groupable: nothing may change");
        assert_eq!(out, doc_offcatalog, "all non-groupable: tiers and shareGroups untouched");
    }

    #[test]
    fn migrate_claude_refs_to_bridge_on_load_removes_headless_connection() {
        let dir = tempfile::tempdir().unwrap();
        let mut doc = canonical_doc();
        doc["auto"]["tiers"]["COMPLEX"] =
            json!(["claude-bridge/claude-sonnet-5-6#high", "opencode-go/muse-ember-1.1#max"]);
        doc["auto"]["tiers"]["REASONING"] =
            json!([{"provider": "claude-headless", "model": "claude-opus-5-6", "variant": "max"}]);
        doc["auto"]["shadowBaseline"] = json!("claude-bridge/claude-sonnet-5-6");
        doc["auto"]["routers"]["lead-agent-router"]["tiers"]["SIMPLE"] =
            json!(["claude-bridge/claude-haiku-5-5#xhigh"]);
        doc["auto"]["shareGroups"]["COMPLEX"] =
            json!([["claude-bridge/claude-sonnet-5-6#high", "claude-bridge/claude-opus-5-6#medium"]]);
        save_atomic(dir.path(), &doc.to_string()).unwrap();
        let cfg = load_dir(dir.path()).unwrap();
        let m = &cfg.merged;
        // Merged docs normalize string refs to objects; assert provider fields.
        let prov = |v: &Value| -> String {
            match v {
                Value::Object(o) => o
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                Value::String(s) => s.split('/').next().unwrap_or("").to_string(),
                _ => String::new(),
            }
        };
        assert_eq!(prov(&m["auto"]["tiers"]["COMPLEX"][0]), "claude-bridge", "tier refs migrate: {m}");
        assert_eq!(prov(&m["auto"]["tiers"]["REASONING"][0]), "claude-bridge", "object-form provider migrates");
        assert_eq!(m["auto"]["shadowBaseline"], json!("claude-bridge/claude-sonnet-5-6"));
        assert_eq!(
            prov(&m["auto"]["routers"]["lead-agent-router"]["tiers"]["SIMPLE"][0]),
            "claude-bridge"
        );
        assert!(
            !m.to_string().contains("claude-headless"),
            "no headless refs or connection left in merged doc: {m}"
        );
        assert!(
            m["duskrouter"]["connections"].get("claude-headless").is_none(),
            "dead headless connection removed on load: {m}"
        );
        assert!(
            m["duskrouter"]["connections"].get("claude-bridge").is_some(),
            "bridge connection kept"
        );
        let cfg2 = load_dir(dir.path()).unwrap();
        assert_eq!(cfg2.merged, cfg.merged, "second load idempotent");
    }

    #[test]
    fn canonicalize_rewrites_legacy_and_bridge_claude_refs_preserving_variant_position() {
        let mut doc = canonical_doc();
        assert!(canonicalize_claude_refs(&mut doc));
        assert_eq!(
            doc["auto"]["tiers"]["COMPLEX"],
            json!(["claude-bridge/claude-sonnet-5-6#high", "litellm/agentic-lead-complex#max", "litellm/Private-Lead"]),
            "position/variant preserved; non-Claude legacy refs untouched until migration drops them"
        );
        assert_eq!(
            doc["auto"]["tiers"]["REASONING"][0],
            json!({"provider": "claude-bridge", "model": "claude-opus-5-6", "variant": "max"}),
            "object-form ref rewrites provider only"
        );
        assert!(doc["auto"]["tiers"]["REASONING"][1].is_null(), "null entries untouched");
        assert_eq!(doc["auto"]["tiers"]["REASONING"][2], json!("opencode-go/muse-ember-1.1#max"));
        assert_eq!(
            doc["auto"]["routers"]["lead-agent-router"]["tiers"]["SIMPLE"],
            json!(["claude-bridge/claude-haiku-5-5#xhigh"])
        );
        assert_eq!(
            doc["auto"]["routers"]["lead-agent-router"]["tiers"]["COMPLEX"],
            json!(["claude-bridge/claude-sonnet-5-6#xhigh", "claude-bridge/claude-opus-5-6#medium"])
        );
    }

    #[test]
    fn canonicalize_noop_without_claude_token_connection() {
        // No bridge connection configured: refs never point at a
        // missing connection, so canonicalization is a no-op (the
        // load-time migration likewise leaves refs untouched).
        let mut doc = canonical_doc();
        doc["duskrouter"]["connections"]
            .as_object_mut()
            .unwrap()
            .remove("claude-bridge");
        let before = doc.to_string();
        assert!(!canonicalize_claude_refs(&mut doc));
        assert_eq!(doc.to_string(), before, "missing bridge connection must be a no-op");
        assert!(!migrate_claude_headless_to_bridge(&mut doc));
        assert_eq!(doc.to_string(), before, "migration without bridge must be a no-op");
    }

    #[test]
    fn canonicalize_idempotent_and_rewrites_share_groups() {
        let mut doc = canonical_doc();
        assert!(canonicalize_claude_refs(&mut doc));
        assert_eq!(
            doc["auto"]["shareGroups"]["COMPLEX"],
            json!([["claude-bridge/claude-sonnet-5-6#high", "claude-bridge/claude-opus-5-6#medium"]]),
            "shareGroup member refs rewritten"
        );
        let after_first = doc.to_string();
        // Seed docs may still carry claude-bridge refs (the canonical
        // target), so a second pass re-stamps them to the same value:
        // assert the document is unchanged rather than the flag.
        let _ = canonicalize_claude_refs(&mut doc);
        assert_eq!(doc.to_string(), after_first, "second run changes nothing");
    }

    #[test]
    fn seed_entry_canonicalizes_before_seeding() {
        let mut doc = canonical_doc();
        seed_auto_tiers_from_connections(&mut doc, &BTreeMap::new());
        assert_eq!(
            doc["auto"]["tiers"]["COMPLEX"][0],
            json!("claude-bridge/claude-sonnet-5-6#high"),
            "seed entry canonicalizes existing tiers"
        );
    }

    #[test]
    fn canonicalize_rewrites_shadow_baseline_scalar() {
        let mut doc = canonical_doc();
        doc["auto"]["shadowBaseline"] = json!("litellm/claude-sonnet-5-6");
        assert!(canonicalize_claude_refs(&mut doc));
        assert_eq!(doc["auto"]["shadowBaseline"], json!("claude-bridge/claude-sonnet-5-6"));

        let mut doc = canonical_doc();
        doc["auto"]["shadowBaseline"] = json!("claude-bridge/claude-opus-5-6#max");
        assert!(canonicalize_claude_refs(&mut doc));
        assert_eq!(doc["auto"]["shadowBaseline"], json!("claude-bridge/claude-opus-5-6#max"));

        let mut doc = canonical_doc();
        doc["auto"]["shadowBaseline"] = json!("litellm/deepseek-v4.1-flash");
        let before = doc.to_string();
        assert!(canonicalize_claude_refs(&mut doc)); // tiers still canonicalize
        assert_eq!(doc["auto"]["shadowBaseline"], json!("litellm/deepseek-v4.1-flash"), "non-Claude legacy baseline untouched by canonicalize (migration drops it)");
        assert_ne!(before, doc.to_string());

        let mut doc = canonical_doc();
        doc["auto"]["shadowBaseline"] = json!("claude-bridge/claude-sonnet-5-6");
        assert!(canonicalize_claude_refs(&mut doc)); // tiers still canonicalize
        assert_eq!(doc["auto"]["shadowBaseline"], json!("claude-bridge/claude-sonnet-5-6"), "already-headless unchanged");
    }

    #[test]
    fn legacy_gateway_config_migrates_without_blocking_load_or_save() {
        // Old config: connection entry still typed with the removed
        // kind (loads generic), a claude ref (moves to the bridge),
        // and stray non-claude refs (dropped with warning). Build +
        // validate + save must all succeed.
        let legacy = json!({
            "version": 1,
            "duskrouter": {"connections": {
                "litellm": {"type": "litellm", "baseUrl": "http://127.0.0.1:9000/v1"},
                "claude-bridge": {"type": "claude-bridge"},
                "opencode-go": {"type": "opencode-go"},
            }},
            "auto": {"mode": "shadow", "tiers": {
                "SIMPLE": ["litellm/claude-haiku-5-5", "litellm/stray-model", "opencode-go/deepseek-v4.1-flash"],
                "MEDIUM": ["litellm/claude-sonnet-5-6"],
                "COMPLEX": ["litellm/claude-sonnet-5-6"],
                "REASONING": ["opencode-go/deepseek-reasoner"],
            }},
        });
        let cfg = build_runtime(&legacy.to_string()).expect("legacy config loads");
        assert!(
            validate_duskrouter(&cfg).is_ok(),
            "legacy config validates after migration: {:?}",
            validate_duskrouter(&cfg)
        );
        // Connection retyped generic; claude ref on the bridge; stray dropped.
        // Retyped generic AND renamed off the removed kind's id, so the
        // healed disk doc no longer names it anywhere.
        assert_eq!(
            cfg.merged["duskrouter"]["connections"]["legacy-gateway"]["type"],
            json!("openai-compat"),
            "legacy connection retyped generic and renamed"
        );
        assert!(
            cfg.merged["duskrouter"]["connections"].get("litellm").is_none(),
            "removed-gateway connection id gone after migration"
        );
        // Parsed merged doc normalizes refs to object form; assert on
        // provider/model (the migration itself preserves string shape).
        let simple = cfg.merged["auto"]["tiers"]["SIMPLE"].as_array().unwrap().clone();
        assert_eq!(simple.len(), 2, "stray dropped: {simple:?}");
        let prov_model = |v: &Value| -> (String, String) {
            match v {
                Value::Object(o) => (
                    o.get("provider").and_then(Value::as_str).unwrap_or("").to_string(),
                    o.get("model").and_then(Value::as_str).unwrap_or("").to_string(),
                ),
                Value::String(s) => {
                    let r = autorouter_core_impl::config::parse_ref_string(s).unwrap();
                    (r.provider.clone(), r.model.clone())
                }
                _ => (String::new(), String::new()),
            }
        };
        assert_eq!(prov_model(&simple[0]), ("claude-bridge".into(), "claude-haiku-5-5".into()));
        assert_eq!(prov_model(&simple[1]), ("opencode-go".into(), "deepseek-v4.1-flash".into()));
        // Save path: migrated doc persists and reloads clean.
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &legacy.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        store.save_text(&legacy.to_string()).expect("legacy config saves");
        let after = store.snapshot();
        let after_simple = after.merged["auto"]["tiers"]["SIMPLE"].as_array().unwrap().clone();
        assert_eq!(after_simple.len(), 2, "saved migrated doc keeps 2 refs: {after_simple:?}");
        assert_eq!(prov_model(&after_simple[0]), ("claude-bridge".into(), "claude-haiku-5-5".into()));
    }

    #[test]
    fn legacy_empty_enforce_tier_heals_and_saves() {
        // CRIT-1: an enforce tier whose ONLY ref was the removed
        // gateway migrates to []. First load serves, but save must
        // not reject forever: the healed doc falls back to a safe
        // surviving ref (or shadow) and warns, and the healed form
        // is what the next save persists.
        let legacy = json!({
            "version": 1,
            "duskrouter": {"connections": {"opencode-go": {"type": "opencode-go"}}},
            "auto": {"mode": "enforce", "tiers": {
                "SIMPLE": ["litellm/deepseek-v4.1-flash"],
                "MEDIUM": ["opencode-go/deepseek-v4.1-flash"],
                "COMPLEX": ["opencode-go/deepseek-v4.1-flash"],
                "REASONING": ["opencode-go/deepseek-v4.1-flash"],
            }},
        });
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &legacy.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        // Save of the ORIGINAL legacy text must succeed (healed).
        store
            .save_text(&legacy.to_string())
            .expect("emptied enforce tier must not block every save");
        let after = store.snapshot();
        let simple = after.merged["auto"]["tiers"]["SIMPLE"]
            .as_array()
            .expect("SIMPLE ladder present");
        assert!(!simple.is_empty(), "healed SIMPLE is non-empty: {simple:?}");
        // No litellm ref may survive anywhere in tiers.
        for tier in ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"] {
            let lad = after.merged["auto"]["tiers"][tier].as_array().unwrap();
            for v in lad {
                let s = serde_json::to_string(v).unwrap().to_ascii_lowercase();
                assert!(!s.contains("litellm"), "{tier} still carries removed provider: {v}");
            }
        }
        // The healed config is written on disk on the next save.
        let on_disk = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        let doc: Value = serde_json::from_str(&on_disk).unwrap();
        let disk_simple = doc["auto"]["tiers"]["SIMPLE"].as_array().unwrap();
        assert!(!disk_simple.is_empty(), "healed doc persisted: {on_disk}");
        assert!(!on_disk.to_ascii_lowercase().contains("litellm/deepseek"), "disk healed: {on_disk}");
    }

    #[test]
    fn seed_skips_deleted_auto_but_named_still_get_share_groups() {
        let mut doc = seed_doc_grouped();
        doc["auto"]["deleted"] = json!(true);
        doc["auto"].as_object_mut().unwrap().remove("tiers");
        doc["auto"]["routers"]["lead"] = json!({"name": "Lead", "tiers": {"SIMPLE": ["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]}});
        seed_auto_tiers_from_connections(&mut doc, &seed_models());
        assert_eq!(doc["auto"]["deleted"], json!(true));
        assert!(doc["auto"].get("tiers").is_none(), "deleted auto must not be re-seeded: {doc}");
        assert_eq!(
            doc["auto"]["routers"]["lead"]["shareGroups"]["SIMPLE"],
            json!([["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]]),
            "named routers still seeded: {doc}"
        );
    }

    #[test]
    fn deleted_shadow_round_trips_and_preserves_flag() {
        let dir = tempfile::tempdir().unwrap();
        let doc = json!({
            "version": 1,
            "duskrouter": {"connections": {"opencode-go": {"type": "opencode-go"}}},
            "auto": {
                "mode": "shadow",
                "deleted": true,
                "name": "Auto Router",
                "routers": {"lead": {"name": "Lead", "mode": "enforce", "tiers": {"SIMPLE": ["opencode-go/deepseek-v4.1-flash"], "MEDIUM": ["opencode-go/deepseek-v4.1-flash"], "COMPLEX": ["opencode-go/deepseek-v4.1-flash"], "REASONING": ["opencode-go/deepseek-v4.1-flash"]}}}
            }
        });
        save_atomic(dir.path(), &doc.to_string()).unwrap();
        let cfg = load_dir(dir.path()).unwrap();
        validate_duskrouter(&cfg).unwrap();
        assert_eq!(cfg.merged["auto"]["deleted"], json!(true));
        assert_eq!(cfg.merged["auto"]["mode"], json!("shadow"));
        let tiers = cfg.merged["auto"].get("tiers").and_then(Value::as_object);
        let no_tiers = cfg.merged["auto"].get("tiers").is_none()
            || tiers.map(|o| o.values().all(|v| v.as_array().map(|a| a.is_empty()).unwrap_or(true))).unwrap_or(false);
        assert!(no_tiers, "no tiers after delete (normalized empty allowed): {}", cfg.merged);
        let store = ConfigStore::open(dir.path()).unwrap();
        store.save_text(&doc.to_string()).expect("deleted shadow config must save");
        let after = store.snapshot();
        assert_eq!(after.merged["auto"]["deleted"], json!(true));
        let after_tiers = after.merged["auto"].get("tiers").and_then(Value::as_object);
        let after_no_tiers = after.merged["auto"].get("tiers").is_none()
            || after_tiers.map(|o| o.values().all(|v| v.as_array().map(|a| a.is_empty()).unwrap_or(true))).unwrap_or(false);
        assert!(after_no_tiers, "tiers stay empty/absent after save: {}", after.merged);
    }

    #[test]
    fn legacy_trial_candidate_migrates_and_case_variants_match() {
        // CRIT-2 + IMP-1: trial.candidate on the removed provider
        // (any case) must migrate/drop so validation passes; object
        // refs match case-insensitively too.
        let legacy = json!({
            "version": 1,
            "duskrouter": {"connections": {
                "claude-bridge": {"type": "claude-bridge"},
                "opencode-go": {"type": "opencode-go"},
            }},
            "auto": {"mode": "shadow",
                "trial": {"enabled": true, "candidate": "Litellm/claude-haiku-5-5", "every": 10},
                "tiers": {
                "SIMPLE": [{"provider": "Litellm", "model": "claude-haiku-5-5"}, "opencode-go/deepseek-v4.1-flash"],
                "MEDIUM": ["opencode-go/deepseek-v4.1-flash"],
                "COMPLEX": ["opencode-go/deepseek-v4.1-flash"],
                "REASONING": ["opencode-go/deepseek-v4.1-flash"],
            }},
        });
        let cfg = build_runtime(&legacy.to_string()).expect("legacy trial config loads");
        assert!(
            validate_duskrouter(&cfg).is_ok(),
            "trial candidate healed: {:?}",
            validate_duskrouter(&cfg)
        );
        let simple = cfg.merged["auto"]["tiers"]["SIMPLE"].as_array().unwrap();
        for v in simple {
            let s = serde_json::to_string(v).unwrap().to_ascii_lowercase();
            assert!(!s.contains("litellm"), "case-variant ref healed or dropped: {v}");
        }
        // Named-router trial too.
        let legacy2 = json!({
            "version": 1,
            "duskrouter": {"connections": {"opencode-go": {"type": "opencode-go"}}},
            "auto": {"mode": "shadow", "routers": {"lead": {
                "trial": {"enabled": true, "candidate": "litellm/deepseek-v4.1-flash", "every": 10},
                "tiers": {"SIMPLE": ["opencode-go/deepseek-v4.1-flash"]}}}},
        });
        let cfg2 = build_runtime(&legacy2.to_string()).expect("named trial loads");
        assert!(validate_duskrouter(&cfg2).is_ok(), "named trial healed: {:?}", validate_duskrouter(&cfg2));
    }

    #[test]
    fn legacy_full_chain_every_shape_load_save_reload() {
        // One test over the whole chain (load -> save (store + atomic) ->
        // reopen -> save again) for every removed-provider shape:
        // connections, jevProvider, sibling-survivor and no-survivor enforce
        // tiers (default + named), routes, trial, case-variant object refs,
        // and a LiteLLM-free live shape that must pass through unchanged.
        let tier_set = |simple: Value| {
            json!({"SIMPLE": simple, "MEDIUM": ["opencode-go/deepseek-v4.1-flash"],
                   "COMPLEX": ["opencode-go/deepseek-v4.1-flash"], "REASONING": ["opencode-go/deepseek-reasoner"]})
        };
        let cases: Vec<Value> = vec![
            // A: old full config (jevProvider on removed kind, routes, trial,
            // baseline, named router, case-variant trial candidate).
            json!({"version": 1,
              "duskrouter": {"connections": {
                "litellm": {"type": "litellm", "baseUrl": "http://127.0.0.1:9/v1"},
                "claude-bridge": {"type": "claude-bridge"}, "opencode-go": {"type": "opencode-go"}},
                "jevProvider": "litellm", "jevUrl": "http://127.0.0.1:9/v1/systemone", "jevName": "old judge"},
              "routes": {"default": ["litellm/deepseek-v4.1-flash", "opencode-go/deepseek-v4.1-flash"]},
              "auto": {"mode": "enforce",
                "trial": {"enabled": true, "candidate": "litellm/deepseek-v4.1-flash", "every": 5},
                "jev": {"fallbackTier": "SIMPLE", "instructions": "judge with care and patience please"},
                "shadowBaseline": "litellm/deepseek-v4.1-flash",
                "tiers": tier_set(json!(["litellm/deepseek-v4.1-flash"])),
                "routers": {"sub": {"mode": "enforce",
                  "trial": {"enabled": true, "candidate": "Litellm/claude-haiku-5-5", "every": 3},
                  "tiers": tier_set(json!(["Litellm/claude-haiku-5-5"])),
                  "shadowBaseline": "litellm/deepseek-v4.1-flash"}}}}),
            // B: enforce, no survivor anywhere (connections hold survivors).
            json!({"version": 1,
              "duskrouter": {"connections": {
                "litellm": {"type": "litellm", "baseUrl": "http://127.0.0.1:9/v1"},
                "opencode-go": {"type": "opencode-go"}}},
              "auto": {"mode": "enforce", "tiers": {
                "SIMPLE": ["litellm/deepseek-v4.1-flash"], "MEDIUM": ["litellm/deepseek-v4.1-flash"],
                "COMPLEX": ["litellm/deepseek-v4.1-flash"], "REASONING": ["litellm/deepseek-v4.1-flash"]}}}),
            // H: named router all-removed, default healthy.
            json!({"version": 1,
              "duskrouter": {"connections": {"opencode-go": {"type": "opencode-go"}}},
              "auto": {"mode": "shadow", "tiers": tier_set(json!(["opencode-go/deepseek-v4.1-flash"])),
                "routers": {"sub": {"mode": "enforce", "tiers": {
                  "SIMPLE": ["litellm/deepseek-v4.1-flash"], "MEDIUM": ["litellm/deepseek-v4.1-flash"],
                  "COMPLEX": ["litellm/deepseek-v4.1-flash"], "REASONING": ["litellm/deepseek-v4.1-flash"]}}}}}),
            // F: routes only.
            json!({"version": 1,
              "duskrouter": {"connections": {"opencode-go": {"type": "opencode-go"}}},
              "routes": {"default": ["litellm/deepseek-v4.1-flash", "opencode-go/deepseek-v4.1-flash"]},
              "auto": {"mode": "shadow", "tiers": tier_set(json!(["opencode-go/deepseek-v4.1-flash"]))}}),
            // C: case-variant object refs.
            json!({"version": 1,
              "duskrouter": {"connections": {
                "claude-bridge": {"type": "claude-bridge"}, "opencode-go": {"type": "opencode-go"}}},
              "auto": {"mode": "shadow", "tiers": json!({
                "SIMPLE": [{"provider": "Litellm", "model": "claude-haiku-5-5"},
                           {"provider": "LITELLM", "model": "deepseek-v4.1-flash"},
                           "opencode-go/deepseek-v4.1-flash"],
                "MEDIUM": ["opencode-go/deepseek-v4.1-flash"],
                "COMPLEX": ["opencode-go/deepseek-v4.1-flash"],
                "REASONING": ["opencode-go/deepseek-reasoner"]})}}),
            // E: trial candidate is a claude model on the removed provider.
            json!({"version": 1,
              "duskrouter": {"connections": {
                "claude-bridge": {"type": "claude-bridge"}, "opencode-go": {"type": "opencode-go"}}},
              "auto": {"mode": "shadow",
                "trial": {"enabled": true, "candidate": "litellm/claude-haiku-5-5", "every": 5},
                "tiers": tier_set(json!(["opencode-go/deepseek-v4.1-flash"]))}}),
            // G: live shape, no LiteLLM anywhere - must pass through unchanged.
            json!({"version": 1,
              "duskrouter": {"connections": {
                "opencode-go": {"type": "opencode-go"}, "opencode": {"type": "opencode-go"},
                "claude-bridge": {"type": "claude-bridge"},
                "openrouter": {"type": "openrouter", "baseUrl": "https://openrouter.ai/api/v1"},
                "local": {"type": "custom", "baseUrl": "http://127.0.0.1:9/v1"}}},
              "auto": {"mode": "shadow", "tiers": json!({
                "SIMPLE": ["opencode-go/deepseek-v4.1-flash", "local/qwen"],
                "MEDIUM": ["claude-bridge/claude-sonnet-5-6"],
                "COMPLEX": ["openrouter/openai/gpt-x"],
                "REASONING": ["opencode/muse-ember-1.1#max"]})}}),
        ];
        assert_eq!(cases.len(), 7);
        for (idx, doc) in cases.iter().enumerate() {
            // Load.
            let cfg = build_runtime(&doc.to_string())
                .unwrap_or_else(|e| panic!("case {idx}: load: {e}"));
            validate_duskrouter(&cfg)
                .unwrap_or_else(|e| panic!("case {idx}: validate: {e}"));
            // Save via atomic write (API/GUI path), then reopen (restart),
            // then store.save_text(original) - the second save must also work
            // and the healed disk doc must reload and validate.
            let dir = tempfile::tempdir().unwrap();
            save_atomic(dir.path(), &doc.to_string())
                .unwrap_or_else(|e| panic!("case {idx}: save_atomic: {e}"));
            let store = ConfigStore::open(dir.path())
                .unwrap_or_else(|e| panic!("case {idx}: reopen: {e}"));
            assert!(store.last_error().is_none(), "case {idx}: reopen error {:?}", store.last_error());
            store.save_text(&doc.to_string())
                .unwrap_or_else(|e| panic!("case {idx}: save_text: {e}"));
            let disk = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
            let healed: Value = serde_json::from_str(&disk).unwrap();
            let cfg2 = build_runtime(&disk)
                .unwrap_or_else(|e| panic!("case {idx}: reload healed: {e}"));
            validate_duskrouter(&cfg2)
                .unwrap_or_else(|e| panic!("case {idx}: validate healed: {e}"));
            // Restart once more and save the healed text verbatim.
            let store2 = ConfigStore::open(dir.path())
                .unwrap_or_else(|e| panic!("case {idx}: second reopen: {e}"));
            store2.save_text(&disk)
                .unwrap_or_else(|e| panic!("case {idx}: second save: {e}"));
            assert!(
                !disk.to_ascii_lowercase().contains("litellm"),
                "case {idx}: healed disk still names removed provider: {disk}"
            );
            // No enforce tier (default or named) may be left empty.
            let auto = &healed["auto"];
            let check = |label: &str, router: &Value| {
                let mode = router["mode"].as_str().unwrap_or("").to_ascii_lowercase();
                if mode == "enforce" {
                    for t in ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"] {
                        assert!(
                            router["tiers"][t].as_array().is_some_and(|a| !a.is_empty()),
                            "case {idx}: {label} tier {t} empty after heal"
                        );
                    }
                }
            };
            check("auto", auto);
            if let Some(routers) = auto["routers"].as_object() {
                for (name, r) in routers {
                    check(name, r);
                }
            }
            // Trial, when present on disk, must be disabled or absent -
            // never enabled with no candidate, never candidate:null enabled.
            if let Some(t) = auto["trial"].as_object() {
                assert_ne!(t.get("enabled"), Some(&Value::Bool(true)), "case {idx}: trial still enabled");
            }
            if idx == 6 {
                // LiteLLM-free shape: tiers/connections unchanged on disk.
                assert_eq!(healed["auto"]["tiers"], doc["auto"]["tiers"], "case 6: tiers changed");
                assert_eq!(
                    healed["duskrouter"]["connections"], doc["duskrouter"]["connections"],
                    "case 6: connections changed"
                );
            }
        }
        // Named drops that must be visible, verified on the healed docs:
        // A trial disabled + candidate key gone; jevProvider shim (url kept).
        let a = &cases[0];
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &a.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        store.save_text(&a.to_string()).unwrap();
        let disk: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("config.json")).unwrap()).unwrap();
        assert_eq!(disk["duskrouter"]["jevProvider"], json!("shim"), "jevProvider migrated: {disk}");
        assert_eq!(disk["duskrouter"]["jevUrl"], json!("http://127.0.0.1:9/v1/systemone"));
        let trial = &disk["auto"]["trial"];
        assert_eq!(trial["enabled"], json!(false), "trial disabled: {trial}");
        assert!(trial.get("candidate").is_none(), "trial candidate key removed: {trial}");
        assert_eq!(disk["routes"]["default"], json!(["opencode-go/deepseek-v4.1-flash"]), "routes healed: {disk}");
    }

    #[test]
    fn heal_no_survivor_payg_or_retyped_empty_tier_shadow_with_warning() {
        for (label, conns) in [
            ("payg-custom", json!({"custom-gw": {"type": "custom", "baseUrl": "http://127.0.0.1:9/v1"}})),
            ("retyped-legacy", json!({"litellm": {"type": "litellm", "baseUrl": "http://127.0.0.1:9/v1"}})),
        ] {
            let legacy = json!({
                "version": 1,
                "duskrouter": {"connections": conns},
                "auto": {"mode": "enforce", "tiers": {
                    "SIMPLE": ["litellm/deepseek-v4.1-flash"],
                    "MEDIUM": ["litellm/deepseek-v4.1-flash"],
                    "COMPLEX": ["litellm/deepseek-v4.1-flash"],
                    "REASONING": ["litellm/deepseek-v4.1-flash"],
                }},
            });
            let dir = tempfile::tempdir().unwrap();
            save_atomic(dir.path(), &legacy.to_string()).unwrap();
            let store = ConfigStore::open(dir.path()).unwrap();
            store.save_text(&legacy.to_string()).unwrap_or_else(|e| panic!("{label}: save: {e}"));
            let disk: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join("config.json")).unwrap()).unwrap();
            assert_eq!(disk["auto"]["mode"], json!("shadow"), "{label}: router must be observe-only: {disk}");
            for t in ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"] {
                assert_eq!(disk["auto"]["tiers"][t], json!([]), "{label}: tier {t} must stay empty, no invented/PAYG/retyped model: {disk}");
            }
            let warn = disk["auto"]["migrationWarning"].as_str().expect("Routers-page warning persisted");
            assert!(warn.contains("SIMPLE") && warn.contains("shadow"), "{label}: warning names tier+shadow: {warn}");
            let text = disk.to_string();
            let cfg = build_runtime(&text).unwrap_or_else(|e| panic!("{label}: reload: {e}"));
            validate_duskrouter(&cfg).unwrap_or_else(|e| panic!("{label}: validate healed: {e}"));
            let store2 = ConfigStore::open(dir.path()).unwrap();
            store2.save_text(&text).unwrap_or_else(|e| panic!("{label}: second save: {e}"));
        }
    }

    #[test]
    fn heal_named_empty_tier_fills_only_from_default_same_tier_else_shadow() {
        let legacy = json!({
            "version": 1,
            "duskrouter": {"connections": {"opencode-go": {"type": "opencode-go"}, "custom-gw": {"type": "custom", "baseUrl": "http://127.0.0.1:9/v1"}}},
            "auto": {"mode": "shadow", "tiers": {
                "SIMPLE": ["opencode-go/deepseek-v4.1-flash"],
                "MEDIUM": [], "COMPLEX": [], "REASONING": [],
            },
            "routers": {"sub": {"mode": "enforce", "tiers": {
                "SIMPLE": ["litellm/deepseek-v4.1-flash"],
                "MEDIUM": ["litellm/deepseek-v4.1-flash"],
                "COMPLEX": ["litellm/deepseek-v4.1-flash"],
                "REASONING": ["litellm/deepseek-v4.1-flash"],
            }}}},
        });
        let mut doc = legacy;
        migrate_legacy_gateway_refs(&mut doc);
        let sub = &doc["auto"]["routers"]["sub"];
        assert_eq!(sub["tiers"]["SIMPLE"], json!(["opencode-go/deepseek-v4.1-flash"]), "same-tier fill allowed: {doc}");
        assert_eq!(sub["tiers"]["MEDIUM"], json!([]), "no cross-tier invention: {doc}");
        assert_eq!(sub["mode"], json!("shadow"), "unfilled tier forces shadow: {doc}");
        let warn = sub["migrationWarning"].as_str().expect("named warning persisted");
        assert!(warn.contains("MEDIUM") && warn.contains("shadow"), "{warn}");
        let cfg = build_runtime(&doc.to_string()).expect("healed named loads");
        validate_duskrouter(&cfg).expect("healed named validates");
    }

    #[test]
    fn trial_candidate_null_loads_as_no_trial() {
        let legacy = json!({
            "version": 1,
            "duskrouter": {"connections": {"opencode-go": {"type": "opencode-go"}}},
            "auto": {"mode": "shadow",
                "trial": {"enabled": false, "candidate": null, "every": 5},
                "tiers": {"SIMPLE": ["opencode-go/deepseek-v4.1-flash"]}},
        });
        let cfg = build_runtime(&legacy.to_string()).expect("candidate:null must load");
        validate_duskrouter(&cfg).expect("candidate:null must validate");
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &legacy.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        store.save_text(&legacy.to_string()).expect("candidate:null must save");
        let text = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        let store2 = ConfigStore::open(dir.path()).unwrap();
        store2.save_text(&text).expect("candidate:null reload+save");
    }

    #[test]
    fn seed_excludes_pay_as_you_go_by_default() {
        // DW2: the tick decides. With custom-gw unticked (explicit
        // list without it) it never joins a seeded group; existing
        // groups untouched. (Kind default now checks pay-g kinds.)
        let mut doc = sample();
        doc["duskrouter"]["dynamicWeighting"] = json!({"autoGroupProviders": ["opencode-go"]});
        doc["auto"]["tiers"]["SIMPLE"] = json!(["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]);
        seed_share_groups_from_connections(&mut doc, &seed_models());
        let v = &doc["auto"]["shareGroups"];
        assert!(v.is_null() || v.as_object().is_some_and(|o| o.is_empty()),
            "unticked pay-as-you-go excluded: {doc}");
        // Existing explicit group (user-authored with payg member)
        // is never rewritten by seeding.
        let mut doc2 = sample();
        doc2["auto"]["tiers"]["SIMPLE"] =
            json!(["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]);
        doc2["auto"]["shareGroups"] =
            json!({"SIMPLE": [["opencode-go/deepseek-v4.1-flash", "custom-gw/deepseek-v4.1-flash"]]});
        let before = doc2.to_string();
        seed_share_groups_from_connections(&mut doc2, &seed_models());
        assert_eq!(doc2.to_string(), before, "existing groups never rewritten");
    }

    #[test]
    fn config_roundtrip_preserves_unknown() {
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &sample().to_string()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        let cfg = build_runtime(&text).unwrap();
        assert_eq!(cfg.merged["customThing"], json!({"keep": "me"}));
        assert_eq!(cfg.merged["version"], json!(1));
        assert_eq!(cfg.duskrouter.jev_timeout_ms, 2000);
    }

    #[test]
    fn mtime_poll_swaps_snapshot() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            save_atomic(dir.path(), &sample().to_string()).unwrap();
            let store = ConfigStore::open(dir.path()).unwrap();
            let before = store.snapshot();
            // External edit.
            let mut edited = sample();
            edited["customThing"] = json!({"keep": "edited"});
            save_atomic(dir.path(), &edited.to_string()).unwrap();
            // Condition-poll with deadline (never sleep-fix).
            let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
            loop {
                let snap = store.snapshot();
                if !Arc::ptr_eq(&snap, &before) {
                    assert_eq!(snap.merged["customThing"], json!({"keep": "edited"}));
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "poll never swapped snapshot"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    }

    #[test]
    fn invalid_json_keeps_last_good() {
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &sample().to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        let before = store.snapshot();
        // Corrupt the file externally; reload must keep last-good.
        std::fs::write(dir.path().join("config.json"), "{not json").unwrap();
        assert!(store.reload().is_err());
        let after = store.snapshot();
        assert!(Arc::ptr_eq(&after, &before));
        assert_eq!(after.merged["version"], json!(1));
        assert!(store.last_error().is_some());
    }

    #[test]
    fn save_is_atomic_with_bak() {
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &sample().to_string()).unwrap();
        // Second save: .tmp must not remain, .bak-<ts> must exist,
        // config.json must always parse (never partial).
        let mut v2 = sample();
        v2["customThing"] = json!({"keep": "v2"});
        save_atomic(dir.path(), &serde_json::to_string_pretty(&v2).unwrap()).unwrap();
        assert!(!dir.path().join("config.json.tmp").exists());
        let bak_exists = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("config.json.bak-")
            });
        assert!(bak_exists, "expected config.json.bak-<ts> backup");
        let parsed: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["customThing"], json!({"keep": "v2"}));
    }

    #[test]
    fn efficiency_knobs_parse_validate_and_roundtrip() {
        let def = build_runtime("{}").unwrap();
        assert_eq!(def.duskrouter.efficiency_margin_points, 10.0);
        assert_eq!(def.duskrouter.efficiency_min_clean_rate, 0.70);
        assert_eq!(def.duskrouter.efficiency_primary_ledger, "list");
        assert!(validate_duskrouter(&def).is_ok());

        let dir = tempfile::tempdir().unwrap();
        let mut doc = sample();
        doc["duskrouter"]["efficiency"] = json!({
            "marginPoints": 5.0, "minCleanRate": 0.80, "pricedShareFloor": 0.90,
            "unknownShareBlock": 0.40, "provisionalMin": 40.0, "suggestMin": 300.0,
            "primaryLedger": "quota"
        });
        save_atomic(dir.path(), &doc.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        let snap = store.snapshot();
        assert_eq!(snap.duskrouter.efficiency_margin_points, 5.0);
        assert_eq!(snap.duskrouter.efficiency_suggest_min, 300.0);
        assert_eq!(snap.duskrouter.efficiency_primary_ledger, "quota");

        for bad in [
            json!({"marginPoints": 99.0}),
            json!({"minCleanRate": 2.0}),
            json!({"primaryLedger": "bogus"}),
            json!({"provisionalMin": 300.0, "suggestMin": 100.0}),
        ] {
            let mut d = sample();
            d["duskrouter"]["efficiency"] = bad.clone();
            let cfg = build_runtime(&d.to_string()).unwrap();
            assert!(validate_duskrouter(&cfg).is_err(), "bad eff must fail: {bad}");
        }
        let _ = store.snapshot().duskrouter.efficiency_margin_points;
    }

    #[test]
    fn load_balance_profile_config_parses_and_validates() {
        // Default is balanced.
        let def = build_runtime("{}").unwrap();
        assert_eq!(def.duskrouter.load_balance_profile, "balanced");
        assert!(validate_duskrouter(&def).is_ok());

        for p in ["balanced", "failover"] {
            let mut doc = sample();
            doc["duskrouter"]["loadBalanceProfile"] = json!(p);
            let cfg = build_runtime(&doc.to_string()).unwrap();
            assert_eq!(cfg.duskrouter.load_balance_profile, p);
            assert!(validate_duskrouter(&cfg).is_ok(), "{p} must validate");
        }

        // Legacy values load as Failover (same primary-account behaviour).
        for p in ["usage-first", "capacity-first"] {
            let mut doc = sample();
            doc["duskrouter"]["loadBalanceProfile"] = json!(p);
            let cfg = build_runtime(&doc.to_string()).unwrap();
            assert_eq!(cfg.duskrouter.load_balance_profile, "failover", "{p} loads as failover");
            assert!(validate_duskrouter(&cfg).is_ok(), "{p} must validate");
        }

        // Unknown string and non-string both fail naming the field, and
        // never overwrite last-good on reload.
        let dir = tempfile::tempdir().unwrap();
        let mut good = sample();
        good["duskrouter"]["loadBalanceProfile"] = json!("failover");
        save_atomic(dir.path(), &good.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();

        for bad_val in [json!("aggressive"), json!(5)] {
            // Also without priceOverrides present (no nesting dependency).
            let minimal = json!({"duskrouter": {"loadBalanceProfile": bad_val}});
            let mcfg = build_runtime(&minimal.to_string()).unwrap();
            assert!(validate_duskrouter(&mcfg).is_err());

            let mut bad = good.clone();
            bad["duskrouter"]["loadBalanceProfile"] = bad_val;
            let cfg = build_runtime(&bad.to_string()).unwrap();
            let err = validate_duskrouter(&cfg).expect_err("bad profile rejected");
            assert!(err.contains("duskrouter.loadBalanceProfile"), "error names field: {err}");
            assert!(save_atomic(dir.path(), &bad.to_string()).is_err());
            assert!(store.save_text(&bad.to_string()).is_err(), "validated write rejects bad profile");
        }
        assert_eq!(store.snapshot().duskrouter.load_balance_profile, "failover");
    }

    #[test]
    fn force_zdr_config_parses_and_validates() {
        // Default TRUE when absent (global privacy floor).
        let def = build_runtime("{}").unwrap();
        assert!(def.duskrouter.force_zdr, "forceZdr defaults true");
        assert!(validate_duskrouter(&def).is_ok());

        let off = build_runtime(r#"{"duskrouter":{"forceZdr":false}}"#).unwrap();
        assert!(!off.duskrouter.force_zdr, "explicit false parses");
        assert!(validate_duskrouter(&off).is_ok());

        let on = build_runtime(r#"{"duskrouter":{"forceZdr":true}}"#).unwrap();
        assert!(on.duskrouter.force_zdr);
        assert!(validate_duskrouter(&on).is_ok());

        // Non-boolean rejected, naming the field.
        for bad in [r#"{"duskrouter":{"forceZdr":"yes"}}"#, r#"{"duskrouter":{"forceZdr":1}}"#] {
            let cfg = build_runtime(bad).unwrap();
            let err = validate_duskrouter(&cfg).expect_err("non-bool forceZdr rejected");
            assert!(err.contains("duskrouter.forceZdr"), "error names field: {err}");
        }
    }

    #[test]
    fn advertisement_config_absent_vs_empty_and_predicates() {
        use std::collections::HashSet;

        // Absent key: everything advertised.
        let doc = json!({});
        assert_eq!(advertised_provider_ids(&doc), None);
        assert!(provider_advertised(&doc, "ore"));
        assert!(direct_row_advertised(&doc, "ore", "m"));
        assert!(gui_row_advertised(
            &doc,
            "muse-ember-1.1",
            &["opencode-go".into(), "opendesign".into()]
        ));

        // Explicit empty list: nothing advertised.
        let doc = json!({"duskrouter": {"advertisedProviders": []}});
        assert_eq!(advertised_provider_ids(&doc), Some(HashSet::new()));
        assert!(!provider_advertised(&doc, "ore"));
        assert!(!direct_row_advertised(&doc, "ore", "m"));

        // Explicit allowlist + per-model overrides.
        let doc = json!({"duskrouter": {
            "advertisedProviders": ["opencode-go"],
            "advertisedModels": {"ore/special": true, "muse-ember-1.1": false}
        }});
        assert!(provider_advertised(&doc, "opencode-go"));
        assert!(!provider_advertised(&doc, "ore"));
        assert!(direct_row_advertised(&doc, "ore", "special"));
        assert!(!direct_row_advertised(&doc, "ore", "other"));
        assert!(!gui_row_advertised(&doc, "muse-ember-1.1", &["opencode-go".into()]));
        assert_eq!(
            advertised_model_override(&doc, "muse-ember-1.1"),
            Some(false)
        );

        // Malformed (present, non-array) advertisedProviders fails
        // closed: present-but-unreadable advertises none, never all.
        let doc = json!({"duskrouter": {"advertisedProviders": "all"}});
        assert_eq!(advertised_provider_ids(&doc), Some(HashSet::new()));
        assert!(!provider_advertised(&doc, "ore"));
        assert!(!direct_row_advertised(&doc, "ore", "m"));
        // Null still means absent (all advertised); a per-model true
        // override still wins over the fail-closed provider set.
        let doc = json!({"duskrouter": {"advertisedProviders": null}});
        assert_eq!(advertised_provider_ids(&doc), None);
        let doc = json!({"duskrouter": {
            "advertisedProviders": "all",
            "advertisedModels": {"ore/special": true}
        }});
        assert!(direct_row_advertised(&doc, "ore", "special"));
        assert!(!direct_row_advertised(&doc, "ore", "other"));
    }

    #[test]
    fn advertisement_gui_row_key_normalizes_to_direct_ref() {
        let doc = json!({"duskrouter":{"advertisedModels":{"ore/deepseek/x":false,"opencode-go/special":true}}});
        assert_eq!(
            advertised_model_override(&doc, "m:ore:deepseek/x"),
            Some(false)
        );
        assert!(!direct_row_advertised(&doc, "ore", "deepseek/x"));
        assert!(!gui_row_advertised(&doc, "m:ore:deepseek/x", &["ore".into()]));
        assert_eq!(
            advertised_model_override(&doc, "m:opencode-go:special"),
            Some(true)
        );
        assert!(gui_row_advertised(
            &doc,
            "m:opencode-go:special",
            &["opencode-go".into()]
        ));
        // Bare grouped key still resolves verbatim.
        let doc =
            json!({"duskrouter":{"advertisedModels":{"muse-ember-1.1":false}}});
        assert_eq!(
            advertised_model_override(&doc, "muse-ember-1.1"),
            Some(false)
        );

        // Validation: good shapes pass; bad shapes fail naming the field.
        let cfg = build_runtime(
            r#"{"duskrouter":{"advertisedProviders":["a"],"advertisedModels":{"a/b":false}}}"#,
        )
        .unwrap();
        assert!(validate_duskrouter(&cfg).is_ok());
        for bad in [
            r#"{"duskrouter":{"advertisedProviders":[1]}}"#,
            r#"{"duskrouter":{"advertisedProviders":["a",2]}}"#,
            r#"{"duskrouter":{"advertisedProviders":"a"}}"#,
            r#"{"duskrouter":{"advertisedModels":{"a/b":"yes"}}}"#,
            r#"{"duskrouter":{"advertisedModels":{"a/b":1}}}"#,
            r#"{"duskrouter":{"advertisedModels":["a/b"]}}"#,
        ] {
            let cfg = build_runtime(bad).unwrap();
            assert!(
                validate_duskrouter(&cfg).is_err(),
                "bad advertisement shape must fail: {bad}"
            );
        }
    }

    #[test]
    fn context_cap_config_parses_and_validates() {
        // Defaults: cap 400_000, disabled.
        let def = build_runtime("{}").unwrap();
        assert_eq!(def.duskrouter.context_cap, 400_000, "contextCap defaults 400000");
        assert!(!def.duskrouter.context_cap_enabled, "contextCapEnabled defaults false");
        assert!(validate_duskrouter(&def).is_ok());

        let on = build_runtime(r#"{"duskrouter":{"contextCap":200000,"contextCapEnabled":true}}"#).unwrap();
        assert_eq!(on.duskrouter.context_cap, 200_000, "explicit contextCap parses");
        assert!(on.duskrouter.context_cap_enabled, "explicit contextCapEnabled parses");
        assert!(validate_duskrouter(&on).is_ok());

        // Non-boolean enabled rejected, naming the field.
        let cfg = build_runtime(r#"{"duskrouter":{"contextCapEnabled":"yes"}}"#).unwrap();
        let err = validate_duskrouter(&cfg).expect_err("non-bool contextCapEnabled rejected");
        assert!(err.contains("duskrouter.contextCapEnabled"), "error names field: {err}");

        // Bad cap rejected even when disabled, naming the field.
        for bad in [
            r#"{"duskrouter":{"contextCap":0}}"#,
            r#"{"duskrouter":{"contextCap":-5}}"#,
            r#"{"duskrouter":{"contextCap":"400k"}}"#,
            r#"{"duskrouter":{"contextCap":20000000}}"#,
        ] {
            let cfg = build_runtime(bad).unwrap();
            let err = validate_duskrouter(&cfg).expect_err("bad contextCap rejected");
            assert!(err.contains("duskrouter.contextCap"), "error names field: {err}");
        }
    }

    #[test]
    fn context_window_config_shape_validates() {
        // Absent and valid shapes pass the raw-shape gate.
        for ok in [
            "{}",
            r#"{"auto":{"contextWindow":100000}}"#,
            r#"{"auto":{"contextWindow":0}}"#,
            r#"{"auto":{"context_window":5000}}"#,
            r#"{"auto":{"routers":{"x":{"contextWindow":200000}}}}"#,
            r#"{"auto":{"routers":{"x":{"context_window":1024}}}}"#,
        ] {
            assert!(build_runtime(ok).is_ok(), "valid contextWindow accepted: {ok}");
        }

        // Bad shapes rejected at build_runtime, naming the exact path.
        let err = build_runtime(r#"{"auto":{"routers":{"x":{"contextWindow":-1}}}}"#)
            .expect_err("negative router contextWindow rejected");
        assert!(err.contains("auto.routers.x.contextWindow"), "error names path: {err}");

        // Legacy numeric out-of-range values clamp rather than block load.
        let cfg = build_runtime(r#"{"auto":{"contextWindow":512}}"#).expect("sub-1024 clamped");
        assert_eq!(cfg.merged.pointer("/auto/contextWindow"), Some(&json!(1024)));
        let cfg = build_runtime(r#"{"auto":{"routers":{"x":{"contextWindow":20000000}}}}"#)
            .expect("oversized router contextWindow clamped");
        assert_eq!(cfg.merged.pointer("/auto/routers/x/contextWindow"), Some(&json!(10_000_000)));

        let err = build_runtime(r#"{"auto":{"contextWindow":"big"}}"#)
            .expect_err("string auto contextWindow rejected");
        assert!(err.contains("auto.contextWindow"), "error names path: {err}");
    }

    #[test]
    fn lane_cap_cooldown_and_failover_shape_validate() {
        let good = r#"{"duskrouter":{"localLaneCap":2,"maxFailoverAttempts":4,
            "models":{"conn/m":{"laneCap":3}},
            "connections":{"c":{"models":{"m":{"laneCap":1}}}}},
            "auto":{"cooldownMs":240000,"maxFailoverAttempts":3,
            "routers":{"r":{"cooldownMs":120000,"maxFailoverAttempts":2}}}}"#;
        let cfg = build_runtime(good).expect("numeric fields accepted");
        assert!(validate_duskrouter(&cfg).is_ok(), "{:?}", validate_duskrouter(&cfg));

        for (doc, needle) in [
            (r#"{"duskrouter":{"localLaneCap":"2"}}"#, "duskrouter.localLaneCap"),
            (r#"{"duskrouter":{"localLaneCap":-1}}"#, "duskrouter.localLaneCap"),
            (r#"{"duskrouter":{"models":{"conn/m":{"laneCap":"2"}}}}"#, "duskrouter.models.conn/m.laneCap"),
            (r#"{"duskrouter":{"connections":{"c":{"models":{"m":{"laneCap":-2}}}}}}"#, "duskrouter.connections.c.models.m.laneCap"),
            (r#"{"auto":{"cooldownMs":"240000"}}"#, "auto.cooldownMs"),
            (r#"{"auto":{"routers":{"r":{"cooldownMs":-5}}}}"#, "auto.routers.r.cooldownMs"),
            (r#"{"auto":{"routers":{"r":{"maxFailoverAttempts":"3"}}}}"#, "auto.routers.r.maxFailoverAttempts"),
            (r#"{"auto":{"routers":{"r":{"maxFailoverAttempts":-1}}}}"#, "auto.routers.r.maxFailoverAttempts"),
            (r#"{"duskrouter":{"maxFailoverAttempts":"4"}}"#, "duskrouter.maxFailoverAttempts"),
        ] {
            let err = build_runtime(doc).expect_err("bad numeric shape rejected");
            assert!(err.contains(needle), "error names path {needle}: {err}");
        }
    }

    #[test]
    fn connection_enabled_flag_validates_and_defaults_true() {
        assert!(connection_enabled(&json!({})));
        assert!(connection_enabled(&json!({"enabled": true})));
        assert!(!connection_enabled(&json!({"enabled": false})));
        // A disabled connection still parses/validates (secrets kept).
        let ok = r#"{"duskrouter":{"connections":{"go":{"type":"opencode-go","enabled":false,"baseUrl":"https://opencode.ai/inference/go"}}}}"#;
        let cfg = build_runtime(ok).expect("disabled connection accepted");
        let err = validate_duskrouter(&cfg).expect("disabled connection validates");
        let _ = err;
        let bad = r#"{"duskrouter":{"connections":{"go":{"type":"opencode-go","enabled":"no"}}}}"#;
        let cfg = build_runtime(bad).expect("bad shape reaches validate");
        let err = validate_duskrouter(&cfg).expect_err("non-boolean enabled rejected");
        assert!(err.contains("duskrouter.connections.go.enabled"), "names field: {err}");
    }

    #[test]
    fn auto_include_free_connections_option_parses_defaults_false_and_validates() {
        // Absent -> false.
        let absent = json!({"duskrouter": {"connections": {"opencode-go": {"type": "opencode-go"}}}});
        assert!(!connection_auto_include_free(&absent["duskrouter"]["connections"]["opencode-go"]));
        assert!(!connection_auto_include_free(&json!({})));
        // autoIncludeFree: true parses through build_runtime and validates.
        let on = r#"{"duskrouter":{"connections":{"opencode-go":{"type":"opencode-go","autoIncludeFree":true}}}}"#;
        let cfg = build_runtime(on).expect("autoIncludeFree config parses");
        let conn = &cfg.duskrouter.connections["opencode-go"];
        assert!(connection_auto_include_free(conn));
        validate_duskrouter(&cfg).expect("autoIncludeFree validates");
        // Non-boolean shape is rejected naming the field.
        let bad = r#"{"duskrouter":{"connections":{"opencode-go":{"type":"opencode-go","autoIncludeFree":"yes"}}}}"#;
        let cfg = build_runtime(bad).expect("bad shape reaches validate");
        let err = validate_duskrouter(&cfg).expect_err("non-boolean autoIncludeFree rejected");
        assert!(
            err.contains("duskrouter.connections.opencode-go.autoIncludeFree"),
            "names field: {err}"
        );
    }

    #[test]
    fn funded_connection_option_defaults_false_and_validates() {
        let absent = json!({"duskrouter": {"connections": {"zen1": {"type": "opencode-zen"}}}});
        assert!(!crate::connections::connection_funded(&absent["duskrouter"]["connections"]["zen1"]));
        let on = r#"{"duskrouter":{"connections":{"zen1":{"type":"opencode-zen","funded":true}}}}"#;
        let cfg = build_runtime(on).expect("funded config parses");
        validate_duskrouter(&cfg).expect("funded validates");
        // Non-boolean shape is rejected naming the field.
        let bad = r#"{"duskrouter":{"connections":{"zen1":{"type":"opencode-zen","funded":"yes"}}}}"#;
        let cfg = build_runtime(bad).expect("bad shape reaches validate");
        let err = validate_duskrouter(&cfg).expect_err("non-boolean funded rejected");
        assert!(
            err.contains("duskrouter.connections.zen1.funded"),
            "names field: {err}"
        );
    }

    #[test]
    fn jev_fallback_tier_config_parses_and_validates() {
        // Default is Medium (judge outage never falls to Simple).
        let def = build_runtime("{}").unwrap();
        assert_eq!(def.duskrouter.jev_fallback_tier, "Medium");
        assert!(validate_duskrouter(&def).is_ok());

        for t in ["Simple", "Medium", "Complex", "Maximum"] {
            let mut doc = sample();
            doc["duskrouter"]["jevFallbackTier"] = json!(t);
            let cfg = build_runtime(&doc.to_string()).unwrap();
            assert_eq!(cfg.duskrouter.jev_fallback_tier, t);
            assert!(validate_duskrouter(&cfg).is_ok(), "{t} must validate");
        }

        // Unknown string and non-string both fail naming the field, and
        // never overwrite last-good on save.
        let dir = tempfile::tempdir().unwrap();
        let mut good = sample();
        good["duskrouter"]["jevFallbackTier"] = json!("Complex");
        save_atomic(dir.path(), &good.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();

        for bad_val in [json!("Huge"), json!(5)] {
            let minimal = json!({"duskrouter": {"jevFallbackTier": bad_val}});
            let mcfg = build_runtime(&minimal.to_string()).unwrap();
            assert!(validate_duskrouter(&mcfg).is_err());

            let mut bad = good.clone();
            bad["duskrouter"]["jevFallbackTier"] = bad_val;
            let cfg = build_runtime(&bad.to_string()).unwrap();
            let err = validate_duskrouter(&cfg).expect_err("bad fallback tier rejected");
            assert!(err.contains("duskrouter.jevFallbackTier"), "error names field: {err}");
            assert!(save_atomic(dir.path(), &bad.to_string()).is_err());
            assert!(store.save_text(&bad.to_string()).is_err(), "validated write rejects bad fallback tier");
        }
        assert_eq!(store.snapshot().duskrouter.jev_fallback_tier, "Complex");
    }

    #[test]
    fn jev_fallbacks_parse_and_defaults() {
        // Absent/null/empty all parse to empty; default settings empty.
        assert!(parse_jev_fallbacks(None).unwrap().is_empty());
        assert!(parse_jev_fallbacks(Some(&Value::Null)).unwrap().is_empty());
        assert!(parse_jev_fallbacks(Some(&json!([]))).unwrap().is_empty());
        assert!(DuskRouterSettings::default().jev_fallbacks.is_empty());
        assert_eq!(MAX_JEV_FALLBACKS, 8);

        // Conforming entries: values trimmed; name optional (absent -> "").
        let raw = json!([
            {"provider": "local-judge", "model": "  lab-judge  ", "name": "  Local  "},
            {"provider": "openrouter", "model": "org/claude"},
            {"provider": "opencode-zen", "model": "m", "name": null},
        ]);
        let parsed = parse_jev_fallbacks(Some(&raw)).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0], JevFallback { provider: "local-judge".into(), model: "lab-judge".into(), name: "Local".into(), reasoning: String::new() });
        assert_eq!(parsed[1], JevFallback { provider: "openrouter".into(), model: "org/claude".into(), name: String::new(), reasoning: String::new() });
        assert_eq!(parsed[2].name, "");

        // Settings extraction fills the field; sibling duskrouter keys parse too.
        let doc = json!({"duskrouter": {
            "jevProvider": "shim",
            "jevFallbacks": [{"provider": "openrouter", "model": "org/claude", "name": "Backup"}]
        }});
        let cfg = build_runtime(&doc.to_string()).unwrap();
        assert_eq!(cfg.duskrouter.jev_fallbacks, vec![JevFallback {
            provider: "openrouter".into(),
            model: "org/claude".into(),
            name: "Backup".into(),
            reasoning: String::new(),
        }]);
        assert_eq!(cfg.duskrouter.jev_provider, "shim");
        assert!(validate_duskrouter(&cfg).is_ok());
        // Absent key keeps the empty default on a built runtime config.
        let plain = build_runtime("{}").unwrap();
        assert!(plain.duskrouter.jev_fallbacks.is_empty());
    }

    #[test]
    fn jev_fallbacks_reject_bad_shapes() {
        let bads: Vec<Value> = vec![
            json!("not-an-array"),
            json!({"provider": "openrouter", "model": "m"}),
            json!(5),
            json!(["bare-string-entry"]),
            json!([{"model": "m"}]),                                  // provider missing
            json!([{"provider": 5, "model": "m"}]),                   // provider non-string
            json!([{"provider": "OpenRouter", "model": "m"}]),        // case must match exactly
            json!([{"provider": " openrouter ", "model": "m"}]),      // spaces must match exactly
            json!([{"provider": "shim", "model": "m"}]),              // not a fallback provider
            json!([{"provider": "openrouter"}]),                      // model missing
            json!([{"provider": "openrouter", "model": 5}]),          // model non-string
            json!([{"provider": "openrouter", "model": "  "}]),       // model blank after trim
            json!([{"provider": "openrouter", "model": "a#b"}]),      // '#' (variant sep) forbidden
            json!([{"provider": "openrouter", "model": "x".repeat(201)}]),
            json!([{"provider": "openrouter", "model": "m", "name": 5}]),
            json!([{"provider": "openrouter", "model": "m", "name": "n".repeat(81)}]),
            json!([{"provider": "openrouter", "model": "m", "name": format!("  {}", "n".repeat(81))}]),
            json!([{"provider": "openrouter", "model": "m", "extra": true}]),
            // I3: reasoning allowlist — bad value, non-string, and the
            // `minimal` variant (not in the allowlist) all reject.
            json!([{"provider": "openrouter", "model": "m", "reasoning": "ultra"}]),
            json!([{"provider": "openrouter", "model": "m", "reasoning": "minimal"}]),
            json!([{"provider": "openrouter", "model": "m", "reasoning": 5}]),
        ];
        for bad in &bads {
            let err = parse_jev_fallbacks(Some(bad))
                .expect_err(&format!("bad shape must be rejected: {bad}"));
            assert!(err.starts_with("duskrouter.jevFallbacks:"), "error names field first: {err}");
        }
        // Over the 8-entry cap, including a minimal-valid ninth entry.
        let nine: Vec<Value> = (0..9)
            .map(|i| json!({"provider": "openrouter", "model": format!("m{i}")}))
            .collect();
        let err = parse_jev_fallbacks(Some(&Value::Array(nine)))
            .expect_err("9 entries rejected");
        assert!(err.starts_with("duskrouter.jevFallbacks:"), "cap error names field first: {err}");
        // The cap is on entries, so the first eight alone pass.
        let eight: Vec<Value> = (0..8)
            .map(|i| json!({"provider": "openrouter", "model": format!("m{i}")}))
            .collect();
        assert_eq!(parse_jev_fallbacks(Some(&Value::Array(eight))).unwrap().len(), 8);
        // I3: reasoning accepts the allowlist (case-insensitive,
        // normalized lowercase); absent/null -> "".
        let with_reasoning = json!([
            {"provider": "openrouter", "model": "org/claude", "reasoning": "HIGH"},
            {"provider": "opencode-zen", "model": "m", "reasoning": null},
            {"provider": "local-judge", "model": "lab", "reasoning": "xhigh"},
        ]);
        let parsed_r = parse_jev_fallbacks(Some(&with_reasoning)).unwrap();
        assert_eq!(parsed_r[0].reasoning, "high", "reasoning normalized lowercase");
        assert_eq!(parsed_r[1].reasoning, "", "null reasoning -> empty");
        assert_eq!(parsed_r[2].reasoning, "xhigh");

        // Bounds are inclusive at the limit.
        let at_limit = json!([{"provider": "openrouter", "model": "x".repeat(200), "name": "n".repeat(80)}]);
        assert!(parse_jev_fallbacks(Some(&at_limit)).is_ok(), "200/80 at-limit must pass");

        // Validator wiring: build_runtime tolerates bad raw (parse keeps the
        // typed field empty), validate_duskrouter rejects naming the field.
        let doc = json!({"duskrouter": {"jevFallbacks": [{"provider": "bogus", "model": "m"}]}});
        let cfg = build_runtime(&doc.to_string()).unwrap();
        let err = validate_duskrouter(&cfg).expect_err("bad provider rejected by validator");
        assert!(err.contains("duskrouter.jevFallbacks"), "validator error names field: {err}");
        let doc = json!({"duskrouter": {"jevFallbacks": "nope"}});
        let cfg = build_runtime(&doc.to_string()).unwrap();
        assert!(validate_duskrouter(&cfg).is_err(), "non-array rejected by validator");
    }

    #[test]
    fn seed_router_refs_do_not_block_save_with_partial_connections() {
        // First-run user has configured ONLY custom-gw (non-empty connections map);
        // seeded named routers also reference opencode-go (built-in), which
        // stays valid/ineligible until configured.
        let mut doc = json!({
            "version": 1,
            "duskrouter": {
                "connections": {
                    "custom-gw": {"type": "custom", "baseUrl": "http://127.0.0.1:9000/v1"}
                }
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["custom-gw/claude-haiku-5-5"],
                    "MEDIUM": ["custom-gw/claude-sonnet-5-6"],
                    "COMPLEX": ["custom-gw/claude-sonnet-5-6"],
                    "REASONING": ["custom-gw/claude-opus-5-6"]
                },
                "routers": default_seed_routers()
            }
        });
        let cfg = build_runtime(&doc.to_string()).unwrap();
        validate_duskrouter(&cfg).expect("built-in seed refs must not block partial-connection save");

        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &doc.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        store.save_text(&doc.to_string()).expect("router save persists seed routers");
        let saved = store.snapshot();
        assert!(saved.merged.pointer("/auto/routers/lead-agent-router").is_some());
        assert_eq!(saved.duskrouter.connections.len(), 1);

        // Arbitrary unknown providers and near-miss lookalikes still hard-fail.
        for bad_provider in ["mystery-provider", "local2", "opencode-zen", "claude-bridge-alt"] {
            let mut bad = doc.clone();
            bad["auto"]["routers"]["lead-agent-router"]["tiers"]["SIMPLE"] =
                json!(["custom-gw/claude-haiku-5-5", format!("{bad_provider}/model-x")]);
            let bad_cfg = build_runtime(&bad.to_string()).unwrap();
            let err = validate_duskrouter(&bad_cfg).expect_err("unknown provider still rejected");
            assert!(err.contains(bad_provider), "error names provider {bad_provider}: {err}");
            assert!(store.save_text(&bad.to_string()).is_err(), "save_text rejects {bad_provider}");
        }
        // Untouched good config still saves after rejected attempts.
        assert!(store.save_text(&doc.to_string()).is_ok());
        doc["auto"]["routers"] = json!({});
        assert!(validate_duskrouter(&build_runtime(&doc.to_string()).unwrap()).is_ok());
    }

    #[test]
    fn jev_provider_openrouter_defaults_and_validation() {
        // Default: shim (local TorchCast), unchanged legacy behavior.
        let def = build_runtime("{}").unwrap();
        assert_eq!(def.duskrouter.jev_provider, "shim");
        assert_eq!(def.duskrouter.jev_url, "http://127.0.0.1:8013/v1/systemone");
        assert_eq!(def.duskrouter.jev_model, "torchcast-decision-4b-v1.3");
        assert_eq!(def.duskrouter.jev_max_in_flight, 4, "default judge concurrency");
        assert!(validate_duskrouter(&def).is_ok());

        // jevProvider=openrouter with no explicit url/model: OpenRouter
        // base + pinned canonical pplx-decider slug.
        let doc = json!({"duskrouter": {"jevProvider": "openrouter"}});
        let cfg = build_runtime(&doc.to_string()).unwrap();
        assert_eq!(cfg.duskrouter.jev_provider, "openrouter");
        assert_eq!(cfg.duskrouter.jev_url, "https://openrouter.ai/api/v1");
        assert_eq!(
            cfg.duskrouter.jev_model,
            "perplexity/pplx-decider-v1.3-20261112"
        );
        assert!(validate_duskrouter(&cfg).is_ok());
        // Effective endpoint is the Decisions path on that base.
        assert_eq!(
            cfg.duskrouter.jev_endpoint_url(),
            "https://openrouter.ai/api/v1/decisions"
        );

        // Explicit url/model win over OpenRouter defaults.
        let doc = json!({"duskrouter": {
            "jevProvider": "openrouter",
            "jevUrl": "https://openrouter.ai/api/v1/decisions",
            "jevModel": "typesafe/jev-1.16-20261216"
        }});
        let cfg = build_runtime(&doc.to_string()).unwrap();
        assert_eq!(cfg.duskrouter.jev_url, "https://openrouter.ai/api/v1/decisions");
        assert_eq!(cfg.duskrouter.jev_model, "typesafe/jev-1.16-20261216");
        assert_eq!(
            cfg.duskrouter.jev_endpoint_url(),
            "https://openrouter.ai/api/v1/decisions"
        );

        // Unknown / non-string provider rejected, naming the field,
        // and save_text keeps last-good.
        for bad in [json!("perplexity"), json!(5)] {
            let doc = json!({"duskrouter": {"jevProvider": bad}});
            let cfg = build_runtime(&doc.to_string()).unwrap();
            let err = validate_duskrouter(&cfg).expect_err("bad jevProvider rejected");
            assert!(err.contains("duskrouter.jevProvider"), "error names field: {err}");
        }
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &json!({"duskrouter": {"jevProvider": "shim"}}).to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        assert!(store
            .save_text(&json!({"duskrouter": {"jevProvider": "bogus"}}).to_string())
            .is_err());
        assert_eq!(store.snapshot().duskrouter.jev_provider, "shim");
    }

    #[test]
    fn local_judge_url_parses_and_validates() {
        // Absent: defaults to the neutral loopback judge endpoint.
        let def = build_runtime("{}").unwrap();
        assert_eq!(def.duskrouter.local_judge_url, crate::jev::DEFAULT_JEV_URL);
        // Parsed from config JSON; a LAN address passes validation.
        let doc = json!({"duskrouter": {
            "jevProvider": "openrouter",
            "localJudgeUrl": "http://192.168.1.30:8013/v1/systemone",
        }});
        let cfg = build_runtime(&doc.to_string()).unwrap();
        assert_eq!(
            cfg.duskrouter.local_judge_url,
            "http://192.168.1.30:8013/v1/systemone"
        );
        assert!(validate_duskrouter(&cfg).is_ok(), "LAN localJudgeUrl passes");
        // Public host rejected without allowRemoteJev, naming the field.
        let public = json!({"duskrouter": {
            "jevProvider": "openrouter",
            "localJudgeUrl": "http://8.8.8.8:8013/v1/systemone",
            "allowRemoteJev": false,
        }});
        let err = validate_duskrouter(&build_runtime(&public.to_string()).unwrap())
            .expect_err("public localJudgeUrl rejected without allowRemoteJev");
        assert!(err.contains("duskrouter.localJudgeUrl"), "names field: {err}");
        // Non-string (non-null) rejected by name.
        let bad = json!({"duskrouter": {"localJudgeUrl": 5}});
        let err = validate_duskrouter(&build_runtime(&bad.to_string()).unwrap())
            .expect_err("non-string localJudgeUrl rejected");
        assert!(err.contains("duskrouter.localJudgeUrl"), "names field: {err}");
    }

    #[test]
    fn jev_provider_custom_label_and_validation() {
        // Generic custom judge: jevUrl is the full endpoint verbatim,
        // jevName is a display label, jevKey optional (stored in
        // secrets via api.rs jev_api_key_for, never trusted from config
        // text here beyond presence).
        let doc = json!({"duskrouter": {
            "jevProvider": "custom",
            "jevName": "lab-judge",
            "jevUrl": "http://192.168.1.10:9000/v1/systemone",
            "jevModel": "my-decider-1"
        }});
        let cfg = build_runtime(&doc.to_string()).unwrap();
        assert_eq!(cfg.duskrouter.jev_provider, "custom");
        assert_eq!(cfg.duskrouter.jev_name, "lab-judge");
        assert_eq!(cfg.duskrouter.jev_url, "http://192.168.1.10:9000/v1/systemone");
        assert_eq!(cfg.duskrouter.jev_model, "my-decider-1");
        assert_eq!(
            cfg.duskrouter.jev_endpoint_url(),
            "http://192.168.1.10:9000/v1/systemone",
            "custom jevUrl is the endpoint verbatim"
        );
        assert_eq!(
            cfg.duskrouter.jev_provider_kind(),
            crate::jev::JevProvider::Custom
        );
        assert!(validate_duskrouter(&cfg).is_ok());

        // Custom with no label: name defaults empty (GUI shows model host).
        let doc2 = json!({"duskrouter": {"jevProvider": "custom"}});
        let cfg2 = build_runtime(&doc2.to_string()).unwrap();
        assert_eq!(cfg2.duskrouter.jev_name, "");
        assert!(validate_duskrouter(&cfg2).is_ok());

        // Non-string label rejected, naming the field. Over-long label too.
        let bad = json!({"duskrouter": {"jevProvider": "custom", "jevName": 5}});
        let err = validate_duskrouter(&build_runtime(&bad.to_string()).unwrap())
            .expect_err("non-string jevName rejected");
        assert!(err.contains("duskrouter.jevName"), "error names field: {err}");
        let long = json!({"duskrouter": {"jevProvider": "custom", "jevName": "x".repeat(101)}});
        let err = validate_duskrouter(&build_runtime(&long.to_string()).unwrap())
            .expect_err("over-long jevName rejected");
        assert!(err.contains("duskrouter.jevName"), "error names field: {err}");
    }

    #[test]
    fn per_router_jev_validates_length_and_fallback_tier() {
        // instructions under 10 chars rejected (jevPrompt 10..2000 rule).
        // build_runtime's raw-shape gate fires (before validate_duskrouter).
        let short = json!({"auto": {"routers": {"legal": {"jev": {"instructions": "short"}}}}});
        let err = build_runtime(&short.to_string())
            .expect_err("short per-router instructions rejected");
        assert!(err.contains("auto.routers.legal.jev"), "names jev path: {err}");
        // Bad fallbackTier rejected (same raw-shape gate).
        let bad_tier = json!({"auto": {"routers": {"legal": {"jev": {"fallbackTier": "Bogus"}}}}});
        let err = build_runtime(&bad_tier.to_string())
            .expect_err("bad per-router fallbackTier rejected");
        assert!(err.contains("auto.routers.legal.jev"), "names jev path: {err}");
        // Non-object criteria rejected.
        let bad_crit = json!({"auto": {"routers": {"legal": {"jev": {"criteria": "no"}}}}});
        assert!(build_runtime(&bad_crit.to_string()).is_err());
        // Valid block passes.
        let good = json!({"auto": {"routers": {"legal": {"jev": {
            "instructions": "Judge legal risk first, always carefully.",
            "criteria": {"SIMPLE": "legal simple enough to judge"},
            "fallbackTier": "Complex"
        }}}}});
        assert!(validate_duskrouter(&build_runtime(&good.to_string()).unwrap()).is_ok(),
            "valid per-router jev passes");
    }

    // FIX-D1: PUT /api/config (validate_duskrouter) and on-disk polls
    // (reload → load_dir) reject metadata/link-local baseUrls naming
    // the field; LAN literals pass.
    #[test]
    fn ssrf_gate_rejects_metadata_base_url_on_write_and_reload() {
        // Bad connection baseUrl rejected, naming the field path.
        let bad_conn = json!({"duskrouter": {"connections": {
            "evil": {"type": "openai-compat", "baseUrl": "http://169.254.169.254/latest"},
        }}});
        let err = validate_duskrouter(&build_runtime(&bad_conn.to_string()).unwrap())
            .expect_err("metadata baseUrl rejected on write");
        assert!(err.contains("duskrouter.connections.evil.baseUrl"), "names field: {err}");

        // Bad jevUrl rejected, naming duskrouter.jevUrl.
        let bad_jev = json!({"duskrouter": {"jevUrl": "http://100.100.100.200/v1/systemone"}});
        let err = validate_duskrouter(&build_runtime(&bad_jev.to_string()).unwrap())
            .expect_err("metadata jevUrl rejected on write");
        assert!(err.contains("duskrouter.jevUrl"), "names field: {err}");

        // Good LAN literals pass (custom endpoint + JEV on 192.168.1.10).
        let good = json!({"duskrouter": {
            "connections": {"custom-gw": {"type": "custom", "baseUrl": "http://192.168.1.10:9000/v1"}},
            "jevUrl": "http://192.168.1.10:8013/v1/systemone",
        }});
        assert!(validate_duskrouter(&build_runtime(&good.to_string()).unwrap()).is_ok());

        // Slice A: declared models on custom connections — array or
        // comma/newline string accepted; other shapes rejected by name.
        let declared = json!({"duskrouter": {"connections": {
            "local": {"type": "custom", "baseUrl": "http://192.168.1.10:8765/v1", "models": ["swift-qwen4-35b", "embeddinggemma-2"]},
        }}});
        assert!(validate_duskrouter(&build_runtime(&declared.to_string()).unwrap()).is_ok(), "array declared models pass");
        let declared_str = json!({"duskrouter": {"connections": {
            "local": {"type": "custom", "baseUrl": "http://192.168.1.10:8765/v1", "models": "swift-qwen4-35b, embeddinggemma-2\nllama-3"},
        }}});
        assert!(validate_duskrouter(&build_runtime(&declared_str.to_string()).unwrap()).is_ok(), "string declared models pass");
        let bad_declared = json!({"duskrouter": {"connections": {
            "local": {"type": "custom", "baseUrl": "http://192.168.1.10:8765/v1", "models": 42},
        }}});
        let err = validate_duskrouter(&build_runtime(&bad_declared.to_string()).unwrap())
            .expect_err("scalar declared models rejected");
        assert!(err.contains("duskrouter.connections.local.models"), "names field: {err}");

        // On-disk poll path: reload of a metadata config keeps last-good.
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &good.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("config.json"), bad_conn.to_string()).unwrap();
        assert!(store.reload().is_err(), "polled metadata config rejected");
        let after = store.snapshot();
        assert_eq!(
            after.duskrouter.connections.get("custom-gw")
                .and_then(|c| c.get("baseUrl")).and_then(|v| v.as_str()),
            Some("http://192.168.1.10:9000/v1"),
            "last-good survives rejected poll"
        );
    }

    #[test]
    fn public_jev_url_rejected_at_write_first_load_and_reload_unless_remote_allowed() {
        // Public judge URL + allowRemoteJev=false: rejected at write,
        // naming duskrouter.jevUrl (was: connection-grade check passed).
        let public = json!({"duskrouter": {
            "jevUrl": "https://jev.example.com/v1/systemone",
            "allowRemoteJev": false,
        }});
        let err = validate_duskrouter(&build_runtime(&public.to_string()).unwrap())
            .expect_err("public jevUrl rejected without allowRemoteJev");
        assert!(err.contains("duskrouter.jevUrl"), "names field: {err}");

        // Same URL passes once remote judges are explicitly allowed.
        let allowed = json!({"duskrouter": {
            "jevUrl": "https://jev.example.com/v1/systemone",
            "allowRemoteJev": true,
        }});
        assert!(validate_duskrouter(&build_runtime(&allowed.to_string()).unwrap()).is_ok(),
            "public jevUrl passes with allowRemoteJev=true");

        // OpenRouter provider keeps its public-host waiver.
        let or_doc = json!({"duskrouter": {
            "jevProvider": "openrouter",
            "jevUrl": "https://openrouter.ai/api/v1",
            "allowRemoteJev": false,
        }});
        assert!(validate_duskrouter(&build_runtime(&or_doc.to_string()).unwrap()).is_ok(),
            "OpenRouter public host waived");

        // Write path: save_text refuses the public URL and keeps last-good.
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &allowed.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        assert!(store.save_text(&public.to_string()).is_err(), "save_text refuses public jevUrl");
        assert_eq!(store.snapshot().duskrouter.allow_remote_jev, true);

        // Reload path: a polled public-URL config keeps last-good.
        std::fs::write(dir.path().join("config.json"), public.to_string()).unwrap();
        assert!(store.reload().is_err(), "reload refuses public jevUrl");
        assert_eq!(store.snapshot().duskrouter.jev_url, "https://jev.example.com/v1/systemone");
    }

    #[test]
    fn access_keys_validated_when_present_skipped_when_absent() {
        // Absent = LAN mode: skip.
        assert!(validate_duskrouter(&build_runtime("{}").unwrap()).is_ok());
        // Valid pair passes (bare hostname and https URL both ok).
        for team in ["team.example", "https://team.example"] {
            let doc = json!({"duskrouter": {"accessTeamDomain": team, "accessAud": "test-app-aud"}});
            assert!(validate_duskrouter(&build_runtime(&doc.to_string()).unwrap()).is_ok(),
                "valid team {team} must validate");
        }
        // Empty / wrong-scheme team rejected, naming the field.
        for bad in ["", "  ", "http://team.example", "https://team.example/path"] {
            let doc = json!({"duskrouter": {"accessTeamDomain": bad}});
            let err = validate_duskrouter(&build_runtime(&doc.to_string()).unwrap())
                .expect_err("bad accessTeamDomain rejected");
            assert!(err.contains("duskrouter.accessTeamDomain"), "names field: {err}");
        }
        // Non-string team rejected.
        let doc = json!({"duskrouter": {"accessTeamDomain": 42}});
        let err = validate_duskrouter(&build_runtime(&doc.to_string()).unwrap())
            .expect_err("non-string accessTeamDomain rejected");
        assert!(err.contains("duskrouter.accessTeamDomain"), "names field: {err}");
        // Empty / non-string AUD rejected; any non-empty token passes.
        for bad in [
            json!({"duskrouter": {"accessAud": ""}}),
            json!({"duskrouter": {"accessAud": "  "}}),
            json!({"duskrouter": {"accessAud": 42}}),
        ] {
            let err = validate_duskrouter(&build_runtime(&bad.to_string()).unwrap())
                .expect_err("bad accessAud rejected");
            assert!(err.contains("duskrouter.accessAud"), "names field: {err}");
        }
        let doc = json!({"duskrouter": {"accessAud": "550e8400-e29b-41d4-a716-446655440000"}});
        assert!(validate_duskrouter(&build_runtime(&doc.to_string()).unwrap()).is_ok());
    }

    #[test]
    fn seed_routers_ladders_are_valid_distinct_and_reasoning_max() {
        let routers = default_seed_routers();
        for router in ["lead-agent-router", "sub-agent-router"] {
            let mut ladders: Vec<Vec<String>> = Vec::new();
            for tier in TIER_NAMES {
                let ladder_val = &routers[router]["tiers"][tier];
                let refs: Vec<&str> = ladder_val
                    .as_array()
                    .unwrap_or_else(|| panic!("{router}.{tier} must be an array"))
                    .iter()
                    .map(|v| v.as_str().expect("seed ref must be a string"))
                    .collect();
                assert!(!refs.is_empty(), "{router}.{tier} must be non-empty");
                assert!(refs.len() <= 7, "{router}.{tier} has {} refs, max 7", refs.len());
                for r in &refs {
                    let parsed = autorouter_core_impl::parse_ref(r)
                        .unwrap_or_else(|e| panic!("{router}.{tier} ref {r:?} must parse: {e}"));
                    // Built-in seed providers from the user-specified
                    // ladders; parse must succeed and provider non-empty.
                    assert!(
                        matches!(
                            parsed.provider.as_str(),
                            "local"
                                | "claude-bridge"
                                | "opencode-go"
                                | "opencode"
                        ),
                        "{router}.{tier} ref {r:?} provider must be a built-in seed provider"
                    );
                    if tier == "REASONING" {
                        assert_eq!(
                            parsed.variant.as_deref(),
                            Some("max"),
                            "{router}.REASONING ref {r:?} must carry #max variant, got {:?}",
                            parsed.variant
                        );
                    }
                }
                ladders.push(refs.iter().map(|s| s.to_string()).collect());
            }
            for i in 0..ladders.len() {
                for j in (i + 1)..ladders.len() {
                    assert_ne!(
                        ladders[i], ladders[j],
                        "{router} tiers {} and {} must be pairwise distinct",
                        TIER_NAMES[i], TIER_NAMES[j]
                    );
                }
            }
        }
        // Exact user-specified ladders (REASONING = user-facing "Maximum").
        let expected: [(&str, &str, &[&str]); 8] = [
            (
                "lead-agent-router",
                "SIMPLE",
                &[
                    "local/swift-qwen4-35b#xhigh",
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "opencode-go/glm-5.3-flash#high",
                    "claude-bridge/claude-haiku-5-5#xhigh",
                ],
            ),
            (
                "lead-agent-router",
                "MEDIUM",
                &[
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "claude-bridge/claude-sonnet-5-6#high",
                    "opencode-go/kimi-k3.2-flash#high",
                ],
            ),
            (
                "lead-agent-router",
                "COMPLEX",
                &[
                    "claude-bridge/claude-sonnet-5-6#xhigh",
                    "claude-bridge/claude-opus-5-6#medium",
                    "opencode-go/kimi-k3.2-flash#max",
                ],
            ),
            (
                "lead-agent-router",
                "REASONING",
                &[
                    "claude-bridge/claude-opus-5-6#max",
                    "opencode-go/kimi-k3.2-flash#max",
                    "opencode-go/minimax-m4#max",
                ],
            ),
            (
                "sub-agent-router",
                "SIMPLE",
                &[
                    "opencode/muse-ember-1.1-free#xhigh",
                    "opencode/deepseek-v4.1-flash-free#max",
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/hy4-flash#high",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "claude-bridge/claude-haiku-5-5#high",
                ],
            ),
            (
                "sub-agent-router",
                "MEDIUM",
                &[
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "opencode-go/hy4-flash#high",
                    "claude-bridge/claude-haiku-5-5#high",
                ],
            ),
            (
                "sub-agent-router",
                "COMPLEX",
                &[
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/kimi-k3.2-flash#max",
                    "claude-bridge/claude-sonnet-5-6#high",
                ],
            ),
            (
                "sub-agent-router",
                "REASONING",
                &[
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/kimi-k3.2-flash#max",
                    "claude-bridge/claude-opus-5-6#max",
                ],
            ),
        ];
        for (router, tier, want) in expected {
            let got: Vec<&str> = routers[router]["tiers"][tier]
                .as_array()
                .unwrap_or_else(|| panic!("{router}.{tier} must be an array"))
                .iter()
                .map(|v| v.as_str().expect("seed ref must be a string"))
                .collect();
            assert_eq!(got, want, "{router}.{tier} exact seed ladder");
        }
    }

    #[test]
    fn blank_string_jev_wording_loads_as_absent() {
        let text = r#"{"duskrouter":{"jevStruggle":{"instructions":"","criteriaTrue":"  "},"jevQuality":{"instructions":""}},"auto":{"jev":{"instructions":""},"routers":{"lead":{"jev":{"criteria":{"SIMPLE":""}}}}}}"#;
        let rt = build_runtime(text).expect("blank-string jev wording must load");
        assert_eq!(rt.duskrouter.jev_struggle.as_ref().map(|w| w.instructions()), Some(crate::jev::STRUGGLE_INSTRUCTIONS), "blank struggle falls back to default");
        assert!(validate_jev_shape(text).is_ok());
    }

    // SEC2 B1/B2: converged write gate in `save_atomic`/`save_text`.
    // A known provider-key literal in a non-`sk-` shape planted under
    // an innocent field is refused; a secret-NAMED field is stripped
    // so it never reaches disk. `secrets.json` is written directly in
    // legacy plaintext shape (`load_secrets_file` reads it as-is) so
    // the gate sees the same known-key set the API layer does.
    fn write_known_key(dir: &Path, key: &str) {
        let blob = json!({"providerKeys": {"acme": key}});
        std::fs::write(
            dir.join("secrets.json"),
            serde_json::to_string_pretty(&blob).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn save_text_refuses_known_non_sk_literal_under_innocent_field() {
        let dir = tempfile::tempdir().unwrap();
        let known = "AIza-bridge-secret-1234567890";
        write_known_key(dir.path(), known);
        let mut doc = sample();
        doc["duskrouter"]["note"] = json!(format!("see {known} inside"));
        let store = ConfigStore::open(dir.path()).unwrap();
        let err = store
            .save_text(&serde_json::to_string_pretty(&doc).unwrap())
            .expect_err("known literal under innocent field must be refused");
        assert!(
            err.contains("known secret"),
            "error names the refusal, never the secret: {err}"
        );
        assert!(!err.contains(known), "error must not leak the secret");
        let on_disk =
            std::fs::read_to_string(dir.path().join("config.json"))
                .unwrap_or_default();
        assert!(
            !on_disk.contains(known),
            "refused secret must never reach config.json"
        );
    }

    #[test]
    fn save_text_allows_short_stored_keys_but_refuses_long_known_literal() {
        let dir = tempfile::tempdir().unwrap();
        let blob = json!({"providerKeys": {"acme": "x", "local": "medium"}});
        std::fs::write(
            dir.path().join("secrets.json"),
            serde_json::to_string_pretty(&blob).unwrap(),
        )
        .unwrap();
        let mut doc = sample();
        doc["duskrouter"]["note"] = json!("the medium example x");
        let store = ConfigStore::open(dir.path()).unwrap();
        store
            .save_text(&serde_json::to_string_pretty(&doc).unwrap())
            .expect("stored keys shorter than 8 chars must not block ordinary saves");

        // A long known key planted under an innocent field is still refused.
        let known = "AIza-bridge-secret-1234567890";
        write_known_key(dir.path(), known);
        let mut doc = sample();
        doc["duskrouter"]["note"] = json!(format!("see {known} inside"));
        let err = store
            .save_text(&serde_json::to_string_pretty(&doc).unwrap())
            .expect_err("known long literal under innocent field must be refused");
        assert!(
            err.contains("known secret"),
            "error names the refusal, never the secret: {err}"
        );
        assert!(!err.contains(known), "error must not leak the secret");
    }

    #[test]
    fn save_atomic_strips_secret_named_fields_before_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut doc = sample();
        doc["duskrouter"]["apiKey"] = json!("planted-value-not-a-known-key");
        doc["duskrouter"]["connections"]["opencode-go"]["client_secret"] =
            json!("planted-value-not-a-known-key");
        save_atomic(dir.path(), &doc.to_string())
            .expect("secret-named fields are stripped, save succeeds");
        let on_disk =
            std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(
            !on_disk.contains("apiKey") && !on_disk.contains("client_secret"),
            "secret-named fields must never reach config.json"
        );
        assert!(
            !on_disk.contains("planted-value-not-a-known-key"),
            "planted value must never reach config.json"
        );
        assert!(
            on_disk.contains("connections"),
            "non-secret structure survives the strip"
        );
    }

    fn named_router_cfg(doc: &Value) -> RuntimeConfig {
        build_runtime(&doc.to_string()).unwrap()
    }

    #[test]
    fn named_router_rejects_bad_kind_slug_and_reserved() {
        let ok = json!({
            "duskrouter": {"routers": {"my-judge": {"kind": "decision",
                "judge": {"provider": "openrouter", "model": "m1"}}}}
        });
        assert!(
            validate_named_routers(&ok).is_ok(),
            "well-formed decision router passes: {:?}",
            validate_named_routers(&ok)
        );
        // Bad kind.
        let bad = json!({
            "duskrouter": {"routers": {"my-judge": {"kind": "chat"}}}
        });
        let err = validate_named_routers(&bad).expect_err("bad kind rejected");
        assert!(err.contains("kind"), "names kind: {err}");
        // Non-slug key (slugify != key).
        let bad = json!({
            "duskrouter": {"routers": {"My Judge": {"kind": "decision"}}}
        });
        let err = validate_named_routers(&bad).expect_err("non-slug key rejected");
        assert!(err.contains("My Judge"), "names key: {err}");
        // Reserved slugs.
        for reserved in ["auto", "systemone", "judge", "duskrouter-judge"] {
            let bad = json!({
                "duskrouter": {"routers": {reserved: {"kind": "decision"}}}
            });
            let err = validate_named_routers(&bad).expect_err("reserved key rejected");
            assert!(err.contains("reserved"), "names reserved: {err}");
        }
    }

    #[test]
    fn named_router_rejects_duplicate_with_auto_routers() {
        let bad = json!({
            "auto": {"routers": {"lead-agent": {"mode": "shadow"}}},
            "duskrouter": {"routers": {"lead-agent": {"kind": "transcription"}}}
        });
        let err = validate_named_routers(&bad).expect_err("duplicate with auto.routers rejected");
        assert!(err.contains("lead-agent"), "names key: {err}");
        // A duskrouter named router alone does not clash with itself
        // or with the implicit default "auto" router.
        let ok = json!({
            "duskrouter": {"routers": {"lead-agent": {"kind": "transcription"}}}
        });
        assert!(validate_named_routers(&ok).is_ok());
    }

    #[test]
    fn named_router_chain_refs_audio_strict_decision_grouped_ok() {
        // Decision: qualified conn/model and bare grouped keys both
        // parse (grouped-only design).
        let ok = json!({
            "duskrouter": {"routers": {"d1": {"kind": "decision",
                "chain": ["opencode-go/deepseek-v4.1-flash", "shared-group"],
                "judge": {"provider": "shim", "model": "m"}}}}
        });
        assert!(validate_named_routers(&ok).is_ok(), "{:?}", validate_named_routers(&ok));
        // Decision: unparseable chain ref rejected (whitespace prose
        // is not a ref).
        let bad = json!({
            "duskrouter": {"routers": {"d1": {"kind": "decision",
                "chain": ["not a ref at all"]}}}
        });
        assert!(validate_named_routers(&bad).is_err(), "bad decision chain ref rejected");
        // Audio: bare grouped key rejected (AudioRef::parse needs
        // conn/model, same rule as duskrouter.audio chains).
        let bad = json!({
            "duskrouter": {"routers": {"t1": {"kind": "transcription",
                "chain": ["shared-group"]}}}
        });
        let err = validate_named_routers(&bad).expect_err("bare audio ref rejected");
        assert!(err.contains("t1"), "names router: {err}");
        // Audio: qualified ref passes; non-string ref rejected.
        let ok = json!({
            "duskrouter": {"routers": {"t1": {"kind": "speech",
                "chain": ["custom-gw/whisper-1"]}}}
        });
        assert!(validate_named_routers(&ok).is_ok());
        let bad = json!({
            "duskrouter": {"routers": {"t1": {"kind": "speech", "chain": [7]}}}
        });
        assert!(validate_named_routers(&bad).is_err(), "non-string chain ref rejected");
        let bad = json!({
            "duskrouter": {"routers": {"t1": {"kind": "speech", "chain": "x/y"}}}
        });
        assert!(validate_named_routers(&bad).is_err(), "non-array chain rejected");
    }

    #[test]
    fn named_router_judge_block_rules() {
        // Decision without judge block is fine (chain-only router).
        let ok = json!({"duskrouter": {"routers": {"d1": {"kind": "decision"}}}});
        assert!(validate_named_routers(&ok).is_ok());
        // Audio kinds must not carry a judge block.
        let bad = json!({"duskrouter": {"routers": {"t1": {"kind": "transcription",
            "judge": {"provider": "shim", "model": "m"}}}}});
        let err = validate_named_routers(&bad).expect_err("judge on audio kind rejected");
        assert!(err.contains("t1"), "names router: {err}");
        // Judge provider/model shape mirrors jevFallbacks rules.
        for judge in [
            json!({"provider": "bogus", "model": "m"}),
            json!({"provider": "shim", "model": "  "}),
            json!({"provider": "shim", "model": "has#variant"}),
            json!({"provider": "shim", "model": "x".repeat(201)}),
            json!({"provider": "shim", "model": "m", "name": "n".repeat(81)}),
            json!({"provider": "shim", "model": "m", "dialect": "x"}),
            json!({"model": "m"}),
        ] {
            let bad = json!({"duskrouter": {"routers": {"d1": {"kind": "decision", "judge": judge}}}});
            assert!(validate_named_routers(&bad).is_err(), "bad judge rejected: {judge}");
        }
        // >8 fallbacks rejected; <=8 pass (cap mirrors jevFallbacks).
        let nine: Vec<Value> = (0..9)
            .map(|i| json!({"provider": "local-judge", "model": format!("m{i}")}))
            .collect();
        let bad = json!({"duskrouter": {"routers": {"d1": {"kind": "decision",
            "judge": {"provider": "shim", "model": "m", "fallbacks": nine}}}}});
        let err = validate_named_routers(&bad).expect_err("9 fallbacks rejected");
        assert!(err.contains("fallbacks"), "names fallbacks: {err}");
        let eight: Vec<Value> = (0..8)
            .map(|i| json!({"provider": "local-judge", "model": format!("m{i}")}))
            .collect();
        let ok = json!({"duskrouter": {"routers": {"d1": {"kind": "decision",
            "judge": {"provider": "shim", "model": "m", "fallbacks": eight}}}}});
        assert!(validate_named_routers(&ok).is_ok(), "{:?}", validate_named_routers(&ok));
    }

    #[test]
    fn named_router_legacy_entries_and_legacy_only_config_unchanged() {
        // Legacy per-router overrides (no kind) keep working: they
        // are chat-router extras, not named decision/audio routers.
        let legacy = json!({
            "duskrouter": {"routers": {"lead-agent": {"repickAfterCompaction": false,
                "baselineModel": "opencode-go/deepseek-v4.1-flash",
                "connections": {"opencode-go": true}}}}
        });
        assert!(validate_named_routers(&legacy).is_ok());
        let cfg = named_router_cfg(&legacy);
        assert!(validate_duskrouter(&cfg).is_ok(), "{:?}", validate_duskrouter(&cfg));
        assert_eq!(
            cfg.duskrouter.routers.get("lead-agent").and_then(|r| r.get("repickAfterCompaction")),
            Some(&json!(false))
        );
        // Legacy-only config (no duskrouter.routers at all) is untouched.
        let bare = json!({
            "duskrouter": {"jevProvider": "shim", "jevModel": "legacy-judge",
                "audio": {"transcription": ["custom-gw/whisper-1"]}}
        });
        assert!(validate_named_routers(&bare).is_ok());
        let cfg = named_router_cfg(&bare);
        assert!(validate_duskrouter(&cfg).is_ok());
        assert_eq!(cfg.duskrouter.jev_model, "legacy-judge");
        assert_eq!(cfg.duskrouter.jev_router_key, "");
        // Malformed routers container itself is rejected.
        assert!(validate_named_routers(&json!({"duskrouter": {"routers": [1]}})).is_err());
        assert!(validate_named_routers(&json!({"duskrouter": {"routers": {"d1": "nope"}}})).is_err());
    }

    #[test]
    fn audio_transcription_name_validation() {
        fn doc(name: Value) -> Value {
            json!({
                "duskrouter": {"jevProvider": "shim", "jevModel": "legacy-judge",
                    "audio": {"transcription": ["custom-gw/whisper-1"],
                              "transcriptionName": name}}
            })
        }
        fn check(d: &Value) -> Result<(), String> {
            validate_duskrouter(&build_runtime(&d.to_string()).unwrap())
        }
        // Valid override and absent/null override are accepted.
        assert!(check(&doc(json!("dictation-local"))).is_ok(), "{:?}", check(&doc(json!("dictation-local"))));
        let no_name = json!({
            "duskrouter": {"jevProvider": "shim", "jevModel": "legacy-judge",
                "audio": {"transcription": ["custom-gw/whisper-1"]}}
        });
        assert!(check(&no_name).is_ok());
        assert!(check(&doc(Value::Null)).is_ok());
        // Rejected: slash, whitespace, empty/blank, reserved, non-string.
        for bad in [
            json!("x/y"),
            json!("a b"),
            json!(""),
            json!("   "),
            json!("auto"),
            json!("judge"),
            json!(7),
        ] {
            let err = check(&doc(bad.clone())).expect_err("bad transcriptionName rejected");
            assert!(err.contains("transcriptionName"), "names field: {err} (bad={bad})");
        }
        // Rejected: case-insensitive collision with a duskrouter.routers key.
        let colliding = json!({
            "duskrouter": {"jevProvider": "shim", "jevModel": "legacy-judge",
                "audio": {"transcription": ["custom-gw/whisper-1"],
                          "transcriptionName": "Dictate-Lab"},
                "routers": {"dictate-lab": {"kind": "transcription",
                    "chain": ["custom-gw/whisper-1"]}}}
        });
        let err = check(&colliding).expect_err("router-key collision rejected");
        assert!(err.contains("transcriptionName"), "names field: {err}");
        // The shared predicate agrees with the validation block.
        let base = doc(json!("dictation-local"));
        assert!(valid_audio_callable_name(&base, "dictation-local"));
        assert!(valid_audio_callable_name(&base, "  dictation-local  "));
        assert!(!valid_audio_callable_name(&base, ""));
        assert!(!valid_audio_callable_name(&base, "x/y"));
        assert!(!valid_audio_callable_name(&base, "a b"));
        assert!(!valid_audio_callable_name(&base, "auto"));
        assert!(!valid_audio_callable_name(&colliding, "dictate-lab"));
        assert!(!valid_audio_callable_name(&colliding, "DICTATE-LAB"));
    }

    #[test]
    fn audio_repair_name_validation() {
        fn doc(name: Value) -> Value {
            json!({
                "duskrouter": {"jevProvider": "shim", "jevModel": "legacy-judge",
                    "audio": {"repair": ["custom-gw/fast-repair"],
                              "repairName": name}}
            })
        }
        fn check(d: &Value) -> Result<(), String> {
            validate_duskrouter(&build_runtime(&d.to_string()).unwrap())
        }
        assert!(check(&doc(json!("dictation-cleanup"))).is_ok(), "{:?}", check(&doc(json!("dictation-cleanup"))));
        let no_name = json!({
            "duskrouter": {"jevProvider": "shim", "jevModel": "legacy-judge",
                "audio": {"repair": ["custom-gw/fast-repair"]}}
        });
        assert!(check(&no_name).is_ok());
        assert!(check(&doc(Value::Null)).is_ok());
        for bad in [
            json!("x/y"),
            json!("a b"),
            json!(""),
            json!("   "),
            json!("auto"),
            json!("judge"),
            json!(7),
        ] {
            let err = check(&doc(bad.clone())).expect_err("bad repairName rejected");
            assert!(err.contains("repairName"), "names field: {err} (bad={bad})");
        }
        // Router-key collision (case-insensitive) rejected.
        let colliding = json!({
            "duskrouter": {"jevProvider": "shim", "jevModel": "legacy-judge",
                "audio": {"repair": ["custom-gw/fast-repair"],
                          "repairName": "Dictation-Cleanup"},
                "routers": {"dictation-cleanup": {"kind": "repair",
                    "chain": ["custom-gw/fast-repair"]}}}
        });
        let err = check(&colliding).expect_err("router-key collision rejected");
        assert!(err.contains("repairName"), "names field: {err}");
        // transcriptionName collision (case-insensitive) rejected.
        let cross = json!({
            "duskrouter": {"jevProvider": "shim", "jevModel": "legacy-judge",
                "audio": {"repair": ["custom-gw/fast-repair"],
                          "transcriptionName": "dictation-local",
                          "repairName": "DICTATION-LOCAL"}}
        });
        let err = check(&cross).expect_err("transcriptionName collision rejected");
        assert!(err.contains("repairName"), "names field: {err}");
        // The shared repair predicate agrees.
        let base = doc(json!("dictation-cleanup"));
        assert!(valid_repair_callable_name(&base, "dictation-cleanup"));
        assert!(!valid_repair_callable_name(&cross, "dictation-local"));
        assert!(!valid_repair_callable_name(&base, "x/y"));
        assert!(!valid_repair_callable_name(&base, "auto"));
    }

    #[test]
    fn audio_speech_voices_validation() {
        fn check(voices: Value) -> Result<(), String> {
            let d = json!({
                "duskrouter": {"jevProvider": "shim", "jevModel": "legacy-judge",
                    "audio": {"speech": ["custom-gw/eleven-turbo"],
                              "speechVoices": voices}}
            });
            validate_duskrouter(&build_runtime(&d.to_string()).unwrap())
        }
        // Absent/null/empty map and valid ids (letters, digits, '-' and '_') accepted.
        let absent = json!({
            "duskrouter": {"jevProvider": "shim", "jevModel": "legacy-judge",
                "audio": {"speech": ["custom-gw/eleven-turbo"]}}
        });
        assert!(validate_duskrouter(&build_runtime(&absent.to_string()).unwrap()).is_ok());
        assert!(check(Value::Null).is_ok());
        assert!(check(json!({})).is_ok());
        let ok_id = "voice_42-Ab";
        assert!(check(json!({"custom-gw/eleven-turbo": ok_id})).is_ok(), "{:?}", check(json!({"custom-gw/eleven-turbo": ok_id})));
        let max_id = "a".repeat(64);
        assert!(check(json!({"custom-gw/eleven-turbo": max_id})).is_ok());
        // Wrong container shape rejected.
        for bad in [json!(["voice42"]), json!("voice42"), json!(7)] {
            let err = check(bad.clone()).expect_err("speechVoices container rejected");
            assert!(err.contains("speechVoices"), "container field: {err} (bad={bad})");
        }
        // Bad key (not a canonical connection/model ref) rejected.
        for bad_key in ["no-ref", "/model", "conn/", " conn/model", "conn/model "] {
            let err = check(json!({bad_key: "voice42"})).expect_err("bad speechVoices key rejected");
            assert!(err.contains("speechVoices"), "key field: {err} (bad={bad_key:?})");
        }
        // Bad voice id (non-string, empty/blank, bad chars, over-long) rejected.
        let too_long = "a".repeat(65);
        for bad in [
            json!(7),
            json!(""),
            json!("   "),
            json!("bad/voice"),
            json!("has space"),
            json!(too_long),
        ] {
            let err = check(json!({"custom-gw/eleven-turbo": bad.clone()})).expect_err("bad voice id rejected");
            assert!(err.contains("speechVoices"), "value field: {err} (bad={bad})");
        }
    }

    #[test]
    fn materialize_jev_router_copies_judge_and_sets_key() {
        let mut doc = json!({
            "duskrouter": {
                "jevProvider": "shim", "jevModel": "old-judge",
                "jevName": "Old", "jevUrl": "http://127.0.0.1:9000/v1/systemone",
                "jevTimeoutMs": 2500,
                "routers": {"lab-judge": {"kind": "decision",
                    "judge": {"provider": "openrouter", "model": "perplexity/pplx-decider-v1.3-20261112",
                              "name": "Lab"}}}
            }
        });
        materialize_jev_router(&mut doc, "lab-judge").unwrap();
        let dr = doc["duskrouter"].as_object().unwrap();
        assert_eq!(dr["jevProvider"], json!("openrouter"));
        assert_eq!(dr["jevModel"], json!("perplexity/pplx-decider-v1.3-20261112"));
        assert_eq!(dr["jevName"], json!("Lab"));
        assert_eq!(dr["jevRouterKey"], json!("lab-judge"));
        // The judge block carries no `url`, so the saved `jevUrl` is
        // cleared (no stale endpoint); unrelated fields survive.
        assert!(dr.get("jevUrl").is_none(), "absent url clears stale jevUrl: {dr:?}");
        assert_eq!(dr["jevTimeoutMs"], json!(2500));
        // active_judge resolves to the materialized judge.
        let cfg = named_router_cfg(&doc);
        let active = crate::decision_models::active_judge(&cfg.duskrouter);
        assert_eq!(active.provider, "openrouter");
        assert_eq!(active.model, "perplexity/pplx-decider-v1.3-20261112");
        assert_eq!(active.friendly_name, "Lab");
        assert_eq!(cfg.duskrouter.jev_router_key, "lab-judge");
        // Unknown key / audio-kind router / missing judge block: errors,
        // doc left unmodified.
        let before = doc.clone();
        assert!(materialize_jev_router(&mut doc, "no-such").is_err());
        assert_eq!(doc, before);
        let mut doc2 = json!({
            "duskrouter": {"routers": {"sp": {"kind": "speech", "chain": ["c/m"]}}}
        });
        assert!(materialize_jev_router(&mut doc2, "sp").is_err());
        let mut doc3 = json!({
            "duskrouter": {"routers": {"d1": {"kind": "decision", "chain": ["c/m"]}}}
        });
        assert!(materialize_jev_router(&mut doc3, "d1").is_err());
    }

    #[test]
    fn materialize_jev_router_clears_stale_fields_and_copies_fallbacks() {
        // LAN custom judge without `url`/`name`: stale public
        // `jevUrl`/name from the previous judge must be cleared (a
        // kept public URL could fail the SSRF gate later), and the
        // judge block's `fallbacks` replace the saved list.
        let mut doc = json!({
            "duskrouter": {
                "jevProvider": "openrouter", "jevModel": "old-public",
                "jevName": "Old Public",
                "jevUrl": crate::jev::DEFAULT_OPENROUTER_JEV_URL,
                "jevFallbacks": [{"provider": "openrouter", "model": "stale-fb", "name": ""}],
                "jevTimeoutMs": 2500,
                "routers": {"lan-judge": {"kind": "decision",
                    "judge": {"provider": "custom", "model": "lan-judge-model",
                              "fallbacks": [
                                  {"provider": "opencode-zen", "model": "fb-a", "name": "Fallback A"},
                                  {"provider": "local-judge", "model": "fb-b", "name": ""}]}}}
            }
        });
        materialize_jev_router(&mut doc, "lan-judge").unwrap();
        let dr = doc["duskrouter"].as_object().unwrap();
        assert_eq!(dr["jevProvider"], json!("custom"));
        assert_eq!(dr["jevModel"], json!("lan-judge-model"));
        assert!(dr.get("jevName").is_none(), "absent name clears stale jevName: {dr:?}");
        assert!(dr.get("jevUrl").is_none(), "absent url clears stale jevUrl: {dr:?}");
        assert_eq!(
            dr["jevFallbacks"],
            json!([
                {"provider": "opencode-zen", "model": "fb-a", "name": "Fallback A"},
                {"provider": "local-judge", "model": "fb-b", "name": ""}
            ]),
            "judge fallbacks replace saved jevFallbacks"
        );
        assert_eq!(dr["jevTimeoutMs"], json!(2500), "unrelated fields preserved");
        // Settings parse sees the cleared fields + copied fallbacks.
        let cfg = named_router_cfg(&doc);
        assert_eq!(cfg.duskrouter.jev_name, "");
        assert_ne!(cfg.duskrouter.jev_url, crate::jev::DEFAULT_OPENROUTER_JEV_URL, "no stale public URL after designation");
        assert_eq!(cfg.duskrouter.jev_url, crate::config_store::DuskRouterSettings::default().jev_url, "absent url falls back to default LAN endpoint, not the stale public one");
        assert_eq!(cfg.duskrouter.jev_fallbacks.len(), 2, "fallbacks materialized: {:?}", cfg.duskrouter.jev_fallbacks);
        // Judge with explicit `url` sets it; absent `fallbacks` clears.
        let mut doc2 = json!({
            "duskrouter": {
                "jevProvider": "shim", "jevModel": "old-judge",
                "jevName": "Old", "jevUrl": "http://127.0.0.1:9000/v1/systemone",
                "jevFallbacks": [{"provider": "openrouter", "model": "stale-fb", "name": ""}],
                "routers": {"explicit": {"kind": "decision",
                    "judge": {"provider": "custom", "model": "explicit-model",
                              "url": "http://192.168.1.10:8013/v1/systemone"}}}
            }
        });


        materialize_jev_router(&mut doc2, "explicit").unwrap();
        let dr2 = doc2["duskrouter"].as_object().unwrap();
        assert_eq!(dr2["jevUrl"], json!("http://192.168.1.10:8013/v1/systemone"));
        assert!(dr2.get("jevName").is_none(), "absent name clears stale jevName: {dr2:?}");
        assert!(dr2.get("jevFallbacks").is_none(), "absent fallbacks clear saved list: {dr2:?}");
    }

    #[test]
    fn named_router_validator_wired_into_validate_duskrouter() {
        let bad = json!({
            "duskrouter": {"routers": {"d1": {"kind": "bogus"}}}
        });
        let cfg = named_router_cfg(&bad);
        let err = validate_duskrouter(&cfg).expect_err("bad kind rejected by validator");
        assert!(err.contains("duskrouter.routers.d1.kind"), "names path: {err}");
        let good = json!({
            "duskrouter": {"routers": {"d1": {"kind": "decision",
                "judge": {"provider": "shim", "model": "m"}}}}
        });
        assert!(validate_duskrouter(&named_router_cfg(&good)).is_ok());
    }

    #[test]
    fn save_text_strips_secret_named_fields_and_keeps_snapshot_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let mut doc = sample();
        doc["duskrouter"]["secretKey"] = json!("planted-value-not-a-known-key");
        let store = ConfigStore::open(dir.path()).unwrap();
        store
            .save_text(&serde_json::to_string_pretty(&doc).unwrap())
            .expect("secret-named field stripped, save succeeds");
        let on_disk =
            std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(
            !on_disk.contains("secretKey")
                && !on_disk.contains("planted-value-not-a-known-key"),
            "secret-named field must never reach config.json via save_text"
        );
        assert!(
            store
                .snapshot()
                .merged
                .pointer("/duskrouter/secretKey")
                .is_none(),
            "live snapshot must not carry the stripped field"
        );
    }
}
