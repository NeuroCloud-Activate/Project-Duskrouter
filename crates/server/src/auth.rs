//! Plan Task 22: GUI auth, master admin key, sessions, bootstrap
//! (decisions §18/§18.1).
//!
//! - Admin login: username + password. The username (chosen at
//!   first-run setup) is stored in plaintext beside the password
//!   hash in `secrets.json`; the password is an argon2id PHC string.
//!   Installs created before usernames existed have no stored
//!   username and keep password-only sign-in until `reset-login`
//!   re-arms setup (see `verify_login`).
//! - Master admin key `sk-dkr-admin-…`: generated at first-run
//!   setup, shown once, SHA-256 stored (in `secrets.json`), rotatable
//!   by the master key or a GUI admin session only.
//! - Bootstrap: first-run setup with username + password only
//!   (no token). Once an admin exists, bootstrap is closed.
//! - Sessions: 12 h idle expiry; cookie `HttpOnly; SameSite=Lax`
//!   (`Secure` only when the request arrived over HTTPS).
//! - Login rate limit: 5 failures/min per client + `Retry-After`.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use argon2::password_hash::{PasswordHasher as _, PasswordVerifier as _};
use argon2::{Algorithm, Argon2, Params, PasswordHash, Version};
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use rand::RngCore as _;
use serde_json::{json, Map, Value};

/// Best-effort durability ops (bootstrap `persist`, `create_dir_all`,
/// unix chmod spots) must not be silently swallowed: warn with the
/// operation + path only, never secret contents. Returns nothing —
/// callers keep their existing best-effort control flow (e.g. a failed
/// bootstrap-attempt counter must not lock the operator out) but the
/// failure is now visible.
fn warn_best_effort(op: &str, path: &Path, err: &std::io::Error) {
    tracing::warn!(op, path = %path.display(), "{err}");
}

use crate::keys::{generate_master_key, hash_token, token_matches_hash, KeyStore, PERM_KEY_MANAGEMENT};
use crate::proxy::constant_time_eq;
use crate::store::Store;

pub const SESSION_COOKIE: &str = "session";
pub const CSRF_COOKIE: &str = "csrf";
pub const SESSION_IDLE_MS: i64 = 12 * 60 * 60 * 1000;
const LOGIN_WINDOW: Duration = Duration::from_secs(60);
const LOGIN_MAX_FAILURES: usize = 5;
const LOGIN_GLOBAL_MAX_FAILURES: usize = 30;
const BEARER_MAX_FAILURES: usize = 5;
const BEARER_GLOBAL_MAX_FAILURES: usize = 30;
/// Per-client bearer cap used by the /api and /mcp surfaces (login-scale
/// 5/60s, checked before verifying). Applied via
/// `bearer_retry_after_s_capped` so the shared 30/60s guard
/// (`BEARER_MAX_FAILURES`) stays as the plain helper's default.
pub const BEARER_SURFACE_MAX_FAILURES: usize = 5;
/// Absolute session lifetime regardless of activity (I3).
const SESSION_ABSOLUTE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const SECURE_COOKIES_ENV: &str = "DUSKROUTER_SECURE_COOKIES";

/// Cloudflare Access: RS256 public-key set (JWK `keys`) cached this long.
pub const CF_ACCESS_KEYS_TTL: Duration = Duration::from_secs(3600);

/// Cap for the JWKS fetch body (FIX-auth #2, R5 MEDIUM-1): a fast or
/// compromised origin must not stream unbounded bytes into memory
/// inside the 10 s request timeout (timeouts bound time, not bytes).
/// A real Access JWKS is a few KB; 2 MiB is generous headroom.
pub const MAX_JWKS_BODY_BYTES: usize = 2 * 1024 * 1024;

/// One RSA public key from the Cloudflare Access certs endpoint.
/// `n_b64`/`e_b64` are base64url-encoded (no padding) as served in JWK.
#[derive(Debug, Clone)]
pub struct CfAccessKey {
    pub kid: String,
    pub n_b64: String,
    pub e_b64: String,
}

/// Bare team host from a configured `accessTeamDomain` (which may be
/// `team.example` or an `https://` URL): scheme/port/path stripped,
/// and a trailing `.cloudflareaccess.com` suffix removed so the
/// suffix is never doubled (`team.cloudflareaccess.com` config ->
/// `team`). Empty for unparseable input.
pub fn cf_team_host(team_domain: &str) -> String {
    let v = team_domain.trim();
    let rest = v
        .strip_prefix("https://")
        .or_else(|| v.strip_prefix("http://"))
        .unwrap_or(v);
    let host = crate::proxy::host_of(&rest.split('/').next().unwrap_or(rest).to_ascii_lowercase());
    host.strip_suffix(".cloudflareaccess.com").unwrap_or(&host).to_string()
}

/// Access validation is active only when BOTH the team domain and the
/// app AUD are configured. No team configured (LAN mode) skips
/// validation entirely so LAN use is unchanged.
pub fn cf_access_required(team_domain: Option<&str>, aud: Option<&str>) -> bool {
    let team_ok = team_domain.map(cf_team_host).map(|s| !s.is_empty()).unwrap_or(false);
    let aud_ok = aud.map(str::trim).map(|s| !s.is_empty()).unwrap_or(false);
    team_ok && aud_ok
}

/// `iss` expected for a team domain: `https://<team>.cloudflareaccess.com`.
/// `<team>` is the bare host (see [`cf_team_host`]) — a configured
/// `https://team.cloudflareaccess.com` never doubles the suffix.
pub fn cf_access_expected_iss(team_domain: &str) -> String {
    format!("https://{}.cloudflareaccess.com", cf_team_host(team_domain))
}

/// Base64url decode (with or without padding). `None` on bad input.
fn b64url_decode(input: &str) -> Option<Vec<u8>> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let clean: Vec<u8> = input.bytes().filter(|b| *b != b'=').collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4 + 3);
    let mut acc: u32 = 0;
    let mut nbits = 0u32;
    for &b in &clean {
        let v = TABLE.iter().position(|&c| c == b)? as u32;
        acc = (acc << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
    }
    Some(out)
}

/// Verify a Cloudflare Access JWT (`Cf-Access-Jwt-Assertion`):
/// RS256 signature against the cached key set + `aud` + `iss` + `exp`.
/// `now_unix` is the current time in seconds. Err is a short static
/// reason (never echoes the token).
pub fn verify_cf_access_jwt(
    token: &str,
    keys: &[CfAccessKey],
    expected_iss: &str,
    expected_aud: &str,
    now_unix: i64,
) -> Result<(), &'static str> {
    let mut parts = token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Err("malformed jwt");
    };
    if parts.next().is_some() {
        return Err("malformed jwt");
    }
    let header_bytes = b64url_decode(header_b64).ok_or("bad header encoding")?;
    let header: Value = serde_json::from_slice(&header_bytes).map_err(|_| "bad header json")?;
    if header.get("alg").and_then(Value::as_str) != Some("RS256") {
        return Err("alg not RS256");
    }
    let kid = header.get("kid").and_then(Value::as_str).unwrap_or("");
    let key = keys
        .iter()
        .find(|k| k.kid == kid || kid.is_empty())
        .ok_or("unknown kid")?;
    let n = b64url_decode(&key.n_b64).ok_or("bad key modulus encoding")?;
    let e = b64url_decode(&key.e_b64).ok_or("bad key exponent encoding")?;
    if n.is_empty() || e.is_empty() {
        return Err("empty key component");
    }
    let signature = b64url_decode(sig_b64).ok_or("bad signature encoding")?;
    let signing_input = format!("{header_b64}.{payload_b64}");
    let components =
        aws_lc_rs::rsa::PublicKeyComponents::<Vec<u8>> { n: n.clone(), e: e.clone() };
    components
        .verify(
            &aws_lc_rs::signature::RSA_PKCS1_2048_8192_SHA256,
            signing_input.as_bytes(),
            &signature,
        )
        .map_err(|_| "signature verification failed")?;
    let payload_bytes = b64url_decode(payload_b64).ok_or("bad payload encoding")?;
    let claims: Value =
        serde_json::from_slice(&payload_bytes).map_err(|_| "bad payload json")?;
    let exp = claims.get("exp").and_then(Value::as_i64).ok_or("missing exp")?;
    if exp <= now_unix {
        return Err("jwt expired");
    }
    let aud_ok = match claims.get("aud") {
        Some(Value::String(s)) => s == expected_aud,
        Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(expected_aud)),
        _ => false,
    };
    if !aud_ok {
        return Err("audience mismatch");
    }
    let iss = claims.get("iss").and_then(Value::as_str).unwrap_or("");
    if iss != expected_iss {
        return Err("issuer mismatch");
    }
    Ok(())
}

/// Certs URL must be https on a `*.cloudflareaccess.com` host (the
/// `{team}.cloudflareaccess.com` URL built from `accessTeamDomain`).
/// Anything else (http, bare IP, attacker host via config/override)
/// is refused before any fetch — fail-closed, as before.
pub fn cf_certs_url_ok(url: &str) -> bool {
    let Some(rest) = url.trim().strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or(rest);
    let host = crate::proxy::host_of(&host.to_ascii_lowercase());
    host.ends_with(".cloudflareaccess.com") && host.len() > ".cloudflareaccess.com".len()
}

/// Fetch and parse the Access certs JWKS. Uses the hardened
/// `.no_proxy()` client pattern (like upstream.rs/jev.rs) so a proxy
/// env var cannot reroute the key fetch, pins validated addresses
/// (`ssrf::resolve_and_pin`, private blocked) so a DNS flip cannot
/// reroute to a blocked target, and refuses non-`cloudflareaccess.com`
/// certs URLs. Fail-closed: any error propagates to a 401 upstream.
pub async fn fetch_cf_access_keys(certs_url: &str) -> Result<Vec<CfAccessKey>, String> {
    #[cfg(not(test))]
    if !cf_certs_url_ok(certs_url) {
        return Err("cf certs url is not a cloudflareaccess https url".to_string());
    }
    let (host, addrs) =
        crate::ssrf::resolve_and_pin(certs_url, cfg!(test)).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .user_agent("node-fetch/2.6.9")
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .resolve_to_addrs(&host, &addrs)
        .build()
        .map_err(|e| format!("cf certs client build failed: {e}"))?;
    let resp = client
        .get(certs_url)
        .send()
        .await
        .map_err(|e| format!("cf certs fetch failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("cf certs fetch failed: {e}"))?;
    // Capped chunked read (catalog.rs `read_capped_text` pattern):
    // `.json()` would buffer an unbounded body — a fast/compromised
    // origin could stream GBs inside the 10 s timeout (FIX-auth #2).
    let mut stream = resp.bytes_stream();
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
        let chunk = chunk.map_err(|e| format!("cf certs fetch failed: {e}"))?;
        if body.len() + chunk.len() > MAX_JWKS_BODY_BYTES {
            return Err(format!(
                "cf certs body exceeded {MAX_JWKS_BODY_BYTES} byte cap"
            ));
        }
        body.extend_from_slice(&chunk);
    }
    parse_jwks_capped(&body)
}

/// Parse and validate a JWKS body (already length-checked by the
/// caller / this fn's cap check): RSA `keys` only, fail-closed on a
/// missing/empty key set. `pub` so other fetchers share one parser.
pub fn parse_jwks_capped(body: &[u8]) -> Result<Vec<CfAccessKey>, String> {
    if body.len() > MAX_JWKS_BODY_BYTES {
        return Err(format!(
            "cf certs body exceeded {MAX_JWKS_BODY_BYTES} byte cap"
        ));
    }
    let doc: Value =
        serde_json::from_slice(body).map_err(|e| format!("cf certs parse failed: {e}"))?;
    let Some(arr) = doc.get("keys").and_then(Value::as_array) else {
        return Err("cf certs payload missing keys array".to_string());
    };
    let mut out = Vec::new();
    for k in arr {
        if k.get("kty").and_then(Value::as_str) != Some("RSA") {
            continue;
        }
        let (Some(kid), Some(n), Some(e)) = (
            k.get("kid").and_then(Value::as_str),
            k.get("n").and_then(Value::as_str),
            k.get("e").and_then(Value::as_str),
        ) else {
            continue;
        };
        out.push(CfAccessKey {
            kid: kid.to_string(),
            n_b64: n.to_string(),
            e_b64: e.to_string(),
        });
    }
    if out.is_empty() {
        return Err("cf certs payload contained no RSA keys".to_string());
    }
    Ok(out)
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// OWASP-recommended Argon2id params (64 MiB, t=3, p=2, 32-byte
/// output). Single admin; hashing runs via `spawn_blocking`.
/// Both hash and verify use these so existing hashes still verify.
fn argon2id() -> Argon2<'static> {
    Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        Params::new(65536, 3, 2, Some(32)).expect("valid argon2id params"),
    )
}

/// Hash a password with argon2id → PHC string (sync; prefer the
/// `*_blocking` async wrappers on the request path).
pub fn hash_password(password: &str) -> Result<String, String> {
    // argon2 0.6 `hash_password` generates a random salt internally
    // (getrandom feature) and returns the PHC string.
    argon2id()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| format!("argon2 hash failed: {e}"))
}

