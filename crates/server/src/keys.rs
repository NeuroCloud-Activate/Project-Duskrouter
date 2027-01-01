//! Plan Task 22: virtual keys, permission profiles, per-key budgets
//! (decisions §18/§18.1/§23/§24).
//!
//! Keys are 256-bit random `sk-dkr-…` tokens; only their SHA-256 hex
//! digest is stored. Plaintext is returned exactly once, at creation
//! or rotation. Profiles are `{name, permissions}`; built-ins are
//! Chat (`chat`, default), Viewer (`chat` + `read`), Admin (all four
//! permissions + `key_management`). `edit_routing` / `run_tests`
//! each imply `read`. One shared route/tool → permission table lives
//! here so REST and MCP cannot diverge; undeclared routes/tools
//! default-deny (admin/master only).
//!
//! Budgets: optional per-key dollar cap, `daily` (default) or
//! `monthly`, basis `api` (default) or `actual`. Periods are
//! America/New_York days/months. Over budget the checker answers
//! `402` + `Retry-After` seconds to the next period reset.

use std::sync::Arc;

use chrono::TimeZone as _;
use rand::RngCore as _;
use serde_json::{json, Value};
use sha2::Digest as _;

use crate::pipeline::{BudgetChecker, KeyGrant, seconds_until_period_reset};
use crate::proxy::{constant_time_eq, ApiKeyVerifier};
use crate::store::{AuthKeyRow, Store};

pub const PERM_CHAT: &str = "chat";
pub const PERM_READ: &str = "read";
pub const PERM_EDIT_ROUTING: &str = "edit_routing";
pub const PERM_RUN_TESTS: &str = "run_tests";
pub const PERM_KEY_MANAGEMENT: &str = "key_management";
pub const PERM_USAGE_PUSH: &str = "usage_push";

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub name: String,
    pub permissions: Vec<String>,
    pub builtin: bool,
}

pub fn builtin_profiles() -> Vec<Profile> {
    vec![
        Profile {
            name: "Chat".to_string(),
            permissions: vec![PERM_CHAT.to_string()],
            builtin: true,
        },
        Profile {
            name: "Viewer".to_string(),
            permissions: vec![PERM_CHAT.to_string(), PERM_READ.to_string()],
            builtin: true,
        },
        Profile {
            name: "Admin".to_string(),
            permissions: vec![
                PERM_CHAT.to_string(),
                PERM_READ.to_string(),
                PERM_EDIT_ROUTING.to_string(),
                PERM_RUN_TESTS.to_string(),
                PERM_KEY_MANAGEMENT.to_string(),
            ],
            builtin: true,
        },
    ]
}

/// Normalize a permission list: trim/lowercase, drop unknowns and
/// duplicates, and add `read` when `edit_routing` or `run_tests` is
/// granted (decisions §18.1).
pub fn normalize_permissions(input: &[String]) -> Vec<String> {
    const KNOWN: [&str; 6] = [
        PERM_CHAT,
        PERM_READ,
        PERM_EDIT_ROUTING,
        PERM_RUN_TESTS,
        PERM_KEY_MANAGEMENT,
        PERM_USAGE_PUSH,
    ];
    let mut out: Vec<String> = Vec::new();
    for raw in input {
        let p = raw.trim().to_ascii_lowercase();
        if KNOWN.contains(&p.as_str()) && !out.contains(&p) {
            out.push(p);
        }
    }
    if (out.iter().any(|p| p == PERM_EDIT_ROUTING) || out.iter().any(|p| p == PERM_RUN_TESTS))
        && !out.iter().any(|p| p == PERM_READ)
    {
        out.push(PERM_READ.to_string());
    }
    out
}

pub fn profile_has(profile: &Profile, permission: &str) -> bool {
    profile.permissions.iter().any(|p| p == permission)
}

/// Helper-only profile: custom (not built-in) and carries
/// `usage_push`. The Claude harness's sign-in push key lives on such a
/// profile (e.g. "ClaudeHelperPush"); it is never offered in any
/// Create-key picker nor listed among editable profiles. Server
/// authorization is unchanged — the profile keeps working.
pub fn is_helper_only_profile(profile: &Profile) -> bool {
    !profile.builtin && profile_has(profile, PERM_USAGE_PUSH)
}

/// Validate a key or profile name: trimmed, 1..=64 chars, ASCII
/// letters/digits plus spaces and `. _ - ( ) @ + :` only. Rejects
/// `/`, `\`, `!`, control and other unusual chars (profile names
/// travel in URL paths). Returns the trimmed name.
fn validate_name(kind: &str, raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(format!("{kind} name is required"));
    }
    if name.chars().count() > 64 {
        return Err(format!("{kind} name must be at most 64 characters"));
    }
    if !name.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | '(' | ')' | '@' | '+' | ':')
    }) {
        return Err(format!(
            "{kind} name `{name}` contains invalid characters; use letters, digits, spaces and . _ - ( ) @ + : only"
        ));
    }
    Ok(name.to_string())
}

/// Normalize a per-key model allowlist: trim, drop blanks and
/// duplicates (first wins). Empty result = no restriction (all models).
pub fn normalize_allowed_models(input: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in input {
        let m = raw.trim();
        if !m.is_empty() && !out.iter().any(|x| x == m) {
            out.push(m.to_string());
        }
    }
    out
}

