//! Share-Go-accounts expansion (pure): when `auto.shareGoAccounts` is on
//! (absent = on, `false` = off), every Go ref `P/M[#v]` in a role route,
//! an `auto.tiers` list, or a named router's tier list gains, right after
//! it, the same model on every other connected Go account `Q` whose bare
//! `Q/M` key is in the host's active refs. Twins join the share group
//! holding the source ref (extending it) or a new group when the source
//! is ungrouped. Listed refs are never duplicated, moved, or regrouped,
//! and the first entry of a list is unchanged. The input was already
//! validated by the caller; expanded lists may exceed the written
//! 7-model limit and must never go back through validation.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::config::parse_ref_value;
use crate::{canon_variant, ModelRef};

fn is_go_provider(p: &str) -> bool {
    p == "opencode-go" || p.starts_with("opencode-go-")
}

fn canon_string(r: &ModelRef) -> String {
    match canon_variant(&r.variant) {
        Some(v) => format!("{}/{model}#{v}", r.provider, model = r.model),
        None => format!("{}/{}", r.provider, r.model),
    }
}

struct Active {
    /// Bare "provider/model" keys (variant ignored).
    bare: HashSet<String>,
    /// Go provider ids in first-appearance order.
    go_providers: Vec<String>,
}

fn parse_active(list: &[String]) -> Active {
    let mut bare = HashSet::new();
    let mut go_providers: Vec<String> = Vec::new();
    for entry in list {
        let Some(r) = parse_ref_value(&Value::String(entry.clone())) else {
            continue;
        };
        bare.insert(format!("{}/{}", r.provider, r.model));
        if is_go_provider(&r.provider) && !go_providers.contains(&r.provider) {
            go_providers.push(r.provider.clone());
        }
    }
    Active { bare, go_providers }
}

/// Switch value: only an explicit false (boolean or the string "false",
/// trimmed, any case) is off; absent or anything else is on. Mirrors the
/// wasm panel form (`share_switch_for_form`).
fn switch_value_on(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.trim().eq_ignore_ascii_case("false"),
        _ => true,
    }
}

fn switch_on(doc: &Value) -> bool {
    if let Some(auto) = doc.get("auto") {
        return switch_value_on(auto.get("shareGoAccounts"));
    }
    switch_value_on(doc.get("shareGoAccounts"))
}

fn entry_ref(v: &Value) -> Option<ModelRef> {
    parse_ref_value(v)
}

fn twin_entry(source: &Value, source_ref: &ModelRef, q: &str) -> Value {
    let canon = canon_string(&ModelRef {
        provider: q.to_string(),
        model: source_ref.model.clone(),
        variant: source_ref.variant.clone(),
        cost_per_1k: None,
    });
    match source {
        Value::Object(map) => {
            // Keep the source object's shape/keys (costPer1k included);
            // only the provider (and a canonical variant) change.
            let mut m = map.clone();
            // Update every provider key present (an object carrying both
            // `providerID` and `provider` must not keep a stale twin); add
            // `provider` only when neither key exists.
            let mut updated = false;
            if m.contains_key("providerID") {
                m.insert("providerID".to_string(), json!(q));
                updated = true;
            }
            if m.contains_key("provider") {
                m.insert("provider".to_string(), json!(q));
                updated = true;
            }
            if !updated {
                m.insert("provider".to_string(), json!(q));
            }
            match canon_variant(&source_ref.variant) {
                Some(v) => {
                    m.insert("variant".to_string(), json!(v));
                }
                None => {
                    m.remove("variant");
                }
            }
            Value::Object(m)
        }
        _ => Value::String(canon),
    }
}

/// Expand one ref list, joining twins into `groups` (the list's share
/// groups, mutated only when a twin is inserted). Returns the new list.
fn expand_list(list: &[Value], groups: &mut Vec<Vec<Value>>, active: &Active) -> Vec<Value> {
    let mut existing: HashSet<String> = list.iter().filter_map(entry_ref).map(|r| canon_string(&r)).collect();
    let mut out: Vec<Value> = Vec::with_capacity(list.len());
    for entry in list {
        out.push(entry.clone());
        let Some(src) = entry_ref(entry) else { continue };
        if !is_go_provider(&src.provider) {
            continue;
        }
        let src_canon = canon_string(&src);
        let mut twins: Vec<(String, Value)> = Vec::new();
        for q in &active.go_providers {
            if q == &src.provider {
                continue;
            }
            if !active.bare.contains(&format!("{}/{model}", q, model = src.model)) {
                continue;
            }
            let twin_canon = canon_string(&ModelRef {
                provider: q.clone(),
                model: src.model.clone(),
                variant: src.variant.clone(),
                cost_per_1k: None,
            });
            if existing.contains(&twin_canon) {
                continue;
            }
            existing.insert(twin_canon.clone());
            twins.push((twin_canon, twin_entry(entry, &src, q)));
        }
        if twins.is_empty() {
            continue;
        }
        for (_, twin) in &twins {
            out.push(twin.clone());
        }
        let canon_of = |v: &Value| entry_ref(v).map(|r| canon_string(&r));
        let target = groups
            .iter()
            .position(|g| g.iter().any(|m| canon_of(m).as_deref() == Some(src_canon.as_str())));
        match target {
            Some(gi) => {
                for (twin_canon, _) in &twins {
                    if !groups[gi].iter().any(|m| canon_of(m).as_deref() == Some(twin_canon.as_str())) {
                        groups[gi].push(Value::String(twin_canon.clone()));
                    }
                }
            }
            None => {
                let mut group = vec![Value::String(src_canon)];
                for (twin_canon, _) in &twins {
                    group.push(Value::String(twin_canon.clone()));
                }
                groups.push(group);
            }
        }
    }
    out
}