pub fn verify_password(password: &str, phc: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(phc) else {
        return false;
    };
    argon2id()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Username rules for first-run setup: 1-64 characters after trim, no
/// control characters. The stored value is trimmed; comparison is
/// case-insensitive (see `verify_login`).
pub fn validate_username(username: &str) -> Result<String, String> {
    let u = username.trim();
    if u.is_empty() {
        return Err("username is required".to_string());
    }
    if u.chars().count() > 64 {
        return Err("username must be at most 64 characters".to_string());
    }
    if u.chars().any(|c| c.is_control()) {
        return Err("username must not contain control characters".to_string());
    }
    Ok(u.to_string())
}

/// Dummy PHC verified on the wrong-username path so a bad username costs
/// the same Argon2id work as a bad password (no timing oracle).
const DUMMY_PHC: &str =
    "$argon2id$v=19$m=65536,t=3,p=2$c29tZXNhbHQAAAAAAAAAAA$A7V8k5Q1m9xP2yR4sT6uW8aB0cD2eF4gH6iJ8kL0mNQ";

/// Argon2id hash off the async runtime (`spawn_blocking`, §21).
pub async fn hash_password_blocking(password: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || hash_password(&password))
        .await
        .map_err(|e| format!("hash task failed: {e}"))?
}

pub async fn verify_password_blocking(password: String, phc: String) -> bool {
    tokio::task::spawn_blocking(move || verify_password(&password, &phc))
        .await
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct Session {
    pub csrf: String,
    pub created_ms: i64,
    pub last_seen_ms: i64,
    /// Signed-in account: the admin username or an `auth_users` row.
    pub username: String,
    /// True only for the built-in admin account.
    pub is_admin: bool,
    /// Profile name for `auth_users` sessions ("" for admin).
    pub profile: String,
}

/// Public view of who owns a session (never carries any secret).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionUser {
    pub username: String,
    pub is_admin: bool,
    pub profile: String,
}

/// Authenticated identity for one `/api` request (middleware-inserted).
#[derive(Debug, Clone, PartialEq)]
pub enum AuthIdentity {
    /// Master admin key (`sk-dkr-admin-…`).
    Master,
    /// GUI admin password session.
    GuiAdmin,
    /// GUI session of an `auth_users` account: profile-gated, never admin.
    GuiUser {
        username: String,
        profile: String,
        permissions: Vec<String>,
    },
    /// Virtual key with its profile permissions.
    Virtual {
        key_id: String,
        profile: String,
        permissions: Vec<String>,
        /// Optional per-key model allowlist; empty = every model.
        allowed_models: Vec<String>,
    },
}

impl AuthIdentity {
    pub fn is_master_or_gui(&self) -> bool {
        matches!(self, AuthIdentity::Master | AuthIdentity::GuiAdmin)
    }

    pub fn is_master(&self) -> bool {
        matches!(self, AuthIdentity::Master)
    }

    pub fn key_id(&self) -> Option<&str> {
        match self {
            AuthIdentity::Virtual { key_id, .. } => Some(key_id),
            _ => None,
        }
    }

    /// Per-key model allowlist for a virtual key; master/GUI and
    /// unrestricted keys return an empty list (= every model).
    pub fn allowed_models(&self) -> &[String] {
        match self {
            AuthIdentity::Virtual { allowed_models, .. } => allowed_models,
            _ => &[],
        }
    }

    pub fn has_permission(&self, permission: &str) -> bool {
        match self {
            AuthIdentity::Master | AuthIdentity::GuiAdmin => true,
            AuthIdentity::GuiUser { permissions, .. }
            | AuthIdentity::Virtual { permissions, .. } => {
                permissions.iter().any(|p| p == permission)
            }
        }
    }

    pub fn can_manage_keys(&self) -> bool {
        self.has_permission(PERM_KEY_MANAGEMENT)
    }
}

/// Auth service: owns the store, key store, `secrets.json`, GUI
/// sessions and login-attempt windows. Cloneable via `Arc`.
pub struct AuthService {
    store: Arc<Store>,
    keys: Arc<KeyStore>,
    data_dir: PathBuf,
    secrets: Mutex<Value>,
    sessions: Mutex<HashMap<String, Session>>,
    login_failures: Mutex<HashMap<String, VecDeque<Instant>>>,
    /// I1: bearer-auth failures per client (+ global) on /api/* and
    /// /v1 verifier denials. Same client-id logic as the login guard.
    bearer_failures: Mutex<HashMap<String, VecDeque<Instant>>>,
    /// CSRF token injected by middleware so the legacy inner
    /// `/api` CSRF gate (proxy.rs) passes after identity checks here.
    pub inner_csrf: String,
}

impl std::fmt::Debug for AuthService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuthService(..)")
    }
}

fn secrets_path(dir: &Path) -> PathBuf {
    dir.join("secrets.json")
}

/// Storage key for `secrets.json` at rest (AES-256-GCM via the
/// existing `aws-lc-rs` dependency; same primitive as the backup
/// envelope in `jev::backup_secrets`). The key lives OUTSIDE the
/// data volume: `DUSKROUTER_STORAGE_KEY_FILE` if set, else
/// `/run/secrets/storage.key` (the compose stack's secrets dir),
/// else `<data_dir>/storage.key` as a dev fallback. Generated
/// 0600 on first start when missing. A legacy plaintext
/// `secrets.json` still loads as-is and encrypts on next save.
const STORAGE_ENVELOPE: &str = "duskrouter-secrets";
const STORAGE_AAD: &[u8] = b"duskrouter-secrets";
/// Fail-closed if neither the env file nor the compose secrets
/// mount can supply a key. Shared mounts are read-only in
/// compose (`/run/secrets:ro` on the server), so the key is
/// generated by the operator/first-start script into
/// `./data-host`, not by the server itself.
pub const STORAGE_KEY_ENV: &str = "DUSKROUTER_STORAGE_KEY_FILE";
const STORAGE_KEY_DEFAULT: &str = "/run/secrets/storage.key";

fn storage_key_path(dir: &Path) -> PathBuf {
    storage_key_path_from_env(dir, std::env::var(STORAGE_KEY_ENV).ok())
}

fn storage_key_path_from_env(dir: &Path, env_value: Option<String>) -> PathBuf {
    if let Some(p) = env_value {
        let p = p.trim().to_string();
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if Path::new(STORAGE_KEY_DEFAULT).exists() {
        return PathBuf::from(STORAGE_KEY_DEFAULT);
    }
    dir.join("storage.key")
}

/// True when `path` is the in-data-dir dev fallback (as opposed to
/// an operator-provisioned env file or the compose secrets mount).
/// FIX-auth #4: generating a *new* key there in production would put
/// key and ciphertext in the same volume (a stolen data dir =
/// decrypted secrets), so generation is refused outside tests;
/// an already-provisioned fallback key still loads.
fn storage_key_is_data_fallback(dir: &Path, path: &Path) -> bool {
    path == dir.join("storage.key")
}

/// True when generation at the in-data-dir fallback is allowed:
/// under `cfg(test)` (unit tests) or when the data dir lives under
/// the system temp dir (integration tests compile the lib with
/// `cfg(test)` off but use `tempfile` dirs — e2e). Production data
/// dirs (`~/.duskrouter`, docker volumes) are never under temp, so
/// they stay refused.
fn storage_key_generation_allowed(dir: &Path) -> bool {
    if cfg!(test) {
        return true;
    }
    let temp = std::env::temp_dir();
    dir.starts_with(&temp) || temp.starts_with(dir)
}

fn parse_storage_key(bytes: &[u8]) -> Option<[u8; 32]> {
    // A provisioned key file may be 32 raw bytes (binary, possibly not
    // valid UTF-8) — never route those through a &str read. Trimming
    // whitespace (e.g. a trailing newline on a hex file) is ASCII-only.
    let is_ws = |b: &u8| b.is_ascii_whitespace();
    let start = bytes.iter().position(|b| !is_ws(b))?;
    let end = bytes.iter().rposition(|b| !is_ws(b))? + 1;
    let t = &bytes[start..end];
    // Hex (64 ASCII chars) or raw 32-byte file content.
    if t.len() == 64 {
        if let Ok(text) = std::str::from_utf8(t) {
            if let Ok(hex_bytes) = (0..32)
                .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16))
                .collect::<Result<Vec<u8>, _>>()
            {
                let mut key = [0u8; 32];
                key.copy_from_slice(&hex_bytes);
                return Some(key);
            }
        }
    }
    if t.len() == 32 {
        let mut key = [0u8; 32];
        key.copy_from_slice(t);
        return Some(key);
    }
    None
}

fn load_storage_key_at(dir: &Path, path: &Path) -> Result<[u8; 32], String> {
    if path.exists() {
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("read storage key {}: {e}", path.display()))?;
        return parse_storage_key(&bytes).ok_or_else(|| {
            format!(
                "storage key {} malformed (expected 32 bytes or 64 hex chars); refusing to start",
                path.display()
            )
        });
    }
    // FIX-auth #4: never *generate* a new key at the in-data-dir
    // fallback in production — key and ciphertext in one volume
    // defeats at-rest encryption. Fail closed with provisioning
    // guidance. `cfg!(test)` / temp-dir data dirs keep the test
    // suites working (an existing fallback key above still loads
    // in production).
    if storage_key_is_data_fallback(dir, &path) && !storage_key_generation_allowed(dir) {
        return Err(format!(
            "no storage key at {} and no {} / {} provisioned; refusing to generate a key inside the data dir (key + ciphertext in one volume). Provision 32-byte/64-hex key via {STORAGE_KEY_ENV} or {STORAGE_KEY_DEFAULT} and restart",
            path.display(),
            STORAGE_KEY_ENV,
            STORAGE_KEY_DEFAULT
        ));
    }
    // Generate 0600 on first start if the parent dir is writable.
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            warn_best_effort("create storage-key parent dir", parent, &e);
        }
    }
    let key_hex = random_hex(32);
    let tmp = path.with_extension("key.tmp");
    std::fs::write(&tmp, &key_hex)
        .map_err(|e| format!("write storage key {}: {e}; refusing to start", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)) {
            warn_best_effort("chmod storage key tmp", &tmp, &e);
        }
    }
    std::fs::rename(&tmp, &path).map_err(|e| {
        format!(
            "install storage key {}: {e}; refusing to start (key file must be provisioned 0600 outside the data volume)",
            path.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            warn_best_effort("chmod storage key", &path, &e);
        }
    }
    parse_storage_key(key_hex.as_bytes())
        .ok_or_else(|| "generated storage key unparseable".to_string())
}

fn load_storage_key(dir: &Path) -> Result<[u8; 32], String> {
    load_storage_key_at(dir, &storage_key_path(dir))
}

fn encrypt_secrets_value(secrets: &Value, key: &[u8; 32]) -> Result<Value, String> {
    use aws_lc_rs::aead;
    let plaintext =
        serde_json::to_vec(secrets).map_err(|e| format!("serialize secrets: {e}"))?;
    let mut nonce_arr = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce_arr);
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, key)
        .map_err(|e| format!("secrets cipher init failed: {e}"))?;
    let nonce = aead::Nonce::assume_unique_for_key(nonce_arr);
    let key = aead::LessSafeKey::new(unbound);
    let mut sealed = plaintext;
    key.seal_in_place_append_tag(nonce, aead::Aad::from(STORAGE_AAD), &mut sealed)
        .map_err(|e| format!("encrypt secrets failed: {e}"))?;
    Ok(json!({
        "format": STORAGE_ENVELOPE,
        "version": 1,
        "cipher": {
            "algo": "aes-256-gcm",
            "nonce": crate::jev::backup_secrets::base64_encode(&nonce_arr),
            "ciphertext": crate::jev::backup_secrets::base64_encode(&sealed),
        },
    }))
}

fn decrypt_secrets_value(blob: &Value, key: &[u8; 32]) -> Result<Value, String> {
    use aws_lc_rs::aead;
    if blob.get("format").and_then(Value::as_str) != Some(STORAGE_ENVELOPE) {
        // Legacy plaintext shape: read as-is; next save encrypts.
        return Ok(blob.clone());
    }
    let malformed = || {
        "secrets file malformed encrypted envelope; refusing to start - restore from backup"
            .to_string()
    };
    if blob.get("version").and_then(Value::as_i64) != Some(1) {
        return Err(malformed());
    }
    let cipher = blob.get("cipher").ok_or_else(malformed)?;
    if cipher.get("algo").and_then(Value::as_str) != Some("aes-256-gcm") {
        return Err(malformed());
    }
    let nonce_b64 = cipher
        .get("nonce")
        .and_then(Value::as_str)
        .ok_or_else(malformed)?;
    let ct_b64 = cipher
        .get("ciphertext")
        .and_then(Value::as_str)
        .ok_or_else(malformed)?;
    let nonce_bytes =
        crate::jev::backup_secrets::base64_decode(nonce_b64).ok_or_else(malformed)?;
    if nonce_bytes.len() != 12 {
        return Err(malformed());
    }
    let mut nonce_arr = [0u8; 12];
    nonce_arr.copy_from_slice(&nonce_bytes);
    let mut sealed =
        crate::jev::backup_secrets::base64_decode(ct_b64).ok_or_else(malformed)?;
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, key)
        .map_err(|_| "secrets cipher init failed; refusing to start".to_string())?;
    let nonce = aead::Nonce::assume_unique_for_key(nonce_arr);
    let key = aead::LessSafeKey::new(unbound);
    let plaintext = key
        .open_in_place(nonce, aead::Aad::from(STORAGE_AAD), &mut sealed)
        .map_err(|_| {
            "secrets decrypt failed (wrong storage key or tampered file); refusing to start - restore from backup"
                .to_string()
        })?;
    serde_json::from_slice(plaintext).map_err(|e| format!("decrypted secrets unparseable: {e}"))
}