/// Shared route → permission table (HTTP method + path). `None` =
/// undeclared → default deny (master/GUI-admin only).
pub fn permission_for_route(method: &str, path: &str) -> Option<&'static str> {
    let m = method.to_ascii_uppercase();
    let seg: Vec<&str> = path.split('/').collect();
    // ["", "api", ...]
    if seg.len() < 3 || seg[1] != "api" {
        return None;
    }
    match seg[2] {
        "providers" => match m.as_str() {
            "GET" => Some(PERM_READ),
            "POST" if seg.len() == 3 => Some(PERM_EDIT_ROUTING),
            "PUT" | "DELETE" => Some(PERM_EDIT_ROUTING),
            "POST" if seg.get(4).copied() == Some("usage-tokens") => Some(PERM_USAGE_PUSH),
            "POST" if seg.get(4).copied() == Some("test") => Some(PERM_RUN_TESTS),
            "POST" if seg.get(4).copied() == Some("models") => Some(PERM_EDIT_ROUTING),
            _ => None,
        },
        "catalog" => match m.as_str() {
            "GET" => Some(PERM_READ),
            "POST" => Some(PERM_EDIT_ROUTING),
            _ => None,
        },
        "dry-run" if m == "POST" => Some(PERM_RUN_TESTS),
        "keys" => {
            if m == "GET" || m == "POST" || m == "PUT" {
                Some(PERM_KEY_MANAGEMENT)
            } else {
                None
            }
        }
        "profiles" => match m.as_str() {
            "GET" => Some(PERM_READ),
            _ => None, // create/edit/delete: master/GUI only (handler)
        },
        "config" => match m.as_str() {
            "GET" => Some(PERM_READ),
            "PUT" if seg.len() == 3 => Some(PERM_EDIT_ROUTING),
            _ => None, // POST /api/config/reset etc.: master/GUI only
        },
        "overview" | "health" | "savings" | "decisions" | "events" | "network" | "efficiency" if m == "GET" => {
            Some(PERM_READ)
        }
        "jev" => match m.as_str() {
            "GET" => Some(PERM_READ), // §18 view row includes JEV status (host/hashes/latency only)
            "POST" if seg.get(3).copied() == Some("test") => Some(PERM_RUN_TESTS),
            _ => None, // PUT /api/jev/config admin-only (plan Task 25b)
        },
        "acp" if m == "GET" => Some(PERM_READ), // POST /api/acp/connect: master/GUI only (handler)
        "openapi.json" if m == "GET" => Some(PERM_CHAT),
        "auth" => match seg.get(3).copied() {
            Some("password") => None, // GUI-admin session / master (handler)
            Some("logout") => Some(PERM_READ),
            _ => None, // login/bootstrap are public (middleware exempts)
        },
        "backup" | "restore" => None, // master/GUI only (handler)
        _ => None,
    }
}

/// MCP tool → permission (same table family; undeclared = deny).
pub fn mcp_tool_permission(tool: &str) -> Option<&'static str> {
    match tool {
        "duskrouter_status" | "duskrouter_list_routers" | "duskrouter_get_router"
        | "duskrouter_list_connections" | "duskrouter_search_models"
        | "duskrouter_get_decisions" | "duskrouter_jev_status"
        | "duskrouter_get_config" | "duskrouter_backup" | "duskrouter_get_efficiency" => Some(PERM_READ),
        "duskrouter_set_router" | "duskrouter_set_connection"
        | "duskrouter_set_config" => Some(PERM_EDIT_ROUTING),
        "duskrouter_test_connection" | "duskrouter_dry_run"
        | "duskrouter_jev_test" => Some(PERM_RUN_TESTS),
        "duskrouter_restore" => None,
        _ => None,
    }
}

/// SHA-256 hex of a token — the form used for verification.
pub fn hash_token(token: &str) -> String {
    let digest = sha2::Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_token(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}{hex}")
}

/// New virtual key plaintext: `sk-dkr-` + 256-bit random hex.
pub fn generate_virtual_key() -> String {
    random_token("sk-dkr-")
}

/// New master admin key plaintext: `sk-dkr-admin-` + 256-bit random hex.
pub fn generate_master_key() -> String {
    random_token("sk-dkr-admin-")
}

/// Constant-time token check against a stored SHA-256 hex digest.
pub fn token_matches_hash(token: &str, stored_hash_hex: &str) -> bool {
    let presented = hash_token(token);
    constant_time_eq(presented.as_bytes(), stored_hash_hex.as_bytes())
}

#[derive(Debug, Clone)]
pub struct KeyRecord {
    pub id: String,
    pub name: String,
    pub profile: String,
    pub owner: Option<String>,
    pub budget_amount: Option<f64>,
    pub budget_period: String,
    pub budget_basis: String,
    pub created_ms: i64,
    pub last_used_ms: Option<i64>,
    /// I1: optional expiry (epoch ms); `None` = never expires.
    pub expires_ms: Option<i64>,
    /// Optional model allowlist (router names / direct refs).
    /// `None` = every model available (default, and every key created
    /// before this field existed).
    pub allowed_models: Option<Vec<String>>,
    /// Plaintext token for the admin GUI's Copy button; `None` for
    /// keys created before plaintext storage existed. Never included
    /// in `public_json` (the `/api/keys` API stays value-free).
    pub key_plain: Option<String>,
}

impl From<&AuthKeyRow> for KeyRecord {
    fn from(r: &AuthKeyRow) -> Self {
        let parsed: Vec<String> = r
            .allowed_models_json
            .as_deref()
            .and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
            .map(|v| normalize_allowed_models(&v))
            .unwrap_or_default();
        Self {
            id: r.id.clone(),
            name: r.name.clone(),
            profile: r.profile.clone(),
            owner: r.owner.clone(),
            budget_amount: r.budget_amount,
            budget_period: r.budget_period.clone(),
            budget_basis: r.budget_basis.clone(),
            created_ms: r.created_ms,
            last_used_ms: r.last_used_ms,
            expires_ms: r.expires_ms,
            allowed_models: if parsed.is_empty() { None } else { Some(parsed) },
            key_plain: r.key_plain.clone(),
        }
    }
}

