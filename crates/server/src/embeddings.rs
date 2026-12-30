//! `POST /v1/embeddings` proxy over configured DuskRouter connections.
//!
//! The requested `model` may be an explicit `"<connection>/<model>"`
//! ref or a bare grouped key (e.g. `embeddinggemma-2`): bare keys
//! expand through `grouping::grouped_members` over the catalog's
//! `models_by_conn()` and walk members in the same direct-group
//! order chat uses (exhausted members demoted, cheapest healthy
//! member first). Fallback happens only before the response commits;
//! every failure maps through the existing `ProxyError` / exhaustion
//! conventions. Upstream bodies are never forwarded on failure, so
//! keys cannot leak through error text.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

use crate::proxy::{error_response, BufferedBody};
use crate::rest;
use crate::upstream::{self, Candidate, ErrorClass, UpstreamError, MAX_UPSTREAM_BODY_BYTES};

/// Shared 60 s rest state for embedding candidates, keyed
/// `"embeddings|<conn>/<model>"` (same posture as audio).
static EMBEDDINGS_REST: rest::RestTracker = rest::RestTracker::new();

// shortcut: per-attempt 30 s. A hung LAN embedding server must fall
// through to the next group member, not pin the request; 30 s is a
// ceiling, not a target.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);

fn trim(s: &str) -> &str {
    s.trim()
}

fn bad_request(message: &str) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        "invalid_request",
        message,
    )
}

fn no_capacity(message: &str) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        "no_capacity",
        message,
    )
}

fn buffered_body(req: &Request<Body>) -> Bytes {
    if let Some(b) = req.extensions().get::<BufferedBody>() {
        return b.0.clone();
    }
    Bytes::new()
}

fn budget_exceeded(reset_s: u64) -> Response {
    let mut resp = error_response(
        StatusCode::PAYMENT_REQUIRED,
        "invalid_request_error",
        "budget_exceeded",
        "API key budget exceeded; retry after period reset",
    );
    resp.headers_mut().remove("x-should-retry");
    if let Ok(v) = HeaderValue::from_str(&reset_s.max(1).to_string()) {
        resp.headers_mut().insert("retry-after", v);
    }
    resp
}

