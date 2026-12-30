//! Panel save merge (Task 3): pure JSON in/out, no I/O (the host re-reads
//! the fresh file text and owns the atomic writer). Merging preserves every
//! untouched part of the fresh doc value-for-value — the other tab's
//! section and all unknown keys — and refuses (Err, no output doc) when the
//! fresh text or the edits are unparsable/non-object.
//!
//! Tabs on the merged config doc (Selector keys at top level + one `auto`
//! block; see `merged_config`):
//! - `chats`: edits merge field-by-field into `auto` (nested `{"auto": …}`
//!   or flat auto fields; subagents-owned keys are never touched). Surviving
//!   named routers keep fresh non-panel keys verbatim (A2) and top-level
//!   `version`/`cooldownMs` are pinned to 1/240000 (A3).
//! - `subagents`: edits merge field-by-field at top level (`auto` is
//!   protected verbatim); a present `version` is coerced to integer 1 and a
//!   present `cooldownMs` must be a single positive integer.
//! - `allowance`: the fresh doc is an allowance doc; the edits are the full
//!   providers map (bare, or under a `providers` key) and replace only the
//!   `providers` subtree; an empty result deletes the key. `usage` and
//!   other keys are preserved.
//!
//! Plan fields everywhere: `planScale` coerces (number or numeric string)
//! when finite > 0 and is dropped otherwise; `kind` must be "free"/"paid"
//! when present (blank unsets, anything else is an error); `planLabel` is
//! trimmed (blank unsets, non-string is an error); `plan` is rewritten
//! only for clearing (blank/null/"not set" removes the key) and otherwise
//! passes through verbatim — recognised or not, never rejected — and
//! survives saves that do not mention it.

use serde_json::{json, Map, Value};

const KNOWN_PLAN_FIELDS: [&str; 4] = ["planScale", "kind", "planLabel", "plan"];
/// Top-level keys owned by the subagents tab; a chats save never writes them.
const SUBAGENT_KEYS: [&str; 5] = ["routes", "errorPatterns", "cooldownMs", "shareGroups", "version"];

/// Per-named-router keys the panel owns (form_to_config whitelist). Every
/// other fresh per-router key (escalationCap, ttlTable, cooldownMs, unknowns)
/// is non-panel state and must survive a chats save verbatim (A2).
const PANEL_ROUTER_KEYS: [&str; 9] = [
    "name", "mode", "rule", "struggleThreshold", "complexFloor", "cumThreshold", "endpoint",
    "tiers", "shareGroups",
];

fn fresh_named_routers(doc: &Map<String, Value>) -> Vec<(String, Map<String, Value>)> {
    doc.get("auto")
        .and_then(plain_obj)
        .and_then(|auto| auto.get("routers"))
        .and_then(plain_obj)
        .map(|routers| {
            routers
                .iter()
                .filter_map(|(k, v)| v.as_object().cloned().map(|m| (k.clone(), m)))
                .collect()
        })
        .unwrap_or_default()
}

/// A2 merge-time preservation: for each SURVIVING named router, copy every
/// non-panel key from the save-time fresh doc verbatim (escalationCap
/// validation deliberately copied the existing lenient handling in
/// config.rs `parse_router_fields`: preserve anyway, let the parse gate judge).
fn preserve_named_router_extras(
    doc: &mut Map<String, Value>,
    fresh_routers: &[(String, Map<String, Value>)],
) {
    let Some(auto) = doc.get_mut("auto").and_then(|v| v.as_object_mut()) else {
        return;
    };
    let Some(routers) = auto.get_mut("routers").and_then(|v| v.as_object_mut()) else {
        return;
    };
    for (key, fresh_router) in fresh_routers {
        let Some(surviving) = routers.get_mut(key).and_then(|v| v.as_object_mut()) else {
            continue; // deleted routers stay deleted
        };
        for (fk, fv) in fresh_router {
            if !PANEL_ROUTER_KEYS.contains(&fk.as_str()) {
                surviving.insert(fk.clone(), fv.clone());
            }
        }
    }
}

fn parse_object_text(text: &str, what: &str) -> Result<Map<String, Value>, String> {
    let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let value: Value =
        serde_json::from_str(stripped).map_err(|e| format!("{what} is not valid JSON: {e}"))?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| format!("{what} must be a JSON object"))
}

fn plain_obj(v: &Value) -> Option<&Map<String, Value>> {
    v.as_object()
}

/// Coerce a present `version` field to integer 1; Err on anything else.
fn coerce_version(map: &mut Map<String, Value>) -> Result<(), String> {
    if let Some(v) = map.get("version").cloned() {
        let ok = match &v {
            Value::Number(n) => n.as_f64() == Some(1.0),
            Value::String(s) => s.trim() == "1",
            _ => false,
        };
        if !ok {
            return Err("version must be integer 1".to_string());
        }
        map.insert("version".to_string(), json!(1));
    }
    Ok(())
}

