//! Deterministic, reversible session-id aliases for every outbound HTTP
//! path (outbound half of session-ID obfuscation).
//!
//! Upstream must never receive a caller's raw harness session id (`ses_*`).
//! Earlier code redacted those tokens to one fixed marker, which collapsed
//! every distinct session into a single identity and left the reply path
//! nothing to restore (`opencode-courier` resolves a parent from the id it
//! sees). This module keeps identity distinct and reversible:
//!
//! - `alias_for(original)` → `ses_` + 12 hex + 14 base62 (30 chars) from
//!   `sha256(salt + "\n" + original)` under a per-store random salt: one
//!   alias per original session, stable across turns, router keys and
//!   restarts (the salt is persisted once in `auth_meta`).
//! - `claude_alias_for(original)` → UUID-shaped, from the same digest, for
//!   `x-claude-code-*` / Anthropic `metadata.user_id` (Claude clients send
//!   UUIDs; a `ses_` id there would fingerprint our harness).
//! - `original_for(alias)` → the reverse lookup the inbound (response)
//!   half needs to restore real ids before they reach the client.
//!
//! Keyed only by the original id: one session keeps one alias whichever
//! router serves it. No expiry — a live conversation must never see its
//! identity change under it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::store::Store;

/// `auth_meta` key holding the one persisted alias salt.
pub const SALT_META_KEY: &str = "session_alias_salt";
/// Hex fingerprint part of a session alias.
pub const ALIAS_HEX_CHARS: usize = 12;
/// Base62 suffix length of a session alias.
pub const ALIAS_BASE62_CHARS: usize = 14;
/// Full alias length (`ses_` + 12 + 14).
pub const ALIAS_CHARS: usize = 4 + ALIAS_HEX_CHARS + ALIAS_BASE62_CHARS;
/// Shortest run of token chars after `ses_` treated as a real session id.
const MIN_SES_TOKEN_TAIL: usize = 6;
/// Collision-rehash attempts before accepting the first derivation.
const MAX_ALIAS_ATTEMPTS: u32 = 64;

const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Persisted alias row (`session_aliases`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasRow {
    pub original: String,
    pub alias: String,
    pub claude_alias: String,
    pub created_ms: u64,
    pub last_seen_ms: u64,
}

/// Aliases for one request's known harness ids, carried on
/// [`crate::pipeline::SessionContext`] so consumers that only receive the
/// context (header building, body prep, Anthropic translation) can map raw
/// ids without holding the store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionAliases {
    /// Alias of the caller's own session id (when it had one).
    pub session: Option<String>,
    /// Alias of the parent session id (subagent traffic).
    pub parent: Option<String>,
    /// UUID-shaped alias for Claude-bound paths (the session's own).
    pub claude: Option<String>,
    /// UUID-shaped alias for the parent, on Claude-bound surfaces.
    pub parent_claude: Option<String>,
    /// Raw id the session alias was derived from.
    pub session_raw: Option<String>,
    /// Raw parent id (see [`Self::session_raw`]).
    pub parent_raw: Option<String>,
    /// Raw id the Claude alias was derived from.
    pub claude_raw: Option<String>,
    /// Raw id the parent Claude alias was derived from.
    pub parent_claude_raw: Option<String>,
    /// Raw `x-claude-code-agent-id` value (Claude subagent surface).
    pub agent_raw: Option<String>,
    /// UUID-shaped alias for the agent id (see [`Self::agent_raw`]).
    pub agent: Option<String>,
}

impl SessionAliases {
    /// Maps a raw harness id carried in the body to its alias. Unknown
    /// values (an ordinary client `user` name) map to `None`.
    pub fn map_value(&self, value: &str) -> Option<&str> {
        if self.session_raw.as_deref() == Some(value) {
            return self.session.as_deref();
        }
        if self.parent_raw.as_deref() == Some(value) {
            return self.parent.as_deref();
        }
        if self.claude_raw.as_deref() == Some(value) {
            return self.claude.as_deref();
        }
        if self.parent_claude_raw.as_deref() == Some(value) {
            return self.parent_claude.as_deref();
        }
        if self.agent_raw.as_deref() == Some(value) {
            return self.agent.as_deref();
        }
        None
    }
}

