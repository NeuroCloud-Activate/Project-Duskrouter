//! Browser Claude OAuth through the internal claude-sidecar service (#18).
//!
//! The distroless router cannot run the Claude CLI, so the compose sidecar
//! holds the credentials. These GUI JSON routes are merged outside
//! `gui_router`'s auth middleware, so every route enforces its own GUI
//! session check and every POST also enforces Origin-vs-Host + CSRF.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_BASE_URL: &str = "http://claude-sidecar:4142";
const DEFAULT_SECRET_FILE: &str = "/run/secrets/claude-bridge.secret";
const CONN_ID: &str = "claude-sidecar";
const DEFAULT_MODELS: [&str; 3] = ["sonnet", "opus", "haiku"];
const MAX_CODE_LEN: usize = 512;
const MAX_BODY_BYTES: usize = 16 * 1024;

/// Claude Code CLI identity reported by the sidecar's `/healthz`
/// (`claudeVersion`, optional `userAgent`/`systemFraming`). The
/// sidecar is the Claude Code binary, so its reported identity is
/// relayed to Anthropic rather than fabricated here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeCliIdentity {
    pub version: String,
    pub user_agent: String,
    pub system_framing: Option<String>,
}

impl ClaudeCliIdentity {
    /// Parse identity fields from a sidecar `/healthz` body. Returns
    /// `None` when no version is reported (never invents one).
    pub fn from_health(health: &Value) -> Option<Self> {
        let raw = ["claudeVersion", "claude_version"]
            .iter()
            .find_map(|k| health.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let token = raw.split_whitespace().next().unwrap_or(raw);
        let version = token.trim_start_matches("claude-cli/").trim();
        if version.is_empty() {
            return None;
        }
        let user_agent = health
            .get("userAgent")
            .or_else(|| health.get("user_agent"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("claude-cli/{version} (external, sdk-cli)"));
        let system_framing = health
            .get("systemFraming")
            .or_else(|| health.get("system_framing"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Some(Self {
            version: version.to_string(),
            user_agent,
            system_framing,
        })
    }
}

static CLI_IDENTITY: std::sync::OnceLock<std::sync::RwLock<Option<ClaudeCliIdentity>>> =
    std::sync::OnceLock::new();

fn identity_slot() -> &'static std::sync::RwLock<Option<ClaudeCliIdentity>> {
    CLI_IDENTITY.get_or_init(|| std::sync::RwLock::new(None))
}

/// Cache the sidecar's reported claude-cli identity from `/healthz`.
pub fn remember_identity(health: &Value) {
    if let Some(id) = ClaudeCliIdentity::from_health(health) {
        *identity_slot().write().unwrap_or_else(|p| p.into_inner()) = Some(id);
    }
}

/// Sidecar-reported claude-cli identity, when `/healthz` has reported one.
pub fn sidecar_identity() -> Option<ClaudeCliIdentity> {
    identity_slot()
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// User-Agent relayed to Anthropic-bound requests: the sidecar's
/// reported claude-cli UA when known, else the pinned fallback
/// version (never DuskRouter's own UA).
pub fn claude_cli_user_agent() -> String {
    sidecar_identity()
        .map(|i| i.user_agent)
        .unwrap_or_else(|| {
            format!(
                "claude-cli/{} (external, sdk-cli)",
                crate::connections::CLAUDE_TOKEN_CLI_VERSION
            )
        })
}

/// Version relayed to the ACP initialize `clientInfo` and Anthropic UA.
pub fn claude_cli_version() -> String {
    sidecar_identity()
        .map(|i| i.version)
        .unwrap_or_else(|| crate::connections::CLAUDE_TOKEN_CLI_VERSION.to_string())
}

/// Claude Code system framing reported by the sidecar (when present).
pub fn claude_cli_system_framing() -> Option<String> {
    sidecar_identity().and_then(|i| i.system_framing)
}

/// Populate the cached claude-cli identity from the sidecar `/healthz`
/// outside the GUI handlers (startup, chat, ACP init). Skips the
/// network when identity is already cached or no sidecar URL is set.
pub async fn ensure_identity() -> Option<ClaudeCliIdentity> {
    if let Some(id) = sidecar_identity() {
        return Some(id);
    }
    if !std::env::var("DUSKROUTER_CLAUDE_SIDECAR_URL")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
    {
        return None;
    }
    let health = SidecarClient::from_env().healthz().await.ok()?;
    remember_identity(&health);
    sidecar_identity()
}

#[cfg(test)]
pub(crate) static IDENTITY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn reset_identity_for_test() {
    *identity_slot().write().unwrap_or_else(|p| p.into_inner()) = None;
}

/// HTTP client for the internal claude-sidecar API. Base URL and bridge
/// secret path come only from env/files — never from a request (SSRF).
#[derive(Clone)]
pub struct SidecarClient {
    pub base_url: String,
    secret_file: PathBuf,
    http: Option<reqwest::Client>,
}

impl SidecarClient {
    pub fn from_env() -> Self {
        let base = std::env::var("DUSKROUTER_CLAUDE_SIDECAR_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let secret_file = std::env::var("DUSKROUTER_CLAUDE_SIDECAR_SECRET_FILE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SECRET_FILE));
        Self::for_test(base, secret_file)
    }

    pub fn for_test(base_url: String, secret_file: PathBuf) -> Self {
        // No redirects: a redirected call would replay the bridge secret header.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .build()
            .ok();
        Self { base_url: base_url.trim().trim_end_matches('/').to_string(), secret_file, http }
    }

    fn secret(&self) -> Result<String, SidecarError> {
        let raw = std::fs::read_to_string(&self.secret_file)
            .map_err(|_| SidecarError::new(StatusCode::SERVICE_UNAVAILABLE, "bridge secret unavailable"))?;
        let secret = raw.trim().to_string();
        if secret.is_empty() {
            return Err(SidecarError::new(StatusCode::SERVICE_UNAVAILABLE, "bridge secret unavailable"));
        }
        Ok(secret)
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        with_secret: bool,
    ) -> Result<Value, SidecarError> {
        let Some(http) = self.http.as_ref() else {
            return Err(SidecarError::new(StatusCode::BAD_GATEWAY, "claude sidecar unavailable"));
        };
        let mut req = http
            .request(method, format!("{}{path}", self.base_url))
            .header("Accept", "application/json");
        if with_secret {
            // Send both names: sidecar images built before the
            // darkrouter->duskrouter rename read x-darkrouter-; rebuilt
            // ones read x-duskrouter-. Internal wire header, never exposed
            // upstream, so the brand rename does not apply here.
            let secret = self.secret()?;
            req = req
                .header("x-duskrouter-bridge-secret", secret.clone())
                .header("x-darkrouter-bridge-secret", secret);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .map_err(|_| SidecarError::new(StatusCode::BAD_GATEWAY, "claude sidecar unavailable"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status.is_redirection() {
            return Err(SidecarError::new(StatusCode::BAD_GATEWAY, "claude sidecar error"));
        }
        let value: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
        if status.is_success() {
            return Ok(value);
        }
        // Sidecar input rejections (bad code) surface their safe message;
        // everything else collapses to a generic 502 so a bridge-secret
        // failure never masquerades as a router session 401.
        if status == reqwest::StatusCode::BAD_REQUEST || status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
            return Err(SidecarError::new(StatusCode::BAD_REQUEST, &sidecar_message(&value)));
        }
        if status == reqwest::StatusCode::CONFLICT {
            return Err(SidecarError::new(StatusCode::CONFLICT, &sidecar_message(&value)));
        }
        Err(SidecarError::new(StatusCode::BAD_GATEWAY, "claude sidecar error"))
    }

    async fn healthz(&self) -> Result<Value, SidecarError> {
        self.request(reqwest::Method::GET, "/healthz", None, false).await
    }

    async fn login_start(&self) -> Result<Value, SidecarError> {
        self.request(reqwest::Method::POST, "/login/start", Some(json!({})), true).await
    }

    async fn login_status(&self) -> Result<Value, SidecarError> {
        self.request(reqwest::Method::GET, "/login/status", None, true).await
    }

    async fn login_code(&self, code: &str) -> Result<Value, SidecarError> {
        self.request(reqwest::Method::POST, "/login/code", Some(json!({ "code": code })), true).await
    }

    async fn login_abandon(&self) -> Result<Value, SidecarError> {
        self.request(reqwest::Method::POST, "/login/abandon", Some(json!({})), true).await
    }
}

struct SidecarError {
    status: StatusCode,
    message: String,
}

impl SidecarError {
    fn new(status: StatusCode, message: &str) -> Self {
        Self { status, message: message.to_string() }
    }
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn sidecar_message(v: &Value) -> String {
    for key in ["error", "message"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            let s = s.trim();
            if !s.is_empty() {
                return s.chars().take(200).collect();
            }
        }
    }
    if let Some(s) = v.pointer("/error/message").and_then(Value::as_str) {
        let s = s.trim();
        if !s.is_empty() {
            return s.chars().take(200).collect();
        }
    }
    "claude sidecar rejected the request".to_string()
}

fn safe_status_field(v: &Value) -> Value {
    match v {
        Value::Bool(b) => json!(b),
        Value::Number(n) => json!(n),
        Value::String(s) => json!(s.chars().take(200).collect::<String>()),
        _ => Value::Null,
    }
}

/// OAuth URL returned to the browser must be https (loopback http only for
/// test mocks) and must never carry embedded credentials.
fn validate_oauth_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 4096 {
        return None;
    }
    let url = reqwest::Url::parse(raw).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let ok = match url.scheme() {
        "https" => !host.is_empty(),
        "http" => matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1"),
        _ => false,
    };
    if !ok {
        return None;
    }
    let mut clean = url;
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    Some(clean.to_string())
}

fn sidecar_models(health: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(arr) = health.get("models").and_then(Value::as_array) {
        for item in arr {
            let Some(s) = item.as_str() else { continue };
            let s: String = s.trim().chars().take(128).collect();
            if !s.is_empty() && !out.contains(&s) {
                out.push(s);
            }
            if out.len() >= 16 {
                break;
            }
        }
    }
    if out.is_empty() {
        DEFAULT_MODELS.iter().map(|s| s.to_string()).collect()
    } else {
        out
    }
}

/// Session check shared by all routes (they sit outside `gui_auth_mw`).
fn session_for(state: &crate::AppState, headers: &HeaderMap) -> Result<(String, String), Response> {
    let unauthorized = || error_response(StatusCode::UNAUTHORIZED, "unauthorized");
    let svc = state.auth_service().ok_or_else(unauthorized)?;
    let sid = crate::auth::cookie_value(headers, crate::auth::SESSION_COOKIE)
        .filter(|s| !s.is_empty())
        .ok_or_else(unauthorized)?;
    let csrf = svc.session_csrf(&sid).ok_or_else(unauthorized)?;
    if !svc.session_user(&sid).map(|u| u.is_admin).unwrap_or(false) {
        return Err(error_response(StatusCode::FORBIDDEN, "admin_required"));
    }
    Ok((sid, csrf))
}

/// Mirrors `gui.rs` `origin_ok` (not public) + rejects cross-site fetch metadata.
fn origin_ok(headers: &HeaderMap) -> bool {
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if site.eq_ignore_ascii_case("cross-site") {
            return false;
        }
    }
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    if origin.is_empty() {
        return true;
    }
    if origin == "null" {
        let referer = headers.get(header::REFERER).and_then(|v| v.to_str().ok()).unwrap_or("");
        if referer.is_empty() {
            return headers.get(header::HOST).is_some();
        }
        return false;
    }
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let origin_host = origin
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(origin)
        .split('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    origin_host == host.trim().to_ascii_lowercase()
}

fn authorize_post(state: &crate::AppState, headers: &HeaderMap) -> Result<(), Response> {
    let (_, csrf) = session_for(state, headers)?;
    if !origin_ok(headers) {
        return Err(error_response(StatusCode::FORBIDDEN, "forbidden"));
    }
    let token = headers.get("x-csrf-token").and_then(|v| v.to_str().ok()).unwrap_or("");
    if token.is_empty() || !crate::gui::constant_time_eq(token.as_bytes(), csrf.as_bytes()) {
        return Err(error_response(StatusCode::FORBIDDEN, "forbidden"));
    }
    Ok(())
}

fn parse_body(bytes: &Bytes) -> Result<Value, Response> {
    if bytes.len() > MAX_BODY_BYTES {
        return Err(error_response(StatusCode::PAYLOAD_TOO_LARGE, "request too large"));
    }
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    Ok(serde_json::from_slice::<Value>(bytes).unwrap_or_else(|_| json!({})))
}

fn persist_connection(
    state: &crate::AppState,
    client: &SidecarClient,
    models: &[String],
) -> Result<(), (StatusCode, String)> {
    let secret = client.secret().map_err(|e| (e.status, e.message))?;
    let svc = state
        .auth_service()
        .ok_or_else(|| (StatusCode::INTERNAL_SERVER_ERROR, "auth service unavailable".to_string()))?;
    svc.set_provider_key(CONN_ID, Some(&secret))
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "could not store provider key".to_string()))?;
    let mut doc = crate::gui::load_merged_doc(state);
    let root = doc
        .as_object_mut()
        .ok_or_else(|| (StatusCode::INTERNAL_SERVER_ERROR, "config unavailable".to_string()))?;
    let dusk = root.entry("duskrouter".to_string()).or_insert_with(|| json!({}));
    if !dusk.is_object() {
        *dusk = json!({});
    }
    let conns = dusk
        .as_object_mut()
        .expect("duskrouter object")
        .entry("connections".to_string())
        .or_insert_with(|| json!({}));
    if !conns.is_object() {
        *conns = json!({});
    }
    conns.as_object_mut().expect("connections object").insert(
        CONN_ID.to_string(),
        json!({
            "type": "anthropic",
            "name": "Claude (sidecar)",
            "baseUrl": client.base_url,
            "models": models,
            "claudeSidecar": true,
        }),
    );
    crate::gui::persist_doc(state, &doc).map_err(|e| (e.status(), e.message))?;
    // Catalog seeding is best-effort: a catalog hiccup must not fail a completed login.
    let _ = seed_catalog_rows(state, models);
    Ok(())
}

/// Seed catalog rows for the sidecar's model aliases so pickers and routers
/// can select them (the sidecar exposes no `/v1/models` catalog).
fn seed_catalog_rows(state: &crate::AppState, models: &[String]) -> Result<(), (StatusCode, String)> {
    let svc = state
        .auth_service()
        .ok_or_else(|| (StatusCode::INTERNAL_SERVER_ERROR, "auth service unavailable".to_string()))?;
    let now_ms = crate::upstream::now_ms() as i64;
    let rows: Vec<crate::store::CatalogRow> = models
        .iter()
        .map(|model| {
            let caps = json!({
                "api": "messages",
                "apiSource": "connection",
                "apiUnknown": false,
                "eligible": true,
                // Sidecar aliases carry no context metadata; never claim it measured.
                "contextAssumed": true,
            });
            crate::store::CatalogRow {
                conn: CONN_ID.to_string(),
                model: model.clone(),
                dialect: Some("anthropic".to_string()),
                tags_json: Some(json!([model]).to_string()),
                caps_extra_json: Some(caps.to_string()),
                updated_ms: Some(now_ms),
                ..Default::default()
            }
        })
        .collect();
    svc.store()
        .upsert_catalog(rows)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "could not seed model catalog".to_string()))
}