fn coerce_plan_scale(v: &Value) -> Option<f64> {
    let n = match v {
        Value::Number(_) => v.as_f64(),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<f64>().ok()
            }
        }
        _ => None,
    }?;
    if n.is_finite() && n > 0.0 {
        Some(n)
    } else {
        None
    }
}

/// Apply the known plan fields present in `fields` onto `clean`.
/// `planScale` invalid -> dropped (key removed); blank `kind`/`planLabel`
/// -> unset; invalid non-blank `kind` or non-string `planLabel` -> Err.
fn apply_known_plan_fields(clean: &mut Map<String, Value>, fields: &Map<String, Value>) -> Result<(), String> {
    if let Some(ps) = fields.get("planScale") {
        match coerce_plan_scale(ps) {
            Some(n) => {
                // Emit integral scales as integers (JS number style), not 3.0.
                let v = if n.fract() == 0.0 && n.abs() < 9.0e15 {
                    json!(n as i64)
                } else {
                    json!(n)
                };
                clean.insert("planScale".to_string(), v);
            }
            None => {
                clean.remove("planScale");
            }
        }
    }
    if let Some(kind) = fields.get("kind") {
        match kind {
            Value::Null => {
                clean.remove("kind");
            }
            Value::String(s) if s.trim().is_empty() => {
                clean.remove("kind");
            }
            Value::String(s) if s == "free" || s == "paid" => {
                clean.insert("kind".to_string(), json!(s));
            }
            _ => return Err(format!("kind must be \"free\" or \"paid\" (got {kind})")),
        }
    }
    if let Some(label) = fields.get("planLabel") {
        match label {
            Value::Null => {
                clean.remove("planLabel");
            }
            Value::String(s) if s.trim().is_empty() => {
                clean.remove("planLabel");
            }
            Value::String(s) => {
                clean.insert("planLabel".to_string(), json!(s.trim()));
            }
            _ => return Err(format!("planLabel must be a string (got {label})")),
        }
    }
    if let Some(plan) = fields.get("plan") {
        // The panel always sends `plan` ("" = clear). Blank/null/"not set"
        // removes the key; every other value — recognised or not — passes
        // through verbatim (never rejected or dropped). The router treats
        // an unrecognised plan exactly like no plan.
        let clears = match plan {
            Value::Null => true,
            Value::String(s) => {
                let p = s.trim().to_lowercase();
                p.is_empty() || p == "not-set" || p == "not set" || p == "unset"
            }
            _ => false,
        };
        if clears {
            clean.remove("plan");
        } else {
            clean.insert("plan".to_string(), plan.clone());
        }
    }
    Ok(())
}

fn valid_provider_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.trim() != id || id.chars().any(|c| c.is_whitespace()) {
        return Err(format!("provider id must be a non-empty name without spaces (got {id:?})"));
    }
    Ok(())
}