impl KeyRecord {
    /// Public JSON for key lists — never a key value or its hash.
    pub fn public_json(&self, spend_api: f64, spend_actual: f64) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "profile": self.profile,
            "owner": self.owner,
            "budget": {
                "amount": self.budget_amount,
                "period": self.budget_period,
                "basis": self.budget_basis,
            },
            "spend": self.budget_period_spend_key(spend_api, spend_actual),
            "created": self.created_ms,
            "lastUsed": self.last_used_ms,
            "expiresAt": self.expires_ms,
            "expired": self.is_expired(),
            "allowedModels": self.allowed_models.clone().unwrap_or_default(),
        })
    }

    /// I1: true when an expiry is set and has passed. `None` = never
    /// expires (every key created before I1 stays valid).
    pub fn is_expired(&self) -> bool {
        self.is_expired_at(now_ms())
    }

    pub fn is_expired_at(&self, now: i64) -> bool {
        self.expires_ms.map(|e| now >= e).unwrap_or(false)
    }

    fn budget_period_spend_key(&self, api: f64, actual: f64) -> Value {
        if self.budget_basis.eq_ignore_ascii_case("actual") {
            json!({"actual": actual})
        } else {
            json!({"api": api})
        }
    }
}

/// America/New_York calendar day for an epoch-ms instant (`YYYY-MM-DD`).
pub fn et_day(ts_ms: i64) -> String {
    let tz: chrono_tz::Tz = "America/New_York".parse().unwrap_or(chrono_tz::Tz::UTC);
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ts_ms)
        .map(|t| t.with_timezone(&tz).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "1970-01-01".to_string())
}

/// Inclusive ET day range `[from, to]` covering the budget period that
/// contains `now_ms` (daily: the day itself; monthly: the month).
pub fn et_period_range(period: &str, now_ms: i64) -> (String, String) {
    let day = et_day(now_ms);
    if period.eq_ignore_ascii_case("monthly") {
        let month = &day[..7];
        let (y, mo): (i32, u32) = (
            day[..4].parse().unwrap_or(1970),
            day[5..7].parse().unwrap_or(1),
        );
        let (ny, nm) = if mo >= 12 { (y + 1, 1) } else { (y, mo + 1) };
        let last_day = format!("{ny:04}-{nm:02}-01");
        // Day before the next month's 1st, computed via chrono_tz dates.
        let tz: chrono_tz::Tz = "America/New_York".parse().unwrap_or(chrono_tz::Tz::UTC);
        let next_first = tz
            .with_ymd_and_hms(ny, nm, 1, 0, 0, 0)
            .single()
            .map(|t| (t.date_naive() - chrono::Duration::days(1)).format("%Y-%m-%d").to_string())
            .unwrap_or(last_day);
        (format!("{month}-01"), next_first)
    } else {
        (day.clone(), day)
    }
}

#[derive(Clone)]
pub struct KeyStore {
    store: Arc<Store>,
}

impl std::fmt::Debug for KeyStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyStore(..)")
    }
}