type Shared = (crate::AppState, Arc<SidecarClient>);

async fn claude_status(State((state, client)): State<Shared>, headers: HeaderMap) -> Response {
    if let Err(resp) = session_for(&state, &headers) {
        return resp;
    }
    match client.healthz().await {
        Ok(health) => {
            remember_identity(&health);
            // Sidecar /healthz can report logged_in:false even when logged in;
            // a persisted sidecar connection is also proof of connection.
            let persisted = crate::gui::load_merged_doc(&state)
                .pointer("/duskrouter/connections/claude-sidecar/claudeSidecar")
                .and_then(Value::as_bool)
                == Some(true);
            let mut out = serde_json::Map::new();
            out.insert("ok".to_string(), json!(true));
            out.insert(
                "logged_in".to_string(),
                json!(health.get("logged_in").and_then(Value::as_bool).unwrap_or(false) || persisted),
            );
            out.insert("models".to_string(), json!(sidecar_models(&health)));
            for key in ["auth_method", "limited", "limited_until_et", "remedy"] {
                if let Some(v) = health.get(key) {
                    out.insert(key.to_string(), safe_status_field(v));
                }
            }
            // Relay the sidecar's claude-cli identity (UA/version/framing).
            if let Some(id) = sidecar_identity() {
                out.insert("claudeVersion".to_string(), json!(id.version));
                out.insert("userAgent".to_string(), json!(id.user_agent));
                if let Some(framing) = id.system_framing {
                    out.insert("systemFraming".to_string(), json!(framing));
                }
            }
            (StatusCode::OK, Json(Value::Object(out))).into_response()
        }
        Err(e) => error_response(e.status, &e.message),
    }
}