/// Load `secrets.json` from `dir` as plaintext: decrypts the
/// AES-256-GCM envelope (storage key required) or returns a legacy
/// plaintext file as-is. `load_secrets` is this function; it is
/// public so tests/tools can build/inspect legacy files without
/// duplicating the envelope format.
pub fn load_secrets_file(dir: &Path) -> Result<Value, String> {
    let path = secrets_path(dir);
    if !path.exists() {
        return Ok(json!({}));
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    let value: Value = serde_json::from_str(&text).map_err(|e| {
        format!(
            "secrets file {} is unparseable ({e}); refusing to start (a reset would wipe provider keys) - restore from backup",
            path.display()
        )
    })?;
    if value.get("format").and_then(Value::as_str) == Some(STORAGE_ENVELOPE) {
        let key = load_storage_key(dir)?;
        decrypt_secrets_value(&value, &key)
    } else {
        Ok(value)
    }
}

fn load_secrets(dir: &Path) -> Result<Value, String> {
    load_secrets_file(dir)
}

fn save_secrets(dir: &Path, secrets: &Value) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create data dir: {e}"))?;
    let key = load_storage_key(dir)?;
    let envelope = encrypt_secrets_value(secrets, &key)?;
    let text = serde_json::to_string_pretty(&envelope).map_err(|e| e.to_string())?;
    let tmp = dir.join("secrets.json.tmp");
    std::fs::write(&tmp, &text).map_err(|e| format!("write secrets tmp: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)) {
            warn_best_effort("chmod secrets tmp", &tmp, &e);
        }
    }
    std::fs::rename(&tmp, secrets_path(dir)).map_err(|e| format!("rename secrets: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(e) = std::fs::set_permissions(secrets_path(dir), std::fs::Permissions::from_mode(0o600)) {
            warn_best_effort("chmod secrets", &secrets_path(dir), &e);
        }
    }
    Ok(())
}