fn check_budget(req: &Request<Body>, runtime: &crate::proxy::ProxyRuntime) -> Result<(), Response> {
    // Fail closed: no verified grant (auth middleware absent/mis-wired)
    // must not fall through to an uncapped check. The `/v1/*` bearer
    // middleware already 401s/403s missing or `can_chat=false` keys.
    let Some(grant) = req.extensions().get::<crate::pipeline::KeyGrant>() else {
        return Err(error_response(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "missing or invalid API key",
        ));
    };
    if let Err(reset_s) = runtime.budget.check_budget(grant) {
        return Err(budget_exceeded(reset_s));
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct EmbRef {
    conn: String,
    model: String,
}

impl EmbRef {
    /// `"<connection>/<model>"` parse (both sides non-empty after
    /// trim), mirroring `audio::AudioRef::parse`.
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let (conn, model) = raw.split_once('/')?;
        let conn = trim(conn);
        let model = trim(model);
        if conn.is_empty() || model.is_empty() {
            return None;
        }
        Some(Self {
            conn: conn.to_string(),
            model: model.to_string(),
        })
    }

    fn display(&self) -> String {
        format!("{}/{}", self.conn, self.model)
    }
}

fn connection_exists(config: &Value, conn: &str) -> bool {
    config
        .pointer("/duskrouter/connections")
        .and_then(|v| v.get(conn))
        .is_some()
}

fn candidate_of(catalog: &crate::catalog::CatalogService, r: &EmbRef) -> Option<Candidate> {
    catalog.candidate(&r.conn, &r.model)
}

/// Embeddings-only gate (HIGH): a candidate may serve `/v1/embeddings`
/// only when its catalog row names an embedding `api` (`"embeddings"`
/// as stored for `embeddinggemma-2`, case-insensitive). Chat and other
/// dialects are dropped so the route never forwards `input` to a chat
/// upstream's `/embeddings` endpoint.
fn is_embedding_candidate(cand: &Candidate) -> bool {
    let meta_api = cand.meta.get("api").and_then(Value::as_str);
    let api = meta_api.or(cand.api.as_deref());
    api.is_some_and(|a| a.to_ascii_lowercase().contains("embedding"))
}

/// Without a catalog there is no `api` to verify; serving is refused
/// later by the empty-candidates path (see `handle_embeddings`).
fn filter_embedding_gate(
    catalog: Option<&crate::catalog::CatalogService>,
    refs: Vec<EmbRef>,
) -> Vec<EmbRef> {
    // Fail closed when no catalog is wired: there is no verified
    // `api="embeddings"` row, so nothing may reach an upstream.
    match catalog {
        Some(catalog) => refs
            .into_iter()
            .filter(|r| candidate_of(catalog, r).is_some_and(|c| is_embedding_candidate(&c)))
            .collect(),
        None => Vec::new(),
    }
}

/// Resolution order (chat parity with `proxy.rs` direct-group walk):
/// 1. explicit `conn/model` whose connection exists → that member only;
/// 2. bare grouped key → `grouping::grouped_members` over
///    `catalog.models_by_conn()`, candidates built from the catalog
///    and filtered by `failover::candidate_eligible`, exhausted
///    share-weight members demoted (cheapest healthy first);
/// 3. lone catalog member serving the bare id (grouping off/split):
///    every connection whose catalog row matches by normalized key,
///    eligible rows only.
fn resolve_candidates(
    config: &Value,
    catalog: Option<&Arc<crate::catalog::CatalogService>>,
    requested: &str,
) -> Result<Vec<EmbRef>, Response> {
    let name = trim(requested.strip_prefix("duskrouter/").unwrap_or(requested));
    if let Some(direct) = EmbRef::parse(name) {
        if connection_exists(config, &direct.conn) {
            return Ok(vec![direct]);
        }
    }
    let Some(catalog) = catalog else {
        return Err(no_capacity("no embedding candidates configured"));
    };
    let by_conn = catalog.models_by_conn();
    let key = crate::config_store::normalized_model_key(name);
    let mut refs: Vec<EmbRef> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let members: Vec<(String, String)> =
        crate::grouping::grouped_members(config, &by_conn, &key).unwrap_or_default();
    for (conn, model) in members {
        let r = EmbRef { conn, model };
        if seen.contains(&r.display()) {
            continue;
        }
        seen.push(r.display());
        refs.push(r);
    }
    if refs.is_empty() {
        // Lone-member fallback: every catalog row matching the bare
        // id by normalized key (grouping off or model split).
        for (conn, models) in &by_conn {
            for model in models {
                if crate::config_store::normalized_model_key(model) == key {
                    let r = EmbRef {
                        conn: conn.clone(),
                        model: model.clone(),
                    };
                    if !seen.contains(&r.display()) {
                        seen.push(r.display());
                        refs.push(r);
                    }
                }
            }
        }
    }
    if refs.is_empty() {
        return Err(no_capacity("no embedding candidates configured"));
    }
    Ok(refs)
}

/// Keep only embedding-eligible members and order them like chat's
/// direct-group walk: exhausted share-weight members (weight 0,
/// the `weight_exhausted` predicate) demoted behind healthy ones,
/// then cheapest-first by `cost_per_1k` (unknown costs last).
///
/// `failover::candidate_eligible` is a CHAT check and rejects
/// `api` containing "embedding" by design, so it must not gate this
/// route. Admission here is: embedding `api` + not explicitly
/// ineligible (`eligible=false` / `apiUnknown=true` / `:batch`).
fn order_candidates(catalog: &crate::catalog::CatalogService, refs: Vec<EmbRef>) -> Vec<EmbRef> {
    let mut live: Vec<(EmbRef, Candidate)> = Vec::new();
    for r in refs {
        if let Some(cand) = candidate_of(catalog, &r) {
            // Embeddings-only gate inside ordering too: never serve a
            // chat-dialect candidate from `/v1/embeddings`.
            if is_embedding_candidate(&cand) && embedding_eligible(&cand) {
                live.push((r, cand));
            }
        }
    }
    live.sort_by(|a, b| {
        let ea = weight_exhausted(&a.1);
        let eb = weight_exhausted(&b.1);
        ea.cmp(&eb).then_with(|| {
            let ca = a.1.r.cost_per_1k;
            let cb = b.1.r.cost_per_1k;
            match (ca, cb) {
                (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
        })
    });
    live.into_iter().map(|(r, _)| r).collect()
}

/// Embeddings admission predicate: the chat walk's ineligibility
/// stamps (`eligible=false`, `apiUnknown=true`, `:batch` rows) still
/// exclude, but the chat walk's embedding/systemone dialect rejection
/// does not apply here — only `is_embedding_candidate` gates dialect.
fn embedding_eligible(cand: &Candidate) -> bool {
    if crate::gui::is_batch_model(&cand.r.model) {
        return false;
    }
    cand.meta.get("eligible").and_then(Value::as_bool) != Some(false)
        && cand.meta.get("apiUnknown").and_then(Value::as_bool) != Some(true)
}

fn weight_exhausted(cand: &Candidate) -> bool {
    cand.meta
        .get("shareWeight")
        .and_then(Value::as_f64)
        .map(|w| w == 0.0)
        .unwrap_or(false)
}

fn emb_rest_key(cand: &EmbRef) -> String {
    format!("embeddings|{}", cand.display())
}

fn wire_name(class: ErrorClass) -> &'static str {
    upstream::class_wire_name(class)
}

/// Reverse of `upstream::class_wire_name`; unknown/empty defaults to Connect.
fn error_class_from_wire(name: &str) -> ErrorClass {
    match name {
        "timeout" => ErrorClass::Timeout,
        "rate_limited" => ErrorClass::RateLimited,
        "auth" => ErrorClass::Auth,
        "quota" => ErrorClass::Quota,
        "model_unavailable" => ErrorClass::ModelUnavailable,
        "bad_request" => ErrorClass::BadRequest,
        "server" => ErrorClass::Server,
        "stream" => ErrorClass::Stream,
        _ => ErrorClass::Connect,
    }
}

/// One considered candidate for the row's `attempts` list.
#[derive(Clone, Debug)]
struct AttemptEntry {
    conn: String,
    model: String,
    error: Option<String>,
}

impl AttemptEntry {
    fn failed(cand: &EmbRef, error: impl Into<String>) -> Self {
        Self {
            conn: cand.conn.clone(),
            model: cand.model.clone(),
            error: Some(error.into()),
        }
    }
    fn resting(cand: &EmbRef) -> Self {
        Self::failed(cand, "resting after recent failure")
    }
    fn succeeded(cand: &EmbRef) -> Self {
        Self {
            conn: cand.conn.clone(),
            model: cand.model.clone(),
            error: None,
        }
    }
    fn to_json(&self) -> Value {
        match &self.error {
            Some(e) => json!({"conn": self.conn, "model": self.model, "error": e}),
            None => json!({"conn": self.conn, "model": self.model}),
        }
    }
}

fn emb_rule(attempts: &[AttemptEntry], served_idx: usize) -> &'static str {
    if served_idx == 0 && attempts.len() == 1 {
        "embeddings-first"
    } else {
        "embeddings-fallback"
    }
}

fn all_resting_errors(candidates: &[EmbRef]) -> Vec<UpstreamError> {
    candidates
        .iter()
        .map(|cand| {
            let key = emb_rest_key(cand);
            let reason = EMBEDDINGS_REST.reason(&key).unwrap_or_else(|| "connect".to_string());
            let class = error_class_from_wire(&reason);
            UpstreamError::new(class, "candidate resting after recent failure")
        })
        .collect()
}

fn candidate_base(config: &Value, cand: &EmbRef) -> Option<String> {
    let target = Candidate {
        r: autorouter_core_impl::ModelRef {
            provider: cand.conn.clone(),
            model: cand.model.clone(),
            variant: None,
            cost_per_1k: None,
        },
        ..Default::default()
    };
    let base = upstream::connection_base_url(config, &target).filter(|s| !trim(s).is_empty())?;
    Some(trim(&base).trim_end_matches('/').to_string())
}

fn join(base: &str, suffix: &str) -> String {
    format!("{}{suffix}", trim(base).trim_end_matches('/'))
}

fn upstream_key(runtime: &crate::proxy::ProxyRuntime, cand: &EmbRef) -> Option<String> {
    let target = Candidate {
        r: autorouter_core_impl::ModelRef {
            provider: cand.conn.clone(),
            model: cand.model.clone(),
            variant: None,
            cost_per_1k: None,
        },
        ..Default::default()
    };
    runtime
        .upstream_keys
        .as_ref()
        .and_then(|k| k.upstream_key(&cand.conn, &target))
        .filter(|s| !trim(s).is_empty())
}

fn apply_auth(headers: &mut HeaderMap, key: &Option<String>) {
    // Cloudflare-fronted upstreams can reject UA-less requests
    // (error 1010); reqwest sends none by default here. Neutral UA
    // only — never a branded DuskRouter fingerprint (audio parity).
    if let Ok(v) = HeaderValue::from_str("node-fetch/2.6.9") {
        headers.insert("user-agent", v);
    }
    let Some(k) = key else { return };
    if let Ok(v) = HeaderValue::from_str(&format!("Bearer {k}")) {
        headers.insert("authorization", v);
    }
}

fn exhausted_response(errors: &[UpstreamError]) -> Response {
    let bad_request_seen = errors.iter().any(|e| e.class == ErrorClass::BadRequest);
    let err = crate::proxy::exhaustion_response(errors, false, bad_request_seen);
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
    let mut resp = error_response(status, err.ty, err.code, &err.message);
    if let Some(ra) = err.retry_after {
        if let Ok(v) = HeaderValue::from_str(&ra.to_string()) {
            resp.headers_mut().insert("retry-after", v);
        }
    }
    if !err.should_retry_false {
        resp.headers_mut().remove("x-should-retry");
    }
    resp
}

fn class_for(status: u16) -> ErrorClass {
    match status {
        401 | 403 => ErrorClass::Auth,
        404 => ErrorClass::ModelUnavailable,
        408 => ErrorClass::Timeout,
        429 => ErrorClass::RateLimited,
        400..=499 => ErrorClass::BadRequest,
        _ => ErrorClass::Server,
    }
}

fn set_served(resp: &mut Response, cand: &EmbRef) {
    if let Ok(v) = HeaderValue::from_str(&cand.display()) {
        resp.headers_mut().insert("x-duskrouter-model", v);
    }
}

/// Monotonic suffix so same-millisecond embedding requests cannot
/// collide on `request_id` (settle is idempotent on it and would
/// drop the later row).
static EMB_ROW_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Decision row per embeddings request when a store exists (cheap
/// helper reuse; no embedding pricing, so cost stays empty).
/// Skipped silently without a store — same posture as audio.
#[allow(clippy::too_many_arguments)]
fn record_emb_row(
    runtime: &crate::proxy::ProxyRuntime,
    requested: &str,
    served: Option<&EmbRef>,
    key_id: Option<String>,
    errors: &[UpstreamError],
    sends: usize,
    attempt_entries: &[AttemptEntry],
    latency_ms: Option<i64>,
    rule: Option<&'static str>,
) {
    let Some(store) = runtime.store.as_ref() else { return };
    let last_class = errors.last().map(|e| e.class);
    let attempts = json!({
        "audio": "embeddings",
        "attempts": attempt_entries.iter().map(|e| e.to_json()).collect::<Vec<_>>(),
        "sends": sends,
    });
    let input = crate::pipeline::SettlementInput {
        now_ms: crate::upstream::now_ms(),
        request_id: format!(
            "emb-{}-{}",
            crate::upstream::now_ms(),
            EMB_ROW_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ),
        session_id: None,
        router_key: "embeddings".to_string(),
        model_requested: Some(requested.to_string()),
        served: served.map(|c| autorouter_core_impl::ModelRef {
            provider: c.conn.clone(),
            model: c.model.clone(),
            variant: None,
            cost_per_1k: None,
        }),
        hypothetical: None,
        baseline_ref: None,
        tier: Some("embeddings".to_string()),
        cause: Some("embeddings".to_string()),
        rule: rule.map(str::to_string),
        jev_ms: None,
        overhead_ms: None,
        ttft_ms: latency_ms,
        prompt_tokens: 0,
        cached_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 0,
        attempts,
        share: None,
        core_row: None,
        status: if served.is_some() { "ok".to_string() } else { "error".to_string() },
        error_class: last_class.map(|c| upstream::class_wire_name(c).to_string()),
        shadow: false,
        key_id,
        claude_usage: None,
        parent_session_id: None,
        is_child: None,
        purpose: Some("embeddings".to_string()),
        turn_index: None,
        reasoning_tokens: None,
        tool_fail_count: None,
        tool_fail_expected_count: None,
        last_test_outcome: None,
        send_failures: Vec::new(),
        struggle_hit: false,
        struggle_bumped_tier: None,
        verdict_tier: None,
        pre_step_last_ref: None,
        upstream_cost_usd: None,
        go_plan: None,
        is_claude: false,
        is_trial: None,
        trial_propensity: None,
        jev_capture: None,
        ..Default::default()
    };
    let _ = crate::pipeline::settle_decision(store, crate::pipeline::build_decision_row(&input, &Default::default()));
}

fn grant_key_id(req: &Request<Body>) -> Option<String> {
    req.extensions()
        .get::<crate::pipeline::KeyGrant>()
        .and_then(|g| g.key_id.clone())
}

/// Per-key model allowlist (12-28): a key restricted to a bare
/// grouped key may use any member of that group (bare-key normalized
/// match, `conn/model` exact match allowed too). Nothing surviving
/// the filter means the key is refused 403.
fn filter_emb_candidates(
    grant: Option<&crate::pipeline::KeyGrant>,
    candidates: Vec<EmbRef>,
) -> Result<Vec<EmbRef>, Response> {
    let Some(grant) = grant else {
        return Err(error_response(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "missing or invalid API key",
        ));
    };
    if grant.is_unrestricted() {
        return Ok(candidates);
    }
    let allowed: Vec<String> = grant
        .allowed_models
        .iter()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();
    let kept: Vec<EmbRef> = candidates
        .into_iter()
        .filter(|c| {
            let this = c.display();
            allowed.iter().any(|a| {
                a.eq_ignore_ascii_case(&this)
                    || a.eq_ignore_ascii_case(&c.model)
                    || crate::config_store::normalized_model_key(a)
                        == crate::config_store::normalized_model_key(&c.model)
                        && crate::config_store::normalized_model_key(a)
                            == crate::config_store::normalized_model_key(&this)
            })
        })
        .collect();
    if kept.is_empty() {
        return Err(error_response(
            StatusCode::FORBIDDEN,
            "invalid_request_error",
            crate::pipeline::MODEL_NOT_ALLOWED_CODE,
            "this API key may not use this model",
        ));
    }
    Ok(kept)
}

fn grant_of(req: &Request<Body>) -> Option<crate::pipeline::KeyGrant> {
    req.extensions().get::<crate::pipeline::KeyGrant>().cloned()
}

pub async fn handle_embeddings(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let started = std::time::Instant::now();
    let config = state.config_value();
    let runtime = state.proxy_runtime();
    let key_id = grant_key_id(&req);
    let grant = grant_of(&req);
    if let Err(resp) = check_budget(&req, &runtime) {
        record_emb_row(&runtime, "", None, key_id, &[UpstreamError::new(ErrorClass::Quota, "budget exceeded")], 0, &[], None, None);
        return resp;
    }
    let body_bytes = buffered_body(&req);
    let body: Value = match serde_json::from_slice::<Value>(&body_bytes) {
        Ok(v) if v.is_object() => v,
        _ => {
            record_emb_row(&runtime, "", None, key_id, &[UpstreamError::new(ErrorClass::BadRequest, "request body must be JSON object")], 0, &[], None, None);
            return bad_request("request body must be JSON object");
        }
    };
    let requested = match body.get("model").and_then(Value::as_str).map(trim).filter(|s| !s.is_empty()) {
        Some(m) => m.to_string(),
        None => {
            record_emb_row(&runtime, "", None, key_id, &[UpstreamError::new(ErrorClass::BadRequest, "`model` required")], 0, &[], None, None);
            return bad_request("`model` required");
        }
    };
    if body.get("input").is_none() {
        record_emb_row(&runtime, &requested, None, key_id, &[UpstreamError::new(ErrorClass::BadRequest, "`input` required")], 0, &[], None, None);
        return bad_request("`input` required");
    }
    let resolved = match resolve_candidates(&config, runtime.catalog.as_ref(), &requested) {
        Ok(v) => v,
        Err(resp) => {
            record_emb_row(&runtime, &requested, None, key_id, &[UpstreamError::new(ErrorClass::Connect, "no embedding candidates")], 0, &[], None, None);
            return resp;
        }
    };
    // Embeddings-only gate BEFORE the key allowlist: unrestricted callers
    // (and restricted ones) must never reach a chat-dialect candidate;
    // drop non-embedding refs, then the empty path below returns the
    // honest no_capacity error. No catalog -> no verified api -> the
    // same empty path (fail closed).
    let resolved = filter_embedding_gate(runtime.catalog.as_ref().map(|c| c.as_ref()), resolved);
    if resolved.is_empty() {
        record_emb_row(&runtime, &requested, None, key_id, &[UpstreamError::new(ErrorClass::Connect, "no embedding candidates")], 0, &[], None, None);
        return no_capacity("no embedding candidates configured");
    }
    // Filter by the key allowlist BEFORE catalog eligibility so a
    // restricted key naming the grouped bare key still reaches its
    // members; eligibility/order run only over survivors.
    let resolved = match filter_emb_candidates(grant.as_ref(), resolved) {
        Ok(v) => v,
        Err(resp) => {
            record_emb_row(&runtime, &requested, None, key_id, &[UpstreamError::new(ErrorClass::BadRequest, "model not allowed for this key")], 0, &[], None, None);
            return resp;
        }
    };
    // Defense in depth: `filter_embedding_gate` already dropped every
    // non-embedding ref, so re-applying the gate here is a no-op in
    // production; keep the ordering helper's eligibility filter honest
    // by re-checking inside `order_candidates` callers.
    let candidates = match runtime.catalog.as_ref() {
        Some(catalog) => order_candidates(catalog, resolved),
        None => resolved,
    };
    if candidates.is_empty() {
        record_emb_row(&runtime, &requested, None, key_id, &[UpstreamError::new(ErrorClass::Connect, "no eligible embedding candidates")], 0, &[], None, None);
        return no_capacity("no embedding candidates configured");
    }
    // All-resting fail-fast: no upstream call when every candidate
    // is resting (pinned explicit refs included — same posture as
    // audio speech).
    let mut attempt_entries: Vec<AttemptEntry> = Vec::new();
    let sends: usize = 0;
    let any_live = candidates
        .iter()
        .any(|c| !EMBEDDINGS_REST.is_resting(&emb_rest_key(c)));
    if !any_live {
        for c in &candidates {
            attempt_entries.push(AttemptEntry::resting(c));
        }
        let rerrs = all_resting_errors(&candidates);
        record_emb_row(&runtime, &requested, None, key_id, &rerrs, 0, &attempt_entries, None, None);
        return exhausted_response(&rerrs);
    }
    let _ = sends;
    let mut errors: Vec<UpstreamError> = Vec::new();
    let mut sends: usize = 0;
    for cand in &candidates {
        if EMBEDDINGS_REST.is_resting(&emb_rest_key(cand)) {
            attempt_entries.push(AttemptEntry::resting(cand));
            continue;
        }
        let Some(base) = candidate_base(&config, cand) else {
            // Missing connection/config error: never rested.
            attempt_entries.push(AttemptEntry::failed(cand, wire_name(ErrorClass::Connect)));
            errors.push(UpstreamError::new(
                ErrorClass::Connect,
                format!("unknown connection `{}`", cand.conn),
            ));
            continue;
        };
        let url = join(&base, "/embeddings");
        let mut payload = body.clone();
        payload["model"] = json!(cand.model);
        // SSRF pin parity with chat/audio: per-candidate resolved+vetted
        // DNS pin (hostname URL kept for TLS). Pin failure is a
        // candidate failure, recorded like any other attempt.
        let client = match upstream::pinned_http_client_for_url(&url).await {
            Ok(c) => c,
            Err(e) => {
                // SSRF-pin failure: pre-request, never rested.
                attempt_entries.push(AttemptEntry::failed(cand, wire_name(e.class)));
                errors.push(e);
                continue;
            }
        };
        let mut headers = HeaderMap::new();
        apply_auth(&mut headers, &upstream_key(&runtime, cand));
        let attempt = async {
            let resp = client
                .post(&url)
                .headers(headers)
                .json(&payload)
                .send()
                .await
                .map_err(|e| {
                    let class = if e.is_timeout() {
                        ErrorClass::Timeout
                    } else {
                        ErrorClass::Connect
                    };
                    let _ = &e;
                    UpstreamError::new(class, "upstream connect failed")
                })?;
            let status = resp.status().as_u16();
            // Bounded read: never buffer an unbounded upstream body.
            let mut buf: Vec<u8> = Vec::new();
            let mut body_stream = resp.bytes_stream();
            while let Some(chunk) = futures_util::StreamExt::next(&mut body_stream).await {
                let chunk = chunk.map_err(|_| {
                    UpstreamError::new(ErrorClass::Stream, "upstream body failed")
                })?;
                if buf.len().saturating_add(chunk.len()) > MAX_UPSTREAM_BODY_BYTES {
                    return Err(UpstreamError::new(
                        ErrorClass::Stream,
                        "upstream body too large",
                    ));
                }
                buf.extend_from_slice(&chunk);
            }
            if !(200..300).contains(&status) {
                return Err(UpstreamError::at(status, class_for(status), "upstream embeddings failed"));
            }
            Ok(buf)
        };
        match tokio::time::timeout(ATTEMPT_TIMEOUT, attempt).await {
            Ok(Ok(bytes)) => {
                EMBEDDINGS_REST.clear(&emb_rest_key(cand));
                attempt_entries.push(AttemptEntry::succeeded(cand));
                let served_idx = attempt_entries.len() - 1;
                let latency_ms = started.elapsed().as_millis() as i64;
                let mut out = bytes.into_response();
                out.headers_mut().insert(
                    "content-type",
                    HeaderValue::from_static("application/json"),
                );
                set_served(&mut out, cand);
                record_emb_row(&runtime, &requested, Some(cand), key_id.clone(), &errors, sends + 1, &attempt_entries, Some(latency_ms), Some(emb_rule(&attempt_entries, served_idx)));
                return out;
            }
            Ok(Err(e)) => {
                EMBEDDINGS_REST.mark_reason(&emb_rest_key(cand), wire_name(e.class));
                attempt_entries.push(AttemptEntry::failed(cand, wire_name(e.class)));
                sends += 1;
                errors.push(e);
            }
            Err(_) => {
                let e = UpstreamError::new(ErrorClass::Timeout, "upstream embeddings timed out");
                EMBEDDINGS_REST.mark_reason(&emb_rest_key(cand), wire_name(e.class));
                attempt_entries.push(AttemptEntry::failed(cand, wire_name(e.class)));
                sends += 1;
                errors.push(e);
            }
        }
    }
    record_emb_row(&runtime, &requested, None, key_id, &errors, sends, &attempt_entries, None, None);
    exhausted_response(&errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::{connection_defaults, ConnectionKind};
    use crate::store::{CatalogRow, Store};
    use serde_json::{json, Value};
    use std::sync::Arc;
    use tempfile::TempDir;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CLIENT_KEY: &str = "sk-dkr-emb-t4";
    const A_KEY: &str = "sk-a-t4";

    fn emb_row(conn: &str, model: &str, api: &str, eligible: bool) -> CatalogRow {
        CatalogRow {
            conn: conn.to_string(),
            model: model.to_string(),
            dialect: Some("openai".to_string()),
            context_window: Some(8192),
            caps_extra_json: Some(
                json!({
                    "api": api,
                    "apiSource": "catalog",
                    "apiUnknown": false,
                    "eligible": eligible,
                    "supportsOutputConfigEffort": false,
                })
                .to_string(),
            ),
            ..Default::default()
        }
    }

    fn emb_config(a_base: &str, b_base: Option<&str>) -> Value {
        emb_config_ids("con-a", "con-b", a_base, b_base)
    }

    fn emb_config_ids(a_id: &str, b_id: &str, a_base: &str, b_base: Option<&str>) -> Value {
        let mut conns = serde_json::Map::new();
        conns.insert(
            a_id.to_string(),
            json!({"type": "custom", "baseUrl": a_base}),
        );
        if let Some(b) = b_base {
            conns.insert(
                b_id.to_string(),
                json!({"type": "custom", "baseUrl": b}),
            );
        }
        json!({"version": 1, "duskrouter": {"connections": Value::Object(conns)}})
    }

    async fn emb_state(
        dir: &TempDir,
        config: Value,
        catalog: Arc<crate::catalog::CatalogService>,
        with_store: bool,
    ) -> crate::AppState {
        emb_state_keys(dir, config, catalog, with_store, &["con-a", "con-b"]).await
    }

    async fn emb_state_keys(
        dir: &TempDir,
        config: Value,
        catalog: Arc<crate::catalog::CatalogService>,
        with_store: bool,
        conn_ids: &[&str],
    ) -> crate::AppState {
        let state = crate::AppState::new();
        let mut keys = std::collections::BTreeMap::new();
        for id in conn_ids {
            keys.insert(id.to_string(), A_KEY.to_string());
        }
        let mut rt = crate::proxy::ProxyRuntime::default();
        rt.upstream_keys = Some(Arc::new(upstream::StaticUpstreamKeys(keys)));
        rt.catalog = Some(catalog);
        if with_store {
            rt.store = Some(Arc::new(Store::open(dir.path()).unwrap()));
        }
        state.set_proxy_runtime(rt);
        state.with_config_value(config)
    }

    fn emb_catalog(dir: &TempDir, rows: Vec<CatalogRow>, bases: Vec<(&str, &str)>) -> Arc<crate::catalog::CatalogService> {
        let store = Arc::new(Store::open(dir.path()).unwrap());
        for row in rows {
            store.upsert_catalog_row(row).unwrap();
        }
        let conns: Vec<_> = bases
            .iter()
            .map(|(id, base)| {
                let mut c = connection_defaults(id, &ConnectionKind::Custom);
                c.base_url = format!("{base}/v1");
                c.models_url = format!("{base}/v1/models");
                c
            })
            .collect();
        Arc::new(crate::catalog::CatalogService::new(store, conns))
    }

    fn emb_request(payload: &Value, grant: Option<crate::pipeline::KeyGrant>) -> Request<Body> {
        let bytes = serde_json::to_vec(payload).unwrap();
        let mut req = Request::builder()
            .method("POST")
            .uri("/v1/embeddings")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {CLIENT_KEY}"))
            .body(Body::from(bytes.clone()))
            .unwrap();
        req.extensions_mut()
            .insert(crate::proxy::BufferedBody(Bytes::from(bytes)));
        if let Some(g) = grant {
            req.extensions_mut().insert(g);
        }
        req
    }

    fn unrestricted() -> crate::pipeline::KeyGrant {
        crate::pipeline::KeyGrant::unrestricted(Some("k-t4".into()), true)
    }

    async fn body_json_resp(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    fn emb_rest_clear(conn: &str, model: &str) {
        let r = EmbRef {
            conn: conn.to_string(),
            model: model.to_string(),
        };
        EMBEDDINGS_REST.clear(&emb_rest_key(&r));
    }

    // Unique conn/model pair per test: EMBEDDINGS_REST is a process-global
    // keyed only by conn/model, so parallel tests sharing the old
    // `con-a/embeddinggemma-2` key mark/rest each other mid-test
    // (400 vs 200 flake). `clear_all` is deliberately NOT used: parallel
    // tests clear each other and re-open the same race (jev.rs precedent).
    fn unique_ids(test: &str) -> (String, String, String) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let a_conn = format!("con-a-{test}-{n}");
        let b_conn = format!("con-b-{test}-{n}");
        let model = format!("{test}-{n}");
        (a_conn, b_conn, model)
    }

    #[tokio::test]
    async fn explicit_chat_model_ref_rejected_no_capacity() {
        let dir = TempDir::new().unwrap();
        let a = MockServer::start().await;
        let _guard = Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"embedding": [0.1]}],
                "model": "chat-model",
                "usage": {"prompt_tokens": 1, "total_tokens": 1}
            })))
            .mount(&a)
            .await;
        let catalog = emb_catalog(
            &dir,
            vec![emb_row("con-a", "chat-model", "chat-completions", true)],
            vec![("con-a", &a.uri())],
        );
        let state = emb_state(
            &dir,
            emb_config(&format!("{}/v1", a.uri()), None),
            catalog,
            false,
        )
        .await;
        let payload = json!({"model": "con-a/chat-model", "input": "hello"});
        let req = emb_request(&payload, Some(unrestricted()));
        let resp = handle_embeddings(axum::extract::State(state.clone()), req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let v = body_json_resp(resp).await;
        assert_eq!(v["error"]["code"], json!("no_capacity"));
        let payload = json!({"model": "chat-model", "input": "hello"});
        let req = emb_request(&payload, Some(unrestricted()));
        let resp = handle_embeddings(axum::extract::State(state), req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let v = body_json_resp(resp).await;
        assert_eq!(v["error"]["code"], json!("no_capacity"));
    }

    #[tokio::test]
    async fn bare_group_mixed_chat_and_embedding_keeps_embedding_member() {
        let dir = TempDir::new().unwrap();
        let a = MockServer::start().await;
        let _guard = Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"embedding": [0.2]}],
                "model": "shared",
                "usage": {"prompt_tokens": 1, "total_tokens": 1}
            })))
            .mount(&a)
            .await;
        let (ca, cb, model) = unique_ids("mixed-group");
        let catalog = emb_catalog(
            &dir,
            vec![
                emb_row(&ca, &model, "chat-completions", true),
                emb_row(&cb, &model, "embeddings", true),
            ],
            vec![(&ca, &a.uri()), (&cb, &a.uri())],
        );
        let state = emb_state_keys(
            &dir,
            emb_config_ids(&ca, &cb, &format!("{}/v1", a.uri()), Some(&format!("{}/v1", a.uri()))),
            catalog,
            false,
            &[&ca, &cb],
        )
        .await;
        emb_rest_clear(&cb, &model);
        let payload = json!({"model": model.clone(), "input": "hello"});
        let req = emb_request(&payload, Some(unrestricted()));
        let resp = handle_embeddings(axum::extract::State(state), req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("x-duskrouter-model").unwrap(),
            format!("{cb}/{model}").as_str()
        );
    }

    #[tokio::test]
    async fn unauthenticated_embeddings_returns_neutral_401() {
        let dir = TempDir::new().unwrap();
        let a = MockServer::start().await;
        let catalog = emb_catalog(
            &dir,
            vec![emb_row("con-a", "embeddinggemma-2", "embeddings", true)],
            vec![("con-a", &a.uri())],
        );
        let state = emb_state(&dir, emb_config(&format!("{}/v1", a.uri()), None), catalog, false).await;
        let payload = json!({"model": "embeddinggemma-2", "input": "hello"});
        let req = emb_request(&payload, None);
        let resp = handle_embeddings(axum::extract::State(state), req).await;
        assert_eq!(resp.status(), 401);
        let v = body_json_resp(resp).await;
        assert_eq!(v["error"]["code"], json!("invalid_api_key"));
        assert_eq!(v["error"]["message"], json!("missing or invalid API key"));
    }

    #[tokio::test]
    async fn bare_grouped_key_forwards_verbatim_fields_and_returns_vectors() {
        let dir = TempDir::new().unwrap();
        let a = MockServer::start().await;
        let (ca, _cb, model) = unique_ids("bare-grouped-key");
        let expected = json!({"model": model.clone(), "input": "hello", "dimensions": 3, "encoding_format": "float"});
        let _guard = Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_json(expected.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [{"object": "embedding", "index": 0, "embedding": [0.1, 0.2, 0.3]}],
                "model": "embeddinggemma-2",
                "usage": {"prompt_tokens": 1, "total_tokens": 1}
            })))
            .mount(&a)
            .await;
        let catalog = emb_catalog(
            &dir,
            vec![emb_row(&ca, &model, "embeddings", true)],
            vec![(&ca, &a.uri())],
        );
        let state = emb_state_keys(&dir, emb_config_ids(&ca, "con-b-unused", &format!("{}/v1", a.uri()), None), catalog, false, &[&ca]).await;
        emb_rest_clear(&ca, &model);
        let payload = json!({"model": model.clone(), "input": "hello", "dimensions": 3, "encoding_format": "float"});
        let req = emb_request(&payload, Some(unrestricted()));
        let resp = handle_embeddings(axum::extract::State(state), req).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("x-duskrouter-model").unwrap(), format!("{ca}/{model}").as_str());
        let v = body_json_resp(resp).await;
        assert_eq!(v["data"][0]["embedding"], json!([0.1, 0.2, 0.3]));
        assert_eq!(v["usage"]["total_tokens"], json!(1));
    }

    #[tokio::test]
    async fn explicit_conn_model_ref_forwards_to_that_connection() {
        let dir = TempDir::new().unwrap();
        let a = MockServer::start().await;
        let b = MockServer::start().await;
        let _guard = Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"embedding": [9.0]}],
                "model": "embeddinggemma-2",
                "usage": {"prompt_tokens": 1, "total_tokens": 1}
            })))
            .mount(&a)
            .await;
        let (ca, cb, model) = unique_ids("explicit-conn");
        let catalog = emb_catalog(
            &dir,
            vec![
                emb_row(&ca, &model, "embeddings", true),
                emb_row(&cb, &model, "embeddings", true),
            ],
            vec![(&ca, &a.uri()), (&cb, &b.uri())],
        );
        let state = emb_state_keys(
            &dir,
            emb_config_ids(&ca, &cb, &format!("{}/v1", a.uri()), Some(&format!("{}/v1", b.uri()))),
            catalog,
            false,
            &[&ca, &cb],
        )
        .await;
        emb_rest_clear(&ca, &model);
        emb_rest_clear(&cb, &model);
        let payload = json!({"model": format!("{ca}/{model}"), "input": "hello"});
        let req = emb_request(&payload, Some(unrestricted()));
        let resp = handle_embeddings(axum::extract::State(state), req).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("x-duskrouter-model").unwrap(), format!("{ca}/{model}").as_str());
        let v = body_json_resp(resp).await;
        assert_eq!(v["data"][0]["embedding"], json!([9.0]));
    }

    #[tokio::test]
    async fn upstream_failure_fails_over_to_next_group_member() {
        let dir = TempDir::new().unwrap();
        let a = MockServer::start().await;
        let b = MockServer::start().await;
        let _ga = Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({"error": "boom"})))
            .mount(&a)
            .await;
        let _gb = Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"embedding": [1.0, 2.0]}],
                "model": "embeddinggemma-2",
                "usage": {"prompt_tokens": 2, "total_tokens": 2}
            })))
            .mount(&b)
            .await;
        let (ca, cb, model) = unique_ids("failover");
        let catalog = emb_catalog(
            &dir,
            vec![
                emb_row(&ca, &model, "embeddings", true),
                emb_row(&cb, &model, "embeddings", true),
            ],
            vec![(&ca, &a.uri()), (&cb, &b.uri())],
        );
        let state = emb_state_keys(
            &dir,
            emb_config_ids(&ca, &cb, &format!("{}/v1", a.uri()), Some(&format!("{}/v1", b.uri()))),
            catalog,
            false,
            &[&ca, &cb],
        )
        .await;
        emb_rest_clear(&ca, &model);
        emb_rest_clear(&cb, &model);
        let payload = json!({"model": model.clone(), "input": "hello"});
        let req = emb_request(&payload, Some(unrestricted()));
        let resp = handle_embeddings(axum::extract::State(state), req).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("x-duskrouter-model").unwrap(), format!("{cb}/{model}").as_str());
        let v = body_json_resp(resp).await;
        assert_eq!(v["data"][0]["embedding"], json!([1.0, 2.0]));
        emb_rest_clear(&ca, &model);
        emb_rest_clear(&cb, &model);
    }

    #[tokio::test]
    async fn upstream_error_is_surfaced_not_swallowed() {
        let dir = TempDir::new().unwrap();
        let a = MockServer::start().await;
        let _guard = Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": {"message": "bad input"}})))
            .mount(&a)
            .await;
        let (ca, _cb, model) = unique_ids("upstream-error");
        let catalog = emb_catalog(
            &dir,
            vec![emb_row(&ca, &model, "embeddings", true)],
            vec![(&ca, &a.uri())],
        );
        let state = emb_state_keys(&dir, emb_config_ids(&ca, "con-b-unused", &format!("{}/v1", a.uri()), None), catalog, false, &[&ca]).await;
        emb_rest_clear(&ca, &model);
        let payload = json!({"model": model.clone(), "input": "hello"});
        let req = emb_request(&payload, Some(unrestricted()));
        let resp = handle_embeddings(axum::extract::State(state), req).await;
        assert_eq!(resp.status(), 400);
        let v = body_json_resp(resp).await;
        assert_eq!(v["error"]["code"], json!("upstream_bad_request"));
        emb_rest_clear(&ca, &model);
    }

    #[tokio::test]
    async fn missing_model_and_input_are_rejected() {
        let dir = TempDir::new().unwrap();
        let a = MockServer::start().await;
        let catalog = emb_catalog(
            &dir,
            vec![emb_row("con-a", "embeddinggemma-2", "embeddings", true)],
            vec![("con-a", &a.uri())],
        );
        let state = emb_state(&dir, emb_config(&format!("{}/v1", a.uri()), None), catalog, false).await;
        let no_model = emb_request(&json!({"input": "hello"}), Some(unrestricted()));
        let resp = handle_embeddings(axum::extract::State(state.clone()), no_model).await;
        assert_eq!(resp.status(), 400);
        let no_input = emb_request(&json!({"model": "embeddinggemma-2"}), Some(unrestricted()));
        let resp = handle_embeddings(axum::extract::State(state), no_input).await;
        assert_eq!(resp.status(), 400);
    }

    #[test]
    fn emb_ref_parse_matches_audio_shape() {
        let r = EmbRef::parse(" con-a / embeddinggemma-2 ").unwrap();
        assert_eq!(r.display(), "con-a/embeddinggemma-2");
        assert!(EmbRef::parse("embeddinggemma-2").is_none());
        assert!(EmbRef::parse("/m").is_none());
        assert!(EmbRef::parse("c/").is_none());
    }

    #[tokio::test]
    async fn resolution_expands_bare_key_across_connections() {
        let dir = TempDir::new().unwrap();
        let a = MockServer::start().await;
        let b = MockServer::start().await;
        let _ = (&a, &b);
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut ca = connection_defaults("con-a", &ConnectionKind::Custom);
        ca.base_url = format!("{}/v1", a.uri());
        ca.models_url = format!("{}/v1/models", a.uri());
        let mut cb = connection_defaults("con-b", &ConnectionKind::Custom);
        cb.base_url = format!("{}/v1", b.uri());
        cb.models_url = format!("{}/v1/models", b.uri());
        let catalog = Arc::new(crate::catalog::CatalogService::new(store.clone(), vec![ca, cb]));
        store
            .upsert_catalog_row(emb_row("con-a", "embeddinggemma-2", "embeddings", true))
            .unwrap();
        store
            .upsert_catalog_row(emb_row("con-b", "embeddinggemma-2", "embeddings", true))
            .unwrap();
        let config = emb_config(&format!("{}/v1", a.uri()), Some(&format!("{}/v1", b.uri())));
        let refs = resolve_candidates(&config, Some(&catalog), "embeddinggemma-2").unwrap();
        let displays: Vec<String> = refs.iter().map(|r| r.display()).collect();
        assert_eq!(displays.len(), 2, "{displays:?}");
        assert!(displays.contains(&"con-a/embeddinggemma-2".to_string()));
        assert!(displays.contains(&"con-b/embeddinggemma-2".to_string()));
    }
}