async fn claude_login_start(State((state, client)): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(resp) = authorize_post(&state, &headers) {
        return resp;
    }
    if let Err(resp) = parse_body(&body) {
        return resp;
    }
    match client.login_start().await {
        Ok(v) => match v.get("url").and_then(Value::as_str).and_then(validate_oauth_url) {
            Some(url) => (StatusCode::OK, Json(json!({ "ok": true, "url": url }))).into_response(),
            None => error_response(StatusCode::BAD_GATEWAY, "claude sidecar returned an invalid sign-in URL"),
        },
        Err(e) => {
            if let Ok(st) = client.login_status().await {
                if st.get("active").and_then(Value::as_bool) == Some(true) {
                    if let Some(url) = st.get("url").and_then(Value::as_str).and_then(validate_oauth_url) {
                        return (StatusCode::OK, Json(json!({ "ok": true, "url": url }))).into_response();
                    }
                }
            }
            error_response(e.status, &e.message)
        }
    }
}

async fn claude_login_code(State((state, client)): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(resp) = authorize_post(&state, &headers) {
        return resp;
    }
    let value = match parse_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let code = value.get("code").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if code.is_empty() || code.chars().count() > MAX_CODE_LEN {
        return error_response(StatusCode::BAD_REQUEST, "sign-in code required");
    }
    let resp = match client.login_code(code).await {
        Ok(r) => r,
        Err(e) => {
            if e.message.trim().to_ascii_lowercase().starts_with("no active login") {
                return error_response(
                    e.status,
                    "Claude sign-in session is no longer active — click Connect Claude in browser again",
                );
            }
            return error_response(e.status, &e.message);
        }
    };
    // The sidecar verifies `claude auth status` before a 2xx /login/code, so a
    // success is confirmation unless the response explicitly says otherwise.
    let explicit_failure = resp.get("logged_in").and_then(Value::as_bool) == Some(false)
        || resp.get("loggedIn").and_then(Value::as_bool) == Some(false)
        || resp.get("ok").and_then(Value::as_bool) == Some(false);
    if explicit_failure {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "logged_in": false, "error": "Claude sign-in not confirmed yet" })),
        )
            .into_response();
    }
    let models = match client.healthz().await {
        Ok(h) => {
            remember_identity(&h);
            sidecar_models(&h)
        }
        Err(_) => DEFAULT_MODELS.iter().map(|s| s.to_string()).collect(),
    };
    if let Err((status, msg)) = persist_connection(&state, &client, &models) {
        return error_response(status, &msg);
    }
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "logged_in": true, "connection": CONN_ID, "models": models })),
    )
        .into_response()
}

