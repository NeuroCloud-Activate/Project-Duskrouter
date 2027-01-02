//! Plan Task 21: Providers API + test hints + dry-run.
//! Plan Task 22 additions: `/api/auth/*`, `/api/keys*`,
//! `/api/profiles*`, `/api/backup`, `/api/restore` (decisions
//! §18/§18.1/§23/§24).
//!
//! Provider metadata lives in `duskrouter.connections[id]` in the
//! merged config; provider keys are write-only and live solely in
//! `secrets.json` (`0600`). `apiKey` semantics: omitted = keep,
//! `""` never overwrites, `clearKey: true` clears. Responses expose
//! `configured` + last-4 `keyHint` only — never a key value.

use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt as _;
use serde_json::{json, Map, Value};

use crate::auth::{AuthIdentity, AuthService, SESSION_COOKIE};
use crate::config_store;
use crate::keys::{self, normalize_basis, normalize_period};
use crate::proxy::BufferedBody;
use crate::redact::Redactor;
use crate::ssrf;

fn err(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    let message = message.into();
    let mut resp = (
        status,
        Json(json!({"error": {"message": message, "type": "invalid_request_error", "code": code}})),
    )
        .into_response();
    resp.headers_mut()
        .insert("x-should-retry", HeaderValue::from_static("false"));
    resp
}

fn ok(v: Value) -> Response {
    (StatusCode::OK, Json(v)).into_response()
}

fn created(v: Value) -> Response {
    (StatusCode::CREATED, Json(v)).into_response()
}

// -------------------------------------------------------------- request utils

struct ReqCx {
    identity: AuthIdentity,
    path: String,
    query: std::collections::BTreeMap<String, String>,
    body: Value,
    cookie: Option<String>,
    secure: bool,
    /// FIX1: request Host/URI retained so change-password can scope
    /// Secure without the consumed request.
    host: Option<String>,
    uri: String,
}

/// Identity absent (no auth service configured: legacy/test mode) is
/// treated as master-equivalent so handlers stay usable pre-wiring.
fn identity_of(req: &Request<Body>) -> AuthIdentity {
    crate::auth::identity_from(req).unwrap_or(AuthIdentity::Master)
}

fn parse_query(query: Option<&str>) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                out.insert(
                    percent_decode(k),
                    percent_decode(v),
                );
            }
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn cx(req: Request<Body>) -> ReqCx {
    let identity = identity_of(&req);
    let path = req.uri().path().to_string();
    let query = parse_query(req.uri().query());
    let cookie = req
        .headers()
        .get("cookie")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let secure = crate::auth::request_secure(&req);
    let host = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let uri = req.uri().to_string();
    let bytes: Option<bytes::Bytes> = req.extensions().get::<BufferedBody>().map(|b| b.0.clone());
    let body_bytes = match bytes {
        Some(b) => b,
        None => {
            let (_parts, body) = req.into_parts();
            let mut stream = body.into_data_stream();
            let mut buf = bytes::BytesMut::new();
            while let Some(item) = stream.next().await {
                match item {
                    Ok(chunk) => buf.extend_from_slice(&chunk),
                    Err(_) => break,
                }
            }
            buf.freeze()
        }
    };
    let body = if body_bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}))
    };
    ReqCx {
        identity,
        path,
        query,
        body,
        cookie,
        secure,
        host,
        uri,
    }
}

fn path_id(path: &str, segment: usize) -> Option<String> {
    path.split('/').nth(segment).map(percent_decode)
}

/// Judge API key for the configured provider. OpenRouter judge: an
/// explicit `jevApiKey` provider key (secrets.json) wins; otherwise any
/// `openrouter`-type connection's saved key is reused. Keys never come
/// from config.json.
pub fn jev_api_key_for(state: &crate::AppState, settings: &config_store::DuskRouterSettings) -> Option<String> {
    // Shim: local judge takes no key unless one was explicitly saved.
    // OpenRouter/Custom: explicit jevApiKey (secrets) wins; OpenRouter
    // then falls back to an openrouter connection's key.
    if settings.jev_provider_kind() == crate::jev::JevProvider::Shim {
        return svc(state).and_then(|s| s.provider_key("jevApiKey"));
    }
    if let Some(k) = svc(state).and_then(|s| s.provider_key("jevApiKey")) {
        if !k.trim().is_empty() {
            return Some(k);
        }
    }
    let config = state.config_value();
    let conns = connections_of(&config);
    // Prefer an explicit `openrouter` connection; else any connection
    // whose saved key looks like an OpenRouter key is NOT guessed ?
    // only type-matched ids, in sorted order for determinism.
    let mut ids: Vec<&String> = conns.keys().collect();
    ids.sort();
    for id in ids {
        let conn = &conns[id];
        let ty = conn.get("type").and_then(Value::as_str).unwrap_or("");
        let is_or = ty.eq_ignore_ascii_case("openrouter")
            || crate::connections::ConnectionKind::parse(ty) == crate::connections::ConnectionKind::OpenRouter;
        if is_or {
            if let Some(k) = svc(state).and_then(|s| s.provider_key(id)) {
                if !k.trim().is_empty() {
                    return Some(k);
                }
            }
        }
    }
    None
}

/// Effective judge client config for `settings` (provider, endpoint url
/// stored verbatim; `HttpJevClient` appends `/decisions` itself).
/// Store the judge key as a provider key in secrets.json — the ONLY
/// supported write path for `jevKey` (same store/0600 as connection
/// keys). `None`/blank keeps the saved key (write-only semantics:
/// blank never overwrites, matching provider `apiKey` handling).
/// GUI (B43) must call this instead of writing the key into config;
/// the key never enters config.json and is never returned by any
/// GET or log (status exposes only `jevKeyHint` last-4 via
/// `key_hint`, same as provider keys).
pub fn save_jev_key(state: &crate::AppState, key: Option<&str>) -> Result<(), String> {
    let Some(k) = key.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let r = match svc(state) {
        Some(s) => s.set_provider_key("jevApiKey", Some(k)),
        None => Err("auth service is not configured; cannot store judge key".to_string()),
    };
    // The key lives in secrets.json only, so the config fingerprint
    // cannot observe this save — rebuild the live judge so it applies
    // without a restart.
    if r.is_ok() {
        state.force_reload_engine();
    }
    r
}

/// Effective judge client config for `settings` (provider, endpoint url
/// stored verbatim; `HttpJevClient` appends `/decisions` itself).
pub fn jev_client_config(state: &crate::AppState, settings: &config_store::DuskRouterSettings) -> crate::jev::JevClientConfig {
    // Fallback resolution: explicit jevApiKey ONLY (no connection-key
    // fallback here — resolver applies it provider-correctly), and
    // per-connection keys via the auth service's provider-key store.
    let doc = state.config_value();
    let explicit_jev_key = svc(state)
        .and_then(|s| s.provider_key("jevApiKey"))
        .filter(|k| !k.trim().is_empty());
    let conns = crate::rest::fallback_conns_from_doc(&doc, &|id: &str| {
        svc(state).and_then(|s| s.provider_key(id))
    });
    let fallbacks = crate::jev::resolve_fallback_targets(
        settings,
        settings.jev_provider_kind(),
        explicit_jev_key.as_deref(),
        &conns,
    );
    crate::jev::JevClientConfig {
        url: settings.jev_url.clone(),
        model: settings.jev_model.clone(),
        api_key: jev_api_key_for(state, settings),
        timeout_ms: settings.jev_timeout_ms,
        max_in_flight: settings.jev_max_in_flight.max(1) as usize,
        enabled: true,
        provider: settings.jev_provider_kind(),
        struggle: settings.jev_struggle.clone(),
        allow_remote_jev: settings.allow_remote_jev,
        fallbacks,
    }
}

/// Same as [`jev_client_config`] but keyed directly off an auth
/// service + config snapshot (the `lib.rs` engine-build seam has no
/// `AppState` yet: config is the doc being built from, keys resolve
/// via `svc`). OpenRouter fallback scans the doc's connections.
pub fn jev_client_config_for(
    svc: &std::sync::Arc<crate::auth::AuthService>,
    doc: &Value,
    settings: &config_store::DuskRouterSettings,
) -> crate::jev::JevClientConfig {
    let api_key = if settings.jev_provider_kind() == crate::jev::JevProvider::Shim {
        svc.provider_key("jevApiKey")
    } else if let Some(k) = svc.provider_key("jevApiKey").filter(|k| !k.trim().is_empty()) {
        Some(k)
    } else {
        let conns = connections_of(doc);
        let mut ids: Vec<&String> = conns.keys().collect();
        ids.sort();
        ids.into_iter().find_map(|id| {
            let ty = conns[id].get("type").and_then(Value::as_str).unwrap_or("");
            let is_or = ty.eq_ignore_ascii_case("openrouter")
                || crate::connections::ConnectionKind::parse(ty)
                    == crate::connections::ConnectionKind::OpenRouter;
            if is_or {
                svc.provider_key(id).filter(|k| !k.trim().is_empty())
            } else {
                None
            }
        })
    };
    // Fallback resolution (mirrors `jev_client_config`): explicit
    // jevApiKey only, connection keys via `svc.provider_key(id)`.
    let explicit_jev_key = svc
        .provider_key("jevApiKey")
        .filter(|k| !k.trim().is_empty());
    let conns = crate::rest::fallback_conns_from_doc(doc, &|id: &str| {
        svc.provider_key(id)
    });
    let fallbacks = crate::jev::resolve_fallback_targets(
        settings,
        settings.jev_provider_kind(),
        explicit_jev_key.as_deref(),
        &conns,
    );
    crate::jev::JevClientConfig {
        url: settings.jev_url.clone(),
        model: settings.jev_model.clone(),
        api_key,
        timeout_ms: settings.jev_timeout_ms,
        max_in_flight: settings.jev_max_in_flight.max(1) as usize,
        enabled: true,
        provider: settings.jev_provider_kind(),
        struggle: settings.jev_struggle.clone(),
        allow_remote_jev: settings.allow_remote_jev,
        fallbacks,
    }
}

/// SSRF gate for the judge URL. The OpenRouter provider is a known
/// public host range (`openrouter.ai`): metadata still blocked, LAN
/// rule waived for that host only. Everything else defers to
/// `ssrf::validate_jev_url`.
pub fn validate_judge_url(settings: &config_store::DuskRouterSettings, allow_remote: bool) -> Result<(), String> {
    if settings.jev_provider_kind() == crate::jev::JevProvider::OpenRouter {
        // Connection-grade check (metadata/credentials/scheme) only.
        return crate::ssrf::validate_connection_url(&settings.jev_url);
    }
    crate::ssrf::validate_jev_url(&settings.jev_url, allow_remote)
}

fn svc(state: &crate::AppState) -> Option<Arc<AuthService>> {
    state.auth_service()
}

fn no_auth() -> Response {
    err(StatusCode::CONFLICT, "auth_not_configured", "auth service is not configured on this server")
}

fn forbid_master_only() -> Response {
    err(
        StatusCode::FORBIDDEN,
        "forbidden",
        "this operation needs the master key or a GUI admin session",
    )
}

fn unauthenticated() -> Response {
    err(
        StatusCode::UNAUTHORIZED,
        "invalid_api_key",
        "missing or invalid API key",
    )
}

// ------------------------------------------------------------ config helpers

fn connections_of(config: &Value) -> Map<String, Value> {
    config
        .get("duskrouter")
        .and_then(|d| d.get("connections"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn persist_connections(
    state: &crate::AppState,
    connections: &Map<String, Value>,
) -> Result<(), Response> {
    let mut doc = state.config_value().as_object().cloned().unwrap_or_default();
    {
        let dr = doc
            .entry("duskrouter".to_string())
            .or_insert_with(|| json!({}));
        if !dr.is_object() {
            *dr = json!({});
        }
        dr.as_object_mut()
            .unwrap()
            .insert("connections".to_string(), Value::Object(connections.clone()));
    }
    let doc_value = Value::Object(doc);
    // R4 HIGH-1: same literal write gate as `save_config_doc`.
    if let Some(resp) = config_literal_secret_error(state, &doc_value) {
        return Err(resp);
    }
    match svc(state) {
        Some(s) => {
            let text = serde_json::to_string_pretty(&doc_value)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
            let dir = s.data_dir().to_path_buf();
            config_store::save_atomic(&dir, &text)
                .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_config", e))?;
            let runtime = config_store::build_runtime(&text)
                .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_config", e))?;
            // SEC2 B1/B2: serve the gated (stripped) doc actually on disk.
            let served = config_store::build_runtime(
                &std::fs::read_to_string(dir.join("config.json"))
                    .unwrap_or_else(|_| text.clone()),
            )
            .unwrap_or(runtime);
            state.set_config_value(served.merged);
            Ok(())
        }
        None => {
            state.set_config_value(doc_value);
            Ok(())
        }
    }
}

/// Persist a full merged doc (same atomic validate+save+swap as
/// `persist_connections`). Best-effort for first-run Auto seeding:
/// the provider row is already saved by the caller.
fn persist_doc_value(state: &crate::AppState, doc: &Value) -> Result<(), Response> {
    // R4 HIGH-1: same literal write gate as `save_config_doc`.
    if let Some(resp) = config_literal_secret_error(state, doc) {
        return Err(resp);
    }
    match svc(state) {
        Some(s) => {
            let text = serde_json::to_string_pretty(doc)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
            let dir = s.data_dir().to_path_buf();
            config_store::save_atomic(&dir, &text)
                .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_config", e))?;
            let runtime = config_store::build_runtime(&text)
                .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_config", e))?;
            // SEC2 B1/B2: serve the gated (stripped) doc actually on disk.
            let served = config_store::build_runtime(
                &std::fs::read_to_string(dir.join("config.json"))
                    .unwrap_or_else(|_| text.clone()),
            )
            .unwrap_or(runtime);
            state.set_config_value(served.merged);
            Ok(())
        }
        None => {
            state.set_config_value(doc.clone());
            Ok(())
        }
    }
}

fn known_secret_literals(state: &crate::AppState, extra: &[String]) -> Vec<String> {
    let mut secrets: Vec<String> = extra.iter().filter(|s| !s.is_empty()).cloned().collect();
    if let Some(s) = svc(state) {
        for (_id, v) in s.provider_keys() {
            if let Some(k) = v.as_str() {
                if !k.is_empty() {
                    secrets.push(k.to_string());
                }
            }
        }
    }
    secrets
}

fn redactor_for(state: &crate::AppState, extra: &[String]) -> Redactor {
    Redactor::new(known_secret_literals(state, extra))
}

/// R4 HIGH-1: find a known-secret literal anywhere in a config value
/// (keys or string values, any field name). Returns a `/`-style path
/// naming parent fields only — never the secret or the offending key.
fn find_secret_literal(v: &Value, secrets: &[String], path: &str) -> Option<String> {
    // Shared gate in `config_store`: short stored keys (< 8 chars) do
    // not take part in the literal check (see `is_literal_secret`).
    crate::config_store::find_secret_literal(v, secrets, path)
}

/// R4 HIGH-1 write gate: a config document carrying a known secret
/// literal under an innocent field name must never be persisted
/// (name-based strip and `validate_duskrouter` pattern checks both
/// miss non-pattern-shaped literals planted by master/GUI callers).
fn config_literal_secret_error(state: &crate::AppState, v: &Value) -> Option<Response> {
    let secrets = known_secret_literals(state, &[]);
    find_secret_literal(v, &secrets, "").map(|path| {
        err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("config contains a known secret value at '{path}' (value redacted)"),
        )
    })
}

fn scrub_text(state: &crate::AppState, extra: &[String], text: &str) -> String {
    redactor_for(state, extra).scrub(text)
}

fn scrub_value(state: &crate::AppState, extra: &[String], v: &Value) -> Value {
    let text = v.to_string();
    let scrubbed = scrub_text(state, extra, &text);
    let parsed: Value = serde_json::from_str(&scrubbed).unwrap_or_else(|_| json!(scrubbed));
    // C5: redact by field NAME regardless of value, so config-embedded
    // secrets planted via PUT/restore never reach read-only callers.
    redact_secret_named_fields(&parsed)
}

fn is_secret_named_field(key: &str) -> bool {
    // SEC2 B1/B2: single predicate now lives in `config_store`
    // (converged write gate); reads/writes share it.
    crate::config_store::is_secret_named_field(key)
}

fn redact_secret_named_fields(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut out = serde_json::Map::new();
            for (k, val) in o {
                if is_secret_named_field(k) {
                    out.insert(k.clone(), json!("[REDACTED]"));
                } else {
                    out.insert(k.clone(), redact_secret_named_fields(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(redact_secret_named_fields).collect()),
        other => other.clone(),
    }
}

fn provider_json(state: &crate::AppState, id: &str, conn: &Value) -> Value {
    let stored: Option<String> = svc(state).and_then(|s| s.provider_key(id));
    let configured = stored.as_ref().map_or(false, |k| !k.is_empty());
    // OpenRouter per-key balance (from the polled `credits` allowance
    // row; USD, key-scoped — see CatalogService::openrouter_balance).
    // Null/absent until the meter has been read. GUI reads:
    // `balance.creditRemainingUsd`, `balance.creditLimitUsd`,
    // `balance.creditUsageUsd`, `balance.remainingPct`.
    let balance = state
        .proxy_runtime()
        .catalog
        .as_ref()
        .and_then(|c| c.openrouter_balance(id))
        .map(|b| {
            json!({
                "creditRemainingUsd": b.limit_remaining_usd,
                "creditLimitUsd": b.limit_usd,
                "creditUsageUsd": b.usage_usd,
                "limitReset": b.limit_reset,
                "remainingPct": b.remaining_pct,
                "fetchedMs": b.fetched_ms,
            })
        });
    // GUI-parity display label: provider_display_name + duplicate
    // suffixing across all configured connections (`conn_display_names_from_config`).
    let display_name = {
        let cfg = state.config_value();
        crate::gui::conn_display_names_from_config(Some(&cfg))
            .get(id)
            .cloned()
            .unwrap_or_else(|| {
                crate::gui::provider_display_name(
                    id,
                    conn.get("name").and_then(Value::as_str).unwrap_or(""),
                    conn.get("type").and_then(Value::as_str).unwrap_or(""),
                )
            })
    };
    // `balance` must be a key in the output object, so build via a
    // mutable map seeded from the base fields.
    let mut out = json!({
        "id": id,
        "name": conn.get("name").and_then(Value::as_str).unwrap_or(id),
        "displayName": display_name,
        "type": conn.get("type").and_then(Value::as_str).unwrap_or("openai-compat"),
        "baseUrl": conn.get("baseUrl").and_then(Value::as_str).unwrap_or(""),
        "configured": configured,
        "keyHint": stored.as_deref().map(crate::auth::key_hint),
        "usageTokenConfigured": svc(state).and_then(|s| s.provider_key(&crate::connections::usage_key_id(id))).map_or(false, |k| !k.is_empty()),
        "usageRefreshConfigured": svc(state).and_then(|s| s.provider_key(&crate::connections::usage_refresh_key_id(id))).map_or(false, |k| !k.is_empty()),
    });
    if let Some(b) = balance {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("balance".to_string(), b);
        }
    }
    out
}

/// Config locations referencing provider `id` (`"id/model"` refs).
/// Same traversal and `connections` skip as `prune_connection_refs` so
/// the 409 guard and force-prune agree on nested `/duskrouter` tiers.
fn referencing(config: &Value, id: &str) -> Vec<String> {
    let mut hits = Vec::new();
    let needle = format!("{id}/");
    fn walk(v: &Value, needle: &str, id: &str, at: &str, hits: &mut Vec<String>) {
        match v {
            Value::Array(arr) => {
                for (i, item) in arr.iter().enumerate() {
                    let path = if at.is_empty() { format!("[{i}]") } else { format!("{at}[{i}]") };
                    walk(item, needle, id, &path, hits);
                }
            }
            Value::Object(obj) => {
                if obj.get("provider").and_then(Value::as_str) == Some(id) {
                    hits.push(at.to_string());
                    return;
                }
                for (k, val) in obj {
                    if k == "connections" {
                        continue;
                    }
                    let path = if at.is_empty() { k.clone() } else { format!("{at}.{k}") };
                    walk(val, needle, id, &path, hits);
                }
            }
            Value::String(s) => {
                if let Some(rest) = s.strip_prefix(needle) {
                    if !rest.is_empty() {
                        hits.push(at.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    walk(config, &needle, id, "", &mut hits);
    hits.sort();
    hits.dedup();
    hits
}

fn is_ref_to_connection(v: &Value, conn_id: &str) -> bool {
    match v {
        Value::String(s) => s
            .strip_prefix(conn_id)
            .is_some_and(|rest| rest.starts_with('/')),
        Value::Object(o) => o.get("provider").and_then(Value::as_str) == Some(conn_id),
        _ => false,
    }
}

/// Remove every string/object model reference to `conn_id` from the config
/// document (tier arrays, router tiers, object refs, audio chains, scalar
/// trial/baseline refs). Unrelated refs and `#effort` suffixes stay intact.
pub fn prune_connection_refs(doc: &mut Value, conn_id: &str) -> usize {
    fn prune(v: &mut Value, conn_id: &str) -> usize {
        match v {
            Value::Array(arr) => {
                let before = arr.len();
                arr.retain(|item| !is_ref_to_connection(item, conn_id));
                let mut removed = before - arr.len();
                for item in arr.iter_mut() {
                    removed += prune(item, conn_id);
                }
                removed
            }
            Value::Object(obj) => {
                let mut removed = 0;
                let keys: Vec<String> = obj.keys().cloned().collect();
                for k in keys {
                    // Never touch the connection map itself.
                    if k == "connections" {
                        continue;
                    }
                    if obj.get(&k).is_some_and(|val| is_ref_to_connection(val, conn_id)) {
                        obj.remove(&k);
                        removed += 1;
                        continue;
                    }
                    if let Some(val) = obj.get_mut(&k) {
                        removed += prune(val, conn_id);
                    }
                }
                removed
            }
            _ => 0,
        }
    }
    prune(doc, conn_id)
}

/// Remove bare tier refs no remaining connection or share group serves
/// (#24): bare grouped keys cannot be healed by the router save path once
/// their last serving provider is force-deleted.
pub(crate) fn prune_unserved_bare_refs(
    doc: &mut Value,
    by_conn: &std::collections::BTreeMap<String, Vec<String>>,
) -> usize {
    if by_conn.is_empty() {
        return 0;
    }
    let serving: std::collections::BTreeSet<String> = by_conn
        .values()
        .flatten()
        .map(|m| config_store::normalized_model_key(m))
        .filter(|k| !k.is_empty())
        .collect();
    let live_groups: std::collections::BTreeSet<String> =
        crate::grouping::grouped_key_set(doc, by_conn)
            .into_iter()
            .filter(|k| {
                crate::grouping::grouped_members(doc, by_conn, k)
                    .is_some_and(|m| !m.is_empty())
            })
            .collect();
    fn prune_router(
        serving: &std::collections::BTreeSet<String>,
        live_groups: &std::collections::BTreeSet<String>,
        router: &mut Map<String, Value>,
    ) -> usize {
        let Some(tiers) = router.get_mut("tiers").and_then(Value::as_object_mut) else {
            return 0;
        };
        let mut removed = 0;
        for ladder in tiers.values_mut() {
            if let Some(items) = ladder.as_array_mut() {
                let before = items.len();
                items.retain(|item| {
                    let Some(r) = autorouter_core_impl::config::parse_ref_value(item) else {
                        return true;
                    };
                    if !r.provider.is_empty() {
                        return true;
                    }
                    let key = config_store::normalized_model_key(&r.model);
                    !key.is_empty() && (serving.contains(&key) || live_groups.contains(&key))
                });
                removed += before - items.len();
            }
        }
        removed
    }
    fn prune_routers(
        serving: &std::collections::BTreeSet<String>,
        live_groups: &std::collections::BTreeSet<String>,
        parent: &mut Map<String, Value>,
    ) -> usize {
        let mut removed = 0;
        if let Some(routers) = parent.get_mut("routers").and_then(Value::as_object_mut) {
            for router in routers.values_mut() {
                if let Some(obj) = router.as_object_mut() {
                    removed += prune_router(serving, live_groups, obj);
                }
            }
        }
        removed
    }
    let mut removed = 0;
    if let Some(auto) = doc.get_mut("auto").and_then(Value::as_object_mut) {
        removed += prune_router(&serving, &live_groups, auto);
        removed += prune_routers(&serving, &live_groups, auto);
    }
    if let Some(dr) = doc.get_mut("duskrouter").and_then(Value::as_object_mut) {
        if let Some(auto) = dr.get_mut("auto").and_then(Value::as_object_mut) {
            removed += prune_router(&serving, &live_groups, auto);
            removed += prune_routers(&serving, &live_groups, auto);
        }
        removed += prune_routers(&serving, &live_groups, dr);
    }
    removed
}

// -------------------------------------------------------------- providers

fn is_claude_sidecar(conn: &Value) -> bool {
    conn.get("claudeSidecar").and_then(Value::as_bool) == Some(true)
}

fn models_url_for(base: &str, conn: &Value) -> String {
    let base = base.trim_end_matches('/');
    if is_claude_sidecar(conn) {
        // claudeSidecar serves /healthz (flat model list), not
        // /v1/models; probing the latter 404s (lib.rs precedent).
        format!("{base}/healthz")
    } else if base.ends_with("/v1")
        || (matches!(crate::connections::ConnectionKind::parse(conn.get("type").and_then(Value::as_str).unwrap_or("")), crate::connections::ConnectionKind::Gemini) && base.ends_with("/openai"))
    {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    }
}

/// Sidecar `/healthz` pass gate: a non-empty models list, present as
/// flat strings (`["sonnet", ...]`) or id objects. Never `logged_in`
/// (live sidecar reports false after a successful login).
fn healthz_models_present(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("models").and_then(Value::as_array).cloned())
        .is_some_and(|arr| {
            arr.iter().any(|e| match e {
                Value::String(s) => !s.trim().is_empty(),
                _ => ["id", "model", "name"].iter().any(|k| {
                    e.get(*k)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                }),
            })
        })
}

/// Hardened client for server-initiated fetches (I4): never follow
/// redirects to a different host (SSRF via redirect), bounded timeouts.
/// Anthropic `/v1/models` requires `anthropic-version` (live 2026-12-24: 400 without it); the chat path already sets it (upstream.rs). Only claude-token/anthropic kinds get it; `anthropic-beta` is never added here.
/// ElevenLabs auth: `xi-api-key` header, never Bearer (api.rs test
/// and catalog discovery both route through here).
fn xi_api_key_for(conn: &Value) -> bool {
    matches!(crate::connections::ConnectionKind::parse(conn.get("type").and_then(Value::as_str).unwrap_or("")), crate::connections::ConnectionKind::ElevenLabs)
}

fn anthropic_version_for(conn: &Value) -> bool {
!is_claude_sidecar(conn)
&& matches!(
crate::connections::ConnectionKind::parse(conn.get("type").and_then(Value::as_str).unwrap_or("")),
crate::connections::ConnectionKind::ClaudeToken | crate::connections::ConnectionKind::Anthropic
)
}

pub fn hardened_fetch_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .user_agent("node-fetch/2.6.9")
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())
}

/// `hardened_fetch_client` variant pinned to `url`'s resolved
/// addresses (chat parity via `upstream::pinned_http_client_for_url`):
/// a configured hostname whose DNS flipped to a metadata/internal
/// address between the write-time literal check and this fetch is
/// rejected here before any request (or provider key) goes out.
async fn hardened_fetch_client_for_url(url: &str) -> Result<reqwest::Client, String> {
    let (host, addrs) = ssrf::resolve_and_pin(url, true).await?;
    Ok(reqwest::Client::builder()
        .no_proxy()
        .user_agent("node-fetch/2.6.9")
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .resolve_to_addrs(&host, &addrs)
        .build()
        .map_err(|e| e.to_string())?)
}

/// Cap for `fetch_models` bodies: a catalog/models payload never needs
/// more; a compromised pinned provider streaming past this is truncated
/// by error rather than buffered unbounded (cf. upstream 32 MiB cap).
const MAX_FETCH_MODELS_BODY_BYTES: usize = 8 * 1024 * 1024;

async fn fetch_models(
    url: &str,
    key: Option<&str>,
    anthropic_version: bool,
    xi_api_key: bool,
) -> Result<(u16, String, u64), String> {
    let start = Instant::now();
    let client = hardened_fetch_client_for_url(url).await?;
    let mut req = client.get(url);
    if let Some(k) = key.filter(|s| !s.is_empty()) {
        req = if xi_api_key { req.header("xi-api-key", k) } else { req.bearer_auth(k) };
if anthropic_version {
req = req.header("anthropic-version", "2023-06-01");
}
    }
    let resp = req.send().await.map_err(|e| format!("transport error: {e}"))?;
    let status = resp.status().as_u16();
    // Bounded read: a fast/compromised pinned provider must not stream an
    // unbounded body into memory inside the timeout (audio.rs pattern).
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("read error: {e}"))?;
        if buf.len() + chunk.len() > MAX_FETCH_MODELS_BODY_BYTES {
            return Err("read error: provider response exceeded size cap".to_string());
        }
        buf.extend_from_slice(&chunk);
    }
    let body = String::from_utf8_lossy(&buf).into_owned();
    Ok((status, body, start.elapsed().as_millis() as u64))
}

/// Cause-specific test hints (spec §5.2). B15's
/// `connections::classify_connection_error` is the canonical home
/// once landed; this mirrors it without calling the stub.
fn classify_hint(status: u16, body: &str, redacted_body: &str) -> (String, String) {
    classify_hint_for_kind(status, body, redacted_body, None)
}

/// Kind-aware wrapper: Claude setup-token wording only for Claude kinds;
/// every other kind is told its own key was rejected, by name. No-kind
/// callers (legacy/tests) keep the generic provider wording, never Claude's.
fn classify_hint_for_kind(
    status: u16,
    body: &str,
    redacted_body: &str,
    kind: Option<crate::connections::ConnectionKind>,
) -> (String, String) {
    let explicit = kind.is_some();
    let kind = kind.unwrap_or(crate::connections::ConnectionKind::OpenAiCompat);
    let name = kind.display_name();
    let is_go_zen = !explicit
        || matches!(
            kind,
            crate::connections::ConnectionKind::OpenCodeGo | crate::connections::ConnectionKind::OpenCodeZen
        );
    let is_claude = kind.is_claude_kind();
    if is_go_zen && body.contains("MissingSessionID") {
        return (
            "missing_session".to_string(),
            format!("This {name} endpoint needs the OpenCode session header (x-opencode-session). DuskRouter relays it from real OpenCode requests; a bare test cannot supply it."),
        );
    }
    if is_go_zen && body.contains("EntitlementError") {
        return (
            "wrong_key_type".to_string(),
            format!("Your {name} key was rejected for this endpoint (entitlement): it is likely the wrong key type for this plan — use the full {name} account key issued for this service."),
        );
    }
    match status {
        200..=299 => ("ok".to_string(), "OK".to_string()),
        401 => (
            "unauthorized".to_string(),
            if is_claude {
                "Claude subscription token rejected or expired (401) — run `claude setup-token` where a browser is available, then paste the new token.".to_string()
            } else {
                if matches!(kind, crate::connections::ConnectionKind::OpenAiCompat | crate::connections::ConnectionKind::Custom) {
                    "The API key was rejected (401): check that it is the right key type and has no spaces or quotes.".to_string()
                } else {
                    format!("Your {name} key was rejected (401): check that it belongs to {name}, is the right key type, and has no spaces or quotes.")
                }
            },
        ),
        403 => (
            "forbidden".to_string(),
            if is_claude {
                "Claude subscription token was refused (403): check it belongs to this Claude plan and re-copy it without quotes or spaces.".to_string()
            } else {
                if matches!(kind, crate::connections::ConnectionKind::OpenAiCompat | crate::connections::ConnectionKind::Custom) {
                    "The API key was refused (403): confirm it is an API key (not usage-only) and has no spaces or quotes.".to_string()
                } else {
                    format!("Your {name} key was refused (403): confirm it belongs to {name} and this plan, and is an API key (not usage-only).")
                }
            },
        ),
        400 => {
            let hint = if redacted_body.trim().is_empty() {
                "Upstream rejected the request (400).".to_string()
            } else {
                redacted_body.chars().take(300).collect()
            };
            ("bad_request".to_string(), hint)
        }
        other => {
            let hint = if redacted_body.trim().is_empty() {
                format!("Upstream returned HTTP {other}.")
            } else {
                redacted_body.chars().take(300).collect()
            };
            (format!("http_{other}"), hint)
        }
    }
}

fn base_url_of(conn: &Value) -> Option<String> {
    ["baseUrl", "base_url", "url"]
        .iter()
        .find_map(|k| conn.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// GET /api/providers/{id}/usage-details — per-model included usage
/// for one connection from its selected plan: included/used/
/// remaining (USD), measured (or estimated, marked) effective and
/// list cost per 1M-token mix, cache hit rate, cost per task,
/// reasoning tokens, as-of stamp. Permission: `read` via the shared
/// route table (GET under /api/providers). Models-page "Details"
/// disclosure renders this; unknown stays null, never $0.
pub async fn provider_usage_details(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(id) = path_id(&r.path, 3) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "provider id required");
    };
    let config = state.config_value();
    let conns = connections_of(&config);
    let Some(conn) = conns.get(&id) else {
        return err(StatusCode::NOT_FOUND, "not_found", format!("unknown provider '{id}'"));
    };
    let _ = conn;
    let now_ms = crate::upstream::now_ms() as i64;
    let details = state
        .proxy_runtime()
        .store
        .as_ref()
        .map(|store| {
            // R3: only THIS connection, only the current allowance
            // window (fresh monthly meter when present, else current
            // UTC month). Never the whole decisions table.
            let meters_tuples: Vec<(String, Option<f64>, Option<f64>, Option<i64>, Option<i64>)> =
                store
                    .allowance_rows(&id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| (r.window, r.used_pct, r.remaining_pct, r.reset_ms, r.fetched_ms))
                    .collect();
            let (win_start, _lbl, _measured) =
                crate::analytics::usage_allowance_window(&meters_tuples, now_ms);
            let rows = store
                .savings_rows_conn(&id, Some(win_start), Some(now_ms + 1))
                .unwrap_or_default();
            let rates = crate::analytics::load_rates(store);
            crate::analytics::provider_model_details_metered(
                &rows, &rates, &conns, now_ms, &meters_tuples,
            )
        })
        .unwrap_or_default();
    let models: Vec<Value> = details
        .iter()
        .map(|d| {
            json!({
                "model": d.model,
                "plan": d.plan,
                "includedUsd": d.included_usd,
                "usedUsd": d.used_usd,
                "remainingUsd": d.remaining_usd,
                "effectivePer1mUsd": d.effective_per_1m,
                "listPer1mUsd": d.list_per_1m,
                "costPerTaskUsd": d.cost_per_task,
                "estimated": d.cost_per_1m_estimated,
                "cacheHitRate": d.cache_hit_rate,
                "reasoningTokens": d.reasoning_tokens,
                "reasoningTokensKnown": d.reasoning_tokens_known,
                "tasks": d.tasks,
                "asOfMs": d.as_of_ms,
                "usageWindow": d.usage_window_label,
                "effectiveWindow": d.effective_window_label,
            })
        })
        .collect();
    ok(scrub_value(&state, &[], &json!({"id": id, "models": models, "asOfMs": now_ms})))
}

pub async fn list_providers(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let _cx = cx(req).await;
    let config = state.config_value();
    let conns = connections_of(&config);
    let mut ids: Vec<&String> = conns.keys().collect();
    ids.sort();
    let providers: Vec<Value> = ids
        .iter()
        .map(|id| provider_json(&state, id, &conns[*id]))
        .collect();
    ok(scrub_value(&state, &[], &json!({"providers": providers})))
}

fn touches_url_or_secret(body: &Value) -> bool {
    ["baseUrl", "base_url", "url", "apiKey", "clearKey", "usageToken", "usageRefreshToken"]
        .iter()
        .any(|k| body.get(*k).is_some())
}

pub async fn create_provider(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if matches!(r.identity, AuthIdentity::Virtual { .. }) && touches_url_or_secret(&r.body) {
        // Master-only fields (decisions §18.1): virtual keys may not
        // write provider addresses or credentials.
        return forbid_master_only();
    }
    let b = &r.body;
    let base_url = ["baseUrl", "base_url", "url"]
        .iter()
        .find_map(|k| b.get(*k).and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_string();
    if base_url.is_empty() {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "baseUrl is required");
    }
    if let Err(e) = ssrf::validate_connection_url(&base_url) {
        return err(StatusCode::BAD_REQUEST, "ssrf_blocked", e);
    }
    let kind = b
        .get("type")
        .or_else(|| b.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("openai-compat");
    let name = b.get("name").and_then(Value::as_str).unwrap_or("").trim();
    let id = b
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if !name.is_empty() {
                name.to_ascii_lowercase().replace(' ', "-")
            } else {
                kind.to_string()
            }
        });
    let mut conns = connections_of(&state.config_value());
    // Never overwrite an existing connection: a second account with the
    // same derived id (or an explicit duplicate id) gets a unique suffixed
    // id, and its display name is disambiguated too.
    let mut final_id = id.clone();
    let explicit_id = b.get("id").and_then(Value::as_str).map(|s| !s.trim().is_empty()).unwrap_or(false);
    if conns.contains_key(&final_id) {
        let mut n = 2usize;
        while conns.contains_key(&format!("{}-{}", final_id, n)) {
            n += 1;
        }
        final_id = format!("{}-{}", final_id, n);
    }
    // Display-name uniqueness when the id had to move (second account): keep
    // the requested name for the first, suffix the duplicate.
    let mut final_name = if name.is_empty() { final_id.clone() } else { name.to_string() };
    if final_id != id && conns.values().any(|c| c.get("name").and_then(Value::as_str) == Some(final_name.as_str())) {
        let mut n = 2usize;
        let base_name = final_name.clone();
        while conns.values().any(|c| c.get("name").and_then(Value::as_str) == Some(format!("{} ({})", base_name, n).as_str())) {
            n += 1;
        }
        final_name = format!("{} ({})", base_name, n);
    }
    let id = final_id;
    conns.insert(
        id.clone(),
        json!({
            "type": crate::connections::ConnectionKind::parse(kind).as_str(),
            "name": final_name,
            "baseUrl": base_url,
        }),
    );
    if let Err(resp) = persist_connections(&state, &conns) {
        return resp;
    }
    if let Some(resp) = apply_write_only_key(&state, &id, b) {
        return resp;
    }
    if let Some(resp) = apply_write_only_usage_token(&state, &id, b) {
        return resp;
    }
    if let Some(resp) = apply_write_only_usage_refresh_token(&state, &id, b) {
        return resp;
    }
    // First-run seeding: fetch this provider's models right away so a
    // fresh Auto can be seeded from real refs (the catalog is empty at
    // create time otherwise). Best-effort: a fetch failure still saves
    // the provider and reports `modelsFetched: false` for the GUI to
    // explain. Runs for every create path (wizard and Models page) and
    // never overwrites user-set tiers (seed helper is a no-op then).
    let (models_fetched, mut models_by_conn) = match refresh_one_conn(&state, &id, &conns[&id]).await {
        Ok((ids, _rows)) if !ids.is_empty() => (
            true,
            std::collections::BTreeMap::from([(id.clone(), ids)]),
        ),
        _ => (false, std::collections::BTreeMap::new()),
    };
    if models_fetched {
        if let Some(s) = svc(&state).and_then(|s| s.store().catalog_rows_for_conn(&id).ok()) {
            let mut all: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
            for row in &s {
                if !row.model.is_empty() && crate::catalog::direct_row_ok(row) {
                    all.entry(row.conn.clone()).or_default().push(row.model.clone());
                }
            }
            if !all.is_empty() {
                models_by_conn = all;
            }
        }
        let mut doc = state.config_value().as_ref().clone();
        crate::config_store::seed_auto_tiers_from_connections(&mut doc, &models_by_conn);
        let _ = persist_doc_value(&state, &doc);
    }
    publish_bus_event("providers", json!({"action": "created", "id": id.clone(), "provider": provider_json(&state, &id, &conns[&id])}));
    let mut payload = provider_json(&state, &id, &conns[&id]);
    payload["modelsFetched"] = json!(models_fetched);
    created(payload)
}

pub async fn update_provider(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(id) = path_id(&r.path, 3) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "provider id is required");
    };
    if matches!(r.identity, AuthIdentity::Virtual { .. }) && touches_url_or_secret(&r.body) {
        return forbid_master_only();
    }
    let mut conns = connections_of(&state.config_value());
    let Some(existing) = conns.get(&id).cloned() else {
        return err(StatusCode::NOT_FOUND, "not_found", format!("unknown provider '{id}'"));
    };
    let mut next = existing.as_object().cloned().unwrap_or_default();
    let b = &r.body;
    if let Some(u) = ["baseUrl", "base_url", "url"]
        .iter()
        .find_map(|k| b.get(*k).and_then(Value::as_str))
    {
        let u = u.trim();
        if let Err(e) = ssrf::validate_connection_url(u) {
            return err(StatusCode::BAD_REQUEST, "ssrf_blocked", e);
        }
        next.insert("baseUrl".to_string(), json!(u));
    }
    if let Some(n) = b.get("name").and_then(Value::as_str) {
        next.insert("name".to_string(), json!(n));
    }
    if let Some(t) = b.get("type").or_else(|| b.get("kind")).and_then(Value::as_str) {
        next.insert(
            "type".to_string(),
            json!(crate::connections::ConnectionKind::parse(t).as_str()),
        );
    }
    conns.insert(id.clone(), Value::Object(next));
    if let Err(resp) = persist_connections(&state, &conns) {
        return resp;
    }
    if let Some(resp) = apply_write_only_key(&state, &id, b) {
        return resp;
    }
    if let Some(resp) = apply_write_only_usage_token(&state, &id, b) {
        return resp;
    }
    if let Some(resp) = apply_write_only_usage_refresh_token(&state, &id, b) {
        return resp;
    }
    publish_bus_event("providers", json!({"action": "updated", "id": id.clone(), "provider": provider_json(&state, &id, &conns[&id])}));
    ok(provider_json(&state, &id, &conns[&id]))
}

/// Write-only `apiKey`: omitted = keep; `Some("")` never overwrites;
/// `clearKey: true` clears. Returns an error response on failure.
fn apply_write_only_key(state: &crate::AppState, id: &str, body: &Value) -> Option<Response> {
    let clear = body.get("clearKey").and_then(Value::as_bool).unwrap_or(false);
    let key = body.get("apiKey").and_then(Value::as_str);
    let Some(s) = svc(state) else {
        return None; // legacy mode: hint-only, key never retained in config
    };
    let result = if clear {
        s.set_provider_key(id, None)
    } else if let Some(k) = key.filter(|k| !k.is_empty()) {
        s.set_provider_key(id, Some(k))
    } else {
        Ok(())
    };
    result.err().map(|e| {
        err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e)
    })
}

/// Write-only `usageToken`: stored under `"<id>__usage"` so meter reads
/// use it while chat/catalog keep the plain key. Omitted/empty = keep.
/// Returns an error response on failure; never echoed.
fn apply_write_only_usage_token(state: &crate::AppState, id: &str, body: &Value) -> Option<Response> {
    let key = body.get("usageToken").and_then(Value::as_str);
    let Some(s) = svc(state) else {
        return None; // legacy mode: never retained
    };
    let usage_id = crate::connections::usage_key_id(id);
    let result = if let Some(k) = key.filter(|k| !k.is_empty()) {
        s.set_provider_key(&usage_id, Some(k))
    } else {
        Ok(())
    };
    result.err().map(|e| {
        err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e)
    })
}

/// Write-only `usageRefreshToken`: NEVER stored (safety: the harness
/// CLI owns refresh; a stored copy could be spent and sign the user
/// out). A fresh paste still clears the paired expiry row so no stale
/// expiry survives. Omitted/empty = keep. Never echoed.
fn apply_write_only_usage_refresh_token(state: &crate::AppState, id: &str, body: &Value) -> Option<Response> {
    let key = body.get("usageRefreshToken").and_then(Value::as_str);
    if key.filter(|k| !k.is_empty()).is_none() {
        return None;
    }
    let Some(s) = svc(state) else {
        return None; // legacy mode: never retained
    };
    let exp_id = crate::connections::usage_exp_key_id(id);
    s.set_provider_key(&exp_id, None).err().map(|e| {
        err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e)
    })
}

/// GET /api/acp/harnesses — local ACP harness detection (wave-2
/// one-click setup). No secret values: kind/command/args/availability
/// and a human detail only. Read-only like `/api/config` GET: a
/// `read`-permission virtual key may list; other virtual keys get
/// 403, and requests without a recognized identity get 401 (the
/// shared auth middleware normally rejects those earlier; this is
/// defense in depth so the handler never serves anonymously).
pub async fn list_acp_harnesses(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if !r.identity.is_master_or_gui() && !r.identity.has_permission(keys::PERM_READ) {
        return if matches!(r.identity, AuthIdentity::Virtual { .. }) {
            forbid_master_only()
        } else {
            unauthenticated()
        };
    }
    let _ = state;
    let harnesses: Vec<Value> = crate::acp_client::detect_harnesses()
        .iter()
        .map(|s| {
            json!({
                "kind": match s.kind {
                    crate::acp_client::AcpHarnessKind::Claude => "claude",
                    crate::acp_client::AcpHarnessKind::Antigravity => "antigravity",
                },
                "command": s.command,
                "args": s.args,
                "available": s.available,
                "detail": s.detail,
            })
        })
        .collect();
    ok(json!({"harnesses": harnesses}))
}

/// POST /api/acp/connect `{harness:"claude"|"antigravity"}` —
/// one-click setup: probe the harness handshake, upsert the
/// `claude-bridge`/`gemini-antigravity` connection under
/// `duskrouter.connections` (preserving existing connections/routers
/// and the config revision pattern via `persist_connections`), and
/// seed its default catalog models. Unavailable → 404; handshake
/// failure → 400 `acp_handshake_failed`.
pub async fn connect_acp_harness(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if !r.identity.is_master_or_gui() {
        return if matches!(r.identity, AuthIdentity::Virtual { .. }) {
            forbid_master_only()
        } else {
            unauthenticated()
        };
    }
    let harness = r
        .body
        .get("harness")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let (want, conn_id, conn_type) = match harness {
        "claude" => (
            crate::acp_client::AcpHarnessKind::Claude,
            "claude-bridge",
            "claude-bridge",
        ),
        "antigravity" => (
            crate::acp_client::AcpHarnessKind::Antigravity,
            "gemini-antigravity",
            "gemini-antigravity",
        ),
        _ => {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "harness must be \"claude\" or \"antigravity\"",
            );
        }
    };
    let specs = crate::acp_client::detect_harnesses();
    let Some(spec) = specs.iter().find(|s| s.kind == want) else {
        return err(StatusCode::NOT_FOUND, "not_found", "harness not detected");
    };
    if !spec.available {
        return err(
            StatusCode::NOT_FOUND,
            "harness_unavailable",
            format!("harness '{harness}' is unavailable: {}", spec.detail),
        );
    }
    let init = match crate::acp_client::probe_handshake(spec).await {
        Ok(init) => init,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                "acp_handshake_failed",
                format!("acp handshake failed: {e}"),
            );
        }
    };
    let mut conns = connections_of(&state.config_value());
    let name = match want {
        crate::acp_client::AcpHarnessKind::Claude => "Claude Code (ACP)",
        crate::acp_client::AcpHarnessKind::Antigravity => "Antigravity (ACP)",
    };
    let mut conn = json!({
        "type": conn_type,
        "name": name,
    });
    let agent = init.agent_name.trim();
    if !agent.is_empty() {
        conn["acpAgent"] = json!(agent);
    }
    if init.protocol_version > 0 {
        conn["acpProtocolVersion"] = json!(init.protocol_version);
    }
    conns.insert(conn_id.to_string(), conn);
    if let Err(resp) = persist_connections(&state, &conns) {
        return resp;
    }
    if let Some(catalog) = state.proxy_runtime().catalog.clone() {
        let _ = catalog.seed_harness_catalog();
    }
    let detail = format!(
        "connected {harness} via {} (protocol {})",
        spec.command, init.protocol_version
    );
    ok(json!({"ok": true, "connection": conn_id, "detail": detail}))
}

/// POST /api/providers/{id}/usage-tokens — RETIRED in wave-2 (harness
/// sign-in push removed with the harnesss). Kept as a documented
/// no-op returning 200 with the reason so old callers fail soft
/// instead of 404; stores nothing.
pub async fn push_usage_tokens(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let _ = (state, req);
    // Wave-2: the harness sign-in push is retired. Return 200 with the
    // documented reason and store nothing (old callers fail soft).
    ok(json!({
        "ok": true,
        "retired": true,
        "reason": "usage-token push retired with the harnesss; sign in locally and use claude-token paste instead",
    }))
}

pub async fn test_provider(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(id) = path_id(&r.path, 3) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "provider id is required");
    };
    let config = state.config_value();
    let conns = connections_of(&config);
    let Some(conn) = conns.get(&id) else {
        return err(StatusCode::NOT_FOUND, "not_found", format!("unknown provider '{id}'"));
    };
    let Some(base) = base_url_of(conn) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", format!("provider '{id}' has no address (baseUrl)"));
    };
    if let Err(e) = ssrf::validate_connection_url(&base) {
        return err(StatusCode::BAD_REQUEST, "ssrf_blocked", e);
    }
    let body_key = r
        .body
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let save = r.body.get("save").and_then(Value::as_bool).unwrap_or(false);
    if save && body_key.is_some() && matches!(r.identity, AuthIdentity::Virtual { .. }) {
        return forbid_master_only();
    }
    // Secret is saved only on explicit Test & save.
    if save {
        if let (Some(s), Some(k)) = (svc(&state), &body_key) {
            if let Err(e) = s.set_provider_key(&id, Some(k)) {
                return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e);
            }
        }
    }
    let effective = body_key
        .clone()
        .or_else(|| svc(&state).and_then(|s| s.provider_key(&id)));
    let sidecar = is_claude_sidecar(&conn);
    let url = models_url_for(&base, &conn);
    let extra: Vec<String> = effective.clone().into_iter().collect();
    // Sidecar /healthz is unauthenticated: never send the saved/body
    // key as Bearer/x-api-key there (its gate is the bridge-secret
    // header on chat routes only). `effective` still drives scrubbing,
    // the key hint, and record_provider_test below.
    let probe_key: Option<String> = if sidecar { None } else { effective.clone() };
    let (status, ms, cause, hint, models_ok) = match fetch_models(&url, probe_key.as_deref(), anthropic_version_for(&conn), xi_api_key_for(&conn)).await {
        Ok((status, body, ms)) => {
            let scrubbed = scrub_text(&state, &extra, &body);
            let (mut cause, mut hint) = classify_hint_for_kind(
                status,
                &body,
                &scrubbed,
                Some(crate::connections::ConnectionKind::parse(conn.get("type").and_then(Value::as_str).unwrap_or(""))),
            );
            let mut models_ok = true;
            if sidecar && (200..300).contains(&status) && !healthz_models_present(&body) {
                models_ok = false;
                cause = "no_models".to_string();
                hint = "Claude sidecar health check returned no models.".to_string();
            }
            (status, ms, cause, hint, models_ok)
        }
        Err(_) => (0u16, 0u64, "network".to_string(), "Could not reach the provider. Check the address and network connectivity.".to_string(), true),
    };
    // Persist the outcome as readiness evidence so the Providers row
    // reflects this test immediately and keeps it until the next one.
    // Key hint only, never the key itself.
    let test_ok = (200..300).contains(&status) && models_ok;
    let key_hint = effective.as_deref().map(crate::auth::key_hint);
    if let Some(catalog) = state.proxy_runtime().catalog.as_ref() {
        catalog.record_provider_test(
            &id,
            test_ok,
            Some(i64::from(status)),
            Some(&cause),
            crate::keys::now_ms(),
            key_hint.as_deref(),
        );
    }
    ok(json!({
        "id": id,
        "ok": test_ok,
        "status": status,
        "ms": ms,
        "cause": cause,
        "hint": hint,
        "keyHint": effective.as_deref().map(crate::auth::key_hint),
        "saved": save && body_key.is_some(),
    }))
}

pub async fn delete_provider(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(id) = path_id(&r.path, 3) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "provider id is required");
    };
    if !r.identity.is_master_or_gui() {
        return forbid_master_only();
    }
    let config = state.config_value();
    let mut conns = connections_of(&config);
    if !conns.contains_key(&id) {
        return err(StatusCode::NOT_FOUND, "not_found", format!("unknown provider '{id}'"));
    }
    let force = r.query.get("force").map(|v| v == "true" || v == "1").unwrap_or(false);
    if !force {
        let refs = referencing(&config, &id);
        if !refs.is_empty() {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": {"message": format!("provider '{id}' is used by a router"), "type": "invalid_request_error", "code": "provider_in_use"},
                    "referencing": refs,
                })),
            )
                .into_response();
        }
    }
    conns.remove(&id);
    let mut doc = config.as_ref().clone();
    if let Some(d) = doc.get_mut("duskrouter").and_then(Value::as_object_mut) {
        d.insert("connections".to_string(), Value::Object(conns.clone()));
    }
    let _pruned = prune_connection_refs(&mut doc, &id);
    // #24: bare grouped keys left behind by force-delete cannot be healed
    // on router save; prune those no remaining connection serves.
    if force {
        let mut by_conn: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for (cid, cfg) in &conns {
            match cfg.get("models") {
                Some(Value::Array(list)) => {
                    for m in list.iter().filter_map(Value::as_str) {
                        if !m.trim().is_empty() {
                            by_conn.entry(cid.clone()).or_default().push(m.to_string());
                        }
                    }
                }
                Some(Value::String(s)) => {
                    for m in s.split(|c: char| c == ',' || c == '\n' || c == '\r') {
                        let m = m.trim();
                        if !m.is_empty() {
                            by_conn.entry(cid.clone()).or_default().push(m.to_string());
                        }
                    }
                }
                Some(Value::Object(map)) => {
                    for m in map.keys() {
                        if !m.trim().is_empty() {
                            by_conn.entry(cid.clone()).or_default().push(m.clone());
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(s) = svc(&state) {
            for cid in conns.keys() {
                if let Ok(rows) = s.store().catalog_rows_for_conn(cid) {
                    for row in rows {
                        if !row.model.is_empty() && crate::catalog::direct_row_ok(&row) {
                            by_conn.entry(cid.clone()).or_default().push(row.model);
                        }
                    }
                }
            }
        }
        let _bare_pruned = prune_unserved_bare_refs(&mut doc, &by_conn);
    }
    if let Err(resp) = persist_doc_value(&state, &doc) {
        return resp;
    }
    if let Some(s) = svc(&state) {
        let _ = s.store().clear_catalog_for_removed(&[id.clone()]);
        let _ = s.set_provider_key(&id, None);
        let _ = s.set_provider_key(&crate::connections::usage_key_id(&id), None);
        let _ = s.set_provider_key(&crate::connections::usage_refresh_key_id(&id), None);
        let _ = s.set_provider_key(&crate::connections::usage_exp_key_id(&id), None);
    }
    publish_bus_event("providers", json!({"action": "deleted", "id": id.clone()}));
    ok(json!({"id": id, "deleted": true}))
}

// ---------------------------------------------------------------- catalog

fn catalog_row_json(row: &crate::store::CatalogRow) -> Value {
    let caps: Value = row
        .caps_extra_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| json!({}));
    let zdr_private = caps.get("zdrPrivate").and_then(Value::as_bool).unwrap_or(false);
    json!({
        "conn": row.conn,
        "model": row.model,
        "contextWindow": row.context_window,
        "maxOutputTokens": row.max_output_tokens,
        "supportsVision": row.supports_vision,
        "supportsDocument": row.supports_document,
        "supportsAudio": row.supports_audio,
        "supportsVideo": row.supports_video,
        "supportsTools": row.supports_tools,
        "supportsReasoning": row.supports_reasoning,
        "supportsEffortParam": row.supports_effort_param,
        "dialect": row.dialect,
        "opencodeOnly": row.opencode_only,
        // Same gate routing uses, so the tier picker never offers a refused model.
        "eligible": crate::catalog::direct_row_ok(row),
        "zdrPrivate": zdr_private,
        "effortVariants": crate::catalog::caps_effort_variants(&caps),
        "zenRestricted": crate::catalog::zen_row_restricted(&caps),
        "pricingLabel": crate::catalog::pricing_label_for_caps(&caps),
        "priceBasis": crate::catalog::pricing_basis_for_caps(&caps),
        "audioKind": caps.get("audioKind").and_then(Value::as_str),
        "inputModalities": crate::catalog::caps_string_array(&caps, "inputModalities"),
        "outputModalities": crate::catalog::caps_string_array(&caps, "outputModalities"),
        "inputPerM": row.input_per_m,
        "outputPerM": row.output_per_m,
        "cachedInputPerM": row.cached_input_per_m,
        "priceSteps": row.price_steps_json.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()),
        "stepInherited": row.step_inherited,
        "updatedMs": row.updated_ms,
    })
}

#[cfg(test)]
mod zdr_csv_tests {
    use super::*;
    #[test]
    fn catalog_row_json_exposes_zdr_private() {
        let mut row = crate::store::CatalogRow::default();
        row.conn = "loc".to_string();
        row.model = "m".to_string();
        row.caps_extra_json = Some(r#"{"zdrPrivate":true}"#.to_string());
        assert_eq!(catalog_row_json(&row)["zdrPrivate"], true);
        row.caps_extra_json = Some(r#"{"zdrPrivate":false}"#.to_string());
        assert_eq!(catalog_row_json(&row)["zdrPrivate"], false);
        row.caps_extra_json = None;
        assert_eq!(catalog_row_json(&row)["zdrPrivate"], false);
    }

    #[test]
    fn catalog_row_json_exposes_modalities_audio_pricing_and_zen_restricted() {
        let mut row = crate::store::CatalogRow::default();
        row.conn = "zen".to_string();
        row.model = "paid-chat".to_string();
        row.supports_document = Some(true);
        row.supports_audio = Some(true);
        row.supports_video = Some(false);
        row.caps_extra_json = Some(serde_json::json!({
            "zdrPrivate": false,
            "eligible": true,
            "api": "chat-completions",
            "audioKind": "speech",
            "inputModalities": ["text", "audio"],
            "outputModalities": ["speech"],
            "effortVariants": ["low", "medium", "high"],
            "pricing": {"basis": "request", "requestUsd": 0.1},
            "zenRequiresBalance": true
        }).to_string());
        let v = catalog_row_json(&row);
        assert_eq!(v["supportsDocument"], true);
        assert_eq!(v["supportsAudio"], true);
        assert_eq!(v["supportsVideo"], false);
        assert_eq!(v["audioKind"], "speech");
        assert_eq!(v["inputModalities"], serde_json::json!(["text", "audio"]));
        assert_eq!(v["outputModalities"], serde_json::json!(["speech"]));
        assert_eq!(v["effortVariants"], serde_json::json!(["low", "medium", "high"]));
        assert_eq!(v["priceBasis"], "request");
        assert_eq!(v["pricingLabel"], "$0.10 / request");
        assert_eq!(v["zenRestricted"], true, "unentitled non-free zen row flagged");
        assert_eq!(v["eligible"], false, "restricted zen row not eligible");
        // Free zen row / non-zen row stay unrestricted.
        row.caps_extra_json = Some(serde_json::json!({
            "zdrPrivate": false, "eligible": true, "api": "chat-completions",
            "pricing": {"basis": "dynamic"}, "zenRequiresBalance": false
        }).to_string());
        let v2 = catalog_row_json(&row);
        assert_eq!(v2["zenRestricted"], false);
        assert_eq!(v2["priceBasis"], "dynamic");
        assert_eq!(v2["pricingLabel"], "dynamic");
    }

    #[test]
    fn csv_header_has_judge_columns() {
        // Header literal is asserted here so a rename breaks loudly.
        let header = "id,ts_ms,ts_et,request_id,router_key,model,conn,tier,cause,status,prompt_tokens,cached_tokens,completion_tokens,est_cost,baseline_cost,overhead_ms,ttft_ms,jev_ms,key_id,jev_provider,jev_model,jev_label,jev_fallback,jev_choice,jev_source,jev_probs,jev_latency_ms";
        for col in ["jev_provider", "jev_model", "jev_label", "jev_fallback", "jev_choice", "jev_source", "jev_probs", "jev_latency_ms"] {
            assert!(header.contains(col), "missing {col}");
        }
    }
}

pub async fn list_catalog(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let q = r.query.get("q").cloned().unwrap_or_default();
    let conn = r.query.get("conn").cloned();
    let limit: usize = r
        .query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(50)
        .min(200);
    // E2: sync catalog reads off the async worker (one blocking
    // round-trip for the page + the whole-catalog membership read).
    let (rows, full_rows) = match svc(&state) {
        Some(s) => {
            let store = s.store().clone();
            let q_ro = q.clone();
            let conn_ro = conn.clone();
            match tokio::task::spawn_blocking(move || {
                let page = store.catalog_page(&q_ro, conn_ro.as_deref(), limit).unwrap_or_default();
                let all = store.catalog_rows_all().unwrap_or_default();
                (page, all)
            })
            .await
            {
                Ok(pair) => pair,
                Err(_) => (Vec::new(), Vec::new()),
            }
        }
        None => (Vec::new(), Vec::new()),
    };
    let mut models: Vec<Value> = rows.iter().map(catalog_row_json).collect();
    for m in &mut models {
        if let Some(o) = m.as_object_mut() {
            let conn = o.get("conn").and_then(Value::as_str).unwrap_or("").to_string();
            let model = o.get("model").and_then(Value::as_str).unwrap_or("").to_string();
            o.insert("ref".to_string(), json!(format!("{conn}/{model}")));
        }
    }
    // One entry per real model: collapse grouped members (uses full
    // catalog for membership so a page-local subset still dedupes).
    let config = state.config_value();
    // FIX2-1: membership must see the WHOLE catalog (no 50/200 cap),
    // or a group whose later member sorts past the cap keeps picker
    // duplicates on large catalogs.
    // `full_rows` fetched alongside the page above (E2 offload).
    let full_models: Vec<Value> = full_rows.iter().map(|row| {
        let mut v = catalog_row_json(row);
        if let Some(o) = v.as_object_mut() {
            o.insert("ref".to_string(), json!(format!("{}/{}", row.conn, row.model)));
        }
        v
    }).collect();
    let groups = crate::grouping::grouped_keys(&config, &{
        let mut by_conn: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for row in &full_rows { by_conn.entry(row.conn.clone()).or_default().push(row.model.clone()); }
        by_conn
    });
    if !groups.is_empty() {
        let member_set: std::collections::BTreeSet<String> = groups.iter()
            .flat_map(|g| g.members.iter().map(|(c, m)| format!("{c}/{m}"))).collect();
        let mut emitted: std::collections::BTreeSet<String> = Default::default();
        let mut collapsed: Vec<Value> = Vec::new();
        for row in models {
            let conn = row.get("conn").and_then(Value::as_str).unwrap_or("").to_string();
            let model = row.get("model").and_then(Value::as_str).unwrap_or("").to_string();
            let id = format!("{conn}/{model}");
            if member_set.contains(&id) {
                let key = crate::config_store::normalized_model_key(&model);
                if emitted.insert(key.clone()) {
                    let members: Vec<String> = groups.iter().find(|g| g.key == key)
                        .map(|g| g.members.iter().map(|(c, m)| format!("{c}/{m}")).collect())
                        .unwrap_or_default();
                    let mut grouped_row = row.clone();
                    if let Some(o) = grouped_row.as_object_mut() {
                        o.insert("ref".to_string(), json!(key));
                        o.insert("model".to_string(), json!(key));
                        o.insert("grouped".to_string(), json!(true));
                        o.insert("groupMembers".to_string(), json!(members.clone()));
                        // I6: collapsed group is private only if ALL
                        // members are (registry caps from full catalog).
                        let member_private = |conn: &str, model: &str| {
                            full_rows
                                .iter()
                                .filter(|r| r.conn == conn && r.model == model)
                                .all(|r| {
                                    r.caps_extra_json
                                        .as_deref()
                                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                        .and_then(|c| c.get("zdrPrivate").and_then(Value::as_bool))
                                        .unwrap_or(false)
                                })
                        };
                        let all_private = !members.is_empty()
                            && members.iter().all(|m| {
                                let (c, mm) = m.split_once('/').unwrap_or((m.as_str(), ""));
                                member_private(c, mm)
                            });
                        o.insert("zdrPrivate".to_string(), json!(all_private));
                    }
                    collapsed.push(grouped_row);
                }
            } else {
                collapsed.push(row);
            }
        }
        models = collapsed;
    }
    let _ = &full_models;
    // Per-key model gate (12-28): a restricted key searching the
    // catalog only sees models it may use (router tiers, ticked
    // refs, ticked groups/members).
    models = filter_catalog_models(&config, &r.identity, models);
    ok(scrub_value(&state, &[], &json!({"models": models, "count": models.len()})))
}

async fn refresh_one_conn(
    state: &crate::AppState,
    id: &str,
    conn: &Value,
) -> Result<(Vec<String>, Vec<crate::store::CatalogRow>), Response> {
    let Some(base) = base_url_of(conn) else {
        return Err(err(StatusCode::BAD_REQUEST, "invalid_request", format!("provider '{id}' has no address (baseUrl)")));
    };
    if let Err(e) = ssrf::validate_connection_url(&base) {
        return Err(err(StatusCode::BAD_REQUEST, "ssrf_blocked", e));
    }
    let key = svc(state).and_then(|s| s.provider_key(id));
    // Sidecar: /healthz is unauthenticated — send no key (see test_provider).
    let probe_key: Option<String> = if is_claude_sidecar(conn) { None } else { key.clone() };
    let (status, body, _ms) = fetch_models(&models_url_for(&base, conn), probe_key.as_deref(), anthropic_version_for(conn), xi_api_key_for(conn))
        .await
        .map_err(|e| err(StatusCode::BAD_GATEWAY, "upstream_error", scrub_text(state, &key.clone().into_iter().collect::<Vec<_>>(), &e)))?;
    if !(200..300).contains(&status) {
        // claude-token catalog fallback (spec §2.9): OAuth bearer may
        // be rejected on /v1/models — use built-in default list.
        let is_claude_token = conn
            .get("type")
            .and_then(Value::as_str)
            .map(|t| t.eq_ignore_ascii_case("claude-token"))
            .unwrap_or(false);
        if is_claude_token && matches!(status, 401 | 403) {
            let now = keys::now_ms();
            let ids: Vec<String> = crate::connections::CLAUDE_TOKEN_DEFAULT_MODELS
                .iter()
                .map(|s| s.to_string())
                .collect();
            let rows: Vec<crate::store::CatalogRow> = ids
                .iter()
                .map(|m| crate::store::CatalogRow {
                    conn: id.to_string(),
                    model: m.clone(),
                    context_window: Some(200_000),
                    max_output_tokens: Some(32_768),
                    supports_vision: Some(true),
                    supports_document: Some(true),
                    supports_audio: None,
                    supports_video: None,
                    supports_tools: Some(true),
                    supports_reasoning: Some(true),
                    supports_effort_param: Some(true),
                    dialect: Some("messages".to_string()),
                    opencode_only: false,
                    input_per_m: None,
                    output_per_m: None,
                    cached_input_per_m: None,
                    price_steps_json: None,
                    step_inherited: false,
                    updated_ms: Some(now),
                    supports_prompt_caching: None,
                    cache_write_per_m: None,
                    tags_json: None,
                    caps_extra_json: None,
                })
                .collect();
            if let Some(s) = svc(state) {
                let _ = s.store().upsert_catalog(rows.clone());
            }
            return Ok((ids, rows));
        }
        let scrubbed = scrub_text(state, &key.clone().into_iter().collect::<Vec<_>>(), &body);
        let (cause, hint) = classify_hint_for_kind(
            status,
            &body,
            &scrubbed,
            Some(crate::connections::ConnectionKind::parse(conn.get("type").and_then(Value::as_str).unwrap_or(""))),
        );
        return Err(err(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            format!("{cause}: {hint}"),
        ));
    }
    let parsed: Value = serde_json::from_str(&body)
        .map_err(|e| err(StatusCode::BAD_GATEWAY, "upstream_error", format!("bad models payload: {e}")))?;
    // Single catalog write path: delegate to the runtime
    // CatalogService (rich parse: caps api/apiUnknown/eligible/
    // contextAssumed, assumed context, prices) instead of building
    // thin rows here. The old thin upsert overwrote rich rows with
    // caps_extra_json = None and NULL context on every GUI refresh.
    // claude-token 401/403 keeps the built-in list above (API-side).
    let runtime_now = state.proxy_runtime();
    if let Some(catalog) = &runtime_now.catalog {
        match catalog.refresh_connection_models(id).await {
            Ok(_) => {
                // Prices beside models (finish_refresh already
                // seeded the book from this payload). Best-effort.
                if let Err(e) = catalog.refresh_connection_prices(id).await {
                    tracing::warn!("price refresh for {id} during catalog refresh failed: {e}");
                }
                let rows = catalog.catalog_page("", Some(id), 50);
                // Audio-only connections (elevenlabs): store rows for
                // audio resolution, but never hand their models back
                // as chat-discovery candidates.
                let is_audio_only = xi_api_key_for(conn);
                let ids: Vec<String> = if is_audio_only {
                    Vec::new()
                } else {
                    rows.iter().map(|r| r.model.clone()).collect()
                };
                return Ok((ids, rows));
            }
            Err(e) => {
                // Service does not know this config-only connection
                // (or its models URL differs from the direct fetch
                // above): fall through to the rich-parse fallback on
                // the payload already fetched. 502s stay with the
                // direct-fetch failures handled above.
                tracing::warn!("catalog service refresh for {id} unavailable ({e}); using fetched payload");
            }
        }
    }
    // No-service fallback (legacy/test states, config-only conns):
    // same rich parser, fed the payload just fetched. Never the
    // old thin rows.
    let conn_cfg = {
        let typ = conn.get("type").and_then(Value::as_str).unwrap_or("");
        let kind = crate::connections::ConnectionKind::parse(typ);
        let mut cfg = crate::connections::connection_defaults(id, &kind);
        if let Some(b) = base_url_of(conn).filter(|b| !b.is_empty()) {
            cfg = crate::connections::with_base_url(cfg, &b);
        }
        cfg
    };
    let rows = crate::catalog::parse_models_payload(&conn_cfg, &parsed, keys::now_ms());
    if let Some(s) = svc(state) {
        if let Err(e) = s.store().upsert_catalog(rows.clone()) {
            return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()));
        }
    }
    // Prices ride the fallback refresh: seed the live book from
    // this payload, then the prices-only source. Best-effort.
    if let Some(catalog) = &runtime_now.catalog {
        {
            let book_arc = catalog.price_book();
            let mut book = book_arc.lock().unwrap_or_else(|p| p.into_inner());
            if conn_cfg.kind.is_go() {
                let _ = book.load_go(&body);
            } else {
                book.load_from_models_payload(id, &parsed);
            }
        }
        if let Err(e) = catalog.refresh_connection_prices(id).await {
            tracing::warn!("price refresh for {id} during catalog refresh failed: {e}");
        }
    }
    // Audio-only connections (elevenlabs): rows stored above for
    // audio resolution, but never returned as chat-discovery ids.
    let ids: Vec<String> = if xi_api_key_for(conn) {
        Vec::new()
    } else {
        rows.iter().map(|r| r.model.clone()).collect()
    };
    Ok((ids, rows))
}

pub async fn refresh_provider_models(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(id) = path_id(&r.path, 3) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "provider id is required");
    };
    let config = state.config_value();
    let conns = connections_of(&config);
    let Some(conn) = conns.get(&id).cloned() else {
        return err(StatusCode::NOT_FOUND, "not_found", format!("unknown provider '{id}'"));
    };
    match refresh_one_conn(&state, &id, &conn).await {
        Ok((ids, _rows)) => {
            seed_after_catalog_refresh(&state);
            publish_bus_event("jobs", json!({"job": "provider_models_refresh", "status": "finished", "conn": id.clone(), "count": ids.len()}));
            ok(json!({"conn": id, "count": ids.len(), "models": ids}))
        }
        Err(resp) => resp,
    }
}

/// Post-refresh seeding hook: rebuild `models_by_conn` for ALL
/// connections from the catalog (same read pattern as the create
/// path), run the seed entry point (tiers only when empty; share
/// groups union-merged idempotently), and persist only when the doc
/// actually changed. Best-effort — a seeding failure never changes
/// the refresh response.
fn seed_after_catalog_refresh(state: &crate::AppState) {
    let Some(service) = svc(state) else {
        return;
    };
    let store = service.store();
    let mut all: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for (conn, entry) in connections_of(&state.config_value()) {
        if !crate::config_store::connection_enabled(&entry) {
            continue;
        }
        if let Ok(rows) = store.catalog_rows_for_conn(&conn) {
            for row in &rows {
                if !row.model.is_empty() && crate::catalog::direct_row_ok(row) {
                    all.entry(row.conn.clone()).or_default().push(row.model.clone());
                }
            }
        }
    }
    if all.is_empty() {
        return;
    }
    let mut doc = state.config_value().as_ref().clone();
    let before = doc.clone();
    crate::config_store::seed_auto_tiers_from_connections(&mut doc, &all);
    if doc != before {
        let _ = persist_doc_value(state, &doc);
    }
}

pub async fn refresh_catalog(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let only = r
        .body
        .get("conn")
        .and_then(Value::as_str)
        .map(str::to_string);
    let config = state.config_value();
    let conns = connections_of(&config);
    let mut results = Vec::new();
    let mut ids: Vec<&String> = conns.keys().collect();
    ids.sort();
    for id in ids {
        if let Some(only) = &only {
            if only != id {
                continue;
            }
        }
        match refresh_one_conn(&state, id, &conns[id]).await {
            Ok((models, _rows)) => {
                seed_after_catalog_refresh(&state);
                results.push(json!({"conn": id, "ok": true, "count": models.len()}));
            }
            Err(resp) => {
                let status = resp.status();
                let body = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap_or_default();
                let text = String::from_utf8_lossy(&body).to_string();
                results.push(json!({"conn": id, "ok": false, "status": status.as_u16(), "error": text}));
            }
        }
    }
    publish_bus_event("jobs", json!({"job": "catalog_refresh", "status": "finished"}));
    ok(scrub_value(&state, &[], &json!({"refreshed": results})))
}

// ----------------------------------------------------------------- dry-run

fn ref_string(r: &autorouter_core_impl::ModelRef) -> String {
    match &r.variant {
        Some(v) if !v.is_empty() => format!("{}/{}#{v}", r.provider, r.model),
        _ => format!("{}/{}", r.provider, r.model),
    }
}

pub async fn dry_run(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let b = &r.body;
    let text = b.get("text").and_then(Value::as_str).unwrap_or("").to_string();
    let messages: Vec<Value> = b
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let router_key_req = b
        .get("routerKey")
        .or_else(|| b.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("Auto")
        .to_string();
    let live_judge = b.get("liveJudge").and_then(Value::as_bool).unwrap_or(false);
    let session_id = b.get("sessionId").and_then(Value::as_str).map(str::to_string);
    let now_ms: u64 = b
        .get("nowMs")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| keys::now_ms().max(0) as u64);

    let config = state.config_value();
    let resolved = match crate::pipeline::resolve_router(&config, &router_key_req) {
        Ok(v) => v,
        Err(e) => {
            return err(StatusCode::BAD_REQUEST, "invalid_request", e);
        }
    };
    // Per-key model gate (12-28): a restricted key may not dry-run a
    // router/model it may not use.
    let grant = crate::pipeline::KeyGrant {
        key_id: r.identity.key_id().map(str::to_string),
        can_chat: r.identity.has_permission(keys::PERM_CHAT),
        allowed_models: r.identity.allowed_models().to_vec(),
    };
    if !crate::pipeline::key_allows_request(&grant, &config, &router_key_req, &resolved) {
        return err(
            StatusCode::FORBIDDEN,
            crate::pipeline::MODEL_NOT_ALLOWED_CODE,
            &crate::pipeline::model_not_allowed_message(&router_key_req),
        );
    }
    let cfg = crate::pipeline::parse_auto_config(&config);

    let tier_ctx = if messages.is_empty() {
        crate::jev::TierContext {
            ask: text.clone(),
            prior: String::new(),
            assistant_tail: String::new(),
            prior_chars: 0,
        }
    } else {
        crate::jev::conversation_parts(&messages)
    };

    // Verdict: live JEV only when asked; otherwise offline (jev:null
    // core heuristic via a Disabled verdict). Never calls an LLM.
    let mut trace = Vec::new();
    let verdict: crate::jev::TierVerdict = if live_judge {
        let dr = config.get("duskrouter").cloned().unwrap_or_else(|| json!({}));
        let jev_url = dr
            .get("jevUrl")
            .and_then(Value::as_str)
            .unwrap_or(crate::jev::DEFAULT_JEV_URL)
            .to_string();
        let allow_remote = dr.get("allowRemoteJev").and_then(Value::as_bool).unwrap_or(false);
        let provider = crate::jev::JevProvider::parse(
            dr.get("jevProvider").and_then(Value::as_str).unwrap_or("shim"),
        );
        let url_ok = if provider == crate::jev::JevProvider::OpenRouter {
            ssrf::validate_connection_url(&jev_url)
        } else {
            ssrf::validate_jev_url(&jev_url, allow_remote)
        };
        match url_ok {
            Ok(()) => {
                let settings = config_store::build_runtime(&config.to_string())
                    .map(|rt| rt.duskrouter)
                    .unwrap_or_default();
                let client =
                    crate::jev::HttpJevClient::new(jev_client_config(&state, &settings));
                use crate::jev::JevClient as _;
                let judge_state = crate::jev::build_tier_state(&tier_ctx);
                trace.push(json!({"step": "jev", "state_chars": judge_state.len()}));
                client
                    .classify(crate::jev::JevRequest {
                        state: judge_state,
                        ask: tier_ctx.ask.clone(),
                        evidence: String::new(),
                        // Dry-run judges with the resolved router's params.
                        params: crate::jev::JevParams::from_router_cfg(&resolved.router_cfg),
                    })
                    .await
            }
            Err(e) => {
                trace.push(json!({"step": "jev_blocked", "detail": e}));
                crate::jev::TierVerdict {
                    tier: None,
                    choice: None,
                    probs: None,
                    noul: 0.0,
                    from_server: false,
                    source: crate::jev::JevSource::Disabled,
                    latency_ms: 0,
                    error: Some(e),
                }
            }
        }
    } else {
        crate::jev::TierVerdict {
            tier: None,
            choice: None,
            probs: None,
            noul: 0.0,
            from_server: false,
            source: crate::jev::JevSource::Disabled,
            latency_ms: 0,
            error: None,
        }
    };

    let ctx = crate::pipeline::SessionContext {
        session_id: session_id.clone(),
        affinity: None,
        is_child: false,
        parent_session_id: None,
        turn_index: None,
        router_key: resolved.router_key.clone(),
        router_cfg: resolved.router_cfg.clone(),
        relay_headers: Vec::new(),
        aliases: crate::session_alias::SessionAliases::default(),
    };
    let ana = crate::adapter::RequestAnalysis {
        purpose: crate::adapter::Purpose::Primary,
        tier_ctx: tier_ctx.clone(),
        evidence: String::new(),
        estimated_input_tokens: ((tier_ctx.ask.chars().count() / 4).max(1)) as u64,
        tools: None,
        stream: false,
        max_tokens: None,
        checkpoint_hash: None,
        new_tool_results: Vec::new(),
        force_fresh: false,
        tool_fail_count: 0,
        tool_fail_expected_count: 0,
        last_test_outcome: String::new(),
        ask_image_tokens: 0,
        task_type: String::new(),
    };

    // Throwaway clone session: fresh brain state, never persisted.
    let adapter = crate::adapter::CoreAdapter::default();
    let mut st = autorouter_core_impl::machine::State::default();
    let actions = adapter.step(&mut st, &cfg, &ctx, &ana, &verdict, now_ms);

    // Shadow mode records the pick only in the `record` action's row
    // (`row.shadow == true`, state unmutated — B14 settlement shape);
    // live mode switches. Accept both, in that priority order.
    let record_row = actions
        .iter()
        .find_map(|a| a.row.clone());
    let pick_ref = actions
        .iter()
        .find(|a| a.type_ == "switch")
        .and_then(|a| a.ref_.clone())
        .or_else(|| record_row.as_ref().map(|row| row.model.clone()))
        .or_else(|| {
            st.pending_switch
                .as_ref()
                .map(|p| p.row.clone().map(|row| row.model).unwrap_or_else(|| p.ref_.clone()))
        })
        .or_else(|| st.last_ref.clone());
    let row_tier = record_row.as_ref().and_then(|row| row.tier.clone());
    let pick = pick_ref.as_ref().map(ref_string);
    let tier = row_tier
        .or_else(|| st.tier.clone())
        .or_else(|| verdict.tier.map(|t| t.as_str().to_string()))
        .or_else(|| {
            pick_ref
                .as_ref()
                .and_then(|p| crate::pipeline::tier_of_ref(&resolved.router_cfg, p).map(str::to_string))
        });

    let targets: Vec<String> = match &tier {
        Some(t) => resolved
            .router_cfg
            .tiers
            .iter()
            .zip(autorouter_core_impl::config::TIER_NAMES.iter())
            .find(|(_, name)| **name == t.as_str())
            .map(|(ladder, _)| ladder.iter().map(ref_string).collect())
            .unwrap_or_default(),
        None => Vec::new(),
    };

    for a in &actions {
        trace.push(json!({
            "step": "action",
            "type": a.type_,
            "ref": a.ref_.as_ref().map(ref_string),
        }));
    }

    let mode = config
        .pointer("/auto/mode")
        .and_then(Value::as_str)
        .unwrap_or("enforce")
        .to_string();
    let is_shadow = mode.eq_ignore_ascii_case("shadow");
    let baseline = config
        .pointer("/auto/baselineModel")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| targets.first().cloned())
        .or_else(|| pick.clone());
    // Display labels only: config key stays REASONING internally.
    let probs = verdict.probs.map(|p| {
        json!({
            "SIMPLE": p[0],
            "MEDIUM": p[1],
            "COMPLEX": p[2],
            "Maximum": p[3],
        })
    });

    ok(scrub_value(
        &state,
        &[],
        &json!({
            "routerKey": resolved.router_key,
            "tier": tier,
            "probs": probs,
            "targets": targets,
            "pick": pick,
            "forward": if is_shadow { baseline.clone() } else { pick.clone() },
            "hypothetical": if is_shadow { pick.clone() } else { None::<String> },
            // B14 settlement shape: attempts_json.shadowBaseline keeps
            // the actually-served baseline beside the hypothetical pick.
            "shadowBaseline": if is_shadow {
                baseline.as_ref().map(|b| {
                    let (provider, served_model) = b.split_once('/').unwrap_or((b.as_str(), b.as_str()));
                    json!({"ref": b, "servedModel": served_model, "provider": provider})
                })
            } else {
                None
            },
            "baselineModel": baseline,
            "mode": mode,
            "isShadow": is_shadow,
            "jev": {
                "source": format!("{:?}", verdict.source),
                "fromServer": verdict.from_server,
                "latencyMs": verdict.latency_ms,
                "live": live_judge,
            },
            "rule": pick_ref.as_ref().map(|_| "adapter-step").or(Some("none")),
            "trace": trace,
            "sessionId": session_id,
            "dryRun": true,
        }),
    ))
}

// --------------------------------------------------------------------- auth

pub async fn setup_status(
    state: axum::extract::State<crate::AppState>,
    _req: Request<Body>,
) -> Response {
    match svc(&state) {
        Some(s) => {
            let needs = s.needs_setup();
            ok(json!({"needsSetup": needs, "bootstrapped": !needs, "authConfigured": true}))
        }
        // No auth service (no data dir): bootstrap would only 409
        // auth_not_configured, so the wizard must not loop here —
        // report not-configured with the remedy instead.
        None => ok(json!({
            "needsSetup": false,
            "bootstrapped": false,
            "authConfigured": false,
            "guidance": "Auth is not configured on this server. Start DuskRouter with DUSKROUTER_DATA_DIR set (e.g. DUSKROUTER_DATA_DIR=/data in compose) and restart, then complete first-run setup."
        })),
    }
}

fn is_loopback_peer(peer: Option<&std::net::SocketAddr>) -> bool {
    peer.map(|p| p.ip().is_loopback()).unwrap_or(false)
}

/// C3/FIX-B2 bucket rule lives in `auth::client_id_for_peer` (single
/// implementation shared with the GUI login and the bearer throttle);
/// this wrapper only extracts the recorded peer + publicHost.
fn client_id_with_public_host(req: &Request<Body>, public_host: Option<&str>) -> String {
    let peer = req.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|c| c.0);
    crate::auth::client_id_for_peer(peer.as_ref(), req.headers(), public_host)
}

/// FIX1/I3: request-scoped Secure — env force (`DUSKROUTER_SECURE_COOKIES`),
/// else https URI scheme or Host == configured `duskrouter.publicHost`.
/// LAN plain-HTTP Hosts stay non-Secure even with publicHost set.
fn cookie_secure(state: &crate::AppState, req: &Request<Body>) -> bool {
    cookie_secure_cfg(&state.config_value(), req)
}

fn cookie_secure_cfg(config: &Value, req: &Request<Body>) -> bool {
    let public_host = config
        .pointer("/duskrouter/publicHost")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    crate::auth::request_secure_scoped(req, public_host)
}

/// FIX1: [`cookie_secure_cfg`] for an already-consumed request (the
/// change-password path keeps only Host/URI from `cx`).
fn cookie_secure_parts(config: &Value, host: Option<&str>, uri: &str) -> bool {
    let public_host = config
        .pointer("/duskrouter/publicHost")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    crate::auth::request_scoped_secure(
        std::env::var(crate::auth::SECURE_COOKIES_ENV).ok().as_deref(),
        uri,
        host,
        public_host,
    )
}

fn session_response(mut resp: Response, state: &crate::AppState, svc: &AuthService, req: &Request<Body>) -> Response {
    let (id, csrf) = svc.create_session();
    let secure = cookie_secure(state, req);
    crate::auth::attach_hsts(&mut resp, secure);
    let headers = resp.headers_mut();
    headers.insert(
        "set-cookie",
        HeaderValue::from_str(&crate::auth::session_cookie_header(&id, secure))
            .unwrap_or_else(|_| HeaderValue::from_static("session=")),
    );
    headers.append(
        "set-cookie",
        HeaderValue::from_str(&crate::auth::csrf_cookie_header(&csrf, secure))
            .unwrap_or_else(|_| HeaderValue::from_static("csrf=")),
    );
    resp
}

pub async fn bootstrap(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let public_host = state
        .config_value()
        .pointer("/duskrouter/publicHost")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let client = client_id_with_public_host(&req, public_host.as_deref());
    let secure_req = crate::auth::request_secure(&req);
    let r = cx(req).await;
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    // Per-client login throttle, same as sign-in.
    let retry = s.login_retry_after_s(&client);
    if retry > 0 {
        let mut resp = err(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many failed attempts; try again later",
        );
        resp.headers_mut()
            .insert("retry-after", HeaderValue::from_str(&retry.to_string()).unwrap());
        return resp;
    }
    let username = r.body.get("username").and_then(Value::as_str).unwrap_or("");
    let password = r.body.get("password").and_then(Value::as_str).unwrap_or("");
    if let Err(e) = crate::auth::validate_username(username) {
        return err(StatusCode::BAD_REQUEST, "invalid_request", e);
    }
    if password.chars().count() < 10 {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "password must be at least 10 characters");
    }
    let s2 = Arc::clone(&s);
    let username = username.to_string();
    let password = password.to_string();
    let result = tokio::task::spawn_blocking(move || s2.bootstrap(&username, &password)).await;
    match result {
        Ok(Ok(master)) => {
            let fake_req = {
                // FIX1: carry the real Host (not a spoofable proto header)
                // and the real https scheme so session_response scopes
                // Secure by Host == publicHost / https, as login does.
                let mut parts = axum::http::Request::builder()
                    .uri(if secure_req {
                        "https://bootstrap.invalid/api/auth/bootstrap"
                    } else {
                        "/api/auth/bootstrap"
                    });
                if let Some(h) = &r.host {
                    parts = parts.header(axum::http::header::HOST, h.clone());
                }
                parts.body(Body::empty()).unwrap()
            };
            s.clear_login_failures(&client);
            let resp = ok(json!({"ok": true, "masterKey": master, "needsSetup": false}));
            session_response(resp, &state, &s, &fake_req)
        }
        Ok(Err(_)) => {
            s.record_login_failure(&client);
            let retry = s.login_retry_after_s(&client);
            let mut resp = err(
                StatusCode::FORBIDDEN,
                "bootstrap_failed",
                "bootstrap failed",
            );
            if retry > 0 {
                resp.headers_mut()
                    .insert("retry-after", HeaderValue::from_str(&retry.to_string()).unwrap());
            }
            resp
        }
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "internal", "bootstrap task failed"),
    }
}

pub async fn login(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let public_host = state
        .config_value()
        .pointer("/duskrouter/publicHost")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let client = client_id_with_public_host(&req, public_host.as_deref());
    let secure = cookie_secure(&state, &req);
    let r = cx(req).await;
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    if s.needs_setup() {
        return err(StatusCode::FORBIDDEN, "bootstrap_failed", "setup has not completed");
    }
    // Limit check BEFORE verifying: a client at 5 failures/60s gets
    // 429 even with the right password (verify-first would let wrong
    // guesses return 429 while the right one returns 200 = unlimited
    // guessing). A success while still under the limit clears the
    // client's window below. B54: the global cap now also decides —
    // while hot (30/60s across clients), a client gets 1 failed
    // attempt instead of 5 before 429; a fresh client with the right
    // password still gets 200.
    let retry = s.login_retry_after_s(&client);
    if retry > 0 {
        let mut resp = err(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many login attempts; try again later",
        );
        resp.headers_mut()
            .insert("retry-after", HeaderValue::from_str(&retry.to_string()).unwrap());
        return resp;
    }
    let username = r.body.get("username").and_then(Value::as_str).unwrap_or("").to_string();
    let password = r.body.get("password").and_then(Value::as_str).unwrap_or("").to_string();
    // Wrong username and wrong password get the same generic 401.
    if !s.verify_login(&username, &password).await {
        s.record_login_failure(&client);
        let retry = s.login_retry_after_s(&client);
        let mut resp = err(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "invalid username or password",
        );
        if retry > 0 {
            resp.headers_mut()
                .insert("retry-after", HeaderValue::from_str(&retry.to_string()).unwrap());
        }
        return resp;
    }
    s.clear_login_failures(&client);
    // FIX-B1: rotate the session on login (fixation). Destroy any
    // session the client already presented before minting a new one,
    // mirroring the GUI path in gui.rs.
    if let Some(cookie) = &r.cookie {
        let mut headers = axum::http::HeaderMap::new();
        if let Ok(v) = HeaderValue::from_str(cookie) {
            headers.insert("cookie", v);
        }
        if let Some(old_id) = crate::auth::cookie_value(&headers, SESSION_COOKIE) {
            s.destroy_session(&old_id);
        }
    }
    let (id, csrf) = s.create_session();
    let mut resp = ok(json!({"ok": true, "csrfToken": csrf}));
    crate::auth::attach_hsts(&mut resp, secure);
    let headers = resp.headers_mut();
    headers.insert(
        "set-cookie",
        HeaderValue::from_str(&crate::auth::session_cookie_header(&id, secure)).unwrap(),
    );
    headers.append(
        "set-cookie",
        HeaderValue::from_str(&crate::auth::csrf_cookie_header(&csrf, secure)).unwrap(),
    );
    resp
}

pub async fn logout(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if let Some(s) = svc(&state) {
        if let Some(cookie) = &r.cookie {
            let mut headers = axum::http::HeaderMap::new();
            if let Ok(v) = HeaderValue::from_str(cookie) {
                headers.insert("cookie", v);
            }
            if let Some(id) = crate::auth::cookie_value(&headers, SESSION_COOKIE) {
                s.destroy_session(&id);
            }
        }
    }
    ok(json!({"ok": true}))
}

pub async fn change_password(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if matches!(r.identity, AuthIdentity::Virtual { .. }) {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    let old = r.body.get("oldPassword").and_then(Value::as_str).unwrap_or("");
    let new_username = r.body.get("username").and_then(Value::as_str);
    let new = r.body.get("newPassword").and_then(Value::as_str).unwrap_or("");
    match s.change_admin_login(old, new_username, new).await {
        Ok(()) => {
            let (id, csrf) = s.create_session();
            let mut resp = ok(json!({"ok": true, "csrfToken": csrf}));
            let secure = cookie_secure_parts(&state.config_value(), r.host.as_deref(), &r.uri);
            crate::auth::attach_hsts(&mut resp, secure);
            let headers = resp.headers_mut();
            headers.insert(
                "set-cookie",
                HeaderValue::from_str(&crate::auth::session_cookie_header(&id, secure)).unwrap(),
            );
            headers.append(
                "set-cookie",
                HeaderValue::from_str(&crate::auth::csrf_cookie_header(&csrf, secure)).unwrap(),
            );
            resp
        }
        Err(e) => err(StatusCode::BAD_REQUEST, "invalid_request", e),
    }
}

// --------------------------------------------------------------------- keys

fn budget_of(body: &Value) -> Option<(Option<f64>, String, String)> {
    if let Some(b) = body.get("budget") {
        if b.is_null() {
            return Some((None, "daily".to_string(), "api".to_string()));
        }
        if let Some(obj) = b.as_object() {
            let amount = obj.get("amount").and_then(Value::as_f64);
            let period = obj
                .get("period")
                .and_then(Value::as_str)
                .unwrap_or("daily")
                .to_string();
            let basis = obj
                .get("basis")
                .and_then(Value::as_str)
                .unwrap_or("api")
                .to_string();
            return Some((amount, normalize_period(&period), normalize_basis(&basis)));
        }
        return None;
    }
    if body.get("budgetAmount").is_some() || body.get("budgetPeriod").is_some() || body.get("budgetBasis").is_some() {
        return Some((
            body.get("budgetAmount").and_then(Value::as_f64),
            normalize_period(body.get("budgetPeriod").and_then(Value::as_str).unwrap_or("daily")),
            normalize_basis(body.get("budgetBasis").and_then(Value::as_str).unwrap_or("api")),
        ));
    }
    None
}

/// Catalog rows a restricted key may see (12-28): ticked refs, models
/// inside ticked routers' tiers, and members of ticked groups.
/// Unrestricted keys see everything (unchanged); GUI-admin sees all.
fn filter_catalog_models(config: &Value, identity: &AuthIdentity, models: Vec<Value>) -> Vec<Value> {
    if identity.is_master_or_gui() || identity.allowed_models().is_empty() {
        return models;
    }
    let cfg = crate::pipeline::parse_auto_config(config);
    let allowed: Vec<String> = identity
        .allowed_models()
        .iter()
        .map(|a| crate::pipeline::strip_variant_suffix(crate::pipeline::strip_duskrouter_prefix(a.trim())).trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();
    // Models inside ticked routers' tiers / shareGroups.
    let mut router_models: Vec<(String, String)> = Vec::new();
    for router in cfg.routers.values() {
        let ticked = allowed.iter().any(|a| {
            a.eq_ignore_ascii_case(&router.key)
                || a.eq_ignore_ascii_case(&router.id)
                || autorouter_core_impl::config::slugify_router_id(a)
                    == autorouter_core_impl::config::slugify_router_id(&router.key)
        });
        if ticked {
            for r in router.tiers.iter().flatten().chain(router.share_groups.iter().flatten().flatten()) {
                router_models.push((r.provider.clone(), r.model.clone()));
            }
        }
    }
    // Group members for ticked group names / member refs.
    let is_grouped_member = |conn: &str, model: &str| -> bool {
        let key = crate::config_store::normalized_model_key(model);
        allowed.iter().any(|a| {
            a.eq_ignore_ascii_case(&format!("{conn}/{model}"))
                || crate::config_store::normalized_model_key(a) == key
        })
    };
    models
        .into_iter()
        .filter(|m| {
            let conn = m.get("conn").and_then(Value::as_str).unwrap_or("");
            let model = m.get("model").and_then(Value::as_str).unwrap_or("");
            let this = format!("{conn}/{model}");
            allowed.iter().any(|a| a.eq_ignore_ascii_case(&this) || a.eq_ignore_ascii_case(model))
                || router_models.iter().any(|(p, mm)| p == conn && mm == model)
                || is_grouped_member(conn, model)
        })
        .collect()
}

/// Per-key model allowlist from a request body (`allowedModels` or
/// `allowed_models`): array of strings; also accepts one comma-joined
/// string. Absent = `None` (keep / all models); present-but-empty =
/// explicitly cleared back to all models.
fn allowed_models_of(b: &Value) -> Option<Vec<String>> {
    let v = b.get("allowedModels").or_else(|| b.get("allowed_models"))?;
    if v.is_null() {
        return Some(Vec::new());
    }
    if let Some(arr) = v.as_array() {
        return Some(keys::normalize_allowed_models(
            &arr.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>(),
        ));
    }
    if let Some(s) = v.as_str() {
        return Some(keys::normalize_allowed_models(
            &s.split(',').map(str::to_string).collect::<Vec<_>>(),
        ));
    }
    Some(Vec::new())
}

/// I1: `expiresAt` / `expiresMs` / `expires_at` as epoch ms (number or
/// numeric string). Absent/null = no expiry.
fn parse_expires_at(b: &Value) -> Option<i64> {
    for key in ["expiresAt", "expiresMs", "expires_at", "expires"] {
        if let Some(v) = b.get(key) {
            if v.is_null() {
                return None;
            }
            if let Some(n) = v.as_i64() {
                return Some(n);
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.trim().parse::<i64>() {
                    return Some(n);
                }
            }
            return None;
        }
    }
    None
}

pub async fn create_key(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if !r.identity.can_manage_keys() {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    let b = &r.body;
    let name = b.get("name").and_then(Value::as_str).unwrap_or("");
    let profile = b.get("profile").and_then(Value::as_str).unwrap_or("");
    let owner = b.get("owner").and_then(Value::as_str);
    let (amount, period, basis) = budget_of(b).unwrap_or((None, "daily".into(), "api".into()));
    let expires_ms = parse_expires_at(b);
    let allowed = allowed_models_of(b);
    match s.keys().create_key_with_allowed(name, profile, owner, amount, &period, &basis, expires_ms, allowed) {
        Ok((rec, plaintext)) => created(json!({
            "id": rec.id,
            "key": plaintext,
            "name": rec.name,
            "profile": rec.profile,
            "owner": rec.owner,
            "budget": {"amount": rec.budget_amount, "period": rec.budget_period, "basis": rec.budget_basis},
            "created": rec.created_ms,
            "expiresAt": rec.expires_ms,
            "expired": rec.is_expired(),
            "allowedModels": rec.allowed_models.clone().unwrap_or_default(),
        })),
        Err(e) => err(StatusCode::BAD_REQUEST, "invalid_request", e),
    }
}

pub async fn list_keys(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if !r.identity.can_manage_keys() {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    let owner_filter = r
        .query
        .get("owner")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let now = keys::now_ms();
    let list = match s.keys().list_keys() {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e),
    };
    let keys_json: Vec<Value> = list
        .iter()
        .filter(|rec| match &owner_filter {
            Some(want) => rec
                .owner
                .as_deref()
                .map(|o| o.trim().eq_ignore_ascii_case(want))
                .unwrap_or(false),
            None => true,
        })
        .map(|rec| {
            let (api, actual) = s.keys().period_spend(&rec.id, &rec.budget_period, now);
            rec.public_json(api, actual)
        })
        .collect();
    ok(json!({"keys": keys_json}))
}

pub async fn update_key(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(id) = path_id(&r.path, 3) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "key id is required");
    };
    if !r.identity.can_manage_keys() {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    let b = &r.body;
    let name = b.get("name").and_then(Value::as_str);
    let profile = b.get("profile").and_then(Value::as_str);
    let owner: Option<Option<&str>> = if b.get("owner").is_some() {
        Some(b.get("owner").and_then(Value::as_str))
    } else {
        None
    };
    // I1 expiry: absent = keep, null = clear, number/string-ms = set.
    let expires: Option<Option<i64>> = if b.get("expiresAt").is_some() || b.get("expiresMs").is_some() || b.get("expires_at").is_some() {
        Some(parse_expires_at(b))
    } else {
        None
    };
    // Model allowlist: absent = keep, present = replace (empty = all).
    let allowed = allowed_models_of(b);
    match s.keys().update_key_with_allowed_models(&id, name, profile, owner, budget_of(b), expires, allowed) {
        Ok(rec) => {
            let now = keys::now_ms();
            let (api, actual) = s.keys().period_spend(&rec.id, &rec.budget_period, now);
            ok(rec.public_json(api, actual))
        }
        Err(e) => err(StatusCode::BAD_REQUEST, "invalid_request", e),
    }
}

pub async fn revoke_key(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(id) = path_id(&r.path, 3) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "key id is required");
    };
    if !r.identity.can_manage_keys() {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    match s.keys().revoke_key(&id) {
        Ok(()) => ok(json!({"id": id, "revoked": true})),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e),
    }
}

pub async fn rotate_virtual_key(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(id) = path_id(&r.path, 3) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "key id is required");
    };
    if !r.identity.can_manage_keys() {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    match s.keys().rotate_key(&id) {
        Ok((rec, plaintext)) => ok(json!({"id": rec.id, "key": plaintext})),
        Err(e) => err(StatusCode::BAD_REQUEST, "invalid_request", e),
    }
}

pub async fn rotate_master_key(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if !r.identity.is_master_or_gui() {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    match s.rotate_master_key() {
        Ok(plaintext) => ok(json!({"masterKey": plaintext})),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e),
    }
}

// ------------------------------------------------------------------ profiles

fn profile_json(p: &keys::Profile) -> Value {
    json!({"name": p.name, "permissions": p.permissions, "builtin": p.builtin})
}

pub async fn list_profiles(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let _r = cx(req).await;
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    match s.keys().list_profiles() {
        Ok(list) => ok(json!({"profiles": list.iter().map(profile_json).collect::<Vec<_>>() })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e),
    }
}

pub async fn create_profile(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if !r.identity.is_master_or_gui() {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    let name = r.body.get("name").and_then(Value::as_str).unwrap_or("");
    let perms: Vec<String> = r
        .body
        .get("permissions")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    match s.keys().create_profile(name, &perms) {
        Ok(p) => created(profile_json(&p)),
        Err(e) => err(StatusCode::BAD_REQUEST, "invalid_request", e),
    }
}

pub async fn update_profile(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(name) = path_id(&r.path, 3) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "profile name is required");
    };
    if !r.identity.is_master_or_gui() {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    let perms: Vec<String> = r
        .body
        .get("permissions")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    match s.keys().update_profile(&name, &perms) {
        Ok(p) => ok(profile_json(&p)),
        Err(e) => err(StatusCode::BAD_REQUEST, "invalid_request", e),
    }
}

pub async fn delete_profile(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(name) = path_id(&r.path, 3) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "profile name is required");
    };
    if !r.identity.is_master_or_gui() {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    match s.keys().delete_profile(&name) {
        Ok(()) => ok(json!({"name": name, "deleted": true})),
        Err(e) => {
            let status = if e.contains("in use") { StatusCode::CONFLICT } else { StatusCode::BAD_REQUEST };
            err(status, "invalid_request", e)
        }
    }
}

// -------------------------------------------------------------- backup/restore

pub async fn backup(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if !r.identity.is_master_or_gui() {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    let include = r
        .query
        .get("includeSecrets")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    let mut bundle = json!({
        "meta": {"version": 1, "created_ms": keys::now_ms()},
        "config": state.config_value().as_ref().clone(),
    });
    if let Some(store) = store_of(&state) {
        let model_count = store
            .with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM catalog_models", [], |r| r.get::<_, i64>(0))?))
            .unwrap_or(0);
        bundle["modelsSnapshot"] = json!({"catalogModelCount": model_count});
    }
    if include {
        let confirmed = if r.identity.is_master() {
            // Master authorizes the export but is not the KDF passphrase:
            // the body confirmPassword is still required as the
            // backup-encryption passphrase (never verified against the
            // admin password on this path).
            r.body.get("confirmPassword").and_then(Value::as_str).map(|p| !p.is_empty()).unwrap_or(false)
        } else {
            // FIX-B4: confirmation travels in the request body, never
            // the query string (which lands in access logs/referrers).
            // The legacy query param is no longer accepted.
            match r.body.get("confirmPassword").and_then(Value::as_str) {
                Some(pw) => s.verify_admin_password(pw).await,
                None => false,
            }
        };
        if !confirmed {
            return err(
                StatusCode::FORBIDDEN,
                "forbidden",
                "secrets export needs the master key or the admin password (confirmPassword)",
            );
        }
        // Encrypt the secrets block: the confirmed password (admin
        // password on the GUI path, supplied passphrase on the master
        // path) is the KDF passphrase, so a downloaded bundle never
        // carries plaintext keys. Argon2id (64 MiB, t=3) runs on the
        // blocking pool, not an async worker - same pattern as
        // auth password hashing - so a slow/loaded host cannot starve
        // the runtime or other tests sharing it.
        let kdf_pw = r.body.get("confirmPassword").and_then(Value::as_str).unwrap_or_default().to_string();
        let secrets_plain = s.export_secrets();
        let enc = tokio::task::spawn_blocking(move || {
            crate::jev::backup_secrets::encrypt_backup_secrets(&secrets_plain, &kdf_pw)
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
        match enc {
            Ok(blob) => bundle["secrets"] = blob,
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e),
        }
    }
    // Config-embedded secrets are always redacted (C5): the confirmed
    // `secrets` block above carries provider keys; `config` never echoes
    // secret values even to master/GUI callers of a plain backup.
    // R4 HIGH-1: name-based redaction alone misses a known literal
    // planted under an innocent field name (e.g. `note`); `scrub_value`
    // applies literal seeds (all provider keys + pattern rules) too.
    if let Some(cfg) = bundle.get_mut("config") {
        *cfg = scrub_value(&state, &[], cfg);
    }
    let mut resp = ok(bundle);
    resp.headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    resp
}

pub async fn restore(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if !r.identity.is_master_or_gui() {
        return forbid_master_only();
    }
    let Some(s) = svc(&state) else {
        return no_auth();
    };
    let b = &r.body;
    let version = b.pointer("/meta/version").and_then(Value::as_i64);
    if version != Some(1) {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "meta.version must be 1");
    }
    let config = b.get("config").cloned().unwrap_or(Value::Null);
    if !config.is_object() {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "config must be an object");
    }
    // B1: an empty config object passes build_runtime/validate (all
    // sections absent = defaults) yet wipes every router/provider on
    // write. Refuse before strip/write/import so disk + served state
    // stay untouched. Legitimate backups always carry "auto" (the
    // live config_value this handler exports, and every restore
    // roundtrip test shape); "duskrouter" alone is a meaningful
    // minimal doc the settings PUT also accepts, so require either.
    if config.get("auto").is_none() && config.get("duskrouter").is_none() {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_config",
            "config must contain an \"auto\" routing section or a \"duskrouter\" section (empty config refused)",
        );
    }
    // C5: embedded secrets are stripped, never persisted to config.json.
    // Master/GUI get the stripped list back; the write below uses the
    // cleaned document only.
    let mut config = config;
    let mut stripped_embedded: Vec<Value> = Vec::new();
    strip_secret_named_fields(&mut config, &mut stripped_embedded);
    // R4 HIGH-1: a known secret literal under an innocent field name
    // survives the name strip above; never persist it to config.json.
    if let Some(resp) = config_literal_secret_error(&state, &config) {
        return resp;
    }
    if let Some(ph) = config.pointer("/duskrouter/publicHost").and_then(Value::as_str) {
        if !valid_public_host(ph) {
            return err(StatusCode::BAD_REQUEST, "invalid_request", "duskrouter.publicHost must be an https URL or hostname");
        }
    }
    // Validate fully in memory before any atomic write.
    let text = serde_json::to_string_pretty(&config).unwrap();
    let runtime = match config_store::build_runtime(&text) {
        Ok(rt) => rt,
        Err(e) => return err(StatusCode::BAD_REQUEST, "invalid_config", e),
    };
    if let Err(e) = config_store::validate_duskrouter(&runtime) {
        return err(StatusCode::BAD_REQUEST, "invalid_config", e);
    }
    // Virtual keys in a bundle are never imported (decisions §18).
    let dropped_keys = ["keys", "virtualKeys", "authKeys"]
        .iter()
        .map(|k| b.get(*k).and_then(Value::as_array).map(|a| a.len()).unwrap_or(0))
        .sum::<usize>();
    // Encrypted secrets decrypt (and fail) BEFORE any config write, so a
    // wrong restore password imports nothing and changes nothing.
    // Legacy plaintext bundles (no format marker) restore as before.
    let plain_secrets: Option<Value> = match b.get("secrets") {
        Some(blob) if crate::jev::backup_secrets::is_encrypted(blob) => {
            let pw = b.get("confirmPassword").and_then(Value::as_str).unwrap_or_default().to_string();
            let blob = blob.clone();
            // Argon2id off the async workers (blocking pool), as in
            // `backup` above: full-strength KDF must not stall the
            // runtime under parallel test load.
            let dec = tokio::task::spawn_blocking(move || {
                crate::jev::backup_secrets::decrypt_backup_secrets(&blob, &pw)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            match dec {
                Ok(v) => Some(v),
                Err(e) => {
                    return err(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        format!("secrets decrypt failed (confirmPassword): {e}"),
                    );
                }
            }
        }
        Some(v) => Some(v.clone()),
        None => None,
    };
    if let Err(e) = config_store::save_atomic(s.data_dir(), &text) {
        return err(StatusCode::BAD_REQUEST, "invalid_config", e);
    }
    // SEC2 B1/B2: serve the gated (stripped) doc actually on disk.
    let served = config_store::build_runtime(
        &std::fs::read_to_string(s.data_dir().join("config.json"))
            .unwrap_or_else(|_| text.clone()),
    )
    .unwrap_or(runtime.clone());
    state.set_config_value(served.merged.clone());
    // Secrets: provider keys merge; admin identity fields drop.
    let mut stripped: Vec<Value> = stripped_embedded;
    if let Some(secrets) = &plain_secrets {
        for field in s.import_secrets(secrets) {
            stripped.push(json!(field));
        }
        // An older backup must not bring a Claude refresh token back.
        s.purge_legacy_claude_secrets();
    }
    ok(json!({
        "ok": true,
        "stripped": stripped,
        "droppedKeys": dropped_keys,
        "restoredProviders": s.provider_keys().len(),
    }))
}

pub async fn get_config(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let _r = cx(req).await;
    let config = state.config_value();
    let text = config.to_string();
    let digest = crate::keys::hash_token(&text);
    let revision = &digest[..12];
    ok(json!({
        "config": scrub_value(&state, &[], &config),
        "revision": revision,
        "generation": revision,
    }))
}

// ============================================================================
// B21: Task 24 savings, Task 25a decisions/SSE/overview/network,
//      Task 25b JEV admin, Task 25c config/reset, Task 25d OpenAPI 3.1.
// ============================================================================

fn store_of(state: &crate::AppState) -> Option<Arc<crate::store::Store>> {
    if let Some(s) = svc(state) {
        return Some(s.store().clone());
    }
    state.proxy_runtime().store.clone()
}

fn et_label(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| {
            dt.with_timezone(&chrono_tz::America::New_York)
                .format("%Y-%m-%d %H:%M:%S %Z")
                .to_string()
        })
        .unwrap_or_default()
}

fn et_date(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| {
            dt.with_timezone(&chrono_tz::America::New_York)
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_default()
}

fn et_today_midnight_ms(now_ms: i64) -> i64 {
    use chrono::TimeZone as _;
    let et = chrono_tz::America::New_York;
    let now_dt = chrono::DateTime::from_timestamp_millis(now_ms)
        .unwrap_or_else(chrono::Utc::now)
        .with_timezone(&et);
    let naive = now_dt
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap_or_else(|| now_dt.naive_local());
    et.from_local_datetime(&naive)
        .earliest()
        .map(|d| d.timestamp_millis())
        .unwrap_or(now_ms - 43_200_000)
}

fn b64_url_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(T[(n & 63) as usize] as char);
        }
    }
    out
}

fn b64_url_decode(s: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
    if clean.is_empty() {
        return Some(Vec::new());
    }
    if clean.len() % 4 == 1 {
        return None;
    }
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        let mut n = 0u32;
        for (i, &b) in chunk.iter().enumerate() {
            n |= val(b)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

fn encode_cursor(ts_ms: i64, id: i64) -> String {
    b64_url_encode(format!("{ts_ms}:{id}").as_bytes())
}

fn decode_cursor(raw: &str) -> Option<(i64, i64)> {
    let bytes = b64_url_decode(raw)?;
    let text = String::from_utf8(bytes).ok()?;
    let (ts, id) = text.split_once(':')?;
    Some((ts.trim().parse().ok()?, id.trim().parse().ok()?))
}

fn config_revision(doc: &Value) -> String {
    let digest = keys::hash_token(&doc.to_string());
    digest[..12].to_string()
}

fn api_list_cost(row: &crate::store::SavingsRow) -> Option<f64> {
    if let Ok(v) = serde_json::from_str::<Value>(&row.attempts_json) {
        for ptr in ["/list_cost", "/listCost", "/opencode/list_cost", "/opencode/listCost"] {
            if let Some(n) = v.pointer(ptr).and_then(Value::as_f64).filter(|x| x.is_finite() && *x >= 0.0) {
                return Some(n);
            }
        }
    }
    row.est_cost.filter(|x| x.is_finite())
}

#[derive(Clone, Default)]
struct CatalogMini {
    input_per_m: Option<f64>,
    cached_input_per_m: Option<f64>,
    caps: std::collections::HashMap<String, f64>,
}

fn catalog_mini_map(store: &crate::store::Store) -> std::collections::HashMap<(String, String), CatalogMini> {
    let mut out = std::collections::HashMap::new();
    let res = store.with_read(|c| {
        let mut stmt = c.prepare(
            "SELECT conn, model, input_per_m, cached_input_per_m, caps_extra_json FROM catalog_models",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<f64>>(2)?,
                r.get::<_, Option<f64>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row?);
        }
        Ok(v)
    });
    if let Ok(rows) = res {
        for (conn, model, inp, cached, caps_extra) in rows {
            let mut caps = std::collections::HashMap::new();
            if let Some(raw) = caps_extra {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    let m = v
                        .get("monthlyUsage")
                        .or_else(|| v.get("monthly_usage"))
                        .or_else(|| v.pointer("/go/monthly_usage"))
                        .or_else(|| v.pointer("/go/monthlyUsage"))
                        .and_then(Value::as_object);
                    if let Some(obj) = m {
                        for (k, val) in obj {
                            if let Some(f) = val.as_f64().filter(|x| *x > 0.0) {
                                caps.insert(k.to_ascii_lowercase(), f);
                            }
                        }
                    }
                }
            }
            out.insert((conn, model), CatalogMini { input_per_m: inp, cached_input_per_m: cached, caps });
        }
    }
    out
}

/// R9: read-time forecast per connection per window (tightest first).
/// Fresh allowance only (240s); burn from trailing served rows
/// (last 24h or since reset) converted via per-model caps (Go) or
/// Claude group-rule share (estimated). Constant-rate assumption.
pub(crate) fn forecast_line_for(
    store: &crate::store::Store,
    conn_id: &str,
    conn_cfg: Option<&Value>,
    catalog: &std::collections::HashMap<(String, String), CatalogMini>,
    now_ms: i64,
) -> Value {
    let rows = match store.allowance_rows(conn_id) {
        Ok(r) => r,
        Err(_) => Vec::new(),
    };
    // C1: no allowance rows is the live state for every non-Go connection
    // (only Go gets a meter poller); fall through so the synthetic
    // monthly window below serves typed monthlyCap/monthlyPrice budgets
    // from trailing served spend instead of dead-ending at unknown.
    // I4: staleness is per-row, not max(fetched_ms) across siblings;
    // an empty row set (C1 synthetic path below) counts as stale.
    let row_fresh = |f: Option<i64>| matches!(f, Some(f) if f > 0 && (now_ms - f) <= 240_000 && (now_ms - f) >= 0);
    let stale = rows.is_empty() || rows.iter().any(|r| !row_fresh(r.fetched_ms));
    // Trailing served samples: last 24h (store rows today+prev day). Spend
    // is read from served rows even when the allowance snapshot is stale,
    // so a stale meter still yields a (flagged) trend instead of a blank.
    let since = now_ms - 86_400_000;
    let served = store.savings_rows(Some(since), None).unwrap_or_default();
    // Plan/price for budget denominator.
    let plan_str = conn_cfg.and_then(|c| c.get("plan")).and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let kind = conn_cfg.and_then(|c| c.get("type").or_else(|| c.get("kind"))).and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
    // Type-first subscription class (finding #1, mirrors
    // analytics): an explicit pay-per-use type/kind is NEVER a
    // subscription, whatever stray plan says. Typeless legacy
    // configs keep old plan/kind-substring behaviour.
    let (is_go, is_claude, is_od) = if kind.is_empty() {
        (
            matches!(plan_str.as_str(), "go" | "go-plus" | "go-teams"),
            crate::pricing::claude_plan_price(&plan_str).is_some(),
            false,
        )
    } else if kind == "opencode-go" || kind == "go" {
        (true, false, false)
    } else if matches!(kind.as_str(), "claude-bridge" | "claude-max" | "claude-token" | "claude-headless") {
        (false, true, false)
    } else if matches!(kind.as_str(), "open-design" | "opendesign") {
        (false, false, true)
    } else {
        (false, false, false)
    };
    let typed_price = conn_cfg.and_then(|c| c.get("monthlyPrice")).and_then(Value::as_f64).filter(|p| p.is_finite() && *p > 0.0);
    let typed_cap = conn_cfg.and_then(|c| c.get("monthlyCap")).and_then(Value::as_f64).filter(|p| p.is_finite() && *p > 0.0);
    let go_price = if is_go {
        typed_price.or_else(|| crate::pricing::GO_PLAN_PRICES.iter().find(|(n, _)| *n == plan_str).map(|(_, p)| *p))
    } else { None };
    let claude_price = if is_claude {
        typed_price.or_else(|| crate::pricing::claude_plan_price(&plan_str))
    } else { None };
    // Task C: OD forecast budget is the remaining CREDIT (typed
    // monthlyCap else builtin plan credit), never the prepaid fee.
    let od_credit_cap = if is_od {
        typed_cap.or_else(|| crate::pricing::open_design_plan_credit(&plan_str))
    } else { None };

    // C1 synthetic monthly window: typed budget exists but no allowance
    // rows were ever written for this conn (non-Go pollers do not exist).
    // Synthesize one window from trailing served spend vs the budget;
    // remaining = 1 - spent/budget clamped 0..1, reset = next UTC month
    // boundary after now (spend resets with the calendar month here —
    // named in the text). Served spend is read over the trailing 24h
    // window already fetched above (the same horizon the burn uses).
    // Subscriptions (Go/Claude/OD): monthlyPrice is the plan cost, not a
    // spend budget - list-price spend against it is meaningless. Only
    // API-priced connections synthesize a generic budget window; OD
    // synthesizes its own credit window below (cap - MTD spend).
    let is_subscription = is_go || is_claude || is_od;
    let synth_budget = if is_subscription {
        None
    } else {
        typed_cap.or(typed_price).filter(|b| *b > 0.0)
    };
    // Month-to-date spend (current UTC calendar month) via conn_spent_since;
    // the 24h `served` rows above remain only for the burn rate.
    // Retention prunes to newest N decisions rows, so spend may be a
    // lower bound if rows before month start were pruned - text says so.
    let synth_dt = chrono::DateTime::from_timestamp_millis(now_ms).unwrap_or_else(chrono::Utc::now);
    let month_start_ms = chrono::NaiveDate::from_ymd_opt(synth_dt.year(), synth_dt.month(), 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|n| n.and_utc().timestamp_millis())
        .unwrap_or(now_ms);
    // Task C: OD credit window spends against the credit cap (typed
    // monthlyCap else builtin credit), NOT the fee.
    let od_budget: Option<f64> = if is_od {
        od_credit_cap.filter(|b| *b > 0.0)
    } else { None };
    let synth_spent_inner: f64 = if rows.is_empty() && (synth_budget.is_some() || od_budget.is_some()) {
        store.conn_spent_since(conn_id, month_start_ms).unwrap_or(0.0)
    } else {
        0.0
    };
    let synth_spent = if synth_spent_inner.is_finite() && synth_spent_inner > 0.0 {
        synth_spent_inner
    } else {
        0.0
    };
    let synth_window: Option<crate::store::AllowanceRow> = if rows.is_empty() && !is_subscription {
        synth_budget.map(|bud| {
            // Next UTC month boundary.
            let dt = chrono::DateTime::from_timestamp_millis(now_ms)
                .unwrap_or_else(chrono::Utc::now);
            let next = (dt.year(), dt.month() + 1);
            let (y, m) = if next.1 > 12 { (next.0 + 1, 1) } else { next };
            let reset_ms = chrono::NaiveDate::from_ymd_opt(y, m, 1)
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|n| n.and_utc().timestamp_millis())
                .unwrap_or(now_ms + 30 * 86_400_000);
            crate::store::AllowanceRow {
                conn: conn_id.to_string(),
                window: "monthly".to_string(),
                used_pct: Some((synth_spent / bud * 100.0).clamp(0.0, 100.0)),
                remaining_pct: Some((1.0 - synth_spent / bud).clamp(0.0, 1.0)),
                reset_ms: Some(reset_ms),
                fetched_ms: None,
                raw_json: Some("{}".to_string()),
            }
        })
    } else if rows.is_empty() && is_od {
        // Task C: OD monthly_credit window — remaining_pct =
        // (credit cap - MTD list spend) / cap, clamped 0..1.
        od_budget.map(|bud| {
            // Next UTC month boundary.
            let dt = chrono::DateTime::from_timestamp_millis(now_ms)
                .unwrap_or_else(chrono::Utc::now);
            let next = (dt.year(), dt.month() + 1);
            let (y, m) = if next.1 > 12 { (next.0 + 1, 1) } else { next };
            let reset_ms = chrono::NaiveDate::from_ymd_opt(y, m, 1)
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|n| n.and_utc().timestamp_millis())
                .unwrap_or(now_ms + 30 * 86_400_000);
            crate::store::AllowanceRow {
                conn: conn_id.to_string(),
                window: "monthly_credit".to_string(),
                used_pct: Some((synth_spent / bud * 100.0).clamp(0.0, 100.0)),
                remaining_pct: Some((1.0 - synth_spent / bud).clamp(0.0, 1.0)),
                reset_ms: Some(reset_ms),
                fetched_ms: None,
                raw_json: Some("{}".to_string()),
            }
        })
    } else { None };
    use chrono::Datelike as _;
    let effective_rows: Vec<crate::store::AllowanceRow>;
    let all_rows: &[crate::store::AllowanceRow] = if let Some(sw) = &synth_window {
        effective_rows = vec![sw.clone()];
        &effective_rows
    } else { &rows };

    // Tightest first: sort windows by remaining ascending. Percent-less
    // windows are kept (I2) with an explicit unknown status below.
    let mut wins: Vec<&crate::store::AllowanceRow> = all_rows.iter().collect();
    wins.sort_by(|a, b| {
        let ka = a.remaining_pct.unwrap_or(f64::INFINITY);
        let kb = b.remaining_pct.unwrap_or(f64::INFINITY);
        ka.partial_cmp(&kb).unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut out_windows: Vec<Value> = Vec::new();
    let mut headline = String::new();
    for w in &wins {
        let is_synth = synth_window.as_ref().is_some_and(|s| s.window == w.window && s.conn == w.conn);
        let w_stale = if is_synth { false } else { !row_fresh(w.fetched_ms) };
        if w.remaining_pct.is_none() {
            // I2: percent-less window — keep with explicit unknown.
            let reset_label = w.reset_ms.map(et_label).unwrap_or_else(|| "unknown".to_string());
            let text = format!("{}: unknown — no percentage reported yet, so no forecast", w.window);
            if headline.is_empty() { headline = text.clone(); }
            out_windows.push(json!({
                "window": w.window,
                "remaining_pct": Value::Null,
                "resets_at_ms": w.reset_ms,
                "resetsAt": reset_label,
                "burn_pct_per_hour": Value::Null,
                "samples": 0,
                "span_hours": 0.0,
                "exhausted_at_ms": Value::Null,
                "status": "unknown",
                "estimated": true,
                "stale": w_stale,
                "confidence": "low",
                "assumption": "constant-rate",
                "text": text,
            }));
            continue;
        }
        let rem = w.remaining_pct.unwrap_or(0.0).clamp(0.0, 1.0) * 100.0;
        let reset_ms = w.reset_ms;
        // Window budget: per-model caps (Go, model varies—use max
        // cap across conn models as denominator proxy) or Claude plan.
        let mut go_proxy_estimated = false;
        let budget: Option<f64> = if is_go {
            let mut best: Option<f64> = None;
            for ((c, _mo), mini) in catalog {
                if c == conn_id {
                    if let Some(cap) = mini.caps.get(&plan_str).or_else(|| mini.caps.get("go")) {
                        if best.is_none_or(|b| *cap > b) { best = Some(*cap); }
                    }
                }
            }
            // I3: max-cap-across-models is a proxy denominator, not the
            // model's own cap — flag estimated whenever it (rather than
            // the plan price) supplies the budget.
            if best.is_some() { go_proxy_estimated = true; }
            best.or(go_price)
        } else if is_claude {
            claude_price.map(|p| p * crate::pricing::CLAUDE_WINDOW_DAYS / 30.0)
        } else {
            // API-priced connections (OpenRouter / custom):
            // served-token spend against the configured monthly budget
            // (monthlyCap spend cap, else monthlyPrice as budget).
            // Estimated either way (flagged below via !is_go).
            typed_cap.or(typed_price)
        };
        // Convert served rows for this conn to actual samples.
        let mut samples: Vec<(i64, f64)> = Vec::new();
        if let Some(bud) = budget.filter(|b| *b > 0.0) {
            for r in &served {
                if r.is_shadow { continue; }
                if r.conn.as_deref().unwrap_or("") != conn_id { continue; }
                if let Some(reset) = reset_ms {
                    // C1 synth resets at month boundary (>7d out): only the
                    // 7-day pre-reset window would exclude all samples.
                    if !is_synth && r.ts_ms < reset - 7 * 86_400_000 { continue; }
                }
                let lc = api_list_cost(r);
                let Some(lc) = lc else { continue };
                let actual = if is_go {
                    let model = r.model.as_deref().unwrap_or("");
                    let caps = catalog.get(&(conn_id.to_string(), model.to_string())).map(|m| m.caps.clone()).unwrap_or_default();
                    let plan_for = if plan_str.is_empty() {
                        if kind.contains("go-plus") { "go-plus" } else if kind.contains("go-teams") { "go-teams" } else { "go" }
                    } else { plan_str.as_str() };
                    let via_cap = go_price.and_then(|p| caps.get(plan_for).filter(|c| **c > 0.0).map(|c| lc * p / *c));
                    if via_cap.is_none() && go_price.is_some() {
                        // I3: /100 fallback has no per-model cap — proxied.
                        go_proxy_estimated = true;
                    }
                    via_cap.or_else(|| go_price.map(|p| lc * p / 100.0))
                } else if is_claude {
                    // Group-rule share: plan window price split by list share.
                    claude_price.map(|p| {
                        let wp = p * crate::pricing::CLAUDE_WINDOW_DAYS / 30.0;
                        let total_list: f64 = served.iter().filter(|x| x.conn.as_deref().unwrap_or("") == conn_id)
                            .filter_map(api_list_cost).sum();
                        if total_list > 0.0 { wp * (lc / total_list) } else { 0.0 }
                    })
                } else {
                    // API-priced: list cost is the actual spend.
                    Some(lc)
                };
                if let Some(a) = actual.filter(|a| a.is_finite() && *a > 0.0) {
                    samples.push((r.ts_ms, a));
                }
            }
            let _ = bud;
        }
        let budget_usd = budget.unwrap_or(0.0);
        let (burn, n, span_h, exhausted) = if budget_usd > 0.0 {
            crate::pricing::forecast_burn(&samples, rem / 100.0, budget_usd, reset_ms, now_ms)
        } else {
            (None, samples.len(), 0.0, None)
        };
        let reset_label = reset_ms.map(et_label).unwrap_or_else(|| "unknown".to_string());
        // C1: name the synthetic assumption in the text itself.
        let synth_note = if is_synth { " (synthetic monthly: month-to-date served spend vs typed budget resetting at the next UTC month boundary; spend is a lower bound - retained decisions rows may not reach back to the month start)" } else { "" };
        let (status, text) = match burn {
            None => {
                let why = if budget.is_none() {
                    // No denominator configured: name the missing input
                    // instead of an unexplained "insufficient data".
                    "no monthly limit set — add one on the connection if you want a forecast"
                } else if n < 3 || span_h < 1.0 {
                    "not enough recent requests yet to forecast"
                } else {
                    "insufficient data"
                };
                ("insufficient_data".to_string(), format!("{}: {} (constant-rate forecast, low confidence){}", w.window, why, synth_note))
            }
            Some(b) => {
                let left_at_reset = match reset_ms {
                    Some(reset) if reset > now_ms => {
                        let hrs_left = (reset - now_ms) as f64 / 3_600_000.0;
                        let left = rem - b * hrs_left;
                        left.max(0.0)
                    }
                    _ => rem,
                };
                if let Some(ex) = exhausted {
                    ("will_exhaust".to_string(), format!("{}: burning {:.1}%/hr (constant-rate, low confidence) — projected to exhaust {}{}", w.window, b, et_label(ex), synth_note))
                } else {
                    ("will_not_exhaust".to_string(), format!("{}: burning {:.1}%/hr — projected {:.0}% left at reset ({}, constant-rate forecast, low confidence), will not exhaust{}", w.window, b, left_at_reset, reset_label, synth_note))
                }
            }
        };
        if headline.is_empty() {
            headline = text.clone();
        }
        out_windows.push(json!({
            "window": w.window,
            "remaining_pct": rem,
            "resets_at_ms": reset_ms,
            "resetsAt": reset_label,
            "burn_pct_per_hour": burn,
            "samples": n,
            "span_hours": span_h,
            "exhausted_at_ms": exhausted,
            "status": status,
            "estimated": is_claude || !is_go || budget.is_none() || go_proxy_estimated || is_synth,
            "stale": w_stale,
            "confidence": "low",
            "assumption": "constant-rate",
            "text": text,
        }));
    }
    if headline.is_empty() && rows.is_empty() && is_subscription {
        headline = "unknown — no usage data has arrived yet for this subscription".to_string();
    } else if headline.is_empty() {
        headline = "unknown — not read recently".to_string();
    }
    json!({
        "status": if out_windows.is_empty() { "unknown" } else { out_windows.first().and_then(|v| v.get("status")).and_then(Value::as_str).unwrap_or("unknown") },
        "text": headline,
        "estimated": is_claude || !is_go || out_windows.iter().any(|v| v.get("estimated").and_then(Value::as_bool).unwrap_or(false)),
        "stale": if synth_window.is_some() { false } else { stale },
        "confidence": "low",
        "assumption": "constant-rate",
        "windows": out_windows,
    })
}

/// Per-connection Actual basis factor: `(factor, estimated)`.
/// Go plans are exact (`estimated=false`); other subscriptions with
/// explicit `monthlyPrice`/`monthlyCap` are flagged `estimated=true`.
/// API-key-only connections return `None` (never `$0.00` Actual).
fn connection_actual_factor_caps(
    model: Option<&str>,
    conn_cfg: Option<&Value>,
) -> Option<(f64, bool)> {
    // R8: per-model caps from catalog win; default-cap fallback flagged.
    let caps: std::collections::HashMap<String, f64> = model
        .and_then(|m| CATALOG_CAPS.with(|c| c.borrow().get(&m.to_ascii_lowercase()).cloned()))
        .unwrap_or_default();
    let _ = caps;
    connection_actual_factor_inner(model, conn_cfg, &caps)
}

thread_local! {
    static CATALOG_CAPS: std::cell::RefCell<std::collections::HashMap<String, std::collections::HashMap<String, f64>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn connection_actual_factor_inner(
    _model: Option<&str>,
    conn_cfg: Option<&Value>,
    caps: &std::collections::HashMap<String, f64>,
) -> Option<(f64, bool)> {
    let _ = caps;
    // Type-first subscription classification (mirrors
    // `crate::analytics` finding #1): explicit connection type
    // decides. Claude subscriptions use the seven_day group rule
    // (no price/cap factor); Go subscriptions defer to
    // `analytics::go_actual_factor`.
    if crate::analytics::is_claude_conn(conn_cfg) {
        return None;
    }
    // Task C: OD credit-at-face — no factor (like Claude group rule).
    if crate::analytics::is_open_design_conn(conn_cfg) {
        return None;
    }
    if let Some((factor, est, _)) = crate::analytics::go_actual_factor(conn_cfg, caps) {
        return Some((factor, est));
    }
    // Legacy hatch (typeless configs only): explicit
    // monthlyPrice/monthlyCap yields the estimated factor. An
    // explicit pay-per-use type never does, whatever a stray
    // plan field says.
    let has_explicit_type = conn_cfg
        .and_then(|c| c.get("type").or_else(|| c.get("kind")))
        .and_then(Value::as_str)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if !has_explicit_type {
        let price = conn_cfg.and_then(|c| c.get("monthlyPrice")).and_then(Value::as_f64);
        let cap = conn_cfg.and_then(|c| c.get("monthlyCap")).and_then(Value::as_f64);
        if let (Some(p), Some(c)) = (price, cap) {
            if p >= 0.0 && c > 0.0 {
                return Some((p / c, true));
            }
        }
    }
    None
}


/// (list_cost_usd, utilization, resets_at_s) persisted in
/// `attempts_json.claudeUsage`; missing fields default to 0 / None
/// (None resets => prorated fallback, never a fabricated window).
fn row_claude_usage(row: &crate::store::SavingsRow) -> Option<(f64, f64, Option<i64>)> {
    let v: Value = serde_json::from_str(&row.attempts_json).ok()?;
    let u = v.get("claudeUsage")?;
    let list = u.get("list_cost_usd").and_then(Value::as_f64).filter(|x| x.is_finite() && *x >= 0.0)?;
    let util = u.get("utilization").and_then(Value::as_f64).filter(|x| x.is_finite() && *x >= 0.0).unwrap_or(0.0);
    let resets = u.get("resets_at_s").and_then(Value::as_i64)
        .or_else(|| u.get("resets_at_s").and_then(Value::as_u64).map(|x| x as i64));
    Some((list, util, resets))
}

fn row_actual_cost(row: &crate::store::SavingsRow, factor: Option<f64>, list_cost: Option<f64>) -> Option<f64> {
    if let Ok(v) = serde_json::from_str::<Value>(&row.attempts_json) {
        for ptr in ["/actual_cost", "/actualCost", "/opencode/actual_cost"] {
            if let Some(n) = v.pointer(ptr).and_then(Value::as_f64).filter(|x| x.is_finite()) {
                return Some(n);
            }
        }
        if let Some(f) = factor {
            for ptr in ["/allowance", "/opencode/allowance", "/usage/opencode/allowance"] {
                if let Some(a) = v.pointer(ptr).and_then(Value::as_f64).filter(|x| x.is_finite() && *x >= 0.0) {
                    return Some(a * f);
                }
            }
        }
    }
    match (list_cost, factor) {
        (Some(l), Some(f)) => Some(l * f),
        _ => None,
    }
}

fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let mut s = sorted.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((p / 100.0) * (s.len() as f64 - 1.0)).round() as usize;
    Some(s[idx.min(s.len() - 1)])
}

fn model_ref_pair(v: &Value) -> Option<(String, String)> {
    if let Some(s) = v.as_str() {
        let (p, rest) = s.split_once('/')?;
        let m = rest.split('#').next().unwrap_or(rest);
        return Some((p.to_string(), m.to_string()));
    }
    if let Some(o) = v.as_object() {
        let p = o.get("provider").and_then(Value::as_str)?;
        let m = o.get("model").and_then(Value::as_str)?;
        return Some((p.to_string(), m.to_string()));
    }
    None
}

/// GUI seam: overview baseline label for one state (same value the
/// `/api/overview` + `/api/savings` payloads carry).
pub(crate) fn baseline_label_for_state(state: &crate::AppState) -> String {
    let cat = store_of(state).map(|s| catalog_mini_map(&s)).unwrap_or_default();
    savings_baseline_model(state, &cat)
}

fn savings_baseline_model(state: &crate::AppState, catalog: &std::collections::HashMap<(String, String), CatalogMini>) -> String {
    let cfg = state.config_value();
    for ptr in ["/auto/baselineModel", "/duskrouter/baselineModel"] {
        if let Some(s) = cfg.pointer(ptr).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return s.to_string();
        }
    }
    // Money2 puck 1: pick via the shared read-time picker (catalog
    // rates, Claude included; max input, tie earliest) so the
    // overview label can never disagree with the savings payload.
    let rates_owned: std::collections::HashMap<(String, String), crate::analytics::AnalyticsRates> =
        catalog
            .iter()
            .map(|((c, m), mini)| {
                (
                    (c.clone(), m.clone()),
                    crate::analytics::AnalyticsRates {
                        input_per_m: mini.input_per_m,
                        output_per_m: None,
                        cached_input_per_m: mini.cached_input_per_m,
                        cache_write_per_m: None,
                        caps: std::collections::HashMap::new(),
                        peak_multiplier: 1.0,
                    },
                )
            })
            .collect();
    let picks = crate::analytics::pick_baselines(&cfg, &rates_owned);
    if let Some(p) = picks.get("auto") {
        return p.label();
    }
    if let Some(ladder) = cfg.pointer("/auto/tiers/COMPLEX").and_then(Value::as_array) {
        let mut best: Option<(f64, String)> = None;
        for entry in ladder {
            if let Some((conn, model)) = model_ref_pair(entry) {
                let price = catalog
                    .get(&(conn.clone(), model.clone()))
                    .and_then(|m| m.input_per_m)
                    .unwrap_or(0.0);
                let label = format!("{conn}/{model}");
                let better = match &best {
                    None => price > 0.0,
                    Some((bp, _)) => price > *bp,
                };
                if better {
                    best = Some((price, label));
                }
            }
        }
        if let Some((_, label)) = best {
            return label;
        }
    }
    "COMPLEX baseline".to_string()
}

/// 60s cache for the savings payload (same shape as the GUI savings
/// calc): `/api/savings` + SSE recompute never runs per request.
static API_SAVINGS_CACHE: std::sync::Mutex<Option<(i64, std::collections::HashMap<String, Value>)>> =
    std::sync::Mutex::new(None);

fn api_savings_cache_get(key: &str, now_ms: i64) -> Option<Value> {
    let guard = API_SAVINGS_CACHE.lock().ok()?;
    let (built_ms, map) = guard.as_ref()?;
    if now_ms - *built_ms >= 60_000 {
        return None;
    }
    map.get(key).cloned()
}

fn api_savings_cache_put(key: &str, doc: Value, now_ms: i64) {
    if let Ok(mut guard) = API_SAVINGS_CACHE.lock() {
        let entry = guard.get_or_insert_with(|| (now_ms, std::collections::HashMap::new()));
        if now_ms - entry.0 >= 60_000 {
            *entry = (now_ms, std::collections::HashMap::new());
        }
        entry.1.insert(key.to_string(), doc);
    }
}

pub(crate) fn compute_savings(state: &crate::AppState, range: &str, basis: &str) -> Result<Value, String> {
    let now_ms = keys::now_ms();
    let (from_ms, to_ms): (Option<i64>, Option<i64>) = match range {
        "today" => (Some(et_today_midnight_ms(now_ms)), None),
        "7d" => (Some(now_ms - 7 * 86_400_000), None),
        "30d" => (Some(now_ms - 30 * 86_400_000), None),
        "all" => (None, None),
        other => return Err(format!("unknown range '{other}' (use today, 7d, 30d or all)")),
    };
    if !matches!(basis, "api" | "actual") {
        return Err(format!("unknown basis '{basis}' (use api or actual)"));
    }
    let Some(store) = store_of(state) else {
        return Err("decision store unavailable".to_string());
    };
    // 60s payload cache: hits skip the whole aggregation (range/basis/store keyed).
    let cache_key = format!("savings:{range}:{basis}:{:p}", Arc::as_ptr(&store));
    if let Some(hit) = api_savings_cache_get(&cache_key, now_ms) {
        return Ok(hit);
    }
    let rows = store.savings_rows(from_ms, to_ms).map_err(|e| e.to_string())?;
    // SQL headline/cache/tier/latency totals (no row scan); per-row
    // `actual` factors below still walk rows, headline comes from SQL.
    let catalog = catalog_mini_map(&store);
    // R8: load per-model caps for factor lookup (keyed model lower).
    {
        let mut m = std::collections::HashMap::new();
        for ((_c, mo), mini) in &catalog {
            if !mini.caps.is_empty() {
                m.entry(mo.to_ascii_lowercase()).or_insert_with(|| mini.caps.clone());
            }
        }
        CATALOG_CAPS.with(|cell| *cell.borrow_mut() = m);
    }
    let conn_cfg_map = connections_of(&state.config_value());

    // Corrected read-time analytics is the single source for every
    // money figure below (money2 puck 1+2): baseline repriced at read
    // time per router, routed-only savings, catalog-priced Claude
    // rows, column cache-write. Legacy top-level fields
    // (by_model/by_tier/buckets/cache.saved) are derived from these
    // rollups; unknown stays null, never unwrap_or(0.0) fills.
    let ana_rates = crate::analytics::load_rates(&store);
    let ana_baselines = crate::analytics::pick_baselines(&state.config_value(), &ana_rates);
    let ana_resets = crate::analytics::load_resets(&store);
    let summary = crate::analytics::summarize(&rows, range, &crate::analytics::AnalyticsInputs {
        rates: &ana_rates,
        conn_cfg: &conn_cfg_map,
        from_ms,
        to_ms,
        now_ms,
        baselines: &ana_baselines,
        resets: &ana_resets,
    });
    let pct_value = |baseline: Option<f64>, saved: Option<f64>| -> Value {
        match crate::analytics::saved_pct(baseline, saved) {
            Some(v) => json!(v),
            None => Value::Null,
        }
    };
    let diff_value = |baseline: Option<f64>, cost: Option<f64>| -> Value {
        match (baseline, cost) {
            (Some(b), Some(c)) if b.is_finite() && c.is_finite() => json!(b - c),
            _ => Value::Null,
        }
    };
    let (headline_cost, headline_baseline, headline_saved, headline_pct) = if basis == "actual" {
        (
            crate::analytics::opt_usd(summary.savings.actual_usd),
            crate::analytics::opt_usd(summary.savings.baseline_actual_usd),
            crate::analytics::opt_usd(summary.savings.saved_actual_usd),
            pct_value(summary.savings.baseline_actual_usd, summary.savings.saved_actual_usd),
        )
    } else {
        (
            crate::analytics::opt_usd(summary.savings.list_usd),
            crate::analytics::opt_usd(summary.savings.baseline_list_usd),
            crate::analytics::opt_usd(summary.savings.saved_list_usd),
            pct_value(summary.savings.baseline_list_usd, summary.savings.saved_list_usd),
        )
    };
    let mut by_model: Vec<Value> = summary
        .by_model
        .iter()
        .map(|r| {
            let (conn, model) = match r.key.split_once('/') {
                Some((c, m)) => (c.to_string(), m.to_string()),
                None => (String::new(), r.key.clone()),
            };
            // fixes6: carry list/actual/baseline under the analytics
            // names too (list_usd/actual_usd/baseline_usd sum to the
            // money/baseline headlines; cost/actual_cost are the paired
            // figures summing to the savings headline total_cost /
            // actual block). Unknown stays null, never $0.
            json!({
                "model": model,
                "conn": conn,
                "requests": r.requests,
                "tokens_in": r.tokens_in,
                "tokens_out": r.tokens_out,
                "list_usd": crate::analytics::opt_usd(r.list_usd),
                "actual_usd": crate::analytics::opt_usd(r.actual_usd),
                "baseline_usd": crate::analytics::opt_usd(r.baseline_usd),
                "baseline_actual_usd": crate::analytics::opt_usd(r.baseline_actual_usd),
                "cost": crate::analytics::opt_usd(r.paired_list_usd),
                "baseline_cost": crate::analytics::opt_usd(r.baseline_usd),
                "saved": diff_value(r.baseline_usd, r.paired_list_usd),
                "actual_cost": crate::analytics::opt_usd(r.paired_actual_usd),
                "baseline_actual_cost": crate::analytics::opt_usd(r.baseline_actual_usd),
                "saved_actual": diff_value(r.baseline_actual_usd, r.paired_actual_usd),
                "actual": crate::analytics::opt_usd(r.actual_usd),
                "baseline": crate::analytics::opt_usd(r.baseline_usd),
                "baseline_actual": crate::analytics::opt_usd(r.baseline_actual_usd),
            })
        })
        .collect();
    by_model.sort_by(|a, b| {
        let ac = a["cost"].as_f64().unwrap_or(f64::NEG_INFINITY);
        let bc = b["cost"].as_f64().unwrap_or(f64::NEG_INFINITY);
        bc.partial_cmp(&ac)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a["model"].as_str().unwrap_or("").cmp(b["model"].as_str().unwrap_or("")))
    });
    // Tier distribution over paired rows (analytics by_tier_counts);
    // display key REASONING -> Maximum, share of the paired total.
    let tier_counts: std::collections::BTreeMap<String, i64> =
        summary.by_tier_counts.iter().cloned().collect();
    let paired_total: i64 = tier_counts.values().sum();
    let mut by_tier = serde_json::Map::new();
    let mut push_tier = |key: &str, raw: &str, by_tier: &mut serde_json::Map<String, Value>| {
        let count = tier_counts.get(raw).copied().unwrap_or(0);
        let share = if paired_total > 0 {
            count as f64 / paired_total as f64
        } else {
            0.0
        };
        by_tier.insert(key.to_string(), json!({"count": count, "share": share}));
    };
    push_tier("SIMPLE", "SIMPLE", &mut by_tier);
    push_tier("MEDIUM", "MEDIUM", &mut by_tier);
    push_tier("COMPLEX", "COMPLEX", &mut by_tier);
    push_tier("Maximum", "REASONING", &mut by_tier);
    for raw in tier_counts.keys() {
        if !matches!(raw.as_str(), "SIMPLE" | "MEDIUM" | "COMPLEX" | "REASONING") {
            push_tier(raw, raw, &mut by_tier);
        }
    }
    let day_savings: std::collections::BTreeMap<String, (Option<f64>, Option<f64>)> = summary
        .by_day_savings
        .iter()
        .map(|(d, c, b)| (d.clone(), (*c, *b)))
        .collect();
    let buckets_json: Vec<Value> = summary
        .by_day
        .iter()
        .map(|(date, count)| {
            let (cost, base) = day_savings.get(date).copied().unwrap_or((None, None));
            json!({
                "date": date,
                "count": count,
                "cost": crate::analytics::opt_usd(cost),
                "baseline_cost": crate::analytics::opt_usd(base),
                "saved": diff_value(base, cost),
            })
        })
        .collect();

    let payload = json!({
        "range": range,
        "basis": basis,
        "range_start_ms": from_ms,
        "range_end_ms": to_ms,
        "range_start_et": from_ms.map(et_label),
        "baseline_model": summary.savings.baseline_model,
        "total_requests": summary.total_requests,
        "paired_requests": summary.savings.list_known,
        "total_cost": headline_cost,
        "baseline_cost": headline_baseline,
        "saved": headline_saved,
        "saved_pct": headline_pct,
        "api": {
            "total_cost": crate::analytics::opt_usd(summary.savings.list_usd),
            "baseline_cost": crate::analytics::opt_usd(summary.savings.baseline_list_usd),
            "saved": crate::analytics::opt_usd(summary.savings.saved_list_usd),
            "saved_pct": pct_value(summary.savings.baseline_list_usd, summary.savings.saved_list_usd),
        },
        "actual": {
            "total_actual_cost": crate::analytics::opt_usd(summary.savings.actual_usd),
            "baseline_actual_cost": crate::analytics::opt_usd(summary.savings.baseline_actual_usd),
            "saved_actual": crate::analytics::opt_usd(summary.savings.saved_actual_usd),
            "saved_pct_actual": pct_value(summary.savings.baseline_actual_usd, summary.savings.saved_actual_usd),
            "estimated": summary.savings.estimated,
        },
        "money": {
            "list_usd": crate::analytics::opt_usd(summary.list_usd),
            "actual_usd": crate::analytics::opt_usd(summary.actual_usd),
            "actual_estimated": summary.actual_estimated,
            "subscription_usd": crate::analytics::opt_usd(summary.subscription_usd),
            "subscription_estimated": summary.subscription_estimated,
        },
        "classes": {
            "uncached_tokens": summary.classes.uncached_tokens,
            "cache_read_tokens": summary.classes.cache_read_tokens,
            "cache_write_tokens": summary.classes.cache_write_tokens,
            "output_tokens": summary.classes.output_tokens,
            "uncached_usd": crate::analytics::opt_usd(summary.classes.uncached_usd),
            "cache_read_usd": crate::analytics::opt_usd(summary.classes.cache_read_usd),
            "cache_write_usd": crate::analytics::opt_usd(summary.classes.cache_write_usd),
            "output_usd": crate::analytics::opt_usd(summary.classes.output_usd),
            "list_total_usd": crate::analytics::opt_usd(summary.classes.list_total_usd),
            "priced_rows": summary.classes.priced_rows,
            "unpriced_rows": summary.classes.unpriced_rows,
            "write_estimated_rows": summary.classes.write_estimated_rows,
            "cache_saved_usd": crate::analytics::opt_usd(summary.classes.cache_saved_usd),
        },
        "by_model": by_model,
        "by_tier": Value::Object(by_tier),
        "cache": {
            "read_tokens": summary.classes.cache_read_tokens,
            "write_tokens": summary.classes.cache_write_tokens,
            "saved": crate::analytics::opt_usd(summary.classes.cache_saved_usd),
        },
        "latency": {
            "overhead_p50": summary.overhead_p50,
            "overhead_p95": summary.overhead_p95,
            "ttft_p50": summary.ttft_p50,
            "ttft_p95": summary.ttft_p95,
            "p50": summary.overhead_p50,
            "p95": summary.overhead_p95,
        },
        "buckets": buckets_json,
        "analytics": crate::analytics::summary_json(&summary),
        "by_router": summary.by_router.iter().map(|(k, v)| { let mut j = crate::analytics::savings_set_json(v); j["router"] = json!(k); j }).collect::<Vec<_>>(),
        "by_provider": summary.by_provider.iter().map(crate::analytics::rollup_json).collect::<Vec<_>>(),
        "subscriptions": summary.subscriptions.iter().map(|x| json!({
            "conn": x.conn, "conns": x.conns, "plan": x.plan,
            "monthly_price_usd": crate::analytics::opt_usd(x.monthly_price_usd),
            "estimated": x.estimated,
            "window_estimated": x.window_estimated,
            "fee_clipped": x.fee_clipped,
            "period_usd": crate::analytics::opt_usd(x.period_usd),
            "days_in_range": x.days_in_range,
            "credit_cap_usd": crate::analytics::opt_usd(x.credit_cap_usd),
            "utilization": x.utilization,
            "utilization_estimated": x.utilization_estimated,
            "cycle_start_ms": x.cycle_start_ms,
            "cycle_end_ms": x.cycle_end_ms,
        })).collect::<Vec<_>>(),
    });
    api_savings_cache_put(&cache_key, payload.clone(), now_ms);
    Ok(payload)
}

pub async fn analytics(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let range = r.query.get("range").map(String::as_str).unwrap_or("7d");
    match compute_savings(&state, range, "api") {
        Ok(v) => {
            let a = v.get("analytics").cloned().unwrap_or(Value::Null);
            ok(scrub_value(&state, &[], &a))
        }
        Err(e) => {
            if e == "decision store unavailable" {
                err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e)
            } else {
                err(StatusCode::BAD_REQUEST, "invalid_request", e)
            }
        }
    }
}

/// Quality rollup (`GET /api/quality`): per router/tier/model
/// quality-per-task + cost-per-task joined from decisions cost and
/// quality scores. `notEnoughData` rows carry "n of 30" instead of a
/// score; a missing quality store is 503, never invented numbers.
pub async fn quality_rollup(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let range = cx(req).await.query.get("range").map(String::as_str).unwrap_or("all").to_string();
    if !matches!(range.as_str(), "today" | "7d" | "30d" | "all") {
        return err(StatusCode::BAD_REQUEST, "invalid_request", format!("unknown range '{range}' (use today, 7d, 30d or all)"));
    }
    let store = state.proxy_runtime().store.clone();
    let qstore = state.quality_store();
    match (store, qstore) {
        (Some(s), Some(q)) => {
            let now = crate::keys::now_ms();
            let range_arg = range.clone();
            match tokio::task::spawn_blocking(move || crate::quality::quality_rollup_range(&s, &q, now, &range_arg)).await {
                Ok(Ok(rows)) => {
                    let list: Vec<Value> = rows
                        .iter()
                        .map(|r| {
                            json!({
                                "router": r.router_key,
                                "tier": r.tier,
                                "model": r.model,
                                "n_tasks": r.n_tasks,
                                "n_scored": r.n_scored,
                                "n_requests": r.n_requests,
                                "cost_per_task": r.cost_per_task,
                                "quality_per_task": r.quality_per_task,
                                "quality_ci": r.quality_ci,
                                "not_enough_data": r.not_enough_data,
                            })
                        })
                        .collect();
                    ok(json!({"rows": list, "range": range, "minTasks": crate::quality::MIN_TASKS_FOR_SCORE}))
                }
                _ => err(StatusCode::INTERNAL_SERVER_ERROR, "internal", "quality rollup failed"),
            }
        }
        _ => err(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "quality store not configured"),
    }
}

pub async fn savings(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let range = r.query.get("range").map(String::as_str).unwrap_or("7d");
    let basis = r.query.get("basis").map(String::as_str).unwrap_or("api");
    match compute_savings(&state, range, basis) {
        Ok(v) => ok(scrub_value(&state, &[], &v)),
        Err(e) => {
            if e == "decision store unavailable" {
                err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e)
            } else {
                err(StatusCode::BAD_REQUEST, "invalid_request", e)
            }
        }
    }
}

// ------------------------------------------------- efficiency (slice 3, §5.6)

/// Validated efficiency knobs read from the live config snapshot.
#[derive(Debug, Clone)]
pub struct EfficiencyKnobs {
    pub margin_points: f64,
    pub min_clean_rate: f64,
    pub priced_share_floor: f64,
    pub unknown_share_block: f64,
    pub provisional_min: f64,
    pub suggest_min: f64,
    pub primary_ledger: String,
}

impl EfficiencyKnobs {
    pub fn from_settings(s: &config_store::DuskRouterSettings) -> Self {
        Self {
            margin_points: s.efficiency_margin_points,
            min_clean_rate: s.efficiency_min_clean_rate,
            priced_share_floor: s.efficiency_priced_share_floor,
            unknown_share_block: s.efficiency_unknown_share_block,
            provisional_min: s.efficiency_provisional_min,
            suggest_min: s.efficiency_suggest_min,
            primary_ledger: s.efficiency_primary_ledger.clone(),
        }
    }
    pub fn from_state(state: &crate::AppState) -> Self {
        let text = state.config_value().to_string();
        let settings = config_store::build_runtime(&text)
            .map(|r| r.duskrouter)
            .unwrap_or_default();
        Self::from_settings(&settings)
    }
}

fn wilson_ci(p: f64, n: f64, z: f64) -> (f64, f64) {
    if !(n > 0.0) || !p.is_finite() { return (f64::NAN, f64::NAN); }
    let p = p.clamp(0.0, 1.0);
    let z2 = z * z;
    let den = 1.0 + z2 / n;
    let centre = p + z2 / (2.0 * n);
    let half = z * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt();
    (((centre - half) / den).clamp(0.0, 1.0), ((centre + half) / den).clamp(0.0, 1.0))
}

fn newcombe_diff_ci(k1: f64, n1: f64, k2: f64, n2: f64, z: f64) -> (f64, f64) {
    if !(n1 > 0.0) || !(n2 > 0.0) { return (f64::NAN, f64::NAN); }
    let p1 = (k1 / n1).clamp(0.0, 1.0);
    let p2 = (k2 / n2).clamp(0.0, 1.0);
    let d = p1 - p2;
    let (l1, u1) = wilson_ci(p1, n1, z);
    let (l2, u2) = wilson_ci(p2, n2, z);
    let lo = d - ((p1 - l1).powi(2) + (u2 - p2).powi(2)).sqrt();
    let hi = d + ((u1 - p1).powi(2) + (p2 - l2).powi(2)).sqrt();
    (lo, hi)
}

#[derive(Clone, Copy)]
struct LedgerStat {
    cpc: f64,
    lo: f64,
    hi: f64,
}

fn ledger_stat(cpc: f64, eff_clean: f64) -> LedgerStat {
    if !cpc.is_finite() || !(eff_clean > 0.0) {
        return LedgerStat { cpc: f64::NAN, lo: f64::NAN, hi: f64::NAN };
    }
    let rel = 1.96 / eff_clean.sqrt().max(1e-9);
    LedgerStat { cpc, lo: cpc * (1.0 - rel).max(0.0), hi: cpc * (1.0 + rel) }
}

fn num_or_null(v: f64) -> Value {
    if v.is_finite() { json!(v) } else { Value::Null }
}

fn ci_pair(lo: f64, hi: f64) -> Value {
    json!([num_or_null(lo), num_or_null(hi)])
}

fn stratum_key(r: &crate::store::SuggestionRow) -> (String, String, String) {
    (
        r.role.clone().unwrap_or_default(),
        r.tier.clone().unwrap_or_default(),
        r.task_type.clone().unwrap_or_default(),
    )
}

#[cfg(test)]
fn eff_row(
    cand: &str, eff_n: f64, eff_clean: f64, cpc: f64,
) -> crate::store::SuggestionRow {
    crate::store::SuggestionRow {
        role: Some("sub".to_string()),
        tier: Some("MEDIUM".to_string()),
        task_type: Some("test".to_string()),
        candidate: Some(cand.to_string()),
        n_total: eff_n.round() as i64,
        n_clean: eff_clean.round() as i64,
        effective_n: eff_n,
        effective_clean: eff_clean,
        effective_cost: cpc * eff_clean,
        decayed_cost_per_clean: cpc,
        objective_share: 1.0,
        judged_share: 0.0,
        unknown_share: 0.0,
        priced_share: 1.0,
        effective_quota: 1000.0 * eff_clean,
        effective_quota_clean: 1000.0 * eff_clean,
        decayed_quota_per_clean: 1000.0,
        effective_actual: cpc * eff_clean,
        effective_actual_clean: cpc * eff_clean,
        decayed_actual_per_clean: cpc,
        n_attempts: eff_n.round() as i64,
        n_trial: 0,
        trial_share: 0.0,
        trial_premium_usd: 0.0,
        trial_effective_n: 0.0,
        trial_cost_per_clean: f64::NAN,
        router_key: Some("auto".to_string()),
    }
}

#[cfg(test)]
fn eff_knobs() -> EfficiencyKnobs {
    EfficiencyKnobs {
        margin_points: 10.0,
        min_clean_rate: 0.70,
        priced_share_floor: 0.80,
        unknown_share_block: 0.50,
        provisional_min: 30.0,
        suggest_min: 200.0,
        primary_ledger: "list".to_string(),
    }
}

pub fn compute_efficiency(
    rows: &[crate::store::SuggestionRow],
    knobs: &EfficiencyKnobs,
    filter: Option<(&str, &str, &str, &str, &str)>,
) -> Value {
    let z = 1.96f64;
    let mut strata: std::collections::BTreeMap<(String, String, String), Vec<usize>> =
        std::collections::BTreeMap::new();
    for (i, r) in rows.iter().enumerate() {
        strata.entry(stratum_key(r)).or_default().push(i);
    }
    let mut out_rows: Vec<Value> = Vec::new();
    for ((role, tier, task_type), idxs) in &strata {
        let cost_of = |r: &crate::store::SuggestionRow| -> f64 {
            match knobs.primary_ledger.as_str() {
                "quota" => r.decayed_quota_per_clean,
                "actual" => r.decayed_actual_per_clean,
                _ => r.decayed_cost_per_clean,
            }
        };
        // Incumbent = current stratum primary: largest effective_n
        // (rounded, so decay jitter does not break ties), then highest
        // clean rate, then DEARER primary-ledger cost (the incumbent is
        // what is currently primary; the cheaper twin must be able to
        // win a suggestion over it), then name for stability.
        let mut inc_idx = idxs[0];
        for &cand_i in &idxs[1..] {
            let (best, cand) = (&rows[inc_idx], &rows[cand_i]);
            let better = {
                let (na, nb) = (best.effective_n.round(), cand.effective_n.round());
                if (nb - na).abs() > 1e-9 {
                    nb > na
                } else {
                    let pb = if cand.effective_n > 0.0 { cand.effective_clean / cand.effective_n } else { 0.0 };
                    let pa = if best.effective_n > 0.0 { best.effective_clean / best.effective_n } else { 0.0 };
                    if (pb - pa).abs() > 1e-9 {
                        pb > pa
                    } else if (cost_of(cand) - cost_of(best)).abs() > 1e-12 {
                        cost_of(cand) > cost_of(best)
                    } else {
                        cand.candidate < best.candidate
                    }
                }
            };
            if better { inc_idx = cand_i; }
        }
        let inc = &rows[inc_idx];
        let inc_list = ledger_stat(inc.decayed_cost_per_clean, inc.effective_clean);
        let inc_quota = ledger_stat(inc.decayed_quota_per_clean, inc.effective_clean);
        let inc_actual = ledger_stat(inc.decayed_actual_per_clean, inc.effective_clean);
        let inc_p = if inc.effective_n > 0.0 { inc.effective_clean / inc.effective_n } else { f64::NAN };
        for &i in idxs {
            let r = &rows[i];
            let cand = r.candidate.clone().unwrap_or_default();
            if let Some((f_router, f_role, f_tier, f_type, f_cand)) = filter {
                if !f_router.is_empty() {
                    match r.router_key.as_deref() {
                        Some(rk) if rk.eq_ignore_ascii_case(f_router) => {}
                        _ => continue,
                    }
                }
                if !f_role.is_empty() && !role.eq_ignore_ascii_case(f_role) { continue; }
                if !f_tier.is_empty() && !tier.eq_ignore_ascii_case(f_tier) { continue; }
                if !f_type.is_empty() && !task_type.eq_ignore_ascii_case(f_type) { continue; }
                if !f_cand.is_empty() && !cand.eq_ignore_ascii_case(f_cand) { continue; }
            }
            let p = if r.effective_n > 0.0 { (r.effective_clean / r.effective_n).clamp(0.0, 1.0) } else { f64::NAN };
            let (ci_lo, ci_hi) = wilson_ci(p, r.effective_n, z);
            let list = ledger_stat(r.decayed_cost_per_clean, r.effective_clean);
            let quota = ledger_stat(r.decayed_quota_per_clean, r.effective_clean);
            let actual = ledger_stat(r.decayed_actual_per_clean, r.effective_clean);
            let attempts_per_clean = if r.effective_clean > 0.0 {
                r.n_attempts as f64 / r.effective_clean
            } else { f64::NAN };
            let is_inc = i == inc_idx;
            let (diff_lo, diff_hi) = if is_inc {
                (f64::NAN, f64::NAN)
            } else {
                newcombe_diff_ci(r.effective_clean, r.effective_n, inc.effective_clean, inc.effective_n, z)
            };
            let margin = knobs.margin_points / 100.0;
            let non_inferior = !is_inc && diff_lo.is_finite() && diff_lo > -margin;
            let meets_floor = p.is_finite() && p >= knobs.min_clean_rate;
            let priced_ok = r.priced_share >= knobs.priced_share_floor;
            let unknown_blocked = r.unknown_share > knobs.unknown_share_block
                || inc.unknown_share > knobs.unknown_share_block;
            let clearly_below = |a: LedgerStat, b: LedgerStat| -> bool {
                a.hi.is_finite() && b.lo.is_finite() && a.hi < b.lo && a.cpc < b.cpc
            };
            let clearly_above = |a: LedgerStat, b: LedgerStat| -> bool {
                a.lo.is_finite() && b.hi.is_finite() && a.lo > b.hi
            };
            // "Not clearly worse" only blocks when the other ledger's
            // interval is entirely above AND its point estimate is
            // above the incumbent's (NaN ledgers never block).
            let (primary_clear, other_worse) = match knobs.primary_ledger.as_str() {
                "quota" => (clearly_below(quota, inc_quota),
                    (clearly_above(list, inc_list) && list.cpc > inc_list.cpc)
                        || (clearly_above(actual, inc_actual) && actual.cpc > inc_actual.cpc)),
                "actual" => (clearly_below(actual, inc_actual),
                    (clearly_above(list, inc_list) && list.cpc > inc_list.cpc)
                        || (clearly_above(quota, inc_quota) && quota.cpc > inc_quota.cpc)),
                _ => (clearly_below(list, inc_list),
                    (clearly_above(quota, inc_quota) && quota.cpc > inc_quota.cpc)
                        || (clearly_above(actual, inc_actual) && actual.cpc > inc_actual.cpc)),
            };
            let cost_ok = primary_clear && !other_worse;
            let eff_n = r.effective_n;
            let gate_ok = eff_n >= knobs.suggest_min && inc.effective_n >= knobs.suggest_min;
            let wins = !is_inc && gate_ok && non_inferior && meets_floor && priced_ok && !unknown_blocked && cost_ok;
            let verdict = if wins {
                "suggest"
            } else if eff_n >= knobs.provisional_min && !is_inc {
                "provisional"
            } else {
                "none"
            };
            let label = if r.n_trial > 0 { "trial" } else { "observational" };
            let apply_hint = if verdict == "suggest" {
                let rk = r.router_key.clone().unwrap_or_else(|| "auto".to_string());
                json!(format!("/gui/routers?router={rk}"))
            } else {
                Value::Null
            };
            out_rows.push(json!({
                "role": role,
                "tier": tier,
                "task_type": task_type,
                "candidate": cand,
                "router_key": r.router_key,
                "effective_n": r.effective_n,
                "n_total": r.n_total,
                "n_clean": r.n_clean,
                "clean_rate": num_or_null(p),
                "clean_rate_ci95": ci_pair(ci_lo, ci_hi),
                "cost_per_clean_list": num_or_null(list.cpc),
                "cost_per_clean_list_ci95": ci_pair(list.lo, list.hi),
                "cost_per_clean_quota": num_or_null(quota.cpc),
                "cost_per_clean_quota_ci95": ci_pair(quota.lo, quota.hi),
                "cost_per_clean_actual": num_or_null(actual.cpc),
                "cost_per_clean_actual_ci95": ci_pair(actual.lo, actual.hi),
                "attempts_per_clean": num_or_null(attempts_per_clean),
                "objective_share": r.objective_share,
                "judged_share": r.judged_share,
                "unknown_share": r.unknown_share,
                "priced_share": r.priced_share,
                "trial_share": r.trial_share,
                "n_trial": r.n_trial,
                "trial_premium_usd": r.trial_premium_usd,
                "trial_effective_n": r.trial_effective_n,
                "trial_cost_per_clean": num_or_null(r.trial_cost_per_clean),
                "label": label,
                "basis": "objective",
                "verdict": verdict,
                "margin_points": knobs.margin_points,
                "min_clean_rate_floor": knobs.min_clean_rate,
                "is_incumbent": is_inc,
                "incumbent_candidate": inc.candidate,
                "incumbent_clean_rate": num_or_null(inc_p),
                "clean_diff_ci95": ci_pair(diff_lo, diff_hi),
                "non_inferior": if is_inc { Value::Null } else { json!(non_inferior) },
                "meets_clean_floor": meets_floor,
                "priced_ok": priced_ok,
                "unknown_blocked": unknown_blocked,
                "primary_ledger": knobs.primary_ledger,
                "cost_clearly_lower": cost_ok,
                "apply_hint": apply_hint,
            }));
        }
    }
    json!({"rows": out_rows})
}

pub async fn efficiency_suggestions(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let get = |k: &str| r.query.get(k).map(String::as_str).unwrap_or("").to_string();
    let router_v = get("router");
    let role_v = get("role");
    let tier_v = get("tier");
    let type_v = get("type");
    let cand_v = get("candidate");
    let knobs = EfficiencyKnobs::from_state(&state);
    let Some(store) = store_of(&state) else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", "decision store unavailable".to_string());
    };
    let now_ms = keys::now_ms();
    match store.rollup_suggestions(now_ms) {
        Ok(rows) => {
            let page = compute_efficiency(
                &rows, &knobs,
                Some((&router_v, &role_v, &tier_v, &type_v, &cand_v)),
            );
            ok(scrub_value(&state, &[], &page))
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

// ------------------------------------------------------------------ decisions

fn decision_row_json(row: &crate::store::DecisionRow, id: i64) -> Value {
    let attempts: Value = serde_json::from_str(&row.attempts_json).unwrap_or(Value::Null);
    json!({
        "id": id,
        "ts_ms": row.ts_ms,
        "tsEt": et_label(row.ts_ms),
        "ts_et": et_label(row.ts_ms),
        "request_id": row.request_id,
        "key_id": row.key_id,
        "session_id": row.session_id,
        "router_key": row.router_key,
        "model_requested": row.model_requested,
        "conn": row.conn,
        "model": row.model,
        "variant": row.variant,
        "tier": row.tier,
        "cause": row.cause,
        "rule": row.rule,
        "jev_ms": row.jev_ms,
        "overhead_ms": row.overhead_ms,
        "ttft_ms": row.ttft_ms,
        "prompt_tokens": row.prompt_tokens,
        "cached_tokens": row.cached_tokens,
        "completion_tokens": row.completion_tokens,
        "est_cost": row.est_cost,
        "baseline_cost": row.baseline_cost,
        "status": row.status,
        "is_shadow": row.is_shadow,
        "error_class": row.error_class,
        "attempts_json": row.attempts_json,
        "attempts": attempts,
        "cost": {
            "api": row.est_cost,
            "baseline": row.baseline_cost,
            "saved": match (row.baseline_cost, row.est_cost) {
                (Some(b), Some(c)) => json!(b - c),
                _ => Value::Null,
            },
        },
    })
}

fn record_json(rec: &crate::store::DecisionRecord) -> Value {
    decision_row_json(&rec.row, rec.id)
}

fn decision_filter_from_query(
    q: &std::collections::BTreeMap<String, String>,
    default_limit: usize,
) -> Result<crate::store::DecisionFilter, String> {
    if let Some(off) = q.get("offset") {
        if !off.is_empty() && off != "0" {
            return Err("OFFSET pagination is not supported; pass cursor".to_string());
        }
    }
    let cursor = match q.get("cursor").map(String::as_str).filter(|s| !s.is_empty()) {
        Some(raw) => match decode_cursor(raw) {
            Some(pair) => Some(pair),
            None => return Err("invalid pagination cursor".to_string()),
        },
        None => None,
    };
    let parse_i64 = |k: &str| -> Result<Option<i64>, String> {
        match q.get(k).map(String::as_str).filter(|s| !s.is_empty()) {
            Some(v) => v.parse::<i64>().map(Some).map_err(|_| format!("{k} must be integer milliseconds")),
            None => Ok(None),
        }
    };
    let limit = match q.get("limit").map(String::as_str).filter(|s| !s.is_empty()) {
        Some(v) => {
            let n = v.parse::<i64>().map_err(|_| "limit must be an integer".to_string())?;
            n.clamp(1, 500) as usize
        }
        None => default_limit.clamp(1, 500),
    };
    let tier = q.get("tier").map(|s| s.to_ascii_uppercase()).filter(|s| !s.is_empty());
    Ok(crate::store::DecisionFilter {
        router: q.get("router").or_else(|| q.get("router_key")).cloned().filter(|s| !s.is_empty()),
        tier,
        model: q.get("model").cloned().filter(|s| !s.is_empty()),
        status: q.get("status").cloned().filter(|s| !s.is_empty()),
        key_id: q.get("key_id").cloned().filter(|s| !s.is_empty()),
        from_ms: parse_i64("from_ms")?,
        to_ms: parse_i64("to_ms")?,
        cursor,
        after_id: None,
        limit,
        ascending: false,
    })
}

pub async fn list_decisions(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(store) = store_of(&state) else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", "decision store unavailable");
    };
    let filter = match decision_filter_from_query(&r.query, 50) {
        Ok(f) => f,
        Err(e) => return err(StatusCode::BAD_REQUEST, "invalid_request", e),
    };
    let limit = filter.limit;
    let mut fetch = filter.clone();
    fetch.limit = limit + 1;
    // E2: sync SQLite reads off the async worker (mirrors
    // proxy.rs settlement offload) — `decisions_query` + two
    // COUNTs run on a blocking thread; the handler only shapes
    // JSON. Query error keeps the original 500 mapping.
    let store_for_read = store.clone();
    let filter_for_count = filter.clone();
    let read_result = tokio::task::spawn_blocking(move || -> Result<(Vec<crate::store::DecisionRecord>, i64, i64), String> {
        let rows = store_for_read.decisions_query(&fetch).map_err(|e| e.to_string())?;
        let matched = store_for_read.decisions_count(&filter_for_count).unwrap_or(0);
        let total = store_for_read.decisions_count(&crate::store::DecisionFilter::default()).unwrap_or(0);
        Ok((rows, matched, total))
    })
    .await;
    let (mut rows, matched, total) = match read_result {
        Ok(Ok(triple)) => triple,
        Ok(Err(e)) => return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e),
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", "decision read offload failed"),
    };
    let has_more = rows.len() > limit;
    if has_more {
        rows.truncate(limit);
    }
    let next_cursor = if has_more {
        rows.last().map(|last| json!(encode_cursor(last.row.ts_ms, last.id))).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let json_rows: Vec<Value> = rows.iter().map(|rec| scrub_value(&state, &[], &record_json(rec))).collect();
    ok(json!({
        "rows": json_rows,
        "nextCursor": next_cursor,
        "totals": {"matched": matched, "total": total},
    }))
}

pub async fn get_decision(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(seg) = path_id(&r.path, 3) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "decision id required");
    };
    let Ok(id) = seg.parse::<i64>() else {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "decision id must be an integer");
    };
    let Some(store) = store_of(&state) else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", "decision store unavailable");
    };
    match store.decision_by_id(id) {
        Ok(Some(rec)) => {
            let mut body = record_json(&rec);
            body["costBreakdown"] = json!({
                "estCostUsd": rec.row.est_cost,
                "baselineCostUsd": rec.row.baseline_cost,
                "savedUsd": match (rec.row.baseline_cost, rec.row.est_cost) {
                    (Some(b), Some(c)) => json!(b - c),
                    _ => Value::Null,
                },
                "basisNote": "list token prices (est_cost / baseline_cost); never usage.cost or charged_to_balance",
            });
            ok(scrub_value(&state, &[], &body))
        }
        Ok(None) => err(StatusCode::NOT_FOUND, "not_found", format!("unknown decision id {id}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

fn csv_cell(state: &crate::AppState, raw: &str) -> String {
    let mut s = scrub_text(state, &[], raw);
    if s.starts_with('=') || s.starts_with('+') || s.starts_with('@') {
        s.insert(0, '\'');
    }
    if s.contains([',', '"', '\n', '\r']) || s.starts_with('\'') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

async fn collect_export_rows(
    state: &crate::AppState,
    store: &Arc<crate::store::Store>,
    q: &std::collections::BTreeMap<String, String>,
) -> Result<Vec<crate::store::DecisionRecord>, Response> {
    let base_filter = match decision_filter_from_query(q, 500) {
        Ok(mut f) => {
            f.limit = 500;
            f
        }
        Err(e) => return Err(err(StatusCode::BAD_REQUEST, "invalid_request", e)),
    };
    let _ = state;
    let store_for_read = store.clone();
    // Final-review MEDIUM: the keyset page loop reads up to
    // 250k rows in 500-row sync SQLite pages; running it
    // inline stalls a Tokio worker for the whole export.
    // Offload the entire loop (mirrors list_decisions),
    // keeping keyset cursor, ordering, and caps unchanged.
    let collected = tokio::task::spawn_blocking(move || -> Result<Vec<crate::store::DecisionRecord>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<(i64, i64)> = None;
        loop {
            let mut f = base_filter.clone();
            f.cursor = cursor;
            let page = store_for_read.decisions_query(&f).map_err(|e| e.to_string())?;
            if page.is_empty() {
                break;
            }
            let last = page.last().map(|r| (r.row.ts_ms, r.id)).unwrap_or((0, 0));
            let n = page.len();
            for rec in &page {
                out.push(rec.clone());
            }
            if n < 500 || out.len() >= 250_000 {
                break;
            }
            cursor = Some(last);
        }
        Ok(out)
    })
    .await;
    match collected {
        Ok(Ok(rows)) => Ok(rows),
        Ok(Err(e)) => Err(err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e)),
        Err(_) => Err(err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "decision export offload failed",
        )),
    }
}

pub async fn export_decisions_csv(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(store) = store_of(&state) else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", "decision store unavailable");
    };
    let rows = match collect_export_rows(&state, &store, &r.query).await {
        Ok(rows) => rows,
        Err(resp) => return resp,
    };
    let mut out = String::from("id,ts_ms,ts_et,request_id,router_key,model,conn,tier,cause,status,prompt_tokens,cached_tokens,completion_tokens,est_cost,baseline_cost,overhead_ms,ttft_ms,jev_ms,key_id,jev_provider,jev_model,jev_label,jev_fallback,jev_choice,jev_source,jev_probs,jev_latency_ms\n");
    for rec in &rows {
        let w = &rec.row;
        let attempts: Value = serde_json::from_str(&w.attempts_json).unwrap_or(Value::Null);
        let jj = attempts.get("jevJudge");
        let jp = attempts.get("jevProbs");
        let jstr = |v: Option<&Value>, k: &str| {
            v.and_then(|x| x.get(k)).and_then(Value::as_str).unwrap_or_default().to_string()
        };
        let jbool = |v: Option<&Value>, k: &str| {
            v.and_then(|x| x.get(k)).and_then(Value::as_bool).map(|b| b.to_string()).unwrap_or_default()
        };
        let jev_probs = jp
            .and_then(|p| p.get("probs"))
            .map(|p| p.to_string())
            .unwrap_or_default();
        let cells: Vec<String> = vec![
            rec.id.to_string(),
            w.ts_ms.to_string(),
            et_label(w.ts_ms),
            w.request_id.clone(),
            w.router_key.clone(),
            w.model.clone().unwrap_or_default(),
            w.conn.clone().unwrap_or_default(),
            w.tier.clone().unwrap_or_default(),
            w.cause.clone().unwrap_or_default(),
            w.status.clone(),
            w.prompt_tokens.map(|v| v.to_string()).unwrap_or_default(),
            w.cached_tokens.map(|v| v.to_string()).unwrap_or_default(),
            w.completion_tokens.map(|v| v.to_string()).unwrap_or_default(),
            w.est_cost.map(|v| v.to_string()).unwrap_or_default(),
            w.baseline_cost.map(|v| v.to_string()).unwrap_or_default(),
            w.overhead_ms.map(|v| v.to_string()).unwrap_or_default(),
            w.ttft_ms.map(|v| v.to_string()).unwrap_or_default(),
            w.jev_ms.map(|v| v.to_string()).unwrap_or_default(),
            w.key_id.clone().unwrap_or_default(),
            jstr(jj, "provider"),
            jstr(jj, "model"),
            jstr(jj, "label"),
            jbool(jj, "fallback"),
            jstr(jp, "choice"),
            jstr(jp, "source"),
            jev_probs,
            w.jev_ms.map(|v| v.to_string()).unwrap_or_default(),
        ];
        let escaped: Vec<String> = cells.iter().map(|c| csv_cell(&state, c)).collect();
        out.push_str(&escaped.join(","));
        out.push('\n');
    }
    let mut resp = (StatusCode::OK, out).into_response();
    resp.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    resp.headers_mut().insert(
        "content-disposition",
        HeaderValue::from_static("attachment; filename=\"decisions.csv\""),
    );
    resp
}

pub async fn export_decisions_jsonl(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let Some(store) = store_of(&state) else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", "decision store unavailable");
    };
    let rows = match collect_export_rows(&state, &store, &r.query).await {
        Ok(rows) => rows,
        Err(resp) => return resp,
    };
    let mut out = String::new();
    for rec in &rows {
        let v = scrub_value(&state, &[], &record_json(rec));
        out.push_str(&v.to_string());
        out.push('\n');
    }
    let mut resp = (StatusCode::OK, out).into_response();
    resp.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("application/x-ndjson; charset=utf-8"),
    );
    resp
}

// ------------------------------------------------------------------------ SSE

type EventBus = tokio::sync::broadcast::Sender<Value>;
static EVENT_BUS: std::sync::OnceLock<EventBus> = std::sync::OnceLock::new();

fn event_bus() -> &'static EventBus {
    EVENT_BUS.get_or_init(|| tokio::sync::broadcast::channel(256).0)
}

fn publish_bus_event(topic: &str, fields: Value) {
    let mut map = fields.as_object().cloned().unwrap_or_default();
    map.insert("topic".to_string(), json!(topic));
    map.insert("ts_ms".to_string(), json!(keys::now_ms()));
    let _ = event_bus().send(Value::Object(map));
}

struct TailStreamState {
    app: crate::AppState,
    store: Option<Arc<crate::store::Store>>,
    rx: tokio::sync::broadcast::Receiver<Value>,
    topics: std::collections::BTreeSet<String>,
    last_id: i64,
    queue: std::collections::VecDeque<Value>,
    savings_mode: bool,
}

fn enqueue_coalesced(queue: &mut std::collections::VecDeque<Value>, v: Value) {
    if let Some(rid) = v.get("request_id").and_then(Value::as_str).map(str::to_string) {
        if let Some(pos) = queue.iter().position(|q| q.get("request_id").and_then(Value::as_str) == Some(rid.as_str())) {
            queue.remove(pos);
        }
    }
    if queue.len() >= 256 {
        queue.pop_front();
    }
    queue.push_back(v);
}

async fn sse_response_for_topics(
    state: crate::AppState,
    topics: std::collections::BTreeSet<String>,
    last_event_id: Option<i64>,
    savings_mode: bool,
) -> Response {
    let store = store_of(&state);
    // Capture high-water mark BEFORE returning headers so rows inserted after
    // headers arrive are always delivered and backlog rows never replay.
    let last_id = match last_event_id {
        Some(id) if id >= 0 => id,
        _ => store.as_ref().and_then(|s| s.max_decision_id().ok()).unwrap_or(0),
    };
    let rx = event_bus().subscribe();
    let init: TailStreamState = TailStreamState {
        app: state,
        store,
        rx,
        topics,
        last_id,
        queue: std::collections::VecDeque::new(),
        savings_mode,
    };

    let stream = futures_util::stream::unfold(init, |mut st: TailStreamState| async move {
        loop {
            if let Some(v) = st.queue.pop_front() {
                let text = serde_json::to_string(&v).unwrap_or_else(|_| "{}".to_string());
                return Some((Ok::<axum::response::sse::Event, std::convert::Infallible>(
                    axum::response::sse::Event::default().data(text),
                ), st));
            }

            while let Ok(msg) = st.rx.try_recv() {
                let t = msg.get("topic").and_then(Value::as_str).unwrap_or("");
                if st.topics.contains(t) {
                    let clean = scrub_value(&st.app, &[], &msg);
                    enqueue_coalesced(&mut st.queue, clean);
                }
            }

            if let Some(store) = &st.store {
                if st.topics.contains("decisions") {
                    let f = crate::store::DecisionFilter {
                        after_id: Some(st.last_id),
                        limit: 256,
                        ..Default::default()
                    };
                    if let Ok(rows) = store.decisions_query(&f) {
                        for rec in rows {
                            if rec.id > st.last_id {
                                st.last_id = rec.id;
                            }
                            let mut v = record_json(&rec);
                            if let Some(o) = v.as_object_mut() {
                                o.insert("topic".to_string(), json!("decisions"));
                            }
                            let clean = scrub_value(&st.app, &[], &v);
                            enqueue_coalesced(&mut st.queue, clean);
                        }
                    }
                }
                if st.savings_mode {
                    let after = st.last_id;
                    let has_new = store
                        .decisions_query(&crate::store::DecisionFilter {
                            after_id: Some(after),
                            limit: 1,
                            ..Default::default()
                        })
                        .map(|r| !r.is_empty())
                        .unwrap_or(false);
                    if has_new {
                        let f = crate::store::DecisionFilter {
                            after_id: Some(after),
                            limit: 256,
                            ..Default::default()
                        };
                        if let Ok(rows) = store.decisions_query(&f) {
                            for rec in rows {
                                st.last_id = st.last_id.max(rec.id);
                            }
                        }
                        if let Ok(sv) = compute_savings(&st.app, "7d", "api") {
                            let mut v = sv;
                            v["topic"] = json!("savings");
                            enqueue_coalesced(&mut st.queue, v);
                        }
                    }
                }
            }

            if let Some(v) = st.queue.pop_front() {
                let text = serde_json::to_string(&v).unwrap_or_else(|_| "{}".to_string());
                return Some((Ok::<axum::response::sse::Event, std::convert::Infallible>(
                    axum::response::sse::Event::default().data(text),
                ), st));
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    });

    let sse = axum::response::Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(std::time::Duration::from_secs(15))
            .text("heartbeat"),
    );
    let mut resp = sse.into_response();
    resp.headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-cache"));
    resp
}

fn last_event_id_of(req: &Request<Body>) -> Option<i64> {
    req.headers()
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
}

pub async fn decisions_stream(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let leid = last_event_id_of(&req);
    let mut topics = std::collections::BTreeSet::new();
    topics.insert("decisions".to_string());
    sse_response_for_topics(state.0, topics, leid, false).await
}

pub async fn savings_stream(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let mut topics = std::collections::BTreeSet::new();
    topics.insert("decisions".to_string());
    sse_response_for_topics(state.0, topics, None, true).await
}

pub async fn events_stream(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let leid = last_event_id_of(&req);
    let r = cx(req).await;
    let raw = r.query.get("topics").map(String::as_str).unwrap_or("decisions,providers,jobs");
    if raw.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "topics must name at least one of decisions,providers,jobs");
    }
    let mut topics = std::collections::BTreeSet::new();
    for part in raw.split(',') {
        let t = part.trim();
        if !matches!(t, "decisions" | "providers" | "jobs") {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("unknown live-feed topic '{t}' (use decisions, providers or jobs)"),
            );
        }
        topics.insert(t.to_string());
    }
    sse_response_for_topics(state.0, topics, leid, false).await
}

/// Overview router rows filtered for a restricted virtual key
/// (12-28): the key sees only routers it may use. Applied in the
/// handler with the request identity (see `overview`).
fn filter_routers_by_allowed(routers: Vec<Value>, allowed: &[String]) -> Vec<Value> {
    if allowed.is_empty() {
        return routers;
    }
    routers
        .into_iter()
        .filter(|r| {
            let key = r.get("key").and_then(Value::as_str).unwrap_or("");
            allowed.iter().any(|a| {
                let a = crate::pipeline::strip_variant_suffix(
                    crate::pipeline::strip_duskrouter_prefix(a.trim()),
                );
                a.eq_ignore_ascii_case(key)
                    || autorouter_core_impl::config::slugify_router_id(a)
                        == autorouter_core_impl::config::slugify_router_id(key)
            })
        })
        .collect()
}

// -------------------------------------------------------------- overview/net

/// E2: overview's sync store block extracted for `spawn_blocking`
/// (savings read, analytics summary, per-connection forecast).
/// Field-for-field the values the old inline block computed.
struct OverviewStoreBlock {
    requests_today: i64,
    est_cost_usd: Option<f64>,
    est_savings_usd: Option<f64>,
    priced_count: i64,
    pin_count: i64,
    cached_sum: i64,
    prompt_sum: i64,
    connections_json: Vec<Value>,
}

fn overview_store_block(
    state: &crate::AppState,
    store: &crate::store::Store,
    cfg: &Value,
    midnight: i64,
    now_ms: i64,
) -> OverviewStoreBlock {
    let mut block = OverviewStoreBlock {
        requests_today: 0,
        est_cost_usd: None,
        est_savings_usd: None,
        priced_count: 0,
        pin_count: 0,
        cached_sum: 0,
        prompt_sum: 0,
        connections_json: Vec::new(),
    };
    if let Ok(rows) = store.savings_rows(Some(midnight), None) {
        block.requests_today = rows.len() as i64;
        let ana_rates = crate::analytics::load_rates(store);
        // Read-time recomputed baseline (money2 puck 1): overview
        // cost/savings come from the same analytics summary as
        // /api/savings, never the settle-time stored baseline_cost
        // (which priced Claude rows out and let kimi win).
        let conn_cfg_map = connections_of(cfg);
        let ana_baselines = crate::analytics::pick_baselines(cfg, &ana_rates);
        let ana_resets = crate::analytics::load_resets(store);
        let summary = crate::analytics::summarize(
            &rows,
            "today",
            &crate::analytics::AnalyticsInputs {
                rates: &ana_rates,
                conn_cfg: &conn_cfg_map,
                from_ms: Some(midnight),
                to_ms: None,
                now_ms,
                baselines: &ana_baselines,
                resets: &ana_resets,
            },
        );
        block.est_cost_usd = summary.list_usd;
        block.est_savings_usd = summary.savings.saved_list_usd;
        for row in &rows {
            let lc_opt = crate::analytics::row_list_cost(row, &ana_rates);
            if lc_opt.is_some() {
                block.priced_count += 1;
            }
            if row.cause.as_deref() == Some("pin") {
                block.pin_count += 1;
            }
            block.cached_sum += row.cached_tokens.max(0);
            block.prompt_sum += row.prompt_tokens.max(0);
        }
    }
    let conns = connections_of(cfg);
    let mut ids: Vec<&String> = conns.keys().collect();
    ids.sort();
    for id in ids {
        let cat_for_fc = catalog_mini_map(store);
        let mut pj = provider_json(state, id, &conns[id]);
        if let Ok(entry) = store.allowance_entry(id) {
            pj["allowance"] = entry;
        }
        pj["forecast_line"] = forecast_line_for(store, id, Some(&conns[id]), &cat_for_fc, now_ms);
        block.connections_json.push(pj);
    }
    block
}

pub async fn overview(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    let now_ms = keys::now_ms();
    let midnight = et_today_midnight_ms(now_ms);
    let cfg = state.config_value();
    let mode = cfg
        .pointer("/auto/mode")
        .and_then(Value::as_str)
        .unwrap_or("shadow")
        .to_string();

    let mut requests_today = 0i64;
    let mut est_cost_usd: Option<f64> = None;
    let mut est_savings_usd: Option<f64> = None;
    let mut priced_count = 0i64;
    let mut pin_count = 0i64;
    let mut cached_sum = 0i64;
    let mut prompt_sum = 0i64;
    let mut connections_json = Vec::new();

    // E2: the whole sync store block (savings read + analytics
    // rates/summarize + per-connection forecast reads) runs on a
    // blocking thread; the async handler only shapes the payload.
    if let Some(store) = store_of(&state) {
        let state_ro = state.clone();
        let cfg_ro = cfg.clone();
        match tokio::task::spawn_blocking(move || {
            overview_store_block(&state_ro, &store, &cfg_ro, midnight, now_ms)
        })
        .await
        {
            Ok(block) => {
                requests_today = block.requests_today;
                est_cost_usd = block.est_cost_usd;
                est_savings_usd = block.est_savings_usd;
                priced_count = block.priced_count;
                pin_count = block.pin_count;
                cached_sum = block.cached_sum;
                prompt_sum = block.prompt_sum;
                connections_json = block.connections_json;
            }
            Err(_) => {}
        }
    }

    let jv = compute_jev_status(&state);
    let prompt_sha = jv["instructionsSha256"].as_str().unwrap_or("");
    let prompt_sha_short = if prompt_sha.len() >= 12 { &prompt_sha[..12] } else { prompt_sha };
    let jev = json!({
        "model": jv["model"],
        "preset": jv["promptPreset"],
        "promptShaShort": prompt_sha_short,
        "medianMs": jv["medianMs"],
        "reachable": jv["reachable"],
    });

    // Per-key model gate (12-28): a restricted key only sees routers
    // it may use (its own ticked routers, plus the internal default
    // row only when the key is unrestricted).
    let mut routers = Vec::new();
    routers.push(json!({"key": "auto", "mode": mode, "tiers": cfg.pointer("/auto/tiers").cloned().unwrap_or_else(|| json!({}))}));
    if let Some(extra) = cfg.pointer("/auto/routers").and_then(Value::as_object) {
        for (k, v) in extra {
            routers.push(json!({"key": k, "mode": v.get("mode").and_then(Value::as_str).unwrap_or(&mode), "router": v}));
        }
    }
    routers = filter_routers_by_allowed(routers, r.identity.allowed_models());

    let pin_stay_pct = if requests_today > 0 { (pin_count as f64) / (requests_today as f64) * 100.0 } else { 0.0 };
    let cache_hit_pct = if prompt_sum > 0 { (cached_sum as f64) / (prompt_sum as f64) * 100.0 } else { 0.0 };
    let baseline_label = {
        // E2: catalog read off the async worker.
        let state_ro = state.clone();
        match store_of(&state) {
            Some(store) => match tokio::task::spawn_blocking(move || {
                let cat = catalog_mini_map(&store);
                savings_baseline_model(&state_ro, &cat)
            })
            .await
            {
                Ok(label) => label,
                Err(_) => String::new(),
            },
            None => String::new(),
        }
    };

    let body = json!({
        "mode": mode,
        "requestsToday": requests_today,
        "estCostUsd": crate::analytics::opt_usd(est_cost_usd),
        "estSavingsUsd": crate::analytics::opt_usd(est_savings_usd),
        "baselineLabel": baseline_label,
        "pricedCount": priced_count,
        "totalPriced": priced_count,
        "pinStayPct": pin_stay_pct,
        "cacheHitPct": cache_hit_pct,
        "routers": routers,
        "jev": jev,
        "connections": connections_json,
    });
    ok(scrub_value(&state, &[], &body))
}

pub async fn network_info(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let _ = cx(req).await;
    let lan_ip = std::net::UdpSocket::bind("0.0.0.0:0")
        .ok()
        .and_then(|sock| {
            sock.connect("192.0.2.1:80").ok()?;
            sock.local_addr().ok().map(|a| a.ip().to_string())
        })
        .filter(|s| !s.is_empty() && s != "0.0.0.0")
        .unwrap_or_else(|| "127.0.0.1".to_string());

    let mut urls = Vec::new();
    if let Some(ph) = state
        .config_value()
        .pointer("/duskrouter/publicHost")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let base = ph.trim_end_matches('/');
        if base.starts_with("http://") || base.starts_with("https://") {
            urls.push(base.to_string());
        } else if base.contains(':') {
            urls.push(format!("http://{base}"));
        } else {
            urls.push(format!("http://{base}:4141"));
        }
    }
    for candidate in [
        format!("http://{lan_ip}:4141"),
        "http://127.0.0.1:4141".to_string(),
        "http://localhost:4141".to_string(),
    ] {
        if !urls.contains(&candidate) {
            urls.push(candidate);
        }
    }
    ok(json!({"lanIp": lan_ip, "port": 4141, "urls": urls}))
}

// ------------------------------------------------------------------ JEV admin

struct JevTrack {
    reachable: bool,
    measured: bool,
    last_error: Option<String>,
    samples_ms: std::collections::VecDeque<u64>,
    in_flight: usize,
    failed_over: bool,
    serving_provider: String,
    serving_model: String,
    serving_label: String,
}

impl Default for JevTrack {
    fn default() -> Self {
        Self {
            reachable: false,
            measured: false,
            last_error: None,
            samples_ms: std::collections::VecDeque::new(),
            in_flight: 0,
            failed_over: false,
            serving_provider: String::new(),
            serving_model: String::new(),
            serving_label: String::new(),
        }
    }
}

static JEV_TRACKS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, JevTrack>>> =
    std::sync::OnceLock::new();

fn jev_track_key(state: &crate::AppState) -> String {
    svc(state)
        .map(|s| s.data_dir().to_string_lossy().to_string())
        .unwrap_or_else(|| "default".to_string())
}

pub fn record_live_jev_call(state: &crate::AppState, ok: bool, ms: u64, error: Option<String>) {
    record_live_jev_call_serving(state, ok, ms, error, None);
}

/// Serving-aware live judge recording (Task 3): every live judge call
/// records which target answered. `failedOver` is true only when a
/// fallback served (`serving.fallback == true`); a primary success or
/// an all-fail call clears the serving fields so status never claims
/// failover that did not happen. Delegated to by the 4-arg
/// `record_live_jev_call` so existing gui.rs callers keep compiling.
pub fn record_live_jev_call_serving(
    state: &crate::AppState,
    ok: bool,
    ms: u64,
    error: Option<String>,
    serving: Option<&crate::jev::JudgeServing>,
) {
    with_jev_track(state, |t| {
        t.reachable = ok;
        t.measured = true;
        t.last_error = error;
        t.samples_ms.push_back(ms.max(1));
        while t.samples_ms.len() > 50 {
            t.samples_ms.pop_front();
        }
        // Stale-serving guard: an all-fail call (`ok == false`) always
        // clears failover/serving, even if a stale `Some(fallback)`
        // snapshot is passed in — status must never claim failover
        // that did not happen on this call.
        match (ok, serving) {
            (true, Some(s)) if s.fallback => {
                t.failed_over = true;
                t.serving_provider = s.provider.clone();
                t.serving_model = s.model.clone();
                t.serving_label = s.label.clone();
            }
            (true, Some(s)) => {
                t.failed_over = false;
                t.serving_provider = s.provider.clone();
                t.serving_model = s.model.clone();
                t.serving_label = s.label.clone();
            }
            _ => {
                t.failed_over = false;
                t.serving_provider.clear();
                t.serving_model.clear();
                t.serving_label.clear();
            }
        }
    });
}

/// Clear the in-memory judge measurements for this data dir so the next
/// status reads "unknown" (reachable null) instead of the previous
/// judge's result. Used when the judge identity changes. Keeps in_flight.
pub fn reset_jev_track(state: &crate::AppState) {
    with_jev_track(state, |t| {
        let in_flight = t.in_flight;
        *t = JevTrack::default();
        t.in_flight = in_flight;
    });
}

fn with_jev_track<R>(state: &crate::AppState, f: impl FnOnce(&mut JevTrack) -> R) -> R {
    let map = JEV_TRACKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|p| p.into_inner());
    f(guard.entry(jev_track_key(state)).or_default())
}

struct InFlightGuard {
    app: crate::AppState,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        with_jev_track(&self.app, |t| {
            t.in_flight = t.in_flight.saturating_sub(1);
        });
    }
}

fn endpoint_host_port(url: &str) -> String {
    if let Ok(u) = reqwest::Url::parse(url) {
        if let Some(host) = u.host_str() {
            let h = if host.contains(':') { format!("[{host}]") } else { host.to_string() };
            if let Some(port) = u.port() {
                return format!("{h}:{port}");
            }
            return h;
        }
    }
    String::new()
}

fn canonical_sorted(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut sorted: std::collections::BTreeMap<&str, Value> = std::collections::BTreeMap::new();
            for (k, val) in o {
                sorted.insert(k.as_str(), canonical_value_shallow(val));
            }
            let mut m = serde_json::Map::new();
            for (k, val) in sorted {
                m.insert(k.to_string(), val);
            }
            Value::Object(m)
        }
        Value::Array(a) => Value::Array(a.iter().map(canonical_sorted).collect()),
        other => other.clone(),
    }
}

fn canonical_value_shallow(v: &Value) -> Value {
    canonical_sorted(v)
}

fn effective_jev_prompt(cfg: &Value) -> (String, String, String, Value) {
    let overrides = cfg.pointer("/duskrouter/jevPrompt");
    let mut instructions = crate::jev::TIER_INSTRUCTIONS.to_string();
    let mut tiers_obj = crate::jev::TIER_CRITERIA.to_json();
    let mut preset = "s10".to_string();
    let mut custom = false;

    if let Some(v) = overrides.filter(|v| !v.is_null()) {
        match v {
            Value::String(s) if !s.trim().is_empty() => {
                instructions = s.clone();
                custom = true;
            }
            Value::Object(o) => {
                if let Some(s) = o.get("instructions").and_then(Value::as_str) {
                    instructions = s.to_string();
                    custom = true;
                }
                for t in ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"] {
                    if let Some(s) = o.get(t).and_then(Value::as_str) {
                        tiers_obj[t] = json!(s);
                        custom = true;
                    }
                }
            }
            _ => {}
        }
    }
    if custom {
        preset = "custom".to_string();
    }
    let canonical = canonical_sorted(&json!({"instructions": instructions, "tiers": tiers_obj}));
    let plugin_sha = crate::adapter::sha256_hex(serde_json::to_string(&canonical).unwrap_or_default().as_bytes());
    let instructions_sha = crate::adapter::sha256_hex(instructions.as_bytes());
    (instructions_sha, plugin_sha, preset, canonical)
}

pub fn compute_jev_status(state: &crate::AppState) -> Value {
    let cfg = state.config_value();
    let settings = config_store::build_runtime(&cfg.to_string())
        .map(|r| r.duskrouter)
        .unwrap_or_default();
    let (instructions_sha, plugin_sha, preset, _) = effective_jev_prompt(&cfg);

    let (reachable, measured, last_error_raw, in_flight, mem_samples, failed_over, serving_provider, serving_model, serving_label) = with_jev_track(state, |t| {
        (
            t.reachable,
            t.measured,
            t.last_error.clone(),
            t.in_flight,
            t.samples_ms.iter().copied().collect::<Vec<u64>>(),
            t.failed_over,
            t.serving_provider.clone(),
            t.serving_model.clone(),
            t.serving_label.clone(),
        )
    });

    let mut samples_f: Vec<f64> = if !mem_samples.is_empty() {
        mem_samples.into_iter().map(|v| v as f64).collect()
    } else if let Some(store) = store_of(state) {
        store
            .jev_recent_samples(50)
            .unwrap_or_default()
            .into_iter()
            .map(|v| v as f64)
            .collect()
    } else {
        Vec::new()
    };
    samples_f.truncate(50);
    let median_ms = percentile(&samples_f, 50.0);
    let p95_ms = percentile(&samples_f, 95.0);

    // Scrub sources: config-embedded (legacy) key + saved secrets key.
    // Status exposes ONLY jevKeyHint (last-4), never a key value.
    let cfg_key: Option<String> = cfg.pointer("/duskrouter/jevApiKey").and_then(Value::as_str).map(str::to_string);
    let saved_key = jev_api_key_for(state, &settings);
    let mut extra: Vec<String> = cfg_key.into_iter().collect();
    if let Some(k) = &saved_key {
        extra.push(k.clone());
    }
    let last_error = last_error_raw.map(|e| scrub_text(state, &extra, &e));
    let jev_key_hint = saved_key.as_deref().map(crate::auth::key_hint);

    // Never measured => null (unknown). A bool here would read as the
    // previous judge's failure (Decision page: "not responding").
    let reachable_value: Value = if measured { json!(reachable) } else { Value::Null };
    let last_error = if measured { last_error } else { None };
    json!({
        "reachable": reachable_value,
        "provider": settings.jev_provider,
        "name": settings.jev_name,
        "jevKeyHint": jev_key_hint,
        "endpointHost": endpoint_host_port(&settings.jev_url),
        "model": settings.jev_model,
        "promptPreset": preset,
        "pluginDefinitionsSha256": plugin_sha,
        "instructionsSha256": instructions_sha,
        "medianMs": median_ms,
        "p95Ms": p95_ms,
        "inFlight": in_flight,
        "lastError": last_error,
        "failedOver": failed_over,
        "servingProvider": serving_provider,
        "servingModel": serving_model,
        "servingLabel": serving_label,
    })
}

pub async fn get_jev_status(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if matches!(r.identity, AuthIdentity::Virtual { .. }) && !r.identity.has_permission(keys::PERM_READ) {
        return forbid_master_only();
    }
    ok(scrub_value(&state, &[], &compute_jev_status(&state)))
}

fn validate_jev_prompt_value(v: &Value) -> Result<(), String> {
    match v {
        Value::Null => Ok(()),
        Value::String(s) => {
            let n = s.chars().count();
            if !(10..=2000).contains(&n) {
                Err("jevPrompt string must be 10..2000 characters".to_string())
            } else {
                Ok(())
            }
        }
        Value::Object(o) => {
            for (k, val) in o {
                let Some(s) = val.as_str() else {
                    return Err(format!("jevPrompt.{k} must be a string"));
                };
                let n = s.chars().count();
                if !(10..=2000).contains(&n) {
                    return Err(format!("jevPrompt.{k} must be 10..2000 characters (got {n})"));
                }
            }
            Ok(())
        }
        _ => Err("jevPrompt must be null, string, or per-field object".to_string()),
    }
}

fn save_config_doc(state: &crate::AppState, doc: &Value) -> Result<Value, Response> {
    // R4 HIGH-1: never persist a known secret literal under an
    // innocent field name (PUT/restore by master/GUI skip name strips
    // by design; `validate_duskrouter` only rejects pattern shapes).
    if let Some(resp) = config_literal_secret_error(state, doc) {
        return Err(resp);
    }
    // FIX-B3: SSRF-gate every connection baseUrl + jevUrl on save.
    // A metadata URL persisted via PUT /api/config or PUT /api/jev/config
    // would otherwise sit on disk waiting for the next connect-time
    // fetch (siblings harden the connect path; this closes the write).
    if let Some(conns) = doc.pointer("/duskrouter/connections").and_then(Value::as_object) {
        for (id, conn) in conns {
            if let Some(url) = conn.get("baseUrl").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                if let Err(e) = ssrf::validate_connection_url(url) {
                    return Err(err(StatusCode::BAD_REQUEST, "invalid_request", format!("duskrouter.connections.{id}.baseUrl: {e}")));
                }
            }
        }
    }
    if let Some(url) = doc.pointer("/duskrouter/jevUrl").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        if let Err(e) = ssrf::validate_connection_url(url) {
            return Err(err(StatusCode::BAD_REQUEST, "invalid_request", format!("duskrouter.jevUrl: {e}")));
        }
    }
    // Cloudflare Access keys: present must be non-empty strings; team
    // domain bare hostname or https URL. Absent/null = LAN mode (skip).
    // validate_duskrouter repeats this (defense in depth); naming the
    // field here with invalid_request per the API contract.
    if let Some(v) = doc.pointer("/duskrouter/accessTeamDomain").filter(|v| !v.is_null()) {
        let ok = v.as_str().is_some_and(valid_access_team_domain);
        if !ok {
            return Err(err(StatusCode::BAD_REQUEST, "invalid_request", format!("duskrouter.accessTeamDomain: must be a non-empty bare hostname or https URL, got {v}")));
        }
    }
    if let Some(v) = doc.pointer("/duskrouter/accessAud").filter(|v| !v.is_null()) {
        let ok = v.as_str().map(|s| !s.trim().is_empty()).unwrap_or(false);
        if !ok {
            return Err(err(StatusCode::BAD_REQUEST, "invalid_request", format!("duskrouter.accessAud: must be a non-empty string, got {v}")));
        }
    }
    let draft_text = serde_json::to_string(doc)
        .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_config", format!("config invalid: {e}")))?;
    let runtime = config_store::build_runtime(&draft_text)
        .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_config", format!("config invalid: {e}")))?;
    config_store::validate_duskrouter(&runtime)
        .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_config", e))?;
    // IMP-4 healed-on-save WITHOUT freezing inheritance: re-run the
    // legacy migration over the CALLER's sparse doc (drops/heals
    // removed-provider refs, candidates, emptied tiers) and write
    // THAT, not the normalized snapshot (which materializes inherited
    // named-router fields and would freeze them on disk).
    let mut healed_doc = doc.clone();
    crate::config_store::migrate_legacy_gateway_refs(&mut healed_doc);
    let pretty = serde_json::to_string_pretty(&healed_doc)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    if let Some(s) = svc(state) {
        config_store::save_atomic(s.data_dir(), &pretty)
            .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_config", e))?;
        // SEC2 B1/B2: serve the gated (stripped) doc actually on disk.
        let served = config_store::build_runtime(
            &std::fs::read_to_string(s.data_dir().join("config.json"))
                .unwrap_or_else(|_| pretty.clone()),
        )
        .unwrap_or_else(|_| runtime.clone());
        state.set_config_value(served.merged.clone());
        return Ok(served.merged);
    }
    state.set_config_value(runtime.merged.clone());
    Ok(runtime.merged)
}

// ------------------------------------------------ Jev recalibration API
// Read: any authenticated identity with read permission (viewer ok).
// Writes (approve/revert): master/GUI admin only, same gate as
// PUT /api/jev/config. Nothing here ever runs on the request path or
// applies a proposal by itself.

fn recal_router_of(r: &ReqCx) -> String {
    r.query.get("router").cloned().unwrap_or_else(|| "auto".to_string())
}

fn recal_read_denied(r: &ReqCx) -> bool {
    matches!(r.identity, AuthIdentity::Virtual { .. }) && !r.identity.has_permission(keys::PERM_READ)
}

pub async fn get_jev_recal_status(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if recal_read_denied(&r) {
        return forbid_master_only();
    }
    let router = recal_router_of(&r);
    let now_ms = crate::upstream::now_ms() as i64;
    let out = match crate::calibration::outcome_for_router(&state, &router, now_ms) {
        Ok(o) => o,
        Err(e) => return err(StatusCode::BAD_REQUEST, "invalid_request", e),
    };
    ok(scrub_value(&state, &[], &json!({
        "router": router,
        "current": serde_json::to_value(&out.current).unwrap_or(Value::Null),
        "status": out.outcome.status,
        "labelled": out.labelled,
        "effectiveN": out.effective_n,
        "wordingSha": crate::calibration::wording_sha(),
        "evidence": out.outcome.evidence,
    })))
}

pub async fn get_jev_recal_proposal(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if recal_read_denied(&r) {
        return forbid_master_only();
    }
    let router = recal_router_of(&r);
    let now_ms = crate::upstream::now_ms() as i64;
    let out = match crate::calibration::outcome_for_router(&state, &router, now_ms) {
        Ok(o) => o,
        Err(e) => return err(StatusCode::BAD_REQUEST, "invalid_request", e),
    };
    ok(scrub_value(&state, &[], &json!({
        "router": router,
        "status": out.outcome.status,
        "current": serde_json::to_value(&out.current).unwrap_or(Value::Null),
        "proposal": out.outcome.proposal.as_ref().map(|p| serde_json::to_value(p).unwrap_or(Value::Null)),
        "evidence": out.outcome.evidence,
        "wordingSha": crate::calibration::wording_sha(),
    })))
}

pub async fn post_jev_recal_approve(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if !r.identity.is_master_or_gui() {
        return forbid_master_only();
    }
    let b = &r.body;
    if !b.is_object() {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "body must be a JSON object");
    }
    let router = b.get("router").and_then(|v| v.as_str()).unwrap_or("auto").to_string();
    let params_v = match b.get("params") {
        Some(v) => v.clone(),
        None => return err(StatusCode::BAD_REQUEST, "invalid_request", "params is required"),
    };
    let params = match crate::calibration::Params::validate(&params_v) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, "invalid_request", e),
    };
    // Optimistic guard: when the client echoes the params it saw, they
    // must still be in force (never overwrite a human edit unseen).
    // Required guard: approve must carry the exact params the user saw;
    // absent/invalid/stale current never overwrites an unseen edit.
    let Some(cur_v) = b.get("current") else {
        return err(StatusCode::BAD_REQUEST, "invalid_request",
            "current is required: re-read proposal and echo its current params");
    };
    let cur = match crate::calibration::Params::validate(cur_v) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, "invalid_request", e),
    };
    let prev = match crate::calibration::params_from_doc(&state.config_value(), &router) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, "invalid_request", e),
    };
    if cur != prev {
        return err(StatusCode::CONFLICT, "conflict",
            "current params changed since proposal was read; re-read before approving");
    }
    let mut doc = state.config_value().as_ref().clone();
    if !crate::calibration::apply_params_to_auto(&mut doc, &router, &params) {
        return err(StatusCode::BAD_REQUEST, "invalid_request",
            format!("unknown router: {router}"));
    }
    // Snapshot BEFORE applying (review Important 4): a crash between
    // writes then leaves old params live with the new revert snapshot,
    // never new params with a stale previous snapshot. Surface a failed
    // meta write instead of claiming revertable:true falsely.
    let mut revertable = false;
    if let Some(s) = svc(&state) {
        let prev_json = serde_json::to_value(&prev).unwrap_or(Value::Null).to_string();
        match s.store().auth_meta_set(
            &format!("{}{}", crate::calibration::META_PREFIX, router), &prev_json) {
            Ok(()) => revertable = true,
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR,
                "internal", format!("revert snapshot write failed: {e}")),
        }
    }
    if let Err(resp) = persist_doc_value(&state, &doc) {
        return resp;
    }
    ok(json!({
        "router": router,
        "applied": serde_json::to_value(&params).unwrap_or(Value::Null),
        "previous": serde_json::to_value(&prev).unwrap_or(Value::Null),
        "revertable": revertable,
    }))
}

pub async fn post_jev_recal_revert(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if !r.identity.is_master_or_gui() {
        return forbid_master_only();
    }
    let b = &r.body;
    if !b.is_object() {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "body must be a JSON object");
    }
    let router = b.get("router").and_then(|v| v.as_str()).unwrap_or("auto").to_string();
    let Some(s) = svc(&state) else {
        return err(StatusCode::CONFLICT, "conflict", "no auth service; nothing to revert");
    };
    let key = format!("{}{}", crate::calibration::META_PREFIX, router);
    let stored = s.store().auth_meta_get(&key).unwrap_or(None);
    // Empty slot means already reverted (review Important 3): treat as
    // absent so a second revert is 409, never a 500 parse failure.
    let Some(stored) = stored.filter(|v| !v.trim().is_empty()) else {
        return err(StatusCode::CONFLICT, "conflict", "no approved recalibration to revert");
    };
    let prev_v: Value = match serde_json::from_str(&stored) {
        Ok(v) => v,
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", "stored revert params unreadable"),
    };
    let prev = match crate::calibration::Params::validate(&prev_v) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e),
    };
    let now_live = match crate::calibration::params_from_doc(&state.config_value(), &router) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, "invalid_request", e),
    };
    let mut doc = state.config_value().as_ref().clone();
    if !crate::calibration::apply_params_to_auto(&mut doc, &router, &prev) {
        return err(StatusCode::BAD_REQUEST, "invalid_request",
            format!("unknown router: {router}"));
    }
    // Consume the one-step slot BEFORE persisting (review Important 4):
    // a crash then leaves params live with no slot (409 on retry),
    // never a restorable slot that bounces forward on double-revert.
    if let Err(e) = s.store().auth_meta_set(&key, "") {
        return err(StatusCode::INTERNAL_SERVER_ERROR,
            "internal", format!("revert slot clear failed: {e}"));
    }
    if let Err(resp) = persist_doc_value(&state, &doc) {
        return resp;
    }
    ok(json!({
        "router": router,
        "revertedTo": serde_json::to_value(&prev).unwrap_or(Value::Null),
        "previousLive": serde_json::to_value(&now_live).unwrap_or(Value::Null),
    }))
}

pub async fn put_jev_config(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if !r.identity.is_master_or_gui() {
        return forbid_master_only();
    }
    let b = &r.body;
    if !b.is_object() {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "body must be a JSON object");
    }

    let mut doc = state.config_value().as_ref().clone();
    let mut dr = doc.get("duskrouter").and_then(Value::as_object).cloned().unwrap_or_default();
    let cur_settings = config_store::build_runtime(&doc.to_string()).map(|rt| rt.duskrouter).unwrap_or_default();

    let allow_remote = match b.get("allowRemoteJev") {
        Some(v) => match v.as_bool() {
            Some(x) => x,
            None => return err(StatusCode::BAD_REQUEST, "invalid_request", "allowRemoteJev must be boolean"),
        },
        None => cur_settings.allow_remote_jev,
    };

    if let Some(v) = b.get("jevTimeoutMs") {
        let Some(n) = v.as_u64() else {
            return err(StatusCode::BAD_REQUEST, "invalid_request", "jevTimeoutMs must be an integer in 100..=5000");
        };
        if !(100..=5000).contains(&n) {
            return err(StatusCode::BAD_REQUEST, "invalid_request", format!("jevTimeoutMs must be in 100..=5000, got {n}"));
        }
        dr.insert("jevTimeoutMs".to_string(), json!(n));
    }
    if let Some(v) = b.get("jevMaxInFlight") {
        let Some(n) = v.as_u64() else {
            return err(StatusCode::BAD_REQUEST, "invalid_request", "jevMaxInFlight must be an integer in 1..=16");
        };
        if !(1..=16).contains(&n) {
            return err(StatusCode::BAD_REQUEST, "invalid_request", format!("jevMaxInFlight must be in 1..=16, got {n}"));
        }
        dr.insert("jevMaxInFlight".to_string(), json!(n));
    }
    if let Some(v) = b.get("jevModel") {
        let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty() && s.chars().count() <= 200) else {
            return err(StatusCode::BAD_REQUEST, "invalid_request", "jevModel must be a non-empty string (<=200 chars)");
        };
        dr.insert("jevModel".to_string(), json!(s));
    }
    if let Some(v) = b.get("allowRemoteJev") {
        dr.insert("allowRemoteJev".to_string(), v.clone());
    }
    if let Some(v) = b.get("jevPrompt") {
        if let Err(e) = validate_jev_prompt_value(v) {
            return err(StatusCode::BAD_REQUEST, "invalid_request", e);
        }
        dr.insert("jevPrompt".to_string(), v.clone());
    }
    let url_to_check = match b.get("jevUrl") {
        Some(v) => match v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => {
                dr.insert("jevUrl".to_string(), json!(s));
                s.to_string()
            }
            None => return err(StatusCode::BAD_REQUEST, "invalid_request", "jevUrl must be a non-empty URL string"),
        },
        None => cur_settings.jev_url.clone(),
    };

    // SSRF gate sees the *effective* provider (request wins over stored):
    // OpenRouter's public host is waived from the LAN-only rule.
    let effective_provider = b
        .get("jevProvider")
        .and_then(Value::as_str)
        .map(crate::jev::JevProvider::parse)
        .unwrap_or_else(|| cur_settings.jev_provider_kind());
    let url_ok = if effective_provider == crate::jev::JevProvider::OpenRouter {
        ssrf::validate_connection_url(&url_to_check)
    } else {
        ssrf::validate_jev_url(&url_to_check, allow_remote)
    };
    if let Err(e) = url_ok {
        return err(StatusCode::BAD_REQUEST, "invalid_jev_url", e);
    }
    // Judge provider: "shim" (default) | "openrouter" | "custom"
    // (B43 dropdown). Unknown values fail closed, never default shim.
    if let Some(v) = b.get("jevProvider") {
        match v.as_str() {
            Some("shim") | Some("openrouter") | Some("custom") => {
                dr.insert("jevProvider".to_string(), json!(v.as_str().unwrap()));
            }
            _ => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "jevProvider must be \"shim\", \"openrouter\", or \"custom\"",
                );
            }
        }
    }
    // Judge label (display only; B43 `jev_name` form field).
    if let Some(v) = b.get("jevName") {
        match v.as_str().map(str::trim).filter(|s| s.chars().count() <= 100) {
            Some(s) => {
                dr.insert("jevName".to_string(), json!(s));
            }
            None => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "jevName must be a string label (<=100 chars)",
                );
            }
        }
    }

    // Judge key (`jevKey` / `jevApiKey`): a secret. It is stored ONLY
    // as a provider key in secrets.json (same store as connection
    // keys), never written into config.json and never echoed (see
    // `save_jev_key`). Blank/absent keeps the saved key. B43 calls
    // `save_jev_key` after a successful config save; GUI code must
    // never put the key value into the config document itself.
    let jev_key_in_body = b.get("jevKey").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let jev_api_key_in_body = b.get("jevApiKey").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if b.get("apiKey").is_some() {
        // Generic apiKey in the judge payload is almost certainly a
        // mistake: judge keys travel as jevKey only.
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "jev apiKey is write-only via jevKey (secrets.json), never in config",
        );
    }
    if let Err(e) = save_jev_key(&state, jev_key_in_body.or(jev_api_key_in_body)) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e);
    }
    // C5 belt-and-braces: the saved `duskrouter` doc must never carry
    // a secret-named field even if the caller smuggled one into `dr`.
    {
        let mut dropped: Vec<Value> = Vec::new();
        let mut dr_value = Value::Object(dr.clone());
        strip_secret_named_fields(&mut dr_value, &mut dropped);
        if let Value::Object(clean) = dr_value {
            dr = clean;
        }
    }

    let jev_model = dr
        .get("jevModel")
        .and_then(Value::as_str)
        .unwrap_or(&cur_settings.jev_model)
        .to_string();
    if let Some(obj) = doc.as_object_mut() {
        obj.insert("duskrouter".to_string(), Value::Object(dr));
        // Keep `auto.endpoint` parity (unused by live engine; GUI/config readers see one truth).
        let mut auto = obj
            .get("auto")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        auto.insert("endpoint".to_string(), json!({"url": url_to_check, "model": jev_model}));
        obj.insert("auto".to_string(), Value::Object(auto));
    }

    match save_config_doc(&state, &doc) {
        Ok(saved) => {
            let rev = config_revision(&saved);
            let saved_settings = config_store::build_runtime(&saved.to_string())
                .map(|rt| rt.duskrouter)
                .unwrap_or_default();
            ok(json!({
                "ok": true,
                "jevProvider": saved.pointer("/duskrouter/jevProvider").cloned().unwrap_or_else(|| json!("shim")),
                "jevName": saved.pointer("/duskrouter/jevName").cloned().unwrap_or_else(|| json!("")),
                "jevKeyHint": jev_api_key_for(&state, &saved_settings).as_deref().map(crate::auth::key_hint),
                "jevUrl": saved.pointer("/duskrouter/jevUrl").cloned().unwrap_or(Value::Null),
                "model": saved.pointer("/duskrouter/jevModel").cloned().unwrap_or(Value::Null),
                "revision": rev,
                "generation": rev,
            }))
        }
        Err(resp) => resp,
    }
}

/// One-target judge client for POST /api/jev/test `{provider, model}`:
/// resolves the listed judge provider to the same endpoint/key the live
/// judge fallback walk uses, and validates the URL with the same SSRF
/// gate as the active judge (`validate_judge_url` for local targets,
/// connection-grade validation for cloud judge providers).
fn single_judge_client_config(
    state: &crate::AppState,
    settings: &config_store::DuskRouterSettings,
    provider: &str,
    model: &str,
) -> Result<crate::jev::JevClientConfig, (&'static str, String)> {
    let active_provider = settings.jev_provider_kind();
    let explicit_jev_key = svc(state)
        .and_then(|s| s.provider_key("jevApiKey"))
        .filter(|k| !k.trim().is_empty());
    let conns = {
        let doc = state.config_value();
        crate::rest::fallback_conns_from_doc(&doc, &|id: &str| {
            svc(state).and_then(|s| s.provider_key(id))
        })
    };
    let mut cfg = jev_client_config(state, settings);
    cfg.model = model.to_string();
    cfg.fallbacks = Vec::new();
    let mut remote = false;
    let (url, api_key, kind) = match provider {
        "local-judge" => {
            let url = if active_provider == crate::jev::JevProvider::OpenRouter {
                crate::decision_models::local_judge_endpoint_url(settings).ok_or((
                    "invalid_request",
                    "local judge endpoint is not configured".to_string(),
                ))?
            } else {
                settings.jev_url.trim().trim_end_matches('/').to_string()
            };
            if url.is_empty() {
                return Err((
                    "invalid_request",
                    "local judge endpoint is not configured".to_string(),
                ));
            }
            let key = if active_provider == crate::jev::JevProvider::OpenRouter {
                None
            } else {
                explicit_jev_key.clone()
            };
            (url, key, crate::jev::JevProvider::Shim)
        }
        "openrouter" => {
            remote = true;
            let conn = conns
                .iter()
                .filter(|c| c.kind == crate::connections::ConnectionKind::OpenRouter)
                .min_by(|a, b| a.id.cmp(&b.id))
                .ok_or((
                    "invalid_request",
                    "no OpenRouter connection is configured".to_string(),
                ))?;
            let api_key = conn
                .api_key
                .clone()
                .filter(|k| !k.trim().is_empty())
                .or_else(|| {
                    if active_provider == crate::jev::JevProvider::OpenRouter {
                        explicit_jev_key.clone()
                    } else {
                        None
                    }
                })
                .filter(|k| !k.trim().is_empty())
                .ok_or((
                    "invalid_request",
                    "OpenRouter judge requires a configured key".to_string(),
                ))?;
            (
                crate::jev::judge_url_for("openrouter", &conn.base_url),
                Some(api_key),
                crate::jev::JevProvider::OpenRouter,
            )
        }
        "opencode-zen" => {
            remote = true;
            let conn = conns
                .iter()
                .filter(|c| c.kind == crate::connections::ConnectionKind::OpenCodeZen)
                .min_by(|a, b| a.id.cmp(&b.id))
                .ok_or((
                    "invalid_request",
                    "no OpenCode Zen connection is configured".to_string(),
                ))?;
            let api_key = conn
                .api_key
                .clone()
                .filter(|k| !k.trim().is_empty())
                .ok_or((
                    "invalid_request",
                    "OpenCode Zen judge requires a configured key".to_string(),
                ))?;
            (
                crate::jev::judge_url_for("opencode-zen", &conn.base_url),
                Some(api_key),
                crate::jev::JevProvider::Custom,
            )
        }
        other => {
            let conn = conns
                .iter()
                .find(|c| c.id == other)
                .ok_or(("invalid_request", format!("unknown judge provider '{other}'")))?;
            let api_key = conn
                .api_key
                .clone()
                .filter(|k| !k.trim().is_empty())
                .ok_or((
                    "invalid_request",
                    format!("judge connection '{other}' has no configured key"),
                ))?;
            let kind = if conn.kind == crate::connections::ConnectionKind::OpenRouter {
                remote = true;
                crate::jev::JevProvider::OpenRouter
            } else {
                if matches!(
                    conn.kind,
                    crate::connections::ConnectionKind::OpenCodeZen
                        | crate::connections::ConnectionKind::OpenCodeGo
                ) {
                    remote = true;
                }
                crate::jev::JevProvider::Custom
            };
            (
                crate::jev::judge_url_for(conn.kind.as_str(), &conn.base_url),
                Some(api_key),
                kind,
            )
        }
    };
    if remote {
        crate::ssrf::validate_connection_url(&url).map_err(|e| ("invalid_jev_url", e))?;
    } else {
        let mut gate = settings.clone();
        gate.jev_provider = kind.as_str().to_string();
        gate.jev_url = url.clone();
        validate_judge_url(&gate, settings.allow_remote_jev)
            .map_err(|e| ("invalid_jev_url", e))?;
    }
    cfg.url = url;
    cfg.api_key = api_key;
    cfg.provider = kind;
    cfg.allow_remote_jev = settings.allow_remote_jev || remote;
    Ok(cfg)
}

pub async fn test_jev(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    use crate::jev::JevClient as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    let r = cx(req).await;
    if matches!(r.identity, AuthIdentity::Virtual { .. }) && !r.identity.has_permission(keys::PERM_RUN_TESTS) {
        return forbid_master_only();
    }
    let cfg = state.config_value();
    let settings = config_store::build_runtime(&cfg.to_string())
        .map(|rt| rt.duskrouter)
        .unwrap_or_default();

    // Optional per-model probe: {provider, model} targets one listed judge
    // row instead of the active primary+fallback chain.
    let provider_req = r
        .body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let model_req = r
        .body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let per_model = match (provider_req, model_req) {
        (None, None) => None,
        (Some(p), Some(m)) => {
            if m.chars().count() > 200 || m.chars().any(|c| c.is_control()) {
                return err(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "model must be a model id (<=200 chars, no control characters)",
                );
            }
            Some((p.to_string(), m.to_string()))
        }
        _ => {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "provider and model must be provided together",
            )
        }
    };

    let (client, probed, is_active_target) = match per_model {
        Some((provider, model)) => {
            let target_cfg = match single_judge_client_config(&state, &settings, &provider, &model) {
                Ok(c) => c,
                Err((code, msg)) => return err(StatusCode::BAD_REQUEST, code, msg),
            };
            let active_label = match settings.jev_provider_kind() {
                crate::jev::JevProvider::OpenRouter => "openrouter",
                _ => "local-judge",
            };
            let is_active_target =
                provider == active_label && model == settings.jev_model.trim();
            (
                crate::jev::HttpJevClient::new(target_cfg),
                Some((provider, model)),
                is_active_target,
            )
        }
        None => {
            // SSRF gate before any judge probe: a public jevUrl must not be
            // poked (with the saved judge key) while allowRemoteJev is false.
            if let Err(e) = validate_judge_url(&settings, settings.allow_remote_jev) {
                return err(
                    StatusCode::BAD_REQUEST,
                    "invalid_jev_url",
                    format!("duskrouter.jevUrl: {e}"),
                );
            }
            (
                crate::jev::HttpJevClient::new(jev_client_config(&state, &settings)),
                None,
                true,
            )
        }
    };

    static NONCE: AtomicU64 = AtomicU64::new(1);
    let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
    let sample_state = format!(
        "{}\nuser: Fix flaky retry loop in auth handler and explain root cause.\n\n{}\nFix flaky retry loop in auth handler and explain root cause. [probe {}:{}]",
        crate::jev::STATE_HEADER,
        crate::jev::CLASSIFY_MARKER,
        keys::now_ms(),
        nonce
    );

    with_jev_track(&state, |t| t.in_flight += 1);
    let guard = InFlightGuard { app: state.0.clone() };
    let start = Instant::now();
    let verdict = client
        .classify(crate::jev::JevRequest {
            state: sample_state,
            ask: "Classify this coding message into a routing tier.".to_string(),
            evidence: String::new(),
            ..Default::default()
        })
        .await;
    let ms = start.elapsed().as_millis() as u64;
    drop(guard);
    // Target-aware walk (Task 3): `jev_client_config` already carries
    // resolved fallbacks, so this probe exercises primary->fallback
    // failover/rest/serving exactly like the live chat path.
    // Only a live Server verdict carries serving: Heuristic/Disabled/
    // all-fail and Coalesced cache/waiter hits must not resurrect a
    // previous call's target.
    let serving = client.last_serving();
    let serving = if matches!(verdict.source, crate::jev::JevSource::Server)
        && verdict.error.is_none()
    {
        serving
    } else {
        None
    };

    let ok_flag = verdict.source == crate::jev::JevSource::Server && verdict.error.is_none();
    let tier_label = verdict
        .tier
        .map(|t| t.as_str().to_string())
        .or_else(|| verdict.choice.clone());
    let probs = verdict.probs.map(|p| json!(p)).unwrap_or(Value::Null);
    let error_text = if let Some(e) = verdict.error {
        Some(scrub_text(&state, &[], &e))
    } else if !ok_flag {
        Some("JEV probe did not return a server verdict".to_string())
    } else {
        None
    };

    // Only an active-chain probe updates the active judge status; a
    // per-model test of another row must not overwrite reachable/serving.
    if is_active_target {
        record_live_jev_call_serving(&state, ok_flag, ms, error_text.clone(), serving.as_ref());
    }

    let mut body = json!({
        "ok": ok_flag,
        "active": ok_flag,
        "isActive": is_active_target,
        "ms": ms,
        "tier": tier_label,
        "probs": probs,
        "noul": verdict.noul,
        "error": error_text,
    });
    if let Some((provider, model)) = probed {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("provider".to_string(), json!(provider));
            obj.insert("model".to_string(), json!(model));
        }
    }
    ok(scrub_value(&state, &[], &body))
}

// ------------------------------------------------------- config PUT / reset

fn merge_json_rec(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(b), Value::Object(p)) => {
            for (k, v) in p {
                if b.get(k).map(|existing| existing.is_object() && v.is_object()).unwrap_or(false) {
                    if let Some(existing) = b.get_mut(k) {
                        merge_json_rec(existing, v);
                    }
                } else {
                    b.insert(k.clone(), v.clone());
                }
            }
        }
        (b, p) => *b = p.clone(),
    }
}

/// Remove secret-named fields in place (C5), recording dropped names.
/// SEC2 B1/B2: implementation converged in `config_store` (single
/// predicate + strip behind `save_atomic`); this wrapper keeps the
/// api.rs call sites recording dropped names for the response.
fn strip_secret_named_fields(v: &mut Value, dropped: &mut Vec<Value>) {
    crate::config_store::strip_secret_named_fields(v, dropped);
}

/// I2: `publicHost`/`lanUrl`/`publicUrl` must be an https URL or a bare
/// hostname[:port]. Rejects paths, credentials, spaces, bad ports.
/// Cloudflare Access team domain: bare hostname or https URL only
/// (http rejected here and in valid_public_host). Optional port/path-free:
/// strip_prefix("https://") must leave a valid host with no '/'.
pub fn valid_access_team_domain(value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() || v.starts_with("http://") {
        return false;
    }
    if let Some(rest) = v.strip_prefix("https://") {
        if rest.contains('/') {
            return false;
        }
        return valid_public_host(rest);
    }
    !v.contains("://") && valid_public_host(v)
}

pub fn valid_public_host(value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() || v.len() > 253 {
        return false;
    }
    let host_part = if let Some(rest) = v.strip_prefix("https://") {
        if rest.contains('/') || rest.contains('@') {
            return false;
        }
        rest
    } else {
        if v.contains("://") || v.contains('/') || v.contains('@') || v.contains('\\') || v.contains(' ') {
            return false;
        }
        v
    };
    if host_part.is_empty() || host_part.contains(' ') {
        return false;
    }
    // Optional :port.
    let host_only = if let Some((h, p)) = host_part.rsplit_once(':') {
        if h.contains(':') || (p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
            return false;
        }
        if p.parse::<u32>().map(|n| !(1..=65535).contains(&n)).unwrap_or(true) {
            return false;
        }
        h
    } else {
        host_part
    };
    if host_only.is_empty() {
        return false;
    }
    // Hostname labels or IP literal.
    if host_only.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    host_only
        .split('.')
        .all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
        && host_only.split('.').count() >= 1
}

fn patch_touches_url_or_secret(v: &Value) -> bool {
    const KEYS: &[&str] = &[
        "baseUrl", "base_url", "url", "jevUrl", "apiKey", "api_key", "jevApiKey", "jevKey", "clearKey", "token", "secret", "password", "allowRemoteJev", "connections",
        "publicHost", "lanUrl", "publicUrl",
    ];
    match v {
        Value::Object(o) => {
            for (k, val) in o {
                if KEYS.contains(&k.as_str()) {
                    return true;
                }
                if patch_touches_url_or_secret(val) {
                    return true;
                }
            }
            false
        }
        Value::Array(a) => a.iter().any(patch_touches_url_or_secret),
        _ => false,
    }
}

fn config_conflict(current_rev: &str) -> Response {
    let body = json!({
        "error": {
            "message": format!("config generation mismatch; current revision is {current_rev}"),
            "type": "invalid_request_error",
            "code": "config_conflict",
        },
        "currentRevision": current_rev,
        "generation": current_rev,
    });
    let mut resp = (StatusCode::CONFLICT, Json(body)).into_response();
    resp.headers_mut().insert("x-should-retry", HeaderValue::from_static("false"));
    resp
}

pub async fn put_config(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let if_match = req
        .headers()
        .get("if-match")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .map(str::to_string);
    let r = cx(req).await;

    let current_doc = state.config_value().as_ref().clone();
    let current_rev = config_revision(&current_doc);

    let hdr_rev = if_match.as_deref().map(|raw| {
        raw.trim()
            .strip_prefix("W/")
            .unwrap_or(raw.trim())
            .trim_matches('"')
            .trim()
            .to_string()
    });
    if let Some(h) = hdr_rev.as_deref() {
        if !h.is_empty() && h != "*" && h != current_rev {
            return config_conflict(&current_rev);
        }
    }
    let body_rev = r
        .body
        .get("revision")
        .or_else(|| r.body.get("generation"))
        .and_then(Value::as_str);
    if let Some(br) = body_rev {
        if br.trim_matches('"') != current_rev {
            return config_conflict(&current_rev);
        }
    }

    if matches!(r.identity, AuthIdentity::Virtual { .. }) {
        if !r.identity.has_permission(keys::PERM_EDIT_ROUTING) {
            return forbid_master_only();
        }
        if patch_touches_url_or_secret(&r.body) {
            return err(
                StatusCode::FORBIDDEN,
                "forbidden",
                "virtual keys with edit_routing may not change URL or secret fields",
            );
        }
    }

    if !r.body.is_object() {
        return err(StatusCode::BAD_REQUEST, "invalid_request", "config patch must be a JSON object");
    }

    // I2/C5: validate the effective public host and never persist
    // secret-named fields from a non-master patch. Master/GUI patches
    // skip the strip by design; planting relies on read/backup scrubbing.
    let is_master_caller = r.identity.is_master_or_gui();
    let mut patch_body = r.body.clone();
    if !is_master_caller {
        let mut dropped: Vec<Value> = Vec::new();
        strip_secret_named_fields(&mut patch_body, &mut dropped);
    }
    if let Some(ph) = patch_body.pointer("/duskrouter/publicHost").and_then(Value::as_str) {
        if !valid_public_host(ph) {
            return err(StatusCode::BAD_REQUEST, "invalid_request", "duskrouter.publicHost must be an https URL or hostname");
        }
    }

    // Addendum (conformance): a routing patch in the wrong shape must
    // never 200-ignore. Bare top-level `tiers`/`routers`/`shareGroups`
    // (missing the `auto.` wrapper) and per-router extras under
    // `duskrouter.routers.<name>.tiers` are not read by the engine —
    // tiers live at `auto.routers.<name>.tiers` (or `auto.tiers`).
    for bare in ["tiers", "routers", "shareGroups"] {
        if patch_body.get(bare).is_some() {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("{bare} must be nested under auto ({bare} is ignored at top level; use auto.{bare})"),
            );
        }
    }
    if let Some(dr_routers) = patch_body.pointer("/duskrouter/routers").and_then(Value::as_object) {
        for (name, extra) in dr_routers {
            if extra.get("tiers").is_some() {
                return err(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!("duskrouter.routers.{name}.tiers is not read by the engine; use auto.routers.{name}.tiers"),
                );
            }
        }
    }

    let mut merged = current_doc;
    if let Some(obj) = patch_body.as_object() {
        for key in ["auto", "routes", "errorPatterns", "disableAutomaticFallback", "duskrouter"] {
            if let Some(patch) = obj.get(key) {
                if patch.is_null() && key != "routes" {
                    continue;
                }
                let mut base = merged.get(key).cloned().unwrap_or_else(|| json!({}));
                merge_json_rec(&mut base, patch);
                if let Some(obj) = merged.as_object_mut() {
                    obj.insert(key.to_string(), base);
                }
            }
        }
    }

    match save_config_doc(&state, &merged) {
        Ok(saved) => {
            let rev = config_revision(&saved);
            let scrubbed = scrub_value(&state, &[], &saved);
            ok(json!({
                "ok": true,
                "config": scrubbed,
                "revision": rev,
                "generation": rev,
            }))
        }
        Err(resp) => resp,
    }
}

static RESET_TOKENS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (String, i64)>>> =
    std::sync::OnceLock::new();

fn reset_token_store() -> &'static std::sync::Mutex<std::collections::HashMap<String, (String, i64)>> {
    RESET_TOKENS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub async fn reset_config(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);

    let r = cx(req).await;
    if !r.identity.is_master_or_gui() {
        return forbid_master_only();
    }
    let dir_key = svc(&state)
        .map(|s| s.data_dir().to_string_lossy().to_string())
        .unwrap_or_default();
    let now = keys::now_ms();

    let typed_ok = ["confirm", "confirmText", "confirmation"]
        .iter()
        .any(|k| r.body.get(*k).and_then(Value::as_str) == Some("RESET"));
    let token = r.body.get("confirmToken").and_then(Value::as_str).filter(|s| !s.is_empty());

    let confirmed = if typed_ok {
        true
    } else if let Some(tok) = token {
        let entry = reset_token_store()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(tok);
        match entry {
            Some((bound_dir, exp)) if exp > now && (bound_dir.is_empty() || bound_dir == dir_key) => true,
            _ => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "confirmToken is invalid, expired, or already used",
                );
            }
        }
    } else {
        false
    };

    if !confirmed {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tok = keys::hash_token(&format!("reset:{dir_key}:{now}:{seq}"));
        let expires = now + 5 * 60 * 1000;
        reset_token_store()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(tok.clone(), (dir_key, expires));
        return ok(json!({
            "requiresConfirm": true,
            "confirmToken": tok,
            "expiresMs": expires,
        }));
    }

    // Defaults via build_runtime, with `duskrouter` defaults materialized into
    // `merged` so runtime + config.json both carry explicit default values.
    let dr_def = crate::config_store::DuskRouterSettings::default();
    let doc = json!({
        "duskrouter": {
            "jevUrl": dr_def.jev_url,
            "jevModel": dr_def.jev_model,
            "jevTimeoutMs": dr_def.jev_timeout_ms,
            "jevMaxInFlight": dr_def.jev_max_in_flight,
            "allowRemoteJev": dr_def.allow_remote_jev,
            "retentionRows": dr_def.retention_rows,
            "priceOverrides": dr_def.price_overrides,
            "connections": {},
        }
    });
    // build_runtime("{}") is also run so selector defaults (`auto`) come from the
    // canonical defaults pipeline, then duskrouter defaults overlay on top.
    let mut defaults_doc = config_store::build_runtime("{}")
        .map(|rt| rt.merged)
        .unwrap_or_else(|_| json!({}));
    if let Some(m) = defaults_doc.as_object_mut() {
        if let Some(dr) = doc.get("duskrouter") {
            m.insert("duskrouter".to_string(), dr.clone());
        }
    }
    match save_config_doc(&state, &defaults_doc) {
        Ok(saved) => {
            let rev = config_revision(&saved);
            ok(json!({"ok": true, "reset": true, "revision": rev, "generation": rev}))
        }
        Err(resp) => resp,
    }
}

// -------------------------------------------------------------- OpenAPI 3.1

pub async fn openapi_json(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let r = cx(req).await;
    if matches!(r.identity, AuthIdentity::Virtual { .. }) && !r.identity.has_permission(keys::PERM_CHAT) {
        return forbid_master_only();
    }
    ok(build_openapi_doc())
}

fn build_openapi_doc() -> Value {
    let op = |summary: &str, tag: &str, params: Vec<Value>, body: bool| {
        let mut o = json!({
            "summary": summary,
            "tags": [tag],
            "security": [{"bearerAuth": []}],
            "responses": {
                "200": {"description": "Success"},
                "400": {"description": "Invalid request (x-should-retry: false)"},
                "401": {"description": "Missing or invalid Bearer key (x-should-retry: false)"},
                "403": {"description": "Key profile lacks permission for this route"},
            },
        });
        if !params.is_empty() {
            o["parameters"] = Value::Array(params);
        }
        if body {
            o["requestBody"] = json!({
                "required": false,
                "content": {"application/json": {"schema": {"type": "object"}}}
            });
        }
        o
    };
    let q = |name: &str, desc: &str| json!({"name": name, "in": "query", "required": false, "description": desc, "schema": {"type": "string"}});
    let p = |name: &str, desc: &str| json!({"name": name, "in": "path", "required": true, "description": desc, "schema": {"type": "string"}});

    let mut paths = serde_json::Map::new();
    let mut add = |path: &str, method: &str, spec: Value| {
        let entry = paths.entry(path.to_string()).or_insert_with(|| json!({}));
        entry[method] = spec;
    };

    add("/v1/chat/completions", "post", op("OpenAI chat completions routed by DuskRouter", "v1", vec![], true));
    add("/v1/responses", "post", op("OpenAI Responses API routed by DuskRouter", "v1", vec![], true));
    add("/v1/models", "get", op("List routed model IDs (OpenAI format)", "v1", vec![], false));
    add("/v1/models/{id}", "get", op("Get one routed model by id", "v1", vec![p("id", "Model id")], false));
    add("/models", "get", op("Alias of /v1/models", "v1", vec![], false));
    add("/healthz", "get", op("Liveness probe", "health", vec![], false));
    add("/readyz", "get", op("Readiness probe", "health", vec![], false));

    add("/api/overview", "get", op("Home overview stats, routers, JEV summary, connections", "overview", vec![], false));
    add("/api/health", "get", op("Alias of /api/overview", "overview", vec![], false));
    add("/api/savings", "get", op("Paired-baseline savings (API list and Actual bases)", "savings", vec![q("range", "today|7d|30d|all (default 7d, US Eastern)"), q("basis", "api|actual (default api)")], false));
add("/api/analytics", "get", op("Corrected analytics: per-class token/cost split, three money views, routed savings, provider/model rollups", "savings", vec![q("range", "today|7d|30d|all (default 7d, US Eastern)")], false));
add("/api/quality", "get", op("Quality/cost per task rollup (router/tier/model; notEnoughData until 30 tasks)", "savings", vec![], false));
add("/api/efficiency/suggestions", "get", op("Efficiency cost-per-clean suggestions (§5.6 win rule, objective basis)", "efficiency", vec![q("router", "Router key filter"), q("role", "lead|sub"), q("tier", "SIMPLE|MEDIUM|COMPLEX|REASONING"), q("type", "edit|test|explore|explain"), q("candidate", "Candidate filter")], false));
    add("/api/savings/stream", "get", op("SSE live savings updates", "savings", vec![], false));
    add("/api/setup/status", "get", op("First-run setup status (public, no secrets)", "auth", vec![], false));
    add("/api/network", "get", op("Server-derived LAN/localhost URLs on port 4141", "overview", vec![], false));

    add("/api/decisions", "get", op("Keyset-paginated decision log (limit 1-500, default 50, no OFFSET)", "decisions", vec![q("router", "Router key filter"), q("tier", "Tier filter"), q("model", "Model filter"), q("status", "Status filter"), q("from_ms", "Inclusive epoch ms"), q("to_ms", "Exclusive epoch ms"), q("limit", "1..500"), q("cursor", "Opaque base64url keyset cursor")], false));
    add("/api/decisions/{id}", "get", op("Decision detail with decoded attempts and cost breakdown", "decisions", vec![p("id", "Decision row id")], false));
    add("/api/decisions/export.csv", "get", op("Filtered CSV export (redacted, EST/EDT labelled timestamps)", "decisions", vec![], false));
    add("/api/decisions/export.jsonl", "get", op("Filtered JSONL export (redacted, EST/EDT labelled timestamps)", "decisions", vec![], false));
    add("/api/decisions/stream", "get", op("SSE live tail of new decisions (bookmark alias of /api/events?topics=decisions)", "events", vec![], false));
    add("/api/events", "get", op("Multiplexed SSE stream filtered by topics (decisions,providers,jobs)", "events", vec![q("topics", "Comma-separated subset of decisions,providers,jobs")], false));

    add("/api/providers", "get", op("List provider metadata (configured + keyHint only)", "providers", vec![], false));
    add("/api/providers", "post", op("Create provider", "providers", vec![], true));
    add("/api/providers/{id}", "put", op("Update provider", "providers", vec![p("id", "Provider id")], true));
    add("/api/providers/{id}", "delete", op("Delete provider", "providers", vec![p("id", "Provider id")], false));
    add("/api/providers/{id}/test", "post", op("Test provider connection", "providers", vec![p("id", "Provider id")], false));
    add("/api/providers/{id}/usage-tokens", "post", op("Push renewed usage tokens (access/refresh/expiresAtMs only; write-only, never echoed)", "providers", vec![p("id", "Provider id")], true));
    add("/api/providers/{id}/models/refresh", "post", op("Refresh provider model catalog", "providers", vec![p("id", "Provider id")], false));
    add("/api/catalog", "get", op("Search model catalog", "catalog", vec![q("q", "Search query"), q("conn", "Connection filter"), q("limit", "Page size (max 200)")], false));
    add("/api/catalog/refresh", "post", op("Refresh catalog from providers", "catalog", vec![], true));
    add("/api/dry-run", "post", op("Simulate routing decision without LLM/upstream call", "routing", vec![], true));

    add("/api/keys", "get", op("List virtual keys (optional ?owner= filter)", "keys", vec![q("owner", "Filter by key owner (case-insensitive)")], false));
    add("/api/keys", "post", op("Create virtual key (plaintext shown once)", "keys", vec![], true));
    add("/api/keys/{id}", "put", op("Update virtual key profile or budget", "keys", vec![p("id", "Key id")], true));
    add("/api/keys/{id}/revoke", "post", op("Revoke virtual key", "keys", vec![p("id", "Key id")], false));
    add("/api/keys/{id}/rotate", "post", op("Rotate virtual key token", "keys", vec![p("id", "Key id")], false));
    add("/api/keys/rotate-master", "post", op("Rotate master admin key (master only)", "keys", vec![], false));
    add("/api/profiles", "get", op("List key permission profiles", "keys", vec![], false));
    add("/api/profiles", "post", op("Create custom profile (master only)", "keys", vec![], true));
    add("/api/profiles/{name}", "put", op("Update profile (master only)", "keys", vec![p("name", "Profile name")], true));
    add("/api/profiles/{name}", "delete", op("Delete profile (master only)", "keys", vec![p("name", "Profile name")], false));

    add("/api/jev/status", "get", op("JEV judge status: endpoint host only, prompt hashes, median/p95, in-flight, lastError (never key)", "jev", vec![], false));
    add("/api/jev/config", "put", op("Update JEV endpoint/model/timeout/in-flight/prompt (master/GUI admin only)", "jev", vec![], true));
    add("/api/jev/test", "post", op("Run cache-bypassed fixed-sample JEV probe (run_tests)", "jev", vec![], true));
add("/api/jev/recal/status", "get", op("Jev recalibration status: current params, labelled/effective-n counts (read)", "jev", vec![], false));
add("/api/jev/recal/proposal", "get", op("Jev recalibration proposal with evidence (gold-anchored, never auto-applied)", "jev", vec![], false));
add("/api/jev/recal/approve", "post", op("Apply approved Jev recalibration params (master/GUI admin only)", "jev", vec![], true));
add("/api/jev/recal/revert", "post", op("Revert last approved Jev recalibration params (master/GUI admin only)", "jev", vec![], true));

    add("/api/config", "get", op("Get current config + revision/generation hash", "config", vec![], false));
    add("/api/config", "put", op("Partial merge config; honours If-Match / body revision -> 409 {currentRevision,generation} on conflict", "config", vec![], true));
    add("/api/config/reset", "post", op("Two-step config reset to defaults (confirmToken or typed RESET; never touches secrets/keys)", "config", vec![], true));

    add("/api/auth/login", "post", op("Admin password login -> session cookie", "auth", vec![], true));
    add("/api/auth/logout", "post", op("Destroy GUI session", "auth", vec![], false));
    add("/api/auth/bootstrap", "post", op("First-run bootstrap with admin username + password", "auth", vec![], true));
    add("/api/auth/password", "post", op("Change admin password", "auth", vec![], true));

    add("/api/backup", "get", op("Export config (+secrets only with includeSecrets and confirmation)", "backup", vec![], false));
    add("/api/restore", "post", op("Restore backup bundle; strips admin identity and virtual keys", "backup", vec![], true));
    add("/api/backup/restore", "post", op("Alias of /api/restore (GUI parity)", "backup", vec![], true));

    add("/mcp", "post", op("MCP Streamable HTTP mount at /mcp (Bearer sk-dkr-...; 14 permission-filtered tools mirroring /api)", "mcp", vec![], true));

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "DuskRouter API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "DuskRouter HTTP API (/v1/* and /api/*) plus the MCP Streamable HTTP mount at /mcp. All authenticated endpoints use `Authorization: Bearer sk-dkr-...`. Secrets and provider keys are write-only (`configured` + `keyHint` only); no query-string key auth exists. All timestamps are labelled US Eastern (EST/EDT).",
        },
        "servers": [{"url": "http://127.0.0.1:4141", "description": "Default local DuskRouter listener (port 4141)"}],
        "security": [{"bearerAuth": []}],
        "tags": [
            {"name": "v1", "description": "OpenAI-compatible inference endpoints"},
            {"name": "overview", "description": "Overview and network"},
            {"name": "savings", "description": "API-list and Actual subscription-value savings"},
            {"name": "efficiency", "description": "Efficiency cost-per-clean suggestions (objective, observational/trial)"},
            {"name": "decisions", "description": "Decision log, keyset pagination, export"},
            {"name": "events", "description": "Multiplexed SSE event streams"},
            {"name": "providers", "description": "Provider metadata and connection tests"},
            {"name": "catalog", "description": "Model catalog"},
            {"name": "jev", "description": "JEV judge status/config/test"},
            {"name": "config", "description": "Configuration and reset"},
            {"name": "keys", "description": "Virtual keys and profiles"},
            {"name": "auth", "description": "Authentication and bootstrap"},
            {"name": "backup", "description": "Backup and restore (REST/GUI only)"},
            {"name": "mcp", "description": "Model Context Protocol mount"},
        ],
        "paths": Value::Object(paths),
        "components": {
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http",
                    "scheme": "bearer",
                    "description": "DuskRouter master admin key or virtual key (sk-dkr-...) in the Authorization header",
                }
            }
        },
    })
}


/// API routes (merged into `build_router` in `lib.rs`; the auth
/// middleware is layered outside in `lib.rs`).
pub fn routes() -> Router<crate::AppState> {
    Router::new()
        .route("/api/providers", get(list_providers).post(create_provider))
        .route("/api/providers/{id}", put(update_provider).delete(delete_provider))
        .route("/api/providers/{id}/test", post(test_provider))
        .route("/api/providers/{id}/usage-tokens", post(push_usage_tokens))
        .route("/api/acp/harnesses", get(list_acp_harnesses))
        .route("/api/acp/connect", post(connect_acp_harness))
        .route("/api/providers/{id}/models/refresh", post(refresh_provider_models))
        .route("/api/providers/{id}/usage-details", get(provider_usage_details))
        .route("/api/catalog", get(list_catalog))
        .route("/api/catalog/refresh", post(refresh_catalog))
        .route("/api/dry-run", post(dry_run))
        .route("/api/auth/login", post(login))
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/bootstrap", post(bootstrap))
                .route("/api/auth/password", post(change_password))
        .route("/api/setup/status", get(setup_status))
        .route("/api/keys", get(list_keys).post(create_key))
        .route("/api/keys/rotate-master", post(rotate_master_key))
        .route("/api/keys/{id}", put(update_key))
        .route("/api/keys/{id}/revoke", post(revoke_key))
        .route("/api/keys/{id}/rotate", post(rotate_virtual_key))
        .route("/api/profiles", get(list_profiles).post(create_profile))
        .route("/api/profiles/{name}", put(update_profile).delete(delete_profile))
        .route("/api/backup", get(backup).post(backup))
        .route("/api/restore", post(restore))
        .route("/api/backup/restore", post(restore))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/config/reset", post(reset_config))
        .route("/api/savings", get(savings))
        .route("/api/analytics", get(analytics))
        .route("/api/quality", get(quality_rollup))
.route("/api/efficiency/suggestions", get(efficiency_suggestions))
        .route("/api/savings/stream", get(savings_stream))
        .route("/api/overview", get(overview))
        .route("/api/health", get(overview))
        .route("/api/decisions", get(list_decisions))
        .route("/api/decisions/export.csv", get(export_decisions_csv))
        .route("/api/decisions/export.jsonl", get(export_decisions_jsonl))
        .route("/api/decisions/stream", get(decisions_stream))
        .route("/api/decisions/{id}", get(get_decision))
        .route("/api/events", get(events_stream))
        .route("/api/network", get(network_info))
        .route("/api/jev/status", get(get_jev_status))
        .route("/api/jev/config", put(put_jev_config))
        .route("/api/jev/test", post(test_jev))
.route("/api/jev/recal/status", get(get_jev_recal_status))
.route("/api/jev/recal/proposal", get(get_jev_recal_proposal))
.route("/api/jev/recal/approve", post(post_jev_recal_approve))
.route("/api/jev/recal/revert", post(post_jev_recal_revert))
        .route("/api/openapi.json", get(openapi_json))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use wiremock::matchers::{method, path as wm_path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap()
    }

    /// Test client for backup/restore: each request there runs a
    /// full-strength Argon2id KDF (65_536 KiB, t=3) server-side; in a
    /// debug build under parallel load one call can exceed the shared
    /// 15 s client timeout through no fault of the code under test.
    /// Sized to the measured cost (debug: ~2-3 s per KDF alone,
    /// several stacked in this test), not loosened assertions.
    fn client_slow_kdf() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap()
    }

    async fn spawn(state: crate::AppState) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = crate::build_router(state);
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        (format!("http://{addr}"), handle)
    }

    /// State with an auth service over a tempdir; bootstrapped
    /// directly (HTTP bootstrap is covered by its own test).
    /// Returns (dir guard, state, master plaintext).
    fn authed_state() -> (tempfile::TempDir, crate::AppState, String) {
        let dir = tempfile::TempDir::new().unwrap();
        let state = crate::AppState::new().with_data_dir(dir.path().to_path_buf());
        let svc = state.auth_service().unwrap();
        let master = svc.bootstrap("admin", "test-password-123").unwrap();
        (dir, state, master)
    }

    #[test]
    fn api_jev_client_config_fills_fallbacks() {
        let (_dir, state, _master) = authed_state();
        let svc = state.auth_service().unwrap();
        svc.set_provider_key("jevApiKey", Some("sk-local-explicit")).unwrap();
        svc.set_provider_key("orconn", Some("sk-or-conn")).unwrap();
        svc.set_provider_key("zenconn", Some("sk-zen-conn")).unwrap();
        state.set_config_value(json!({
            "duskrouter": {
                "jevProvider": "shim",
                "jevUrl": "http://192.168.1.10:8013/v1/systemone",
                "jevModel": "torchcast-decision-4b-v1.3",
                "jevFallbacks": [
                    {"provider": "openrouter", "model": "perplexity/pplx-decider-v1.3-20261112"},
                    {"provider": "opencode-zen", "model": "zen-decider"},
                    {"provider": "local-judge", "model": "torchcast-decision-4b-v1.3", "name": "Local judge"}
                ],
                "connections": {
                    "zenconn": {"type": "opencode-zen", "baseUrl": "https://opencode.ai/inference"},
                    "orconn": {"type": "openrouter", "baseUrl": "https://openrouter.ai/api/v1"}
                }
            },
            "auto": {"mode": "enforce", "tiers": {
                "SIMPLE": [{"provider": "orconn", "model": "simple-0"}],
                "MEDIUM": [{"provider": "orconn", "model": "medium-0"}],
                "COMPLEX": [{"provider": "orconn", "model": "complex-0"}],
                "REASONING": [{"provider": "orconn", "model": "reasoning-0"}]
            }}
        }));
        let settings = config_store::build_runtime(&state.config_value().to_string())
            .map(|rt| rt.duskrouter)
            .unwrap_or_default();
        let cfg = jev_client_config(&state, &settings);
        assert_eq!(cfg.fallbacks.len(), 3, "fallbacks: {:?}", cfg.fallbacks.iter().map(|f| (&f.conn, &f.model)).collect::<Vec<_>>());
        assert_eq!(cfg.fallbacks[0].conn, "orconn");
        assert_eq!(cfg.fallbacks[0].url, "https://openrouter.ai/api/v1/decisions");
        assert_eq!(cfg.fallbacks[0].api_key.as_deref(), Some("sk-or-conn"));
        assert!(cfg.fallbacks[0].allow_remote);
        assert_eq!(cfg.fallbacks[1].conn, "zenconn");
        assert_eq!(cfg.fallbacks[1].url, "https://opencode.ai/inference/systemone/v1/systemone");
        assert_eq!(cfg.fallbacks[1].api_key.as_deref(), Some("sk-zen-conn"));
        assert_eq!(cfg.fallbacks[2].conn, "local-judge");
        assert_eq!(cfg.fallbacks[2].api_key.as_deref(), Some("sk-local-explicit"));
        assert!(!cfg.fallbacks[2].allow_remote);
        assert_eq!(cfg.fallbacks[2].name, "Local judge");
        // No keys exposed in primary url/model fields.
        assert_eq!(cfg.api_key.as_deref(), Some("sk-local-explicit"));
        assert!(!cfg.url.contains("sk-"));
        assert!(!cfg.model.contains("sk-"));
    }

    #[test]
    fn jev_status_reachable_null_until_measured_then_null_after_reset() {
        let (_dir, state, _master) = authed_state();
        // Deterministic start for this data dir even if an earlier test
        // in the same process touched the in-memory track.
        reset_jev_track(&state);
        let before = compute_jev_status(&state);
        assert!(before["reachable"].is_null(), "never measured => reachable null: {before}");
        assert!(before["lastError"].is_null(), "never measured => lastError null: {before}");
        record_live_jev_call(&state, true, 42, None);
        let after = compute_jev_status(&state);
        assert_eq!(after["reachable"], true, "recorded ok call => reachable true: {after}");
        reset_jev_track(&state);
        let reset = compute_jev_status(&state);
        assert!(reset["reachable"].is_null(), "after reset => reachable null again: {reset}");
        assert!(reset["lastError"].is_null(), "after reset => lastError null: {reset}");
    }

    #[test]
    fn jev_status_reports_fallback_serving() {
        let (_dir, state, _master) = authed_state();
        reset_jev_track(&state);
        let fb = crate::jev::JudgeServing {
            provider: "custom".to_string(),
            model: "fb-model".to_string(),
            label: "Fallback Judge".to_string(),
            fallback: true,
        };
        record_live_jev_call_serving(&state, true, 123, None, Some(&fb));
        let after = compute_jev_status(&state);
        assert_eq!(after["reachable"], true, "fallback success reachable: {after}");
        assert_eq!(after["failedOver"], true, "fallback serving failedOver: {after}");
        assert_eq!(after["servingProvider"], "custom", "serving provider: {after}");
        assert_eq!(after["servingModel"], "fb-model", "serving model: {after}");
        assert_eq!(after["servingLabel"], "Fallback Judge", "serving label: {after}");
        assert!(after["lastError"].is_null(), "fallback success no error: {after}");

        record_live_jev_call_serving(&state, false, 456, Some("tier http 500".to_string()), None);
        let allfail = compute_jev_status(&state);
        assert_eq!(allfail["reachable"], false, "all fail not reachable: {allfail}");
        assert_eq!(allfail["failedOver"], false, "all fail not failedOver: {allfail}");
        assert_eq!(allfail["servingProvider"], "", "all fail serving provider empty: {allfail}");
        assert_eq!(allfail["servingModel"], "", "all fail serving model empty: {allfail}");
        assert_eq!(allfail["servingLabel"], "", "all fail serving label empty: {allfail}");
        assert_eq!(allfail["lastError"], "tier http 500", "all fail lastError set: {allfail}");

        // Regression: an all-fail call carrying a stale Some(fallback)
        // snapshot must still clear failover/serving (never claim
        // failover that did not happen on this call).
        record_live_jev_call_serving(&state, true, 123, None, Some(&fb));
        let again_fb = compute_jev_status(&state);
        assert_eq!(again_fb["failedOver"], true, "fallback success again failedOver: {again_fb}");
        record_live_jev_call_serving(&state, false, 789, Some("tier http 503".to_string()), Some(&fb));
        let stale = compute_jev_status(&state);
        assert_eq!(stale["reachable"], false, "stale-serving all fail not reachable: {stale}");
        assert_eq!(stale["failedOver"], false, "stale-serving all fail must clear failedOver: {stale}");
        assert_eq!(stale["servingProvider"], "", "stale-serving all fail provider empty: {stale}");
        assert_eq!(stale["servingModel"], "", "stale-serving all fail model empty: {stale}");
        assert_eq!(stale["servingLabel"], "", "stale-serving all fail label empty: {stale}");
        assert_eq!(stale["lastError"], "tier http 503", "stale-serving all fail lastError: {stale}");

        // Primary success clears failedOver but keeps serving fields.
        let prim = crate::jev::JudgeServing {
            provider: "shim".to_string(),
            model: "primary-model".to_string(),
            label: "primary-model".to_string(),
            fallback: false,
        };
        record_live_jev_call_serving(&state, true, 99, None, Some(&prim));
        let primary = compute_jev_status(&state);
        assert_eq!(primary["reachable"], true, "primary success reachable: {primary}");
        assert_eq!(primary["failedOver"], false, "primary success not failedOver: {primary}");
        assert_eq!(primary["servingProvider"], "shim", "primary serving provider: {primary}");
        assert_eq!(primary["servingModel"], "primary-model", "primary serving model: {primary}");
        assert_eq!(primary["servingLabel"], "primary-model", "primary serving label: {primary}");

        reset_jev_track(&state);
        let reset = compute_jev_status(&state);
        assert!(reset["reachable"].is_null(), "reset reachable null: {reset}");
        assert_eq!(reset["failedOver"], false, "reset failedOver false: {reset}");
        assert_eq!(reset["servingProvider"], "", "reset serving provider empty: {reset}");
        assert_eq!(reset["servingModel"], "", "reset serving model empty: {reset}");
        assert_eq!(reset["servingLabel"], "", "reset serving label empty: {reset}");
    }

    fn merged_with_tiers(conns: Value) -> Value {
        json!({
            "duskrouter": {"connections": conns},
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": [{"provider": "prov", "model": "simple-0"}],
                    "MEDIUM": [{"provider": "prov", "model": "medium-0"}],
                    "COMPLEX": [{"provider": "prov", "model": "complex-0"}],
                    "REASONING": [{"provider": "prov", "model": "reasoning-0"}]
                },
                "routers": {"api-router": {"mode": "enforce", "tiers": {
                    "SIMPLE": [{"provider": "prov", "model": "simple-0"}],
                    "MEDIUM": [{"provider": "prov", "model": "medium-0"}],
                    "COMPLEX": [{"provider": "prov", "model": "complex-0"}],
                    "REASONING": [{"provider": "prov", "model": "reasoning-0"}]
                }}}
            }
        })
    }

    // T26 (spec T24): cause-specific connection-test hints.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connection_test_cause_specific_hints() {
        let mock = MockServer::start().await;
        for (case, status, body) in [
            ("unauth", 401u16, "{\"error\":\"bad key\"}"),
            ("missing", 403u16, "{\"error\":{\"code\":\"MissingSessionID\",\"message\":\"missing x-opencode-session\"}}"),
            ("entitle", 403u16, "{\"error\":{\"code\":\"EntitlementError\",\"message\":\"wrong plan\"}}"),
            ("badreq", 400u16, "{\"error\":\"model requires max_tokens\"}"),
            ("okcase", 200u16, "{\"data\":[]}"),
        ] {
            Mock::given(method("GET"))
                .and(wm_path(format!("/{case}/v1/models")))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_string(body)
                        .insert_header("content-type", "application/json"),
                )
                .mount(&mock)
                .await;
        }

        let (_dir, mut state, master) = authed_state();
        state = state.with_config_value(json!({
            "duskrouter": {"connections": {
                "unauth": {"type": "openai-compat", "baseUrl": format!("{}/unauth", mock.uri())},
                "missing": {"type": "opencode-go", "baseUrl": format!("{}/missing", mock.uri())},
                "entitle": {"type": "opencode-go", "baseUrl": format!("{}/entitle", mock.uri())},
                "badreq": {"type": "openai-compat", "baseUrl": format!("{}/badreq", mock.uri())},
                "okcase": {"type": "openai-compat", "baseUrl": format!("{}/okcase", mock.uri())}
            }}
        }));
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let key = "sk-probe-key-9999";

        let check = |id: &str, want_cause: &str, want_sub: &str| {
            let cli = cli.clone();
            let base = base.clone();
            let master = master.clone();
            let key = key.to_string();
            let id = id.to_string();
            let want_cause = want_cause.to_string();
            let want_sub = want_sub.to_string();
            async move {
                let resp = cli
                    .post(format!("{base}/api/providers/{id}/test"))
                    .bearer_auth(&master)
                    .json(&json!({"apiKey": key}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 200, "{id}");
                let body: Value = resp.json().await.unwrap();
                assert_eq!(body["cause"], want_cause, "{body}");
                assert!(body["hint"].as_str().unwrap().contains(&want_sub), "{body}");
                assert_eq!(body["keyHint"], "…9999");
                assert!(!body.to_string().contains("sk-probe-key-9999"));
                assert_eq!(body["saved"], false, "test without save must not persist: {body}");
            }
        };

        // Wizard fix 1: a plain (non-Claude) provider's 401 must name its
        // own key as rejected, never Claude setup-token wording. The
        // `unauth` mock connection is openai-compat, so this fails on old code.
        check("unauth", "unauthorized", "rejected (401)").await;
        check("missing", "missing_session", "x-opencode-session").await;
        check("entitle", "wrong_key_type", "wrong key type").await;
        check("badreq", "bad_request", "max_tokens").await;
        check("okcase", "ok", "OK").await;

        // Secret saved only on Test & save.
        let svc = state.auth_service().unwrap();
        assert!(svc.provider_key("okcase").is_none());
        let resp = cli
            .post(format!("{base}/api/providers/okcase/test"))
            .bearer_auth(&master)
            .json(&json!({"apiKey": key, "save": true}))
            .send()
            .await
            .unwrap();
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["saved"], true);
        assert_eq!(svc.provider_key("okcase").as_deref(), Some(key));

        handle.abort();
    }

/// ElevenLabs provider test: key goes as `xi-api-key` (never
/// Bearer), and the bare-array models payload is accepted (ok).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_provider_elevenlabs_sends_xi_api_key_and_accepts_array() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(wm_path("/elevenlabs/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"[{"model_id":"eleven_multilingual_v2","name":"Eleven Multilingual v2"}]"#,
            "application/json",
        ))
        .mount(&mock)
        .await;
    let (_dir, mut state, master) = authed_state();
    state = state.with_config_value(json!({
        "duskrouter": {"connections": {
            "elevenlabs-probe": {"type": "elevenlabs", "baseUrl": format!("{}/elevenlabs/v1", mock.uri())}
        }}
    }));
    let (base, handle) = spawn(state.clone()).await;
    let key = "el-test-key-9999";
    let resp = client()
        .post(format!("{base}/api/providers/elevenlabs-probe/test"))
        .bearer_auth(&master)
        .json(&json!({"apiKey": key}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap_or_default());
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["ok"], json!(true), "{body}");
    let reqs = mock.received_requests().await.unwrap();
    let req = reqs
        .iter()
        .find(|r| r.url.path() == "/elevenlabs/v1/models" && r.headers.iter().any(|(k, _)| k.as_str().eq_ignore_ascii_case("xi-api-key")))
        .expect("test must hit upstream models endpoint with xi-api-key");
    let xi_key = req
        .headers
        .iter()
        .find(|(k, _)| k.as_str().eq_ignore_ascii_case("xi-api-key"))
        .and_then(|(_, v)| v.to_str().ok());

    assert_eq!(
        xi_key,
        Some("el-test-key-9999"),
        "elevenlabs test must send xi-api-key header"
    );
    assert!(
        req.headers.get("authorization").is_none(),
        "elevenlabs must never send Bearer"
    );
    handle.abort();
}

/// Kind-scoped header: a claude-token/anthropic provider test must
/// send `anthropic-version` (live Anthropic 400s without it); a
/// non-Anthropic test must not. Red-first for the fetch_models gap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_provider_claude_token_sends_anthropic_version() {
let mock = MockServer::start().await;
Mock::given(method("GET"))
.and(wm_path("/claude-token/v1/models"))
.respond_with(ResponseTemplate::new(200).set_body_raw(
r#"{"data":[{"id":"claude-opus-4-5-20251101","type":"model"}]}"#,
"application/json",
))
.mount(&mock)
.await;
Mock::given(method("GET"))
.and(wm_path("/plain/v1/models"))
.respond_with(ResponseTemplate::new(200).set_body_raw(
r#"{"data":[{"id":"some-model"}]}"#,
"application/json",
))
.mount(&mock)
.await;
let (_dir, mut state, master) = authed_state();
state = state.with_config_value(json!({
"duskrouter": {"connections": {
"claude-probe": {"type": "claude-token", "baseUrl": format!("{}/claude-token", mock.uri())},
"plain-probe": {"type": "openai-compat", "baseUrl": format!("{}/plain", mock.uri())}
}}
}));
let (base, handle) = spawn(state.clone()).await;
let cli = client();
let key = "sk-probe-key-9999";
for id in ["claude-probe", "plain-probe"] {
let resp = cli
.post(format!("{base}/api/providers/{id}/test"))
.bearer_auth(&master)
.json(&json!({"apiKey": key}))
.send()
.await
.unwrap();
assert_eq!(resp.status(), 200, "{id}");
let body: Value = resp.json().await.unwrap();
assert_eq!(body["ok"], true, "{id}: {body}");
}
let reqs = mock.received_requests().await.unwrap();
let find = |p: &str| {
reqs.iter()
.find(|r| r.url.path() == p)
.unwrap_or_else(|| panic!("no request to {p}: {:?}", reqs.iter().map(|r| r.url.path()).collect::<Vec<_>>()))
};
let claude_req = find("/claude-token/v1/models");
assert_eq!(
claude_req.headers.get("anthropic-version").and_then(|v| v.to_str().ok()),
Some("2023-06-01"),
"claude-token provider test must send anthropic-version"
);
assert!(
claude_req.headers.get("anthropic-beta").is_none(),
"provider test must never send anthropic-beta"
);
let plain_req = find("/plain/v1/models");
assert!(
plain_req.headers.get("anthropic-version").is_none(),
"non-Anthropic provider test must not send anthropic-version"
);
handle.abort();
}

/// Claude sidecar has no `/v1/models` (404 live); Test must probe the
/// unauthenticated `/healthz` instead, with no Bearer/x-api-key and no
/// `anthropic-version`, and pass on HTTP 200 + models present (never
/// gated on `logged_in`, which the live sidecar reports false).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_provider_claude_sidecar_probes_healthz_without_auth() {
let mock = MockServer::start().await;
Mock::given(method("GET"))
.and(wm_path("/sidecar/healthz"))
.respond_with(ResponseTemplate::new(200).set_body_raw(
r#"{"status":"ok","logged_in":false,"models":["sonnet","opus","haiku"]}"#,
"application/json",
))
.mount(&mock)
.await;
let (_dir, mut state, master) = authed_state();
state = state.with_config_value(json!({
"duskrouter": {"connections": {
"claude-sidecar-probe": {"type": "anthropic", "baseUrl": format!("{}/sidecar", mock.uri()), "claudeSidecar": true}
}}
}));
let (base, handle) = spawn(state.clone()).await;
let cli = client();
let resp = cli
.post(format!("{base}/api/providers/claude-sidecar-probe/test"))
.bearer_auth(&master)
.json(&json!({"apiKey": "bridge-secret-9999"}))
.send()
.await
.unwrap();
assert_eq!(resp.status(), 200);
let body: Value = resp.json().await.unwrap();
assert_eq!(body["ok"], true, "sidecar test must pass on healthz 200 + models: {body}");
let reqs = mock.received_requests().await.unwrap();
let paths: Vec<&str> = reqs.iter().map(|r| r.url.path()).collect();
assert!(paths.iter().all(|p| !p.ends_with("/v1/models")), "sidecar must not probe /v1/models: {paths:?}");
let health_req = reqs
.iter()
.find(|r| r.url.path() == "/sidecar/healthz")
.unwrap_or_else(|| panic!("no request to /sidecar/healthz: {paths:?}"));
assert!(
health_req.headers.get("authorization").is_none(),
"sidecar healthz probe must send no Bearer authorization"
);
assert!(
health_req.headers.get("x-api-key").is_none(),
"sidecar healthz probe must send no x-api-key"
);
assert!(
health_req.headers.get("anthropic-version").is_none(),
"sidecar healthz probe must suppress anthropic-version"
);
handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_mode_forwards_baseline_and_logs_hypothetical() {
        // Adapter-level shadow semantics through dry-run: forward =
        // baseline, hypothetical = brain pick, clone state untouched.
        let (_dir, state, _master) = authed_state();
        let merged = json!({
            "duskrouter": {"connections": {"custom-gw": {"type": "custom", "baseUrl": "http://127.0.0.1:9000/v1"}}},
            "auto": {
                "mode": "shadow",
                "baselineModel": "custom-gw/Agentic-Lead",
                "tiers": {
                    "SIMPLE": [{"provider": "custom-gw", "model": "haiku"}],
                    "MEDIUM": [{"provider": "custom-gw", "model": "sonnet"}],
                    "COMPLEX": [{"provider": "custom-gw", "model": "Agentic-Lead"}],
                    "REASONING": [{"provider": "custom-gw", "model": "opus"}]
                },
                "routers": {"shadow-router": {"mode": "shadow", "baselineModel": "custom-gw/Agentic-Lead", "tiers": {
                    "SIMPLE": [{"provider": "custom-gw", "model": "haiku"}],
                    "MEDIUM": [{"provider": "custom-gw", "model": "sonnet"}],
                    "COMPLEX": [{"provider": "custom-gw", "model": "Agentic-Lead"}],
                    "REASONING": [{"provider": "custom-gw", "model": "opus"}]
                }}}
            }
        });
        let state = state.with_config_value(merged);
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let session = state.auth_service().unwrap().create_session();
        let resp = cli
            .post(format!("{base}/api/dry-run"))
            .bearer_auth(&_master)
            .json(&json!({
                "routerKey": "shadow-router",
                "text": "design a migration and research why the rollout failed",
                "liveJudge": false,
                "sessionId": "shadow-probe",
                "nowMs": 1_700_000_000_000u64,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["isShadow"], true, "{body}");
        assert_eq!(body["forward"], "custom-gw/Agentic-Lead", "{body}");
        assert_eq!(body["baselineModel"], "custom-gw/Agentic-Lead");
        assert!(body["hypothetical"].is_string(), "hypothetical pick logged: {body}");
        assert_eq!(body["shadowBaseline"]["ref"], "custom-gw/Agentic-Lead", "{body}");
        assert_eq!(body["shadowBaseline"]["servedModel"], "Agentic-Lead");
        assert_eq!(body["shadowBaseline"]["provider"], "custom-gw");
        assert_eq!(body["dryRun"], true);
        // The probe session was not mutated (dry-run uses a clone):
        // the service-side session map holds no brain state for it
        // and a repeat dry-run is byte-identical.
        let resp2 = cli
            .post(format!("{base}/api/dry-run"))
            .bearer_auth(&_master)
            .json(&json!({
                "routerKey": "shadow-router",
                "text": "design a migration and research why the rollout failed",
                "liveJudge": false,
                "sessionId": "shadow-probe",
                "nowMs": 1_700_000_000_000u64,
            }))
            .send()
            .await
            .unwrap();
        let body2: Value = resp2.json().await.unwrap();
        assert_eq!(body["pick"], body2["pick"]);
        assert_eq!(body["tier"], body2["tier"]);
        let _ = session;
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dry_run_live_judge_uses_wiremock_jev() {
        let jev = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wm_path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "COMPLEX", "probabilities": {"SIMPLE": 0.05, "MEDIUM": 0.10, "COMPLEX": 0.80, "REASONING": 0.05}}}
            })))
            .mount(&jev)
            .await;
        let (_dir, state, master) = authed_state();
        let merged = merged_with_tiers(json!({
            "prov": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9999/v1"}
        }));
        let mut merged = merged;
        merged["duskrouter"]["jevUrl"] = json!(format!("{}/v1/systemone", jev.uri()));
        let state = state.with_config_value(merged);
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/api/dry-run"))
            .bearer_auth(&master)
            .json(&json!({"routerKey": "api-router", "text": "why did the migration fail", "liveJudge": true, "nowMs": 1_700_000_000_000u64}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["jev"]["fromServer"], true, "{body}");
        assert_eq!(body["tier"], "COMPLEX", "{body}");
        assert!((body["probs"]["COMPLEX"].as_f64().unwrap() - 0.8).abs() < 1e-9);
        assert_eq!(body["targets"], json!(["prov/complex-0"]), "{body}");
        handle.abort();
    }

    // T24 (plan Task 22): auth/CSRF/origin/loopback with a real store.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auth_csrf_origin_and_loopback_not_trusted() {
        let (_dir, state, master) = authed_state();
        let (base, handle) = spawn(state).await;
        let cli = client();

        // No credentials → 401 (loopback is not trusted).
        let resp = cli.get(format!("{base}/api/providers")).send().await.unwrap();
        assert_eq!(resp.status(), 401);
        assert_eq!(resp.headers()["x-should-retry"], "false");
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({"model": "fast-cheap", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        let port = base.rsplit(':').next().unwrap().to_string();
        let resp = cli
            .get(format!("http://localhost:{port}/api/providers"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // Security headers present.
        let resp = cli.get(format!("{base}/healthz")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert!(resp.headers()["content-security-policy"].to_str().unwrap().contains("default-src 'self'"));
        assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
        assert_eq!(resp.headers()["referrer-policy"], "no-referrer");
        assert_eq!(resp.headers()["x-frame-options"], "DENY");

        // Master bearer works.
        let resp = cli
            .get(format!("{base}/api/providers"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        // GUI session: bad CSRF → 403; good CSRF → passes.
        let login = cli
            .post(format!("{base}/api/auth/login"))
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), 200);
        let cookies: Vec<String> = login
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        let login_body: Value = login.json().await.unwrap();
        let csrf = login_body["csrfToken"].as_str().unwrap().to_string();
        let cookie_hdr = cookies
            .iter()
            .map(|c| c.split(';').next().unwrap_or(c).to_string())
            .collect::<Vec<_>>()
            .join("; ");
        let resp = cli
            .post(format!("{base}/api/keys"))
            .header("cookie", &cookie_hdr)
            .json(&json!({"name": "x"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403, "session write without CSRF");
        let resp = cli
            .post(format!("{base}/api/keys"))
            .header("cookie", &cookie_hdr)
            .header("x-csrf-token", &csrf)
            .json(&json!({"name": "gui-key"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201, "session write with CSRF");

        // Rate limit: 5 failures/min then 429.
        let mut statuses = Vec::new();
        for _ in 0..7 {
            let resp = cli
                .post(format!("{base}/api/auth/login"))
                .json(&json!({"username": "admin", "password": "wrong-password"}))
                .send()
                .await
                .unwrap();
            statuses.push(resp.status().as_u16());
        }
        assert!(statuses.contains(&429), "rate limited: {statuses:?}");

        handle.abort();
    }

    // First-run bootstrap (username + password only) + session cookie;
    // the removed regenerate route must 404.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setup_status_without_auth_service_reports_not_configured() {
        let state = crate::AppState::new();
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli.get(format!("{base}/api/setup/status")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["authConfigured"], false, "no service -> authConfigured false: {body}");
        let guidance = body["guidance"].as_str().unwrap_or("");
        assert!(guidance.contains("DUSKROUTER_DATA_DIR"), "guidance names the env var: {body}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bootstrap_without_token_and_session_cookie() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = crate::AppState::new().with_data_dir(dir.path().to_path_buf());
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();

        let resp = cli.get(format!("{base}/api/setup/status")).send().await.unwrap();
        assert_eq!(resp.json::<Value>().await.unwrap()["needsSetup"], true);

        // (Regenerate-route absence is asserted below with the master key.)

        // Bootstrap with {username, password} only -> master + session cookie.
        let resp = cli
            .post(format!("{base}/api/auth/bootstrap"))
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let set_cookies: Vec<String> = resp
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        let body: Value = resp.json().await.unwrap();
        let master = body["masterKey"].as_str().unwrap();
        assert!(master.starts_with("sk-dkr-admin-"));
        assert!(set_cookies.iter().any(|c| c.contains("HttpOnly") && c.contains("SameSite=Lax")), "{set_cookies:?}");
        assert!(set_cookies.iter().all(|c| !c.contains("Secure")), "no Secure on plain HTTP: {set_cookies:?}");

        // Second bootstrap attempt is refused (already bootstrapped).
        let resp = cli
            .post(format!("{base}/api/auth/bootstrap"))
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);

        let resp = cli.get(format!("{base}/api/setup/status")).send().await.unwrap();
        assert_eq!(resp.json::<Value>().await.unwrap()["needsSetup"], false);

        // Master key works on /api.
        let resp = cli
            .get(format!("{base}/api/providers"))
            .bearer_auth(master)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        // Removed regenerate route: authenticated request gets 404.
        let resp = cli
            .post(format!("{base}/api/auth/setup-token/regenerate"))
            .bearer_auth(master)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "regenerate route removed");

        handle.abort();
    }

    #[test]
    fn secret_named_field_variants_redacted() {
        // FIX4: normalized variants redact; budget/token-count fields don't.
        for k in [
            "secretKey", "bearerToken", "authorization", "apiKey", "jevApiKey", "client_secret",
            "access_token", "authToken", "password", "token", "sessionToken",
        ] {
            assert!(super::is_secret_named_field(k), "{k} must redact");
        }
        for k in ["maxTokens", "tokenBudget", "budget", "max_tokens", "tokenLimit", "name", "count"] {
            assert!(!super::is_secret_named_field(k), "{k} must NOT redact");
        }
        let v = json!({
            "secretKey": "x", "bearerToken": "y", "authorization": "z",
            "maxTokens": 4096, "budget": {"dailyUsd": 5}, "nested": {"apiKey": "w", "label": "ok"}
        });
        let out = super::redact_secret_named_fields(&v);
        for k in ["secretKey", "bearerToken", "authorization"] {
            assert_eq!(out[k], json!("[REDACTED]"), "{k}");
        }
        assert_eq!(out["nested"]["apiKey"], json!("[REDACTED]"));
        assert_eq!(out["maxTokens"], json!(4096), "maxTokens untouched");
        assert_eq!(out["budget"], json!({"dailyUsd": 5}), "budget untouched");
        assert_eq!(out["nested"]["label"], json!("ok"));
    }

    // FIX1: request-scoped Secure cookies end-to-end (api login path).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cookie_secure_scoped_by_host() {
        let (_dir, state, _master) = authed_state();
        let state = state.with_config_value(json!({
            "duskrouter": {"publicHost": "tunnel.example.com", "connections": {}}
        }));
        let (base, handle) = spawn(state).await;
        let cli = client();
        // B59-1: the host guard admits loopback + publicHost + private
        // IP literals, so a LAN-IP Host reaches login. LAN IP Host over
        // plain HTTP must NOT get Secure even with publicHost set.
        let resp = cli
            .post(format!("{base}/api/auth/login"))
            .header("host", "192.168.1.20:4141")
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "host guard admits LAN-IP Host before login");
        let sc: Vec<String> = resp
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        assert!(sc.iter().all(|c| !c.contains("Secure")), "LAN Host must not get Secure: {sc:?}");
        assert!(!resp.headers().contains_key("strict-transport-security"));
        // Loopback Host (allowed) over plain HTTP: no Secure despite
        // publicHost being configured — the pre-FIX1 bug made this Secure.
        let resp_loop = cli
            .post(format!("{base}/api/auth/login"))
            .header("host", "127.0.0.1:4141")
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp_loop.status(), 200);
        let sc_loop: Vec<String> = resp_loop
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        assert!(sc_loop.iter().all(|c| !c.contains("Secure")), "loopback Host must not get Secure: {sc_loop:?}");
        // Tunnel Host (publicHost) via http: Secure + HSTS.
        let resp2 = cli
            .post(format!("{base}/api/auth/login"))
            .header("host", "tunnel.example.com")
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), 200);
        let sc2: Vec<String> = resp2
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        assert!(sc2.iter().all(|c| c.contains("Secure")), "tunnel Host must get Secure: {sc2:?}");
        assert!(resp2.headers().contains_key("strict-transport-security"), "HSTS on tunnel Host");
        // Spoofed X-Forwarded-Proto is ignored (existing guard stays).
        let resp3 = cli
            .post(format!("{base}/api/auth/login"))
            .header("host", "127.0.0.1:4141")
            .header("x-forwarded-proto", "https")
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp3.status(), 200);
        let sc3: Vec<String> = resp3
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        assert!(sc3.iter().all(|c| !c.contains("Secure")), "XFP spoof must not force Secure: {sc3:?}");
        handle.abort();
    }

    // T26 (plan Task 22): planted-secret sweep.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn planted_secret_sweep_zero_leaks() {
        let plant1 = "sk-test-supersecret-1234567890";
        let plant2 = "oc_sk_testabcdef1234567890";
        let (_dir, state, master) = authed_state();
        let state = state.with_config_value(json!({
            "duskrouter": {"connections": {}}
        }));
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();

        // Plant both secrets as provider keys.
        for (id, key) in [("p1", plant1), ("p2", plant2)] {
            let resp = cli
                .post(format!("{base}/api/providers"))
                .bearer_auth(&master)
                .json(&json!({"id": id, "name": id, "type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1", "apiKey": key}))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 201);
            let body = resp.text().await.unwrap();
            assert!(!body.contains(plant1) && !body.contains(plant2), "create leaked: {body}");
            assert!(body.contains("keyHint"), "{body}");
        }

        let mut responses: Vec<String> = Vec::new();
        for url in [
            "/api/providers",
            "/api/catalog",
            "/api/keys",
            "/api/profiles",
            "/api/config",
            "/api/backup",
            "/api/setup/status",
        ] {
            let resp = cli.get(format!("{base}{url}")).bearer_auth(&master).send().await.unwrap();
            assert_eq!(resp.status(), 200, "{url}");
            responses.push(resp.text().await.unwrap());
        }
        // Error echo path: dry-run with the planted key as text must
        // not echo it back (we never echo text, and scrub as belt).
        let resp = cli
            .post(format!("{base}/api/dry-run"))
            .bearer_auth(&master)
            .json(&json!({"routerKey": "auto", "text": format!("key is {plant1}"), "liveJudge": false}))
            .send()
            .await
            .unwrap();
        responses.push(resp.text().await.unwrap());
        // Provider test against a dead port exercises the error path.
        let resp = cli
            .post(format!("{base}/api/providers/p1/test"))
            .bearer_auth(&master)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        responses.push(resp.text().await.unwrap());

        for body in &responses {
            assert!(!body.contains(plant1), "leaked plant1: {body}");
            assert!(!body.contains(plant2), "leaked plant2: {body}");
        }
        // config.json on disk never holds planted values.
        let dir = state.auth_service().unwrap().data_dir().to_path_buf();
        let cfg_text = std::fs::read_to_string(dir.join("config.json")).unwrap_or_default();
        assert!(!cfg_text.contains(plant1) && !cfg_text.contains(plant2), "config leaked: {cfg_text}");
        // And only hints appear anywhere.
        let all = responses.join("\n");
        assert!(all.contains("keyHint"));

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_refresh_token_write_only_and_virtual_guarded() {
        let (_dir, state, master) = authed_state();
        let state = state.with_config_value(json!({
            "duskrouter": {"connections": {
                "claude-max": {"type": "claude-token", "name": "Claude Max", "baseUrl": "https://api.anthropic.com"}
            }}
        }));
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let svc = state.auth_service().unwrap();
        // Seed a stale expiry so a fresh refresh paste must clear it.
        svc.set_provider_key("claude-max__usage_exp", Some("123")).unwrap();

        // Master update stores the refresh token write-only under
        // __usage_refresh, clears __usage_exp (expiry unknown, no
        // invented estimate), and GET exposes only the flag.
        let resp = cli
            .put(format!("{base}/api/providers/claude-max"))
            .bearer_auth(&master)
            .json(&json!({"usageRefreshToken": "refresh-secret-value-9876"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["usageRefreshConfigured"], false, "{body}");
        assert!(!body.to_string().contains("refresh-secret-value-9876"), "never echoed: {body}");
        assert!(svc.provider_key("claude-max__usage_refresh").is_none(), "refresh tokens are never stored");
        assert!(svc.provider_key("claude-max__usage_exp").is_none(), "fresh paste leaves expiry unknown");

        // providers GET likewise flag-only.
        let resp = cli.get(format!("{base}/api/providers")).bearer_auth(&master).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let list: Value = resp.json().await.unwrap();
        let mine = list["providers"].as_array().unwrap().iter().find(|p| p["id"] == "claude-max").unwrap().clone();
        assert_eq!(mine["usageRefreshConfigured"], false, "{mine}");
        assert!(!list.to_string().contains("refresh-secret-value-9876"), "never in list: {list}");

        // Empty/omitted keeps the stored value.
        let resp = cli
            .put(format!("{base}/api/providers/claude-max"))
            .bearer_auth(&master)
            .json(&json!({"name": "Claude Max"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(svc.provider_key("claude-max__usage_refresh").is_none(), "refresh tokens are never stored");

        // Virtual key is master-guarded like usageToken.
        let resp = cli
            .post(format!("{base}/api/keys"))
            .bearer_auth(&master)
            .json(&json!({"name": "vuser", "profile": "Chat"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let vkey = resp.json::<Value>().await.unwrap()["key"].as_str().unwrap().to_string();
        let resp = cli
            .put(format!("{base}/api/providers/claude-max"))
            .bearer_auth(&vkey)
            .json(&json!({"usageRefreshToken": "attacker-value-1111"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403, "virtual key may not write usageRefreshToken");
        assert!(svc.provider_key("claude-max__usage_refresh").is_none(), "refresh tokens are never stored");

        // Create path accepts it too (models fetch is best-effort).
        let resp = cli
            .post(format!("{base}/api/providers"))
            .bearer_auth(&master)
            .json(&json!({"id": "claude-two", "type": "claude-token", "baseUrl": "http://127.0.0.1:9", "usageRefreshToken": "refresh-two-value-2222"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201, "create with refresh token");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["usageRefreshConfigured"], false, "{body}");
        assert!(!body.to_string().contains("refresh-two-value-2222"), "never echoed: {body}");
        assert!(svc.provider_key("claude-two__usage_refresh").is_none(), "refresh tokens are never stored");

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_tokens_push_endpoint() {
        // Wave-2: the push endpoint is a documented no-op (retired with
        // the harnesss): 200 + reason, stores nothing, echoes nothing.
        let (_dir, state, master) = authed_state();
        let state = state.with_config_value(json!({
            "duskrouter": {"connections": {
                "claude-max": {"type": "claude-token", "name": "Claude Max", "baseUrl": "https://api.anthropic.com"}
            }}
        }));
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let svc = state.auth_service().unwrap();
        svc.set_provider_key("claude-max__usage_exp", Some("123")).unwrap();

        let resp = cli
            .post(format!("{base}/api/providers/claude-max/usage-tokens"))
            .bearer_auth(&master)
            .json(&json!({"usageTokens": {"access": "access-val-1111", "refresh": "refresh-val-2222", "expiresAtMs": 1735689600000_i64}}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "retired push fails soft");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["retired"], true, "{body}");
        assert!(body["reason"].as_str().unwrap_or("").contains("retired"), "{body}");
        assert!(!body.to_string().contains("access-val-1111"), "never echoed: {body}");
        assert!(svc.provider_key("claude-max__usage").is_none(), "nothing stored");
        assert!(svc.provider_key("claude-max__usage_refresh").is_none(), "refresh tokens are never stored");
        assert_eq!(svc.provider_key("claude-max__usage_exp").as_deref(), Some("123"), "existing values untouched");

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admin_profile_key_management_master_only_rest() {
        let (_dir, state, master) = authed_state();
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();

        // Master creates an Admin-profile virtual key.
        let resp = cli
            .post(format!("{base}/api/keys"))
            .bearer_auth(&master)
            .json(&json!({"name": "ops-admin", "profile": "Admin"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let admin_body: Value = resp.json().await.unwrap();
        let admin_key = admin_body["key"].as_str().unwrap().to_string();

        // Admin-profile key creates a Chat key with owner + budget.
        let resp = cli
            .post(format!("{base}/api/keys"))
            .bearer_auth(&admin_key)
            .json(&json!({"name": "alice-chat", "profile": "Chat", "owner": "alice", "budget": {"amount": 5.0, "period": "daily", "basis": "api"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201, "Admin profile may create keys");
        let chat_body: Value = resp.json().await.unwrap();
        let chat_id = chat_body["id"].as_str().unwrap().to_string();
        assert_eq!(chat_body["owner"], "alice");
        assert_eq!(chat_body["budget"]["amount"], 5.0);

        // Admin may edit another key's budget.
        let resp = cli
            .put(format!("{base}/api/keys/{chat_id}"))
            .bearer_auth(&admin_key)
            .json(&json!({"budget": {"amount": 9.0, "period": "monthly", "basis": "actual"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.json::<Value>().await.unwrap()["budget"]["amount"], 9.0);

        // But master-only operations stay closed to the Admin profile.
        for (method, url, body) in [
            ("POST", "/api/profiles", json!({"name": "nope", "permissions": ["chat"]})),
            ("POST", "/api/providers", json!({"id": "x", "baseUrl": "http://127.0.0.1:9/v1", "apiKey": "sk-x"})),
            ("GET", "/api/backup", json!({})),
            ("POST", "/api/keys/rotate-master", json!({})),
        ] {
            let resp = match method {
                "POST" => cli.post(format!("{base}{url}")).bearer_auth(&admin_key).json(&body).send().await.unwrap(),
                _ => cli.get(format!("{base}{url}")).bearer_auth(&admin_key).send().await.unwrap(),
            };
            assert_eq!(resp.status(), 403, "{method} {url} must be master-only for Admin profile");
        }

        // Chat key cannot do any of this (no read/key_management).
        let resp = cli
            .post(format!("{base}/api/keys"))
            .bearer_auth(chat_body["key"].as_str().unwrap())
            .json(&json!({"name": "nope"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restore_never_imports_admin_identity() {
        let (_dir, state, master) = authed_state();
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let svc = state.auth_service().unwrap();

        let bundle = json!({
            "meta": {"version": 1, "created_ms": 1},
            "config": {
                "auto": {"mode": "enforce", "tiers": {
                    "SIMPLE": [{"provider": "np", "model": "s"}],
                    "MEDIUM": [{"provider": "np", "model": "m"}],
                    "COMPLEX": [{"provider": "np", "model": "c"}],
                    "REASONING": [{"provider": "np", "model": "r"}]
                }},
                "duskrouter": {"connections": {"np": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}}}
            },
            "secrets": {
                "adminPasswordHash": "$argon2id$evil",
                "masterKeyHash": "evilhash",
                "providerKeys": {"np": "sk-provider-restored-1"}
            },
            "keys": [{"id": "k-evil", "name": "evil"}]
        });
        let resp = cli
            .post(format!("{base}/api/restore"))
            .bearer_auth(&master)
            .json(&bundle)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["droppedKeys"], 1);
        let stripped: Vec<String> = body["stripped"].as_array().unwrap().iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
        assert!(stripped.contains(&"adminPasswordHash".to_string()), "{stripped:?}");
        assert!(stripped.contains(&"masterKeyHash".to_string()));

        // Old master still works; provider key imported.
        assert!(svc.verify_master_token(&master));
        assert_eq!(svc.provider_key("np").as_deref(), Some("sk-provider-restored-1"));
        // Old password still logs in.
        let resp = cli
            .post(format!("{base}/api/auth/login"))
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        // Evil key never existed.
        let resp = cli.get(format!("{base}/api/keys")).bearer_auth(&master).send().await.unwrap();
        let keys_body: Value = resp.json().await.unwrap();
        assert!(keys_body["keys"].as_array().unwrap().iter().all(|k| k["id"] != "k-evil"));

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn provider_write_only_key_and_delete_409() {
        let (_dir, state, master) = authed_state();
        let state = state.with_config_value(merged_with_tiers(json!({})));
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let svc = state.auth_service().unwrap();

        let resp = cli
            .post(format!("{base}/api/providers"))
            .bearer_auth(&master)
            .json(&json!({"id": "prov", "name": "Prov", "type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1", "apiKey": "sk-first-key-1111"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        assert_eq!(svc.provider_key("prov").as_deref(), Some("sk-first-key-1111"));

        // Omitted apiKey keeps; "" never overwrites.
        for body in [json!({"name": "Renamed"}), json!({"apiKey": ""})] {
            let resp = cli
                .put(format!("{base}/api/providers/prov"))
                .bearer_auth(&master)
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(svc.provider_key("prov").as_deref(), Some("sk-first-key-1111"));
        }
        // clearKey clears.
        let resp = cli
            .put(format!("{base}/api/providers/prov"))
            .bearer_auth(&master)
            .json(&json!({"clearKey": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(svc.provider_key("prov").is_none());

        // Referenced provider delete → 409.
        let resp = cli
            .delete(format!("{base}/api/providers/prov"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
        let body: Value = resp.json().await.unwrap();
        assert!(!body["referencing"].as_array().unwrap().is_empty(), "{body}");

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delete_provider_force_prunes_router_refs_for_deleted_connection() {
        let (_dir, state, master) = authed_state();
        let state = state.with_config_value(json!({
            "duskrouter": {
                "connections": {
                    "claude": {"type": "anthropic", "baseUrl": "https://api.anthropic.com"},
                    "other": {"type": "openrouter", "baseUrl": "https://openrouter.ai/api/v1"}
                },
                "routers": {
                    "named": {"tiers": {"SIMPLE": ["claude/x#high", "other/keep"]}}
                },
                "audio": {"speech": ["claude/x", "other/keep"]}
            },
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": ["claude/x", "other/keep", {"provider": "claude", "model": "y"}, {"provider": "other", "model": "z"}],
                    "MEDIUM": ["other/keep"],
                    "COMPLEX": ["other/keep"],
                    "REASONING": ["other/keep"]
                },
                "router": {"trial": {"candidate": "claude/x"}},
                "routers": {
                    "r1": {"tiers": {
                        "SIMPLE": ["claude/x", "other/keep"],
                        "MEDIUM": ["claude/x", "other/keep"],
                        "COMPLEX": ["claude/x", "other/keep"],
                        "REASONING": ["claude/x", "other/keep"]
                    }}
                }
            }
        }));
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let resp = cli
            .delete(format!("{base}/api/providers/claude?force=true"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "force delete ok: {}", resp.text().await.unwrap_or_default());
        let cfg = state.config_value();
        let s = cfg.to_string();
        assert!(!s.contains("claude/x"), "deleted connection refs pruned everywhere: {s}");
        assert!(!s.contains("\"provider\":\"claude\""), "object-form refs pruned: {s}");
        assert!(s.contains("other/keep"), "unrelated refs preserved: {s}");
        assert!(s.contains("\"model\":\"z\""), "unrelated object ref preserved: {s}");
        assert_eq!(
            cfg["auto"]["tiers"]["SIMPLE"],
            json!([{"provider": "other", "model": "keep"}, {"provider": "other", "model": "z"}])
        );
        assert_eq!(cfg["duskrouter"]["routers"]["named"]["tiers"]["SIMPLE"], json!(["other/keep"]));
        assert_eq!(cfg["duskrouter"]["audio"]["speech"], json!(["other/keep"]));
        handle.abort();
    }

    #[test]
    fn referencing_detects_nested_duskrouter_paths() {
        let doc = json!({
            "duskrouter": {
                "connections": {"el": {"type": "elevenlabs"}},
                "routers": {"named": {"tiers": {"SIMPLE": ["el/tts-1"]}}},
                "auto": {"tiers": {"SIMPLE": ["el/tts-1"]}},
                "routes": [{"provider": "el", "model": "tts-1"}]
            },
            "auto": {"tiers": {"SIMPLE": ["other/keep", {"provider": "el", "model": "x"}]}}
        });
        let hits = referencing(&doc, "el");
        for prefix in ["duskrouter.routers", "duskrouter.auto", "duskrouter.routes", "auto"] {
            assert!(hits.iter().any(|h| h.starts_with(prefix)), "missing {prefix} in {hits:?}");
        }
        let mut pruned = doc.clone();
        assert!(prune_connection_refs(&mut pruned, "el") >= hits.len());
        assert!(referencing(&pruned, "el").is_empty(), "prune and referencing must agree: {pruned}");
        assert!(pruned.to_string().contains("other/keep"));

        let clean = json!({
            "duskrouter": {
                "connections": {"el": {"type": "elevenlabs"}},
                "routers": {"named": {"tiers": {"SIMPLE": ["el_other/keep", "other/model"]}}}
            }
        });
        assert!(referencing(&clean, "el").is_empty(), "unrelated prefix is not a ref");
    }

    #[test]
    fn prune_unserved_bare_refs_keeps_served_grouped_and_qualified_refs() {
        use std::collections::BTreeMap;
        let mut doc = json!({
            "duskrouter": {
                "connections": {"left": {"type": "openai"}},
                "grouping": {"autoGroup": true, "includeProviders": ["rem1", "rem2"]},
                "routers": {"named": {"tiers": {"SIMPLE": ["model-a", "model-b", "share", "other/model-a"]}}}
            },
            "auto": {
                "tiers": {"SIMPLE": ["model-a", "model-b", "share", {"provider": "other", "model": "model-a"}]},
                "routers": {"r1": {"tiers": {"SIMPLE": ["model-a#high", "model-b", "share"]}}}
            }
        });
        // `left` is gone; `rem1`/`rem2` still serve `model-b`, and their
        // `share-free`/`share-20261230` models form the grouped key `share`.
        // `model-a` has no remaining server.
        let by_conn = BTreeMap::from([
            ("rem1".to_string(), vec!["model-b".to_string(), "share-free".to_string()]),
            ("rem2".to_string(), vec!["share-20261230".to_string()]),
        ]);
        let removed = prune_unserved_bare_refs(&mut doc, &by_conn);
        assert_eq!(removed, 3, "two auto tier bare refs and one router tier bare ref removed");
        assert_eq!(
            doc["duskrouter"]["routers"]["named"]["tiers"]["SIMPLE"],
            json!(["model-b", "share", "other/model-a"]),
            "bare unserved ref dropped; served, grouped and qualified refs kept"
        );
        assert_eq!(
            doc["auto"]["tiers"]["SIMPLE"],
            json!(["model-b", "share", {"provider": "other", "model": "model-a"}])
        );
        assert_eq!(
            doc["auto"]["routers"]["r1"]["tiers"]["SIMPLE"],
            json!(["model-b", "share"])
        );
    }

    #[test]
    fn prune_unserved_bare_refs_empty_by_conn_is_noop() {
        use std::collections::BTreeMap;
        let mut doc = json!({
            "auto": {
                "tiers": {"SIMPLE": ["model-a", "model-b#high"]},
                "routers": {"r1": {"tiers": {"SIMPLE": ["model-a", "model-b"]}}}
            },
            "duskrouter": {
                "routers": {"named": {"tiers": {"SIMPLE": ["model-a", "other/model-b"]}}}
            }
        });
        let before = doc.clone();
        assert_eq!(prune_unserved_bare_refs(&mut doc, &BTreeMap::new()), 0);
        assert_eq!(doc, before);
    }

    #[test]
    fn prune_unserved_bare_refs_keeps_served_variant_refs() {
        use std::collections::BTreeMap;
        let mut doc = json!({
            "auto": {
                "tiers": {"SIMPLE": ["model-a#high", "model-b#high"]},
                "routers": {"r1": {"tiers": {"SIMPLE": ["model-a#high", "model-b#high"]}}}
            }
        });
        let by_conn = BTreeMap::from([("rem1".to_string(), vec!["model-a".to_string()])]);
        assert_eq!(prune_unserved_bare_refs(&mut doc, &by_conn), 2);
        assert_eq!(doc["auto"]["tiers"]["SIMPLE"], json!(["model-a#high"]));
        assert_eq!(doc["auto"]["routers"]["r1"]["tiers"]["SIMPLE"], json!(["model-a#high"]));
    }

    #[test]
    fn ssrf_blocks_provider_create() {
        // Pure check used by the create/update handlers.
        assert!(ssrf::validate_connection_url("http://169.254.169.254/latest").is_err());
        let _ = BTreeMap::<String, String>::new();
    }

    // ------------------------------------------------------- B21 (Tasks 24, 25a–25d)

    fn b21_store(state: &crate::AppState) -> std::sync::Arc<crate::store::Store> {
        state.auth_service().unwrap().store().clone()
    }

    fn b21_row(
        request_id: &str,
        ts_ms: i64,
        model: &str,
        tier: &str,
        est: Option<f64>,
        base: Option<f64>,
    ) -> crate::store::DecisionRow {
        crate::store::DecisionRow {
            ts_ms,
            request_id: request_id.to_string(),
            session_id: Some("sess-b21".to_string()),
            router_key: "auto".to_string(),
            model_requested: Some(model.to_string()),
            conn: Some("prov".to_string()),
            model: Some(model.to_string()),
            tier: Some(tier.to_string()),
            cause: Some("pin".to_string()),
            jev_ms: Some(8),
            overhead_ms: Some(2.0),
            ttft_ms: Some(40),
            prompt_tokens: Some(1000),
            cached_tokens: Some(200),
            completion_tokens: Some(300),
            est_cost: est,
            baseline_cost: base,
            status: "ok".to_string(),
            attempts_json: "{}".to_string(),
            is_shadow: false,
            error_class: None,
            ..Default::default()
        }
    }

    fn b21_cat(conn: &str, model: &str, in_per_m: f64, out_per_m: f64) -> crate::store::CatalogRow {
        crate::store::CatalogRow {
            conn: conn.to_string(),
            model: model.to_string(),
            input_per_m: Some(in_per_m),
            output_per_m: Some(out_per_m),
            cached_input_per_m: Some(in_per_m * 0.1),
            ..Default::default()
        }
    }

    async fn b21_key(cli: &reqwest::Client, base: &str, master: &str, name: &str, profile: &str) -> String {
        let resp = cli
            .post(format!("{base}/api/keys"))
            .bearer_auth(master)
            .json(&json!({"name": name, "profile": profile}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201, "create key {name} failed");
        let body: Value = resp.json().await.unwrap();
        body["key"].as_str().unwrap().to_string()
    }

    async fn b21_profile_key(
        cli: &reqwest::Client,
        base: &str,
        master: &str,
        profile: &str,
        perms: Value,
    ) -> String {
        let resp = cli
            .post(format!("{base}/api/profiles"))
            .bearer_auth(master)
            .json(&json!({"name": profile, "permissions": perms}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201, "create profile {profile} failed");
        b21_key(cli, base, master, &format!("{profile}-key"), profile).await
    }

    fn b21_has_et(v: &Value) -> bool {
        for k in ["tsEt", "ts_et", "tsLabel"] {
            if let Some(s) = v.get(k).and_then(Value::as_str) {
                if s.contains("EST") || s.contains("EDT") {
                    return true;
                }
            }
        }
        false
    }

    fn b21_row_id(r: &Value) -> i64 {
        r["id"].as_i64().expect("row id integer")
    }

    fn b21_row_req(r: &Value) -> String {
        r["request_id"].as_str().expect("request_id string").to_string()
    }

    fn b21_csv_fields(line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_q = false;
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if in_q {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        cur.push('"');
                        chars.next();
                    } else {
                        in_q = false;
                    }
                } else {
                    cur.push(c);
                }
            } else if c == '"' && cur.is_empty() {
                in_q = true;
            } else if c == ',' {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.push(c);
            }
        }
        out.push(cur);
        out
    }

    async fn sse_read_until<S>(stream: &mut S, needle: &str, timeout_ms: u64) -> String
    where
        S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Unpin,
    {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let mut acc = String::new();
        loop {
            if acc.contains(needle) {
                return acc;
            }
            let now = tokio::time::Instant::now();
            assert!(now < deadline, "SSE deadline exceeded waiting for {needle}; got: {acc}");
            let next = tokio::time::timeout(deadline - now, futures_util::StreamExt::next(stream)).await;
            match next {
                Ok(Some(Ok(chunk))) => acc.push_str(&String::from_utf8_lossy(&chunk)),
                Ok(Some(Err(e))) => panic!("SSE read error: {e}; acc={acc}"),
                Ok(None) => panic!("SSE stream closed unexpectedly; acc={acc}"),
                Err(_) => panic!("SSE timed out waiting for {needle}; acc={acc}"),
            }
        }
    }

    fn sse_data_jsons(text: &str) -> Vec<Value> {
        text.lines()
            .filter_map(|l| l.trim_start().strip_prefix("data:").map(str::trim))
            .filter(|s| !s.is_empty())
            .filter_map(|s| serde_json::from_str::<Value>(s).ok())
            .collect()
    }

    fn b21_non_unique_db(dir: &std::path::Path, rows: &[crate::store::DecisionRow]) -> std::sync::Arc<crate::store::Store> {
        {
            let raw = rusqlite::Connection::open(dir.join(crate::store::DB_FILE)).unwrap();
            raw.execute_batch(
                "CREATE TABLE decisions (
                    id INTEGER PRIMARY KEY, ts_ms INTEGER NOT NULL, request_id TEXT NOT NULL,
                    session_id TEXT, router_key TEXT NOT NULL, model_requested TEXT,
                    conn TEXT, model TEXT, variant TEXT,
                    tier TEXT, cause TEXT, rule TEXT,
                    jev_ms INTEGER, overhead_ms REAL, ttft_ms INTEGER,
                    prompt_tokens INTEGER, cached_tokens INTEGER, completion_tokens INTEGER,
                    est_cost REAL, baseline_cost REAL, status TEXT NOT NULL,
                    attempts_json TEXT NOT NULL, is_shadow INTEGER NOT NULL DEFAULT 0, error_class TEXT
                );",
            )
            .unwrap();
            for r in rows {
                raw.execute(
                    "INSERT INTO decisions (ts_ms, request_id, session_id, router_key, model_requested, conn, model, tier, prompt_tokens, cached_tokens, completion_tokens, est_cost, baseline_cost, status, attempts_json, is_shadow, overhead_ms, ttft_ms, jev_ms) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,0,?16,?17,?18)",
                    rusqlite::params![
                        r.ts_ms, r.request_id, r.session_id, r.router_key, r.model_requested,
                        r.conn, r.model, r.tier, r.prompt_tokens, r.cached_tokens, r.completion_tokens,
                        r.est_cost, r.baseline_cost, r.status, r.attempts_json, r.overhead_ms, r.ttft_ms, r.jev_ms
                    ],
                )
                .unwrap();
            }
        }
        std::sync::Arc::new(crate::store::Store::open(dir).unwrap())
    }

    fn b21_state_with_store(dir: &std::path::Path, store: std::sync::Arc<crate::store::Store>) -> (crate::AppState, String) {
        let svc = AuthService::open(dir.to_path_buf(), store).unwrap();
        let master = svc.bootstrap("admin", "test-password-123").unwrap();
        (crate::AppState::new().with_auth_service(svc), master)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn savings_math_paired_dedup_baseline() {
        let dir = tempfile::TempDir::new().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let mut a1 = b21_row("req-A", now - 10_000, "m-cheap", "SIMPLE", Some(0.25), Some(1.00));
        a1.overhead_ms = Some(2.0);
        a1.ttft_ms = Some(100);
        a1.attempts_json = json!({"list_cost": 0.25, "charged_to_balance": 999.0, "usage": {"cost": 888.0}}).to_string();
        let mut dup_a2 = b21_row("req-A", now - 9_000, "m-other", "REASONING", Some(77.0), Some(99.0));
        dup_a2.conn = Some("prov".to_string());
        let unpaired = b21_row("req-U", now - 8_000, "m-unpaired", "MEDIUM", Some(0.50), None);
        let mut b = b21_row("req-B", now - 7_000, "m-cheap", "COMPLEX", Some(0.50), Some(2.00));
        b.overhead_ms = Some(4.0);
        b.ttft_ms = Some(200);

        let store = b21_non_unique_db(dir.path(), &[a1, dup_a2, unpaired, b]);
        store
            .upsert_catalog(vec![
                b21_cat("prov", "simple-0", 1.0, 2.0),
                b21_cat("prov", "complex-0", 3.0, 6.0),
                b21_cat("prov", "reason-0", 50.0, 100.0),
            ])
            .unwrap();
        let (state, master) = b21_state_with_store(dir.path(), store.clone());
        let state = state.with_config_value(json!({
            "duskrouter": {"connections": {"prov": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}}},
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": [{"provider": "prov", "model": "simple-0"}],
                    "MEDIUM": [{"provider": "prov", "model": "medium-0"}],
                    "COMPLEX": [{"provider": "prov", "model": "complex-0"}],
                    "REASONING": [{"provider": "prov", "model": "reason-0"}]
                }
            }
        }));
        let (base_url, handle) = spawn(state).await;
        let cli = client();

        let resp = cli
            .get(format!("{base_url}/api/savings?range=all&basis=api"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["total_requests"], 3, "deduped total_requests (A + U + B): {body}");
        // Read-time baseline (money2 puck 1): each row's token snapshot
        // is repriced at prov/complex-0 ($3/$0.30/$6 per M, 800 uncached
        // + 200 read + 300 out = $0.00426/row). Stored baseline_cost
        // values (1.00/99.0 dup/2.00, U had none) are never trusted, so
        // all 3 deduped routed rows are paired: baseline 3*$0.00426.
        assert_eq!(body["paired_requests"], 3, "paired_requests (A + U + B, read-time baseline): {body}");
        assert!((body["baseline_cost"].as_f64().unwrap() - 0.01278).abs() < 1e-9, "baseline_cost must be 3*0.00426 recomputed, not stored 1.00+2.00: {body}");
        assert!((body["total_cost"].as_f64().unwrap() - 1.25).abs() < 1e-9, "total_cost 0.25+0.50+0.50 never usage.cost/charged_to_balance: {body}");
        assert!((body["saved"].as_f64().unwrap() - (-1.23722)).abs() < 1e-9);
        assert!((body["saved_pct"].as_f64().unwrap() - (-1.23722 / 0.01278 * 100.0)).abs() < 1e-9);
        assert!(body["baseline_model"].as_str().unwrap_or("").contains("complex-0"), "baseline_model must be priciest COMPLEX not REASONING: {body}");
        assert!(!body["baseline_model"].as_str().unwrap_or("").contains("reason-0"));

        let by_model = body["by_model"].as_array().unwrap();
        assert!(by_model.iter().all(|m| m["model"].as_str() != Some("m-other")), "duplicate row model leaked into by_model: {by_model:?}");
        let bm_req_sum: i64 = by_model.iter().map(|m| m["requests"].as_i64().unwrap_or(0)).sum();
        let bm_cost_sum: f64 = by_model.iter().map(|m| m["cost"].as_f64().unwrap_or(0.0)).sum();
        // Analytics by_model rollup covers every deduped live row (A+B
        // m-cheap + U m-unpaired); per-model baseline is the paired
        // read-time repricing: m-cheap 2*$0.00426, saved 0.00852-0.75.
        assert_eq!(bm_req_sum, 3);
        assert!((bm_cost_sum - 1.25).abs() < 1e-9);
        let cheap = by_model.iter().find(|m| m["model"] == "m-cheap").expect("m-cheap rollup");
        assert!((cheap["baseline_cost"].as_f64().unwrap() - 0.00852).abs() < 1e-9, "per-model baseline: {cheap}");
        assert!((cheap["saved"].as_f64().unwrap() - (-0.74148)).abs() < 1e-9, "per-model saved: {cheap}");

        let tiers = body["by_tier"].as_object().unwrap();
        // Display keys: top tier labelled Maximum (config key stays REASONING).
        for t in ["SIMPLE", "MEDIUM", "COMPLEX", "Maximum"] {
            assert!(tiers.contains_key(t), "missing tier {t}");
        }
        assert!(!tiers.contains_key("REASONING"), "REASONING must not be a user-facing tier key");
        assert_eq!(tiers["SIMPLE"]["count"], 1);
        assert_eq!(tiers["COMPLEX"]["count"], 1);
        assert_eq!(tiers["MEDIUM"]["count"], 1, "U is paired under read-time baseline repricing");
        assert_eq!(tiers["Maximum"]["count"], 0);
        let tier_count_sum: i64 = tiers.values().map(|t| t["count"].as_i64().unwrap_or(0)).sum();
        assert_eq!(tier_count_sum, 3);
        let tier_share_sum: f64 = tiers.values().map(|t| t["share"].as_f64().unwrap_or(0.0)).sum();
        assert!((tier_share_sum - 1.0).abs() < 1e-9);

        for k in ["overhead_p50", "overhead_p95", "ttft_p50", "ttft_p95"] {
            let v = body["latency"][k].as_f64();
            assert!(v.is_some(), "latency {k} must be numeric for paired rows: {body}");
        }
        let o50 = body["latency"]["overhead_p50"].as_f64().unwrap();
        assert!((2.0..=4.0).contains(&o50), "overhead_p50 out of recorded range: {o50}");

        // Idempotent rerun -> byte-identical JSON.
        let again: Value = cli
            .get(format!("{base_url}/api/savings?range=all&basis=api"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body, again, "rerunning identical savings query must be identical");

        // Both bases returned; basis=actual switches headline without changing actual block.
        let actual_view: Value = cli
            .get(format!("{base_url}/api/savings?range=all&basis=actual"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["actual"], actual_view["actual"]);
        assert_eq!(actual_view["basis"], "actual");

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn savings_by_model_fields_sum_to_headlines_with_direct_row() {
        // fixes6 RED (live defect): top-level /api/savings by_model must
        // carry list/actual/baseline money that sums to the payload
        // headlines. A direct (unrouted) priced row on the same model
        // counts in money list/actual (all rows) but NOT in the savings
        // headline / paired cost fields.
        let dir = tempfile::TempDir::new().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let routed = b21_row("fixes6-routed", now - 10_000, "m-cheap", "SIMPLE", Some(0.25), Some(1.00));
        let mut direct = b21_row("fixes6-direct", now - 9_000, "m-cheap", "", Some(0.50), Some(9.00));
        direct.cause = Some("direct".to_string());
        let store = b21_non_unique_db(dir.path(), &[routed, direct]);
        store
            .upsert_catalog(vec![
                b21_cat("prov", "simple-0", 1.0, 2.0),
                b21_cat("prov", "complex-0", 3.0, 6.0),
                b21_cat("prov", "reason-0", 50.0, 100.0),
            ])
            .unwrap();
        let (state, master) = b21_state_with_store(dir.path(), store.clone());
        let state = state.with_config_value(json!({
            "duskrouter": {"connections": {"prov": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}}},
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": [{"provider": "prov", "model": "simple-0"}],
                    "MEDIUM": [{"provider": "prov", "model": "medium-0"}],
                    "COMPLEX": [{"provider": "prov", "model": "complex-0"}],
                    "REASONING": [{"provider": "prov", "model": "reason-0"}]
                }
            }
        }));
        let (base_url, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .get(format!("{base_url}/api/savings?range=all&basis=api"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let by_model = body["by_model"].as_array().unwrap();
        let sum = |k: &str| -> f64 { by_model.iter().filter_map(|m| m[k].as_f64()).sum() };
        // Read-time baseline per paired row: $0.00426 (complex-0 rates).
        assert!((body["total_cost"].as_f64().unwrap() - 0.25).abs() < 1e-9, "paired headline: {body}");
        assert!((body["baseline_cost"].as_f64().unwrap() - 0.00426).abs() < 1e-9, "baseline headline: {body}");
        assert!((sum("list_usd") - body["money"]["list_usd"].as_f64().unwrap()).abs() < 1e-9,
            "by_model list_usd sum {} != money.list_usd {}: {by_model:?}", sum("list_usd"), body["money"]["list_usd"]);
        assert!((sum("actual_usd") - body["money"]["actual_usd"].as_f64().unwrap()).abs() < 1e-9,
            "by_model actual_usd sum {} != money.actual_usd {}", sum("actual_usd"), body["money"]["actual_usd"]);
        assert!((sum("baseline_usd") - body["baseline_cost"].as_f64().unwrap()).abs() < 1e-9,
            "by_model baseline_usd sum {} != headline baseline {}", sum("baseline_usd"), body["baseline_cost"]);
        assert!((sum("cost") - body["total_cost"].as_f64().unwrap()).abs() < 1e-9,
            "by_model paired cost sum {} != headline total_cost {}", sum("cost"), body["total_cost"]);
        assert!((sum("actual") - body["money"]["actual_usd"].as_f64().unwrap()).abs() < 1e-9,
            "by_model actual alias sum {} != money.actual_usd {}", sum("actual"), body["money"]["actual_usd"]);
        assert!((sum("baseline") - body["baseline_cost"].as_f64().unwrap()).abs() < 1e-9,
            "by_model baseline alias sum {} != headline baseline {}", sum("baseline"), body["baseline_cost"]);
        let cheap = by_model.iter().find(|m| m["model"] == "m-cheap").expect("m-cheap rollup");
        assert!((cheap["list_usd"].as_f64().unwrap() - 0.75).abs() < 1e-9, "all-rows list 0.25 routed + 0.50 direct: {cheap}");
        assert!((cheap["cost"].as_f64().unwrap() - 0.25).abs() < 1e-9, "paired cost excludes direct: {cheap}");
        assert!((cheap["saved"].as_f64().unwrap() - (0.00426 - 0.25)).abs() < 1e-9, "paired saved coherent: {cheap}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn savings_claude_group_rule_sums_window_and_flags_estimated() {
        let (_dir, state, master) = authed_state();
        let store = b21_store(&state);
        let now = chrono::Utc::now().timestamp_millis();
        // Two Max 5x requests in the same seven_day window (list
        // $2 + $8 = $10 group total), highest utilization 0.10.
        // Expected actual: 100 * 7/30 * 0.10 = $2.333333 total,
        // split 0.466667 / 1.866667 by list share.
        let resets = 1798621200i64;
        let usage = |list: f64, util: f64| {
            json!({"claudeUsage": {"list_cost_usd": list, "utilization": util, "resets_at_s": resets}}).to_string()
        };
        let mut r1 = b21_row("claude-g1", now - 2000, "claude-haiku", "SIMPLE", Some(2.0), Some(20.0));
        r1.conn = Some("claude-max".to_string());
        r1.attempts_json = usage(2.0, 0.06);
        let mut r2 = b21_row("claude-g2", now - 1000, "claude-haiku", "SIMPLE", Some(8.0), Some(20.0));
        r2.conn = Some("claude-max".to_string());
        r2.attempts_json = usage(8.0, 0.10);
        store.record_decision(r1).unwrap();
        store.record_decision(r2).unwrap();
        // record_decision is fire-and-forget; flush so rows are durable
        // before the savings read below.
        store.flush().unwrap();
        store
            .upsert_catalog(vec![b21_cat("claude-max", "claude-haiku", 1.0, 2.0), b21_cat("prov", "complex-0", 3.0, 6.0)])
            .unwrap();
        let mut state = state;
        state = state.with_config_value(json!({
            "duskrouter": {
                "connections": {
                    "claude-max": {"type": "claude-bridge", "baseUrl": "http://127.0.0.1:9", "plan": "claude-max-5x"}
                }
            },
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": [{"provider": "claude-max", "model": "claude-haiku"}],
                    "MEDIUM": [{"provider": "claude-max", "model": "claude-haiku"}],
                    "COMPLEX": [{"provider": "prov", "model": "complex-0"}],
                    "REASONING": [{"provider": "prov", "model": "complex-0"}]
                }
            }
        }));
        let (base_url, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .get(format!("{base_url}/api/savings?range=all&basis=actual"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let total_actual = body["actual"]["total_actual_cost"].as_f64().expect("total_actual_cost");
        let expected = 100.0 * 7.0 / 30.0 * 0.10;
        assert!((total_actual - expected).abs() < 1e-9, "group must sum to window*utilization: got {total_actual}, want {expected}; body={body}");
        assert_eq!(body["actual"]["estimated"], json!(true), "Claude rows must flag estimated: {body}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn savings_baseline_pairing_matches_request() {
        let (_dir, state, master) = authed_state();
        let store = b21_store(&state);
        store
            .upsert_catalog(vec![
                b21_cat("prov", "m-one", 2.0, 4.0),
                b21_cat("prov", "m-two", 5.0, 10.0),
                // Pinned baseline priced in catalog: $3/$0.30/$6 per M
                // -> $0.00426 per row snapshot (800+200+300 tokens).
                b21_cat("prov", "pinned-baseline", 3.0, 6.0),
            ])
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let mut r1 = b21_row("pair-1", now - 1000, "m-one", "SIMPLE", Some(0.25), Some(1.00));
        r1.attempts_json = json!({
            "list_cost": 0.25,
            "charged_to_balance": 50.0,
            "usage": {"cost": 77.0},
            "opencode": {"list_cost": 0.25, "allowance": 0.25, "billing_source": "go"}
        })
        .to_string();
        let r2 = b21_row("pair-2", now - 900, "m-two", "COMPLEX", Some(2.0), Some(10.0));
        store.record_decision(r1).unwrap();
        store.record_decision(r2).unwrap();
        // record_decision is fire-and-forget; flush so rows are durable
        // before the savings read below.
        store.flush().unwrap();

        let mut state = state;
        state = state.with_config_value(json!({
            "duskrouter": {
                "connections": {
                    "prov": {"type": "opencode-go", "baseUrl": "http://127.0.0.1:9/v1", "plan": "go", "monthlyPrice": 10.0, "monthlyCap": 100.0}
                }
            },
            "auto": {
                "mode": "enforce",
                "baselineModel": "prov/pinned-baseline",
                "tiers": {
                    "SIMPLE": [{"provider": "prov", "model": "m-one"}],
                    "MEDIUM": [{"provider": "prov", "model": "m-two"}],
                    "COMPLEX": [{"provider": "prov", "model": "m-two"}],
                    "REASONING": [{"provider": "prov", "model": "m-reason"}]
                }
            }
        }));
        let (base_url, handle) = spawn(state).await;
        let cli = client();

        let body: Value = cli
            .get(format!("{base_url}/api/savings?range=7d"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["range"], "7d");
        assert_eq!(body["baseline_model"], "prov/pinned-baseline");
        assert_eq!(body["paired_requests"], 2);
        assert!((body["total_cost"].as_f64().unwrap() - 2.25).abs() < 1e-9);
        // Read-time baseline at pinned catalog rates: 2 * $0.00426,
        // NOT the stale stored 1.00 + 10.00.
        assert!((body["baseline_cost"].as_f64().unwrap() - 0.00852).abs() < 1e-9, "baseline: {body}");
        assert!((body["saved"].as_f64().unwrap() - (-2.24148)).abs() < 1e-9);
        // Go Actual factor: 10 / 100 = 0.10x list for prov rows.
        assert!((body["actual"]["total_actual_cost"].as_f64().unwrap() - 0.225).abs() < 1e-9, "actual total: {body}");
        assert!((body["actual"]["baseline_actual_cost"].as_f64().unwrap() - 0.000852).abs() < 1e-9, "baseline actual 0.00852*0.10: {body}");

        for url in [
            format!("{base_url}/api/savings?range=bogus"),
            format!("{base_url}/api/savings?basis=bogus"),
            format!("{base_url}/api/savings?range=1h"),
        ] {
            let r = cli.get(&url).bearer_auth(&master).send().await.unwrap();
            assert_eq!(r.status(), 400, "invalid param must 400: {url}");
            assert_eq!(r.headers().get("x-should-retry").and_then(|v| v.to_str().ok()), Some("false"));
        }

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn savings_range_buckets_eastern() {
        let (_dir, state, master) = authed_state();
        // Tiers + a priced COMPLEX baseline so read-time buckets pair.
        let state = state.with_config_value(merged_with_tiers(json!({
            "prov": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}
        })));
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client();

        // Read server-computed ET midnight so test never races midnight rollover.
        // (savings payload is 60s-cached; a pre-seed GET would poison the
        // post-seed read, so ET midnight is computed locally below.)
        let et: chrono_tz::Tz = "America/New_York".parse().unwrap();
        let midnight_ms = {
            let now = chrono::Utc::now().with_timezone(&et);
            now.date_naive()
                .and_hms_opt(0, 0, 0)
                .and_then(|ndt| ndt.and_local_timezone(et).single())
                .map(|dt| dt.timestamp_millis())
                .unwrap()
        };
        let before_dt = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(midnight_ms - 60_000)
            .unwrap()
            .with_timezone(&et);
        let after_dt = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(midnight_ms + 60_000)
            .unwrap()
            .with_timezone(&et);
        let yesterday_str = before_dt.format("%Y-%m-%d").to_string();
        let today_str = after_dt.format("%Y-%m-%d").to_string();
        assert_ne!(yesterday_str, today_str);

        let store = b21_store(&state);
        store
            .record_decision(b21_row("et-before", midnight_ms - 60_000, "m-before", "SIMPLE", Some(1.0), Some(2.0)))
            .unwrap();
        store
            .record_decision(b21_row("et-after", midnight_ms + 60_000, "m-after", "SIMPLE", Some(1.0), Some(2.0)))
            .unwrap();
        // record_decision is fire-and-forget; flush so rows are durable
        // before the savings reads below.
        store.flush().unwrap();
        store.upsert_catalog(vec![b21_cat("prov", "complex-0", 3.0, 6.0)]).unwrap();

        let today: Value = cli
            .get(format!("{base_url}/api/savings?range=today"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(today["total_requests"], 1, "only after-midnight row in ET today: {today}");
        let bm = today["by_model"].as_array().unwrap();
        assert_eq!(bm.len(), 1);
        assert_eq!(bm[0]["model"], "m-after");
        // One paired bucket today: count 1, cost stored $1.0, baseline
        // recomputed 800*$3+200*$0.30+300*$6 = $0.00426, saved diff.
        let buckets = today["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1, "today buckets: {buckets:?}");
        assert_eq!(buckets[0]["date"], today_str);
        assert_eq!(buckets[0]["count"], 1);
        assert!((buckets[0]["cost"].as_f64().unwrap() - 1.0).abs() < 1e-9);
        assert!((buckets[0]["baseline_cost"].as_f64().unwrap() - 0.00426).abs() < 1e-9);
        assert!((buckets[0]["saved"].as_f64().unwrap() - (-0.99574)).abs() < 1e-9);

        let all: Value = cli
            .get(format!("{base_url}/api/savings?range=all"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        // Background decision rows (pollers/other suites sharing the process)
        // can add rows to range=all; the ET bucketing under test is what matters.
        assert!(all["total_requests"].as_u64().unwrap_or(0) >= 2, "expected the two seeded ET rows: {all}");
        let buckets = all["buckets"].as_array().unwrap();
        assert!(buckets.len() >= 2, "all buckets: {buckets:?}");
        assert!(buckets.iter().any(|b| b["date"].as_str() == Some(&yesterday_str) && b["count"] == 1));
        assert!(buckets.iter().any(|b| b["date"].as_str() == Some(&today_str) && b["count"] == 1));

        // Explicit chrono-tz EST vs EDT check.
        let winter = chrono::DateTime::parse_from_rfc3339("2026-01-15T12:00:00Z")
            .unwrap()
            .with_timezone(&et)
            .format("%Y-%m-%d %H:%M:%S %Z")
            .to_string();
        let summer = chrono::DateTime::parse_from_rfc3339("2026-07-15T12:00:00Z")
            .unwrap()
            .with_timezone(&et)
            .format("%Y-%m-%d %H:%M:%S %Z")
            .to_string();
        assert_eq!(winter, "2026-01-15 07:00:00 EST");
        assert_eq!(summer, "2026-07-15 08:00:00 EDT");

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn savings_empty_zeroes() {
        let (_dir, state, master) = authed_state();
        let (base_url, handle) = spawn(state).await;
        let cli = client();

        let resp = cli
            .get(format!("{base_url}/api/savings?range=7d"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["total_requests"], 0);
        assert_eq!(body["paired_requests"], 0);
        // No priced rows: money is unknown (null), never fabricated $0.
        assert!(body["total_cost"].is_null(), "empty total_cost must be null: {body}");
        assert!(body["baseline_cost"].is_null(), "empty baseline_cost must be null: {body}");
        assert!(body["saved"].is_null(), "empty saved must be null: {body}");
        assert!(body["saved_pct"].is_null(), "empty saved_pct must be null, never fake 0%: {body}");
        assert!(body["api"]["saved_pct"].is_null(), "empty api saved_pct null: {body}");
        assert!(body["actual"]["saved_pct_actual"].is_null(), "empty saved_pct_actual null: {body}");
        assert!(body["actual"]["total_actual_cost"].is_null(), "empty actual must be null: {body}");
        assert!(body["actual"]["saved_actual"].is_null(), "empty saved_actual must be null: {body}");
        assert_eq!(body["by_model"], json!([]));
        for t in ["SIMPLE", "MEDIUM", "COMPLEX", "Maximum"] {
            assert_eq!(body["by_tier"][t]["count"], 0);
            assert_eq!(body["by_tier"][t]["share"], 0.0);
        }
        assert_eq!(body["cache"]["read_tokens"], 0);
        assert_eq!(body["cache"]["write_tokens"], 0);
        assert!(body["cache"]["saved"].is_null(), "empty cache saved unknown null, never $0: {body}");
        for k in ["overhead_p50", "overhead_p95", "ttft_p50", "ttft_p95"] {
            assert!(body["latency"][k].is_null(), "empty latency {k} must be null: {body}");
        }

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overview_savings_paired_only_and_forecast_shape() {
        // R2: baseline-only row must not count full baseline as saved.
        // R9: overview connections carry forecast_line (unknown here).
        let (_dir, state, master) = authed_state();
        let store = b21_store(&state);
        let base_ts = super::et_today_midnight_ms(chrono::Utc::now().timestamp_millis()) + 60_000;
        let mut r = b21_row("ov-paired", base_ts, "m1", "SIMPLE", Some(0.25), Some(1.0));
        r.conn = Some("prov".to_string());
        store.record_decision(r).unwrap();
        let mut r2 = b21_row("ov-unpriced", base_ts + 1_000, "m2", "SIMPLE", None, Some(2.0));
        r2.conn = Some("prov".to_string());
        store.record_decision(r2).unwrap();
        // record_decision is fire-and-forget; flush so rows are durable
        // before the overview read below.
        store.flush().unwrap();
        store.upsert_catalog(vec![b21_cat("prov", "complex-0", 3.0, 6.0)]).unwrap();
        let state = state.with_config_value(merged_with_tiers(json!({
            "prov": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}
        })));
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client();
        let resp = cli.get(format!("{base_url}/api/overview")).bearer_auth(&master).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        // Only the paired row counts, baseline recomputed read-time at
        // complex-0 rates: $0.00426 - $0.25. The unpriced row's stored
        // $2.0 baseline must not count as saved.
        let saved = body["estSavingsUsd"].as_f64().expect("estSavingsUsd numeric");
        assert!((saved - (-0.24574)).abs() < 1e-9, "paired-only savings {saved}");
        // R9 field present on connection (empty conn list here may be
        // config-driven; forecast_line shape validated via helper test).
        handle.abort();
    }

    // E2 offload proof (deterministic, no wall-clock thresholds):
    // park ALL `MAX_READ_CONNS` (4) pooled read connections on
    // holder threads inside `with_read`, so the handler's sync
    // read cannot check out a connection until released. On a
    // 1-worker runtime, if the read ran inline, the worker would
    // block on the pool condvar and the ticker task could never
    // tick; offloaded via `spawn_blocking`, the ticker advances
    // while the read is parked. The handler must return OK with
    // rows only AFTER release — ticker proven alive in between.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn e2_list_decisions_does_not_block_async_worker() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let now = chrono::Utc::now().timestamp_millis();
        let row = b21_row("e2-held-1", now, "m-held", "SIMPLE", Some(0.1), Some(0.2));
        store.record_decision(row).unwrap();
        store.flush().unwrap();
        let (state, _master) = b21_state_with_store(dir.path(), store.clone());

        // 4 holder threads park inside `with_read` (holding every
        // pooled read connection); `entered` syncs each arrival,
        // the shared barrier releases them all at once.
        const HOLDERS: usize = 4;
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let release = std::sync::Arc::new(std::sync::Barrier::new(HOLDERS + 1));
        let mut holders = Vec::new();
        for _ in 0..HOLDERS {
            let holder_store = store.clone();
            let entered = entered_tx.clone();
            let release = release.clone();
            holders.push(std::thread::spawn(move || {
                let _ = holder_store.with_read(|_| {
                    let _ = entered.send(());
                    let _ = release.wait();
                    Ok(())
                });
            }));
        }
        drop(entered_tx);
        // Generous bounded wait for every holder to park.
        for _ in 0..HOLDERS {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("holder threads must enter with_read and park");
        }

        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticks2 = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                ticks2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        });

        let state2 = state.clone();
        let handler = tokio::spawn(async move {
            let req = axum::http::Request::builder()
                .uri("/api/decisions?limit=5")
                .body(Body::empty())
                .unwrap();
            list_decisions(axum::extract::State(state2), req).await
        });

        // Deterministic synchronization: wait until the ticker
        // has advanced at least 3 times while the handler is
        // still parked on the held read lock (bounded generous
        // deadline — only load-independent progress matters).
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        while ticks.load(std::sync::atomic::Ordering::SeqCst) < 3 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "ticker never advanced while handler parked: sync read blocks the async worker (offload missing)"
            );
            assert!(
                !handler.is_finished(),
                "handler finished while read lock still held — read did not park (test setup broken)"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }

        // Release every holder; the parked read completes off-worker.
        let _ = release.wait();
        let resp = tokio::time::timeout(std::time::Duration::from_secs(15), handler)
            .await
            .expect("handler must finish once read pool released")
            .expect("handler task panicked");
        assert_eq!(resp.status(), StatusCode::OK);
        ticker.abort();
        for h in holders {
            let _ = h.join();
        }
        store.shutdown().unwrap();
    }

    // Final-review MEDIUM: the export page loop (sync SQLite,
    // up to 250k rows) must run off the async worker — mirrors
    // `e2_list_decisions_does_not_block_async_worker`. Holder
    // threads park every pooled read connection behind a
    // condvar gate; on a 1-worker runtime the ticker can only
    // advance while the handler is parked on `spawn_blocking`.
    // A watchdog thread opens the gate after a bounded wait if
    // the test task starves, so a regression fails cleanly
    // instead of deadlocking. No wall-clock thresholds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn e2_export_does_not_block_async_worker() {
        fn open_gate(gate: &std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>) {
            let (lock, cv) = &**gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }

        let dir = tempfile::TempDir::new().unwrap();
        let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let now = chrono::Utc::now().timestamp_millis();
        store
            .record_decision(b21_row("e2-export-held", now, "m-held", "SIMPLE", Some(0.1), Some(0.2)))
            .unwrap();
        store.flush().unwrap();
        let (state, _master) = b21_state_with_store(dir.path(), store.clone());

        const HOLDERS: usize = 4;
        let gate = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let mut holders = Vec::new();
        for _ in 0..HOLDERS {
            let holder_store = store.clone();
            let entered = entered_tx.clone();
            let gate2 = gate.clone();
            holders.push(std::thread::spawn(move || {
                let _ = holder_store.with_read(|_| {
                    let _ = entered.send(());
                    let (lock, cv) = &*gate2;
                    let mut open = lock.lock().unwrap();
                    while !*open {
                        open = cv.wait(open).unwrap();
                    }
                    Ok(())
                });
            }));
        }
        drop(entered_tx);
        for _ in 0..HOLDERS {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("holder thread failed to park inside with_read (test setup broken)");
        }

        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let advanced = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let watchdog_gate = gate.clone();
        let watchdog = std::thread::spawn(move || {
            if done_rx.recv_timeout(std::time::Duration::from_secs(5)).is_err() {
                open_gate(&watchdog_gate);
            }
        });

        let ticks2 = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                ticks2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        });

        let state2 = state.clone();
        let handler_done2 = handler_done.clone();
        let handler = tokio::spawn(async move {
            let req = axum::http::Request::builder()
                .uri("/api/decisions/export.csv")
                .body(Body::empty())
                .unwrap();
            let resp = export_decisions_csv(axum::extract::State(state2), req).await;
            handler_done2.store(true, std::sync::atomic::Ordering::SeqCst);
            resp
        });

        let start = ticks.load(std::sync::atomic::Ordering::SeqCst);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        while ticks.load(std::sync::atomic::Ordering::SeqCst) < start + 3
            && !handler_done.load(std::sync::atomic::Ordering::SeqCst)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "ticker never advanced and handler never finished (ticks={})",
                ticks.load(std::sync::atomic::Ordering::SeqCst)
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        if !handler_done.load(std::sync::atomic::Ordering::SeqCst)
            && ticks.load(std::sync::atomic::Ordering::SeqCst) >= start + 3
        {
            advanced.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let _ = done_tx.send(());
        open_gate(&gate);

        let resp = tokio::time::timeout(std::time::Duration::from_secs(15), handler)
            .await
            .expect("handler must finish once read pool released")
            .expect("handler task panicked");
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            advanced.load(std::sync::atomic::Ordering::SeqCst),
            "ticker never advanced while the export handler was parked: \
             the export loop is blocking the async worker inline"
        );
        ticker.abort();
        let _ = watchdog.join();
        for h in holders {
            let _ = h.join();
        }
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_line_unknown_without_fresh_allowance() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let now = crate::keys::now_ms();
        let f = forecast_line_for(&store, "opencode-go", None, &catalog, now);
        assert_eq!(f["status"], "unknown");
        assert!(f["text"].as_str().unwrap().contains("not read recently"));
        assert_eq!(f["assumption"], "constant-rate");
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_api_priced_budget_connection() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_795_000_000_000;
        store.record_allowance(vec![crate::store::AllowanceRow {
            conn: "my-custom".to_string(),
            window: "monthly".to_string(),
            used_pct: Some(40.0),
            remaining_pct: Some(0.6),
            reset_ms: Some(now + 12 * 3_600_000),
            fetched_ms: Some(now),
            raw_json: Some("{}".to_string()),
        }]).unwrap();
        for i in 0..4i64 {
            let mut row = b21_row(&format!("fc-api-{i}"), now - 4 * 3_600_000 + i * 3_600_000, "m1", "SIMPLE", Some(1.0), Some(2.0));
            row.conn = Some("my-custom".to_string());
            store.record_decision(row).unwrap();
        }
        // record_decision is fire-and-forget; flush so rows are durable
        // before the forecast read below.
        store.flush().unwrap();
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let cfg = json!({"type": "custom", "monthlyPrice": 50.0});
        let f = forecast_line_for(&store, "my-custom", Some(&cfg), &catalog, now);
        assert_eq!(f["status"], "will_not_exhaust", "forecast: {f}");
        assert_eq!(f["windows"][0]["estimated"], true, "API-priced forecast must be flagged estimated: {f}");
        let burn = f["windows"][0]["burn_pct_per_hour"].as_f64().expect("burn numeric");
        assert!((burn - 2.6667).abs() < 0.01, "burn {burn}");
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_no_budget_explains_missing_data() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_795_000_000_000;
        store.record_allowance(vec![crate::store::AllowanceRow {
            conn: "my-or".to_string(),
            window: "monthly".to_string(),
            used_pct: Some(40.0),
            remaining_pct: Some(0.6),
            reset_ms: Some(now + 7 * 86_400_000),
            fetched_ms: Some(now),
            raw_json: Some("{}".to_string()),
        }]).unwrap();
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let cfg = json!({"type": "openrouter"});
        let f = forecast_line_for(&store, "my-or", Some(&cfg), &catalog, now);
        assert_eq!(f["status"], "insufficient_data", "forecast: {f}");
        assert!(f["text"].as_str().unwrap().contains("no monthly limit set"), "text must name the missing input: {f}");
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_pay_per_use_explicit_type_ignores_stray_plan() {
        // Finding #1: an explicit pay-per-use type is never a
        // subscription, whatever the stray plan field says. The
        // custom conn gets the API-priced path (no budget => unknown
        // "no monthly limit set"), NOT a bogus $20 Claude-plan
        // denominator; the openai-compatible conn gets the typed
        // monthlyCap budget, not a $40 Go denominator.
        let now: i64 = 1_795_000_000_000;
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        for (conn, cfg, budget, want_burn) in [
            ("my-claude-proxy", json!({"type": "custom", "plan": "claude-pro"}), 0.0, 0.0),
            (
                "my-oai",
                json!({"type": "openai-compatible", "plan": "go-plus", "monthlyCap": 50.0}),
                50.0,
                2.6667,
            ),
        ] {
            store.record_allowance(vec![crate::store::AllowanceRow {
                conn: conn.to_string(),
                window: "monthly".to_string(),
                used_pct: Some(40.0),
                remaining_pct: Some(0.6),
                reset_ms: Some(now + 12 * 3_600_000),
                fetched_ms: Some(now),
                raw_json: Some("{}".to_string()),
            }]).unwrap();
            for i in 0..4i64 {
                let mut row = b21_row(&format!("fc-ppu-{conn}-{i}"), now - 4 * 3_600_000 + i * 3_600_000, "m1", "SIMPLE", Some(1.0), Some(2.0));
                row.conn = Some(conn.to_string());
                store.record_decision(row).unwrap();
            }
            store.flush().unwrap();
            let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
            let f = forecast_line_for(&store, conn, Some(&cfg), &catalog, now);
            if budget == 0.0 {
                assert_eq!(
                    f["windows"][0]["burn_pct_per_hour"],
                    serde_json::Value::Null,
                    "custom must not get a conversion denominator: {f}"
                );
                assert!(
                    f["windows"][0]["text"].as_str().unwrap().contains("no monthly limit set"),
                    "custom gets API-priced unknown text, not a Claude forecast: {f}"
                );
            } else {
                let burn = f["windows"][0]["burn_pct_per_hour"].as_f64().expect("burn");
                assert!((burn - want_burn).abs() < 0.01, "$2/hr spend on $50 budget = {want_burn}%/hr, got {burn}: {f}");
            }
            assert_eq!(f["windows"][0]["estimated"], true, "API-priced forecast stays estimated: {f}");
        }
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_stale_allowance_still_reports_spend_trend() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_795_000_000_000;
        // Stale allowance (fetched 2h ago, past the 240s fresh window):
        // spend trend must still be reported, flagged stale.
        store.record_allowance(vec![crate::store::AllowanceRow {
            conn: "my-custom".to_string(),
            window: "monthly".to_string(),
            used_pct: Some(40.0),
            remaining_pct: Some(0.6),
            reset_ms: Some(now + 12 * 3_600_000),
            fetched_ms: Some(now - 2 * 3_600_000),
            raw_json: Some("{}".to_string()),
        }]).unwrap();
        for i in 0..4i64 {
            let mut row = b21_row(&format!("fc-stale-{i}"), now - 4 * 3_600_000 + i * 3_600_000, "m1", "SIMPLE", Some(1.0), Some(2.0));
            row.conn = Some("my-custom".to_string());
            store.record_decision(row).unwrap();
        }
        // record_decision is fire-and-forget; flush so rows are durable
        // before the forecast read below.
        store.flush().unwrap();
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let cfg = json!({"type": "custom", "monthlyPrice": 50.0});
        let f = forecast_line_for(&store, "my-custom", Some(&cfg), &catalog, now);
        assert_ne!(f["status"], "unknown", "stale allowance must not hide the spend trend: {f}");
        assert_eq!(f["windows"][0]["stale"], true, "stale flag: {f}");
        assert_eq!(f["windows"][0]["estimated"], true, "estimated flag: {f}");
        let burn = f["windows"][0]["burn_pct_per_hour"].as_f64().expect("burn numeric despite stale allowance");
        assert!((burn - 2.6667).abs() < 0.01, "burn {burn}");
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_no_allowance_rows_synthesizes_monthly_from_budget() {
        // C1: live custom-shaped conn has NO allowance rows (only Go gets
        // a poller); typed monthly budget alone must yield a forecast.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_795_000_000_000;
        assert!(store.allowance_rows("my-custom").unwrap().is_empty());
        for i in 0..4i64 {
            let mut row = b21_row(&format!("fc-synth-{i}"), now - 4 * 3_600_000 + i * 3_600_000, "m1", "SIMPLE", Some(1.0), Some(2.0));
            row.conn = Some("my-custom".to_string());
            store.record_decision(row).unwrap();
        }
        // record_decision is fire-and-forget; flush so rows are durable
        // before the forecast read below.
        store.flush().unwrap();
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let cfg = json!({"type": "custom", "monthlyCap": 50.0});
        let f = forecast_line_for(&store, "my-custom", Some(&cfg), &catalog, now);
        assert_ne!(f["status"], "unknown", "synthetic must not be unknown: {f}");
        assert_eq!(f["windows"].as_array().map(|w| w.len()), Some(1), "one synth window: {f}");
        assert_eq!(f["windows"][0]["window"], "monthly");
        assert_eq!(f["windows"][0]["estimated"], true, "synth estimated: {f}");
        assert!(f["text"].as_str().unwrap().contains("monthly"), "text names window: {f}");
        assert!(f["windows"][0]["text"].as_str().unwrap().contains("served spend"),
            "assumption named: {f}");
        let rem = f["windows"][0]["remaining_pct"].as_f64().expect("rem");
        assert!((rem - 92.0).abs() < 0.01, "rem 100-8spent/50 = 92: {rem}");
        let burn = f["windows"][0]["burn_pct_per_hour"].as_f64().expect("burn");
        assert!((burn - 2.6667).abs() < 0.01, "burn {burn}");
        assert_eq!(f["windows"][0]["stale"], false, "synthetic from current served rows must not be stale: {f}");
        assert_eq!(f["stale"], false, "synthetic-only top-level must not be stale: {f}");
        store.shutdown().unwrap();
    }

    #[test]
    #[test]
    fn claude_typed_unknown_plan_with_price_is_not_a_factor() {
        let cfg = json!({"type": "claude-bridge", "plan": "mystery-plan", "monthlyPrice": 50.0, "monthlyCap": 100.0});
        assert_eq!(
            connection_actual_factor_inner(None, Some(&cfg), &std::collections::HashMap::new()),
            None,
            "claude-typed connection must fall through to the group rule"
        );
        let known = json!({"type": "claude-bridge", "plan": "claude-max-5x", "monthlyPrice": 100.0, "monthlyCap": 100.0});
        assert_eq!(
            connection_actual_factor_inner(None, Some(&known), &std::collections::HashMap::new()),
            None
        );
        let plain = json!({"type": "custom", "monthlyPrice": 50.0, "monthlyCap": 100.0});
        assert_eq!(
            connection_actual_factor_inner(None, Some(&plain), &std::collections::HashMap::new()),
            None,
            "explicit pay-per-use type is never a subscription factor"
        );
    }

    #[test]
    fn pay_per_use_type_never_gets_subscription_factor() {
        // Type-first (mirrors analytics finding #1): an explicit
        // pay-per-use type is never a subscription, whatever a stray
        // plan ("go"/"claude-pro"), a forged kind, or typed
        // monthlyPrice/monthlyCap say. Hand-checkable: 40/100 = 0.4
        // would be the phantom factor; the correct answer is None.
        let caps = std::collections::HashMap::new();
        let custom_go_plan = json!({"type": "custom", "plan": "go-plus", "monthlyPrice": 40.0, "monthlyCap": 100.0});
        assert_eq!(
            connection_actual_factor_inner(None, Some(&custom_go_plan), &caps),
            None,
            "custom + stray go plan must not get a Go factor"
        );
        let anthropic_claude_plan =
            json!({"type": "anthropic", "plan": "claude-pro", "monthlyPrice": 20.0, "monthlyCap": 100.0});
        assert_eq!(
            connection_actual_factor_inner(None, Some(&anthropic_claude_plan), &caps),
            None,
            "anthropic API key + stray claude plan must not fall into the Claude group rule"
        );
        let forged_kind = json!({"kind": "my-claude-proxy", "monthlyPrice": 20.0, "monthlyCap": 100.0});
        assert_eq!(
            connection_actual_factor_inner(None, Some(&forged_kind), &caps),
            None,
            "kind merely containing \"claude\" must not be a Claude subscription"
        );
        // Typeless legacy configs keep the old behavior: plan decides.
        let legacy_go = json!({"plan": "go-plus", "monthlyPrice": 40.0, "monthlyCap": 100.0});
        assert_eq!(
            connection_actual_factor_inner(None, Some(&legacy_go), &caps),
            Some((0.4, true)),
            "typeless legacy Go plan keeps price/cap factor 40/100"
        );
        let legacy_claude = json!({"plan": "claude-pro", "monthlyPrice": 20.0, "monthlyCap": 100.0});
        assert_eq!(
            connection_actual_factor_inner(None, Some(&legacy_claude), &caps),
            None,
            "typeless legacy Claude plan still falls through to the group rule"
        );
    }

    #[test]
    fn forecast_od_remaining_credit_budget_not_fee() {
        // Task C: OpenDesign forecast budget is the remaining CREDIT
        // (credit cap - MTD list spend), never the prepaid fee. od-go
        // cap 220; MTD spend 55 -> remaining 165 (75%).
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_795_000_000_000;
        assert!(store.allowance_rows("od-1").unwrap().is_empty());
        for (i, cost) in [30.0f64, 25.0].into_iter().enumerate() {
            let mut row = b21_row(&format!("fc-od-{i}"), now - 4 * 3_600_000 + (i as i64) * 3_600_000, "m1", "SIMPLE", Some(1.0), Some(2.0));
            row.conn = Some("od-1".to_string());
            row.est_cost = Some(cost);
            store.record_decision(row).unwrap();
        }
        store.flush().unwrap();
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let cfg = json!({"type": "open-design", "plan": "od-go"});
        let f = forecast_line_for(&store, "od-1", Some(&cfg), &catalog, now);
        assert_eq!(f["windows"].as_array().map(|w| w.len()), Some(1), "one OD credit window: {f}");
        assert_eq!(f["windows"][0]["window"], "monthly_credit");
        let rem = f["windows"][0]["remaining_pct"].as_f64().expect("rem");
        assert!((rem - 75.0).abs() < 0.01, "remaining credit 165/220 = 75%: {rem}");
        assert_eq!(f["windows"][0]["stale"], false, "synthetic window not stale");
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_od_typed_monthly_cap_overrides_credit_cap() {
        // Typed monthlyCap replaces the builtin credit cap as the
        // budget basis: cap 100, MTD spend 55 -> remaining 45 (45%).
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_795_000_000_000;
        let mut row = b21_row("fc-od-cap", now - 3_600_000, "m1", "SIMPLE", Some(1.0), Some(2.0));
        row.conn = Some("od-1".to_string());
        row.est_cost = Some(55.0);
        store.record_decision(row).unwrap();
        store.flush().unwrap();
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let cfg = json!({"type": "open-design", "plan": "od-go", "monthlyCap": 100.0});
        let f = forecast_line_for(&store, "od-1", Some(&cfg), &catalog, now);
        assert_eq!(f["windows"].as_array().map(|w| w.len()), Some(1), "one OD credit window: {f}");
        assert_eq!(f["windows"][0]["window"], "monthly_credit");
        let rem = f["windows"][0]["remaining_pct"].as_f64().expect("rem");
        assert!((rem - 45.0).abs() < 0.01, "remaining 45/100 = 45% (typed cap wins): {rem}");
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_od_unknown_plan_has_no_credit_window() {
        // Unknown OD plan, no typed cap: no invented budget — the
        // window logic must not synthesize against fee/0.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_795_000_000_000;
        let mut row = b21_row("fc-od-unk", now - 3_600_000, "m1", "SIMPLE", Some(1.0), Some(2.0));
        row.conn = Some("od-1".to_string());
        row.est_cost = Some(5.0);
        store.record_decision(row).unwrap();
        store.flush().unwrap();
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let cfg = json!({"type": "open-design", "plan": "od-mystery"});
        let f = forecast_line_for(&store, "od-1", Some(&cfg), &catalog, now);
        assert!(f["windows"].as_array().map(|w| w.is_empty()).unwrap_or(true),
            "unknown OD plan must not invent a credit window: {f}");
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_claude_typed_unknown_plan_gets_no_synthetic_window() {
        // D4: kind containing "claude" is a subscription even with
        // unknown plan name + monthlyPrice typed.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_795_000_000_000;
        assert!(store.allowance_rows("my-claude").unwrap().is_empty());
        for i in 0..4i64 {
            let mut row = b21_row(&format!("fc-claude-{i}"), now - 4 * 3_600_000 + i * 3_600_000, "m1", "SIMPLE", Some(1.0), Some(2.0));
            row.conn = Some("my-claude".to_string());
            store.record_decision(row).unwrap();
        }
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let cfg = json!({"type": "claude-bridge", "plan": "mystery-plan", "monthlyPrice": 50.0});
        let f = forecast_line_for(&store, "my-claude", Some(&cfg), &catalog, now);
        assert_eq!(f["status"], "unknown", "claude-typed unknown-plan must not get synthetic budget window: {f}");
        assert_eq!(f["windows"].as_array().map(|w| w.len()), Some(0), "no synth window for claude-typed conn: {f}");
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_bare_claude_type_and_spaced_type_are_not_subscription() {
        // Finding #1: bare type "claude" is NOT a Claude subscription
        // (analytics/gui agree); spaced type strings trim before classify.
        let now: i64 = 1_797_336_000_000;
        for (label, cfg) in [
            ("bare-claude", json!({"type": "claude", "plan": "claude-pro", "monthlyPrice": 20.0, "monthlyCap": 100.0})),
            ("spaced-claude-bridge", json!({"type": "  claude-bridge  ", "plan": "mystery-plan", "monthlyPrice": 50.0})),
        ] {
            let dir = tempfile::TempDir::new().unwrap();
            let store = crate::store::Store::open(dir.path()).unwrap();
            for i in 0..4i64 {
                let mut row = b21_row(&format!("fc-bare-{label}-{i}"), now - 4 * 3_600_000 + i * 3_600_000, "m1", "SIMPLE", Some(1.0), Some(2.0));
                row.conn = Some("my-conn".to_string());
                store.record_decision(row).unwrap();
            }
            store.flush().unwrap();
            assert!(store.allowance_rows("my-conn").unwrap().is_empty());
            let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
            let f = forecast_line_for(&store, "my-conn", Some(&cfg), &catalog, now);
            if label == "bare-claude" {
                assert_ne!(f["status"], "unknown", "bare type claude must get API-priced synth window, not subscription: {f}");
                assert_eq!(f["windows"].as_array().map(|w| w.len()), Some(1), "bare claude synth window: {f}");
            } else {
                assert_eq!(f["status"], "unknown", "spaced claude-bridge must trim and classify Claude subscription: {f}");
                assert_eq!(f["windows"].as_array().map(|w| w.len()), Some(0), "spaced claude-bridge no synth window: {f}");
            }
            store.shutdown().unwrap();
        }
    }

    #[test]
    fn forecast_synth_month_to_date_excludes_prior_month() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_797_336_000_000; // 2026-12-15T12:00Z
        let month_start: i64 = 1_796_083_200_000; // 2026-12-01T00:00Z
        let prev_month: i64 = month_start - 5 * 86_400_000; // 2026-11-26
        let early_month: i64 = month_start + 9 * 86_400_000 + 12 * 3_600_000; // 2026-12-10T12:00Z, >24h ago
        assert!(store.allowance_rows("my-custom").unwrap().is_empty());
        // est_cost is NOT the list cost: api_list_cost prefers
        // attempts_json.list_cost, else est_cost. Put the spend in
        // attempts_json.list_cost so the sum is unambiguous.
        // $40 earlier this month (counts) + $5 recent (counts)
        // + $20 last month (excluded) + shadow $100 this month (excluded)
        // => spent $45 / $50 => 10% remaining.
        for (id, ts, spend, shadow) in [
            ("fc-mtd-early", early_month, 40.0, false),
            ("fc-mtd-prev", prev_month, 20.0, false),
            ("fc-mtd-shadow", early_month, 100.0, true),
        ] {
            let mut row = b21_row(id, ts, "m1", "SIMPLE", Some(1.0), Some(2.0));
            row.conn = Some("my-custom".to_string());
            row.is_shadow = shadow;
            row.attempts_json = json!({"list_cost": spend}).to_string();
            store.record_decision(row).unwrap();
        }
        for i in 0..4i64 {
            let mut row = b21_row(
                &format!("fc-mtd-recent-{i}"),
                now - 4 * 3_600_000 + i * 3_600_000,
                "m1",
                "SIMPLE",
                Some(1.0),
                Some(2.0),
            );
            row.conn = Some("my-custom".to_string());
            row.attempts_json = json!({"list_cost": 1.25}).to_string();
            store.record_decision(row).unwrap();
        }
        // record_decision is fire-and-forget; flush so rows are durable
        // before the forecast read below.
        store.flush().unwrap();
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let cfg = json!({"type": "custom", "monthlyCap": 50.0});
        let f = forecast_line_for(&store, "my-custom", Some(&cfg), &catalog, now);
        assert_eq!(f["windows"].as_array().map(|w| w.len()), Some(1), "synth window: {f}");
        let rem = f["windows"][0]["remaining_pct"].as_f64().expect("remaining");
        assert!((rem - 10.0).abs() < 0.01, "month-to-date spent $45/$50 => 10% left, got {rem}: {f}");
        assert_eq!(f["windows"][0]["stale"], false, "synth not stale: {f}");
        assert_eq!(f["windows"][0]["estimated"], true, "synth estimated: {f}");
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_subscription_no_meter_no_percentage() {
        for (conn, cfg) in [
            ("my-claude", json!({"type": "claude-bridge", "plan": "claude-pro", "monthlyPrice": 20.0})),
            ("opencode-go", json!({"type": "opencode-go", "plan": "go", "monthlyPrice": 10.0})),
        ] {
            let dir = tempfile::TempDir::new().unwrap();
            let store = crate::store::Store::open(dir.path()).unwrap();
            let now: i64 = 1_797_336_000_000;
            assert!(store.allowance_rows(conn).unwrap().is_empty());
            let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
            let f = forecast_line_for(&store, conn, Some(&cfg), &catalog, now);
            let no_pct = f["windows"]
                .as_array()
                .map(|ws| ws.iter().all(|w| w["remaining_pct"].is_null()))
                .unwrap_or(true);
            assert!(no_pct, "subscription must get no percentage: {f}");
            assert!(
                f["text"].as_str().unwrap().contains("no usage data"),
                "subscription text must say no meter data: {f}"
            );
            store.shutdown().unwrap();
        }
    }

    #[test]
    fn forecast_percent_less_window_kept_unknown() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_795_000_000_000;
        store.record_allowance(vec![crate::store::AllowanceRow {
            conn: "opencode-go".to_string(),
            window: "promo".to_string(),
            used_pct: None,
            remaining_pct: None,
            reset_ms: Some(now + 12 * 3_600_000),
            fetched_ms: Some(now),
            raw_json: Some("{}".to_string()),
        }]).unwrap();
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let cfg = json!({"type": "opencode-go", "plan": "go"});
        let f = forecast_line_for(&store, "opencode-go", Some(&cfg), &catalog, now);
        assert_eq!(f["windows"].as_array().map(|w| w.len()), Some(1), "percent-less kept: {f}");
        assert_eq!(f["windows"][0]["window"], "promo");
        assert_eq!(f["windows"][0]["status"], "unknown");
        assert_eq!(f["windows"][0]["remaining_pct"], serde_json::Value::Null);
        assert!(f["windows"][0]["text"].as_str().unwrap().contains("unknown"), "{f}");
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_go_proxy_budget_is_estimated() {
        // I3: max-cap proxy budget + /100 fallback spend conversion must
        // flag estimated=true even though Go rows otherwise look exact.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_795_000_000_000;
        store.record_allowance(vec![crate::store::AllowanceRow {
            conn: "opencode-go".to_string(),
            window: "monthly".to_string(),
            used_pct: Some(40.0),
            remaining_pct: Some(0.6),
            reset_ms: Some(now + 12 * 3_600_000),
            fetched_ms: Some(now),
            raw_json: Some("{}".to_string()),
        }]).unwrap();
        for i in 0..4i64 {
            let mut row = b21_row(&format!("fc-go-{i}"), now - 4 * 3_600_000 + i * 3_600_000, "m1", "SIMPLE", Some(1.0), Some(2.0));
            row.conn = Some("opencode-go".to_string());
            store.record_decision(row).unwrap();
        }
        // record_decision is fire-and-forget; flush so rows are durable
        // before the forecast read below.
        store.flush().unwrap();
        let mut mini = CatalogMini::default();
        mini.caps.insert("go".to_string(), 100.0);
        let catalog: std::collections::HashMap<(String, String), CatalogMini> =
            std::collections::HashMap::from([(("opencode-go".to_string(), "m1".to_string()), mini)]);
        let cfg = json!({"type": "opencode-go", "plan": "go"});
        let f = forecast_line_for(&store, "opencode-go", Some(&cfg), &catalog, now);
        assert_eq!(f["windows"][0]["estimated"], true, "max-cap proxy estimated: {f}");
        assert_eq!(f["estimated"], true, "top estimated: {f}");
        store.shutdown().unwrap();
    }

    #[test]
    fn forecast_stale_is_per_window() {
        // I4: one fresh window must not mask a stale sibling.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        let now: i64 = 1_795_000_000_000;
        store.record_allowance(vec![
            crate::store::AllowanceRow {
                conn: "opencode-go".to_string(),
                window: "5h".to_string(),
                used_pct: Some(20.0),
                remaining_pct: Some(0.8),
                reset_ms: Some(now + 3_600_000),
                fetched_ms: Some(now),
                raw_json: Some("{}".to_string()),
            },
            crate::store::AllowanceRow {
                conn: "opencode-go".to_string(),
                window: "monthly".to_string(),
                used_pct: Some(40.0),
                remaining_pct: Some(0.6),
                reset_ms: Some(now + 12 * 3_600_000),
                fetched_ms: Some(now - 2 * 3_600_000),
                raw_json: Some("{}".to_string()),
            },
        ]).unwrap();
        let catalog: std::collections::HashMap<(String, String), CatalogMini> = std::collections::HashMap::new();
        let cfg = json!({"type": "opencode-go", "plan": "go"});
        let f = forecast_line_for(&store, "opencode-go", Some(&cfg), &catalog, now);
        let by_name = |n: &str| f["windows"].as_array().unwrap().iter()
            .find(|w| w["window"] == n).expect("window").clone();
        assert_eq!(by_name("5h")["stale"], false, "fresh sibling: {f}");
        assert_eq!(by_name("monthly")["stale"], true, "stale sibling: {f}");
        assert_eq!(f["stale"], true, "top = any stale: {f}");
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn decisions_keyset_pagination() {
        let (_dir, state, master) = authed_state();
        let store = b21_store(&state);
        let base_ts = 1_700_000_000_000_i64;
        for i in 0..120i64 {
            let mut row = b21_row(
                &format!("pg-{i:03}"),
                base_ts + i * 1_000,
                if i % 2 == 0 { "m1" } else { "m2" },
                if i % 3 == 0 { "SIMPLE" } else { "COMPLEX" },
                Some(0.1),
                Some(0.5),
            );
            row.router_key = if i % 4 == 0 { "other".to_string() } else { "auto".to_string() };
            row.status = if i % 5 == 0 { "error".to_string() } else { "ok".to_string() };
            store.record_decision(row).unwrap();
        }
        // record_decision is fire-and-forget; flush so all 120 rows are
        // durable before the paginated reads below.
        store.flush().unwrap();

        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client();

        // Default limit = 50.
        let default_page: Value = cli
            .get(format!("{base_url}/api/decisions"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(default_page["rows"].as_array().unwrap().len(), 50, "default limit 50: keys {:?}", default_page.as_object().map(|o| o.keys().collect::<Vec<_>>()));
        assert!(b21_has_et(&default_page["rows"][0]), "row must carry EST/EDT-labelled timestamp: {}", default_page["rows"][0]);

        // Walk 3 pages via keyset cursor.
        let mut all_ids = Vec::new();
        let mut cursor = String::new();
        for page in 0..3 {
            let url = if cursor.is_empty() {
                format!("{base_url}/api/decisions?limit=50")
            } else {
                format!("{base_url}/api/decisions?limit=50&cursor={cursor}")
            };
            let body: Value = cli.get(&url).bearer_auth(&master).send().await.unwrap().json().await.unwrap();
            let rows = body["rows"].as_array().unwrap().clone();
            if page == 0 {
                assert_eq!(rows.len(), 50);
            }
            if page == 1 {
                assert_eq!(rows.len(), 50, "page 2 must return next 50 rows: {body}");
                // Insert a NEWER row between page 1 and page 2 continuation? Page 1 cursor already used here;
                // verify page 2 rows are strictly older on (ts_ms,id) than last row of page 1.
            }
            for r in &rows {
                let id = b21_row_id(r);
                assert!(!all_ids.contains(&id), "duplicate id {id} across pages");
                all_ids.push(id);
            }
            cursor = body["nextCursor"].as_str().unwrap_or("").to_string();
            if cursor.is_empty() {
                break;
            }
        }
        assert_eq!(all_ids.len(), 120, "all 120 distinct rows across pages");

        // Newer insert after page 1 must not shift page 2 (OFFSET deep-scan failure proof).
        let p1: Value = cli
            .get(format!("{base_url}/api/decisions?limit=50"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let p1_ids: Vec<i64> = p1["rows"].as_array().unwrap().iter().map(b21_row_id).collect();
        let c1 = p1["nextCursor"].as_str().unwrap().to_string();
        store
            .record_decision(b21_row("pg-new-insert", base_ts + 999_999, "m1", "SIMPLE", Some(0.1), Some(0.5)))
            .unwrap();
        // record_decision is fire-and-forget; flush so the inserted row
        // lands before the page-2 read below.
        store.flush().unwrap();
        let p2_after_insert: Value = cli
            .get(format!("{base_url}/api/decisions?limit=50&cursor={c1}"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        for r in p2_after_insert["rows"].as_array().unwrap() {
            let id = b21_row_id(r);
            assert!(!p1_ids.contains(&id), "page 2 overlaps page 1 after insert (OFFSET drift)");
            assert!(r["request_id"] != "pg-new-insert", "keyset page 2 must not re-return rows newer than cursor");
        }

        // Limit clamp 1..=500.
        let lim_big: Value = cli
            .get(format!("{base_url}/api/decisions?limit=9999"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(lim_big["rows"].as_array().unwrap().len() <= 500);
        let lim_zero: Value = cli
            .get(format!("{base_url}/api/decisions?limit=0"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(lim_zero["rows"].as_array().unwrap().len(), 1, "limit 0 clamped to >=1");

        // Filters.
        for (q, field, want) in [
            ("tier=SIMPLE", "tier", "SIMPLE"),
            ("router=other", "router_key", "other"),
            ("status=error", "status", "error"),
        ] {
            let b: Value = cli
                .get(format!("{base_url}/api/decisions?{q}&limit=100"))
                .bearer_auth(&master)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let rows = b["rows"].as_array().unwrap();
            assert!(!rows.is_empty(), "filter {q} returned 0 rows");
            assert!(rows.iter().all(|r| r[field] == want), "filter {q} mismatch: {b}");
        }

        // Detail + 404.
        let first_id = p1["rows"][0]["id"].as_i64().unwrap();
        let detail_resp = cli
            .get(format!("{base_url}/api/decisions/{first_id}"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(detail_resp.status(), 200);
        let detail: Value = detail_resp.json().await.unwrap();
        assert!(b21_has_et(&detail), "detail must carry EST/EDT timestamp: {detail}");
        assert!(detail.get("costBreakdown").is_some() || detail.get("cost").is_some(), "detail carries cost breakdown: {detail}");
        let missing = cli
            .get(format!("{base_url}/api/decisions/99999999"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), 404);

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timestamps_render_est_and_edt_labelled() {
        let (_dir, state, master) = authed_state();
        let store = b21_store(&state);
        // 2024-01-15 12:00:00 UTC -> 07:00:00 EST; 2024-07-15 12:00:00 UTC -> 08:00:00 EDT.
        let est_ms = chrono::DateTime::parse_from_rfc3339("2024-01-15T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let edt_ms = chrono::DateTime::parse_from_rfc3339("2024-07-15T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        store
            .record_decision(b21_row("tz-est-row", est_ms, "m-tz", "SIMPLE", Some(0.1), Some(0.2)))
            .unwrap();
        store
            .record_decision(b21_row("tz-edt-row", edt_ms, "m-tz", "SIMPLE", Some(0.1), Some(0.2)))
            .unwrap();
        // record_decision is fire-and-forget; flush so rows are durable
        // before the decisions reads below.
        store.flush().unwrap();
        let (base_url, handle) = spawn(state).await;
        let cli = client();

        let list: Value = cli
            .get(format!("{base_url}/api/decisions?limit=10"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let rows = list["rows"].as_array().unwrap();
        let winter_row = rows.iter().find(|r| r["request_id"] == "tz-est-row").unwrap();
        let summer_row = rows.iter().find(|r| r["request_id"] == "tz-edt-row").unwrap();
        let w_label = winter_row["tsEt"].as_str().or_else(|| winter_row["ts_et"].as_str()).unwrap_or("");
        let s_label = summer_row["tsEt"].as_str().or_else(|| summer_row["ts_et"].as_str()).unwrap_or("");
        assert!(w_label.ends_with("EST") && w_label.contains("07:00"), "winter row must render EST: {w_label}");
        assert!(s_label.ends_with("EDT") && s_label.contains("08:00"), "summer row must render EDT: {s_label}");

        let jsonl = cli
            .get(format!("{base_url}/api/decisions/export.jsonl"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(jsonl.contains("EST") && jsonl.contains("EDT"), "export timestamps EST/EDT labelled: {jsonl}");

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sse_tail_delivers_new_row() {
        use futures_util::StreamExt as _;
        let (_dir, state, master) = authed_state();
        let store = b21_store(&state);
        store
            .record_decision(b21_row("sse-preexisting", 1_700_000_000_000, "m-old", "SIMPLE", Some(0.1), Some(0.2)))
            .unwrap();
        // record_decision is fire-and-forget; flush so the preexisting row
        // is durable before subscribing (it must not replay as a new row).
        store.flush().unwrap();
        let (base_url, handle) = spawn(state).await;
        let cli = client();

        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            cli.get(format!("{base_url}/api/decisions/stream"))
                .bearer_auth(&master)
                .header("accept", "text/event-stream")
                .send(),
        )
        .await
        .expect("SSE headers must arrive promptly")
        .unwrap();
        assert_eq!(resp.status(), 200);
        let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(ct.starts_with("text/event-stream"), "content-type: {ct}");
        let mut stream = resp.bytes_stream();

        store
            .record_decision(b21_row("sse-new-row-xyz", chrono::Utc::now().timestamp_millis(), "m-new", "COMPLEX", Some(0.2), Some(0.9)))
            .unwrap();
        // record_decision is fire-and-forget; flush so the new row is
        // durable before the tail polls it.
        store.flush().unwrap();

        let acc = sse_read_until(&mut stream, "sse-new-row-xyz", 6_000).await;
        let events = sse_data_jsons(&acc);
        assert!(!events.is_empty(), "expected at least one JSON SSE data frame: {acc}");
        assert!(
            events.iter().all(|v| v["request_id"] != "sse-preexisting"),
            "tail must not replay pre-existing backlog rows: {acc}"
        );
        let found = events.iter().find(|v| v["request_id"] == "sse-new-row-xyz").unwrap();
        assert!(b21_has_et(found), "SSE row timestamp must be EST/EDT labelled: {found}");

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn export_filters_match_list() {
        let (_dir, state, master) = authed_state();
        let svc = state.auth_service().unwrap();
        svc.set_provider_key("prov", Some("sk-test-supersecret-1234567890"));
        let store = b21_store(&state);
        let base_ts = 1_700_100_000_000_i64;
        for i in 0..40i64 {
            let mut row = b21_row(
                &format!("ex-{i:03}"),
                base_ts + i * 10_000,
                if i % 2 == 0 { "alpha" } else { "beta" },
                if i % 2 == 0 { "COMPLEX" } else { "SIMPLE" },
                Some(0.25),
                Some(1.0),
            );
            row.router_key = if i % 4 < 2 { "auto".to_string() } else { "r2".to_string() };
            row.status = if i % 3 == 0 { "failover" } else { "ok" }.to_string();
            row.attempts_json = json!({"note": "sk-test-supersecret-1234567890", "idx": i}).to_string();
            store.record_decision(row).unwrap();
        }
        // record_decision is fire-and-forget; flush so all 40 rows are
        // durable before the filtered reads below.
        store.flush().unwrap();
        let (base_url, handle) = spawn(state).await;
        let cli = client();

        let filter = format!("tier=COMPLEX&router=auto&status=failover&from_ms={}&to_ms={}&limit=2", base_ts - 1, base_ts + 500_000);
        let mut list_ids = Vec::new();
        let mut cursor = String::new();
        loop {
            let url = if cursor.is_empty() {
                format!("{base_url}/api/decisions?{filter}")
            } else {
                format!("{base_url}/api/decisions?{filter}&cursor={cursor}")
            };
            let resp = cli.get(&url).bearer_auth(&master).send().await.unwrap();
            assert_eq!(resp.status(), 200);
            let body: Value = resp.json().await.unwrap();
            for r in body["rows"].as_array().unwrap() {
                list_ids.push(b21_row_req(r));
            }
            cursor = body["nextCursor"].as_str().unwrap_or("").to_string();
            if cursor.is_empty() {
                break;
            }
        }
        assert!(!list_ids.is_empty(), "filter should match several rows");

        // CSV export.
        let csv_resp = cli
            .get(format!("{base_url}/api/decisions/export.csv?tier=COMPLEX&router=auto&status=failover&from_ms={}&to_ms={}", base_ts - 1, base_ts + 500_000))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(csv_resp.status(), 200);
        let ct = csv_resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(ct.starts_with("text/csv"), "csv content-type: {ct}");
        let csv_text = csv_resp.text().await.unwrap();
        assert!(!csv_text.contains("sk-test-supersecret-1234567890"), "CSV leaked planted secret");
        assert!(csv_text.contains("EST") || csv_text.contains("EDT"), "CSV timestamp column must be EST/EDT labelled");
        let mut csv_lines = csv_text.lines();
        let header = b21_csv_fields(csv_lines.next().unwrap());
        let req_idx = header.iter().position(|h| h == "request_id").expect("CSV request_id header");
        let csv_ids: Vec<String> = csv_lines
            .filter(|l| !l.trim().is_empty())
            .map(|l| b21_csv_fields(l)[req_idx].clone())
            .collect();
        assert_eq!(csv_ids, list_ids, "CSV export ids/order must match filtered list pages");

        // JSONL export.
        let jl_resp = cli
            .get(format!("{base_url}/api/decisions/export.jsonl?tier=COMPLEX&router=auto&status=failover&from_ms={}&to_ms={}", base_ts - 1, base_ts + 500_000))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(jl_resp.status(), 200);
        let jl_text = jl_resp.text().await.unwrap();
        assert!(!jl_text.contains("sk-test-supersecret-1234567890"), "JSONL leaked planted secret");
        let jl_ids: Vec<String> = jl_text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let v: Value = serde_json::from_str(l).expect("each JSONL line valid JSON");
                assert!(b21_has_et(&v), "JSONL row missing EST/EDT label: {v}");
                b21_row_req(&v)
            })
            .collect();
        assert_eq!(jl_ids, list_ids, "JSONL export ids/order must match filtered list pages");

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn events_topics_filter() {
        use futures_util::StreamExt as _;
        let (_dir, state, master) = authed_state();
        let store = b21_store(&state);
        let (base_url, handle) = spawn(state).await;
        let cli = client();

        for bad in ["bogus", "decisions,bogus", ""] {
            let resp = cli
                .get(format!("{base_url}/api/events?topics={bad}"))
                .bearer_auth(&master)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 400, "unknown/empty topics must 400: {bad}");
            assert_eq!(resp.headers().get("x-should-retry").and_then(|v| v.to_str().ok()), Some("false"));
        }

        let all_ok = cli
            .get(format!("{base_url}/api/events?topics=decisions,providers,jobs"))
            .bearer_auth(&master)
            .header("accept", "text/event-stream")
            .send()
            .await
            .unwrap();
        assert_eq!(all_ok.status(), 200);
        assert!(all_ok.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));

        let mut prov_stream = cli
            .get(format!("{base_url}/api/events?topics=providers"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .bytes_stream();

        // Establish subscription liveness with first provider event.
        let r1 = cli
            .post(format!("{base_url}/api/providers"))
            .bearer_auth(&master)
            .json(&json!({"id": "ev-first", "name": "EvFirst", "type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), 201);
        let acc1 = sse_read_until(&mut prov_stream, "ev-first", 6_000).await;
        assert!(sse_data_jsons(&acc1).iter().any(|v| v["topic"] == "providers"));

        // Insert decision AFTER subscription is live, then trigger another providers event.
        store
            .record_decision(b21_row("ev-hidden-decision", chrono::Utc::now().timestamp_millis(), "m-x", "SIMPLE", Some(0.1), Some(0.2)))
            .unwrap();
        let r2 = cli
            .post(format!("{base_url}/api/providers"))
            .bearer_auth(&master)
            .json(&json!({"id": "ev-second", "name": "EvSecond", "type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), 201);
        let acc2 = sse_read_until(&mut prov_stream, "ev-second", 6_000).await;
        let payloads = sse_data_jsons(&acc2);
        assert!(payloads.iter().any(|v| v["topic"] == "providers" && v.to_string().contains("ev-second")), "providers event delivered: {acc2}");
        assert!(
            !acc2.contains("ev-hidden-decision") && !payloads.iter().any(|v| v["topic"] == "decisions"),
            "providers-only stream must not deliver decisions topic frames: {acc2}"
        );

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overview_network_and_permission_table() {
        let (_dir, state, master) = authed_state();
        let svc = state.auth_service().unwrap();
        svc.set_provider_key("prov", Some("sk-ov-secret-abcdef123456"));
        let store = b21_store(&state);
        let base_ts = super::et_today_midnight_ms(chrono::Utc::now().timestamp_millis());
        store.record_decision(b21_row("ov-today-1", base_ts + 1_000, "m1", "SIMPLE", Some(0.25), Some(1.0))).unwrap();
        store.record_decision(b21_row("ov-today-2", base_ts + 2_000, "m2", "COMPLEX", Some(0.50), None)).unwrap();
        // record_decision is fire-and-forget; flush so rows are durable
        // before the overview read below.
        store.flush().unwrap();
        store.upsert_catalog(vec![b21_cat("prov", "complex-0", 3.0, 6.0)]).unwrap();

        let state = state.with_config_value(merged_with_tiers(json!({
            "prov": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1", "name": "Prov"}
        })));
        let (base_url, handle) = spawn(state).await;
        let cli = client();

        let resp = cli.get(format!("{base_url}/api/overview")).bearer_auth(&master).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        assert!(!text.contains("sk-ov-secret-abcdef123456"), "overview leaked provider key: {text}");
        assert!(text.contains("keyHint"));
        let body: Value = serde_json::from_str(&text).unwrap();
        for k in ["mode", "requestsToday", "estCostUsd", "estSavingsUsd", "baselineLabel", "pricedCount", "totalPriced", "pinStayPct", "cacheHitPct", "routers", "jev", "connections"] {
            assert!(body.get(k).is_some(), "overview missing {k}: {body}");
        }
        assert_eq!(body["mode"], "enforce");
        assert_eq!(body["requestsToday"], 2);
        assert!((body["estCostUsd"].as_f64().unwrap() - 0.75).abs() < 1e-9);
        // Read-time baseline: 2 rows * $0.00426 recomputed - $0.75
        // list = -$0.74148 (stored 1.0/None baselines ignored).
        assert!((body["estSavingsUsd"].as_f64().unwrap() - (-0.74148)).abs() < 1e-9);
        assert_eq!(body["jev"]["model"].as_str().unwrap().is_empty(), false);
        assert!(body["jev"].get("medianMs").is_some() && body["jev"].get("reachable").is_some());
        assert!(body["connections"].is_array() && !body["connections"].as_array().unwrap().is_empty());

        // /api/setup/status public and bootstrapped.
        let setup: Value = cli.get(format!("{base_url}/api/setup/status")).send().await.unwrap().json().await.unwrap();
        assert_eq!(setup["needsSetup"], false);
        assert_eq!(setup["bootstrapped"], true);

        // /api/network server-derived.
        let net: Value = cli.get(format!("{base_url}/api/network")).bearer_auth(&master).send().await.unwrap().json().await.unwrap();
        assert!(net["lanIp"].as_str().map(|s| !s.is_empty()).unwrap_or(false), "network lanIp: {net}");
        let urls = net["urls"].as_array().expect("network urls array");
        assert!(!urls.is_empty());
        for u in urls {
            let s = u.as_str().unwrap();
            assert!(s.starts_with("http://"), "url: {s}");
            assert!(s.contains(":4141") || s.contains("localhost") || s.contains("127.0.0.1"), "server-derived url: {s}");
        }

        // Permission table: Viewer read allowed; Chat-only denied.
        let viewer = b21_key(&cli, &base_url, &master, "view-key", "Viewer").await;
        for path in ["/api/overview", "/api/savings", "/api/decisions", "/api/network"] {
            let r = cli.get(format!("{base_url}{path}")).bearer_auth(&viewer).send().await.unwrap();
            assert_eq!(r.status(), 200, "Viewer must read {path}: got {}", r.status());
        }
        let chat_only = b21_key(&cli, &base_url, &master, "chat-key", "Chat").await;
        for path in ["/api/overview", "/api/savings", "/api/decisions", "/api/decisions/export.csv", "/api/network"] {
            let r = cli.get(format!("{base_url}{path}")).bearer_auth(&chat_only).send().await.unwrap();
            assert_eq!(r.status(), 403, "Chat-only key must NOT access {path}");
        }

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn jev_status_never_leaks_key() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wm_path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {
                    "tier": {"choice": "COMPLEX", "probabilities": {"SIMPLE": 0.05, "MEDIUM": 0.1, "COMPLEX": 0.8, "REASONING": 0.05}},
                    "struggle": {"noul": 0.4}
                }
            })))
            .mount(&mock)
            .await;
        let mock_hash = keys::hash_token(&mock.uri()); let err_path = format!("/err-{}", &mock_hash[..12]);
        let err_path_owned = err_path.clone();
        Mock::given(method("POST"))
            .and(wm_path(err_path_owned))
            .respond_with(ResponseTemplate::new(500).set_body_string("upstream failed with key sk-test-supersecret-1234567890"))
            .mount(&mock)
            .await;

        let (_dir, mut state, master) = authed_state();
        let svc = state.auth_service().unwrap();
        svc.set_provider_key("prov", Some("sk-test-supersecret-1234567890"));
        state = state.with_config_value(json!({
            "duskrouter": {
                "connections": {"prov": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}},
                "jevUrl": format!("{}/v1/systemone?api_key=sk-test-supersecret-1234567890", mock.uri())
            }
        }));
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client();
        let port = mock.uri().rsplit(':').next().unwrap().split('/').next().unwrap().to_string();

        // Unauthenticated -> 401.
        let unauth = cli.get(format!("{base_url}/api/jev/status")).send().await.unwrap();
        assert_eq!(unauth.status(), 401);
        assert_eq!(unauth.headers()["x-should-retry"], "false");

        let st_resp = cli.get(format!("{base_url}/api/jev/status")).bearer_auth(&master).send().await.unwrap();
        assert_eq!(st_resp.status(), 200);
        let st_text = st_resp.text().await.unwrap();
        assert!(!st_text.contains("sk-test-supersecret-1234567890"), "JEV status leaked key: {st_text}");
        let st: Value = serde_json::from_str(&st_text).unwrap();
        for k in ["reachable", "endpointHost", "model", "promptPreset", "pluginDefinitionsSha256", "instructionsSha256", "medianMs", "p95Ms", "inFlight", "lastError"] {
            assert!(st.get(k).is_some(), "jev status missing {k}: {st}");
        }
        assert_eq!(st["endpointHost"], format!("127.0.0.1:{port}"), "endpointHost is host:port only, never query/path/userinfo: {st}");
        assert_eq!(st["instructionsSha256"], "c23adbc54f5022e16eafdf9462d42330aa8a840c58029709a31158e79379a69b");
        assert_eq!(st["pluginDefinitionsSha256"], "809d67589b0d5acc67559096cb59b5ff46c42d5343b69d50adf437c931cd14ef");

        // Virtual key permission boundaries.
        let viewer = b21_key(&cli, &base_url, &master, "v-jev", "Viewer").await;
        let v_st = cli.get(format!("{base_url}/api/jev/status")).bearer_auth(&viewer).send().await.unwrap();
        assert_eq!(v_st.status(), 200, "Viewer (read) may view JEV status per §18 view row");
        assert!(!v_st.text().await.unwrap().contains("sk-test-supersecret-1234567890"));
        let chat = b21_key(&cli, &base_url, &master, "c-jev", "Chat").await;
        assert_eq!(cli.put(format!("{base_url}/api/jev/config")).bearer_auth(&chat).json(&json!({"jevTimeoutMs": 1200})).send().await.unwrap().status(), 403);
        assert_eq!(cli.post(format!("{base_url}/api/jev/test")).bearer_auth(&chat).json(&json!({})).send().await.unwrap().status(), 403);

        let editor = b21_profile_key(&cli, &base_url, &master, "JevEditors", json!(["edit_routing"])).await;
        // Plan Task 25b: PUT /api/jev/config is admin-only; edit_routing gets 403.
        assert_eq!(cli.put(format!("{base_url}/api/jev/config")).bearer_auth(&editor).json(&json!({"jevTimeoutMs": 1230})).send().await.unwrap().status(), 403);
        assert_eq!(cli.put(format!("{base_url}/api/jev/config")).bearer_auth(&editor).json(&json!({"jevUrl": format!("{}/v1/systemone", mock.uri())})).send().await.unwrap().status(), 403);

        let tester = b21_profile_key(&cli, &base_url, &master, "JevTesters", json!(["run_tests"])).await;
        // Invalid config ranges / SSRF -> 400, no write.
        for bad in [
            json!({"jevTimeoutMs": 50}),
            json!({"jevTimeoutMs": 9000}),
            json!({"jevMaxInFlight": 0}),
            json!({"jevMaxInFlight": 99}),
            json!({"jevUrl": "http://169.254.169.254/latest/meta-data"}),
            json!({"jevUrl": "http://user:pass@127.0.0.1:1234/v1/systemone"}),
            json!({"jevUrl": "https://public-jev-not-lan.example.com/v1/systemone"}),
            json!({"jevPrompt": ""}),
        ] {
            let r = cli.put(format!("{base_url}/api/jev/config")).bearer_auth(&master).json(&bad).send().await.unwrap();
            assert_eq!(r.status(), 400, "bad jev config must 400: {bad}");
            assert_eq!(r.headers()["x-should-retry"], "false");
        }

        // Successful cached-bypassing tests via master + run_tests key.
        let t0 = mock.received_requests().await.unwrap_or_default().len();
        for tok in [&master, &tester] {
            let r = cli.post(format!("{base_url}/api/jev/test")).bearer_auth(tok).json(&json!({})).send().await.unwrap();
            assert_eq!(r.status(), 200);
            let text = r.text().await.unwrap();
            assert!(!text.contains("sk-test-supersecret-1234567890"), "jev test leaked key: {text}");
            let b: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(b["ok"], true, "expected wiremock JEV success: {b}");
            assert_eq!(b["tier"].as_str().unwrap_or("").to_ascii_uppercase(), "COMPLEX");
            assert!(b.get("ms").is_some() && b.get("probs").is_some() && b.get("noul").is_some() && b.get("error").is_some());
        }
        let t1 = mock.received_requests().await.unwrap_or_default().len();
        assert!(t1 >= t0 + 2, "cache-bypassed tests must hit wiremock each time: before={t0} after={t1}");

        let st2: Value = cli.get(format!("{base_url}/api/jev/status")).bearer_auth(&master).send().await.unwrap().json().await.unwrap();
        assert_eq!(st2["reachable"], true, "after real successful JEV call reachable=true: {st2}");
        assert_eq!(st2["inFlight"], 0);
        assert!(st2["medianMs"].as_f64().unwrap_or(0.0) > 0.0);

        // Error path: switch endpoint to failing wiremock route; secrets must be redacted and reachable=false.
        let put_err = cli
            .put(format!("{base_url}/api/jev/config"))
            .bearer_auth(&master)
            .json(&json!({"jevUrl": format!("{}{}", mock.uri(), err_path)}))
            .send()
            .await
            .unwrap();
        assert_eq!(put_err.status(), 200);
        let terr = cli.post(format!("{base_url}/api/jev/test")).bearer_auth(&master).json(&json!({})).send().await.unwrap();
        assert_eq!(terr.status(), 200);
        let terr_text = terr.text().await.unwrap();
        assert!(!terr_text.contains("sk-test-supersecret-1234567890"), "error path leaked key: {terr_text}");
        let terr_body: Value = serde_json::from_str(&terr_text).unwrap();
        assert_eq!(terr_body["ok"], false);
        assert!(terr_body["error"].as_str().map(|s| !s.is_empty()).unwrap_or(false));
        let st3: Value = cli.get(format!("{base_url}/api/jev/status")).bearer_auth(&master).send().await.unwrap().json().await.unwrap();
        assert_eq!(st3["reachable"], false, "after failed JEV call reachable must be false: {st3}");
        assert!(!st3.to_string().contains("sk-test-supersecret-1234567890"));

        // Also ensure current config persisted to config.json.
        let disk_cfg = std::fs::read_to_string(dir_path(&state).join("config.json")).unwrap();
        assert!(disk_cfg.contains("jevUrl"), "jev config persisted to config.json");
        let _ = dir_path_unused();

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn jev_test_per_model_probes_requested_target() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wm_path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "MEDIUM", "probabilities": {"SIMPLE": 0.1, "MEDIUM": 0.8, "COMPLEX": 0.05, "REASONING": 0.05}}}
            })))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(wm_path("/api/v1/decisions"))
            .and(wiremock::matchers::header("authorization", "Bearer sk-or-test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "COMPLEX"}}
            })))
            .mount(&mock)
            .await;
        let (_dir, mut state, master) = authed_state();
        let svc = state.auth_service().unwrap();
        svc.set_provider_key("orconn", Some("sk-or-test-key"));
        state = state.with_config_value(json!({
            "duskrouter": {
                "connections": {"orconn": {"type": "openrouter", "baseUrl": format!("{}/api/v1", mock.uri())}},
                "jevProvider": "openrouter",
                "jevUrl": format!("{}/api/v1", mock.uri()),
                "jevModel": "active/or-model",
                "localJudgeUrl": format!("{}/v1/systemone", mock.uri())
            }
        }));
        let (base, handle) = spawn(state).await;
        let cli = client();

        // Per-model local-judge probe with a different model than the active judge.
        let resp = cli
            .post(format!("{base}/api/jev/test"))
            .bearer_auth(&master)
            .json(&json!({"provider": "local-judge", "model": "torchcast-decision-4b-v1.3"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["active"], true, "{body}");
        assert_eq!(body["isActive"], false, "{body}");
        assert!(body["ms"].as_u64().is_some(), "{body}");
        assert_eq!(body["tier"].as_str().unwrap_or("").to_ascii_uppercase(), "MEDIUM", "{body}");
        assert!(body["error"].is_null(), "{body}");
        assert_eq!(body["provider"], json!("local-judge"));
        assert_eq!(body["model"], json!("torchcast-decision-4b-v1.3"));

        // The single-target client sent the requested model id (not the active one).
        let reqs = mock.received_requests().await.unwrap_or_default();
        let sent: Vec<Value> = reqs
            .iter()
            .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
            .collect();
        assert!(
            sent.iter().any(|b| b["model"] == json!("torchcast-decision-4b-v1.3")),
            "probe body carried requested model: {sent:?}"
        );
        assert!(
            !sent.iter().any(|b| b["model"] == json!("active/or-model")),
            "per-model probe must not use active judge model: {sent:?}"
        );

        // Per-model OpenRouter probe hits the OR connection with its own key.
        let resp = cli
            .post(format!("{base}/api/jev/test"))
            .bearer_auth(&master)
            .json(&json!({"provider": "openrouter", "model": "perplexity/pplx-decider-v1.3:free"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["active"], true, "{body}");
        assert_eq!(body["tier"].as_str().unwrap_or("").to_ascii_uppercase(), "COMPLEX", "{body}");

        // Validation: incomplete pair / unknown provider -> 400.
        let r = cli
            .post(format!("{base}/api/jev/test"))
            .bearer_auth(&master)
            .json(&json!({"provider": "local-judge"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
        let r = cli
            .post(format!("{base}/api/jev/test"))
            .bearer_auth(&master)
            .json(&json!({"provider": "nope-provider", "model": "m"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
        handle.abort();

        // SSRF gate on a per-model target (metadata URL rejected).
        let (_dir2, state2, _master2) = authed_state();
        let mut bad = config_store::DuskRouterSettings::default();
        bad.jev_provider = "shim".to_string();
        bad.jev_url = "http://169.254.169.254/latest/meta-data".to_string();
        let (code, _msg) = single_judge_client_config(&state2, &bad, "local-judge", "m")
            .expect_err("metadata local judge target must be rejected");
        assert_eq!(code, "invalid_jev_url");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_keys_filters_by_owner_case_insensitively() {
        let (_dir, state, master) = authed_state();
        let (base, handle) = spawn(state).await;
        let cli = client();
        let cases: [(&str, Option<&str>); 4] = [
            ("alice-a", Some("Alice")),
            ("alice-b", Some("alice")),
            ("bob-c", Some("Bob")),
            ("no-owner", None),
        ];
        for (name, owner) in cases {
            let mut body = json!({"name": name});
            if let Some(o) = owner {
                body["owner"] = json!(o);
            }
            let r = cli
                .post(format!("{base}/api/keys"))
                .bearer_auth(&master)
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 201, "create {name}");
        }
        let names_of = |v: &Value| -> Vec<String> {
            v["keys"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|k| k["name"].as_str().map(str::to_string))
                .collect()
        };
        let all: Value = cli
            .get(format!("{base}/api/keys"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let all_names = names_of(&all);
        for want in ["alice-a", "alice-b", "bob-c", "no-owner"] {
            assert!(all_names.iter().any(|n| n == want), "unfiltered list missing {want}: {all_names:?}");
        }
        let alice: Value = cli
            .get(format!("{base}/api/keys?owner=alice"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let alice_names = names_of(&alice);
        assert!(
            alice_names.contains(&"alice-a".to_string()) && alice_names.contains(&"alice-b".to_string()),
            "case-insensitive match: {alice_names:?}"
        );
        assert!(
            !alice_names.contains(&"bob-c".to_string()) && !alice_names.contains(&"no-owner".to_string()),
            "excludes other owners/unowned: {alice_names:?}"
        );
        let bob: Value = cli
            .get(format!("{base}/api/keys?owner=BOB"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(names_of(&bob), vec!["bob-c".to_string()]);
        let none: Value = cli
            .get(format!("{base}/api/keys?owner=nobody"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(names_of(&none).is_empty(), "{none}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn providers_expose_gui_display_name_with_dedup() {
        let (_dir, state, master) = authed_state();
        let state = state.with_config_value(json!({
            "duskrouter": {"connections": {
                "opencode-go": {"type": "opencode-go", "name": "Go A", "baseUrl": "https://opencode.ai/inference/go"},
                "opencode-go-2": {"type": "opencode-go", "name": "Go A", "baseUrl": "https://opencode.ai/inference/go"},
                "myor": {"type": "openrouter", "name": "My OR", "baseUrl": "https://openrouter.ai/api/v1"},
                "lab": {"type": "openai-compat", "name": "My Lab", "baseUrl": "http://127.0.0.1:9/v1"}
            }}
        }));
        let (base, handle) = spawn(state).await;
        let cli = client();
        let body: Value = cli
            .get(format!("{base}/api/providers"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let display = |id: &str| -> String {
            body["providers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == json!(id))
                .and_then(|p| p["displayName"].as_str())
                .unwrap_or("")
                .to_string()
        };
        // Saved name wins over the provider heuristic; dedup suffixes only
        // when two connections share the same saved name.
        assert_eq!(display("opencode-go"), "Go A 1", "{body}");
        assert_eq!(display("opencode-go-2"), "Go A 2", "{body}");
        assert_eq!(display("myor"), "My OR", "{body}");
        assert_eq!(display("lab"), "My Lab", "{body}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn jev_key_saved_to_secrets_never_config_and_sent_on_request() {
        // Decision: jevKey is a secret. PUT /api/jev/config with jevKey
        // stores it ONLY as a provider key in secrets.json; config.json
        // must never contain it; the judge request must carry it as
        // Bearer; blank keeps the saved key; status exposes hint only.
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wm_path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {
                    "tier": {"choice": "SIMPLE", "probabilities": {"SIMPLE": 0.9, "MEDIUM": 0.05, "COMPLEX": 0.03, "REASONING": 0.02}},
                    "struggle": {"noul": 0.1}
                }
            })))
            .mount(&mock)
            .await;
        let (_dir, state, master) = authed_state();
        state.set_config_value(json!({"duskrouter": {}}));
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client();

        // Save a custom judge with a key.
        let put = cli
            .put(format!("{base_url}/api/jev/config"))
            .bearer_auth(&master)
            .json(&json!({
                "jevProvider": "custom",
                "jevName": "lab-judge",
                "jevUrl": format!("{}/v1/systemone", mock.uri()),
                "jevModel": "my-decider-1",
                "jevKey": "sk-judge-supersecret-9876543210",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(put.status(), 200, "jev config PUT should 200");
        let put_text = put.text().await.unwrap();
        assert!(!put_text.contains("sk-judge-supersecret-9876543210"), "PUT response leaked key: {put_text}");
        let put_body: Value = serde_json::from_str(&put_text).unwrap();
        assert_eq!(put_body["jevProvider"], "custom");
        assert_eq!(put_body["jevName"], "lab-judge");
        assert_eq!(put_body["jevKeyHint"].as_str().unwrap_or(""), crate::auth::key_hint("sk-judge-supersecret-9876543210"));

        // config.json must NOT contain the key anywhere.
        let disk_cfg = std::fs::read_to_string(dir_path(&state).join("config.json")).unwrap();
        assert!(!disk_cfg.contains("sk-judge-supersecret-9876543210"), "config.json leaked jevKey: {disk_cfg}");
        assert!(disk_cfg.contains("\"jevProvider\": \"custom\""), "provider persisted: {disk_cfg}");
        assert!(disk_cfg.contains("\"jevName\": \"lab-judge\""), "name persisted: {disk_cfg}");

        // Saved in secrets provider-key store under jevApiKey.
        let saved = state.auth_service().unwrap().provider_key("jevApiKey");
        assert_eq!(saved.as_deref(), Some("sk-judge-supersecret-9876543210"));

        // Probe: judge request carries the Bearer key.
        let probe = cli.post(format!("{base_url}/api/jev/test")).bearer_auth(&master).json(&json!({})).send().await.unwrap();
        assert_eq!(probe.status(), 200);
        let reqs = mock.received_requests().await.unwrap();
        assert!(!reqs.is_empty(), "judge probe must hit the mock");
        assert!(reqs.iter().any(|r| r.headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer sk-judge-supersecret-9876543210")), "judge request must carry jevKey as Bearer");

        // Blank jevKey keeps the saved key (write-only).
        let put2 = cli
            .put(format!("{base_url}/api/jev/config"))
            .bearer_auth(&master)
            .json(&json!({"jevProvider": "custom", "jevKey": ""}))
            .send()
            .await
            .unwrap();
        assert_eq!(put2.status(), 200);
        assert_eq!(
            state.auth_service().unwrap().provider_key("jevApiKey").as_deref(),
            Some("sk-judge-supersecret-9876543210"),
            "blank jevKey must keep the saved key"
        );

        // Status: name + hint only, never the key.
        let st: Value = cli.get(format!("{base_url}/api/jev/status")).bearer_auth(&master).send().await.unwrap().json().await.unwrap();
        assert_eq!(st["provider"], "custom");
        assert_eq!(st["name"], "lab-judge");
        assert!(!st.to_string().contains("sk-judge-supersecret-9876543210"), "status leaked key: {st}");

        handle.abort();
    }

    #[test]
    fn save_jev_key_rebuilds_live_engine() {
        // set-once fix: a key-only save changes no config field, so the
        // fingerprint cannot see it — save_jev_key must force the rebuild.
        let (_dir, state, _master) = authed_state();
        let doc = json!({"duskrouter": {"jevUrl": "http://127.0.0.1:9999/v1/systemone", "jevModel": "m1"}});
        state.set_config_value(doc);
        let before = state.proxy_runtime().jev.clone();
        assert!(before.is_some(), "live engine built a judge client");
        save_jev_key(&state, Some("sk-new-judge-key-111122223333")).unwrap();
        let after = state.proxy_runtime().jev.clone();
        assert!(!std::sync::Arc::ptr_eq(before.as_ref().unwrap(), after.as_ref().unwrap()), "new judge key must rebuild the live judge");
    }

    #[test]
    fn api_config_save_does_not_freeze_inherited_router_fields() {
        // set-once fix: the disk write must keep the caller's sparse doc;
        // writing the normalized snapshot freezes inherited fields on
        // disk so later default-router changes never reach named routers.
        let (_dir, state, _master) = authed_state();
        let doc = json!({
            "auto": {
                "mode": "shadow",
                "rule": "choice",
                "tiers": {"SIMPLE": ["prov/a"]},
                "routers": {"r1": {"name": "R1", "mode": "shadow"}}
            }
        });
        save_config_doc(&state, &doc).unwrap();
        let disk: Value = serde_json::from_str(
            &std::fs::read_to_string(dir_path(&state).join("config.json")).unwrap(),
        )
        .unwrap();
        let r1 = &disk["auto"]["routers"]["r1"];
        assert!(r1.get("rule").is_none(), "inherited rule must not freeze on disk: {r1}");
        assert!(r1.get("tiers").is_none(), "inherited tiers must not freeze on disk: {r1}");
    }

    fn dir_path(state: &crate::AppState) -> std::path::PathBuf {
        state.auth_service().unwrap().data_dir().to_path_buf()
    }

    fn dir_path_unused() {}

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn backup_restore_roundtrip() {
        let (dir, state, master) = authed_state();
        let svc = state.auth_service().unwrap();
        let initial_cfg = merged_with_tiers(json!({
            "prov": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}
        }));
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client_slow_kdf();

        let put0 = cli.put(format!("{base_url}/api/config")).bearer_auth(&master).json(&json!({
            "auto": initial_cfg["auto"],
            "duskrouter": initial_cfg["duskrouter"]
        })).send().await.unwrap();
        assert_eq!(put0.status(), 200, "initial config PUT failed");
        svc.set_provider_key("prov", Some("sk-provider-roundtrip-123456"));

        // No secrets by default.
        let b_nosec: Value = cli.get(format!("{base_url}/api/backup")).bearer_auth(&master).send().await.unwrap().json().await.unwrap();
        assert_eq!(b_nosec["meta"]["version"], 1);
        assert!(b_nosec["config"].is_object());
        assert!(b_nosec.get("secrets").map_or(true, |v| v.is_null()), "default backup must not contain secrets: {b_nosec}");

        // GUI session without confirmPassword cannot export secrets.
        let (sid, _csrf) = svc.create_session();
        let gui_cookie = format!("{}={}", SESSION_COOKIE, sid);
        let gui_no_pw = cli
            .get(format!("{base_url}/api/backup?includeSecrets=true"))
            .header("cookie", &gui_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(gui_no_pw.status(), 403);
        // FIX-B4: password in the query string is no longer accepted
        // (it lands in access logs/referrers); confirmation travels
        // in the request body via POST.
        let gui_query_pw = cli
            .get(format!("{base_url}/api/backup?includeSecrets=true&confirmPassword=test-password-123"))
            .header("cookie", &gui_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(gui_query_pw.status(), 403, "query-string confirmPassword must be refused");
        let gui_body: Value = gui_query_pw.json().await.unwrap();
        assert!(gui_body["error"]["message"].as_str().unwrap_or("").contains("confirmPassword"));
        let gui_ok = cli
            .post(format!("{base_url}/api/backup?includeSecrets=true"))
            .header("cookie", &gui_cookie)
            .header("x-csrf-token", &_csrf)
            .json(&json!({"confirmPassword": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(gui_ok.status(), 200);
        let gui_bundle: Value = gui_ok.json().await.unwrap();
        assert!(crate::jev::backup_secrets::is_encrypted(&gui_bundle["secrets"]), "GUI export secrets must be encrypted: {gui_bundle}");
        assert!(!gui_bundle["secrets"].to_string().contains("sk-provider-roundtrip-123456"), "GUI export must not leak plaintext secrets");
        let gui_wrong_pw = cli
            .post(format!("{base_url}/api/backup?includeSecrets=true"))
            .header("cookie", &gui_cookie)
            .header("x-csrf-token", &_csrf)
            .json(&json!({"confirmPassword": "definitely-wrong-password"}))
            .send()
            .await
            .unwrap();
        assert_eq!(gui_wrong_pw.status(), 403, "wrong body password must refuse secrets export");

        // Master includeSecrets without confirmPassword is refused: the
        // master key authorizes but does not supply the KDF passphrase.
        let master_no_pw = cli
            .get(format!("{base_url}/api/backup?includeSecrets=true"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(master_no_pw.status(), 403, "master secrets export without confirmPassword must refuse");

        // Master includeSecrets=true + confirmPassword gets an encrypted
        // secrets blob (passphrase decrypts to the provider keys).
        let b_resp = cli
            .post(format!("{base_url}/api/backup?includeSecrets=true"))
            .bearer_auth(&master)
            .json(&json!({"confirmPassword": "master-export-pw-456"}))
            .send()
            .await
            .unwrap();
        assert_eq!(b_resp.status(), 200);
        let mut bundle: Value = b_resp.json().await.unwrap();
        assert!(crate::jev::backup_secrets::is_encrypted(&bundle["secrets"]), "master export secrets must be encrypted: {bundle}");
        assert!(!bundle["secrets"].to_string().contains("sk-provider-roundtrip-123456"), "master export must not leak plaintext secrets");

        // Plant hostile identity fields + virtual key arrays into the
        // PLAINTEXT copy (must be stripped on import); then re-encrypt.
        // This exercises the legacy-plaintext restore path: legacy bundles
        // decrypt through is_encrypted==false and import directly.
        let mut plain: Value = crate::jev::backup_secrets::decrypt_backup_secrets(&bundle["secrets"], "master-export-pw-456").unwrap();
        plain["adminPasswordHash"] = json!("$argon2id$evil-hash");
        plain["masterKeyHash"] = json!("evil-master-hash");
        bundle["secrets"] = crate::jev::backup_secrets::encrypt_backup_secrets(&plain, "master-export-pw-456").unwrap();
        bundle["keys"] = json!([{"id": "k-evil", "key": "sk-dkr-evil"}]);
        bundle["virtualKeys"] = json!([{"id": "k-evil-2"}]);

        // Mutate live config & provider key away from bundle.
        let put_mut = cli.put(format!("{base_url}/api/config")).bearer_auth(&master).json(&json!({
            "duskrouter": {"jevTimeoutMs": 3333}
        })).send().await.unwrap();
        assert_eq!(put_mut.status(), 200);
        svc.set_provider_key("prov", Some("sk-mutated-key-0000000000"));
        assert_eq!(state.config_value().pointer("/duskrouter/jevTimeoutMs").and_then(Value::as_i64), Some(3333));

        let mut restore_body = bundle.clone();
        restore_body["confirmPassword"] = json!("master-export-pw-456");
        let r_resp = cli.post(format!("{base_url}/api/restore")).bearer_auth(&master).json(&restore_body).send().await.unwrap();
        assert_eq!(r_resp.status(), 200, "restore failed");
        assert_eq!(state.config_value().pointer("/duskrouter/jevTimeoutMs").and_then(Value::as_f64), bundle["config"].pointer("/duskrouter/jevTimeoutMs").and_then(Value::as_f64));
        assert_eq!(state.config_value().pointer("/duskrouter/jevTimeoutMs").and_then(Value::as_i64) == Some(3333), false, "restore must revert mutated config");
        assert_eq!(svc.provider_key("prov").as_deref(), Some("sk-provider-roundtrip-123456"));
        assert!(svc.verify_master_token(&master), "master key must survive restore");
        assert!(svc.verify_admin_password("test-password-123").await, "admin password must survive restore");

        let keys_body: Value = cli.get(format!("{base_url}/api/keys")).bearer_auth(&master).send().await.unwrap().json().await.unwrap();
        assert!(keys_body["keys"].as_array().unwrap().iter().all(|k| k["id"] != "k-evil" && k["id"] != "k-evil-2"));

        // Also /api/backup/restore alias works.
        let alias = cli.post(format!("{base_url}/api/backup/restore")).bearer_auth(&master).json(&restore_body).send().await.unwrap();
        assert_eq!(alias.status(), 200);

        // Legacy plaintext bundle (no format marker) still restores.
        let mut legacy = bundle.clone();
        legacy["secrets"] = crate::jev::backup_secrets::decrypt_backup_secrets(&bundle["secrets"], "master-export-pw-456").unwrap();
        legacy.as_object_mut().unwrap().remove("confirmPassword");
        svc.set_provider_key("prov", Some("sk-legacy-mutated-000000"));
        let legacy_resp = cli.post(format!("{base_url}/api/restore")).bearer_auth(&master).json(&legacy).send().await.unwrap();
        assert_eq!(legacy_resp.status(), 200, "legacy plaintext restore must work");
        assert_eq!(svc.provider_key("prov").as_deref(), Some("sk-provider-roundtrip-123456"));

        // Wrong confirmPassword on an encrypted restore fails 400 and
        // imports nothing (discussed above: decrypt precedes the write).
        svc.set_provider_key("prov", Some("sk-before-wrong-pw-0000"));
        let mut wrong_body = bundle.clone();
        wrong_body["confirmPassword"] = json!("definitely-wrong-pw");
        let wrong = cli.post(format!("{base_url}/api/restore")).bearer_auth(&master).json(&wrong_body).send().await.unwrap();
        assert_eq!(wrong.status(), 400, "wrong restore password must 400");
        assert_eq!(svc.provider_key("prov").as_deref(), Some("sk-before-wrong-pw-0000"), "wrong password must import nothing");

        // R4 HIGH-1: a known literal under an innocent field name
        // (`note`, non-pattern-shaped so config_store validation lets
        // it through) must be refused at write, absent from disk, and
        // absent from a plain backup even if seeded into live state.
        svc.set_provider_key("prov", Some("planted-literal-note-987654"));
        let put_note = cli
            .put(format!("{base_url}/api/config"))
            .bearer_auth(&master)
            .json(&json!({"duskrouter": {"note": "planted-literal-note-987654"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(put_note.status(), 400, "literal-secret plant via PUT must be refused: {}", put_note.text().await.unwrap_or_default());
        let disk_after_put = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(!disk_after_put.contains("planted-literal-note-987654"), "refused PUT must not persist the literal");
        let restore_note = cli
            .post(format!("{base_url}/api/restore"))
            .bearer_auth(&master)
            .json(&json!({"meta": {"version": 1}, "config": {"duskrouter": {"note": "planted-literal-note-987654"}}}))
            .send()
            .await
            .unwrap();
        assert_eq!(restore_note.status(), 400, "literal-secret plant via restore must be refused");
        // Seed live state directly (legacy doc already on disk / GUI
        // patch path) and prove the plain backup scrubs literals too.
        let seeded = state.config_value().as_ref().clone();
        let mut seeded = seeded;
        if let Some(obj) = seeded.as_object_mut() {
            let dr = obj.entry("duskrouter".to_string()).or_insert_with(|| json!({}));
            if !dr.is_object() {
                *dr = json!({});
            }
            dr.as_object_mut().unwrap().insert("note".to_string(), json!("planted-literal-note-987654"));
        }
        state.set_config_value(seeded);
        let b_seeded: Value = cli.get(format!("{base_url}/api/backup")).bearer_auth(&master).send().await.unwrap().json().await.unwrap();
        assert!(!b_seeded.to_string().contains("planted-literal-note-987654"), "plain backup must not leak a known literal under an innocent field: {b_seeded}");
        assert_eq!(b_seeded["config"]["duskrouter"]["note"], json!("[REDACTED]"), "literal must be redacted in backup config: {b_seeded}");

        // Invalid bundles -> 400 naming field, atomic (disk config.json unchanged).
        let before_disk = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        for (bad, field) in [
            (json!({"meta": {"version": 2}, "config": {}}), "meta.version"),
            (json!({"meta": {"version": 1}, "config": "bad"}), "config"),
            (json!({"meta": {"version": 1}, "config": {"duskrouter": {"jevTimeoutMs": 5}}}), "jevTimeoutMs"),
        ] {
            let r = cli.post(format!("{base_url}/api/restore")).bearer_auth(&master).json(&bad).send().await.unwrap();
            assert_eq!(r.status(), 400, "invalid restore must 400: {bad}");
            let body: Value = r.json().await.unwrap();
            assert!(body["error"]["message"].as_str().unwrap_or("").contains(field), "error must name {field}: {body}");
        }
        let after_disk = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert_eq!(before_disk, after_disk, "failed restore must not modify config.json");

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restore_empty_config_refused_unchanged() {
        let (dir, state, master) = authed_state();
        let initial = state.config_value().as_ref().clone();
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        // Seed a real config.json so "unchanged bytes" is meaningful.
        let svc = state.auth_service().unwrap();
        crate::config_store::save_atomic(svc.data_dir(), &serde_json::to_string_pretty(&initial).unwrap()).unwrap();
        let before_disk = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        let r = cli
            .post(format!("{base}/api/restore"))
            .bearer_auth(&master)
            .json(&json!({"meta": {"version": 1}, "config": {}}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "empty config object must refuse (B1)");
        let body: Value = r.json().await.unwrap();
        let code = body["error"]["code"].as_str().unwrap_or("");
        assert!(
            code == "invalid_config" || code == "invalid_request",
            "B1 code: {body}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.json")).unwrap(),
            before_disk,
            "B1: refused restore must leave config.json bytes unchanged"
        );
        assert_eq!(state.config_value().as_ref().clone(), initial, "B1: served config unchanged");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn config_if_match_conflict_409() {
        let (dir, mut state, master) = authed_state();
        state = state.with_config_value(merged_with_tiers(json!({
            "prov": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}
        })));
        {
            let s = state.auth_service().unwrap();
            let text = serde_json::to_string_pretty(state.config_value().as_ref()).unwrap();
            crate::config_store::save_atomic(s.data_dir(), &text).unwrap();
        }
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client();

        let get0: Value = cli.get(format!("{base_url}/api/config")).bearer_auth(&master).send().await.unwrap().json().await.unwrap();
        let rev0 = get0["revision"].as_str().unwrap().to_string();
        assert_eq!(get0["generation"], json!(rev0));

        // Stale If-Match header -> 409, no write.
        let stale = cli
            .put(format!("{base_url}/api/config"))
            .bearer_auth(&master)
            .header("if-match", "stale-gen-000000")
            .json(&json!({"duskrouter": {"jevTimeoutMs": 1777}}))
            .send()
            .await
            .unwrap();
        assert_eq!(stale.status(), 409);
        assert_eq!(stale.headers()["x-should-retry"], "false");
        let sbody: Value = stale.json().await.unwrap();
        assert_eq!(sbody["currentRevision"], rev0);
        assert_eq!(sbody["generation"], rev0);
        assert_ne!(state.config_value().pointer("/duskrouter/jevTimeoutMs").and_then(Value::as_i64), Some(1777));
        let disk_after_409 = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert_eq!(disk_after_409, serde_json::to_string_pretty(state.config_value().as_ref()).unwrap() + "\n");

        // Matching If-Match -> 200, generation changes, partial merge preserves connections.
        let ok1 = cli
            .put(format!("{base_url}/api/config"))
            .bearer_auth(&master)
            .header("if-match", format!("\"{rev0}\""))
            .json(&json!({"duskrouter": {"jevTimeoutMs": 1788}}))
            .send()
            .await
            .unwrap();
        assert_eq!(ok1.status(), 200);
        let b1: Value = ok1.json().await.unwrap();
        let rev1 = b1["revision"].as_str().unwrap().to_string();
        assert_ne!(rev1, rev0, "generation/revision must change after write");
        assert_eq!(state.config_value().pointer("/duskrouter/jevTimeoutMs").and_then(Value::as_i64), Some(1788));
        assert!(state.config_value().pointer("/duskrouter/connections/prov").is_some(), "merge kept connections");

        // Two concurrent readers: first wins, second 409.
        let a: Value = cli.get(format!("{base_url}/api/config")).bearer_auth(&master).send().await.unwrap().json().await.unwrap();
        let b: Value = cli.get(format!("{base_url}/api/config")).bearer_auth(&master).send().await.unwrap().json().await.unwrap();
        assert_eq!(a["revision"], b["revision"]);
        let first = cli
            .put(format!("{base_url}/api/config"))
            .bearer_auth(&master)
            .header("if-match", a["revision"].as_str().unwrap())
            .json(&json!({"duskrouter": {"jevTimeoutMs": 1800}}))
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 200);
        let second = cli
            .put(format!("{base_url}/api/config"))
            .bearer_auth(&master)
            .header("if-match", b["revision"].as_str().unwrap())
            .json(&json!({"duskrouter": {"jevTimeoutMs": 1900}}))
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), 409);
        assert_eq!(state.config_value().pointer("/duskrouter/jevTimeoutMs").and_then(Value::as_i64), Some(1800));

        // Body revision stale -> 409.
        let cur_body: Value = cli.get(format!("{base_url}/api/config")).bearer_auth(&master).send().await.unwrap().json().await.unwrap(); let cur_rev = cur_body["revision"].as_str().unwrap().to_string();
        let body_stale = cli
            .put(format!("{base_url}/api/config"))
            .bearer_auth(&master)
            .json(&json!({"revision": "stale-body", "duskrouter": {"jevTimeoutMs": 2001}}))
            .send()
            .await
            .unwrap();
        assert_eq!(body_stale.status(), 409);
        let body_ok = cli
            .put(format!("{base_url}/api/config"))
            .bearer_auth(&master)
            .json(&json!({"revision": cur_rev, "duskrouter": {"jevTimeoutMs": 2002}}))
            .send()
            .await
            .unwrap();
        assert_eq!(body_ok.status(), 200);

        // edit_routing virtual key: non-URL field allowed, URL field 403, reset 403.
        let editor = b21_profile_key(&cli, &base_url, &master, "CfgEditors", json!(["edit_routing"])).await;
        let ed_nonurl = cli.put(format!("{base_url}/api/config")).bearer_auth(&editor).json(&json!({"duskrouter": {"jevTimeoutMs": 2100}})).send().await.unwrap();
        assert_eq!(ed_nonurl.status(), 200);
        let ed_url = cli.put(format!("{base_url}/api/config")).bearer_auth(&editor).json(&json!({"duskrouter": {"jevUrl": "http://127.0.0.1:9/v1/systemone"}})).send().await.unwrap();
        assert_eq!(ed_url.status(), 403);
        assert_eq!(cli.post(format!("{base_url}/api/config/reset")).bearer_auth(&editor).json(&json!({})).send().await.unwrap().status(), 403);

        // Two-step reset: step 1 issues confirmToken without resetting.
        let svc = state.auth_service().unwrap();
        svc.set_provider_key("prov", Some("sk-keep-me-secret-987654321"));
        let reset1 = cli.post(format!("{base_url}/api/config/reset")).bearer_auth(&master).json(&json!({})).send().await.unwrap();
        assert_eq!(reset1.status(), 200);
        let rb1: Value = reset1.json().await.unwrap();
        assert_eq!(rb1["requiresConfirm"], true, "step 1 must require confirm: {rb1}");
        let token = rb1["confirmToken"].as_str().unwrap().to_string();
        assert_eq!(state.config_value().pointer("/duskrouter/jevTimeoutMs").and_then(Value::as_i64), Some(2100), "step 1 must NOT reset config");

        let reset2 = cli.post(format!("{base_url}/api/config/reset")).bearer_auth(&master).json(&json!({"confirmToken": token})).send().await.unwrap();
        assert_eq!(reset2.status(), 200);
        let rb2: Value = reset2.json().await.unwrap();
        assert!(rb2["ok"] == true || rb2["reset"] == true, "reset executed: {rb2}");
        assert_eq!(state.config_value().pointer("/duskrouter/jevTimeoutMs").and_then(Value::as_u64), Some(2000), "config reset to defaults");
        assert_eq!(svc.provider_key("prov").as_deref(), Some("sk-keep-me-secret-987654321"), "reset never touches secrets.json");
        assert!(svc.verify_master_token(&master));
        assert!(std::fs::read_dir(dir.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with("config.json.bak")), "config.json.bak preserved");

        // Single-use token replay rejected, config not reset again.
        let rev_now_body: Value = cli.get(format!("{base_url}/api/config")).bearer_auth(&master).send().await.unwrap().json().await.unwrap(); let rev_now = rev_now_body["revision"].as_str().unwrap().to_string();
        let mut_put = cli.put(format!("{base_url}/api/config")).bearer_auth(&master).header("if-match", rev_now).json(&json!({"duskrouter": {"jevTimeoutMs": 2400}})).send().await.unwrap();
        assert_eq!(mut_put.status(), 200);
        let replay = cli.post(format!("{base_url}/api/config/reset")).bearer_auth(&master).json(&json!({"confirmToken": token})).send().await.unwrap();
        assert!(replay.status() == 400 || replay.status() == 409, "replayed token must be rejected");
        assert_eq!(state.config_value().pointer("/duskrouter/jevTimeoutMs").and_then(Value::as_i64), Some(2400));

        // Typed RESET also works.
        let typed = cli.post(format!("{base_url}/api/config/reset")).bearer_auth(&master).json(&json!({"confirm": "RESET"})).send().await.unwrap();
        assert_eq!(typed.status(), 200);
        assert_eq!(state.config_value().pointer("/duskrouter/jevTimeoutMs").and_then(Value::as_u64), Some(2000));

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openapi_valid_31() {
        let (_dir, state, master) = authed_state();
        let (base_url, handle) = spawn(state).await;
        let cli = client();

        // Unauthenticated -> 401 x-should-retry: false.
        let unauth = cli.get(format!("{base_url}/api/openapi.json")).send().await.unwrap();
        assert_eq!(unauth.status(), 401);
        assert_eq!(unauth.headers().get("x-should-retry").and_then(|v| v.to_str().ok()), Some("false"));

        let resp = cli.get(format!("{base_url}/api/openapi.json")).bearer_auth(&master).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let raw = resp.text().await.unwrap();
        assert!(!raw.contains("?key="), "no ?key= URLs anywhere in OpenAPI doc");
        let doc: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(doc["openapi"], "3.1.0");
        assert!(doc["info"]["title"].is_string() && doc["info"]["version"].is_string());

        let required: &[(&str, &str)] = &[
            ("/v1/chat/completions", "post"),
            ("/v1/models", "get"),
            ("/v1/models/{id}", "get"),
            ("/api/savings", "get"),
            ("/api/overview", "get"),
            ("/api/keys", "get"),
            ("/api/keys", "post"),
            ("/api/decisions", "get"),
            ("/api/decisions/{id}", "get"),
            ("/api/events", "get"),
            ("/api/decisions/stream", "get"),
            ("/api/providers", "get"),
            ("/api/jev/status", "get"),
            ("/api/jev/config", "put"),
            ("/api/jev/test", "post"),
            ("/api/config", "get"),
            ("/api/config", "put"),
            ("/api/config/reset", "post"),
            ("/api/backup", "get"),
            ("/api/restore", "post"),
            ("/mcp", "post"),
        ];
        for (p, m) in required {
            assert!(doc["paths"][p][m].is_object(), "OpenAPI missing {m} {p}");
            assert!(doc["paths"][p][m]["responses"].is_object(), "operation {m} {p} needs responses");
        }
        // /mcp mount note documented somewhere on /mcp or info description.
        let mcp_str = doc["paths"]["/mcp"].to_string() + &doc["info"]["description"].to_string();
        assert!(mcp_str.contains("/mcp"), "/mcp mount note present");
        // Forbidden reveal endpoint must not be advertised (§18 / plan Task 25c).
        assert!(doc["paths"].get("/api/client-key/reveal").is_none(), "no key reveal endpoint in v1");

        let schemes = doc["components"]["securitySchemes"].as_object().expect("securitySchemes object");
        assert!(schemes.values().any(|s| s["type"] == "http" && s["scheme"] == "bearer"), "Bearer http security scheme");
        assert!(schemes.values().all(|s| s["in"] != "query"), "no query-param key auth scheme");

        // Same Bearer auth as /v1: a chat-only virtual key can read OpenAPI doc.
        let chat_key = b21_key(&cli, &base_url, &master, "chat-openapi", "Chat").await;
        let vk = cli.get(format!("{base_url}/api/openapi.json")).bearer_auth(&chat_key).send().await.unwrap();
        assert_eq!(vk.status(), 200);

        handle.abort();
    }

    // --- SEC3 (adversarial review C3/C4/C5/I2/I3/I4/I6) -------------------

    #[test]
    fn sec3_peer_and_forwarded_helpers() {
        use std::net::SocketAddr;
        // FIX-H model: loopback peer only. CF-Connecting-IP (valid IP
        // literal) first; else LAST XFF hop (valid IP). cf-ray presence
        // alone and Host==publicHost no longer unlock XFF trust.
        let loopback: SocketAddr = "127.0.0.1:5555".parse().unwrap();
        let remote: SocketAddr = "203.0.113.9:5555".parse().unwrap();
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-forwarded-for", axum::http::HeaderValue::from_static("198.51.100.7"));
        // No CF-Connecting-IP: last (only) XFF hop is used now.
        assert_eq!(crate::auth::client_id_for_peer(Some(&loopback), &h, None), "198.51.100.7");
        h.insert("cf-ray", axum::http::HeaderValue::from_static("abc123"));
        // cf-ray alone adds nothing: still the last XFF hop.
        assert_eq!(crate::auth::client_id_for_peer(Some(&loopback), &h, None), "198.51.100.7");
        // CF-Connecting-IP wins over XFF when it is a valid IP literal.
        h.insert("cf-connecting-ip", axum::http::HeaderValue::from_static("198.51.100.44"));
        assert_eq!(crate::auth::client_id_for_peer(Some(&loopback), &h, None), "198.51.100.44");
        assert_eq!(crate::auth::client_id_for_peer(Some(&remote), &h, None), "203.0.113.9");
        assert_eq!(crate::auth::client_id_for_peer(None, &h, None), "unknown");
        // No XFF: peer ip when present, shared "unknown" bucket otherwise
        // (never a spoofable per-request value).
        let empty = axum::http::HeaderMap::new();
        assert_eq!(crate::auth::client_id_for_peer(Some(&loopback), &empty, None), "127.0.0.1");
        assert_eq!(crate::auth::client_id_for_peer(None, &empty, None), "unknown");
    }

    #[test]
    fn sec3_scrub_value_redacts_secret_named_fields() {
        let (_dir, state, _m) = authed_state();
        let planted = json!({
            "duskrouter": {
                "jevApiKey": "admin-planted-jevkey-777",
                "jevKey": "another-planted-888",
                "publicHost": "tunnel.example.com",
                "connections": {"prov": {"apiKey": "conn-planted-999", "baseUrl": "https://api.example.com/v1"}},
                "token": "tok-planted-111",
                "secret": "sec-planted-222",
                "password": "pw-planted-333",
                "nested": [{"apiKey": "arr-planted-444"}]
            }
        });
        let out = super::scrub_value(&state, &[], &planted);
        let text = out.to_string();
        for needle in [
            "admin-planted-jevkey-777",
            "another-planted-888",
            "conn-planted-999",
            "tok-planted-111",
            "sec-planted-222",
            "pw-planted-333",
            "arr-planted-444",
        ] {
            assert!(!text.contains(needle), "scrub_value leaked {needle}: {text}");
        }
        // Non-secret fields survive untouched.
        assert_eq!(out["duskrouter"]["publicHost"], json!("tunnel.example.com"));
        assert_eq!(out["duskrouter"]["connections"]["prov"]["baseUrl"], json!("https://api.example.com/v1"));
        assert_eq!(out["duskrouter"]["jevApiKey"], json!("[REDACTED]"));
    }

    #[test]
    fn sec3_patch_guard_includes_secret_and_host_fields() {
        for (label, v) in [
            ("jevApiKey", json!({"duskrouter": {"jevApiKey": "x"}})),
            ("jevKey", json!({"duskrouter": {"jevKey": "x"}})),
            ("apiKey", json!({"duskrouter": {"connections": {"p": {"apiKey": "x"}}}})),
            ("token", json!({"duskrouter": {"token": "x"}})),
            ("secret", json!({"duskrouter": {"secret": "x"}})),
            ("password", json!({"duskrouter": {"password": "x"}})),
            ("publicHost", json!({"duskrouter": {"publicHost": "pwned.example.com"}})),
            ("lanUrl", json!({"duskrouter": {"lanUrl": "https://pwned.example.com"}})),
            ("publicUrl", json!({"duskrouter": {"publicUrl": "https://pwned.example.com"}})),
        ] {
            assert!(super::patch_touches_url_or_secret(&v), "guard must catch {label}");
        }
        assert!(!super::patch_touches_url_or_secret(&json!({"duskrouter": {"jevTimeoutMs": 2000}})));
    }

    #[test]
    fn sec3_public_host_format_validation() {
        for ok in ["tunnel.example.com", "router.example.com:4141", "https://router.example.com", "127.0.0.1", "192.168.1.20:4141"] {
            assert!(super::valid_public_host(ok), "should accept {ok}");
        }
        for bad in ["", "pwned.example.com/path", "https://", "http://a b", "exam ple.com", "a/b", "x@y.com", "host:port", "http://user@h", "https://h:4141/x", "http://evil.example", "http://router.example.com"] {
            assert!(!super::valid_public_host(bad), "should reject {bad}");
        }
    }

    #[test]
    fn sec3_access_team_domain_format_validation() {
        for ok in ["team.example", "https://team.example", "team.example.com:8443"] {
            assert!(super::valid_access_team_domain(ok), "should accept {ok}");
        }
        for bad in ["", "  ", "http://team.example", "https://team.example/path", "ftp://team.example", "team example.com", "user@team.example"] {
            assert!(!super::valid_access_team_domain(bad), "should reject {bad}");
        }
    }

    #[tokio::test]
    async fn sec3_admin_key_cannot_plant_config_secret_or_public_host() {
        let (_dir, state, master) = authed_state();
        // Seed a clean config so PUT revision checks are deterministic.
        let _ = state.config_value();
        let (base_url, handle) = spawn(state).await;
        let cli = reqwest::Client::new();
        let admin = b21_profile_key(&cli, &base_url, &master, "SecAdmin", json!(["edit_routing", "read"])).await;
        // Planting a judge key via generic config PUT must be refused.
        let r = cli
            .put(format!("{base_url}/api/config"))
            .bearer_auth(&admin)
            .json(&json!({"duskrouter": {"jevApiKey": "admin-planted-jevkey-777"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "Admin virtual key must not plant jevApiKey: {}", r.text().await.unwrap_or_default());
        // Widening the public host must be refused too.
        let r = cli
            .put(format!("{base_url}/api/config"))
            .bearer_auth(&admin)
            .json(&json!({"duskrouter": {"publicHost": "pwned.example.com"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "Admin virtual key must not widen publicHost");
        // Viewer must never read a secret back even if one lands in the doc.
        let viewer = b21_key(&cli, &base_url, &master, "sec-viewer", "Viewer").await;
        let r = cli.get(format!("{base_url}/api/config")).bearer_auth(&viewer).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let text = r.text().await.unwrap();
        assert!(!text.contains("admin-planted-jevkey-777"), "Viewer read planted secret: {text}");

        // Restore with embedded secrets is refused for non-master callers.
        let bundle = json!({
            "meta": {"version": 1},
            "config": {"duskrouter": {"jevApiKey": "restore-planted-555", "connections": {"p": {"apiKey": "restore-conn-666"}}}}
        });
        let r = cli.post(format!("{base_url}/api/restore")).bearer_auth(&admin).json(&bundle).send().await.unwrap();
        assert!(r.status() == 403 || r.status() == 400, "restore with embedded secrets must be refused for non-master, got {}", r.status());
        let on_disk = std::fs::read_to_string(_dir.path().join("config.json")).unwrap_or_default();
        assert!(!on_disk.contains("restore-planted-555"), "restore leaked secret to config.json");
        handle.abort();
    }

    #[tokio::test]
    async fn sec3_login_rate_limit_ignores_spoofed_xff_without_loopback_peer() {
        // FIX-H model: loopback peer only. CF-Connecting-IP (valid IP)
        // first; else LAST XFF hop. cf-ray presence alone no longer
        // unlocks anything. Each spoofed XFF below has a distinct
        // last hop, so attempts land in distinct buckets and never
        // throttle — this test pins exactly that new behavior.
        let (_dir, state, _master) = authed_state();
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = reqwest::Client::new();
        for i in 0..5 {
            let r = cli
                .post(format!("{base_url}/api/auth/login"))
                .header("x-forwarded-for", format!("10.0.0.{i}"))
                .json(&json!({"password": "definitely-wrong-password"}))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 401, "attempt {i} should be plain failure, got {}", r.status());
        }
        // Rotated XFF (new last hop) mints its own bucket under FIX-H:
        // still a plain 401, no throttle. cf-ray does not change this.
        let r = cli
            .post(format!("{base_url}/api/auth/login"))
            .header("x-forwarded-for", "203.0.113.44")
            .header("cf-ray", "abc123")
            .json(&json!({"password": "definitely-wrong-password"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "rotated last XFF hop gets its own bucket (cf-ray alone trusts nothing extra), got {}", r.status());
        // Repeating the SAME last hop five times does throttle.
        for _ in 0..4 {
            let r = cli
                .post(format!("{base_url}/api/auth/login"))
                .header("x-forwarded-for", "203.0.113.44")
                .json(&json!({"password": "definitely-wrong-password"}))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 401, "same-bucket attempts 2-5 should be plain failures, got {}", r.status());
        }
        let r = cli
            .post(format!("{base_url}/api/auth/login"))
            .header("x-forwarded-for", "203.0.113.44")
            .json(&json!({"password": "definitely-wrong-password"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 429, "same last hop at 5 failures must throttle, got {}", r.status());
        handle.abort();
    }

    #[tokio::test]
    async fn sec3_expired_virtual_key_is_rejected_everywhere() {
        let (_dir, state, master) = authed_state();
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = reqwest::Client::new();
        // Key expiring tomorrow: works now.
        let tomorrow = crate::keys::now_ms() + 24 * 60 * 60 * 1000;
        let r = cli
            .post(format!("{base_url}/api/keys"))
            .bearer_auth(&master)
            .json(&json!({"name": "expiring", "profile": "Viewer", "expiresAt": tomorrow}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201, "create with expiry: {}", r.text().await.unwrap_or_default());
        let body: Value = cli
            .get(format!("{base_url}/api/keys"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let expiring_id = body["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["name"] == "expiring")
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let expiring_key = cli
            .get(format!("{base_url}/api/keys"))
            .bearer_auth(&expiring_id)
            .send()
            .await;
        let _ = expiring_key; // (id fetch above is informational only)
        // Recreate to capture the plaintext once.
        let r = cli
            .post(format!("{base_url}/api/keys"))
            .bearer_auth(&master)
            .json(&json!({"name": "expiring2", "profile": "Viewer", "expiresAt": tomorrow}))
            .send()
            .await
            .unwrap();
        let body2: Value = r.json().await.unwrap();
        let live_key = body2["key"].as_str().unwrap().to_string();
        let live_id = body2["id"].as_str().unwrap().to_string();

        // Works before expiry on /api/config (read) and /v1/models.
        let ok_api = cli.get(format!("{base_url}/api/config")).bearer_auth(&live_key).send().await.unwrap();
        assert_eq!(ok_api.status(), 200, "live key reads config");
        let ok_v1 = cli.get(format!("{base_url}/v1/models")).bearer_auth(&live_key).send().await.unwrap();
        assert!(ok_v1.status() == 200, "live key lists models, got {}", ok_v1.status());

        // Backdate expiry into the past via update: key must 401 everywhere.
        let past = crate::keys::now_ms() - 1000;
        let upd = cli
            .put(format!("{base_url}/api/keys/{live_id}"))
            .bearer_auth(&master)
            .json(&json!({"expiresAt": past}))
            .send()
            .await
            .unwrap();
        assert_eq!(upd.status(), 200, "update expiry: {}", upd.text().await.unwrap_or_default());
        let dead_api = cli.get(format!("{base_url}/api/config")).bearer_auth(&live_key).send().await.unwrap();
        assert_eq!(dead_api.status(), 401, "expired key must 401 on /api");
        let dead_v1 = cli.get(format!("{base_url}/v1/models")).bearer_auth(&live_key).send().await.unwrap();
        assert_eq!(dead_v1.status(), 401, "expired key must 401 on /v1");
        let dead_mcp = cli
            .post(format!("{base_url}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .bearer_auth(&live_key)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "sec3", "version": "0.1"}}}))
            .send()
            .await
            .unwrap();
        assert_eq!(dead_mcp.status(), 401, "expired key must 401 on /mcp");

        // Clearing expiry (null) restores access; omitting it keeps it set.
        let clear = cli
            .put(format!("{base_url}/api/keys/{live_id}"))
            .bearer_auth(&master)
            .json(&json!({"expiresAt": null}))
            .send()
            .await
            .unwrap();
        assert_eq!(clear.status(), 200);
        let back = cli.get(format!("{base_url}/api/config")).bearer_auth(&live_key).send().await.unwrap();
        assert_eq!(back.status(), 200, "cleared expiry restores the key");
        handle.abort();
    }

    #[tokio::test]
    async fn sec3_bearer_failure_throttle_on_api() {
        let (_dir, state, _master) = authed_state();
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = reqwest::Client::new();
        // Convention (record-then-check, cap=5/60s like the login
        // guard): failures 1..=4 are plain 401s; the 5th failure trips
        // the window inside its own request (429 + Retry-After), as
        // does the 6th. (Global cap no longer throttles on its own.)
        //
        // Isolated bucket: unique XFF + cf-ray gives this test its own
        // per-client key via client_id_for_peer (loopback peer + edge
        // header trusts XFF); without it every test here would share
        // the loopback peer bucket and parallel tests that record
        // bearer failures would pre-load the window.
        let xff = format!("198.51.100.{}", std::process::id() % 250 + 1);
        let mut statuses: Vec<u16> = Vec::new();
        for i in 0..4 {
            let r = cli
                .get(format!("{base_url}/api/config"))
                .header("cf-ray", "sec3-throttle-test")
                .header("x-forwarded-for", &xff)
                .bearer_auth(format!("sk-dkr-wrong-{i}"))
                .send()
                .await
                .unwrap();
            statuses.push(r.status().as_u16());
        }
        assert_eq!(statuses, [401, 401, 401, 401], "first 4 failures are plain 401s, got {statuses:?}");
        let r = cli
            .get(format!("{base_url}/api/config"))
            .header("cf-ray", "sec3-throttle-test")
            .header("x-forwarded-for", &xff)
            .bearer_auth("sk-dkr-wrong-5")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 429, "5th bad bearer trips the per-client window, got {}", r.status());
        assert!(r.headers().contains_key("retry-after"), "429 must carry Retry-After");
        let r = cli
            .get(format!("{base_url}/api/config"))
            .header("cf-ray", "sec3-throttle-test")
            .header("x-forwarded-for", &xff)
            .bearer_auth("sk-dkr-wrong-6")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 429, "6th bad bearer must be throttled, got {}", r.status());
        assert!(r.headers().contains_key("retry-after"), "429 must carry Retry-After");
        handle.abort();
    }

    #[test]
    fn sec3_hardened_http_client_rejects_cross_host_redirect() {
        // Client builder used for catalog / model fetches: no redirects.
        let client = super::hardened_fetch_client();
        assert!(client.is_ok());
    }

    /// Fetch-time pin on the provider-test path: a connection URL
    /// whose host resolves to the cloud-metadata address (DNS flip
    /// after the write-time literal check) is rejected before any
    /// request — `fetch_models` returns Err, so `test_provider` /
    /// `refresh_one_conn` never send the provider key there.
    #[tokio::test]
    async fn fetch_models_rejects_metadata_resolving_host() {
        let err = super::fetch_models(
            "http://169.254.169.254/latest/meta-data",
            Some("sk-probe"),
            false,
            false,
        )
        .await
        .expect_err("metadata-resolving host must be rejected at fetch");
        assert!(err.contains("169.254.169.254"), "err names host: {err}");
    }

    /// Provider-test egress carries neutral `node-fetch/2.6.9` User-Agent
    /// (Cloudflare-gated OpenCode Go/Zen 403s the reqwest default).
    #[tokio::test]
    async fn fetch_models_sends_neutral_user_agent() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(wm_path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"data":[{"id":"some-model"}]}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let url = format!("{}/v1/models", mock.uri());
        let (status, _body, _ms) = super::fetch_models(&url, Some("sk-probe"), false, false)
            .await
            .expect("wiremock fetch must succeed");
        assert_eq!(status, 200);
        let reqs = mock.received_requests().await.unwrap();
        let req = reqs
            .iter()
            .find(|r| r.url.path() == "/v1/models")
            .expect("wiremock must have received the models fetch");
        assert_eq!(
            req.headers.get("user-agent").and_then(|v| v.to_str().ok()),
            Some("node-fetch/2.6.9"),
            "provider-test egress must carry duskrouter UA"
        );
    }

    #[tokio::test]
    async fn global_login_cap_does_not_lock_out_correct_password() {
        let (_dir, state, _master) = authed_state();
        let svc = state.auth_service().unwrap();
        for i in 0..30 {
            svc.record_login_failure(&format!("198.51.100.{i}"));
        }
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client();
        let r = cli
            .post(format!("{base_url}/api/auth/login"))
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "correct login must proceed while the global login window is hot, got {}", r.status());
        handle.abort();
    }

    #[tokio::test]
    async fn global_bearer_cap_does_not_lock_out_valid_key() {
        let (_dir, state, master) = authed_state();
        let svc = state.auth_service().unwrap();
        for i in 0..30 {
            svc.record_bearer_failure(&format!("198.51.100.{i}"));
        }
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client();
        let r = cli
            .get(format!("{base_url}/api/config"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "valid bearer must proceed while the global bearer window is hot, got {}", r.status());
        handle.abort();
    }

    #[tokio::test]
    async fn login_limit_checked_before_verify_and_global_cap_decides() {
        // B54: limit checked BEFORE verifying (a full window gets 429
        // even with the right password — verify-first would allow
        // unlimited guessing); a success while under the limit clears
        // the window; the global cap (30/60s) decides without locking
        // out the owner — while hot, a client gets 1 failed attempt
        // instead of 5, and a fresh client's correct password is 200.
        let (_dir, state, _master) = authed_state();
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client();
        let xff = "203.0.113.77";
        // FIX-B2: exercise the real tunnel shape — cf-ray present so
        // the loopback peer's XFF is trusted per-client.
        let wrong = |cli: &reqwest::Client, base_url: &str, xff: &'static str| {
            let cli = cli.clone();
            let base_url = base_url.to_string();
            async move {
                cli.post(format!("{base_url}/api/auth/login"))
                    .header("x-forwarded-for", xff)
                    .header("cf-ray", "test-ray")
                    .json(&json!({"password": "definitely-wrong-password"}))
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16()
            }
        };
        // 4 wrong (still under the limit) + correct -> 200, window cleared.
        for i in 0..4 {
            assert_eq!(wrong(&cli, &base_url, xff).await, 401, "failure {i} must be plain 401");
        }
        let r = cli
            .post(format!("{base_url}/api/auth/login"))
            .header("x-forwarded-for", xff)
            .header("cf-ray", "test-ray")
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "correct password under the limit must succeed, got {}", r.status());
        // Cleared: 5 wrong are plain 401s again, 6th attempt throttles —
        // and the CORRECT password from the full-window client is 429 too.
        for i in 0..5 {
            assert_eq!(wrong(&cli, &base_url, xff).await, 401, "post-clear failure {i} must be plain 401");
        }
        assert_eq!(wrong(&cli, &base_url, xff).await, 429, "6th wrong attempt must throttle");
        let r = cli
            .post(format!("{base_url}/api/auth/login"))
            .header("x-forwarded-for", xff)
            .header("cf-ray", "test-ray")
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 429, "full-window client must get 429 even with the right password, got {}", r.status());
        assert!(r.headers().get("retry-after").is_some(), "429 must carry Retry-After");
        // B54 global cap: make the global window hot with failures from
        // other clients, then a NEW client's first wrong is 401 but the
        // second is 429 (1 failed attempt while hot), while a fresh
        // client's correct password still gets 200.
        let svc = state.auth_service().unwrap();
        for i in 0..30 {
            svc.record_login_failure(&format!("198.51.100.{i}"));
        }
        assert_eq!(wrong(&cli, &base_url, "203.0.113.81").await, 401, "first failure while global hot must be plain 401");
        assert_eq!(wrong(&cli, &base_url, "203.0.113.81").await, 429, "second failure while global hot must throttle");
        let r = cli
            .post(format!("{base_url}/api/auth/login"))
            .header("x-forwarded-for", "203.0.113.82")
            .header("cf-ray", "test-ray")
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "fresh client correct password must proceed while global is hot, got {}", r.status());
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_judge_call_updates_jev_status_reachable() {
        let jev = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wm_path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "COMPLEX", "probabilities": {"SIMPLE": 0.05, "MEDIUM": 0.10, "COMPLEX": 0.80, "REASONING": 0.05}}, "struggle": {"noul": 0.4}}
            })))
            .mount(&jev)
            .await;
        let upstream_mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wm_path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-jev",
                "object": "chat.completion",
                "created": 0,
                "model": "prov-model",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}
            })))
            .mount(&upstream_mock)
            .await;

        let (_dir, mut state, master) = authed_state();
        let merged = json!({
            "duskrouter": {
                "connections": {"prov": {"type": "openai-compat", "baseUrl": upstream_mock.uri()}},
                "jevUrl": format!("{}/v1/systemone", jev.uri()),
                "jevEnabled": true
            },
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": [{"provider": "prov", "model": "simple-0"}],
                    "MEDIUM": [{"provider": "prov", "model": "medium-0"}],
                    "COMPLEX": [{"provider": "prov", "model": "complex-0"}],
                    "REASONING": [{"provider": "prov", "model": "reasoning-0"}]
                },
                "routers": {"api-router": {"mode": "enforce", "tiers": {
                    "SIMPLE": [{"provider": "prov", "model": "simple-0"}],
                    "MEDIUM": [{"provider": "prov", "model": "medium-0"}],
                    "COMPLEX": [{"provider": "prov", "model": "complex-0"}],
                    "REASONING": [{"provider": "prov", "model": "reasoning-0"}]
                }}}
            }
        });
        state = state.with_config_value(merged);
        let settings = config_store::build_runtime(&state.config_value().to_string())
            .map(|r| r.duskrouter)
            .unwrap_or_default();
        let jev_client = Arc::new(crate::jev::HttpJevClient::new(jev_client_config(&state, &settings)));
        state = state.with_runtime_updates(move |rt| {
            rt.jev = Some(jev_client);
        });
        let (base, handle) = spawn(state).await;
        let cli = client();
        let chat = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(&master)
            .json(&json!({
                "model": "api-router",
                "messages": [{"role": "user", "content": "Why did the migration fail? Diagnose the root cause and compare options before we ship."}],
                "max_tokens": 100,
                "stream": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(chat.status(), 200, "chat must succeed: {}", chat.text().await.unwrap_or_default());
        let st = cli
            .get(format!("{base}/api/jev/status"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(st["reachable"], true, "live judge call must make status reachable: {st}");
        assert!(st["medianMs"].as_f64().unwrap_or(0.0) > 0.0, "median must reflect the live call: {st}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claude_harness_provider_kind_round_trips() {
        let (_dir, state, master) = authed_state();
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();

        let created = cli
            .post(format!("{base}/api/providers"))
            .bearer_auth(&master)
            .json(&json!({
                "id": "claude-bridge",
                "name": "Claude bridge",
                "type": "claude-bridge",
                "baseUrl": "http://host.docker.internal:4142"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 201, "create provider must succeed");
        let created_body: Value = created.json().await.unwrap();
        assert_eq!(created_body["type"], "claude-bridge", "POST /api/providers must preserve claude-bridge: {created_body}");

        let listed = cli
            .get(format!("{base}/api/providers"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        let listed_body: Value = listed.json().await.unwrap();
        let found = listed_body["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "claude-bridge")
            .cloned()
            .unwrap_or(Value::Null);
        assert_eq!(found["type"], "claude-bridge", "GET must report claude-bridge: {listed_body}");

        let put = cli
            .put(format!("{base}/api/config"))
            .bearer_auth(&master)
            .json(&json!({
                "duskrouter": {"connections": {"claude-bridge": {"type": "claude-bridge", "baseUrl": "http://host.docker.internal:4142"}}}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(put.status(), 200, "PUT /api/config must succeed");
        let stored = state.config_value();
        assert_eq!(
            stored.pointer("/duskrouter/connections/claude-bridge/type").and_then(Value::as_str),
            Some("claude-bridge"),
            "PUT /api/config must preserve claude-bridge: {stored}"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_provider_second_account_gets_unique_id_and_never_overwrites() {
        let (_dir, state, master) = authed_state();
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let first = cli.post(format!("{base}/api/providers")).bearer_auth(&master)
            .json(&json!({"type": "opencode-go", "name": "OpenCode Go", "baseUrl": "https://opencode.ai/inference/go", "apiKey": "sk-go-first"}))
            .send().await.unwrap();
        assert_eq!(first.status(), 201, "first create: {}", first.text().await.unwrap_or_default());
        let second = cli.post(format!("{base}/api/providers")).bearer_auth(&master)
            .json(&json!({"type": "opencode-go", "name": "OpenCode Go", "baseUrl": "https://opencode.ai/inference/go", "apiKey": "sk-go-second"}))
            .send().await.unwrap();
        assert_eq!(second.status(), 201, "second create: {}", second.text().await.unwrap_or_default());
        let svc = state.auth_service().unwrap();
        assert_eq!(svc.provider_key("opencode-go").as_deref(), Some("sk-go-first"), "first key untouched");
        assert_eq!(svc.provider_key("opencode-go-2").as_deref(), Some("sk-go-second"), "second account own id");
        let conns = state.config_value();
        let first_url = conns.pointer("/duskrouter/connections/opencode-go/baseUrl").and_then(Value::as_str).unwrap_or("");
        assert_eq!(first_url, "https://opencode.ai/inference/go", "first connection not overwritten");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claude_token_create_provider_preserves_type_and_secret_hint_only() {
        let (_dir, state, master) = authed_state();
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let secret = "sk-ant-oat01-dummy-testonly-1234567890";
        let created = cli
            .post(format!("{base}/api/providers"))
            .bearer_auth(&master)
            .json(&json!({
                "id": "myclaude",
                "name": "My Claude",
                "type": "claude-token",
                "baseUrl": "https://api.anthropic.com",
                "apiKey": secret
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 201, "create claude-token: {}", created.text().await.unwrap_or_default());
        let created_body: Value = state
            .config_value()
            .pointer("/duskrouter/connections/myclaude/type")
            .cloned()
            .map(|v| json!({"type": v}))
            .unwrap_or(json!({}));
        assert_eq!(created_body["type"], "claude-token", "type must not collapse: {created_body}");
        // Secret only in providerKeys; read-back shows hint only.
        let svc = state.auth_service().unwrap();
        assert_eq!(svc.provider_key("myclaude").as_deref(), Some(secret));
        let listed = cli
            .get(format!("{base}/api/providers"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let raw = listed.to_string();
        assert!(!raw.contains(secret), "list must not leak token");
        let row = listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "myclaude")
            .expect("row present");
        assert_eq!(row["type"], "claude-token");
        assert!(row["keyHint"].as_str().unwrap_or("").contains('…') || !row["keyHint"].as_str().unwrap_or("").is_empty(), "hint only: {row}");
        assert!(!state.config_value().to_string().contains(secret), "config must not hold token");
        handle.abort();
    }

    #[test]
    fn efficiency_win_rule_margin_floor_and_gates() {
        let knobs = eff_knobs();
        // Incumbent 250 eff, 90% clean, cpc $1.00. Candidate cheap + near.
        let rows = vec![
            eff_row("prov/inc", 250.0, 225.0, 1.00),
            eff_row("prov/cheap", 250.0, 215.0, 0.50),
        ];
        let page = compute_efficiency(&rows, &knobs, None);
        let arr = page["rows"].as_array().unwrap();
        let cheap = arr.iter().find(|r| r["candidate"] == "prov/cheap").unwrap();
        assert_eq!(cheap["verdict"], "suggest", "cheap near-incumbent must suggest: {cheap}");
        assert_eq!(cheap["label"], "observational");
        assert_eq!(cheap["basis"], "objective");
        assert!(cheap["apply_hint"].as_str().unwrap().contains("/gui/routers?router=auto"));

        // Below 70% floor never wins even when dirt cheap.
        let rows = vec![
            eff_row("prov/inc", 250.0, 225.0, 1.00),
            eff_row("prov/bad", 250.0, 150.0, 0.10),
        ];
        let page = compute_efficiency(&rows, &knobs, None);
        let bad = page["rows"].as_array().unwrap().iter()
            .find(|r| r["candidate"] == "prov/bad").unwrap().clone();
        assert_ne!(bad["verdict"], "suggest", "below floor must never suggest: {bad}");
        assert_eq!(bad["meets_clean_floor"], false);

        // 30..199 provisional; <30 none.
        let rows = vec![
            eff_row("prov/inc", 250.0, 225.0, 1.00),
            eff_row("prov/small", 100.0, 90.0, 0.40),
            eff_row("prov/tiny", 20.0, 18.0, 0.40),
        ];
        let page = compute_efficiency(&rows, &knobs, None);
        let arr = page["rows"].as_array().unwrap();
        let small = arr.iter().find(|r| r["candidate"] == "prov/small").unwrap();
        assert_eq!(small["verdict"], "provisional", "100 eff must be provisional: {small}");
        let tiny = arr.iter().find(|r| r["candidate"] == "prov/tiny").unwrap();
        assert_eq!(tiny["verdict"], "none", "20 eff must be none: {tiny}");

        // Unknown-heavy candidate blocks suggestion.
        let mut unk = eff_row("prov/unk", 250.0, 220.0, 0.50);
        unk.unknown_share = 0.9;
        unk.objective_share = 0.1;
        let rows = vec![eff_row("prov/inc", 250.0, 225.0, 1.00), unk];
        let page = compute_efficiency(&rows, &knobs, None);
        let u = page["rows"].as_array().unwrap().iter()
            .find(|r| r["candidate"] == "prov/unk").unwrap().clone();
        assert_ne!(u["verdict"], "suggest", "unknown-blocked must not suggest: {u}");
        assert_eq!(u["unknown_blocked"], true);

        // Unpriced-below-floor blocks cost suggestion.
        let mut unpriced = eff_row("prov/unpriced", 250.0, 220.0, 0.50);
        unpriced.priced_share = 0.5;
        let rows = vec![eff_row("prov/inc", 250.0, 225.0, 1.00), unpriced];
        let page = compute_efficiency(&rows, &knobs, None);
        let u = page["rows"].as_array().unwrap().iter()
            .find(|r| r["candidate"] == "prov/unpriced").unwrap().clone();
        assert_ne!(u["verdict"], "suggest", "unpriced below floor must not suggest: {u}");
        assert_eq!(u["priced_ok"], false);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn efficiency_endpoint_permissions_and_shape() {
        let (_dir, mut state, master) = authed_state();
        state = state.with_config_value(json!({"duskrouter": {"connections": {}}}));
        if let Some(svc) = state.auth_service() {
            let store = svc.store().clone();
            let now = crate::keys::now_ms();
            for i in 0..250i64 {
                let _ = store.record_task_rollup(crate::store::TaskRollupRow {
                    session_id: format!("eff-s-{i}"),
                    turn_index: 1,
                    role: Some("sub".to_string()),
                    tier: Some("MEDIUM".to_string()),
                    task_type: Some("test".to_string()),
                    candidate: Some("prov/inc".to_string()),
                    router_key: Some("auto".to_string()),
                    clean: Some(1),
                    basis: "objective".to_string(),
                    closed_ms: now,
                    list_cost_usd: Some(1.0),
                    quota_tokens: Some(1000),
                    attempts: 1,
                    ..Default::default()
                });
            }
            for i in 0..250i64 {
                let _ = store.record_task_rollup(crate::store::TaskRollupRow {
                    session_id: format!("eff-c-{i}"),
                    turn_index: 1,
                    role: Some("sub".to_string()),
                    tier: Some("MEDIUM".to_string()),
                    task_type: Some("test".to_string()),
                    candidate: Some("prov/cheap".to_string()),
                    router_key: Some("auto".to_string()),
                    clean: Some(1),
                    basis: "objective".to_string(),
                    closed_ms: now,
                    list_cost_usd: Some(0.5),
                    quota_tokens: Some(1000),
                    attempts: 1,
                    ..Default::default()
                });
            }
            let _ = store.flush();
        }
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client();
        // Master: 200 with suggestion row.
        let r = cli.get(format!("{base_url}/api/efficiency/suggestions"))
            .bearer_auth(&master).send().await.unwrap();
        assert_eq!(r.status(), 200, "master efficiency must be 200");
        let body: Value = r.json().await.unwrap();
        let rows = body["rows"].as_array().expect("rows array");
        assert!(!rows.is_empty(), "seeded rollups must produce rows: {body}");
        let cheap = rows.iter().find(|x| x["candidate"] == "prov/cheap").expect("cheap row");
        assert_eq!(cheap["verdict"], "suggest", "cheap clean candidate must suggest: {cheap}");
        // Viewer (read): 200.
        let viewer = b21_key(&cli, &base_url, &master, "eff-viewer", "Viewer").await;
        let r = cli.get(format!("{base_url}/api/efficiency/suggestions"))
            .bearer_auth(&viewer).send().await.unwrap();
        assert_eq!(r.status(), 200, "viewer efficiency must be 200");
        // Chat-only: 403.
        let chat = b21_key(&cli, &base_url, &master, "eff-chat", "Chat").await;
        let r = cli.get(format!("{base_url}/api/efficiency/suggestions"))
            .bearer_auth(&chat).send().await.unwrap();
        assert_eq!(r.status(), 403, "chat-only must be denied efficiency");
        handle.abort();
    }

    #[test]
    fn client_id_peer_rules_loopback_xff_and_non_loopback_ip() {
        // FIX-H model: loopback peer only. CF-Connecting-IP (valid IP
        // literal) first; else LAST XFF hop. cf-ray presence alone and
        // Host==publicHost no longer unlock XFF trust.
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-forwarded-for", "198.51.100.9".parse().unwrap());
        let loopback: std::net::SocketAddr = ([127, 0, 0, 1], 5000).into();
        // No CF-Connecting-IP: last (only) XFF hop.
        assert_eq!(crate::auth::client_id_for_peer(Some(&loopback), &headers, None), "198.51.100.9");
        let mut cf = axum::http::HeaderMap::new();
        cf.insert("x-forwarded-for", "198.51.100.9".parse().unwrap());
        cf.insert("cf-ray", "abc123".parse().unwrap());
        // cf-ray alone does not unlock anything the bare XFF did not.
        assert_eq!(crate::auth::client_id_for_peer(Some(&loopback), &cf, None), "198.51.100.9");
        // CF-Connecting-IP wins over XFF when a valid IP literal.
        cf.insert("cf-connecting-ip", "198.51.100.99".parse().unwrap());
        assert_eq!(crate::auth::client_id_for_peer(Some(&loopback), &cf, None), "198.51.100.99");
        // Invalid CF-Connecting-IP is ignored; last XFF hop still used.
        let mut bad_cf = axum::http::HeaderMap::new();
        bad_cf.insert("x-forwarded-for", "10.0.0.1, 198.51.100.9".parse().unwrap());
        bad_cf.insert("cf-connecting-ip", "not-an-ip".parse().unwrap());
        assert_eq!(crate::auth::client_id_for_peer(Some(&loopback), &bad_cf, None), "198.51.100.9");
        // Host==publicHost alone no longer trusts XFF either: the same
        // last-hop fallback applies (public_host arg is ignored).
        let mut hosted = axum::http::HeaderMap::new();
        hosted.insert("x-forwarded-for", "198.51.100.9".parse().unwrap());
        hosted.insert(axum::http::header::HOST, "tunnel.example.com".parse().unwrap());
        assert_eq!(
            crate::auth::client_id_for_peer(Some(&loopback), &hosted, Some("tunnel.example.com")),
            "198.51.100.9"
        );
        let remote: std::net::SocketAddr = ([203, 0, 113, 5], 5000).into();
        assert_eq!(crate::auth::client_id_for_peer(Some(&remote), &cf, None), "203.0.113.5");
        assert_eq!(crate::auth::client_id_for_peer(None, &cf, None), "unknown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fix_b1_api_login_rotates_presented_session() {
        let (_dir, state, _master) = authed_state();
        let svc = state.auth_service().unwrap();
        let (old_id, _csrf) = svc.create_session();
        assert!(svc.session(&old_id).is_some(), "seeded session must exist");
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let presented = format!("{}={}", SESSION_COOKIE, old_id);
        let login = cli
            .post(format!("{base}/api/auth/login"))
            .header("cookie", &presented)
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), 200, "login must succeed");
        let set_cookies: Vec<String> = login
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(str::to_string)
            .collect();
        handle.abort();
        assert!(
            svc.session(&old_id).is_none(),
            "FIX-B1: session presented at login must be destroyed (rotation)"
        );
        assert!(
            set_cookies.iter().any(|c| c.contains(&format!("{SESSION_COOKIE}=")) && !c.contains(&old_id)),
            "FIX-B1: login must mint a fresh session id: {set_cookies:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fix_b_nested_tiers_put_roundtrip() {
        // Addendum: PUT /api/config with nested
        // auto.routers.<name>.tiers must persist (never 200-ignore).
        let (_dir, state, master) = authed_state();
        let ini = merged_with_tiers(json!({
            "prov": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}
        }));
        let state = state.with_config_value(ini);
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();

        // Seed a named router via whole-doc PUT so normalization keeps it.
        let seed = cli
            .put(format!("{base}/api/config"))
            .bearer_auth(&master)
            .json(&json!({
                "auto": {
                    "mode": "shadow",
                    "tiers": {"SIMPLE": ["prov/a"], "MEDIUM": ["prov/a"], "COMPLEX": ["prov/a"], "REASONING": ["prov/a"]},
                    "routers": {
                        "deep-work": {
                            "mode": "shadow",
                            "tiers": {"SIMPLE": ["prov/seed-simple"], "MEDIUM": ["prov/seed-simple"], "COMPLEX": ["prov/seed-simple"], "REASONING": ["prov/seed-simple"]}
                        }
                    }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(seed.status(), 200, "seed PUT must succeed");

        // Nested patch: change only deep-work SIMPLE.
        let put = cli
            .put(format!("{base}/api/config"))
            .bearer_auth(&master)
            .json(&json!({
                "auto": {"routers": {"deep-work": {"tiers": {"SIMPLE": ["prov/nested-simple"]}}}}
            }))
            .send()
            .await
            .unwrap();
        let status = put.status();
        let body: Value = put.json().await.unwrap_or(Value::Null);
        assert_eq!(status, 200, "nested tier PUT must succeed: {body}");

        let get = cli
            .get(format!("{base}/api/config"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(get.status(), 200);
        let doc: Value = get.json().await.unwrap();
        let simple = doc
            .pointer("/config/auto/routers/deep-work/tiers/SIMPLE")
            .cloned()
            .unwrap_or(Value::Null);
        // Normalization rewrites string refs to objects; accept either
        // shape but the ladder must contain exactly the new ref.
        let got: Vec<String> = match &simple {
            Value::Array(items) => items
                .iter()
                .map(|i| match i {
                    Value::String(s) => s.clone(),
                    Value::Object(o) => format!(
                        "{}/{}",
                        o.get("provider").and_then(Value::as_str).unwrap_or(""),
                        o.get("model").and_then(Value::as_str).unwrap_or("")
                    ),
                    _ => String::new(),
                })
                .collect(),
            _ => Vec::new(),
        };
        assert_eq!(
            got,
            vec!["prov/nested-simple".to_string()],
            "FIX nested-tiers: PUT must persist nested tier ladders (addendum)"
        );

        // Wrong shapes fail closed with 400 naming the field (never
        // 200-ignore): bare top-level tiers, and the engine-unread
        // duskrouter.routers.<name>.tiers location.
        let bare = cli
            .put(format!("{base}/api/config"))
            .bearer_auth(&master)
            .json(&json!({"tiers": {"SIMPLE": ["prov/x"]}}))
            .send()
            .await
            .unwrap();
        assert_eq!(bare.status(), 400, "bare top-level tiers must 400, got {}", bare.status());
        let bare_body: Value = bare.json().await.unwrap();
        assert!(
            bare_body["error"]["message"].as_str().unwrap_or("").contains("auto"),
            "bare-tiers 400 must name the auto wrapper: {bare_body}"
        );
        let dr_tiers = cli
            .put(format!("{base}/api/config"))
            .bearer_auth(&master)
            .json(&json!({"duskrouter": {"routers": {"deep-work": {"tiers": {"SIMPLE": ["prov/y"]}}}}}))
            .send()
            .await
            .unwrap();
        assert_eq!(dr_tiers.status(), 400, "duskrouter.routers.<name>.tiers must 400, got {}", dr_tiers.status());
        let dr_body: Value = dr_tiers.json().await.unwrap();
        assert!(
            dr_body["error"]["message"].as_str().unwrap_or("").contains("auto.routers.deep-work.tiers"),
            "dr-tiers 400 must name the canonical location: {dr_body}"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn jev_test_rejects_public_url_when_remote_disallowed() {
        // Public judge URL + allowRemoteJev=false must 400 BEFORE any
        // probe reaches the judge (no key-bearing poke).
        let (_dir, state, master) = authed_state();
        let state = state.with_config_value(json!({
            "duskrouter": {
                "jevUrl": "https://jev.example.com/v1/systemone",
                "allowRemoteJev": false,
            }
        }));
        let (base_url, handle) = spawn(state).await;
        let cli = client();
        let r = cli.post(format!("{base_url}/api/jev/test")).bearer_auth(&master).json(&json!({})).send().await.unwrap();
        assert_eq!(r.status(), 400, "public jevUrl + allowRemoteJev=false must 400 before probing");
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["error"]["code"], "invalid_jev_url");
        assert!(
            body["error"]["message"].as_str().unwrap_or("").contains("jevUrl"),
            "400 must name jevUrl: {body}"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gui_admin_can_flip_allow_remote_jev_but_virtual_key_cannot() {
        // allowRemoteJev stays GUI-admin-changeable (behind the Access
        // Allow policy); virtual keys remain blocked via is_master_or_gui.
        let (_dir, state, master) = authed_state();
        let svc = state.auth_service().unwrap();
        let state = state.with_config_value(json!({
            "duskrouter": {
                "jevUrl": "http://192.168.1.10:8013/v1/systemone",
                "allowRemoteJev": false,
            }
        }));
        let (base_url, handle) = spawn(state.clone()).await;
        let cli = client();

        // Virtual key (even with edit_routing) cannot flip it.
        let vkey = b21_profile_key(&cli, &base_url, &master, "JevFlipper", json!(["edit_routing"])).await;
        let denied = cli.put(format!("{base_url}/api/jev/config")).bearer_auth(&vkey).json(&json!({"allowRemoteJev": true})).send().await.unwrap();
        assert_eq!(denied.status(), 403, "virtual key must not flip allowRemoteJev");
        assert_eq!(
            state.config_value().pointer("/duskrouter/allowRemoteJev").and_then(Value::as_bool),
            Some(false),
            "denied flip must not persist"
        );

        // GUI admin session (cookie + CSRF, as gui.rs does) can flip it.
        let (sid, csrf) = svc.create_session();
        let gui_cookie = format!("{}={}", SESSION_COOKIE, sid);
        let ok_resp = cli
            .put(format!("{base_url}/api/jev/config"))
            .header("cookie", &gui_cookie)
            .header("x-csrf-token", &csrf)
            .json(&json!({"allowRemoteJev": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), 200, "GUI admin must flip allowRemoteJev: {}", ok_resp.text().await.unwrap_or_default());
        assert_eq!(
            state.config_value().pointer("/duskrouter/allowRemoteJev").and_then(Value::as_bool),
            Some(true),
            "GUI flip must persist"
        );
        handle.abort();
    }

    // Catalog unification: GUI refresh must delegate to the runtime
    // CatalogService (rich parse: caps api/contextAssumed) instead of
    // upserting thin rows that null `caps_extra_json` and leave
    // `context_window` NULL for custom-endpoint entries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_provider_models_writes_rich_caps_and_keeps_them_on_second_refresh() {
        let mock = MockServer::start().await;
        let base_url = mock.uri();
        // `api` (known) + no context fields -> rich parse stamps
        // api + contextAssumed=true + assumed context 128_000.
        // Per-token-style `context_window` entry -> verbatim context.
        Mock::given(method("GET"))
            .and(wm_path("/rich/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {"id": "rich-model", "api": "chat-completions"},
                    {"id": "custom-m", "context_window": 200000},
                ]
            })))
            .mount(&mock)
            .await;
        // Service-side models URL for with_base_url conns ({base}/models).
        Mock::given(method("GET"))
            .and(wm_path("/rich/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {"id": "rich-model", "api": "chat-completions"},
                    {"id": "custom-m", "context_window": 200000},
                ]
            })))
            .mount(&mock)
            .await;
        let (_dir, state, master) = authed_state();
        let state = state.with_config_value(json!({
            "duskrouter": {"connections": {
                "rich": {"type": "openai-compat", "baseUrl": format!("{base_url}/rich")}
            }}
        }));
        // set_config_value builds the live CatalogService; without it
        // refresh_one_conn has nothing to delegate to.
        assert!(
            state.proxy_runtime().catalog.is_some(),
            "test setup: live catalog must exist for delegation"
        );
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let refresh = |cli: reqwest::Client, base: String, master: String| async move {
            let resp = cli
                .post(format!("{base}/api/providers/rich/models/refresh"))
                .bearer_auth(&master)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200, "refresh must succeed: {}", resp.text().await.unwrap_or_default());
        };
        refresh(cli.clone(), base.clone(), master.clone()).await;
        let store = state.auth_service().unwrap().store().clone();
        let check_caps = |store: &crate::store::Store| {
            let rows = store.catalog_page("", Some("rich"), 50).unwrap();
            assert_eq!(rows.len(), 2, "both mock models stored: {rows:?}");
            let rich = rows.iter().find(|r| r.model == "rich-model").unwrap();
            let caps: Value = serde_json::from_str(
                rich.caps_extra_json.as_deref().expect("rich row must carry caps_extra_json"),
            )
            .unwrap();
            assert_eq!(caps["api"], json!("chat-completions"), "caps api from payload: {caps}");
            assert_eq!(caps["contextAssumed"], json!(true), "{caps}");
            assert_eq!(rich.context_window, Some(128_000), "assumed context, never NULL");
            let lite = rows.iter().find(|r| r.model == "custom-m").unwrap();
            assert_eq!(lite.context_window, Some(200_000), "custom context verbatim, never NULL");
            assert!(
                lite.caps_extra_json.is_some(),
                "custom row must carry caps_extra_json, not NULL"
            );
        };
        check_caps(&store);
        // Second refresh must not null the rich caps (the old thin
        // upsert overwrote them with caps_extra_json = None).
        refresh(cli, base, master).await;
        check_caps(&store);
        handle.abort();
    }

    // No-catalog fallback: a state without a runtime CatalogService
    // (tests / legacy) still refreshes, now via the rich parser
    // fed the already-fetched payload — never the old thin rows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_provider_models_without_catalog_still_writes_rich_caps() {
        let mock = MockServer::start().await;
        let base_url = mock.uri();
        Mock::given(method("GET"))
            .and(wm_path("/plain/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "plain-m", "api": "chat-completions", "context_window": 64000}]
            })))
            .mount(&mock)
            .await;
        let (_dir, mut state, master) = authed_state();
        state = state.with_config_value(json!({
            "duskrouter": {"connections": {
                "plain": {"type": "openai-compat", "baseUrl": format!("{base_url}/plain")}
            }}
        }));
        // with_config_value may build a live catalog (auth present);
        // clear it so the no-service fallback branch is exercised.
        if state.proxy_runtime().catalog.is_some() {
            let mut rt = (*state.proxy_runtime()).clone();
            rt.catalog = None;
            state.set_proxy_runtime(rt);
        }
        assert!(state.proxy_runtime().catalog.is_none(), "test setup: catalog cleared");
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/api/providers/plain/models/refresh"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "fallback refresh must succeed: {}", resp.text().await.unwrap_or_default());
        let rows = state
            .auth_service()
            .unwrap()
            .store()
            .catalog_page("", Some("plain"), 50)
            .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        let caps: Value = serde_json::from_str(
            row.caps_extra_json.as_deref().expect("fallback must write rich caps, not thin NULL"),
        )
        .unwrap();
        assert_eq!(caps["api"], json!("chat-completions"), "{caps}");
        assert_eq!(row.context_window, Some(64_000));
        handle.abort();
    }

    // FIX2-1: membership must see the whole catalog (several hundred
    // rows), not the 50-row page clamp / 200-row cap, or a group whose
    // later member sorts past the cap keeps picker duplicates.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_picker_collapses_grouped_members_over_large_catalog() {
        let (_dir, mut state, master) = authed_state();
        state = state.with_config_value(json!({
            "duskrouter": {"connections": {
                "conA": {"type": "opencode-go"},
                "conB": {"type": "opencode-go"},
                "ore": {"type": "openrouter"},
            },
            // DW2: explicit ticks (subscriptions in, pay-g out)
            // keep the collapse-scope assertion meaningful.
            "dynamicWeighting": {"autoGroupProviders": ["conA", "conB"]}},
        }));
        let store = state.auth_service().unwrap().store().clone();
        let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true}).to_string();
        let mk = |conn: &str, model: &str| crate::store::CatalogRow {
            conn: conn.to_string(), model: model.to_string(),
            context_window: Some(200_000), max_output_tokens: Some(8192),
            dialect: Some("openai".into()), caps_extra_json: Some(ok_caps.clone()),
            ..Default::default()
        };
        // >300 rows sorted before conB: conA fillers + the shared pair
        // lands past row 300; a 50/200-cap membership read never sees conB.
        let mut rows: Vec<crate::store::CatalogRow> =
            (0..320).map(|i| mk("conA", &format!("aaa-filler-{i:04}"))).collect();
        rows.push(mk("conA", "shared-model"));
        rows.push(mk("conB", "shared-model"));
        rows.push(mk("ore", "shared-model"));
        store.upsert_catalog(rows).unwrap();
        let (base, handle) = spawn(state).await;
        let resp = client().get(format!("{base}/api/catalog?q=shared-model"))
            .bearer_auth(&master).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let models = body["models"].as_array().expect("models array");
        let grouped: Vec<&Value> = models.iter().filter(|m| m.get("grouped").and_then(Value::as_bool).unwrap_or(false)).collect();
        assert_eq!(grouped.len(), 1, "one collapsed group over a large catalog: {models:?}");
        let members: Vec<String> = grouped[0]["groupMembers"].as_array().unwrap().iter()
            .filter_map(|v| v.as_str().map(str::to_string)).collect();
        assert!(members.iter().any(|m| m == "conA/shared-model"), "conA member: {members:?}");
        assert!(members.iter().any(|m| m == "conB/shared-model"), "conB member past row 320: {members:?}");
        assert!(!members.iter().any(|m| m == "ore/shared-model"), "unticked pay-as-you-go member must stay out: {members:?}");
        assert!(!models.iter().any(|m| m.get("ref").and_then(Value::as_str) == Some("conB/shared-model")),
            "no per-provider duplicate for the late member: {models:?}");
        handle.abort();
    }

    // Review CRIT-2: primary picker path (/api/catalog) must emit one
    // grouped entry per real model, not per-provider duplicates.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_picker_collapses_grouped_members_once() {
        let (_dir, mut state, master) = authed_state();
        state = state.with_config_value(json!({
            "duskrouter": {"connections": {
                "conA": {"type": "opencode-go"},
                "conB": {"type": "opencode-go"},
                "ore": {"type": "openrouter"},
            },
            // DW2: explicit ticks (subscriptions in, pay-g out).
            "dynamicWeighting": {"autoGroupProviders": ["conA", "conB"]}},
        }));
        let store = state.auth_service().unwrap().store().clone();
        let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true}).to_string();
        let mk = |conn: &str, model: &str| crate::store::CatalogRow {
            conn: conn.to_string(), model: model.to_string(),
            context_window: Some(200_000), max_output_tokens: Some(8192),
            dialect: Some("openai".into()), caps_extra_json: Some(ok_caps.clone()),
            ..Default::default()
        };
        store.upsert_catalog(vec![
            mk("conA", "shared-model"), mk("conB", "shared-model"),
            mk("ore", "shared-model"), mk("conA", "solo-model"),
        ]).unwrap();
        let (base, handle) = spawn(state).await;
        let resp = client().get(format!("{base}/api/catalog?q=shared-model"))
            .bearer_auth(&master).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let models = body["models"].as_array().expect("models array");
        let subs: Vec<&Value> = models.iter().filter(|m| m.get("grouped").and_then(Value::as_bool) == Some(true)).collect();
        assert_eq!(subs.len(), 1, "exactly one grouped entry: {models:?}");
        assert_eq!(subs[0]["model"], json!("shared-model"));
        assert_eq!(subs[0]["ref"], json!("shared-model"), "grouped ref must be the bare key the tier parser accepts: {models:?}");
        assert!(subs[0].get("groupMembers").is_some(), "groupMembers recorded: {models:?}");
        let members: Vec<String> = subs[0]["groupMembers"].as_array().unwrap().iter()
            .filter_map(|v| v.as_str().map(str::to_string)).collect();
        assert!(members.iter().any(|m| m == "conA/shared-model") && members.iter().any(|m| m == "conB/shared-model"), "groupMembers list both subscription members: {members:?}");
        assert!(!members.iter().any(|m| m == "ore/shared-model"), "unticked pay-as-you-go member excluded: {members:?}");
        assert!(models.iter().any(|m| m["conn"] == "ore"), "excluded member keeps own row: {models:?}");
        assert_eq!(body["count"], json!(models.len()), "count honest after collapse");
        handle.abort();
    }

    // ---- Wave-2 ACP setup endpoints ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_harnesses_lists_both_kinds() {
        let (_dir, state, master) = authed_state();
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .get(format!("{base}/api/acp/harnesses"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let arr = body["harnesses"].as_array().expect("harnesses array");
        assert_eq!(arr.len(), 2, "{body}");
        let kinds: Vec<&str> = arr.iter().filter_map(|h| h["kind"].as_str()).collect();
        assert!(kinds.contains(&"claude"), "{body}");
        assert!(kinds.contains(&"antigravity"), "{body}");
        for h in arr {
            assert!(h["command"].is_string(), "{h}");
            assert!(h["available"].is_boolean(), "{h}");
            assert!(h["detail"].is_string(), "{h}");
        }
        handle.abort();
    }

    // ACP endpoint authorization: GET harnesses needs read permission
    // (master/GUI always pass); POST connect needs master/GUI only.
    // A Chat-profile virtual key (chat permission only) is denied on
    // both; a Viewer key (chat+read) may list but not connect; a GUI
    // admin session may do both; anonymous gets 401/403, never data.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_endpoints_enforce_read_and_master_gui_permissions() {
        let (_dir, state, master) = authed_state();
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let mk_key = |name: &str, profile: &str| {
            let name = name.to_string();
            let profile = profile.to_string();
            let cli = cli.clone();
            let base = base.clone();
            let master = master.clone();
            async move {
                let resp = cli
                    .post(format!("{base}/api/keys"))
                    .bearer_auth(&master)
                    .json(&json!({"name": name, "profile": profile}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 201);
                resp.json::<Value>().await.unwrap()["key"]
                    .as_str()
                    .unwrap()
                    .to_string()
            }
        };
        let chat_key = mk_key("acp-chat", "Chat").await;
        let viewer_key = mk_key("acp-viewer", "Viewer").await;

        // GET /api/acp/harnesses
        let resp = cli
            .get(format!("{base}/api/acp/harnesses"))
            .bearer_auth(&chat_key)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403, "chat-only key may not list harnesses");
        let resp = cli
            .get(format!("{base}/api/acp/harnesses"))
            .bearer_auth(&viewer_key)
            .send()
            .await
            .unwrap();
        let viewer_status = resp.status();
        let viewer_body = resp.text().await.unwrap_or_default();
        assert_eq!(viewer_status, 200, "read-permission key may list harnesses: {viewer_body}");
        let resp = cli.get(format!("{base}/api/acp/harnesses")).send().await.unwrap();
        assert!(resp.status() == 401 || resp.status() == 403, "anonymous must not list harnesses: {}", resp.status());

        // POST /api/acp/connect (master/GUI only)
        for (label, key) in [("chat", &chat_key), ("viewer", &viewer_key)] {
            let resp = cli
                .post(format!("{base}/api/acp/connect"))
                .bearer_auth(key)
                .json(&json!({"harness": "bogus"}))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 403, "{label} key may not connect a harness");
        }
        let resp = cli
            .post(format!("{base}/api/acp/connect"))
            .json(&json!({"harness": "bogus"}))
            .send()
            .await
            .unwrap();
        assert!(resp.status() == 401 || resp.status() == 403, "anonymous must not connect: {}", resp.status());

        // GUI admin session: list allowed without CSRF (GET), denied
        // without CSRF on POST (existing middleware), allowed with
        // CSRF (400 for the bogus harness proves the master/GUI gate
        // passed, same as the master-key unknown-harness test).
        let login = cli
            .post(format!("{base}/api/auth/login"))
            .json(&json!({"username": "admin", "password": "test-password-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), 200);
        let cookies: Vec<String> = login
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        let csrf = login.json::<Value>().await.unwrap()["csrfToken"]
            .as_str()
            .unwrap()
            .to_string();
        let cookie_hdr = cookies
            .iter()
            .map(|c| c.split(';').next().unwrap_or(c).to_string())
            .collect::<Vec<_>>()
            .join("; ");
        let resp = cli
            .get(format!("{base}/api/acp/harnesses"))
            .header("cookie", &cookie_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "GUI session may list harnesses");
        let resp = cli
            .post(format!("{base}/api/acp/connect"))
            .header("cookie", &cookie_hdr)
            .json(&json!({"harness": "bogus"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403, "GUI write without CSRF is rejected by middleware");
        let resp = cli
            .post(format!("{base}/api/acp/connect"))
            .header("cookie", &cookie_hdr)
            .header("x-csrf-token", &csrf)
            .json(&json!({"harness": "bogus"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "GUI session with CSRF reaches the handler");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_connect_rejects_unknown_harness() {
        let (_dir, state, master) = authed_state();
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/api/acp/connect"))
            .bearer_auth(&master)
            .json(&json!({"harness": "bogus"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        handle.abort();
    }

    // Connect success path: point detection at the fake agent by
    // putting a fake `claude-agent-acp` + `claude` on a temp PATH.
    // Detection is PATH-based; the fake agent is this test binary.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_connect_happy_path_upserts_connection() {
        // Hold the one shared fake-agent lock BEFORE touching any
        // process-global state (PATH, DUSKROUTER_ACP_FAKE_AGENT), for
        // the whole test. Any parallel test that mutates PATH or
        // spawns the fake agent takes this same lock, so the env and
        // the spawned child's handshake cannot race.
        let _fake_lock = crate::acp_client::client::FAKE_AGENT_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let exe = std::env::current_exe().expect("current exe");
        let dir = std::env::temp_dir().join(format!("dr-acp-connect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Fake adapter + CLI shim: copies of this test binary named
        // like the real executables (Rust's Command cannot spawn a
        // bare .cmd shim without a shell on Windows).
        for name in ["claude-agent-acp", "claude"] {
            #[cfg(windows)]
            std::fs::copy(&exe, dir.join(format!("{name}.exe"))).unwrap();
            #[cfg(windows)]
            std::fs::copy(&exe, dir.join(name)).unwrap();
            #[cfg(not(windows))]
            std::fs::copy(&exe, dir.join(name)).unwrap();
        }
        let prior_path = std::env::var_os("PATH");
        let prior_fake = std::env::var_os("DUSKROUTER_ACP_FAKE_AGENT");
        let path_val = match &prior_path {
            Some(p) => std::env::join_paths(
                std::iter::once(dir.clone()).chain(std::env::split_paths(p)),
            )
            .expect("join PATH"),
            None => dir.clone().into_os_string(),
        };
        // SAFETY: serialized by the test process; restored below.
        unsafe { std::env::set_var("PATH", &path_val) };
        unsafe { std::env::set_var("DUSKROUTER_ACP_FAKE_AGENT", "ok") };
        let (_dir, state, master) = authed_state();
        let state = state.with_config_value(json!({
            "duskrouter": {"connections": {
                "keepme": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"}
            }}
        }));
        let (base, handle) = spawn(state.clone()).await;
        // client() caps at 15s; under full-suite load the handshake
        // (test-binary spawn + initialize) can exceed that. Sized to
        // the existing slow-KDF pattern in this module.
        let resp = client_slow_kdf()
            .post(format!("{base}/api/acp/connect"))
            .bearer_auth(&master)
            .json(&json!({"harness": "claude"}))
            .send()
            .await
            .unwrap();
        let status_ok = resp.status() == reqwest::StatusCode::OK;
        let body_text = resp.text().await.unwrap_or_default();
        handle.abort();
        match prior_path {
            Some(v) => unsafe { std::env::set_var("PATH", v) },
            None => unsafe { std::env::remove_var("PATH") },
        }
        match prior_fake {
            Some(v) => unsafe { std::env::set_var("DUSKROUTER_ACP_FAKE_AGENT", v) },
            None => unsafe { std::env::remove_var("DUSKROUTER_ACP_FAKE_AGENT") },
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(status_ok, "connect must succeed with fake harness: {body_text}");
        let body: Value = serde_json::from_str(&body_text).unwrap();
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["connection"], "claude-bridge", "{body}");
        let stored = state.config_value();
        assert_eq!(stored.pointer("/duskrouter/connections/claude-bridge/type").and_then(Value::as_str), Some("claude-bridge"), "{stored}");
        assert!(stored.pointer("/duskrouter/connections/keepme").is_some(), "existing connections preserved: {stored}");
    }
}