impl KeyStore {
    /// Open over a store, seeding built-in profiles (idempotent).
    pub fn open(store: Arc<Store>) -> Result<Self, String> {
        let ks = KeyStore { store };
        for p in builtin_profiles() {
            let perms = serde_json::to_string(&p.permissions).map_err(|e| e.to_string())?;
            ks.store
                .auth_upsert_profile(&p.name, &perms, true)
                .map_err(|e| e.to_string())?;
        }
        Ok(ks)
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn list_profiles(&self) -> Result<Vec<Profile>, String> {
        let rows = self.store.auth_list_profiles().map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|(name, perms_json, builtin)| {
                let perms: Vec<String> = serde_json::from_str(&perms_json).unwrap_or_default();
                Profile {
                    name,
                    permissions: normalize_permissions(&perms),
                    builtin,
                }
            })
            .collect())
    }

    pub fn get_profile(&self, name: &str) -> Option<Profile> {
        // Case-insensitive: built-in names are capitalised ("Admin"),
        // so "admin"/"ADMIN" resolve to the same profile.
        self.list_profiles()
            .ok()?
            .into_iter()
            .find(|p| p.name.eq_ignore_ascii_case(name.trim()))
    }

    /// Profile of a key record; unknown profile falls back to Chat
    /// (least privilege) rather than failing open.
    pub fn profile_of(&self, rec: &KeyRecord) -> Profile {
        self.get_profile(&rec.profile).unwrap_or_else(|| Profile {
            name: "Chat".to_string(),
            permissions: vec![PERM_CHAT.to_string()],
            builtin: true,
        })
    }

    pub fn create_profile(&self, name: &str, permissions: &[String]) -> Result<Profile, String> {
        let name = validate_name("profile", name)?;
        let name = name.as_str();
        if self.get_profile(name).is_some() {
            return Err(format!("profile `{name}` already exists"));
        }
        let perms = normalize_permissions(permissions);
        let perms_json = serde_json::to_string(&perms).map_err(|e| e.to_string())?;
        self.store
            .auth_upsert_profile(name, &perms_json, false)
            .map_err(|e| e.to_string())?;
        Ok(Profile {
            name: name.to_string(),
            permissions: perms,
            builtin: false,
        })
    }

    pub fn update_profile(&self, name: &str, permissions: &[String]) -> Result<Profile, String> {
        let name = name.trim();
        // Defensive: profile names reaching update came from URL/store;
        // reject invalid charset/length (incl. legacy bad rows).
        validate_name("profile", name)?;
        let existing = self
            .get_profile(name)
            .ok_or_else(|| format!("unknown profile `{name}`"))?;
        if existing.builtin {
            return Err(format!("built-in profile `{name}` cannot be edited"));
        }
        let perms = normalize_permissions(permissions);
        let perms_json = serde_json::to_string(&perms).map_err(|e| e.to_string())?;
        self.store
            .auth_upsert_profile(name, &perms_json, false)
            .map_err(|e| e.to_string())?;
        Ok(Profile {
            name: name.to_string(),
            permissions: perms,
            builtin: false,
        })
    }

    pub fn delete_profile(&self, name: &str) -> Result<(), String> {
        let existing = self
            .get_profile(name)
            .ok_or_else(|| format!("unknown profile `{name}`"))?;
        if existing.builtin {
            return Err(format!("built-in profile `{name}` cannot be deleted"));
        }
        let in_use = self
            .store
            .auth_list_keys()
            .map_err(|e| e.to_string())?
            .iter()
            .any(|k| k.profile == name);
        if in_use {
            return Err(format!("profile `{name}` is in use by a key"));
        }
        self.store.auth_delete_profile(name).map_err(|e| e.to_string())
    }

    /// Create a virtual key. Returns the record and the plaintext
    /// token (shown once; only its SHA-256 is stored).
    pub fn create_key(
        &self,
        name: &str,
        profile: &str,
        owner: Option<&str>,
        budget_amount: Option<f64>,
        budget_period: &str,
        budget_basis: &str,
    ) -> Result<(KeyRecord, String), String> {
        self.create_key_with_expiry(name, profile, owner, budget_amount, budget_period, budget_basis, None)
    }

    /// I1: create with an optional expiry (epoch ms). Past expiries are
    /// accepted (key is born expired) — callers validate UI input.
    #[allow(clippy::too_many_arguments)]
    pub fn create_key_with_expiry(
        &self,
        name: &str,
        profile: &str,
        owner: Option<&str>,
        budget_amount: Option<f64>,
        budget_period: &str,
        budget_basis: &str,
        expires_ms: Option<i64>,
    ) -> Result<(KeyRecord, String), String> {
        self.create_key_with_allowed(name, profile, owner, budget_amount, budget_period, budget_basis, expires_ms, None)
    }

    /// Create with an optional expiry and optional model allowlist.
    /// `None`/empty allowlist = every model (unchanged behaviour).
    #[allow(clippy::too_many_arguments)]
    pub fn create_key_with_allowed(
        &self,
        name: &str,
        profile: &str,
        owner: Option<&str>,
        budget_amount: Option<f64>,
        budget_period: &str,
        budget_basis: &str,
        expires_ms: Option<i64>,
        allowed_models: Option<Vec<String>>,
    ) -> Result<(KeyRecord, String), String> {
        let name = validate_name("key", name)?;
        if self.list_keys()?.iter().any(|k| k.name.eq_ignore_ascii_case(&name)) {
            return Err(format!("key name `{name}` already exists"));
        }
        let profile = if profile.trim().is_empty() { "Chat" } else { profile.trim() };
        let canonical_profile = match self.get_profile(profile) {
            Some(p) => p.name,
            None => return Err(format!("unknown profile `{profile}`")),
        };
        let plaintext = generate_virtual_key();
        let row = AuthKeyRow {
            id: format!("key-{}", &hash_token(&plaintext)[..12]),
            name,
            profile: canonical_profile,
            owner: owner.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
            key_hash: hash_token(&plaintext),
            budget_amount: budget_amount.filter(|v| v.is_finite() && *v > 0.0),
            budget_period: normalize_period(budget_period),
            budget_basis: normalize_basis(budget_basis),
            created_ms: now_ms(),
            last_used_ms: None,
            expires_ms,
            allowed_models_json: allowed_models
                .map(|v| normalize_allowed_models(&v))
                .filter(|v| !v.is_empty())
                .map(|v| serde_json::to_string(&v).unwrap_or_else(|_| "[]".to_string())),
            key_plain: Some(plaintext.clone()),
        };
        self.store.auth_upsert_key(&row).map_err(|e| e.to_string())?;
        Ok((KeyRecord::from(&row), plaintext))
    }

    pub fn list_keys(&self) -> Result<Vec<KeyRecord>, String> {
        // shortcut: one aggregate query; fine at single-user scale.
        let rows = self.store.auth_list_keys().map_err(|e| e.to_string())?;
        Ok(rows.iter().map(KeyRecord::from).collect())
    }

    pub fn get_key(&self, id: &str) -> Result<Option<KeyRecord>, String> {
        let row = self.store.auth_get_key(id).map_err(|e| e.to_string())?;
        Ok(row.as_ref().map(KeyRecord::from))
    }

    /// Record matching a presented token. Indexed by digest
    /// (`idx_auth_keys_hash`): one SEARCH instead of loading every
    /// key; the constant-time digest comparison against the stored
    /// row is kept (the SQL never sees the raw token).
    pub fn find_by_token(&self, token: &str) -> Option<KeyRecord> {
        if token.is_empty() {
            return None;
        }
        let presented_hash = hash_token(token);
        let row = self.store.auth_get_by_hash(&presented_hash).ok()??;
        if !constant_time_eq(presented_hash.as_bytes(), row.key_hash.as_bytes()) {
            return None;
        }
        let rec = KeyRecord::from(&row);
        // I1: expired keys authenticate as unknown (401 everywhere,
        // including /mcp paths that only call find_by_token). The
        // record itself stays listed/gettable for revival.
        if rec.is_expired() {
            return None;
        }
        Some(rec)
    }

    pub fn touch_key(&self, id: &str) {
        let _ = self.store.auth_touch_key(id, now_ms());
    }

    /// Update name/profile/owner/budget. `None` fields keep the old
    /// value except budget, where `Some(None)` clears the cap.
    pub fn update_key(
        &self,
        id: &str,
        name: Option<&str>,
        profile: Option<&str>,
        owner: Option<Option<&str>>,
        budget: Option<(Option<f64>, String, String)>,
    ) -> Result<KeyRecord, String> {
        self.update_key_with_expiry(id, name, profile, owner, budget, None)
    }

    /// I1: update including expiry. `expires: None` keeps the old value;
    /// `Some(None)` clears it; `Some(Some(ms))` sets it.
    #[allow(clippy::too_many_arguments)]
    pub fn update_key_with_expiry(
        &self,
        id: &str,
        name: Option<&str>,
        profile: Option<&str>,
        owner: Option<Option<&str>>,
        budget: Option<(Option<f64>, String, String)>,
        expires: Option<Option<i64>>,
    ) -> Result<KeyRecord, String> {
        self.update_key_inner(id, name, profile, owner, budget, expires, None)
    }

    /// Update including expiry and the optional model allowlist.
    /// `allowed: None` keeps the old list; `Some(list)` replaces it
    /// (empty list = back to every model).
    #[allow(clippy::too_many_arguments)]
    pub fn update_key_with_allowed_models(
        &self,
        id: &str,
        name: Option<&str>,
        profile: Option<&str>,
        owner: Option<Option<&str>>,
        budget: Option<(Option<f64>, String, String)>,
        expires: Option<Option<i64>>,
        allowed: Option<Vec<String>>,
    ) -> Result<KeyRecord, String> {
        // `None` = absent (keep); `Some(list)` = replace (empty = all).
        let allowed = allowed.map(Some);
        self.update_key_inner(id, name, profile, owner, budget, expires, allowed)
    }

    #[allow(clippy::too_many_arguments)]
    fn update_key_inner(
        &self,
        id: &str,
        name: Option<&str>,
        profile: Option<&str>,
        owner: Option<Option<&str>>,
        budget: Option<(Option<f64>, String, String)>,
        expires: Option<Option<i64>>,
        // Outer None = caller did not mention the allowlist (keep);
        // Some(None) = clear to all models; Some(Some(list)) = set.
        allowed: Option<Option<Vec<String>>>,
    ) -> Result<KeyRecord, String> {
        let mut row = self
            .store
            .auth_get_key(id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("unknown key `{id}`"))?;
        if let Some(n) = name {
            if !n.trim().is_empty() {
                let new_name = validate_name("key", n)?;
                if !new_name.eq_ignore_ascii_case(&row.name)
                    && self.list_keys()?.iter().any(|k| k.id != row.id && k.name.eq_ignore_ascii_case(&new_name))
                {
                    return Err(format!("key name `{new_name}` already exists"));
                }
                row.name = new_name;
            }
        }
        if let Some(p) = profile {
            let p = p.trim();
            if !p.is_empty() {
                if self.get_profile(p).is_none() {
                    return Err(format!("unknown profile `{p}`"));
                }
                row.profile = p.to_string();
            }
        }
        if let Some(o) = owner {
            row.owner = o.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        }
        if let Some((amount, period, basis)) = budget {
            row.budget_amount = amount.filter(|v| v.is_finite() && *v > 0.0);
            row.budget_period = normalize_period(&period);
            row.budget_basis = normalize_basis(&basis);
        }
        if let Some(exp) = expires {
            row.expires_ms = exp;
        }
        if let Some(allowed) = allowed {
            row.allowed_models_json = allowed
                .map(|v| normalize_allowed_models(&v))
                .filter(|v| !v.is_empty())
                .map(|v| serde_json::to_string(&v).unwrap_or_else(|_| "[]".to_string()));
        }
        self.store.auth_upsert_key(&row).map_err(|e| e.to_string())?;
        Ok(KeyRecord::from(&row))
    }

    /// Revoke immediately: the row (and its hash) is deleted, so the
    /// token fails verification on the very next request.
    pub fn revoke_key(&self, id: &str) -> Result<(), String> {
        self.store.auth_delete_key(id).map_err(|e| e.to_string())
    }

    /// Rotate a virtual key: new plaintext returned once, old digest
    /// replaced (old token invalid immediately).
    pub fn rotate_key(&self, id: &str) -> Result<(KeyRecord, String), String> {
        let mut row = self
            .store
            .auth_get_key(id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("unknown key `{id}`"))?;
        let plaintext = generate_virtual_key();
        row.key_hash = hash_token(&plaintext);
        row.key_plain = Some(plaintext.clone());
        self.store.auth_upsert_key(&row).map_err(|e| e.to_string())?;
        Ok((KeyRecord::from(&row), plaintext))
    }

    /// Record spend (USD, both bases) into today's ET bucket.
    pub fn record_spend(&self, key_id: &str, api_cost: f64, actual_cost: f64) -> Result<(), String> {
        self.record_spend_at(key_id, api_cost, actual_cost, now_ms())
    }

    pub fn record_spend_at(
        &self,
        key_id: &str,
        api_cost: f64,
        actual_cost: f64,
        ts_ms: i64,
    ) -> Result<(), String> {
        if !api_cost.is_finite() || !actual_cost.is_finite() {
            return Err("spend values must be finite".to_string());
        }
        self.store
            .auth_add_spend(key_id, &et_day(ts_ms), api_cost, actual_cost)
            .map_err(|e| e.to_string())
    }

    /// `(api, actual)` spend in the budget period containing `now_ms`.
    pub fn period_spend(&self, key_id: &str, period: &str, now_ms: i64) -> (f64, f64) {
        let (from, to) = et_period_range(period, now_ms);
        self.store
            .auth_spend_between(key_id, &from, &to)
            .unwrap_or((0.0, 0.0))
    }

    /// Budget gate for one record at `now_ms`: `Err(retry_after_s)`
    /// when over the cap (seconds to the next ET period reset).
    pub fn check_record_budget(&self, rec: &KeyRecord, now_ms: i64) -> Result<(), u64> {
        let Some(cap) = rec.budget_amount else {
            return Ok(());
        };
        let (api, actual) = self.period_spend(&rec.id, &rec.budget_period, now_ms);
        let spent = if rec.budget_basis.eq_ignore_ascii_case("actual") {
            actual
        } else {
            api
        };
        if spent >= cap {
            return Err(seconds_until_period_reset(
                &rec.budget_period,
                now_ms.max(0) as u64,
            ));
        }
        Ok(())
    }
}