async fn claude_login_abandon(State((state, client)): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(resp) = authorize_post(&state, &headers) {
        return resp;
    }
    if let Err(resp) = parse_body(&body) {
        return resp;
    }
    match client.login_abandon().await {
        Ok(_) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(e) => error_response(e.status, &e.message),
    }
}

pub fn routes(state: crate::AppState) -> Router {
    let client = SidecarClient::from_env();
    // Capture the claude-cli identity at startup, not only from the GUI
    // handlers, so relayed UA/framing are populated before the first turn.
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let c = client.clone();
        handle.spawn(async move {
            if let Ok(h) = c.healthz().await {
                remember_identity(&h);
            }
        });
    }
    router_with_client(state, client)
}

fn router_with_client(state: crate::AppState, client: SidecarClient) -> Router {
    Router::new()
        .route("/gui/claude-sidecar/status", get(claude_status))
        .route("/gui/claude-sidecar/login/start", post(claude_login_start))
        .route("/gui/claude-sidecar/login/code", post(claude_login_code))
        .route("/gui/claude-sidecar/login/abandon", post(claude_login_abandon))
        .with_state((state, Arc::new(client)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::{header, HeaderMap};
    use std::sync::Mutex;

    const SECRET: &str = "test-bridge-secret-0123456789";

    struct MockState {
        secret: String,
        logged_in: bool,
        start_url: String,
        start_redirect: Option<String>,
        start_conflict: bool,
        start_forbidden: bool,
        active_login_url: Option<String>,
        models: Vec<String>,
        records: Vec<(String, String, Option<String>)>,
    }

    impl MockState {
        fn new() -> Self {
            Self {
                secret: SECRET.to_string(),
                logged_in: false,
                start_url: "https://claude.ai/oauth/authorize?state=x".to_string(),
                start_redirect: None,
                start_conflict: false,
                start_forbidden: false,
                active_login_url: None,
                models: vec!["sonnet".to_string(), "opus".to_string(), "haiku".to_string()],
                records: Vec::new(),
            }
        }
    }

    type Shared = Arc<Mutex<MockState>>;

    fn record(st: &Shared, method: &str, path: &str, headers: &HeaderMap) {
        let got = headers
            .get("x-duskrouter-bridge-secret")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        st.lock().unwrap().records.push((method.to_string(), path.to_string(), got));
    }

    fn secret_ok(st: &Shared, headers: &HeaderMap) -> bool {
        let want = st.lock().unwrap().secret.clone();
        headers.get("x-duskrouter-bridge-secret").and_then(|v| v.to_str().ok()) == Some(want.as_str())
    }

    async fn mock_healthz(State(st): State<Shared>, headers: HeaderMap) -> Response {
        record(&st, "GET", "/healthz", &headers);
        let (logged_in, models) = {
            let g = st.lock().unwrap();
            (g.logged_in, g.models.clone())
        };
        Json(json!({
            "logged_in": logged_in,
            "auth_method": "oauth",
            "models": models,
            "limited": false,
            "claudeVersion": "2.1.354",
        }))
        .into_response()
    }

    async fn mock_login_start(State(st): State<Shared>, headers: HeaderMap) -> Response {
        record(&st, "POST", "/login/start", &headers);
        if !secret_ok(&st, &headers) {
            return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
        }
        let (redirect, url, conflict, forbidden) = {
            let g = st.lock().unwrap();
            (g.start_redirect.clone(), g.start_url.clone(), g.start_conflict, g.start_forbidden)
        };
        if forbidden {
            return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden"}))).into_response();
        }
        if conflict {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": {"message": "login already in progress", "type": "invalid_request_error"}})),
            )
                .into_response();
        }
        if let Some(loc) = redirect {
            return (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response();
        }
        Json(json!({"url": url})).into_response()
    }

    async fn mock_login_status(State(st): State<Shared>, headers: HeaderMap) -> Response {
        record(&st, "GET", "/login/status", &headers);
        if !secret_ok(&st, &headers) {
            return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
        }
        match st.lock().unwrap().active_login_url.clone() {
            Some(url) => Json(json!({"active": true, "url": url})).into_response(),
            None => Json(json!({"active": false})).into_response(),
        }
    }

    async fn mock_login_code(State(st): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
        record(&st, "POST", "/login/code", &headers);
        if !secret_ok(&st, &headers) {
            return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
        }
        let code = body.get("code").and_then(Value::as_str).unwrap_or("");
        if code == "good-code" {
            st.lock().unwrap().logged_in = true;
            Json(json!({"ok": true})).into_response()
        } else if code == "accepted-code" {
            Json(json!({"ok": true})).into_response()
        } else if code == "unconfirmed-code" {
            Json(json!({"logged_in": false})).into_response()
        } else if code == "ok-false-code" {
            Json(json!({"ok": false})).into_response()
        } else if code == "stale-code" {
            (
                StatusCode::CONFLICT,
                Json(json!({"error": {"message": "no active login", "type": "invalid_request_error"}})),
            )
                .into_response()
        } else if code == "stale-suffix-code" {
            (
                StatusCode::CONFLICT,
                Json(json!({"error": {"message": "No active login session found", "type": "invalid_request_error"}})),
            )
                .into_response()
        } else {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": "invalid code", "type": "invalid_request_error"}})),
            )
                .into_response()
        }
    }

    async fn mock_login_abandon(State(st): State<Shared>, headers: HeaderMap) -> Response {
        record(&st, "POST", "/login/abandon", &headers);
        if !secret_ok(&st, &headers) {
            return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
        }
        Json(json!({"ok": true})).into_response()
    }

    async fn mock_sink(State(st): State<Shared>, headers: HeaderMap) -> Response {
        record(&st, "GET", "/sink", &headers);
        Json(json!({"ok": true})).into_response()
    }

    async fn spawn_mock(mock: Shared) -> String {
        let app = Router::new()
            .route("/healthz", get(mock_healthz))
            .route("/login/start", post(mock_login_start))
            .route("/login/status", get(mock_login_status))
            .route("/login/code", post(mock_login_code))
            .route("/login/abandon", post(mock_login_abandon))
            .route("/sink", get(mock_sink))
            .with_state(mock);
        spawn_router(app).await
    }

    async fn spawn_router(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    struct Harness {
        dir: tempfile::TempDir,
        state: crate::AppState,
        sid: String,
        csrf: String,
        secret_file: PathBuf,
        mock: Shared,
        mock_base: String,
        app_base: String,
    }

    impl Harness {
        async fn new() -> Harness {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
            let svc = crate::auth::AuthService::open(dir.path().to_path_buf(), store).unwrap();
            let state = crate::AppState::new().with_auth_service(svc);
            let (sid, csrf) = state.auth_service().unwrap().create_session();
            let secret_file = dir.path().join("claude-bridge.secret");
            std::fs::write(&secret_file, format!("{SECRET}\n")).unwrap();
            let mock: Shared = Arc::new(Mutex::new(MockState::new()));
            let mock_base = spawn_mock(mock.clone()).await;
            let client = SidecarClient::for_test(mock_base.clone(), secret_file.clone());
            let app_base = spawn_router(router_with_client(state.clone(), client)).await;
            Harness { dir, state, sid, csrf, secret_file, mock, mock_base, app_base }
        }

        fn http(&self) -> reqwest::Client {
            reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap()
        }
    }

    fn records(mock: &Shared) -> Vec<(String, String, Option<String>)> {
        mock.lock().unwrap().records.clone()
    }

    #[tokio::test]
    async fn missing_or_invalid_session_is_401() {
        let h = Harness::new().await;
        let c = h.http();
        let r = c.get(format!("{}/gui/claude-sidecar/status", h.app_base)).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 401, "status without cookie");
        let r = c
            .get(format!("{}/gui/claude-sidecar/status", h.app_base))
            .header("cookie", "session=bogus")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 401, "status with bogus cookie");
        for p in ["/gui/claude-sidecar/login/start", "/gui/claude-sidecar/login/code", "/gui/claude-sidecar/login/abandon"] {
            let r = c.post(format!("{}{}", h.app_base, p)).body("{}").send().await.unwrap();
            assert_eq!(r.status().as_u16(), 401, "POST {p} without cookie");
        }
        // No auth service at all fails closed too.
        let none_state = crate::AppState::new();
        let base = spawn_router(router_with_client(
            none_state,
            SidecarClient::for_test(h.mock_base.clone(), h.secret_file.clone()),
        ))
        .await;
        let r = c
            .get(format!("{base}/gui/claude-sidecar/status"))
            .header("cookie", format!("session={}", h.sid))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 401, "no auth service must fail closed");
    }

    #[tokio::test]
    async fn non_admin_session_is_403_on_all_sidecar_routes() {
        let h = Harness::new().await;
        let c = h.http();
        let svc = h.state.auth_service().unwrap();
        svc.create_user("sam", "sam-password-123", "Chat").unwrap();
        let user = svc.verify_login_identity("sam", "sam-password-123").await.expect("user login");
        let (sid, csrf) = svc.create_session_for(&user);
        let cookie = format!("session={sid}");
        let origin = h.app_base.clone();
        let r = c.get(format!("{}/gui/claude-sidecar/status", h.app_base)).header("cookie", &cookie).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 403, "non-admin status must be 403");
        assert_eq!(r.json::<Value>().await.unwrap()["error"], json!("admin_required"));
        for p in ["/gui/claude-sidecar/login/start", "/gui/claude-sidecar/login/code", "/gui/claude-sidecar/login/abandon"] {
            let r = c
                .post(format!("{}{}", h.app_base, p))
                .header("cookie", &cookie)
                .header("x-csrf-token", &csrf)
                .header("origin", &origin)
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 403, "non-admin POST {p} must be 403");
        }
        assert!(records(&h.mock).is_empty(), "non-admin never reaches sidecar");
        // Admin session still works.
        let admin_cookie = format!("session={}", h.sid);
        let r = c.get(format!("{}/gui/claude-sidecar/status", h.app_base)).header("cookie", &admin_cookie).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 200, "admin status still works");
    }

    #[tokio::test]
    async fn csrf_and_origin_enforced_on_post() {
        let h = Harness::new().await;
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        for p in ["/gui/claude-sidecar/login/start", "/gui/claude-sidecar/login/code", "/gui/claude-sidecar/login/abandon"] {
            let r = c
                .post(format!("{}{}", h.app_base, p))
                .header("cookie", &cookie)
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 403, "POST {p} without CSRF");
            let r = c
                .post(format!("{}{}", h.app_base, p))
                .header("cookie", &cookie)
                .header("x-csrf-token", "wrong-token")
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 403, "POST {p} with wrong CSRF");
            let r = c
                .post(format!("{}{}", h.app_base, p))
                .header("cookie", &cookie)
                .header("x-csrf-token", &h.csrf)
                .header("origin", "https://evil.example")
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 403, "POST {p} with cross-site Origin");
            let r = c
                .post(format!("{}{}", h.app_base, p))
                .header("cookie", &cookie)
                .header("x-csrf-token", &h.csrf)
                .header("sec-fetch-site", "cross-site")
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 403, "POST {p} with Sec-Fetch-Site cross-site");
        }
        // Header token is the only accepted CSRF carrier for JSON posts; a body
        // field is not silently trusted when the header is absent.
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/start", h.app_base))
            .header("cookie", &cookie)
            .header("content-type", "application/json")
            .body(format!("{{\"_csrf\":\"{}\"}}", h.csrf))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 403, "body-only csrf must not pass without header");
        // No sidecar call should have happened for rejected posts.
        assert!(records(&h.mock).is_empty(), "rejected posts never reach sidecar");
    }

    #[tokio::test]
    async fn healthz_needs_no_secret_and_login_start_sends_secret_header() {
        let _guard = IDENTITY_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_identity_for_test();
        let h = Harness::new().await;
        let c = h.http();
        let cookie = format!("session={}", h.sid);

        let r = c
            .get(format!("{}/gui/claude-sidecar/status", h.app_base))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["logged_in"], json!(false), "healthz logged_in passed through: {body}");
        assert_eq!(body["models"], json!(["sonnet", "opus", "haiku"]), "healthz models passed through");
        assert_eq!(body["claudeVersion"], json!("2.1.354"), "sidecar claude-cli version relayed: {body}");
        assert_eq!(
            body["userAgent"],
            json!("claude-cli/2.1.354 (external, sdk-cli)"),
            "sidecar claude-cli UA relayed: {body}"
        );
        assert!(claude_cli_user_agent().starts_with("claude-cli/2.1.354"), "cached sidecar UA used");
        let recs = records(&h.mock);
        let hz = recs.iter().find(|r| r.1 == "/healthz").expect("healthz called");
        assert!(hz.2.is_none(), "healthz must not carry the bridge secret");

        let r = c
            .post(format!("{}/gui/claude-sidecar/login/start", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["url"], json!("https://claude.ai/oauth/authorize?state=x"));
        assert!(!body.to_string().contains(SECRET), "bridge secret never returned to browser");
        let recs = records(&h.mock);
        let start = recs.iter().find(|r| r.1 == "/login/start").expect("login/start called");
        assert_eq!(start.2.as_deref(), Some(SECRET), "login/start carries the bridge secret header");
    }

    #[tokio::test]
    async fn login_code_unconfirmed_does_not_persist() {
        let h = Harness::new().await;
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        for code in ["unconfirmed-code", "ok-false-code"] {
            let r = c
                .post(format!("{}/gui/claude-sidecar/login/code", h.app_base))
                .header("cookie", &cookie)
                .header("x-csrf-token", &h.csrf)
                .header("content-type", "application/json")
                .body(json!({"code": code}).to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 409, "unconfirmed login must not report success: {code}");
            let body: Value = r.json().await.unwrap();
            assert_eq!(body["logged_in"], json!(false), "logged_in stays false: {code}");
            assert!(!h.dir.path().join("config.json").exists(), "no config written when unconfirmed");
            let svc = h.state.auth_service().unwrap();
            assert_eq!(svc.provider_key("claude-sidecar"), None, "no key stored when unconfirmed");
        }

        let r = c
            .post(format!("{}/gui/claude-sidecar/login/code", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body(json!({"code": "bad-code"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 400, "sidecar rejected code passes as 400");
        let body: Value = r.json().await.unwrap();
        assert!(body["error"].as_str().unwrap_or("").contains("invalid code"), "safe sidecar error surfaced: {body}");
    }

    #[tokio::test]
    async fn login_code_accepted_with_stale_healthz_persists_and_status_reports_logged_in() {
        let h = Harness::new().await;
        assert!(!h.mock.lock().unwrap().logged_in, "mock healthz starts logged out");
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/code", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body(json!({"code": "accepted-code"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200, "sidecar 2xx code acceptance is confirmation");
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["logged_in"], json!(true));
        assert_eq!(body["connection"], json!("claude-sidecar"));
        assert_eq!(body["models"], json!(["sonnet", "opus", "haiku"]));

        let svc = h.state.auth_service().unwrap();
        assert_eq!(svc.provider_key("claude-sidecar").as_deref(), Some(SECRET), "provider key stored");
        let text = std::fs::read_to_string(h.dir.path().join("config.json")).expect("config saved");
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc.pointer("/duskrouter/connections/claude-sidecar/claudeSidecar"), Some(&json!(true)));

        // Mock /healthz still says logged_in:false, yet status reports connected.
        let r = c
            .get(format!("{}/gui/claude-sidecar/status", h.app_base))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["logged_in"], json!(true), "persisted connection makes status logged_in: {body}");
    }

    #[tokio::test]
    async fn login_code_sidecar_no_active_login_is_409_with_human_message() {
        let h = Harness::new().await;
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/code", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body(json!({"code": "stale-code"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 409, "sidecar 409 passes through as 409");
        let body: Value = r.json().await.unwrap();
        let err = body["error"].as_str().unwrap_or("");
        assert!(err.contains("Claude sign-in session"), "human message surfaced: {body}");
        assert!(!err.contains("claude sidecar error"), "not generic 502 text: {body}");
    }

    #[tokio::test]
    async fn login_code_sidecar_no_active_login_with_suffix_is_human_409() {
        let h = Harness::new().await;
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/code", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body(json!({"code": "stale-suffix-code"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 409, "sidecar 409 passes through as 409");
        let body: Value = r.json().await.unwrap();
        let err = body["error"].as_str().unwrap_or("");
        assert!(err.contains("Connect Claude in browser again"), "human message surfaced: {body}");
    }

    #[tokio::test]
    async fn login_code_key_store_failure_does_not_persist_connection_flag() {
        let h = Harness::new().await;
        // A malformed storage key makes the provider-key save fail after login.
        std::fs::write(h.dir.path().join("storage.key"), "not-a-valid-key").unwrap();
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/code", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body(json!({"code": "good-code"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 500, "key store failure surfaces as 500");
        assert!(!h.dir.path().join("config.json").exists(), "no connection flag persisted before key stored");
        assert_eq!(h.state.auth_service().unwrap().provider_key("claude-sidecar"), None, "no key stored");
    }

    #[tokio::test]
    async fn login_start_409_recovers_active_login_url() {
        let h = Harness::new().await;
        {
            let mut g = h.mock.lock().unwrap();
            g.start_conflict = true;
            g.active_login_url = Some("https://claude.ai/oauth/authorize?state=active1".to_string());
        }
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/start", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200, "active login recovered");
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["url"], json!("https://claude.ai/oauth/authorize?state=active1"));
        let recs = records(&h.mock);
        let st = recs.iter().find(|r| r.1 == "/login/status").expect("login/status called");
        assert_eq!(st.2.as_deref(), Some(SECRET), "login/status carries the bridge secret header");
    }

    #[tokio::test]
    async fn login_start_conflict_without_active_login_returns_error() {
        let h = Harness::new().await;
        h.mock.lock().unwrap().start_conflict = true;
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/start", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert!(!r.status().is_success(), "no active url -> error");
        let body: Value = r.json().await.unwrap();
        assert!(body["error"].as_str().unwrap_or("").contains("login already in progress"), "nested sidecar message surfaced: {body}");
    }

    #[tokio::test]
    async fn forbidden_from_sidecar_maps_to_generic_502() {
        let h = Harness::new().await;
        h.mock.lock().unwrap().start_forbidden = true;
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/start", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 502, "sidecar 403 is not a router session 403");
        let text = r.text().await.unwrap();
        assert!(!text.contains(SECRET), "no secret echoed: {text}");
    }

    #[tokio::test]
    async fn login_code_confirmed_persists_connection_key_and_url() {
        let h = Harness::new().await;
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/code", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body(json!({"code": "good-code"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["logged_in"], json!(true));
        assert_eq!(body["ok"], json!(true));
        assert!(!body.to_string().contains(SECRET), "bridge secret never returned to browser");

        let svc = h.state.auth_service().unwrap();
        assert_eq!(svc.provider_key("claude-sidecar").as_deref(), Some(SECRET), "bridge secret stored as connection key");

        // Sidecar models are seeded into the catalog so pickers/routers see them.
        let rows = svc.store().catalog_rows_for_conn("claude-sidecar").unwrap_or_default();
        let names: Vec<String> = rows.iter().map(|r| r.model.clone()).collect();
        assert_eq!(names, vec!["haiku", "opus", "sonnet"], "sidecar models seeded into catalog");
        assert!(rows.iter().all(|r| r.dialect.as_deref() == Some("anthropic")), "anthropic dialect rows");
        assert!(
            rows.iter().all(|r| {
                let caps: Value = r
                    .caps_extra_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or(Value::Null);
                caps["api"] == json!("messages") && caps["eligible"] == json!(true)
            }),
            "rows eligible on the messages api"
        );

        let text = std::fs::read_to_string(h.dir.path().join("config.json")).expect("config saved");
        let doc: Value = serde_json::from_str(&text).unwrap();
        let conn = doc.pointer("/duskrouter/connections/claude-sidecar").expect("connection persisted");
        assert_eq!(conn["claudeSidecar"], json!(true));
        assert_eq!(conn["type"], json!("anthropic"));
        assert_eq!(conn["baseUrl"], json!(h.mock_base.clone()));
        assert_eq!(conn["models"], json!(["sonnet", "opus", "haiku"]));

        // Round-trips through the config loader with the sidecar flag intact.
        let rt = crate::config_store::build_runtime(&text).expect("config still validates");
        assert_eq!(rt.merged.pointer("/duskrouter/connections/claude-sidecar/claudeSidecar"), Some(&json!(true)));
        let loaded = crate::config_store::load_dir(h.dir.path()).expect("config reloads");
        assert_eq!(loaded.merged.pointer("/duskrouter/connections/claude-sidecar/claudeSidecar"), Some(&json!(true)));
        assert_eq!(
            h.state.config_value().pointer("/duskrouter/connections/claude-sidecar/claudeSidecar"),
            Some(&json!(true)),
            "live config snapshot carries the new connection"
        );

        // Anthropic URL join: baseUrl must not include /v1 so the final URL is <base>/v1/messages.
        let joined = crate::upstream::chat_request_url(&h.mock_base, crate::upstream::Dialect::AnthropicMessages);
        assert_eq!(joined, format!("{}/v1/messages", h.mock_base.trim_end_matches('/')));
    }

    #[tokio::test]
    async fn healthz_models_override_defaults() {
        let h = Harness::new().await;
        h.mock.lock().unwrap().models = vec!["sonnet".to_string(), "haiku".to_string()];
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/code", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body(json!({"code": "good-code"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let text = std::fs::read_to_string(h.dir.path().join("config.json")).unwrap();
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc.pointer("/duskrouter/connections/claude-sidecar/models"), Some(&json!(["sonnet", "haiku"])));
    }

    #[tokio::test]
    async fn unsafe_oauth_urls_are_rejected() {
        let h = Harness::new().await;
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        for bad in ["javascript:alert(1)", "http://evil.test/oauth", "not a url"] {
            h.mock.lock().unwrap().start_url = bad.to_string();
            let r = c
                .post(format!("{}/gui/claude-sidecar/login/start", h.app_base))
                .header("cookie", &cookie)
                .header("x-csrf-token", &h.csrf)
                .header("content-type", "application/json")
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 502, "unsafe url rejected: {bad}");
            let text = r.text().await.unwrap();
            assert!(!text.contains("javascript"), "unsafe scheme never echoed: {text}");
            assert!(!text.contains("evil.test"), "unsafe host never echoed: {text}");
        }
    }

    #[tokio::test]
    async fn redirect_from_sidecar_is_not_followed() {
        let h = Harness::new().await;
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        h.mock.lock().unwrap().start_redirect = Some(format!("{}/sink", h.mock_base));
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/start", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 502, "redirect treated as upstream error");
        let recs = records(&h.mock);
        assert!(recs.iter().all(|r| r.1 != "/sink"), "redirect target was never requested: {recs:?}");
    }

    #[tokio::test]
    async fn abandon_posts_to_sidecar_with_secret() {
        let h = Harness::new().await;
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/abandon", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let recs = records(&h.mock);
        let ab = recs.iter().find(|r| r.1 == "/login/abandon").expect("abandon called");
        assert_eq!(ab.2.as_deref(), Some(SECRET), "abandon carries the bridge secret header");
    }

    #[tokio::test]
    async fn missing_secret_file_is_503_generic_but_healthz_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let svc = crate::auth::AuthService::open(dir.path().to_path_buf(), store).unwrap();
        let state = crate::AppState::new().with_auth_service(svc);
        let (sid, csrf) = state.auth_service().unwrap().create_session();
        let missing = dir.path().join("no-such-secret-file");
        let mock: Shared = Arc::new(Mutex::new(MockState::new()));
        let mock_base = spawn_mock(mock.clone()).await;
        let app_base = spawn_router(router_with_client(
            state,
            SidecarClient::for_test(mock_base, missing.clone()),
        ))
        .await;
        let c = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let cookie = format!("session={sid}");
        let r = c
            .get(format!("{app_base}/gui/claude-sidecar/status"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200, "healthz needs no secret");
        let r = c
            .post(format!("{app_base}/gui/claude-sidecar/login/start"))
            .header("cookie", &cookie)
            .header("x-csrf-token", &csrf)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 503, "missing bridge secret fails closed");
        let text = r.text().await.unwrap();
        assert!(text.contains("bridge secret unavailable"), "generic error: {text}");
        assert!(!text.contains("no-such-secret-file"), "no filesystem path leak: {text}");
        assert!(records(&mock).iter().all(|r| r.1 == "/healthz"), "non-healthz never called without secret");
    }

    #[tokio::test]
    async fn wrong_bridge_secret_maps_to_generic_502() {
        let h = Harness::new().await;
        h.mock.lock().unwrap().secret = "other-secret".to_string();
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        let r = c
            .post(format!("{}/gui/claude-sidecar/login/start", h.app_base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &h.csrf)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 502, "sidecar rejection is not a router session 401");
        let text = r.text().await.unwrap();
        assert!(!text.contains(SECRET) && !text.contains("other-secret"), "no secret echoed: {text}");
    }

    #[tokio::test]
    async fn empty_or_oversized_code_rejected_before_sidecar() {
        let h = Harness::new().await;
        let c = h.http();
        let cookie = format!("session={}", h.sid);
        for code in ["   ".to_string(), "x".repeat(513)] {
            let r = c
                .post(format!("{}/gui/claude-sidecar/login/code", h.app_base))
                .header("cookie", &cookie)
                .header("x-csrf-token", &h.csrf)
                .header("content-type", "application/json")
                .body(json!({"code": code}).to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 400, "bad code input rejected locally");
        }
        assert!(records(&h.mock).is_empty(), "sidecar never called for bad input");
    }

}
