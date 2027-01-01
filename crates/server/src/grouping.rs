//! Model grouping config (`duskrouter.grouping`): one logical model
//! across providers groups automatically (subscription providers by
//! default; pay-as-you-go excluded), with per-provider and per-model
//! overrides. Pure parse/validate/classify over the merged doc — the
//! consumers are config_store seeding, proxy listings/direct serving,
//! gui pickers.

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

use crate::config_store::normalized_model_key;

/// Parsed `duskrouter.grouping`. Absent object ⇒ autoGroup on,
/// pay-as-you-go excluded (the user default).
#[derive(Debug, Clone, PartialEq)]
pub struct GroupingConfig {
    pub auto_group: bool,
    pub include_pay_as_you_go: bool,
    /// Connection ids forced IN (win over the pay-as-you-go rule).
    pub include_providers: Vec<String>,
    /// Connection ids forced OUT (win over everything).
    pub exclude_providers: Vec<String>,
    /// Normalized keys never grouped (own ids only).
    pub split_models: Vec<String>,
    /// Normalized key => member refs (`conn/model`, literal).
    pub join_models: BTreeMap<String, Vec<String>>,
}

impl Default for GroupingConfig {
    fn default() -> Self {
        Self {
            auto_group: true,
            include_pay_as_you_go: false,
            include_providers: Vec::new(),
            exclude_providers: Vec::new(),
            split_models: Vec::new(),
            join_models: BTreeMap::new(),
        }
    }
}

fn str_list(v: Option<&Value>) -> Result<Vec<String>, String> {
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(a)) => {
            let mut out = Vec::new();
            for (i, x) in a.iter().enumerate() {
                match x.as_str() {
                    Some(s) if !s.trim().is_empty() => out.push(s.trim().to_string()),
                    _ => return Err(format!("duskrouter.grouping: entry {i} must be a non-empty string, got {x}")),
                }
            }
            Ok(out)
        }
        Some(other) => Err(format!("duskrouter.grouping: must be an array of strings, got {other}")),
    }
}

/// Strict parse for the write path (API + validate). Tolerates absent
/// object/keys (defaults); wrong shapes name the field.
pub fn parse_grouping(doc: &Value) -> Result<GroupingConfig, String> {
    let mut g = GroupingConfig::default();
    let Some(raw) = doc.pointer("/duskrouter/grouping") else {
        return Ok(g);
    };
    if raw.is_null() {
        return Ok(g);
    }
    let Some(obj) = raw.as_object() else {
        return Err(format!("duskrouter.grouping: must be an object, got {raw}"));
    };
    if let Some(v) = obj.get("autoGroup") {
        if !v.is_null() {
            g.auto_group = v
                .as_bool()
                .ok_or_else(|| format!("duskrouter.grouping.autoGroup: must be a boolean, got {v}"))?;
        }
    }
    if let Some(v) = obj.get("includePayAsYouGo") {
        if !v.is_null() {
            g.include_pay_as_you_go = v.as_bool().ok_or_else(|| {
                format!("duskrouter.grouping.includePayAsYouGo: must be a boolean, got {v}")
            })?;
        }
    }
    g.include_providers = str_list(obj.get("includeProviders"))
        .map_err(|e| e.replace("duskrouter.grouping:", "duskrouter.grouping.includeProviders:"))?;
    g.exclude_providers = str_list(obj.get("excludeProviders"))
        .map_err(|e| e.replace("duskrouter.grouping:", "duskrouter.grouping.excludeProviders:"))?;
    g.split_models = str_list(obj.get("splitModels"))
        .map_err(|e| e.replace("duskrouter.grouping:", "duskrouter.grouping.splitModels:"))?
        .into_iter()
        .map(|s| normalized_model_key(&s))
        .collect();
    if let Some(v) = obj.get("joinModels") {
        if !v.is_null() {
            let Some(map) = v.as_object() else {
                return Err(format!("duskrouter.grouping.joinModels: must be an object, got {v}"));
            };
            for (key, members) in map {
                let norm = normalized_model_key(key);
                if norm.is_empty() {
                    return Err(format!("duskrouter.grouping.joinModels: empty model key {key:?}"));
                }
                let list = str_list(Some(members))
                    .map_err(|e| format!("duskrouter.grouping.joinModels.{key}: {e}"))?;
                for m in &list {
                    if autorouter_core_impl::config::parse_ref_string(m).is_none() {
                        return Err(format!(
                            "duskrouter.grouping.joinModels.{key}: member {m:?} must be a provider/model ref"
                        ));
                    }
                }
                g.join_models.insert(norm, list);
            }
        }
    }
    // Include AND exclude the same provider is ambiguous: exclude wins
    // at classify time, but warn-shaped configs validate clean — keep
    // both lists verbatim (exclude precedence documented in classify).
    Ok(g)
}

/// Tolerant read for serving paths: any malformed shape falls back to
/// defaults (validate_duskrouter rejects bad shapes on save first).
pub fn grouping_of(doc: &Value) -> GroupingConfig {
    parse_grouping(doc).unwrap_or_default()
}