impl AuthService {
    /// Open over `dir` (secrets) + `store` (keys/profiles/budgets).
    /// On first run (no admin password) `needs_setup()` is true and
    /// the GUI/API offer username + password setup directly.
    pub fn open(dir: PathBuf, store: Arc<Store>) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&dir).map_err(|e| format!("create data dir: {e}"))?;
        let keys = Arc::new(KeyStore::open(Arc::clone(&store))?);
        let mut secrets = load_secrets(&dir)?;
        if !secrets.is_object() {
            secrets = json!({});
        }
        let svc = Arc::new(AuthService {
            store,
            keys,
            data_dir: dir.clone(),
            secrets: Mutex::new(secrets),
            sessions: Mutex::new(HashMap::new()),
            login_failures: Mutex::new(HashMap::new()),
            bearer_failures: Mutex::new(HashMap::new()),
            inner_csrf: random_hex(32),
        });
        Ok(svc)
    }

    fn with_secrets<R>(&self, f: impl FnOnce(&mut Map<String, Value>) -> R) -> R {
        let mut guard = self.secrets.lock().unwrap_or_else(|p| p.into_inner());
        let obj = guard.as_object_mut().expect("secrets is an object");
        f(obj)
    }

    fn persist(&self) -> Result<(), String> {
        let snapshot = self.secrets.lock().unwrap_or_else(|p| p.into_inner()).clone();
        save_secrets(&self.data_dir, &snapshot)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn keys(&self) -> &Arc<KeyStore> {
        &self.keys
    }

    pub fn needs_setup(&self) -> bool {
        !self.with_secrets(|s| {
            s.get("adminPasswordHash")
                .and_then(Value::as_str)
                .map(|v| !v.is_empty())
                .unwrap_or(false)
        })
    }

    /// Stored admin username, if this install was set up with one.
    /// Legacy installs (pre-username) return `None`.
    pub fn admin_username(&self) -> Option<String> {
        self.with_secrets(|s| {
            s.get("adminUsername")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        })
    }

    pub fn has_master_key(&self) -> bool {
        self.with_secrets(|s| {
            s.get("masterKeyHash")
                .and_then(Value::as_str)
                .map(|v| !v.is_empty())
                .unwrap_or(false)
        })
    }

    /// First-run bootstrap: username + password (>=10 chars) sets the
    /// admin password and generates the master key (returned once).
    /// No token is involved; bootstrap closes once an admin exists.
    pub fn bootstrap(&self, username: &str, password: &str) -> Result<String, String> {
        let username = validate_username(username)?;
        if password.chars().count() < 10 {
            return Err("password must be at least 10 characters".to_string());
        }
        if !self.needs_setup() {
            return Err("already bootstrapped".to_string());
        }
        let phc = hash_password(password)?;
        let master = generate_master_key();
        self.with_secrets(|s| {
            s.insert("adminUsername".to_string(), json!(username));
            s.insert("adminPasswordHash".to_string(), json!(phc));
            s.insert("masterKeyHash".to_string(), json!(hash_token(&master)));
        });
        self.persist()?;
        Ok(master)
    }

    pub fn set_master_hash(&self, hash_hex: &str) -> Result<(), String> {
        self.with_secrets(|s| {
            s.insert("masterKeyHash".to_string(), json!(hash_hex));
        });
        self.persist()
    }

    /// Rotate the master key; returns the new plaintext (once).
    pub fn rotate_master_key(&self) -> Result<String, String> {
        let master = generate_master_key();
        self.set_master_hash(&hash_token(&master))?;
        Ok(master)
    }

    pub fn verify_master_token(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let stored = self.with_secrets(|s| {
            s.get("masterKeyHash").and_then(Value::as_str).map(str::to_string)
        });
        stored.map_or(false, |h| token_matches_hash(token, &h))
    }

    pub async fn verify_admin_password(&self, password: &str) -> bool {
        let phc = self.with_secrets(|s| {
            s.get("adminPasswordHash").and_then(Value::as_str).map(str::to_string)
        });
        match phc {
            Some(phc) => verify_password_blocking(password.to_string(), phc).await,
            None => false,
        }
    }

    /// Username + password sign-in. Wrong username and wrong password
    /// are indistinguishable (same `false`, and the wrong-username
    /// path still runs an Argon2id verify against a dummy PHC so the
    /// timing matches). Username comparison is case-insensitive and
    /// ignores surrounding whitespace. Legacy installs with no stored
    /// username (pre-username) accept any username with the correct
    /// password, so nobody is locked out before they run
    /// `duskrouter reset-login`.
    pub async fn verify_login(&self, username: &str, password: &str) -> bool {
        self.verify_admin_login(username, password).await
    }

    /// Built-in admin password check (legacy installs with no stored
    /// username accept any username with the admin password).
    async fn verify_admin_login(&self, username: &str, password: &str) -> bool {
        let (stored_user, phc) = self.with_secrets(|s| {
            (
                s.get("adminUsername")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string),
                s.get("adminPasswordHash").and_then(Value::as_str).map(str::to_string),
            )
        });
        let Some(phc) = phc else {
            return false;
        };
        let user_ok = match stored_user.as_deref() {
            None => true,
            Some(stored) => stored.eq_ignore_ascii_case(username.trim()),
        };
        if !user_ok {
            // Burn the same verify work a wrong password costs.
            let _ = verify_password_blocking(password.to_string(), DUMMY_PHC.to_string()).await;
            return false;
        }
        verify_password_blocking(password.to_string(), phc).await
    }

    /// GUI login check for both the built-in admin and `auth_users`
    /// accounts. Returns the identity to bind to the new session, or
    /// `None` on any mismatch (wrong user and wrong password look alike;
    /// unknown users still burn an Argon2id verify).
    pub async fn verify_login_identity(&self, username: &str, password: &str) -> Option<SessionUser> {
        let admin_name = self.admin_username();
        let is_admin_name = match admin_name.as_deref() {
            Some(stored) => stored.eq_ignore_ascii_case(username.trim()),
            None => true,
        };
        if is_admin_name {
            if self.verify_admin_login(username, password).await {
                return Some(SessionUser {
                    username: admin_name.unwrap_or_else(|| username.trim().to_string()),
                    is_admin: true,
                    profile: String::new(),
                });
            }
            // Named admin account: never falls through to auth_users.
            if self.admin_username().is_some() {
                return None;
            }
        }
        let row = self.store.auth_user_get(username.trim()).ok().flatten();
        let Some(row) = row else {
            let _ = verify_password_blocking(password.to_string(), DUMMY_PHC.to_string()).await;
            return None;
        };
        if verify_password_blocking(password.to_string(), row.password_hash.clone()).await {
            Some(SessionUser {
                username: row.username,
                is_admin: false,
                profile: row.profile,
            })
        } else {
            None
        }
    }

    // ------------------------------------------------------- auth_users CRUD

    /// Extra user accounts without their password hashes.
    pub fn list_users(&self) -> Result<Vec<crate::store::AuthUserRow>, String> {
        self.store.auth_users_list().map_err(|e| e.to_string())
    }

    pub fn create_user(&self, username: &str, password: &str, profile: &str) -> Result<crate::store::AuthUserRow, String> {
        let username = validate_username(username)?;
        if password.chars().count() < 10 {
            return Err("password must be at least 10 characters".to_string());
        }
        if !username.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')) {
            return Err("username may use letters, digits and . _ - only".to_string());
        }
        if let Some(admin) = self.admin_username() {
            if admin.eq_ignore_ascii_case(&username) {
                return Err(format!("`{username}` is the admin account"));
            }
        }
        let profile_in = if profile.trim().is_empty() { "Chat" } else { profile.trim() };
        let canonical_profile = match self.keys.get_profile(profile_in) {
            Some(p) => p.name,
            None => return Err(format!("unknown profile `{profile_in}`")),
        };
        if self.store.auth_user_get(&username).map_err(|e| e.to_string())?.is_some() {
            return Err(format!("user `{username}` already exists"));
        }
        let phc = hash_password(password)?;
        let row = crate::store::AuthUserRow {
            username,
            password_hash: phc,
            profile: canonical_profile,
            created_ms: crate::keys::now_ms(),
        };
        self.store.auth_user_insert(&row).map_err(|e| e.to_string())?;
        Ok(row)
    }

    /// Remove an extra user account and drop its live sessions. Keys
    /// whose owner names this user keep their owner label (history).
    pub fn delete_user(&self, username: &str) -> Result<(), String> {
        let row = self
            .store
            .auth_user_get(username)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("unknown user `{}`", username.trim()))?;
        self.store.auth_user_delete(&row.username).map_err(|e| e.to_string())?;
        self.drop_user_sessions(&row.username);
        Ok(())
    }

    pub fn set_user_password(&self, username: &str, password: &str) -> Result<(), String> {
        if password.chars().count() < 10 {
            return Err("password must be at least 10 characters".to_string());
        }
        let row = self
            .store
            .auth_user_get(username)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("unknown user `{}`", username.trim()))?;
        let phc = hash_password(password)?;
        self.store.auth_user_set_password(&row.username, &phc).map_err(|e| e.to_string())?;
        self.drop_user_sessions(&row.username);
        Ok(())
    }

    pub fn set_user_profile(&self, username: &str, profile: &str) -> Result<(), String> {
        let row = self
            .store
            .auth_user_get(username)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("unknown user `{}`", username.trim()))?;
        let profile_in = profile.trim();
        if profile_in.is_empty() {
            return Err("profile required".to_string());
        }
        let prof = self.keys.get_profile(profile_in)
            .ok_or_else(|| format!("unknown profile `{profile_in}`"))?;
        if crate::keys::is_helper_only_profile(&prof) {
            return Err(format!("profile `{profile_in}` is not assignable"));
        }
        self.store.auth_user_set_profile(&row.username, &prof.name).map_err(|e| e.to_string())?;
        self.drop_user_sessions(&row.username);
        Ok(())
    }

    fn drop_user_sessions(&self, username: &str) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        sessions.retain(|_, s| s.is_admin || !s.username.eq_ignore_ascii_case(username));
    }

    /// `reset-login` recovery: drop the admin username + password so
    /// the next boot re-arms first-run setup (no token minted).
    /// Provider keys and the master key hash are kept. All live
    /// sessions die. Idempotent on an install that never completed setup.
    pub fn reset_admin_login(&self) -> Result<(), String> {
        self.with_secrets(|s| {
            s.remove("adminUsername");
            s.remove("adminPasswordHash");
        });
        self.persist()?;
        self.sessions.lock().unwrap_or_else(|p| p.into_inner()).clear();
        tracing::warn!("admin login reset; first-run setup re-armed");
        Ok(())
    }

    pub async fn change_admin_login(
        &self,
        old: &str,
        new_username: Option<&str>,
        new_password: &str,
    ) -> Result<(), String> {
        if new_password.chars().count() < 10 {
            return Err("password must be at least 10 characters".to_string());
        }
        if !self.verify_admin_password(old).await {
            return Err("current password is incorrect".to_string());
        }
        let new_username = match new_username {
            Some(u) if !u.trim().is_empty() => Some(validate_username(u)?),
            _ => None,
        };
        let phc = hash_password_blocking(new_password.to_string()).await?;
        self.with_secrets(|s| {
            if let Some(u) = &new_username {
                s.insert("adminUsername".to_string(), json!(u));
            }
            s.insert("adminPasswordHash".to_string(), json!(phc));
        });
        self.persist()?;
        // Other sessions are invalidated; the caller re-logins.
        self.sessions.lock().unwrap_or_else(|p| p.into_inner()).clear();
        Ok(())
    }

    // ------------------------------------------------------------ login guard

    /// Seconds until this client's login may be attempted (0 = not
    /// limited). Callers check this BEFORE verifying the password
    /// (B54): a client at 5 failures/60s gets 429 even with the right
    /// password, and a success while still under the limit clears
    /// the window (`clear_login_failures`).
    ///
    /// B54 global cap (B51 follow-up): it now decides without locking
    /// out the owner. While the global window is hot (30 failures/60s
    /// across all clients), any client that already has a failure in
    /// the window is throttled after 1 failed attempt instead of 5;
    /// a client with no failure in the window (incl. the owner's
    /// fresh client, correct password) still gets 200. Whoever pushes
    /// the global window over 30 raises retry pressure for everyone
    /// already failing, never a lockout for a first try.
    pub fn login_retry_after_s(&self, client: &str) -> u64 {
        let mut attempts = self.login_failures.lock().unwrap_or_else(|p| p.into_inner());
        // Prune stale entries; only this client's own window decides. The
        // global 30/60s cap is recorded (fed by record_login_failure) but
        // never throttles a fresh client: a stranger's failures behind the
        // tunnel cannot lock out the owner's correct login.
        let now = Instant::now();
        let _ = now;
        for q in attempts.values_mut() {
            while q.front().is_some_and(|t| t.elapsed() >= LOGIN_WINDOW) {
                q.pop_front();
            }
        }
        // B54: global cap decides — while hot, a client with any
        // failure already in its window is capped at 1 attempt.
        let global_hot = attempts.values().map(|v| v.len()).sum::<usize>() >= LOGIN_GLOBAL_MAX_FAILURES;
        let Some(q) = attempts.get_mut(client) else {
            return 0;
        };
        if global_hot && !q.is_empty() {
            return q
                .front()
                .map(|t| LOGIN_WINDOW.saturating_sub(t.elapsed()).as_secs().max(1))
                .unwrap_or(1);
        }
        if q.len() >= LOGIN_MAX_FAILURES {
            q.front()
                .map(|t| LOGIN_WINDOW.saturating_sub(t.elapsed()).as_secs().max(1))
                .unwrap_or(1)
        } else {
            0
        }
    }

    pub fn record_login_failure(&self, client: &str) {
        let mut attempts = self.login_failures.lock().unwrap_or_else(|p| p.into_inner());
        let q = attempts.entry(client.to_string()).or_default();
        while q.front().is_some_and(|t| t.elapsed() >= LOGIN_WINDOW) {
            q.pop_front();
        }
        q.push_back(Instant::now());
    }

    pub fn clear_login_failures(&self, client: &str) {
        self.login_failures.lock().unwrap_or_else(|p| p.into_inner()).remove(client);
    }

    // ------------------------------------------------- bearer-failure guard (I1)

    /// Seconds until this client's bearer window frees a slot (0 = not
    /// limited). Mirrors the login guard (B54): per-client cap, plus
    /// while the global 30/60s window is hot a client with any recorded
    /// failure is capped at 1 attempt. A fresh client (no recorded
    /// failures) is never throttled by the global cap alone, so a valid
    /// key still verifies.
    pub fn bearer_retry_after_s(&self, client: &str) -> u64 {
        self.bearer_retry_after_s_capped(client, BEARER_MAX_FAILURES)
    }

    /// Like [`Self::bearer_retry_after_s`] but with an explicit
    /// per-client cap. Used by the `/api` and `/mcp` surfaces, which
    /// throttle at the login cap (5/60s, `BEARER_SURFACE_MAX_FAILURES`).
    pub fn bearer_retry_after_s_capped(&self, client: &str, cap: usize) -> u64 {
        let mut attempts = self.bearer_failures.lock().unwrap_or_else(|p| p.into_inner());
        for q in attempts.values_mut() {
            while q.front().is_some_and(|t| t.elapsed() >= LOGIN_WINDOW) {
                q.pop_front();
            }
        }
        // Global backstop (30/60s across all clients): while hot, a
        // client with any failure in its window gets 1 attempt
        // (same rule as `login_retry_after_s`). Fresh clients return 0.
        let global_hot = attempts.values().map(|v| v.len()).sum::<usize>() >= BEARER_GLOBAL_MAX_FAILURES;
        let Some(q) = attempts.get_mut(client) else {
            return 0;
        };
        let retry = |q: &VecDeque<Instant>| {
            q.front().map(|t| LOGIN_WINDOW.saturating_sub(t.elapsed()).as_secs().max(1)).unwrap_or(1)
        };
        if global_hot && !q.is_empty() {
            return retry(q);
        }
        if cap > 0 && q.len() >= cap {
            return retry(q);
        }
        0
    }

    pub fn record_bearer_failure(&self, client: &str) {
        let mut attempts = self.bearer_failures.lock().unwrap_or_else(|p| p.into_inner());
        let q = attempts.entry(client.to_string()).or_default();
        while q.front().is_some_and(|t| t.elapsed() >= LOGIN_WINDOW) {
            q.pop_front();
        }
        q.push_back(Instant::now());
    }

    pub fn clear_bearer_failures(&self, client: &str) {
        self.bearer_failures.lock().unwrap_or_else(|p| p.into_inner()).remove(client);
    }

    // --------------------------------------------------------------- sessions

    /// New admin session (bootstrap, password change, admin login).
    pub fn create_session(&self) -> (String, String) {
        let user = SessionUser {
            username: self.admin_username().unwrap_or_default(),
            is_admin: true,
            profile: String::new(),
        };
        self.create_session_for(&user)
    }

    /// New session bound to a verified identity (admin or `auth_users`).
    pub fn create_session_for(&self, user: &SessionUser) -> (String, String) {
        let id = random_hex(32);
        let csrf = random_hex(32);
        let now = crate::keys::now_ms();
        self.sessions.lock().unwrap_or_else(|p| p.into_inner()).insert(
            id.clone(),
            Session {
                csrf: csrf.clone(),
                created_ms: now,
                last_seen_ms: now,
                username: user.username.clone(),
                is_admin: user.is_admin,
                profile: user.profile.clone(),
            },
        );
        (id, csrf)
    }

    /// Session identity (username + admin flag + profile), validating
    /// expiry like `session()`.
    pub fn session_user(&self, id: &str) -> Option<SessionUser> {
        self.session(id).map(|s| SessionUser {
            username: s.username,
            is_admin: s.is_admin,
            profile: s.profile,
        })
    }

    /// Validate a session id; refreshes idle expiry on use. Expired
    /// or unknown ids are evicted and answer `None`.
    pub fn session(&self, id: &str) -> Option<Session> {
        let now = crate::keys::now_ms();
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let s = sessions.get_mut(id)?;
        if now - s.last_seen_ms > SESSION_IDLE_MS || now - s.created_ms > SESSION_ABSOLUTE_MS {
            sessions.remove(id);
            return None;
        }
        s.last_seen_ms = now;
        Some(s.clone())
    }

    pub fn destroy_session(&self, id: &str) {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner()).remove(id);
    }

    pub fn session_csrf(&self, id: &str) -> Option<String> {
        self.session(id).map(|s| s.csrf)
    }

    // ----------------------------------------------------------- provider keys

    /// Never-store predicate (shared by setter, purge, and restore):
    /// any `*__usage_refresh` id (case-insensitive) is a sidecar-owned
    /// refresh grant the router must never persist or spend, and the
    /// removed `claude-headless` connection (exact or `__`-suffixed)
    /// must never survive into `secrets.json`. One definition so the
    /// three paths cannot drift apart (FIX-auth #1/#3).
    fn is_never_store_key(provider_id: &str) -> bool {
        let lower = provider_id.to_ascii_lowercase();
        lower == "claude-headless"
            || lower.starts_with("claude-headless__")
            || lower.ends_with("__usage_refresh")
    }

    pub fn provider_key(&self, provider_id: &str) -> Option<String> {
        self.with_secrets(|s| {
            s.get("providerKeys")
                .and_then(|p| p.get(provider_id))
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|v| !v.is_empty())
        })
    }

    /// When the saved key for `provider_id` was last written (epoch ms),
    /// from the secrets file metadata. Readiness evidence recorded
    /// before that instant belongs to a replaced key and must not count.
    /// `None` when no key is saved or the file cannot be stat'ed.
    pub fn provider_key_saved_ms(&self, provider_id: &str) -> Option<i64> {
        if self.provider_key(provider_id).is_none() {
            return None;
        }
        let p = self.data_dir.join("secrets.json");
        let meta = std::fs::metadata(&p).ok()?;
        let modified = meta.modified().ok()?;
        let dur = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(i64::try_from(dur.as_millis()).unwrap_or(i64::MAX))
    }

    pub fn set_provider_key(&self, provider_id: &str, key: Option<&str>) -> Result<(), String> {
        // FIX-auth #3: never persist a refresh token. Clearing
        // (`None`/empty) is still allowed (delete path relies on it).
        if matches!(key, Some(k) if !k.is_empty())
            && provider_id.to_ascii_lowercase().ends_with("__usage_refresh")
        {
            return Err(format!(
                "refusing to store usage refresh token for '{provider_id}': *__usage_refresh keys are never stored (the sidecar CLI owns refresh)"
            ));
        }
        // Commit to memory only after the save succeeds so a failed persist
        // never leaves an unsaved key active in memory (lock held across save).
        let mut guard = self.secrets.lock().unwrap_or_else(|p| p.into_inner());
        let mut next = (*guard).clone();
        {
            let s = next.as_object_mut().expect("secrets is an object");
            let entry = s
                .entry("providerKeys".to_string())
                .or_insert_with(|| json!({}));
            let obj = entry.as_object_mut().expect("providerKeys object");
            match key {
                Some(k) if !k.is_empty() => {
                    obj.insert(provider_id.to_string(), json!(k));
                }
                _ => {
                    obj.remove(provider_id);
                }
            }
        }
        save_secrets(&self.data_dir, &next)?;
        *guard = next;
        Ok(())
    }

    /// Deploy blocker 1: purge legacy headless secrets and any stored
    /// Claude `*__usage_refresh` tokens. The removed `claude-headless`
    /// connection's refresh grant must never survive into backups, and
    /// the router never spends a sidecar refresh token (the CLI owns
    /// refresh and pushes fresh access tokens). Returns the purged
    /// count. Runs at startup before serving (see `lib.rs`).
    pub fn purge_legacy_claude_secrets(&self) -> usize {
        let removed = self.with_secrets(|s| {
            let Some(obj) = s
                .get_mut("providerKeys")
                .and_then(Value::as_object_mut)
            else {
                return 0;
            };
            let ids: Vec<String> = obj
                .keys()
                // Any connection's `*__usage_refresh` is a never-spend
                // sidecar token (api.rs re-exports it never-store):
                // custom-named connections count too, not only
                // claude-bridge/max/token prefixes. Case-insensitive
                // via the shared never-store predicate (FIX-auth #1).
                .filter(|id| Self::is_never_store_key(id.as_str()))
                .cloned()
                .collect();
            let mut n = 0;
            for id in ids {
                if obj.remove(&id).is_some() {
                    n += 1;
                }
            }
            n
        });
        if removed > 0 {
            if let Err(e) = self.persist() {
                let p = self.data_dir.join("secrets.json");
                tracing::warn!(path = %p.display(), removed, "persist after legacy secret purge failed: {e}");
            }
        }
        removed
    }

    pub fn provider_keys(&self) -> Map<String, Value> {
        self.with_secrets(|s| {
            s.get("providerKeys")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        })
    }

    /// Redacted secrets view: configured flags + last-4 hints only.
    pub fn secrets_public_json(&self) -> Value {
        let pks = self.provider_keys();
        let mut hinted = Map::new();
        for (id, v) in &pks {
            if let Some(k) = v.as_str() {
                hinted.insert(id.clone(), json!({"configured": true, "keyHint": key_hint(k)}));
            }
        }
        json!({
            "adminUsername": self.admin_username(),
            "adminPasswordConfigured": !self.needs_setup(),
            "masterKeyConfigured": self.has_master_key(),
            "providers": hinted,
        })
    }

    /// Backup payload. Secrets are included only on explicit request
    /// (handler re-authenticates); auth identity is caller-stripped
    /// on restore, never trusted here.
    pub fn export_secrets(&self) -> Value {
        self.secrets.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Restore secrets: provider keys merge; admin password and master
    /// key hash from the bundle are always dropped.
    /// Returns the names of dropped identity fields.
    pub fn import_secrets(&self, imported: &Value) -> Vec<&'static str> {
        let mut dropped = Vec::new();
        let Some(obj) = imported.as_object() else {
            return dropped;
        };
        for field in ["adminUsername", "adminPasswordHash", "masterKeyHash"] {
            if obj.contains_key(field) {
                dropped.push(match field {
                    "adminUsername" => "adminUsername",
                    "adminPasswordHash" => "adminPasswordHash",
                    "masterKeyHash" => "masterKeyHash",
                    _ => "adminPasswordHash",
                });
            }
        }
        if let Some(pks) = obj.get("providerKeys").and_then(Value::as_object) {
            for (id, v) in pks {
                // FIX-auth #1: skip never-store keys *before* any
                // persist, so a restore never transiently writes a
                // refresh/headless token to disk (previously the
                // setter persisted it and api.rs purged afterwards —
                // a purge-persist failure left it on disk). Errors
                // are surfaced, not swallowed.
                if Self::is_never_store_key(id) {
                    continue;
                }
                if let Some(k) = v.as_str().filter(|s| !s.is_empty()) {
                    if let Err(e) = self.set_provider_key(id, Some(k)) {
                        tracing::warn!(provider = %id, "restore: provider key import failed: {e}");
                        if !dropped.contains(&"providerKeys") {
                            dropped.push("providerKeys");
                        }
                    }
                }
            }
        }
        dropped
    }
}