/// Take an object-valued `key` out of `holder`, returning (map, was_object)
/// plus any non-object value to restore verbatim when nothing changed.
fn take_object(holder: &mut Map<String, Value>, key: &str) -> (Map<String, Value>, bool, Option<Value>) {
    match holder.remove(key) {
        Some(Value::Object(m)) => (m, true, None),
        Some(other) => (Map::new(), false, Some(other)),
        None => (Map::new(), false, None),
    }
}

fn put_object(holder: &mut Map<String, Value>, key: &str, map: Map<String, Value>, was_object: bool, preserved: Option<Value>, changed: bool) {
    if was_object || changed {
        holder.insert(key.to_string(), Value::Object(map));
    } else if let Some(prev) = preserved {
        holder.insert(key.to_string(), prev);
    }
}

fn groups_of(map: &Map<String, Value>, key: &str) -> Vec<Vec<Value>> {
    map.get(key)
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|g| g.as_array().map(|a| a.clone())).collect())
        .unwrap_or_default()
}

/// Expand every list in a `{name: [refs]}` object (routes or tiers),
/// joining twins into the sibling `shareGroups` object keyed by name.
fn expand_named_lists(holder: &mut Map<String, Value>, list_key: &str, active: &Active) {
    let Some(lists_v) = holder.remove(list_key) else { return };
    let Some(lists) = lists_v.as_object().cloned() else {
        holder.insert(list_key.to_string(), lists_v);
        return;
    };
    let (mut groups_map, was_object, preserved) = take_object(holder, "shareGroups");
    let mut changed = false;
    let mut new_lists = Map::new();
    for (name, list_v) in lists {
        let Some(list) = list_v.as_array().cloned() else {
            new_lists.insert(name, list_v);
            continue;
        };
        let mut groups = groups_of(&groups_map, &name);
        let expanded = expand_list(&list, &mut groups, active);
        if expanded.len() != list.len() {
            changed = true;
            groups_map.insert(
                name.clone(),
                Value::Array(groups.iter().map(|g| Value::Array(g.clone())).collect()),
            );
        }
        new_lists.insert(name, Value::Array(expanded));
    }
    holder.insert(list_key.to_string(), Value::Object(new_lists));
    put_object(holder, "shareGroups", groups_map, was_object, preserved, changed);
}

fn expand_auto_block(block: &mut Map<String, Value>, active: &Active) {
    expand_named_lists(block, "tiers", active);
    if let Some(routers) = block.get_mut("routers").and_then(Value::as_object_mut) {
        for router in routers.values_mut() {
            if let Some(router_obj) = router.as_object_mut() {
                expand_named_lists(router_obj, "tiers", active);
            }
        }
    }
}

/// Expand a merged doc (`routes`/`shareGroups` + `auto` block), an
/// auto-only block (`tiers`/`routers` at top level), or a selector-only
/// view (`routes`/`shareGroups`). Switch off or no usable active refs is
/// the identity. The input document is never mutated.
pub fn expand_go_accounts(doc: &Value, active_refs: &[String]) -> Value {
    let active = parse_active(active_refs);
    if !switch_on(doc) || active.bare.is_empty() {
        return doc.clone();
    }
    let mut out = doc.clone();
    let Some(obj) = out.as_object_mut() else { return out };
    expand_named_lists(obj, "routes", &active);
    if obj.contains_key("auto") {
        if let Some(auto) = obj.get_mut("auto").and_then(Value::as_object_mut) {
            expand_auto_block(auto, &active);
        }
    } else if obj.contains_key("tiers") || obj.contains_key("routers") {
        expand_auto_block(obj, &active);
    }
    out
}
