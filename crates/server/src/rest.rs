//! Shared 60 s rest tracker for decision-judge targets (internal judge
//! client + System One active-alias path) and later audio chains.
//! Keys are `target_rest_key(url, model)` so both judge paths mark /
//! skip the identical resting target. A failure marks the key; it
//! stays skipped until the TTL expires, then the normal order tries
//! it again (automatic return to the preferred target).
//!
//! Poison-safe: a poisoned mutex recovers the inner map via
//! `into_inner()` instead of panicking — rest state is best-effort
//! cooldown state, never worth crashing a request path over.

use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const REST_TTL: Duration = Duration::from_secs(60);

pub struct RestTracker {
    map: Mutex<BTreeMap<String, (Instant, Option<String>)>>,
}

impl RestTracker {
    pub const fn new() -> Self {
        Self {
            map: Mutex::new(BTreeMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, (Instant, Option<String>)>> {
        self.map.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn is_resting_at(&self, key: &str, now: Instant) -> bool {
        let mut guard = self.lock();
        match guard.get(key) {
            Some((until, _)) if *until > now => true,
            Some(_) => {
                guard.remove(key);
                false
            }
            None => false,
        }
    }

    pub fn mark_at(&self, key: &str, now: Instant, ttl: Duration) {
        let mut guard = self.lock();
        guard.insert(key.to_string(), (now + ttl, None));
    }

    pub fn clear(&self, key: &str) {
        self.lock().remove(key);
    }

    pub fn is_resting(&self, key: &str) -> bool {
        self.is_resting_at(key, Instant::now())
    }

    pub fn mark(&self, key: &str) {
        self.mark_at(key, Instant::now(), REST_TTL);
    }

    pub fn mark_reason(&self, key: &str, reason: &str) {
        let mut guard = self.lock();
        guard.insert(
            key.to_string(),
            (Instant::now() + REST_TTL, Some(reason.to_string())),
        );
    }

    /// Stored reason only while resting; expired entries are dropped
    /// and report `None`.
    pub fn reason(&self, key: &str) -> Option<String> {
        let now = Instant::now();
        let mut guard = self.lock();
        match guard.get(key) {
            Some((until, reason)) if *until > now => reason.clone(),
            Some(_) => {
                guard.remove(key);
                None
            }
            None => None,
        }
    }

    /// Snapshot for any resting target serving `model` (the key's
    /// model part after the last `|`): `(reason, remaining)` for the
    /// longest-lived live entry, pruning expired ones. Lets the GUI
    /// show why a judge row is resting without knowing its URL.
    pub fn snapshot_for_model(&self, model: &str) -> Option<(String, Duration)> {
        let want = model.trim();
        let now = Instant::now();
        let mut guard = self.lock();
        guard.retain(|_, (until, _)| *until > now);
        let mut best: Option<(String, Duration)> = None;
        for (key, (until, reason)) in guard.iter() {
            if key.rsplit('|').next().unwrap_or("") == want {
                let remaining = until.duration_since(now);
                if best.as_ref().map_or(true, |(_, b)| remaining > *b) {
                    best = Some((
                        reason.clone().unwrap_or_default(),
                        remaining,
                    ));
                }
            }
        }
        best
    }

    pub fn clear_all(&self) {
        self.lock().clear();
    }
}

impl Default for RestTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared resting state for internal judge + System One active-alias
/// targets, keyed by `target_rest_key`.
pub static JEV_REST: RestTracker = RestTracker::new();

/// Canonical shared identity for a judge target. Both the internal
/// judge client and the System One active-alias path use this key so
/// a target marked by one path is skipped by the other.
pub fn target_rest_key(url: &str, model: &str) -> String {
    format!("{}|{}", url.trim().trim_end_matches('/'), model.trim())
}

/// Base URL for a fallback connection: configured `baseUrl`/
/// `base_url` (trimmed, non-empty) wins; otherwise the connection
/// kind's default base from `connection_defaults`.
fn fallback_base_url(entry: &Value, kind: &crate::connections::ConnectionKind) -> String {
    if let Some(b) = entry
        .get("baseUrl")
        .and_then(Value::as_str)
        .or_else(|| entry.get("base_url").and_then(Value::as_str))
    {
        let b = b.trim().trim_end_matches('/');
        if !b.is_empty() {
            return b.to_string();
        }
    }
    let mut cfg = crate::connections::connection_defaults("", kind);
    cfg = crate::connections::with_base_url(cfg, "");
    cfg.base_url.trim_end_matches('/').to_string()
}

/// One `JevFallbackConn` per `duskrouter.connections` entry (id,
/// `ConnectionKind::parse(type)`, configured base URL or kind
/// default, key from `key_for(id)`). Shared by `api.rs` and
/// `systemone.rs` so cloud-resolved bases agree.
pub fn fallback_conns_from_doc(
    doc: &Value,
    key_for: &dyn Fn(&str) -> Option<String>,
) -> Vec<crate::jev::JevFallbackConn> {
    let Some(conns) = doc
        .get("duskrouter")
        .and_then(|d| d.get("connections"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(conns.len());
    for (id, entry) in conns {
        if !crate::config_store::connection_enabled(entry) {
            continue;
        }
        let ty = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let kind = crate::connections::ConnectionKind::parse(ty);
        let base_url = fallback_base_url(entry, &kind);
        let api_key = key_for(id).filter(|k| !k.trim().is_empty());
        out.push(crate::jev::JevFallbackConn {
            id: id.clone(),
            kind,
            base_url,
            api_key,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rest_tracker_marks_skips_and_expires() {
        let tracker = RestTracker::new();
        let t0 = Instant::now();
        tracker.mark_at("u|m", t0, Duration::from_secs(60));
        assert!(tracker.is_resting_at("u|m", t0 + Duration::from_secs(59)));
        assert!(!tracker.is_resting_at("u|m", t0 + Duration::from_secs(60)));
        // shorter ttl boundary: expired exactly at t0 + ttl
        tracker.mark_at("u|m", t0, Duration::from_secs(5));
        assert!(tracker.is_resting_at("u|m", t0 + Duration::from_secs(4)));
        assert!(!tracker.is_resting_at("u|m", t0 + Duration::from_secs(5)));
        // clear removes a live entry
        tracker.mark_at("u|m", t0, Duration::from_secs(60));
        assert!(tracker.is_resting_at("u|m", t0));
        tracker.clear("u|m");
        assert!(!tracker.is_resting_at("u|m", t0));
        // mark_reason / reason only while resting; expiry drops it
        tracker.mark_reason("k", "connect");
        assert_eq!(tracker.reason("k").as_deref(), Some("connect"));
        assert!(tracker.is_resting("k"));
        tracker.mark_at("k", t0, Duration::from_secs(1));
        // entry expiry at t0+1 is in the past relative to now for reason()
        assert_eq!(tracker.reason("k"), None);
        // target_rest_key trims trailing slash
        assert_eq!(target_rest_key("http://x/v1/", "m"), "http://x/v1|m");
        assert_eq!(target_rest_key("http://x/v1", "m"), "http://x/v1|m");
        assert_eq!(target_rest_key("http://x/", "m"), target_rest_key("http://x", "m"));
        // whitespace-padded stored url/model (hand-edited config) shares
        // the canonical key with the trimmed System One alias path
        assert_eq!(
            target_rest_key(" http://x/v1/systemone ", " m "),
            target_rest_key("http://x/v1/systemone", "m")
        );
        // only the ends are trimmed; internal model spaces are untouched
        assert_eq!(target_rest_key("http://x", " a b "), "http://x|a b");
        // distinct inputs stay distinct
        assert_ne!(target_rest_key("http://x", "m1"), target_rest_key("http://x", "m2"));
        assert_ne!(target_rest_key("http://x", "m"), target_rest_key("http://y", "m"));
        // snapshot_for_model matches the key's model part, prunes expired
        tracker.mark_reason("http://a/v1|snap-model", "server");
        let (reason, left) = tracker.snapshot_for_model("snap-model").expect("live snapshot");
        assert_eq!(reason, "server");
        assert!(left <= Duration::from_secs(60) && left > Duration::from_secs(50));
        assert!(tracker.snapshot_for_model("other-model").is_none());
        tracker.mark_at("http://a/v1|snap-model", t0 - Duration::from_secs(5), Duration::from_secs(1));
        assert!(tracker.snapshot_for_model("snap-model").is_none(), "expired snapshot dropped");
    }
}
