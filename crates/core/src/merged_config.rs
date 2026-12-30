//! Merged single-config surface (Task 1): `model-selector.json` carries the
//! Selector keys at top level plus one `auto` block with the Auto Router
//! shape. Unknown top-level keys are preserved verbatim by every function
//! here; `version` is always integer `1` and the single top-level
//! `cooldownMs` is always 240000 (`config::DEFAULT_COOLDOWN_MS`, superseding
//! the Selector default of 300000).

use serde_json::{json, Map, Value};

use crate::config::{normalize_config_json, parse_config_value, DEFAULT_COOLDOWN_MS};

fn parse_object(text: &str, what: &str) -> Result<Map<String, Value>, String> {
    // Tolerate a UTF-8 BOM (other editors may write one), as parse_config does.
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let value: Value = serde_json::from_str(text)
        .map_err(|e| format!("{what} is not valid JSON: {e}"))?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| format!("{what} must be a JSON object"))
}

/// Parse and normalize a merged config document. Selector top-level keys
/// (`routes`, `errorPatterns`, `disableAutomaticFallback`) and every unknown
/// top-level key pass through untouched; an existing `auto` block is
/// validated and normalized through the Auto config surface
/// (`parse_config_value` + `normalize_config_json`, which itself preserves
/// unknown keys inside the block).
pub fn parse_merged_config(json: &str) -> Result<Value, String> {
    let mut obj = parse_object(json, "merged config")?;
    obj.insert("version".to_string(), json!(1));
    obj.insert(
        "cooldownMs".to_string(),
        json!(DEFAULT_COOLDOWN_MS),
    );
    if let Some(auto) = obj.get("auto").cloned() {
        let cfg = parse_config_value(&auto)?;
        obj.insert("auto".to_string(), normalize_config_json(&cfg));
    }
    Ok(Value::Object(obj))
}

/// One-time cutover migration: merge an `autorouter.json`-shaped block into
/// the merged document as top-level `auto`, field-for-field and verbatim
/// (so `export_auto_block` is its exact inverse). If the document already
/// has a top-level `auto` key — even an empty object — the document is
/// returned unchanged, byte for byte, and `auto_json` is never consulted:
/// a re-run must never overwrite later user edits. Otherwise the emit is
/// pretty JSON (2-space, no BOM) with `version` coerced to integer 1 and
/// the duplicate `cooldownMs` collapsed to the single 240000.
pub fn migrate_auto_block(doc_json: &str, auto_json: &str) -> Result<String, String> {
    let mut obj = parse_object(doc_json, "merged config")?;
    if obj.contains_key("auto") {
        return Ok(doc_json.to_string());
    }
    let auto_text = auto_json.strip_prefix('\u{FEFF}').unwrap_or(auto_json);
    let auto: Value = serde_json::from_str(auto_text)
        .map_err(|e| format!("auto config is not valid JSON: {e}"))?;
    // Validate through the Auto surface (rejects a non-object block); the
    // block itself is inserted verbatim, never normalized away.
    let _ = parse_config_value(&auto)?;
    obj.insert("version".to_string(), json!(1));
    obj.insert(
        "cooldownMs".to_string(),
        json!(DEFAULT_COOLDOWN_MS),
    );
    obj.insert("auto".to_string(), auto);
    serde_json::to_string_pretty(&Value::Object(obj))
        .map_err(|e| format!("merged config is not serializable: {e}"))
}

/// Rollback inverse of `migrate_auto_block`: pull the `auto` block out of a
/// merged document verbatim, as the standalone `autorouter.json` shape.
pub fn export_auto_block(doc_json: &str) -> Result<Value, String> {
    let obj = parse_object(doc_json, "merged config")?;
    let auto = obj
        .get("auto")
        .ok_or_else(|| "merged config has no top-level auto block".to_string())?
        .clone();
    if !auto.is_object() {
        return Err("merged config auto block must be a JSON object".to_string());
    }
    Ok(auto)
}