/// Last-4 hint for a configured secret (`"sk-…cdef"` style values are
/// never produced; only the final four characters are exposed).
pub fn key_hint(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 4 {
        "••••".to_string()
    } else {
        format!("…{}", chars[chars.len() - 4..].iter().collect::<String>())
    }
}

/// `Set-Cookie` value: `HttpOnly; SameSite=Lax`, `Secure` only on HTTPS.
pub fn session_cookie_header(value: &str, secure: bool) -> String {
    let mut s = format!("{SESSION_COOKIE}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age=43200");
    if secure {
        s.push_str("; Secure");
    }
    s
}

pub fn csrf_cookie_header(value: &str, secure: bool) -> String {
    let mut s = format!("{CSRF_COOKIE}={value}; SameSite=Lax; Path=/; Max-Age=43200");
    if secure {
        s.push_str("; Secure");
    }
    s
}

pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get("cookie")?.to_str().ok()?;
    raw.split(';').find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k.trim() == name).then(|| v.trim().to_string())
    })
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn request_is_https(req: &Request<Body>) -> bool {
    // I3: X-Forwarded-Proto is spoofable on a directly-exposed port.
    // Only the URI scheme (set by a TLS terminator in front of us, e.g.
    // cloudflared) counts here; the env/publicHost flag decides Secure.
    req.uri().scheme_str() == Some("https")
}

pub fn request_secure(req: &Request<Body>) -> bool {
    request_is_https(req)
}

/// Parse `DUSKROUTER_SECURE_COOKIES`. Explicit `true/1` forces Secure,
/// `false/0` disables it; unset follows `public_host_set` (Secure when
/// `duskrouter.publicHost` is configured, so tunnel HTTPS works while
/// plain LAN HTTP keeps working by default).
pub fn secure_cookies_from_env(env_value: Option<&str>, public_host_set: bool) -> bool {
    match env_value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("true") | Some("1") | Some("yes") | Some("on") => true,
        Some("false") | Some("0") | Some("no") | Some("off") | Some("") => false,
        _ => public_host_set,
    }
}

/// Effective Secure-cookie decision for this process (env flag with
/// publicHost default). `public_host_set` is supplied by callers that
/// know the config; `None` means "not set".
pub fn secure_cookies_enabled(public_host_set: bool) -> bool {
    secure_cookies_from_env(std::env::var(SECURE_COOKIES_ENV).ok().as_deref(), public_host_set)
}

/// Request-scoped Secure decision (FIX1): env force wins (`true/1` on,
/// `false/0` off); otherwise Secure iff the URI scheme is https OR the
/// request Host (port stripped, case-insensitive) equals the configured
/// `duskrouter.publicHost` host. `X-Forwarded-Proto` is never trusted.
pub fn request_scoped_secure(
    env_value: Option<&str>,
    uri: &str,
    host_header: Option<&str>,
    public_host: Option<&str>,
) -> bool {
    match env_value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("true") | Some("1") | Some("yes") | Some("on") => return true,
        Some("false") | Some("0") | Some("no") | Some("off") | Some("") => return false,
        _ => {}
    }
    let is_https = uri
        .split_once("://")
        .map(|(s, _)| s.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    if is_https {
        return true;
    }
    let Some(ph) = public_host.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(host) = host_header.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    crate::proxy::host_of(&host.to_ascii_lowercase())
        == crate::proxy::host_of(&public_host_bare(ph).to_ascii_lowercase())
        && !crate::proxy::host_of(&host.to_ascii_lowercase()).is_empty()
}

/// Request-scoped Secure for a live request with the configured
/// publicHost (`duskrouter.publicHost` value, if any).
pub fn request_secure_scoped(req: &Request<Body>, public_host: Option<&str>) -> bool {
    let host = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let uri = req.uri().to_string();
    let env = std::env::var(SECURE_COOKIES_ENV).ok();
    // Direct-hit signal: publicHost configured, plain http, Host ==
    // publicHost, but peer is non-loopback — the request reached the
    // origin directly (not via the TLS-terminating tunnel), so Secure
    // cookies would ride plain HTTP and publicHost likely != the
    // tunnel hostname in that path. Warn once per process (path++
    // count only, no header values) that the deployment is miswired.
    let is_https = uri.split_once("://").map(|(s, _)| s.eq_ignore_ascii_case("https")).unwrap_or(false);
    let ph_set = public_host.map(str::trim).filter(|s| !s.is_empty());
    let host_is_public = match (host.as_deref(), ph_set) {
        (Some(h), Some(ph)) => {
            let hh = crate::proxy::host_of(&h.trim().to_ascii_lowercase());
            !hh.is_empty() && hh == crate::proxy::host_of(&public_host_bare(ph).to_ascii_lowercase())
        }
        _ => false,
    };
    let env_forces = matches!(env.as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref(), Some("true" | "1" | "yes" | "on") | Some("false" | "0" | "no" | "off" | ""));
    let peer_loopback = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip().is_loopback())
        .unwrap_or(false);
    if !is_https && host_is_public && !env_forces && !peer_loopback {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!("publicHost direct hit over http from non-loopback peer: request bypassed the TLS tunnel (publicHost likely != tunnel hostname); session cookies would be non-Secure over the public internet");
        });
    }
    request_scoped_secure(env.as_deref(), &uri, host.as_deref(), public_host)
}

fn public_host_bare(value: &str) -> String {
    let v = value.trim();
    let rest = v
        .strip_prefix("https://")
        .or_else(|| v.strip_prefix("http://"))
        .unwrap_or(v);
    rest.split('/').next().unwrap_or(rest).to_string()
}

pub fn hsts_header_value() -> &'static str {
    "max-age=31536000; includeSubDomains"
}

/// Attach HSTS when serving Secure (HTTPS or Secure cookies enabled).
pub fn attach_hsts(resp: &mut Response, secure: bool) {
    if secure {
        resp.headers_mut()
            .insert("strict-transport-security", HeaderValue::from_static(hsts_header_value()));
    }
}

fn api_error(status: StatusCode, code: &str, message: &str) -> Response {
    let mut resp = (
        status,
        axum::Json(json!({"error": {"message": message, "type": "invalid_request_error", "code": code}})),
    )
        .into_response();
    resp.headers_mut()
        .insert("x-should-retry", HeaderValue::from_static("false"));
    resp
}

/// Per-client bucket id for rate limits (C3/FIX-B2, B54). XFF is
/// trusted only when the peer is loopback AND the request is plausibly
/// from the Cloudflare edge (`cf-ray` present) or the Host equals the
/// configured `duskrouter.publicHost`. Public and private peers never
/// trust XFF: XFF is client-supplied and nothing in front of the
/// server sets it, so trusting it from the Docker bridge gateway
/// (a private 172.x peer) would let anyone who can reach the LAN port
/// mint unlimited fresh buckets and brute-force with no lockout.
/// Behind Docker Desktop without a real proxy all clients therefore
/// share one bucket under the global cap -- an availability limit,
/// not a security hole. A bare loopback peer (directly exposed port:
/// any local process can forge XFF) also falls back to the peer IP,
/// so per-client buckets cannot be minted at will. Without a recorded
/// peer XFF is never trusted and all such requests share the
/// `"unknown"` bucket behind the global cap. Single implementation:
/// the API login, GUI login and bearer-failure throttle all bucket by
/// this helper so a wrong-password probe cannot poison a different
/// budget through a missing edge header on one surface.
pub fn client_id_for_peer(
    peer: Option<&std::net::SocketAddr>,
    headers: &HeaderMap,
    _public_host: Option<&str>,
) -> String {
    let loopback_peer = peer.is_some_and(|p| p.ip().is_loopback());
    // Edge bucketing only for a loopback peer (tunnel origin) carrying
    // Cloudflare's own headers. `CF-Connecting-IP` serves first: the
    // edge overwrites it and it cannot be spoofed through the tunnel,
    // unlike XFF — a client-supplied first XFF hop would otherwise
    // poison/mint buckets. cf-ray alone is NOT edge proof (any client
    // can send it) and the Host==publicHost path is dropped for the
    // same reason; neither unlocks XFF trust. CF-Connecting-IP is
    // accepted only as a syntactically valid IP literal so bucket ids
    // stay comparable with peer IPs.
    if loopback_peer {
        if let Some(ip) = headers
            .get("cf-connecting-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| s.parse::<std::net::IpAddr>().is_ok())
        {
            return ip.to_string();
        }
        // No CF-Connecting-IP: fall back to the LAST XFF hop, never
        // the first (client-prependable). Still loopback-gated.
        if let Some(last) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit(',').next())
            .map(str::trim)
            .filter(|s| s.parse::<std::net::IpAddr>().is_ok())
        {
            return last.to_string();
        }
    }
    match peer {
        Some(p) => p.ip().to_string(),
        None => "unknown".to_string(),
    }
}

/// Routes that never require an authenticated identity.
fn is_public_api(path: &str) -> bool {
    matches!(
        path,
        "/api/auth/login" | "/api/auth/bootstrap" | "/api/setup/status"
    )
}

/// `/api/*` identity middleware (outermost auth layer, wired in
/// `lib.rs`). Resolves Bearer master/virtual keys and GUI sessions,
/// enforces the shared route→permission table (default deny), checks
/// session CSRF for browser writes, then injects the inner-CSRF
/// token so the legacy proxy gate passes.
///
/// Fail-closed: with no auth service configured there is no way to
/// verify a caller, so `/api` and `/mcp` answer 401 instead of being
/// served unauthenticated. Only the pre-auth routes the wizard needs
/// (`is_public_api`) and non-`/api` paths (`/healthz`, `/readyz`, GUI)
/// still pass through; the public handlers answer for themselves
/// (`setup_status` → `needsSetup`, `login`/`bootstrap` → 409
/// `auth_not_configured`).
pub async fn api_auth_middleware(
    state: axum::extract::State<crate::AppState>,
    mut req: Request<Body>,
    next: middleware::Next,
) -> Response {
    let path = req.uri().path().to_string();
    let is_api = path == "/api" || path.starts_with("/api/");
    let is_mcp = path == "/mcp" || path.starts_with("/mcp/");
    if !is_api && !is_mcp {
        return next.run(req).await;
    }
    let Some(svc) = state.0.auth_service() else {
        if is_mcp || !is_public_api(&path) {
            tracing::warn!(path = %path, "no auth service configured: /api and /mcp fail closed (401)");
            return api_error(
                StatusCode::UNAUTHORIZED,
                "invalid_api_key",
                "missing or invalid API key",
            );
        }
        return next.run(req).await;
    };
    if !is_api {
        // `/mcp` has its own bearer layer (`mcp_bearer_middleware`);
        // only the no-service case above concerns this middleware.
        return next.run(req).await;
    }
    let method = req.method().as_str().to_string();
    let is_write = !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS");

    if is_public_api(&path) {
        inject_inner_csrf(&mut req, &svc);
        return next.run(req).await;
    }

    // I1: bearer-failure throttle. Same converged C3 bucket rule as
    // the login guards (`client_id_for_peer`): bare loopback XFF is
    // untrusted, edge/publicHost XFF is per-client, peerless is shared.
    let bearer_client = {
        let peer = req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|c| c.0);
        let public_host = state
            .0
            .config_value()
            .pointer("/duskrouter/publicHost")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        client_id_for_peer(peer.as_ref(), req.headers(), public_host.as_deref())
    };
    // No head check: /api uses record-then-check on the failure path
    // (5th failure itself trips 429), matching the login-guard
    // convention. /mcp keeps its head check before verifying.

    // Identity: Bearer first (API/MCP clients), then GUI session.
    let presented_token = bearer_token(req.headers());
    let identity: Option<AuthIdentity> = match presented_token.as_deref() {
        Some(token) if svc.verify_master_token(token) => Some(AuthIdentity::Master),
        Some(token) => match svc.keys().find_by_token(token) {
            // I1: expired virtual keys 401 exactly like unknown keys.
            Some(rec) if !rec.is_expired() => {
                svc.keys().touch_key(&rec.id);
                let profile = svc.keys().profile_of(&rec);
                Some(AuthIdentity::Virtual {
                    key_id: rec.id,
                    profile: profile.name,
                    permissions: profile.permissions,
                    allowed_models: rec.allowed_models.clone().unwrap_or_default(),
                })
            }
            _ => None,
        },
        None => cookie_value(req.headers(), SESSION_COOKIE)
            .and_then(|id| svc.session_user(&id))
            .map(|u| {
                if u.is_admin {
                    AuthIdentity::GuiAdmin
                } else {
                    let permissions = svc
                        .keys()
                        .get_profile(&u.profile)
                        .map(|p| p.permissions)
                        .unwrap_or_else(|| vec![crate::keys::PERM_CHAT.to_string()]);
                    AuthIdentity::GuiUser {
                        username: u.username,
                        profile: u.profile,
                        permissions,
                    }
                }
            }),
    };

    let Some(identity) = identity else {
        // Record bearer failures only (cookie/session misses are not
        // bearer guesses); throttled clients get 429 + Retry-After.
        if presented_token.is_some() {
            // Record-then-check: recompute inside this request so a
            // fresh client's 5th failure trips its own window (429),
            // matching the login-guard record-then-429 convention.
            svc.record_bearer_failure(&bearer_client);
            let bearer_retry = svc.bearer_retry_after_s_capped(&bearer_client, BEARER_SURFACE_MAX_FAILURES);
            if bearer_retry > 0 {
                let mut resp = api_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limited",
                    "too many invalid authentication attempts; try again later",
                );
                resp.headers_mut().insert(
                    "retry-after",
                    HeaderValue::from_str(&bearer_retry.to_string()).unwrap_or_else(|_| HeaderValue::from_static("60")),
                );
                return resp;
            }
        }
        return api_error(
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "missing or invalid API key",
        );
    };
    if presented_token.is_some() {
        svc.clear_bearer_failures(&bearer_client);
    }

    // Permission: shared table; undeclared routes need master/GUI.
    let required = crate::keys::permission_for_route(&method, &path);
    let allowed = match required {
        Some(perm) => identity.has_permission(perm),
        None => identity.is_master_or_gui(),
    };
    if !allowed {
        return api_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "this key may not perform this operation",
        );
    }

    // Browser writes under a GUI session need a matching CSRF token.
    if is_write && matches!(identity, AuthIdentity::GuiAdmin | AuthIdentity::GuiUser { .. }) {
        let header_ok = req
            .headers()
            .get("x-csrf-token")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let session_id = cookie_value(req.headers(), SESSION_COOKIE);
        let expected = session_id.as_deref().and_then(|id| svc.session_csrf(id));
        let csrf_ok = match (header_ok, expected) {
            (Some(h), Some(e)) => constant_time_eq(h.as_bytes(), e.as_bytes()),
            _ => false,
        };
        if !csrf_ok {
            return api_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "missing or invalid CSRF token",
            );
        }
    }

    req.extensions_mut().insert(identity);
    inject_inner_csrf(&mut req, &svc);
    next.run(req).await
}