/// Full-replace entry cleaning (allowance-tab semantics): existing
/// per-provider extras survive, input extras overwrite them, and the known
/// plan fields come only from the input entry.
fn clean_entry_full(
    existing: Option<&Value>,
    input: &Value,
    provider: &str,
) -> Result<Map<String, Value>, String> {
    let Some(input_obj) = plain_obj(input) else {
        return Err(format!("providers.{provider} must be an object"));
    };
    let mut clean: Map<String, Value> = Map::new();
    if let Some(existing_obj) = existing.and_then(plain_obj) {
        for (k, v) in existing_obj {
            if !KNOWN_PLAN_FIELDS.contains(&k.as_str()) {
                clean.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in input_obj {
        if !KNOWN_PLAN_FIELDS.contains(&k.as_str()) {
            clean.insert(k.clone(), v.clone());
        }
    }
    // A stored plan survives a full-replace save whose entry does not
    // mention `plan` at all; an explicitly present plan (including a
    // clearing blank/null) still wins via apply_known_plan_fields.
    if !input_obj.contains_key("plan") {
        if let Some(existing_plan) = existing
            .and_then(plain_obj)
            .and_then(|m| m.get("plan"))
            .cloned()
        {
            clean.insert("plan".to_string(), existing_plan);
        }
    }
    apply_known_plan_fields(&mut clean, input_obj)?;
    Ok(clean)
}

fn clean_providers_full_replace(
    doc: &Map<String, Value>,
    input: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let existing = doc.get("providers").and_then(plain_obj);
    let mut out: Map<String, Value> = Map::new();
    for (id, entry) in input {
        valid_provider_id(id)?;
        let clean = clean_entry_full(existing.and_then(|m| m.get(id)), entry, id)?;
        out.insert(id.clone(), Value::Object(clean));
    }
    Ok(out)
}

/// Merge one tab's edits onto the fresh doc text. Returns the normalized
/// merged doc on success; Err (and no doc) when the fresh text or edits are
/// unparsable/non-object or fail the minimal structural checks.
pub fn merge_panel_save(tab: &str, fresh_text: &str, edits_json: &str) -> Result<Value, String> {
    let mut doc = parse_object_text(fresh_text, "fresh config")?;
    let edits = parse_object_text(edits_json, "edits")?;
    match tab {
        "chats" => {
            let fresh_routers = fresh_named_routers(&doc);
            if let Some(auto_edits) = edits.get("auto") {
                let Some(auto_obj) = plain_obj(auto_edits) else {
                    return Err("edits.auto must be an object".to_string());
                };
                match doc.get_mut("auto") {
                    None => {
                        doc.insert("auto".to_string(), json!({}));
                    }
                    Some(v) if v.is_object() => {}
                    Some(_) => return Err("existing auto block must be an object".to_string()),
                }
                let auto = doc.get_mut("auto").unwrap().as_object_mut().unwrap();
                for (k, v) in auto_obj {
                    auto.insert(k.clone(), v.clone());
                }
                coerce_version(auto)?;
            } else {
                // Flat form: auto fields at top level; subagents-owned keys ignored.
                let needs_auto = edits.keys().any(|k| !SUBAGENT_KEYS.contains(&k.as_str()));
                if needs_auto {
                    match doc.get_mut("auto") {
                        None => {
                            doc.insert("auto".to_string(), json!({}));
                        }
                        Some(v) if v.is_object() => {}
                        Some(_) => return Err("existing auto block must be an object".to_string()),
                    }
                    let auto = doc.get_mut("auto").unwrap().as_object_mut().unwrap();
                    for (k, v) in &edits {
                        if !SUBAGENT_KEYS.contains(&k.as_str()) {
                            auto.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            // A2: surviving named routers keep fresh non-panel keys verbatim.
            preserve_named_router_extras(&mut doc, &fresh_routers);
            // A3: pin ONLY top-level version/cooldownMs on the chats path
            // (never write full parse output — that materializes inheritance).
            doc.insert("version".to_string(), json!(1));
            doc.insert("cooldownMs".to_string(), json!(240000));
        }
        "subagents" => {
            if let Some(cd) = edits.get("cooldownMs") {
                let ok = cd
                    .as_f64()
                    .is_some_and(|n| n.is_finite() && n > 0.0 && n.fract() == 0.0);
                if !ok {
                    return Err(format!("cooldownMs must be a single positive integer (got {cd})"));
                }
            }
            for (k, v) in &edits {
                if k == "auto" {
                    continue; // the chats-owned block is preserved verbatim
                }
                doc.insert(k.clone(), v.clone());
            }
            coerce_version(&mut doc)?;
        }
        "allowance" => {
            let providers_input: &Map<String, Value> = match edits.get("providers") {
                Some(p) => plain_obj(p).ok_or("edits.providers must be an object")?,
                None => &edits,
            };
            let cleaned = clean_providers_full_replace(&doc, providers_input)?;
            if cleaned.is_empty() {
                doc.remove("providers");
            } else {
                doc.insert("providers".to_string(), Value::Object(cleaned));
            }
        }
        other => return Err(format!("unknown tab {other:?} (expected chats, subagents, or allowance)")),
    }
    Ok(Value::Object(doc))
}

/// Partial single-provider plan save: only the named provider's entry
/// changes (present fields apply, absent fields preserved); `usage`, other
/// providers, per-provider extras, and unknown top-level keys are preserved.
pub fn save_allowance(doc_json: &Value, provider: &str, edits: &Value) -> Result<Value, String> {
    let Some(doc) = plain_obj(doc_json) else {
        return Err("allowance doc must be an object".to_string());
    };
    valid_provider_id(provider)?;
    let Some(edits_obj) = plain_obj(edits) else {
        return Err("edits must be an object".to_string());
    };
    let mut out = doc.clone();
    let mut providers: Map<String, Value> = out
        .get("providers")
        .and_then(plain_obj)
        .cloned()
        .unwrap_or_default();
    let mut clean: Map<String, Value> = providers
        .get(provider)
        .and_then(plain_obj)
        .cloned()
        .unwrap_or_default();
    for (k, v) in edits_obj {
        if !KNOWN_PLAN_FIELDS.contains(&k.as_str()) {
            clean.insert(k.clone(), v.clone());
        }
    }
    apply_known_plan_fields(&mut clean, edits_obj)?;
    providers.insert(provider.to_string(), Value::Object(clean));
    out.insert("providers".to_string(), Value::Object(providers));
    Ok(Value::Object(out))
}