pub fn normalize_period(period: &str) -> String {
    if period.trim().eq_ignore_ascii_case("monthly") {
        "monthly".to_string()
    } else {
        "daily".to_string()
    }
}

pub fn normalize_basis(basis: &str) -> String {
    if basis.trim().eq_ignore_ascii_case("actual") {
        "actual".to_string()
    } else {
        "api".to_string()
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Store-backed `/v1/*` bearer verifier (replaces
/// `StaticKeysVerifier` when an auth store is wired).
#[derive(Clone)]
pub struct StoreKeysVerifier {
    pub keys: Arc<KeyStore>,
}

impl std::fmt::Debug for StoreKeysVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StoreKeysVerifier(..)")
    }
}

impl ApiKeyVerifier for StoreKeysVerifier {
    fn grant_for_token(&self, token: &str) -> Option<KeyGrant> {
        let rec = self.keys.find_by_token(token)?;
        let profile = self.keys.profile_of(&rec);
        // Throttle `last_used` writes: inside the recent window the
        // conditional UPDATE is a no-op (see store::auth_touch_key).
        self.keys.touch_key(&rec.id);
        Some(KeyGrant {
            key_id: Some(rec.id),
            can_chat: profile_has(&profile, PERM_CHAT),
            allowed_models: rec.allowed_models.clone().unwrap_or_default(),
        })
    }
}

/// Store-backed budget checker (replaces `NoopBudgetChecker`).
/// Master key (`key_id: None`) and keys without a budget pass.
#[derive(Clone)]
pub struct StoreBudgetChecker {
    pub keys: Arc<KeyStore>,
}

impl std::fmt::Debug for StoreBudgetChecker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StoreBudgetChecker(..)")
    }
}