fn inject_inner_csrf(req: &mut Request<Body>, svc: &AuthService) {
    if let Ok(v) = HeaderValue::from_str(&svc.inner_csrf) {
        req.headers_mut().insert("x-csrf-token", v);
    }
}

/// Identity inserted by `api_auth_middleware`. Absent (legacy mode,
/// no auth service) is treated as master-equivalent by handlers.
pub fn identity_from(req: &Request<Body>) -> Option<AuthIdentity> {
    req.extensions().get::<AuthIdentity>().cloned()
}

/// `/v1/*` bearer verifier aware of both key kinds: the master admin
/// key (grant with `key_id: None`, chat + budget-exempt) and virtual
/// keys (profile-gated chat). Wired in `lib.rs` `with_auth_service`.
pub struct MasterAwareVerifier {
    pub svc: Arc<AuthService>,
}

impl std::fmt::Debug for MasterAwareVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MasterAwareVerifier(..)")
    }
}

impl crate::proxy::ApiKeyVerifier for MasterAwareVerifier {
    fn grant_for_token(&self, token: &str) -> Option<crate::pipeline::KeyGrant> {
        if self.svc.verify_master_token(token) {
            return Some(crate::pipeline::KeyGrant::unrestricted(None, true));
        }
        // I1: record denials in the shared "unknown" bucket. Per-peer
        // throttling on /v1 needs the peer at the proxy.rs call site
        // (B46 snippet in the SEC3 report); the global cap is fed here
        // but never throttles a valid key on its own (FIX1).
        if self.svc.keys().find_by_token(token).is_none() {
            self.svc.record_bearer_failure("unknown");
        }
        let rec = self.svc.keys().find_by_token(token)?;
        // I1: expired virtual keys get no grant (proxy answers 401).
        if rec.is_expired() {
            self.svc.record_bearer_failure("unknown");
            return None;
        }
        let profile = self.svc.keys().profile_of(&rec);
        self.svc.keys().touch_key(&rec.id);
        Some(crate::pipeline::KeyGrant {
            key_id: Some(rec.id),
            can_chat: crate::keys::profile_has(&profile, crate::keys::PERM_CHAT),
            allowed_models: rec.allowed_models.clone().unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn bootstrap_without_token_succeeds_and_creates_no_setup_token_file() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        let master = svc.bootstrap("admin", "correct horse battery").unwrap();
        assert!(!master.is_empty());
        assert!(!svc.needs_setup());
        assert!(!dir.path().join("setup-token").exists());
    }

    #[tokio::test]
    async fn username_login_wrong_user_and_wrong_password_same_result() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        svc.bootstrap("Matt", "correct horse battery").unwrap();
        assert_eq!(svc.admin_username().as_deref(), Some("Matt"));
        // Username comparison is case-insensitive, whitespace-trimmed.
        assert!(svc.verify_login("matt", "correct horse battery").await);
        assert!(svc.verify_login("  MATT  ", "correct horse battery").await);
        // Wrong username, wrong password, and empty username all fail alike.
        assert!(!svc.verify_login("nobody", "correct horse battery").await);
        assert!(!svc.verify_login("Matt", "wrong password here").await);
        assert!(!svc.verify_login("", "correct horse battery").await);
    }

    #[tokio::test]
    async fn reset_admin_login_rearms_setup_and_keeps_master() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        svc.bootstrap("Matt", "correct horse battery").unwrap();
        svc.reset_admin_login().unwrap();
        assert!(svc.needs_setup());
        assert!(svc.admin_username().is_none());
        // Old credentials are dead; the master key hash survives the
        // reset itself (reset only drops username+password), and
        // re-bootstrap then mints a fresh master key as first-run
        // setup always has.
        assert!(!svc.verify_login("Matt", "correct horse battery").await);
        let master_after = svc.bootstrap("Boss", "a brand new password").unwrap();
        assert!(svc.verify_master_token(&master_after));
        assert!(svc.verify_login("boss", "a brand new password").await);
    }

    #[test]
    fn password_hash_verify_roundtrip() {
        let phc = hash_password("correct horse battery staple").unwrap();
        assert!(phc.starts_with("$argon2id$"), "argon2id PHC: {phc}");
        assert!(!phc.contains("correct horse"));
        assert!(verify_password("correct horse battery staple", &phc));
        assert!(!verify_password("wrong password", &phc));
        assert!(!verify_password("correct horse battery staple", "not-a-phc"));
    }

