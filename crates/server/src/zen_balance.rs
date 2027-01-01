//! Zen funds gate for paid-Zen inclusion (plan Task 5).
//!
//! A paid OpenCode Zen catalog row is included by default only when the
//! Zen account has funds. The manual `funded` flag on an `opencode-zen`
//! connection entry (`duskrouter.connections.<id>.funded`) is the
//! authoritative signal: the authenticated models listing only proves
//! which paid models exist, not that the account carries a balance
//! (Critical 3), so a `zen_balance` row derived from that listing is not
//! treated as entitlement. A real balance signal (`Some(true)` from a
//! balance endpoint) still counts when present.

use serde_json::Value;
use std::collections::HashSet;

use crate::connections::ConnectionKind;

/// Manual `funded` flag on a connection entry (default false).
pub fn manual_funded(conn_entry: &Value) -> bool {
    crate::connections::connection_funded(conn_entry)
}

/// Effective Zen funds: explicit `funded: true`, otherwise a real
/// positive balance signal (`Some(true)`). A listing heuristic never
/// reaches this as `Some(true)` (Critical 3).
pub fn effective_funded(manual: bool, balance: Option<bool>) -> bool {
    manual || balance == Some(true)
}

/// Enabled `opencode-zen` connection ids whose manual `funded` flag is set.
pub fn funded_zen_conn_ids(doc: &Value) -> HashSet<String> {
    let mut out = HashSet::new();
    let Some(conns) = doc
        .pointer("/duskrouter/connections")
        .and_then(Value::as_object)
    else {
        return out;
    };
    for (id, entry) in conns {
        let kind = ConnectionKind::parse(entry.get("type").and_then(Value::as_str).unwrap_or(""));
        if kind == ConnectionKind::OpenCodeZen
            && crate::config_store::connection_enabled(entry)
            && manual_funded(entry)
        {
            out.insert(id.clone());
        }
    }
    out
}

/// Whether `conn_id` is a configured, enabled `opencode-zen` connection
/// with the manual `funded` flag set.
pub fn manual_funded_conn(doc: &Value, conn_id: &str) -> bool {
    let Some(entry) = doc
        .pointer("/duskrouter/connections")
        .and_then(|c| c.get(conn_id))
    else {
        return false;
    };
    let kind = ConnectionKind::parse(entry.get("type").and_then(Value::as_str).unwrap_or(""));
    kind == ConnectionKind::OpenCodeZen
        && crate::config_store::connection_enabled(entry)
        && manual_funded(entry)
}

/// Gate for paid-Zen inclusion: true only when `conn_id` is a
/// configured, enabled `opencode-zen` connection and either its manual
/// `funded` flag is set or `store` holds a fresh positive `zen_balance`
/// row. Unknown/non-Zen connections and funded=0 accounts return false.
pub fn paid_zen_included(
    doc: &Value,
    conn_id: &str,
    store: Option<&crate::store::Store>,
    now_ms: i64,
) -> bool {
    let Some(entry) = doc
        .pointer("/duskrouter/connections")
        .and_then(|c| c.get(conn_id))
    else {
        return false;
    };
    let kind = ConnectionKind::parse(entry.get("type").and_then(Value::as_str).unwrap_or(""));
    if kind != ConnectionKind::OpenCodeZen || !crate::config_store::connection_enabled(entry) {
        return false;
    }
    let balance =
        store.and_then(|s| crate::catalog::zen_entitlement_from_store(s, conn_id, now_ms));
    effective_funded(manual_funded(entry), balance)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{AllowanceRow, Store};
    use serde_json::json;

    fn zen_doc(funded: Option<bool>) -> serde_json::Value {
        let mut conn = json!({"type": "opencode-zen", "baseUrl": "https://opencode.ai/inference"});
        if let Some(f) = funded {
            conn["funded"] = json!(f);
        }
        json!({
            "duskrouter": {
                "connections": {
                    "zen": conn,
                    "go": {"type": "opencode-go"}
                }
            }
        })
    }

    fn balance_row(conn: &str, entitled: bool, fetched_ms: i64) -> AllowanceRow {
        AllowanceRow {
            conn: conn.to_string(),
            window: "zen_balance".to_string(),
            remaining_pct: Some(if entitled { 1.0 } else { 0.0 }),
            fetched_ms: Some(fetched_ms),
            raw_json: Some(json!({"payg_entitled": entitled}).to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn funded_flag_includes_or_excludes_paid_zen_models() {
        let now = 1_800_000_000_000i64;
        assert!(
            paid_zen_included(&zen_doc(Some(true)), "zen", None, now),
            "funded:true includes paid Zen models by default"
        );
        assert!(
            !paid_zen_included(&zen_doc(Some(false)), "zen", None, now),
            "funded:false excludes paid Zen models"
        );
        assert!(
            !paid_zen_included(&zen_doc(None), "zen", None, now),
            "absent flag excludes paid Zen models"
        );
    }

    #[test]
    fn positive_balance_includes_and_zero_balance_excludes() {
        let now = 1_800_000_000_000i64;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .record_allowance(vec![balance_row("zen", true, now)])
            .unwrap();
        assert!(
            paid_zen_included(&zen_doc(None), "zen", Some(&store), now),
            "fresh positive balance includes paid Zen models"
        );
        // Stale balance drops out (freshness window).
        assert!(
            !paid_zen_included(&zen_doc(None), "zen", Some(&store), now + 10 * 60 * 1000),
            "stale balance excludes paid Zen models"
        );
        store
            .record_allowance(vec![balance_row("zen", false, now)])
            .unwrap();
        assert!(
            !paid_zen_included(&zen_doc(None), "zen", Some(&store), now),
            "zero balance excludes paid Zen models"
        );
        store.shutdown().unwrap();
    }

    #[test]
    fn no_zen_connection_means_no_paid_zen_rows() {
        let now = 1_800_000_000_000i64;
        let no_zen =
            json!({"duskrouter": {"connections": {"go": {"type": "opencode-go", "funded": true}}}});
        assert!(
            !paid_zen_included(&no_zen, "zen", None, now),
            "no Zen connection -> no paid-Zen rows"
        );
        assert!(
            !paid_zen_included(&zen_doc(Some(true)), "missing-id", None, now),
            "unknown connection id -> no paid-Zen rows"
        );
        let disabled = json!({
            "duskrouter": {"connections": {"zen": {"type": "opencode-zen", "enabled": false, "funded": true}}}
        });
        assert!(
            !paid_zen_included(&disabled, "zen", None, now),
            "disabled Zen connection -> no paid-Zen rows"
        );
    }
}