/// Alias store: in-memory write-through cache in front of `session_aliases`.
pub struct SessionAliasStore {
    salt: String,
    store: Option<Arc<Store>>,
    cache: Mutex<HashMap<String, (String, String)>>,
    /// Reverse index: alias (either shape) → original. Mirrors `cache`;
    /// makes `original_for`/`owner_of` O(1) instead of a linear scan.
    reverse: Mutex<HashMap<String, String>>,
}

/// `sha256(salt + "\n" + original [+ ":" + attempt])`.
fn digest_for(salt: &str, original: &str, attempt: u32) -> [u8; 32] {
    use sha2::Digest as _;
    let mut material = format!("{salt}\n{original}");
    if attempt > 0 {
        material.push_str(&format!(":{attempt}"));
    }
    let digest = sha2::Sha256::digest(material.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// First `ALIAS_HEX_CHARS` hex chars of the digest.
fn alias_hex(digest: &[u8; 32]) -> String {
    digest
        .iter()
        .take(ALIAS_HEX_CHARS / 2)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `ALIAS_BASE62_CHARS` base62 chars from a 6-bit stream over the digest.
/// 62 of the 64 six-bit values are used (two collapse onto others), which
/// costs a negligible sliver of entropy on an already-opaque id.
fn alias_base62(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(ALIAS_BASE62_CHARS);
    for i in 0..ALIAS_BASE62_CHARS {
        let mut v: usize = 0;
        for k in 0..6 {
            let bit = i * 6 + k;
            let byte = digest[(bit / 8) % digest.len()];
            v = (v << 1) | usize::from((byte >> (7 - (bit % 8))) & 1);
        }
        out.push(BASE62[v % BASE62.len()] as char);
    }
    out
}

fn session_alias_of(digest: &[u8; 32]) -> String {
    format!("ses_{}{}", alias_hex(digest), alias_base62(digest))
}

/// UUID-shaped Claude alias (version 4 layout, variant 8/9/a/b).
fn claude_alias_of(digest: &[u8; 32]) -> String {
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// True when `value` (or a token cut out of `text`) is a harness session
/// token: `ses_` followed by at least [`MIN_SES_TOKEN_TAIL`] token chars.
pub fn is_session_token(value: &str) -> bool {
    let Some(tail) = value.strip_prefix("ses_") else {
        return false;
    };
    tail.len() >= MIN_SES_TOKEN_TAIL
        && tail
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Replaces every `ses_*` token inside `text` with its alias. Text with no
/// token is returned unchanged; an already-aliased token resolves to
/// itself (idempotent).
fn alias_tokens(text: &str, store: &SessionAliasStore) -> String {
    if !text.contains("ses_") {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_boundary && text[i..].starts_with("ses_") {
            let mut j = i + 4;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
            {
                j += 1;
            }
            let candidate = &text[i..j];
            if is_session_token(candidate) {
                out.push_str(&store.alias_for(candidate));
                i = j;
                continue;
            }
        }
        let ch_len = match bytes[i] {
            b if b < 0x80 => 1,
            b if b >> 5 == 0b110 => 2,
            b if b >> 4 == 0b1110 => 3,
            _ => 4,
        };
        let end = (i + ch_len).min(bytes.len());
        out.push_str(&text[i..end]);
        i = end;
    }
    out
}

impl SessionAliasStore {
    /// Store-backed alias table: loads (or creates once) the persisted
    /// salt from `auth_meta`. A store failure degrades to an ephemeral
    /// in-memory salt so aliasing still holds within the process.
    pub fn new(store: Arc<Store>) -> Self {
        let salt = match store.auth_meta_get(SALT_META_KEY) {
            Ok(Some(existing)) if !existing.trim().is_empty() => existing,
            Ok(_) => {
                let fresh = random_salt();
                if let Err(e) = store.auth_meta_set(SALT_META_KEY, &fresh) {
                    tracing::warn!("session_alias: salt persist failed: {e}");
                }
                fresh
            }
            Err(e) => {
                tracing::warn!("session_alias: salt read failed: {e}");
                random_salt()
            }
        };
        Self {
            salt,
            store: Some(store),
            cache: Mutex::new(HashMap::new()),
            reverse: Mutex::new(HashMap::new()),
        }
    }

    /// In-memory only (state built without a data dir, and tests).
    pub fn ephemeral() -> Self {
        Self {
            salt: random_salt(),
            store: None,
            cache: Mutex::new(HashMap::new()),
            reverse: Mutex::new(HashMap::new()),
        }
    }

    /// Fixed-salt variant: deterministic aliases with no database.
    pub fn with_salt(salt: impl Into<String>) -> Self {
        Self {
            salt: salt.into(),
            store: None,
            cache: Mutex::new(HashMap::new()),
            reverse: Mutex::new(HashMap::new()),
        }
    }

    /// The persisted-or-ephemeral salt (opaque; never logged).
    pub fn salt(&self) -> &str {
        &self.salt
    }

    /// Stable alias for `original`; a known alias resolves to itself so the
    /// body walker is idempotent.
    pub fn alias_for(&self, original: &str) -> String {
        if original.trim().is_empty() {
            return String::new();
        }
        // Cache by original first: the repeat path never probes the DB.
        {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(pair) = cache.get(original) {
                return pair.0.clone();
            }
        }
        if self.owner_of(original).is_some() {
            return original.to_string();
        }
        self.ensure(original).0
    }

    /// UUID-shaped alias for Claude-bound surfaces.
    pub fn claude_alias_for(&self, original: &str) -> String {
        if original.trim().is_empty() {
            return String::new();
        }
        {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(pair) = cache.get(original) {
                return pair.1.clone();
            }
        }
        // R5: a known alias in EITHER shape resolves to its original
        // first — a session-shape alias input must yield the UUID
        // claude shape, not itself. (A UUID input round-trips to the
        // same UUID via its original, so this stays idempotent.)
        if let Some(owner) = self.owner_of(original) {
            if owner != original {
                return self.claude_alias_for(&owner);
            }
            return original.to_string();
        }
        self.ensure(original).1
    }

    /// Reverse lookup: alias (session or Claude shaped) → original id.
    pub fn original_for(&self, alias: &str) -> Option<String> {
        if alias.is_empty() {
            return None;
        }
        {
            let reverse = self.reverse.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(original) = reverse.get(alias) {
                return Some(original.clone());
            }
        }
        let store = self.store.as_ref()?;
        let row = match store.session_alias_by_alias(alias) {
            Ok(row) => row?,
            Err(e) => {
                tracing::warn!("session_alias: reverse lookup failed: {e}");
                return None;
            }
        };
        self.remember(
            &row.original,
            &(row.alias.clone(), row.claude_alias.clone()),
        );
        Some(row.original)
    }

    /// `(session alias, claude alias)` for `original`: cache, then table,
    /// else a fresh derivation inserted in both.
    fn ensure(&self, original: &str) -> (String, String) {
        {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(pair) = cache.get(original) {
                return pair.clone();
            }
        }
        if let Some(store) = self.store.as_ref() {
            match store.session_alias_by_original(original) {
                Ok(Some(row)) => {
                    let pair = (row.alias.clone(), row.claude_alias.clone());
                    // Best effort: `last_seen_ms` is informational (no
                    // expiry), so the request path never fails on it.
                    if let Err(e) = store.session_alias_touch(original, crate::upstream::now_ms()) {
                        tracing::debug!("session_alias: last_seen refresh failed: {e}");
                    }
                    self.remember(original, &pair);
                    return pair;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("session_alias: lookup failed: {e}"),
            }
        }
        // Fresh: rehash with a counter until neither shape is taken by a
        // different original.
        let mut chosen = None;
        for attempt in 0..MAX_ALIAS_ATTEMPTS {
            let digest = digest_for(&self.salt, original, attempt);
            let pair = (session_alias_of(&digest), claude_alias_of(&digest));
            if self.is_free(original, &pair) {
                chosen = Some(pair);
                break;
            }
        }
        let mut pair = match chosen {
            Some(pair) => pair,
            None => {
                // Fail-closed visibility: attempt 0 may already belong to
                // another original, which would merge two sessions'
                // identities. Log loudly instead of silently accepting.
                tracing::warn!(
                    "session_alias: derivation collision exhausted ({MAX_ALIAS_ATTEMPTS} attempts) \
                     for original; accepting attempt 0 — aliases may collide"
                );
                let digest = digest_for(&self.salt, original, 0);
                (session_alias_of(&digest), claude_alias_of(&digest))
            }
        };
        if let Some(store) = self.store.as_ref() {
            let now = crate::upstream::now_ms();
            let row = AliasRow {
                original: original.to_string(),
                alias: pair.0.clone(),
                claude_alias: pair.1.clone(),
                created_ms: now,
                last_seen_ms: now,
            };
            if let Err(e) = store.session_alias_insert(&row) {
                tracing::warn!("session_alias: insert failed: {e}");
            }
            // ON CONFLICT(original) DO NOTHING can silently keep a
            // divergent persisted pair (cross-process race); adopt the
            // persisted binding instead of caching a split-brain alias.
            match store.session_alias_by_original(original) {
                Ok(Some(persisted)) if persisted.alias != pair.0 || persisted.claude_alias != pair.1 => {
                    tracing::warn!(
                        "session_alias: insert conflict for original; using persisted alias pair"
                    );
                    pair = (persisted.alias, persisted.claude_alias);
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("session_alias: post-insert verify failed: {e}"),
            }
        }
        self.remember(original, &pair);
        pair
    }

    /// True when neither alias is already bound to a different original.
    fn is_free(&self, original: &str, pair: &(String, String)) -> bool {
        [&pair.0, &pair.1].iter().all(|alias| match self.owner_of(alias) {
            Some(owner) => owner == original,
            None => true,
        })
    }

    fn owner_of(&self, alias: &str) -> Option<String> {
        {
            let reverse = self.reverse.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(original) = reverse.get(alias) {
                return Some(original.clone());
            }
        }
        let Some(store) = self.store.as_ref() else { return None };
        match store.session_alias_by_alias(alias) {
            Ok(Some(row)) => Some(row.original),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!("session_alias: collision probe failed: {e}");
                None
            }
        }
    }

    fn remember(&self, original: &str, pair: &(String, String)) {
        {
            let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            cache.insert(original.to_string(), pair.clone());
        }
        let mut reverse = self.reverse.lock().unwrap_or_else(|p| p.into_inner());
        reverse.insert(pair.0.clone(), original.to_string());
        reverse.insert(pair.1.clone(), original.to_string());
    }

    /// Test seam: pre-bind `original` → `alias` so a derivation collision
    /// can be forced without hunting a real hash collision.
    #[cfg(test)]
    pub(crate) fn preset_alias(&self, original: &str, alias: String, claude: String) {
        self.remember(original, &(alias, claude));
    }

    /// Test seam: the alias this store would derive for `original` at
    /// `attempt`, without inserting it.
    #[cfg(test)]
    pub(crate) fn derived_alias(&self, original: &str, attempt: u32) -> (String, String) {
        let digest = digest_for(&self.salt, original, attempt);
        (session_alias_of(&digest), claude_alias_of(&digest))
    }
}

impl std::fmt::Debug for SessionAliasStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionAliasStore(..)")
    }
}

fn random_salt() -> String {
    use rand::RngCore as _;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Aliases every session token in every string VALUE and every JSON KEY of
/// `value` (in place); returns true when something changed. Distinct ids
/// stay distinct, known aliases stay themselves, other text is untouched.
pub fn alias_body_session_ids(value: &mut Value, store: &SessionAliasStore) -> bool {
    match value {
        Value::String(s) => {
            if !s.contains("ses_") {
                return false;
            }
            let replaced = alias_tokens(s, store);
            if replaced == *s {
                return false;
            }
            *s = replaced;
            true
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items.iter_mut() {
                changed |= alias_body_session_ids(item, store);
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                if !key.contains("ses_") {
                    continue;
                }
                let replaced = alias_tokens(&key, store);
                if replaced == key {
                    continue;
                }
                if let Some(v) = map.remove(&key) {
                    map.insert(replaced, v);
                    changed = true;
                }
            }
            for v in map.values_mut() {
                changed |= alias_body_session_ids(v, store);
            }
            changed
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Raw harness-shaped id built at runtime so no literal token appears
    /// in the source (keeps fixtures readable and unambiguous).
    fn raw(tail: &str) -> String {
        format!("ses_{tail}")
    }

    #[test]
    fn alias_format_and_stability() {
        let s = SessionAliasStore::with_salt("test-salt");
        let original = raw("0123456789abcdef");
        let a = s.alias_for(&original);
        assert_eq!(a.chars().count(), ALIAS_CHARS, "ses_ + 12 hex + 14 base62: {a}");
        assert!(a.starts_with("ses_"), "{a}");
        assert!(
            a[4..16].bytes().all(|b| b.is_ascii_hexdigit()),
            "hex block: {a}"
        );
        assert!(a[16..].bytes().all(|b| b.is_ascii_alphanumeric()), "{a}");
        assert!(!a.contains(&original[4..]), "digest, not the raw id: {a}");
        assert_eq!(a, s.alias_for(&original), "stable on repeat");
        assert_ne!(a, s.claude_alias_for(&original), "distinct shapes");
    }

    #[test]
    fn distinct_originals_get_distinct_aliases() {
        let s = SessionAliasStore::with_salt("test-salt");
        let child = raw("aaaa1111");
        let parent = raw("bbbb2222");
        let a = s.alias_for(&child);
        let b = s.alias_for(&parent);
        assert_ne!(a, b, "two children never share an alias");
        assert_ne!(
            s.claude_alias_for(&child),
            s.claude_alias_for(&parent),
            "claude aliases distinct too"
        );
        assert_ne!(s.alias_for(&child), s.claude_alias_for(&child));
        // Stability is per original and independent of insertion order.
        let s2 = SessionAliasStore::with_salt("test-salt");
        assert_eq!(s2.alias_for(&parent), b, "order independent");
        assert_eq!(s2.alias_for(&child), a);
        // A different salt yields a different alias for the same id.
        let s3 = SessionAliasStore::with_salt("other-salt");
        assert_ne!(s3.alias_for(&child), a, "salt participates in the digest");
    }

    #[test]
    fn claude_alias_is_uuid_shaped() {
        let s = SessionAliasStore::with_salt("test-salt");
        let c = s.claude_alias_for(&raw("c0ffee00"));
        assert_eq!(c.len(), 36, "{c}");
        let parts: Vec<&str> = c.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12],
            "{c}"
        );
        assert_eq!(&parts[2][..1], "4", "version 4 layout: {c}");
        assert!(
            matches!(&parts[3][..1], "8" | "9" | "a" | "b"),
            "variant bits: {c}"
        );
        assert!(c.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-'));
        assert!(!c.contains("ses_"));
    }

    #[test]
    fn original_for_round_trips_both_shapes() {
        let s = SessionAliasStore::with_salt("test-salt");
        let one = raw("d00d1111");
        let two = raw("d00d2222");
        assert_eq!(s.original_for(&s.alias_for(&one)).as_deref(), Some(one.as_str()));
        assert_eq!(
            s.original_for(&s.claude_alias_for(&one)).as_deref(),
            Some(one.as_str())
        );
        assert_eq!(s.original_for(&two), None, "unknown alias restores nothing");
        assert_eq!(s.original_for(""), None);
        assert_eq!(s.original_for(&s.alias_for(&two)).as_deref(), Some(two.as_str()));
        assert_ne!(s.alias_for(&one), s.alias_for(&two));
    }

    #[test]
    fn alias_for_is_idempotent_on_known_alias() {
        let s = SessionAliasStore::with_salt("test-salt");
        let once = s.alias_for(&raw("e0e0e0e0"));
        assert_eq!(s.alias_for(&once), once, "alias of an alias is itself");
        let claude = s.claude_alias_for(&raw("e0e0e0e0"));
        assert_eq!(s.claude_alias_for(&claude), claude);
        assert_eq!(
            s.original_for(&once).as_deref(),
            Some(raw("e0e0e0e0").as_str())
        );
    }

    #[test]
    fn claude_alias_for_ses_alias_input_resolves_to_uuid() {
        // R5: a ses_-shaped alias fed to claude_alias_for must resolve to
        // its original first, yielding the UUID shape — never itself.
        let s = SessionAliasStore::with_salt("test-salt");
        let original = raw("c1audealias123");
        let ses_alias = s.alias_for(&original);
        let uuid = s.claude_alias_for(&ses_alias);
        assert_eq!(uuid, s.claude_alias_for(&original), "ses_ alias input resolves to original's claude alias");
        assert_eq!(uuid.len(), 36, "UUID-shaped: {uuid}");
        assert!(!uuid.starts_with("ses_"), "never the ses_ shape: {uuid}");
        assert_eq!(s.claude_alias_for(&uuid), uuid, "UUID input stays idempotent");
    }

    #[test]
    fn collision_rehashes_with_counter() {
        let s = SessionAliasStore::with_salt("test-salt");
        let (taken, taken_claude) = s.derived_alias("original-a", 0);
        s.preset_alias("original-b", taken.clone(), taken_claude);
        // "original-a" would derive exactly what "original-b" now owns.
        let got = s.alias_for("original-a");
        assert_ne!(got, taken, "collision must rehash with a counter");
        assert_eq!(
            s.original_for(&taken).as_deref(),
            Some("original-b"),
            "the earlier binding keeps its alias"
        );
        assert_eq!(s.original_for(&got).as_deref(), Some("original-a"));
        assert_eq!(got, s.derived_alias("original-a", 1).0, "attempt 1 is used");
    }

    #[test]
    fn collision_exhausted_after_64_attempts_falls_back_to_attempt_zero() {
        let s = SessionAliasStore::with_salt("test-salt");
        // Occupy every derivation attempt 0..64 for "original-x".
        for attempt in 0..MAX_ALIAS_ATTEMPTS {
            let (a, c) = s.derived_alias("original-x", attempt);
            s.preset_alias(&format!("blocker-{attempt}"), a, c);
        }
        let got = s.alias_for("original-x");
        assert_eq!(
            got,
            s.derived_alias("original-x", 0).0,
            "exhausted derivations accept attempt 0 (warn-logged fail-closed path)"
        );
    }

    #[test]
    fn salt_persisted_once_and_reused_after_reopen() {
        let dir = tempfile::TempDir::new().unwrap();
        let original = raw("f00df00d");
        let (salt1, alias1) = {
            let store = Arc::new(Store::open(dir.path()).unwrap());
            let aliases = SessionAliasStore::new(store);
            let alias = aliases.alias_for(&original);
            (aliases.salt().to_string(), alias)
        };
        let store2 = Arc::new(Store::open(dir.path()).unwrap());
        let aliases2 = SessionAliasStore::new(store2.clone());
        assert_eq!(aliases2.salt(), salt1, "salt is stored once and reused");
        assert_eq!(
            aliases2.alias_for(&original),
            alias1,
            "same original maps to the same alias after restart"
        );
        let row = store2
            .session_alias_by_original(&original)
            .unwrap()
            .expect("row persisted");
        assert_eq!(row.alias, alias1);
        assert_eq!(
            store2
                .session_alias_by_alias(&alias1)
                .unwrap()
                .expect("reverse lookup")
                .original,
            original
        );
        assert_eq!(
            store2.auth_meta_get(SALT_META_KEY).unwrap().as_deref(),
            Some(salt1.as_str())
        );
        assert!(row.last_seen_ms >= row.created_ms);
    }

    #[test]
    fn store_backed_lookup_survives_cache_miss() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let first = SessionAliasStore::new(store.clone());
        let child = raw("1a1a1a1a");
        let parent = raw("2b2b2b2b");
        let alias = first.alias_for(&child);
        // A fresh in-process cache resolves the persisted row (no re-derive).
        let second = SessionAliasStore::new(store.clone());
        assert_eq!(second.alias_for(&child), alias);
        assert_eq!(second.original_for(&alias).as_deref(), Some(child.as_str()));
        let parent_alias = second.alias_for(&parent);
        assert_eq!(
            second.original_for(&parent_alias).as_deref(),
            Some(parent.as_str())
        );
        assert_ne!(alias, parent_alias);
        // Two rows, one per original.
        let rows = store.session_aliases_count().unwrap();
        assert_eq!(rows, 2, "one row per original, salt stored separately");
    }

    #[test]
    fn body_alias_walks_nested_values_and_keys() {
        let s = SessionAliasStore::with_salt("test-salt");
        let child = raw("c11c11c11");
        let parent = raw("p91p91p91");
        let mut body = json!({
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": format!("continue {child}")}]},
                {"role": "tool", "content": {"sessionID": parent, "note": format!("parent is {parent}")}},
            ],
            child.clone(): {"ok": true},
            "metadata": {"parentSessionID": parent, "plain": "no ids here"},
        });
        assert!(alias_body_session_ids(&mut body, &s));
        let text = body.to_string();
        assert!(!text.contains(&child), "raw child id gone: {text}");
        assert!(!text.contains(&parent), "raw parent id gone: {text}");
        let child_alias = s.alias_for(&child);
        let parent_alias = s.alias_for(&parent);
        assert_ne!(child_alias, parent_alias);
        assert!(text.contains(&child_alias), "child alias in values: {text}");
        assert!(text.contains(&parent_alias), "parent alias in values: {text}");
        assert!(body.get(&child_alias).is_some(), "id used as a key is aliased: {body}");
        assert_eq!(body["metadata"]["plain"], "no ids here");
        // Idempotent: a second pass changes nothing and keeps the two apart.
        let before = body.clone();
        assert!(!alias_body_session_ids(&mut body, &s));
        assert_eq!(body, before);
        assert_ne!(s.alias_for(&child), s.alias_for(&parent));
    }

    #[test]
    fn body_alias_leaves_ordinary_text_alone() {
        let s = SessionAliasStore::with_salt("test-salt");
        let mut body = json!({
            "system": "session-abc and cases_1 and asses_x and ses_ and session_id",
            "n": 3,
            "b": true,
        });
        let before = body.clone();
        assert!(!alias_body_session_ids(&mut body, &s), "{body}");
        assert_eq!(body, before);
    }

    #[test]
    fn empty_inputs_are_ignored() {
        let s = SessionAliasStore::with_salt("test-salt");
        assert_eq!(s.alias_for(""), "");
        assert_eq!(s.alias_for("   "), "");
        assert_eq!(s.claude_alias_for(""), "");
        assert_eq!(SessionAliases::default().map_value("x"), None);
        assert!(!is_session_token("ses_"));
        assert!(!is_session_token("ses_short"));
        assert!(is_session_token(&raw("123456")));
    }

    #[test]
    fn session_aliases_map_known_ids_only() {
        let a = SessionAliases {
            session: Some("alias-child".into()),
            parent: Some("alias-parent".into()),
            claude: Some("uuid-shaped".into()),
            parent_claude: Some("uuid-parent".into()),
            session_raw: Some("raw-child".into()),
            parent_raw: Some("raw-parent".into()),
            claude_raw: Some("raw-claude".into()),
            parent_claude_raw: Some("raw-parent-claude".into()),
            agent_raw: Some("raw-agent".into()),
            agent: Some("uuid-agent".into()),
        };
        assert_eq!(a.map_value("raw-child"), Some("alias-child"));
        assert_eq!(a.map_value("raw-parent"), Some("alias-parent"));
        assert_eq!(a.map_value("raw-claude"), Some("uuid-shaped"));
        assert_eq!(a.map_value("raw-parent-claude"), Some("uuid-parent"));
        assert_eq!(a.map_value("raw-agent"), Some("uuid-agent"));
        assert_eq!(a.map_value("someone@example.com"), None);
    }
}