    #[test]
    #[test]
    fn secrets_at_rest_encrypted_round_trip_ciphertext_only() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        svc.set_provider_key("prov-a", Some("sk-live-probe-SECRET-99"))
            .unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("secrets.json")).unwrap();
        assert!(
            on_disk.contains("\"duskrouter-secrets\""),
            "encrypted envelope marker: {on_disk}"
        );
        assert!(
            !on_disk.contains("sk-live-probe-SECRET-99"),
            "plaintext credential leaked onto disk"
        );
        // Round-trip through open(): same key material decrypts it back.
        let store2 = Arc::new(Store::open(dir.path()).unwrap());
        let svc2 = AuthService::open(dir.path().to_path_buf(), store2).unwrap();
        assert_eq!(
            svc2.provider_key("prov-a").as_deref(),
            Some("sk-live-probe-SECRET-99")
        );
    }

    #[test]
    fn plaintext_secrets_file_migrates_to_encrypted_on_save() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("secrets.json"),
            serde_json::to_string_pretty(&json!({
                "providerKeys": { "prov-a": "sk-plain-legacy-SECRET-77" }
            }))
            .unwrap(),
        )
        .unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        // Legacy plaintext loads as-is.
        assert_eq!(
            svc.provider_key("prov-a").as_deref(),
            Some("sk-plain-legacy-SECRET-77")
        );
        // Next save encrypts it on disk.
        svc.set_provider_key("prov-b", Some("sk-new-SECRET-5")).unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("secrets.json")).unwrap();
        assert!(on_disk.contains("\"duskrouter-secrets\""));
        assert!(!on_disk.contains("sk-plain-legacy-SECRET-77"));
        assert!(!on_disk.contains("sk-new-SECRET-5"));
        let store2 = Arc::new(Store::open(dir.path()).unwrap());
        let svc2 = AuthService::open(dir.path().to_path_buf(), store2).unwrap();
        assert_eq!(
            svc2.provider_key("prov-a").as_deref(),
            Some("sk-plain-legacy-SECRET-77")
        );
        assert_eq!(svc2.provider_key("prov-b").as_deref(), Some("sk-new-SECRET-5"));
    }

    fn corrupt_secrets_file_refuses_start() {
        // FIX5: an existing but unparseable secrets.json must fail open
        // loudly (refuse to serve), never silently reset to setup mode.
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("secrets.json"), "{not json").unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let err = AuthService::open(dir.path().to_path_buf(), store)
            .err()
            .expect("corrupt secrets.json must refuse startup");
        assert!(err.contains("refusing to start"), "clear refusal: {err}");
        assert!(err.contains("restore from backup"), "actionable: {err}");
    }

    #[test]
    fn missing_secrets_file_means_first_run_setup() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        assert!(svc.needs_setup(), "missing file = first-run setup");
    }

    #[test]
    fn session_cookie_flags() {
        let plain = session_cookie_header("abc", false);
        assert!(plain.contains("HttpOnly"));
        assert!(plain.contains("SameSite=Lax"));
        assert!(!plain.contains("Secure"));
        let secure = session_cookie_header("abc", true);
        assert!(secure.contains("; Secure"));
    }

    #[test]
    fn login_rate_limit_window() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        for _ in 0..LOGIN_MAX_FAILURES {
            svc.record_login_failure("203.0.113.7");
        }
        let retry = svc.login_retry_after_s("203.0.113.7");
        assert!(retry > 0 && retry <= 60, "retry-after {retry}");
        assert_eq!(svc.login_retry_after_s("198.51.100.9"), 0);
        svc.clear_login_failures("203.0.113.7");
        assert_eq!(svc.login_retry_after_s("203.0.113.7"), 0);
    }

    #[test]
    fn session_idle_expiry() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        let (id, _csrf) = svc.create_session();
        assert!(svc.session(&id).is_some());
        // Backdate the session past the 12 h idle window.
        {
            let mut sessions = svc.sessions.lock().unwrap();
            sessions.get_mut(&id).unwrap().last_seen_ms -= SESSION_IDLE_MS + 1;
        }
        assert!(svc.session(&id).is_none(), "idle-expired session evicted");
    }

    #[test]
    fn sec3_session_absolute_cap_evicts_active_session() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), Arc::clone(&store)).unwrap();
        let (id, _csrf) = svc.create_session();
        let now = crate::keys::now_ms();
        {
            let mut sessions = svc.sessions.lock().unwrap();
            sessions.get_mut(&id).unwrap().created_ms = now - SESSION_ABSOLUTE_MS - 1;
            sessions.get_mut(&id).unwrap().last_seen_ms = now;
        }
        assert!(svc.session(&id).is_none(), "absolute-cap session evicted");
        store.shutdown().unwrap();
    }

    #[test]
    fn sec3_login_global_cap_and_hsts_helpers() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), Arc::clone(&store)).unwrap();
        for i in 0..LOGIN_GLOBAL_MAX_FAILURES {
            svc.record_login_failure(&format!("198.51.100.{i}"));
        }
        // B54: the global cap decides, but a fresh client (no failure
        // in its own window yet) stays open — its correct password
        // proceeds; feeding clients keep their own slots.
        assert_eq!(svc.login_retry_after_s("203.0.113.99"), 0, "global cap must not throttle a fresh client");
        assert!(svc.login_retry_after_s("198.51.100.0") > 0, "a client with a failure while global is hot throttles after 1");
        assert!(hsts_header_value().contains("max-age=31536000"));
        assert!(!secure_cookies_from_env(None::<&str>, false));
        assert!(secure_cookies_from_env(None::<&str>, true));
        assert!(secure_cookies_from_env(Some("true"), false));
        assert!(secure_cookies_from_env(Some("1"), false));
        assert!(!secure_cookies_from_env(Some("false"), true));
        assert!(!secure_cookies_from_env(Some("0"), true));
        // FIX1: request-scoped decision — env force wins both ways; unset
        // follows https scheme OR Host == configured publicHost (not mere
        // presence of publicHost).
        assert!(request_scoped_secure(Some("true"), "http://127.0.0.1:4141/x", Some("192.168.1.20:4141"), Some("tunnel.example.com")));
        assert!(!request_scoped_secure(Some("false"), "https://tunnel.example.com/login", Some("tunnel.example.com"), Some("tunnel.example.com")));
        assert!(!request_scoped_secure(Some("0"), "https://tunnel.example.com/login", Some("tunnel.example.com"), Some("tunnel.example.com")));
        assert!(!request_scoped_secure(None, "http://192.168.1.20:4141/gui", Some("192.168.1.20:4141"), Some("tunnel.example.com")), "LAN IP Host stays plain HTTP even with publicHost set");
        assert!(request_scoped_secure(None, "http://tunnel.example.com/gui", Some("tunnel.example.com"), Some("tunnel.example.com")), "tunnel origin (http proto terminated) gets Secure");
        assert!(request_scoped_secure(None, "http://tunnel.example.com:443/gui", Some("tunnel.example.com:443"), Some("tunnel.example.com")));
        assert!(request_scoped_secure(None, "https://192.168.1.20:4141/gui", Some("192.168.1.20:4141"), None), "URI https gets Secure");
        assert!(!request_scoped_secure(None, "http://evil.example.com/gui", Some("evil.example.com"), Some("tunnel.example.com")));
        store.shutdown().unwrap();
    }

    #[test]
    fn b54_global_cap_decides_one_failure_while_hot() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), Arc::clone(&store)).unwrap();
        // Cold: a fresh client has room for all 5 attempts; at 5 the
        // per-client cap throttles (B54: checked before verifying, so
        // the right password gets 429 too — callers must not verify
        // first and clear).
        assert_eq!(svc.login_retry_after_s("203.0.113.1"), 0);
        for _ in 0..LOGIN_MAX_FAILURES {
            svc.record_login_failure("203.0.113.1");
        }
        assert!(svc.login_retry_after_s("203.0.113.1") > 0, "5 failures must throttle");
        svc.clear_login_failures("203.0.113.1");
        assert_eq!(svc.login_retry_after_s("203.0.113.1"), 0, "success under the limit clears the window");
        // Hot global window (30/60s): a client with 1 failure already
        // recorded is throttled (1 failed attempt while hot), while a
        // fresh client still has retry 0 (its correct password -> 200).
        for i in 0..LOGIN_GLOBAL_MAX_FAILURES {
            svc.record_login_failure(&format!("198.51.100.{i}"));
        }
        svc.record_login_failure("203.0.113.2");
        assert!(svc.login_retry_after_s("203.0.113.2") > 0, "1 failure while global hot must throttle");
        assert_eq!(svc.login_retry_after_s("203.0.113.3"), 0, "fresh client unaffected while global hot (owner login proceeds)");
        store.shutdown().unwrap();
    }

    #[test]
    fn global_caps_do_not_count_against_fresh_clients() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), Arc::clone(&store)).unwrap();
        for i in 0..LOGIN_GLOBAL_MAX_FAILURES {
            svc.record_login_failure(&format!("198.51.100.{i}"));
        }
        assert_eq!(svc.login_retry_after_s("203.0.113.99"), 0, "global login cap must not throttle a fresh client's own window");
        for i in 0..BEARER_GLOBAL_MAX_FAILURES {
            svc.record_bearer_failure(&format!("198.51.100.{i}"));
        }
        assert_eq!(svc.bearer_retry_after_s("203.0.113.99"), 0, "global bearer cap must not throttle a fresh client's own window");
        // While the global window is hot, a client with 1 failure
        // already recorded is throttled (B54 parity with login).
        svc.record_bearer_failure("203.0.113.98");
        assert!(svc.bearer_retry_after_s("203.0.113.98") > 0, "1 failure while global hot must throttle");
        assert_eq!(svc.bearer_retry_after_s("203.0.113.99"), 0, "fresh client unaffected while global hot");
        store.shutdown().unwrap();
    }

    #[test]
    fn client_id_for_peer_xff_trusted_only_behind_edge_or_public_host() {
        use std::net::SocketAddr;
        let loopback: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let remote: SocketAddr = "203.0.113.9:5000".parse().unwrap();
        // Bare loopback XFF with no edge header: last hop is now
        // accepted behind loopback (no cf-ray/Host proof needed —
        // cf-ray alone is never proof, see below) but the FIRST hop
        // is never trusted.
        let mut bare = HeaderMap::new();
        bare.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.9"));
        assert_eq!(client_id_for_peer(Some(&loopback), &bare, None), "198.51.100.9", "single XFF hop behind loopback = last hop");
        // Spoofed first hop: bucket = last hop, never the spoof.
        let mut spoofed = HeaderMap::new();
        spoofed.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.50, 198.51.100.9"));
        spoofed.insert("cf-ray", HeaderValue::from_static("abc123-EWR"));
        spoofed.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.77"));
        assert_eq!(client_id_for_peer(Some(&loopback), &spoofed, None), "203.0.113.77", "CF-Connecting-IP wins over spoofed XFF");
        assert_eq!(client_id_for_peer(Some(&remote), &spoofed, None), "203.0.113.9", "non-loopback peer never trusts edge headers");
        assert_eq!(client_id_for_peer(None, &spoofed, None), "unknown");
        // cf-ray alone + multi-hop XFF: last hop, not first.
        let mut cf = HeaderMap::new();
        cf.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.50, 198.51.100.9"));
        cf.insert("cf-ray", HeaderValue::from_static("abc123-EWR"));
        assert_eq!(client_id_for_peer(Some(&loopback), &cf, None), "198.51.100.9", "last XFF hop, never first");
        // Host==publicHost alone no longer unlocks anything.
        let mut hosted = HeaderMap::new();
        hosted.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.50, 198.51.100.9"));
        hosted.insert(axum::http::header::HOST, HeaderValue::from_static("tunnel.example.com"));
        assert_eq!(client_id_for_peer(Some(&loopback), &hosted, Some("tunnel.example.com")), "198.51.100.9", "Host path dropped: last hop still");
        assert_eq!(client_id_for_peer(Some(&loopback), &bare, None), "198.51.100.9");
        // Non-IP junk values never become buckets.
        let mut junk = HeaderMap::new();
        junk.insert("cf-connecting-ip", HeaderValue::from_static("not-an-ip"));
        junk.insert("x-forwarded-for", HeaderValue::from_static("also-junk"));
        assert_eq!(client_id_for_peer(Some(&loopback), &junk, None), "127.0.0.1", "junk edge values fall back to peer");
    }

    #[test]
    fn client_id_for_peer_docker_bridge_peer_never_trusts_xff() {
        // Docker/tunnel path: the recorded peer is the private bridge
        // gateway, so XFF must never be trusted from it: both clients
        // collapse onto the shared bridge bucket (availability limit).
        use std::net::SocketAddr;
        let bridge: SocketAddr = "172.17.0.1:5000".parse().unwrap();
        let mut a = HeaderMap::new();
        a.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.8"));
        let mut b = HeaderMap::new();
        b.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
        assert_eq!(client_id_for_peer(Some(&bridge), &a, None), "172.17.0.1");
        assert_eq!(client_id_for_peer(Some(&bridge), &b, None), "172.17.0.1");
        // No XFF: the real (bridge) peer address is the bucket.
        assert_eq!(client_id_for_peer(Some(&bridge), &HeaderMap::new(), None), "172.17.0.1");
        // Public peers still never trust XFF.
        let remote: SocketAddr = "203.0.113.9:5000".parse().unwrap();
        assert_eq!(client_id_for_peer(Some(&remote), &a, None), "203.0.113.9");
    }

    #[tokio::test]
    async fn docker_bridge_clients_share_one_login_bucket_under_global_cap() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        svc.bootstrap("admin", "test-password-123").unwrap();
        // Two distinct clients behind the same Docker bridge peer,
        // distinguished only by XFF (tunnel/proxy path).
        let bridge: std::net::SocketAddr = "172.17.0.1:5000".parse().unwrap();
        let mut ha = HeaderMap::new();
        ha.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.8"));
        let mut hb = HeaderMap::new();
        hb.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
        let client_a = client_id_for_peer(Some(&bridge), &ha, None);
        let client_b = client_id_for_peer(Some(&bridge), &hb, None);
        assert_eq!(client_a, "172.17.0.1");
        assert_eq!(client_b, "172.17.0.1");
        assert_eq!(client_a, client_b, "bridge clients share one bucket behind Docker");
        // Client A burns its own bucket (the gui::login failure path).
        for _ in 0..LOGIN_MAX_FAILURES {
            svc.record_login_failure(&client_a);
        }
        assert!(svc.login_retry_after_s(&client_a) > 0, "A is throttled after LOGIN_MAX_FAILURES failures");
        // Client B is unaffected, and a correct password still verifies
        // (gui::login checks retry-after before verifying, then clears).
        assert!(svc.login_retry_after_s(&client_b) > 0, "B shares A's bucket behind Docker");
        assert!(svc.verify_login("admin", "test-password-123").await, "B's valid login succeeds");
        svc.clear_login_failures(&client_b);
    }

    #[test]
    fn argon2id_roundtrip_uses_strong_params() {
        let phc = hash_password("correct horse battery staple").unwrap();
        assert!(phc.starts_with("$argon2id$"), "PHC: {phc}");
        // New params are encoded in the PHC string: m=65536, t=3, p=2.
        assert!(phc.contains("m=65536"), "PHC must carry m=65536: {phc}");
        assert!(phc.contains("t=3"), "PHC must carry t=3: {phc}");
        assert!(phc.contains("p=2"), "PHC must carry p=2: {phc}");
        assert!(verify_password("correct horse battery staple", &phc));
        assert!(!verify_password("wrong password", &phc));
    }

    // ---- Cloudflare Access JWT validation (HIGH fix) ----
    const CF_TEST_TEAM: &str = "team.example";
    const CF_TEST_AUD: &str = "test-app-aud";
    const CF_TEST_ISS: &str = "https://team.example.cloudflareaccess.com";

    fn cf_test_keys() -> Vec<crate::auth::CfAccessKey> {
        vec![crate::auth::CfAccessKey {
            kid: "test-key-1".to_string(),
            n_b64: crate::CF_TEST_N.to_string(),
            e_b64: crate::CF_TEST_E.to_string(),
        }]
    }

    #[test]
    fn cf_access_valid_jwt_passes() {
        assert!(crate::auth::verify_cf_access_jwt(
            crate::CF_TEST_VALID,
            &cf_test_keys(),
            CF_TEST_ISS,
            CF_TEST_AUD,
            2_000_000_000,
        )
        .is_ok());
    }

    #[test]
    fn cf_access_expired_jwt_rejected() {
        assert!(crate::auth::verify_cf_access_jwt(
            crate::CF_TEST_EXPIRED,
            &cf_test_keys(),
            CF_TEST_ISS,
            CF_TEST_AUD,
            2_000_000_000,
        )
        .is_err());
    }

    #[test]
    fn cf_access_wrong_aud_rejected() {
        assert!(crate::auth::verify_cf_access_jwt(
            crate::CF_TEST_WRONG_AUD,
            &cf_test_keys(),
            CF_TEST_ISS,
            CF_TEST_AUD,
            2_000_000_000,
        )
        .is_err());
    }

    #[test]
    fn cf_access_wrong_iss_rejected() {
        assert!(crate::auth::verify_cf_access_jwt(
            crate::CF_TEST_WRONG_ISS,
            &cf_test_keys(),
            CF_TEST_ISS,
            CF_TEST_AUD,
            2_000_000_000,
        )
        .is_err());
    }

    #[test]
    fn cf_access_tampered_signature_rejected() {
        assert!(crate::auth::verify_cf_access_jwt(
            crate::CF_TEST_TAMPERED,
            &cf_test_keys(),
            CF_TEST_ISS,
            CF_TEST_AUD,
            2_000_000_000,
        )
        .is_err());
    }

    #[test]
    fn cf_access_skipped_without_team_config() {
        // No team configured (LAN mode): validation skipped entirely,
        // so no JWT is required — unchanged LAN behaviour.
        assert!(!crate::auth::cf_access_required(None, None));
        assert!(!crate::auth::cf_access_required(Some(""), Some(CF_TEST_AUD)));
        assert!(!crate::auth::cf_access_required(Some(CF_TEST_TEAM), None));
        assert!(crate::auth::cf_access_required(
            Some(CF_TEST_TEAM),
            Some(CF_TEST_AUD)
        ));
    }

    // Surface cap (BEARER_SURFACE_MAX_FAILURES=5/60s) is enforced via
    // the capped helper on /api and /mcp; the plain helper uses
    // BEARER_MAX_FAILURES, also 5/60s. One bucket: both trip at 5.
    #[test]
    fn bearer_per_client_cap_is_five_failures() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), Arc::clone(&store)).unwrap();
        for _ in 0..4 {
            svc.record_bearer_failure("203.0.113.50");
        }
        assert_eq!(
            svc.bearer_retry_after_s_capped("203.0.113.50", BEARER_SURFACE_MAX_FAILURES),
            0,
            "4 failures must not throttle at surface cap 5"
        );
        svc.record_bearer_failure("203.0.113.50");
        assert!(
            svc.bearer_retry_after_s_capped("203.0.113.50", BEARER_SURFACE_MAX_FAILURES) > 0,
            "5 failures must throttle at surface cap 5"
        );
        assert!(
            svc.bearer_retry_after_s("203.0.113.50") > 0,
            "5 failures must throttle at the plain helper cap (5)"
        );
        store.shutdown().unwrap();
    }

    #[test]
    fn purge_legacy_claude_secrets_removes_headless_and_refresh_tokens() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), Arc::clone(&store)).unwrap();
        // Seed legacy rows directly: the setter now refuses
        // `*__usage_refresh` (FIX-auth #3), but purge must still
        // remove rows legacy code/bundles left behind.
        svc.with_secrets(|s| {
            let entry = s
                .entry("providerKeys".to_string())
                .or_insert_with(|| json!({}));
            let obj = entry.as_object_mut().unwrap();
            for id in [
                "claude-headless",
                "claude-headless__usage",
                "claude-headless__usage_refresh",
                "claude-headless__usage_exp",
                "claude-bridge__usage_refresh",
                "claude-max__usage_refresh",
                "claude-token-conn__usage_refresh",
            ] {
                obj.insert(id.to_string(), json!("legacy-secret-value"));
            }
        });
        svc.persist().unwrap();
        svc.set_provider_key("claude-bridge", Some("bridge-access-token")).unwrap();
        svc.set_provider_key("claude-bridge__usage", Some("pushed-access-token")).unwrap();
        svc.set_provider_key("custom-gw", Some("keep-me")).unwrap();
        // Seed a refresh key straight into the secrets map: the setter
        // now refuses `*__usage_refresh` (FIX-auth #3), but purge must
        // still remove one that legacy code/bundles left behind.
        svc.with_secrets(|s| {
            s.get_mut("providerKeys")
                .and_then(Value::as_object_mut)
                .unwrap()
                .insert(
                    "custom-conn__usage_refresh".to_string(),
                    json!("keep-other-refresh"),
                );
        });
        svc.with_secrets(|s| {
            s.get_mut("providerKeys")
                .and_then(Value::as_object_mut)
                .unwrap()
                .insert(
                    "CASE-CONN__USAGE_REFRESH".to_string(),
                    json!("case-refresh"),
                );
        });
        svc.persist().unwrap();
        let purged = svc.purge_legacy_claude_secrets();
        assert_eq!(purged, 9, "purged count: {purged}");
        for id in [
            "claude-headless",
            "claude-headless__usage",
            "claude-headless__usage_refresh",
            "claude-headless__usage_exp",
            "claude-bridge__usage_refresh",
            "claude-max__usage_refresh",
            "claude-token-conn__usage_refresh",
        ] {
            assert!(svc.provider_key(id).is_none(), "must be purged: {id}");
        }
        assert_eq!(svc.provider_key("claude-bridge").as_deref(), Some("bridge-access-token"));
        assert_eq!(svc.provider_key("claude-bridge__usage").as_deref(), Some("pushed-access-token"));
        assert_eq!(svc.provider_key("custom-gw").as_deref(), Some("keep-me"));
        assert!(svc.provider_key("custom-conn__usage_refresh").is_none(), "custom __usage_refresh must be purged");
        assert!(svc.provider_key("CASE-CONN__USAGE_REFRESH").is_none(), "case-variant __usage_refresh must be purged");
        assert_eq!(svc.purge_legacy_claude_secrets(), 0, "second purge must be a no-op");
        store.shutdown().unwrap();
    }

    #[test]
    fn storage_key_accepts_raw_non_utf8_and_hex_files() {
        let dir = TempDir::new().unwrap();
        let key_path = dir.path().join("storage.key");

        // Env-selected path resolution (injected, no process-env
        // mutation: tests run in parallel in one process, and the
        // old set_var here raced every other test's encrypt/decrypt -
        // "wrong storage key" flakes).
        assert_eq!(
            storage_key_path_from_env(dir.path(), Some(format!("  {}  ", key_path.display()))),
            key_path
        );
        assert_eq!(
            storage_key_path_from_env(dir.path(), Some("   ".to_string())),
            if Path::new(STORAGE_KEY_DEFAULT).exists() {
                PathBuf::from(STORAGE_KEY_DEFAULT)
            } else {
                key_path.clone()
            }
        );

        // 32 raw bytes, deliberately non-UTF-8 (0xFF...): a provisioned
        // binary key file must load, not fail as "stream did not contain
        // valid UTF-8" the way read_to_string did.
        let raw: Vec<u8> = (0u8..32).map(|i| 0x80u8.wrapping_add(i)).collect();
        assert!(std::str::from_utf8(&raw).is_err(), "fixture must be non-UTF-8");
        std::fs::write(&key_path, &raw).unwrap();
        let loaded = load_storage_key_at(dir.path(), &key_path).expect("raw 32-byte key must load");
        let mut want = [0u8; 32];
        want.copy_from_slice(&raw);
        assert_eq!(loaded, want);

        // Generated-key shape: 64 ASCII hex chars decode to the same key.
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::write(&key_path, &hex).unwrap();
        assert_eq!(load_storage_key_at(dir.path(), &key_path).unwrap(), want);
    }

    #[test]
    fn set_provider_key_rejects_usage_refresh_ids() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), Arc::clone(&store)).unwrap();
        // FIX-auth #3: `*__usage_refresh` (any case) is a never-store
        // sidecar token — the setter refuses it instead of persisting.
        for id in ["conn__usage_refresh", "CONN__USAGE_REFRESH", "claude-headless__usage_refresh"] {
            let err = svc.set_provider_key(id, Some("refresh-secret")).unwrap_err();
            assert!(err.contains("__usage_refresh"), "{id}: {err}");
            assert!(svc.provider_key(id).is_none(), "{id} must not be stored");
        }
        // Clearing (None) is still allowed — delete_provider relies on it.
        svc.set_provider_key("conn__usage_refresh", None).unwrap();
        // Normal + usage-access keys unaffected.
        svc.set_provider_key("conn", Some("ok-key")).unwrap();
        svc.set_provider_key("conn__usage", Some("access-token")).unwrap();
        assert_eq!(svc.provider_key("conn").as_deref(), Some("ok-key"));
        assert_eq!(svc.provider_key("conn__usage").as_deref(), Some("access-token"));
        store.shutdown().unwrap();
    }

    #[test]
    fn import_secrets_skips_refresh_and_headless_keys() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), Arc::clone(&store)).unwrap();
        let imported = json!({
            "adminPasswordHash": "$argon2id$evil",
            "providerKeys": {
                "np": "sk-restored",
                "np__usage_refresh": "sidecar-refresh-must-not-persist",
                "NP__USAGE_REFRESH": "case-refresh-must-not-persist",
                "claude-headless__usage": "headless-access-must-not-persist",
                "claude-headless": "headless-key-must-not-persist",
                "np__usage": "pushed-access-token"
            }
        });
        let dropped = svc.import_secrets(&imported);
        assert!(dropped.contains(&"adminPasswordHash"), "{dropped:?}");
        assert_eq!(svc.provider_key("np").as_deref(), Some("sk-restored"));
        assert_eq!(svc.provider_key("np__usage").as_deref(), Some("pushed-access-token"));
        for id in [
            "np__usage_refresh",
            "NP__USAGE_REFRESH",
            "claude-headless__usage",
            "claude-headless",
        ] {
            assert!(svc.provider_key(id).is_none(), "{id} must never persist from a restore");
        }
        store.shutdown().unwrap();
    }

    #[test]
    fn jwks_body_cap_rejects_oversized_and_parses_valid() {
        // FIX-auth #2: cap is enforced on the raw body before parse.
        let err = parse_jwks_capped(&vec![b'x'; MAX_JWKS_BODY_BYTES + 1]).unwrap_err();
        assert!(err.contains("exceeded"), "{err}");
        let keys = parse_jwks_capped(
            br#"{"keys":[{"kty":"RSA","kid":"k1","n":"n1","e":"AQAB"},{"kty":"EC","kid":"k2"}]}"#,
        )
        .unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].kid, "k1");
        assert!(parse_jwks_capped(br#"{"keys":[]}"#).is_err());
        assert!(parse_jwks_capped(b"not json").is_err());
    }

    #[test]
    fn storage_key_fallback_generates_only_in_tests() {
        // FIX-auth #4: outside tests, generating a fresh key at the
        // in-data-dir fallback is refused (existing fallback keys still
        // load — see storage_key_accepts_raw_non_utf8_and_hex_files,
        // which provisions via env). Under cfg(test) generation is
        // allowed so the suite's temp dirs keep working.
        let dir = TempDir::new().unwrap();
        // Injected fallback path (env unset) - no process-env mutation,
        // which raced parallel tests (see storage_key_accepts_* test).
        let result = load_storage_key_at(dir.path(), &storage_key_path_from_env(dir.path(), None));
        #[cfg(test)]
        {
            // `cargo test` compiles this module with cfg(test): generation
            // at the fallback is permitted here (temp dir only).
            assert!(result.is_ok(), "test fallback generation must work: {result:?}");
            assert!(dir.path().join("storage.key").exists());
        }
        #[cfg(not(test))]
        {
            assert!(result.is_err());
        }
    }

    #[tokio::test]
    async fn auth_users_create_login_identity_and_session_roles() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        svc.bootstrap("admin", "correct horse battery").unwrap();
        let row = svc.create_user("sam", "sam-password-123", "Viewer").unwrap();
        assert_eq!(row.username, "sam");
        assert_eq!(row.profile, "Viewer");
        assert!(row.password_hash.starts_with("$argon2id$"), "argon2id hash stored: {}", row.password_hash);
        assert!(svc.create_user("SAM", "sam-password-123", "Viewer").is_err(), "duplicate rejected case-insensitively");
        assert!(svc.create_user("bad name", "sam-password-123", "Viewer").is_err(), "space rejected");
        assert!(svc.create_user("alice", "short", "Viewer").is_err(), "short password rejected");
        assert!(svc.create_user("alice", "alice-password-123", "Nope").is_err(), "unknown profile rejected");
        assert!(svc.create_user("admin", "admin-password-123", "Chat").is_err(), "admin name reserved");
        assert_eq!(svc.list_users().unwrap().len(), 1);
        let admin = svc.verify_login_identity("admin", "correct horse battery").await.expect("admin login");
        assert!(admin.is_admin);
        assert_eq!(admin.username, "admin");
        let user = svc.verify_login_identity("SAM", "sam-password-123").await.expect("user login");
        assert!(!user.is_admin);
        assert_eq!(user.username, "sam");
        assert_eq!(user.profile, "Viewer");
        assert!(svc.verify_login_identity("sam", "wrong password here").await.is_none());
        assert!(svc.verify_login_identity("ghost", "sam-password-123").await.is_none());
        assert!(!svc.verify_login("sam", "sam-password-123").await, "verify_login stays admin-only");
        let (admin_sid, _) = svc.create_session_for(&admin);
        let (user_sid, _) = svc.create_session_for(&user);
        assert!(svc.session_user(&admin_sid).unwrap().is_admin);
        assert_eq!(svc.session_user(&user_sid).unwrap().username, "sam");
        assert!(!svc.session_user(&user_sid).unwrap().is_admin);
        svc.delete_user("sam").unwrap();
        assert!(svc.session_user(&user_sid).is_none(), "deleted user session dropped");
        assert!(svc.session_user(&admin_sid).is_some(), "admin session kept");
        assert!(svc.delete_user("sam").is_err(), "deleting a missing user errors");
    }

    #[tokio::test]
    async fn auth_users_set_password_changes_login_and_drops_sessions() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        svc.bootstrap("admin", "correct horse battery").unwrap();
        svc.create_user("sam", "sam-password-123", "Chat").unwrap();
        let user = svc.verify_login_identity("sam", "sam-password-123").await.unwrap();
        let (sid, _) = svc.create_session_for(&user);
        assert!(svc.set_user_password("sam", "short").is_err(), "short password rejected");
        svc.set_user_password("sam", "brand-new-user-pw").unwrap();
        assert!(svc.session_user(&sid).is_none(), "sessions dropped after password reset");
        assert!(svc.verify_login_identity("sam", "sam-password-123").await.is_none(), "old password dead");
        assert!(svc.verify_login_identity("sam", "brand-new-user-pw").await.is_some(), "new password works");
    }

    #[tokio::test]
    async fn r1_auth_set_user_profile_validates_and_drops_sessions() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        svc.bootstrap("admin", "correct horse battery").unwrap();
        svc.create_user("sam", "sam-password-123", "Chat").unwrap();
        svc.keys().create_profile("ClaudeHelperPush", &["usage_push".to_string()]).unwrap();
        let user = svc.verify_login_identity("sam", "sam-password-123").await.unwrap();
        let (sid, _) = svc.create_session_for(&user);
        assert!(svc.set_user_profile("ghost", "Viewer").is_err(), "unknown user rejected");
        assert!(svc.set_user_profile("sam", "Nope").is_err(), "unknown profile rejected");
        assert!(svc.set_user_profile("sam", "   ").is_err(), "blank profile rejected");
        assert!(svc.set_user_profile("sam", "ClaudeHelperPush").is_err(), "helper-only profile rejected");
        assert!(svc.session_user(&sid).is_some(), "failed updates keep sessions");
        svc.set_user_profile("SAM", "Viewer").unwrap();
        assert!(svc.session_user(&sid).is_none(), "live sessions dropped after profile change");
        let relog = svc.verify_login_identity("sam", "sam-password-123").await.unwrap();
        assert_eq!(relog.profile, "Viewer");
        assert_eq!(svc.list_users().unwrap()[0].profile, "Viewer");
    }

    #[test]
    fn set_provider_key_persist_failure_keeps_memory_unchanged() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = AuthService::open(dir.path().to_path_buf(), store).unwrap();
        svc.set_provider_key("other-conn", Some("sk-existing")).unwrap();
        assert_eq!(svc.provider_key("other-conn").as_deref(), Some("sk-existing"));
        // Corrupt the storage key so the next encrypt/save fails at load_storage_key.
        std::fs::write(dir.path().join("storage.key"), "not-a-valid-key").unwrap();
        let res = svc.set_provider_key("claude-sidecar", Some("sk-unsaved"));
        assert!(res.is_err(), "save with corrupted key must fail");
        assert_eq!(
            svc.provider_key("claude-sidecar"),
            None,
            "unsaved key must not remain in memory"
        );
        assert_eq!(
            svc.provider_key("other-conn").as_deref(),
            Some("sk-existing"),
            "existing keys unchanged in memory"
        );
    }

    // Fail-closed: with no auth service configured, /api and /mcp must
    // 401 (never serve unauthenticated). Public /api routes the GUI
    // needs pre-auth (/api/setup/status) and /healthz stay reachable.
    #[tokio::test]
    async fn api_middleware_fails_closed_without_auth_service() {
        use axum::routing::{get, post};
        let state = crate::AppState::new();
        assert!(state.auth_service().is_none(), "precondition: no auth service");
        let app = axum::Router::new()
            .route("/api/config", get(|| async { "ok" }))
            .route("/api/setup/status", get(|| async { "ok" }))
            .route("/mcp", post(|| async { "ok" }))
            .route("/healthz", get(|| async { "ok" }))
            .layer(middleware::from_fn_with_state(state, api_auth_middleware));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::new();

        let resp = client.get(format!("http://{addr}/api/config")).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 401, "no-auth-service /api must fail closed");
        assert_eq!(resp.headers()["x-should-retry"], "false");
        let v: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(v["error"]["code"], "invalid_api_key");

        let resp = client
            .post(format!("http://{addr}/mcp"))
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 401, "no-auth-service /mcp must fail closed");

        let resp = client.get(format!("http://{addr}/api/setup/status")).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "public setup status stays reachable without auth service");

        let resp = client.get(format!("http://{addr}/healthz")).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "/healthz stays unauthenticated");
        server.abort();
    }
}