fn conn_type(doc: &Value, conn_id: &str) -> String {
    doc.pointer("/duskrouter/connections")
        .and_then(|c| c.get(conn_id))
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Whether `conn_id` may join an auto group under `g` (class rule +
/// per-provider overrides; exclude wins, include forces in).
/// Dynamic Weighting Auto-group checkbox is the master gate on
/// top: an unchecked provider is neither source nor target of
/// automatic grouping (existing manual groups still work through
/// the join path below, which keeps its existing rule).
pub fn provider_groupable(doc: &Value, g: &GroupingConfig, conn_id: &str) -> bool {
    // DW2 fix 1: the Dynamic Weighting Auto-group checkbox decides
    // groupability — ticked groups (subscription or pay-as-you-go),
    // unticked never does — EXCEPT the grouping include list
    // (`includeProviders`, the page's "Always group" control)
    // forces its provider in even when unticked, matching the
    // page's mirror. Explicit exclude wins over everything. The old
    // includePayAsYouGo gate is retained in config for old files
    // but no longer decides on its own: the checkbox already says it.
    if g.exclude_providers.iter().any(|x| x == conn_id) {
        return false;
    }
    if g.include_providers.iter().any(|x| x == conn_id) {
        return true;
    }
    crate::connections::auto_group_checked_in_doc(doc, conn_id)
}

/// Whether normalized `key` is split (never grouped, own ids only).
pub fn model_split(g: &GroupingConfig, key: &str) -> bool {
    g.split_models.iter().any(|x| x == key)
}

/// An active OpenCode connection (Go account or Zen) opted into
/// `autoIncludeFree` contributes its `-free` catalog rows to groups/routing
/// even when the provider is not ticked for Auto-group.
pub fn auto_include_free_conn(doc: &Value, g: &GroupingConfig, conn: &str) -> bool {
    if g.exclude_providers.iter().any(|x| x == conn) {
        return false;
    }
    let Some(entry) = doc
        .pointer("/duskrouter/connections")
        .and_then(|c| c.get(conn))
    else {
        return false;
    };
    crate::config_store::connection_enabled(entry)
        && crate::config_store::connection_auto_include_free(entry)
        && crate::connections::connection_entry_is_opencode(conn, entry)
}

/// Group id listed/served for a normalized key: the key itself
/// (`anthropic/shared-model` and `shared-model` both list as
/// `shared-model`).
pub fn group_id_for_key(key: &str) -> String {
    key.to_string()
}

/// JSON echo for the API/Models page (always the full effective shape).
pub fn grouping_json(doc: &Value) -> Value {
    let g = grouping_of(doc);
    serde_json::json!({
        "autoGroup": g.auto_group,
        "includePayAsYouGo": g.include_pay_as_you_go,
        "includeProviders": g.include_providers,
        "excludeProviders": g.exclude_providers,
        "splitModels": g.split_models,
        "joinModels": g.join_models,
    })
}

/// Full grouping read payload: the effective
/// config plus the complete current groups (`{key, members:[refs]}`),
/// the whole catalog refs (`conn/model`, every row, no 50-row page),
/// and honest counts. `catalogPartial` is always false here because
/// `catalog_refs` carries every row the caller supplied; a caller
/// that can only supply part of the catalog must not use this
/// helper for the partial claim (the JS fallback note covers that).
pub fn grouping_read_json(
    doc: &Value,
    models_by_conn: &BTreeMap<String, Vec<String>>,
) -> Value {
    let g = grouping_of(doc);
    let groups = grouped_keys(doc, models_by_conn);
    let mut catalog_refs: Vec<String> = Vec::new();
    for (conn, models) in models_by_conn {
        for model in models {
            if !conn.trim().is_empty() && !model.trim().is_empty() {
                catalog_refs.push(format!("{conn}/{model}"));
            }
        }
    }
    catalog_refs.sort();
    catalog_refs.dedup();
    // BTreeMap iteration is already conn-ordered; the sort above is
    // belt-and-braces for a stable, provider-then-model listing.
    let providers_in_groups: BTreeSet<String> = groups
        .iter()
        .flat_map(|gr| gr.members.iter().map(|(c, _)| c.clone()))
        .collect();
    let groups_json: Vec<Value> = groups
        .iter()
        .map(|gr| {
            serde_json::json!({
                "key": gr.key,
                "members": gr.members.iter().map(|(c, m)| format!("{c}/{m}")).collect::<Vec<_>>(),
            })
        })
        .collect();
    // Effective DW tick set (ticked ids) so the page mirror can
    // treat "ticked" as groupable without the pay-gate. This is the
    // same doc-aware computation the Dynamic Weighting page renders
    // (`auto_group_ticked_in_doc`: saved list wins, else the
    // entry-aware default — plan/free/local tick, payg unticked),
    // so page ticks, routing and this surface always agree. It is
    // the stored tick (master switch ignored): a provider ticked
    // here reads ticked even while the master switch is off, and
    // the JS must not fall back to kind guessing when this array is
    // present.
    let settings = crate::connections::dw_settings_for(doc, "balanced");
    let ticked: Vec<String> = match &doc.pointer("/duskrouter/connections").and_then(Value::as_object) {
        Some(conns) => {
            let mut ids: Vec<String> = conns
                .keys()
                .filter(|id| crate::connections::auto_group_ticked_in_doc(doc, id))
                .cloned()
                .collect();
            ids.sort();
            ids.dedup();
            ids
        }
        None => settings
            .auto_group_providers
            .clone()
            .unwrap_or_default(),
    };
    serde_json::json!({
        "grouping": grouping_json(doc),
        "autoGroup": g.auto_group,
        "includePayAsYouGo": g.include_pay_as_you_go,
        "autoGroupProviders": ticked,
        "groups": groups_json,
        "groupsCount": groups.len(),
        "providersInGroups": providers_in_groups.len(),
        "catalogRefs": catalog_refs,
        "catalogCount": catalog_refs.len(),
        "catalogPartial": false,
    })
}

/// Validate the grouping block on the save path (called from
/// `validate_duskrouter_inner`): strict parse + provider-id sanity
/// (include/exclude must name string ids; unknown ids are allowed —
/// a provider may be added later — but shapes must be right).
pub fn validate_grouping(doc: &Value) -> Result<(), String> {
    parse_grouping(doc).map(|_| ())
}

/// Apply a validated grouping patch from the API onto `doc` (the
/// merged doc the caller validated). Keys present overwrite; absent
/// keys keep current values. Returns the new effective config.
pub fn apply_grouping_patch(doc: &mut Value, patch: &Value) -> Result<GroupingConfig, String> {
    let Some(obj) = patch.as_object() else {
        return Err(format!("duskrouter.grouping: patch must be an object, got {patch}"));
    };
    if !doc.is_object() {
        *doc = Value::Object(serde_json::Map::new());
    }
    let root = doc.as_object_mut().expect("doc object");
    let dr = root
        .entry("duskrouter")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !dr.is_object() {
        *dr = Value::Object(serde_json::Map::new());
    }
    let dr_obj = dr.as_object_mut().expect("duskrouter object");
    let cur = dr_obj
        .entry("grouping")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if cur.is_null() || !cur.is_object() {
        *cur = Value::Object(serde_json::Map::new());
    }
    let target = cur.as_object_mut().expect("grouping object");
    for k in [
        "autoGroup",
        "includePayAsYouGo",
        "includeProviders",
        "excludeProviders",
        "splitModels",
        "joinModels",
    ] {
        if let Some(v) = obj.get(k) {
            target.insert(k.to_string(), v.clone());
        }
    }
    parse_grouping(doc)
}

/// One groupable model key with its catalog members.
pub struct ModelGroup {
    pub key: String,
    /// `(conn, model)` members, conn-ascending (deterministic).
    pub members: Vec<(String, String)>,
}

/// Group the catalog (`models_by_conn`: conn -> model ids) under the
/// grouping rules: provider class + overrides filter members; split
/// keys never group; join overrides force their literal members in
/// (even across excluded providers). Keys with <2 members after
/// filtering do not group (own ids stay listed).
pub fn grouped_keys(
    doc: &Value,
    models_by_conn: &BTreeMap<String, Vec<String>>,
) -> Vec<ModelGroup> {
    let g = grouping_of(doc);
    if !g.auto_group {
        return Vec::new();
    }
    let mut by_key: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (conn, models) in models_by_conn {
        let groupable = provider_groupable(doc, &g, conn);
        let auto_free = !groupable && auto_include_free_conn(doc, &g, conn);
        if !groupable && !auto_free {
            continue;
        }
        let mut sorted: Vec<&String> = models.iter().filter(|m| !m.trim().is_empty()).collect();
        sorted.sort();
        sorted.dedup();
        for model in sorted {
            let key = normalized_model_key(model);
            if key.is_empty() || model_split(&g, &key) {
                continue;
            }
            if !groupable && !model.trim().ends_with("-free") {
                continue;
            }
            let entry = by_key.entry(key).or_default();
            let pair = (conn.clone(), model.clone());
            if !entry.contains(&pair) {
                entry.push(pair);
            }
        }
    }
    // Join overrides: literal members join their key's group, but never
    // bypass pay-as-you-go exclusion unless includePayAsYouGo is on.
    for (key, refs) in &g.join_models {
        if model_split(&g, key) {
            continue;
        }
        let entry = by_key.entry(key.clone()).or_default();
        for r in refs {
            if let Some(mr) = autorouter_core_impl::config::parse_ref_string(r) {
                if !provider_groupable(doc, &g, &mr.provider) {
                    continue;
                }
                let pair = (mr.provider.clone(), mr.model.clone());
                if !entry.contains(&pair) {
                    entry.push(pair);
                }
            }
        }
    }
    let mut out: Vec<ModelGroup> = by_key
        .into_iter()
        .filter(|(_, members)| members.len() >= 2)
        .map(|(key, mut members)| {
            members.sort();
            members.dedup();
            ModelGroup { key, members }
        })
        .collect();
    out.sort_by(|a, b| a.key.cmp(&b.key));
    out
}

/// Members that may serve normalized `key` under current rules:
/// the strict group when it has ≥2 members, else the lone remaining
/// groupable member (FIX2-2 fallback: a saved grouped name keeps
/// serving after a provider is removed / excluded / split out).
/// Split keys, unknown keys, and keys with no groupable member
/// return `None` — a bare name never reaches a provider the rules
/// exclude (pay-as-you-go, excluded, or connection type filtered).
pub fn grouped_members(
    doc: &Value,
    models_by_conn: &BTreeMap<String, Vec<String>>,
    key: &str,
) -> Option<Vec<(String, String)>> {
    let g = grouping_of(doc);
    if !g.auto_group || model_split(&g, key) {
        return None;
    }
    if let Some(found) = grouped_keys(doc, models_by_conn).into_iter().find(|gr| gr.key == key) {
        return Some(found.members);
    }
    // Lone-member fallback: re-check this key's catalog members
    // against the same groupable gate `grouped_keys` uses.
    let mut members: Vec<(String, String)> = Vec::new();
    for (conn, models) in models_by_conn {
        let groupable = provider_groupable(doc, &g, conn);
        let auto_free = !groupable && auto_include_free_conn(doc, &g, conn);
        if !groupable && !auto_free {
            continue;
        }
        for model in models {
            if !groupable && !model.trim().ends_with("-free") {
                continue;
            }
            if normalized_model_key(model) == key {
                let pair = (conn.clone(), model.clone());
                if !members.contains(&pair) {
                    members.push(pair);
                }
            }
        }
    }
    if members.is_empty() {
        None
    } else {
        members.sort();
        members.dedup();
        Some(members)
    }
}

/// Keys (normalized) that group under current rules — for listings
/// and tier/wizard pinning decisions.
pub fn grouped_key_set(
    doc: &Value,
    models_by_conn: &BTreeMap<String, Vec<String>>,
) -> BTreeSet<String> {
    grouped_keys(doc, models_by_conn)
        .into_iter()
        .map(|g| g.key)
        .collect()
}

/// Collapse picker suggestion rows (`{conn, model, ref, ...}` views)
/// to one entry per grouped real model. Grouped members become one
/// row whose `ref` is the grouped name; members list in
/// `groupMembers`. Rows for excluded/split/single models pass
/// through with own ids. `shown/total` counts are recomputed by the
/// caller from the returned length — this helper only dedupes.
pub fn collapse_picker_rows(doc: &Value, rows: Vec<Value>) -> Vec<Value> {
    if !grouping_of(doc).auto_group || rows.is_empty() {
        return rows;
    }
    let mut by_conn: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in &rows {
        let conn = r.get("conn").and_then(Value::as_str).unwrap_or("");
        let model = r.get("model").and_then(Value::as_str).unwrap_or("");
        if !conn.is_empty() && !model.is_empty() {
            by_conn.entry(conn.to_string()).or_default().push(model.to_string());
        }
    }
    let groups = grouped_keys(doc, &by_conn);
    if groups.is_empty() {
        return rows;
    }
    let member_set: BTreeSet<String> = groups
        .iter()
        .flat_map(|g| g.members.iter().map(|(c, m)| format!("{c}/{m}")))
        .collect();
    let mut out: Vec<Value> = Vec::new();
    let mut emitted: BTreeSet<String> = BTreeSet::new();
    for r in rows {
        let conn = r.get("conn").and_then(Value::as_str).unwrap_or("").to_string();
        let model = r.get("model").and_then(Value::as_str).unwrap_or("").to_string();
        let id = format!("{conn}/{model}");
        if member_set.contains(&id) {
            let key = normalized_model_key(&model);
            if emitted.insert(key.clone()) {
                let mut row = r.clone();
                if let Some(o) = row.as_object_mut() {
                    o.insert("ref".to_string(), Value::String(key.clone()));
                    o.insert("model".to_string(), Value::String(key.clone()));
                    o.insert("grouped".to_string(), Value::Bool(true));
                }
                out.push(row);
            }
        } else {
            out.push(r);
        }
    }
    out
}

/// Canonical grouped catalog rows from already-filtered `by_conn`:
/// one row per bare grouped key (`ref` = `model` = key, `grouped: true`,
/// `groupMembers: [conn/model]`), sorted by key. Strict groups (≥2
/// groupable members) plus singletons, honoring `model_split`,
/// `provider_groupable` ticks and `join_models` (via `grouped_keys` /
/// `grouped_members`). Judge-only `api=systemone` rows never reach here:
/// callers pass `direct_row_ok`-filtered `catalog.models_by_conn()` rows
/// (and drop caps-`api=systemone` rows caller-side, as proxy's advertised
/// pass does). Empty when `auto_group` is off.
pub fn grouped_catalog_rows(
    doc: &Value,
    by_conn: &BTreeMap<String, Vec<String>>,
) -> Vec<Value> {
    let g = grouping_of(doc);
    if !g.auto_group {
        return Vec::new();
    }
    // Strict groups (≥2) already honor ticks/split/joins.
    let mut by_key: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for gr in grouped_keys(doc, by_conn) {
        by_key.entry(gr.key).or_default().extend(gr.members);
    }
    // Singletons: lone remaining groupable member per key (same gate as
    // `grouped_members` fallback), only for keys not already strict.
    for (conn, models) in by_conn {
        if !provider_groupable(doc, &g, conn) {
            continue;
        }
        let mut sorted: Vec<&String> = models.iter().filter(|m| !m.trim().is_empty()).collect();
        sorted.sort();
        sorted.dedup();
        for model in sorted {
            let key = normalized_model_key(model);
            if key.is_empty() || model_split(&g, &key) || by_key.contains_key(&key) {
                continue;
            }
            let entry = by_key.entry(key).or_default();
            let pair = (conn.clone(), model.clone());
            if !entry.contains(&pair) {
                entry.push(pair);
            }
        }
    }
    // Auto-include: an active OpenCode connection opted into `autoIncludeFree`
    // contributes its `-free` catalog rows even when the provider is not
    // ticked; appended before the member sort so order inside a group
    // stays alphabetical.
    for (conn, models) in by_conn {
        if !auto_include_free_conn(doc, &g, conn) {
            continue;
        }
        for model in models {
            let model = model.trim();
            if !model.ends_with("-free") {
                continue;
            }
            let key = normalized_model_key(model);
            if key.is_empty() || model_split(&g, &key) {
                continue;
            }
            let members = by_key.entry(key).or_default();
            let pair = (conn.clone(), model.to_string());
            if !members.contains(&pair) {
                members.push(pair);
            }
        }
    }
    // Join-only keys (from join_models with no catalog member under a
    // ticked provider) still get their strict group via grouped_keys
    // above; join members that resolve to a singleton key already
    // landed there. Members sorted/deduped for stable output.
    by_key
        .into_iter()
        .map(|(key, mut members)| {
            members.sort();
            members.dedup();
            // I6: grouped row is private only if ALL members are
            // (the group can route any member). Registry caps are
            // not passed in, so privacy derives from the doc
            // (kind + base URL + forceZdr) — the same derivation
            // catalog stamps per-row. shortcut: upstream-marker
            // privacy (entry zdr fields) is invisible here; a
            // group whose only private signal is an upstream marker
            // reads false, upgrade by threading caps when callers pass them.
            let zdr_private = !members.is_empty()
                && members.iter().all(|(c, _)| crate::catalog::zdr_private_for_conn_doc(doc, c));
            serde_json::json!({
                "ref": key,
                "model": key,
                "grouped": true,
                "zdrPrivate": zdr_private,
                "groupMembers": members.iter().map(|(c, m)| format!("{c}/{m}")).collect::<Vec<_>>(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::ConnectionKind;
    use serde_json::json;

    fn doc_with(grouping: Value) -> Value {
        json!({
            "duskrouter": {
                "connections": {
                    "goa1": {"type": "opencode-go"},
                    "ore": {"type": "openrouter"},
                    "cust": {"type": "custom"},
                    "bridge": {"type": "claude-bridge"},
                },
                "grouping": grouping,
            }
        })
    }

    #[test]
    fn defaults_group_subscription_only() {
        // Payg default unticked: Claude/Gemini sign-in and
        // pay-as-you-go (OpenRouter, custom public) unchecked;
        // subscription (Go) checked. Ticked = grouped.
        let doc = doc_with(json!({}));
        let g = grouping_of(&doc);
        assert!(g.auto_group && !g.include_pay_as_you_go);
        assert!(provider_groupable(&doc, &g, "goa1"));
        assert!(!provider_groupable(&doc, &g, "bridge"), "claude bridge unchecked by default");
        assert!(!provider_groupable(&doc, &g, "ore"),
            "openrouter pay-as-you-go unchecked by default");
        assert!(!provider_groupable(&doc, &g, "cust"),
            "custom pay-as-you-go unchecked by default");
    }

    #[test]
    fn include_payg_forces_in_and_exclude_wins() {
        // DW2: the legacy includePayAsYouGo flag alone no longer
        // joins payg — the Auto-group tick (or include list) decides.
        let doc = doc_with(json!({"includePayAsYouGo": true}));
        let g = grouping_of(&doc);
        assert!(!provider_groupable(&doc, &g, "ore"),
            "legacy includePayAsYouGo alone does not join payg any more");
        let doc_ticked = doc_with(json!({"includePayAsYouGo": true}));
        let mut doc_ticked = doc_ticked;
        doc_ticked["duskrouter"]["dynamicWeighting"] = json!({"autoGroupProviders": ["ore"]});
        assert!(provider_groupable(&doc_ticked, &grouping_of(&doc_ticked), "ore"),
            "ticked payg groups regardless of the legacy flag");
        let doc2 = doc_with(json!({
            "includePayAsYouGo": true,
            "includeProviders": ["cust"],
            "excludeProviders": ["goa1"],
        }));
        let g2 = grouping_of(&doc2);
        assert!(provider_groupable(&doc2, &g2, "cust"));
        assert!(!provider_groupable(&doc2, &g2, "goa1"), "exclude wins over subscription");
    }

    #[test]
    fn bad_shapes_name_the_field() {
        let doc = doc_with(json!({"autoGroup": "yes"}));
        assert!(validate_grouping(&doc).unwrap_err().contains("autoGroup"));
        let doc2 = doc_with(json!({"joinModels": {"m": ["/model-only"]}}));
        assert!(validate_grouping(&doc2).unwrap_err().contains("joinModels"));
    }

    #[test]
    fn grouped_members_one_survives_after_shrink() {
        // FIX2-2: a saved grouped bare name must keep serving when only
        // one member still qualifies (the other provider was removed).
        // `grouped_members` returns that one groupable member; it
        // never returns excluded / pay-as-you-go / split members.
        let doc = doc_with(json!({}));
        let by_conn: BTreeMap<String, Vec<String>> = [
            ("goa1".to_string(), vec!["shared-model".to_string()]),
            ("bridge".to_string(), vec!["shared-model".to_string()]),
        ].into_iter().collect();
        // Dynamic Weighting: bridge (Claude sign-in) is Auto-group
        // unchecked by default, so goa1 alone does not group. With
        // both checked (explicit list) they group strictly again.
        assert!(grouped_keys(&doc, &by_conn).is_empty(), "unchecked bridge never groups by default");
        let checked = {
            let mut d = doc.clone();
            d["duskrouter"]["dynamicWeighting"] = json!({"autoGroupProviders": ["goa1", "bridge"]});
            d
        };
        assert_eq!(grouped_keys(&checked, &by_conn).len(), 1, "two checked members group strictly");
        let one_conn: BTreeMap<String, Vec<String>> =
            [("goa1".to_string(), vec!["shared-model".to_string()])].into_iter().collect();
        assert!(grouped_keys(&doc, &one_conn).is_empty(), "strict groups stay >=2 members");
        let one = grouped_members(&doc, &one_conn, "shared-model").expect("lone qualifying member");
        assert_eq!(one, vec![("goa1".to_string(), "shared-model".to_string())]);
        // Excluded provider never serves, even as the lone member.
        let excluded = doc_with(json!({"excludeProviders": ["goa1"]}));
        assert_eq!(grouped_members(&excluded, &one_conn, "shared-model"), None,
            "excluded lone member must not fall back");
        // DW2: an *unticked* pay-as-you-go provider never serves a
        // bare name. Ore is also unticked by default now (payg
        // default unticked) — see defaults_group_subscription_only.
        let payg_only: BTreeMap<String, Vec<String>> =
            [("ore".to_string(), vec!["shared-model".to_string()])].into_iter().collect();
        let unticked = {
            let mut d = doc.clone();
            d["duskrouter"]["dynamicWeighting"] = json!({"autoGroupProviders": ["goa1"]});
            d
        };
        assert_eq!(grouped_members(&unticked, &payg_only, "shared-model"), None,
            "unticked pay-as-you-go lone member must not fall back");
    }

    #[test]
    fn ticked_provider_groups_even_when_pay_as_you_go() {
        // DW2 fix 1: the Auto-group checkbox is sufficient. A ticked
        // pay-as-you-go provider groups without includePayAsYouGo;
        // an unticked one never groups. Explicit exclude still wins;
        // split still wins (covered by grouped_keys_respects_split_and_join).
        let mut doc = doc_with(json!({}));
        doc["duskrouter"]["dynamicWeighting"] =
            json!({"autoGroupProviders": ["ore", "goa1"]});
        let g = grouping_of(&doc);
        assert!(provider_groupable(&doc, &g, "ore"),
            "ticked OpenRouter groups without includePayAsYouGo");
        assert!(provider_groupable(&doc, &g, "goa1"));
        assert!(!provider_groupable(&doc, &g, "bridge"),
            "unticked Claude sign-in never groups");
        // Explicit exclude wins over a tick.
        let mut doc2 = doc_with(json!({"excludeProviders": ["ore"]}));
        doc2["duskrouter"]["dynamicWeighting"] =
            json!({"autoGroupProviders": ["ore", "goa1"]});
        let g2 = grouping_of(&doc2);
        assert!(!provider_groupable(&doc2, &g2, "ore"), "exclude wins over tick");
        // Grouped-keys level: ticked ore + goa1 form one strict group.
        let by_conn: BTreeMap<String, Vec<String>> = [
            ("ore".to_string(), vec!["shared-model".to_string()]),
            ("goa1".to_string(), vec!["shared-model".to_string()]),
        ].into_iter().collect();
        let groups = grouped_keys(&doc, &by_conn);
        assert_eq!(groups.len(), 1, "ticked payg + subscription group");
        assert_eq!(groups[0].members.len(), 2);
    }

    #[test]
    fn planned_opendesign_is_included_plan_for_grouping() {
        // DW2 fix 1: a provider with a plan set (OpenDesign od-go) is
        // an included plan, so it groups when ticked AND when the kind
        // default checks it — payg class must not exclude it.
        let doc = json!({
            "duskrouter": {
                "connections": {
                    "od-a": {"type": "open-design", "plan": "od-go"},
                    "ore": {"type": "openrouter"},
                    "goa1": {"type": "opencode-go"},
                },
                "grouping": {},
                "dynamicWeighting": {"autoGroupProviders": ["od-a", "goa1"]},
            }
        });
        let g = grouping_of(&doc);
        assert!(crate::connections::conn_has_plan(&doc, "od-a"),
            "od-a has a plan set");
        assert!(!crate::connections::conn_has_plan(&doc, "ore"),
            "openrouter has no plan set");
        assert!(provider_groupable(&doc, &g, "od-a"),
            "planned OpenDesign groups when ticked");
        // Kind-default path (no explicit list): planned OD still groups,
        // planless payg still needs the tick.
        let doc2 = json!({
            "duskrouter": {
                "connections": {
                    "od-a": {"type": "open-design", "plan": "od-go"},
                    "od-b": {"type": "open-design"},
                    "ore": {"type": "openrouter"},
                },
                "grouping": {},
            }
        });
        let g2 = grouping_of(&doc2);
        assert!(provider_groupable(&doc2, &g2, "od-a"),
            "planned OpenDesign ticks by default (included plan)");
        // Planless OD is pay-as-you-go: unticked by default, so it
        // does not group until the user ticks it.
        assert!(!provider_groupable(&doc2, &g2, "od-b"),
            "planless OpenDesign payg is unticked by default");
        assert!(crate::connections::is_included_plan(
            ConnectionKind::OpenDesign, true),
            "planned OD is an included plan for ordering");
        assert!(!crate::connections::is_included_plan(
            ConnectionKind::OpenDesign, false),
            "planless OD is pay-as-you-go for ordering");
    }

    #[test]
    fn grouped_keys_respects_split_and_join() {
        // Join members must be groupable: ore joins via an explicit
        // Auto-group tick (the legacy includePayAsYouGo flag alone
        // no longer makes a payg provider groupable).
        let mut doc = doc_with(json!({
            "splitModels": ["anthropic/shared-model"],
            "includePayAsYouGo": true,
            "joinModels": {"joined-model": ["ore/joined-model", "goa1/joined-model"]},
        }));
        doc["duskrouter"]["dynamicWeighting"] = json!({"autoGroupProviders": ["ore", "goa1"]});
        let mut by_conn: BTreeMap<String, Vec<String>> = BTreeMap::new();
        by_conn.insert("goa1".into(), vec!["shared-model".into(), "joined-model".into(), "solo".into()]);
        by_conn.insert("bridge".into(), vec!["shared-model".into()]);
        by_conn.insert("ore".into(), vec!["anthropic/shared-model".into(), "joined-model".into()]);
        let groups = grouped_keys(&doc, &by_conn);
        let keys: Vec<String> = groups.iter().map(|g| g.key.clone()).collect();
        assert!(!keys.contains(&"shared-model".to_string()), "split key never groups: {keys:?}");
        assert!(keys.contains(&"joined-model".to_string()), "join forces group: {keys:?}");
        assert!(!keys.contains(&"solo".to_string()));
    }

    #[test]
    fn grouped_catalog_rows_strict_singletons_and_exclusions() {
        // Ticked providers (DW auto-group list) group; unticked never.
        let doc = json!({
            "duskrouter": {
                "connections": {
                    "opencode-go": {"type": "opencode-go"},
                    "opencode": {"type": "opencode-go"},
                    "opendesign": {"type": "opendesign", "plan": "od-go"},
                    "openrouter": {"type": "openrouter"},
                },
                "grouping": {},
                "dynamicWeighting": {"autoGroupProviders": ["opencode-go", "opencode", "opendesign"]},
            }
        });
        let mut by_conn: BTreeMap<String, Vec<String>> = BTreeMap::new();
        by_conn.insert("opencode-go".into(), vec!["muse-ember-1.1".into(), "x-free".into()]);
        by_conn.insert("opencode".into(), vec!["muse-ember-1.1".into()]);
        by_conn.insert("opendesign".into(), vec!["muse-ember-1.1".into()]);
        // Unticked openrouter never joins the group; its row is caller-filtered
        // like `api=systemone` judge rows (direct_row_ok / caller caps check).
        by_conn.insert("openrouter".into(), vec!["muse-ember-1.1".into(), "judge".into()]);

        let rows = grouped_catalog_rows(&doc, &by_conn);
        let keys: Vec<&str> = rows.iter().filter_map(|r| r.get("ref").and_then(Value::as_str)).collect();
        assert_eq!(keys, vec!["muse-ember-1.1", "x"], "sorted bare keys, unticked excluded: {rows:?}");
        let muse = rows.iter().find(|r| r["ref"] == "muse-ember-1.1").expect("muse row");
        assert_eq!(muse["model"], "muse-ember-1.1");
        assert_eq!(muse["grouped"], true);
        let members: Vec<&str> = muse["groupMembers"].as_array().expect("groupMembers")
            .iter().filter_map(Value::as_str).collect();
        assert_eq!(members.len(), 3, "3 ticked groupMembers: {members:?}");
        assert!(members.contains(&"opencode-go/muse-ember-1.1"));
        assert!(members.contains(&"opencode/muse-ember-1.1"));
        assert!(members.contains(&"opendesign/muse-ember-1.1"));
        assert!(!members.iter().any(|m| m.starts_with("openrouter/")), "unticked excluded: {members:?}");
        let x = rows.iter().find(|r| r["ref"] == "x").expect("x singleton row");
        assert_eq!(x["model"], "x");
        assert_eq!(x["grouped"], true);
        let xm: Vec<&str> = x["groupMembers"].as_array().expect("groupMembers")
            .iter().filter_map(Value::as_str).collect();
        assert_eq!(xm, vec!["opencode-go/x-free"]);

        // split_models honored: split key emits no grouped row for it.
        let mut split_doc = doc.clone();
        split_doc["duskrouter"]["grouping"] = json!({"splitModels": ["muse-ember-1.1"]});
        let split_rows = grouped_catalog_rows(&split_doc, &by_conn);
        let skeys: Vec<&str> = split_rows.iter().filter_map(|r| r.get("ref").and_then(Value::as_str)).collect();
        assert!(!skeys.contains(&"muse-ember-1.1"), "split key must not group: {split_rows:?}");
        assert!(skeys.contains(&"x"), "non-split singleton remains: {split_rows:?}");

        // autoGroup off -> empty.
        let mut off_doc = doc.clone();
        off_doc["duskrouter"]["grouping"] = json!({"autoGroup": false});
        assert!(grouped_catalog_rows(&off_doc, &by_conn).is_empty());
    }

    #[test]
    fn grouped_rows_zdr_private_all_members_rule() {
        let mut doc = json!({
            "duskrouter": {
                "connections": {
                    "loc": {"type": "custom", "baseUrl": "http://127.0.0.1:11434/v1"},
                    "loc2": {"type": "custom", "baseUrl": "http://192.168.1.9:8000/v1"},
                    "pub": {"type": "custom", "baseUrl": "https://api.example.com/v1"},
                },
                "grouping": {"includeProviders": ["loc", "loc2", "pub"], "includePayAsYouGo": true},
            }
        });
        let mut by_conn: BTreeMap<String, Vec<String>> = BTreeMap::new();
        by_conn.insert("loc".into(), vec!["shared".into(), "only-local".into()]);
        by_conn.insert("loc2".into(), vec!["shared".into()]);
        by_conn.insert("pub".into(), vec!["mixed".into()]);
        by_conn.insert("loc".into(), vec!["shared".into(), "only-local".into(), "mixed".into()]);
        let rows = grouped_catalog_rows(&doc, &by_conn);
        let get = |k: &str| rows.iter().find(|r| r["ref"] == k).expect(k).clone();
        assert_eq!(get("shared")["zdrPrivate"], true, "all members local: {rows:?}");
        assert_eq!(get("only-local")["zdrPrivate"], true, "singleton local: {rows:?}");
        assert_eq!(get("mixed")["zdrPrivate"], false, "one public member poisons group: {rows:?}");
        // Global forceZdr=false + public custom with no local base: still false.
        doc["duskrouter"]["forceZdr"] = json!(false);
        let rows2 = grouped_catalog_rows(&doc, &by_conn);
        let mixed2 = rows2.iter().find(|r| r["ref"] == "mixed").expect("mixed2");
        assert_eq!(mixed2["zdrPrivate"], false);
    }

    #[test]
    fn auto_include_free_adds_go_free_rows_only_when_active_and_enabled() {
        let doc = json!({
            "duskrouter": {
                "connections": {
                    "go1": {"type": "opencode-go", "plan": "go", "autoIncludeFree": true},
                },
                "grouping": {},
                "dynamicWeighting": {"autoGroupProviders": []},
            }
        });
        let mut by_conn: BTreeMap<String, Vec<String>> = BTreeMap::new();
        by_conn.insert("go1".into(), vec!["deepseek-v4.1-flash-free".into()]);
        // Go provider unticked: without autoIncludeFree no grouped row.
        let rows = grouped_catalog_rows(&doc, &by_conn);
        let row = rows
            .iter()
            .find(|r| r["ref"] == "deepseek-v4.1-flash")
            .expect("autoIncludeFree adds the -free row under its normalized key");
        let members: Vec<&str> = row["groupMembers"]
            .as_array()
            .expect("groupMembers")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(members, vec!["go1/deepseek-v4.1-flash-free"]);
        // Routing /v1/models expansion must also reach the auto-included
        // unticked-Go member, not only the GUI picker rows.
        assert_eq!(
            grouped_members(&doc, &by_conn, "deepseek-v4.1-flash"),
            Some(vec![("go1".to_string(), "deepseek-v4.1-flash-free".to_string())]),
            "grouped_members must resolve the unticked auto-included -free member"
        );

        // autoIncludeFree:false -> absent.
        let mut off = doc.clone();
        off["duskrouter"]["connections"]["go1"]["autoIncludeFree"] = json!(false);
        assert!(
            !grouped_catalog_rows(&off, &by_conn)
                .iter()
                .any(|r| r["ref"] == "deepseek-v4.1-flash"),
            "autoIncludeFree:false must not add the -free row"
        );
        assert_eq!(grouped_members(&off, &by_conn, "deepseek-v4.1-flash"), None);

        // Inactive connection -> absent.
        let mut inactive = doc.clone();
        inactive["duskrouter"]["connections"]["go1"]["enabled"] = json!(false);
        assert!(
            !grouped_catalog_rows(&inactive, &by_conn)
                .iter()
                .any(|r| r["ref"] == "deepseek-v4.1-flash"),
            "inactive connection must not add the -free row"
        );
        assert_eq!(grouped_members(&inactive, &by_conn, "deepseek-v4.1-flash"), None);
    }

    #[test]
    fn auto_include_free_adds_zen_free_rows_only_when_active_and_enabled() {
        let doc = json!({
            "duskrouter": {
                "connections": {
                    "opencode-zen": {"type": "opencode-zen", "autoIncludeFree": true},
                },
                "grouping": {},
                "dynamicWeighting": {"autoGroupProviders": []},
            }
        });
        let mut by_conn: BTreeMap<String, Vec<String>> = BTreeMap::new();
        by_conn.insert(
            "opencode-zen".into(),
            vec![
                "deepseek-v4.1-flash".into(),
                "deepseek-v4.1-flash-free".into(),
                "muse-ember-1.1-free".into(),
            ],
        );
        // Unticked Zen provider: autoIncludeFree adds its -free rows to
        // the grouped output under their normalized keys, never the paid row.
        let rows = grouped_catalog_rows(&doc, &by_conn);
        let ds = rows
            .iter()
            .find(|r| r["ref"] == "deepseek-v4.1-flash")
            .expect("autoIncludeFree adds the Zen -free row under its normalized key");
        assert_eq!(
            ds["groupMembers"],
            json!(["opencode-zen/deepseek-v4.1-flash-free"]),
            "only the -free Zen row is auto-included, not the paid Zen row"
        );
        let muse = rows
            .iter()
            .find(|r| r["ref"] == "muse-ember-1.1")
            .expect("autoIncludeFree adds the Zen muse -free row");
        assert_eq!(
            muse["groupMembers"],
            json!(["opencode-zen/muse-ember-1.1-free"])
        );
        assert_eq!(
            grouped_members(&doc, &by_conn, "deepseek-v4.1-flash"),
            Some(vec![("opencode-zen".to_string(), "deepseek-v4.1-flash-free".to_string())]),
            "grouped_members resolves the unticked auto-included Zen -free member"
        );
        assert_eq!(
            grouped_members(&doc, &by_conn, "muse-ember-1.1"),
            Some(vec![("opencode-zen".to_string(), "muse-ember-1.1-free".to_string())])
        );

        // autoIncludeFree:false -> absent.
        let mut off = doc.clone();
        off["duskrouter"]["connections"]["opencode-zen"]["autoIncludeFree"] = json!(false);
        assert!(
            !grouped_catalog_rows(&off, &by_conn)
                .iter()
                .any(|r| r["ref"] == "deepseek-v4.1-flash"),
            "autoIncludeFree:false must not add Zen -free rows"
        );
        assert_eq!(grouped_members(&off, &by_conn, "deepseek-v4.1-flash"), None);
        assert_eq!(grouped_members(&off, &by_conn, "muse-ember-1.1"), None);

        // Inactive connection -> absent.
        let mut inactive = doc.clone();
        inactive["duskrouter"]["connections"]["opencode-zen"]["enabled"] = json!(false);
        assert!(
            !grouped_catalog_rows(&inactive, &by_conn)
                .iter()
                .any(|r| r["ref"] == "deepseek-v4.1-flash"),
            "inactive Zen connection must not add -free rows"
        );
        assert_eq!(grouped_members(&inactive, &by_conn, "deepseek-v4.1-flash"), None);
    }

    #[test]
    fn custom_free_model_joins_paid_group_only_when_ticked() {
        // #30: 100millionseek's deepseek-v4.1-flash-free folds into the
        // deepseek-v4.1-flash group when its Auto-group box is ticked and
        // drops out of the group when unticked.
        let mut doc = json!({
            "duskrouter": {
                "connections": {
                    "100millionseek": {"type": "custom", "baseUrl": "https://example.test/v1"},
                    "opencode": {"type": "opencode-go"},
                },
                "grouping": {},
                "dynamicWeighting": {"autoGroupProviders": ["100millionseek", "opencode"]},
            }
        });
        let mut by_conn: BTreeMap<String, Vec<String>> = BTreeMap::new();
        by_conn.insert("100millionseek".into(), vec!["deepseek-v4.1-flash-free".into()]);
        by_conn.insert("opencode".into(), vec!["deepseek-v4.1-flash".into()]);
        let groups = grouped_keys(&doc, &by_conn);
        assert_eq!(groups.len(), 1, "ticked custom -free member joins the group");
        assert_eq!(groups[0].key, "deepseek-v4.1-flash");
        assert_eq!(groups[0].members.len(), 2);
        assert!(groups[0].members.iter().any(|(c, m)| c == "100millionseek" && m == "deepseek-v4.1-flash-free"));
        // Unticked: the custom provider drops out; one remaining member is
        // not a strict group.
        doc["duskrouter"]["dynamicWeighting"] = json!({"autoGroupProviders": ["opencode"]});
        assert!(grouped_keys(&doc, &by_conn).is_empty(), "unticked custom -free provider is excluded from the group");
    }

    #[test]
    fn auto_include_free_honours_connection_type_and_plan_markers() {
        for (id, entry) in [
            ("go-ct", json!({"connectionType": "opencode-go", "autoIncludeFree": true})),
            ("go-plan", json!({"plan": "go", "autoIncludeFree": true})),
            ("zen-ct", json!({"connectionType": "opencode-zen", "autoIncludeFree": true})),
        ] {
            let doc = json!({
                "duskrouter": {
                    "connections": {id.clone(): entry},
                    "grouping": {},
                    "dynamicWeighting": {"autoGroupProviders": []},
                }
            });
            let mut by_conn: BTreeMap<String, Vec<String>> = BTreeMap::new();
            by_conn.insert(id.to_string(), vec!["deepseek-v4.1-flash-free".into()]);
            let rows = grouped_catalog_rows(&doc, &by_conn);
            let row = rows
                .iter()
                .find(|r| r["ref"] == "deepseek-v4.1-flash")
                .unwrap_or_else(|| panic!("{id}: autoIncludeFree adds the -free row"));
            assert_eq!(row["groupMembers"], json!([format!("{id}/deepseek-v4.1-flash-free")]));
            assert_eq!(
                grouped_members(&doc, &by_conn, "deepseek-v4.1-flash"),
                Some(vec![(id.to_string(), "deepseek-v4.1-flash-free".to_string())]),
                "{id}: grouped_members resolves the auto-included member"
            );
        }
    }
}