impl BudgetChecker for StoreBudgetChecker {
    fn check_budget(&self, grant: &KeyGrant) -> Result<(), u64> {
        let Some(id) = &grant.key_id else {
            return Ok(()); // master key exempt
        };
        let Some(rec) = self.keys.get_key(id).ok().flatten() else {
            return Ok(()); // unknown/static grant: legacy path stays uncapped
        };
        self.keys.check_record_budget(&rec, now_ms())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_keys() -> (TempDir, Arc<KeyStore>) {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let ks = Arc::new(KeyStore::open(store).unwrap());
        (dir, ks)
    }

    #[test]
    fn key_plaintext_shown_once_at_rest_hashed() {
        let (_dir, ks) = test_keys();
        let (rec, plain1) = ks.create_key("alice", "Chat", Some("alice@example"), None, "daily", "api").unwrap();
        let (rec2, plain2) = ks.create_key("bob", "", None, None, "", "").unwrap();
        assert!(plain1.starts_with("sk-dkr-") && !plain1.starts_with("sk-dkr-admin-"));
        assert_ne!(plain1, plain2, "two creates must differ");
        assert_eq!(rec2.profile, "Chat", "empty profile defaults to Chat");

        // At rest: the SHA-256 digest verifies the token (plaintext
        // is stored alongside it for the admin GUI Copy button).
        let stored = ks.store().auth_get_key(&rec.id).unwrap().unwrap();
        assert_eq!(stored.key_hash.len(), 64);
        assert_eq!(stored.key_hash, hash_token(&plain1));
        assert!(!stored.key_hash.contains(&plain1[7..15]));

        // Public JSON never carries key or hash.
        let pubjson = rec.public_json(0.0, 0.0).to_string();
        assert!(!pubjson.contains(&plain1));
        assert!(!pubjson.contains(&stored.key_hash));

        // Verification: right token matches, wrong/rotated/revoked do not.
        assert!(ks.find_by_token(&plain1).is_some());
        assert!(ks.find_by_token("sk-dkr-wrong").is_none());
        let (_r, plain3) = ks.rotate_key(&rec.id).unwrap();
        assert!(ks.find_by_token(&plain1).is_none(), "old token invalid after rotate");
        assert!(ks.find_by_token(&plain3).is_some());
        ks.revoke_key(&rec.id).unwrap();
        assert!(ks.find_by_token(&plain3).is_none(), "revoked immediately");
    }

    #[test]
    fn key_plaintext_round_trips_through_store() {
        let (_dir, ks) = test_keys();
        let (rec, plain) = ks.create_key("carol", "Chat", None, None, "daily", "api").unwrap();
        assert_eq!(rec.key_plain.as_deref(), Some(plain.as_str()), "create keeps plaintext on the record");
        let stored = ks.store().auth_get_key(&rec.id).unwrap().unwrap();
        assert_eq!(stored.key_plain.as_deref(), Some(plain.as_str()), "plaintext stored at rest for admin Copy");
        let listed = ks.list_keys().unwrap();
        let found = listed.iter().find(|k| k.id == rec.id).expect("created key listed");
        assert_eq!(found.key_plain.as_deref(), Some(plain.as_str()), "list round-trips the plaintext");
        let (_r, plain2) = ks.rotate_key(&rec.id).unwrap();
        let stored2 = ks.store().auth_get_key(&rec.id).unwrap().unwrap();
        assert_eq!(stored2.key_plain.as_deref(), Some(plain2.as_str()), "rotate stores the new plaintext");
    }

    #[test]
    fn budget_table_and_enforcement_402() {
        let (_dir, ks) = test_keys();
        let now = now_ms();
        // Daily default cap $1.00 api basis.
        let (rec, _plain) = ks.create_key("capped", "Chat", None, Some(1.0), "daily", "api").unwrap();
        assert_eq!(rec.budget_period, "daily");
        assert!(ks.check_record_budget(&rec, now).is_ok());
        ks.record_spend_at(&rec.id, 0.60, 0.10, now).unwrap();
        assert!(ks.check_record_budget(&rec, now).is_ok());
        ks.record_spend_at(&rec.id, 0.50, 0.10, now).unwrap();
        let retry = ks.check_record_budget(&rec, now).expect_err("over daily cap");
        assert!(retry > 0 && retry <= 86_400, "retry-after within a day: {retry}");
        assert_eq!(retry, seconds_until_period_reset("daily", now as u64));

        // Actual basis counts actual dollars, not api dollars.
        let (rec_a, _) = ks.create_key("actual", "Chat", None, Some(0.50), "daily", "actual").unwrap();
        ks.record_spend_at(&rec_a.id, 5.00, 0.10, now).unwrap();
        assert!(ks.check_record_budget(&rec_a, now).is_ok(), "api spend ignored on actual basis");
        ks.record_spend_at(&rec_a.id, 0.0, 0.45, now).unwrap();
        assert!(ks.check_record_budget(&rec_a, now).is_err(), "actual spend over cap");

        // Monthly period: yesterday's spend does not count today-daily,
        // but counts in the same month.
        let (rec_m, _) = ks.create_key("monthly", "Chat", None, Some(1.0), "monthly", "api").unwrap();
        let yesterday = now - 86_400_000;
        if et_period_range("monthly", yesterday).0 == et_period_range("monthly", now).0 {
            ks.record_spend_at(&rec_m.id, 1.50, 0.0, yesterday).unwrap();
            assert!(ks.check_record_budget(&rec_m, now).is_err(), "same-month spend counts");
        }

        // No budget = uncapped.
        let (rec_u, _) = ks.create_key("free", "Chat", None, None, "daily", "api").unwrap();
        ks.record_spend_at(&rec_u.id, 999.0, 999.0, now).unwrap();
        assert!(ks.check_record_budget(&rec_u, now).is_ok());
    }

    #[test]
    fn key_and_profile_name_validation() {
        let (_dir, ks) = test_keys();
        // Blank / whitespace-only key names rejected (no "unnamed" fallback).
        assert!(ks.create_key("", "Chat", None, None, "daily", "api").is_err());
        assert!(ks.create_key("   ", "Chat", None, None, "daily", "api").is_err());
        // Charset: "/" and "!" rejected; control chars / backslash too.
        assert!(ks.create_key("bad/name!", "Chat", None, None, "daily", "api").is_err());
        assert!(ks.create_key("bad name/x!", "Chat", None, None, "daily", "api").is_err());
        assert!(ks.create_key("bad\\name", "Chat", None, None, "daily", "api").is_err());
        assert!(ks.create_key("bad\tname", "Chat", None, None, "daily", "api").is_err());
        // >64 chars rejected.
        let long65 = "k".repeat(65);
        assert!(ks.create_key(&long65, "Chat", None, None, "daily", "api").is_err());
        // Normal names succeed.
        let (alice, _) = ks.create_key("alice", "Chat", None, None, "daily", "api").unwrap();
        assert!(ks.create_key("Weekly Key", "Chat", None, None, "daily", "api").is_ok());
        assert!(ks.create_key("lead-agent-router", "Chat", None, None, "daily", "api").is_ok());
        // Duplicate (exact and case variant) rejected.
        assert!(ks.create_key("alice", "Chat", None, None, "daily", "api").is_err());
        assert!(ks.create_key("ALICE", "Chat", None, None, "daily", "api").is_err());
        // Update rename: bad charset/duplicates rejected; same name kept OK; blank keeps legacy.
        assert!(ks.update_key(&alice.id, Some("bad/name"), None, None, None).is_err());
        let (bob, _) = ks.create_key("bob", "Chat", None, None, "daily", "api").unwrap();
        assert!(ks.update_key(&bob.id, Some("alice"), None, None, None).is_err());
        assert!(ks.update_key(&alice.id, Some("alice"), None, None, None).is_ok());
        assert!(ks.update_key(&alice.id, Some("   "), None, None, None).is_ok(), "blank rename keeps existing (legacy)");
        assert_eq!(ks.get_key(&alice.id).unwrap().unwrap().name, "alice");
        assert!(ks.update_key(&alice.id, Some("alice2"), None, None, None).is_ok());
        // Profiles: same charset/length rules; duplicate/blank rejected; normal CRUD works.
        assert!(ks.create_profile("bad/name!", &["chat".into()]).is_err());
        assert!(ks.create_profile("", &["chat".into()]).is_err());
        assert!(ks.create_profile("   ", &["chat".into()]).is_err());
        assert!(ks.create_profile(&"p".repeat(65), &["chat".into()]).is_err());
        let p = ks.create_profile("Reader", &["chat".into(), "read".into()]).unwrap();
        assert_eq!(p.name, "Reader");
        assert!(ks.create_profile("reader", &["chat".into()]).is_err());
        let p2 = ks.update_profile("Reader", &["chat".into()]).unwrap();
        assert_eq!(p2.permissions, vec!["chat".to_string()]);
        ks.delete_profile("Reader").unwrap();
        assert!(ks.get_profile("Reader").is_none());
    }

    #[test]
    fn builtin_profiles_and_permission_implications() {
        let builtins = builtin_profiles();
        let chat = builtins.iter().find(|p| p.name == "Chat").unwrap();
        assert_eq!(chat.permissions, vec!["chat"]);
        let viewer = builtins.iter().find(|p| p.name == "Viewer").unwrap();
        assert!(profile_has(viewer, PERM_CHAT) && profile_has(viewer, PERM_READ));
        assert!(!profile_has(viewer, PERM_EDIT_ROUTING));
        let admin = builtins.iter().find(|p| p.name == "Admin").unwrap();
        for perm in [PERM_CHAT, PERM_READ, PERM_EDIT_ROUTING, PERM_RUN_TESTS, PERM_KEY_MANAGEMENT] {
            assert!(profile_has(admin, perm), "Admin needs {perm}");
        }
        // edit_routing / run_tests each imply read.
        assert!(normalize_permissions(&["edit_routing".into()]).contains(&"read".to_string()));
        assert!(normalize_permissions(&["run_tests".into()]).contains(&"read".to_string()));
        assert!(!normalize_permissions(&["chat".into()]).contains(&"read".to_string()));
        // Unknown permissions dropped.
        assert!(normalize_permissions(&["bogus".into()]).is_empty());
    }

    #[test]
    fn default_deny_undeclared_route_needs_admin() {
        assert_eq!(permission_for_route("GET", "/api/providers"), Some(PERM_READ));
        assert_eq!(permission_for_route("POST", "/api/providers"), Some(PERM_EDIT_ROUTING));
        assert_eq!(permission_for_route("POST", "/api/providers/p1/test"), Some(PERM_RUN_TESTS));
        assert_eq!(permission_for_route("POST", "/api/providers/p1/models/refresh"), Some(PERM_EDIT_ROUTING));
        assert_eq!(permission_for_route("POST", "/api/providers/p1/usage-tokens"), Some(PERM_USAGE_PUSH));
        assert_eq!(permission_for_route("POST", "/api/dry-run"), Some(PERM_RUN_TESTS));
        assert_eq!(permission_for_route("POST", "/api/keys"), Some(PERM_KEY_MANAGEMENT));
        assert_eq!(permission_for_route("GET", "/api/acp/harnesses"), Some(PERM_READ));
        assert_eq!(permission_for_route("POST", "/api/acp/connect"), None);
        // Undeclared / master-only routes have no route permission.
        assert_eq!(permission_for_route("GET", "/api/backup"), None);
        assert_eq!(permission_for_route("POST", "/api/restore"), None);
        assert_eq!(permission_for_route("GET", "/api/nonsense"), None);
        assert_eq!(mcp_tool_permission("duskrouter_dry_run"), Some(PERM_RUN_TESTS));
        assert_eq!(mcp_tool_permission("duskrouter_restore"), None);
        assert_eq!(mcp_tool_permission("duskrouter_unknown_tool"), None);
    }

    /// S3-E1 RED: an expired key must not authenticate via the indexed
    /// lookup, and a revoked key must not come back.
    #[test]
    fn find_by_token_expired_and_revoked_still_denied() {
        let (_dir, ks) = test_keys();
        let (rec, plain) = ks
            .create_key_with_expiry("svc", "Chat", None, None, "daily", "api", Some(now_ms() - 1))
            .unwrap();
        assert!(ks.find_by_token(&plain).is_none(), "expired key must not authenticate");
        ks.revoke_key(&rec.id).unwrap();
        assert!(ks.find_by_token(&plain).is_none(), "revoked key must not authenticate");
    }

    /// S3-E1 RED: repeated touches inside the 60 s window must not move
    /// `last_used_ms`; the key still authenticates with a record.
    #[test]
    fn touch_key_throttled_within_recent_window() {
        let (_dir, ks) = test_keys();
        let (rec, plain) = ks.create_key("svc", "Chat", None, None, "daily", "api").unwrap();
        ks.touch_key(&rec.id);
        let first = ks
            .store()
            .auth_get_key(&rec.id)
            .unwrap()
            .unwrap()
            .last_used_ms
            .expect("touch writes last_used");
        ks.touch_key(&rec.id);
        let second = ks
            .store()
            .auth_get_key(&rec.id)
            .unwrap()
            .unwrap()
            .last_used_ms
            .expect("last_used survives");
        assert_eq!(first, second, "second touch within window must be a no-op");
        let found = ks.find_by_token(&plain).expect("key still authenticates");
        assert!(found.last_used_ms.is_some(), "last_used is recorded for the UI");
    }
}
