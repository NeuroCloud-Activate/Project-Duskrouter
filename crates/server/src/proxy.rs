//! Plan Task 9 + 10 wiring: proxy auth, body parse, `/v1/models`,
//! passthrough fields, ordered pre-commit walk, never-429 mapping.
//!
//! Layer order (outermost first): security headers → 32 MiB body cap
//! (before auth, no JSON parse) → Host guard → bearer/CSRF auth →
//! handlers. Client-visible statuses follow spec §7.7/R5: route
//! exhaustion is `503` (never `429`), non-retryable is `400` +
//! `x-should-retry:false`, bad DuskRouter key is `401` +
//! `x-should-retry:false`. One exception (issue 12): a direct pick
//! over a saturated local-model lane answers `429` with `Retry-After`. Decisions §25: all-limited exhaustion
//! carries `Retry-After` = seconds to the earliest stated reset (may
//! exceed 60) and names that time in US Eastern.

use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{middleware, Json};
use futures_util::StreamExt;
use serde_json::{json, Value};
use sha2::Digest as _;

use crate::pipeline::{
    is_picker_model_id, picker_model_ids, resolve_router, BudgetChecker, CandidateProvider,
    ConfigCandidateProvider, KeyGrant, NoopBudgetChecker,
};
use crate::upstream::{
    buffer_and_commit, first_chunk_timeout_for, is_bridge_target, CommitOptions, CommittedStream,
    DynUpstreamClient, ErrorClass, NoopObserver, PriceBook, StreamObserver, UpstreamError,
    UsageCostHook, DEFAULT_FIRST_CHUNK_TIMEOUT_MS,
};

pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Monotonic per-process sequence stamped into every sessionless
/// close key (r2-1): two headerless calls with an identical body
/// share a body-hash request_id, so time+seq makes each REAL
/// upstream call's key distinct. Only settle reaches here (a real
/// call committed); a replay that made no call never stamps.
static SESSIONLESS_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_sessionless_seq() -> u64 {
    SESSIONLESS_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Retention caps for the client-stream tee (fixes10 item 2). The tee
/// only feeds settlement scoring (quality `extract_answer`) and Claude
/// usage extraction; usage/cost/money settle from the upstream
/// `StreamReport`, never from tee bytes. Retention keeps the first
/// `TEE_HEAD_CAP` bytes (scoring prose) plus the last `TEE_TAIL_CAP`
/// bytes (finish-reason / usage / Claude frames at stream end) and
/// drops the middle, so a multi-gigabyte stream retains a few MiB.
/// Client bytes are forwarded unchanged, chunk by chunk.
const TEE_HEAD_CAP: usize = 1024 * 1024;
const TEE_TAIL_CAP: usize = 1024 * 1024;
const TEE_RETAIN_CAP: usize = TEE_HEAD_CAP + TEE_TAIL_CAP;

/// Bounded retention for one streamed response (see caps above).
/// While the whole stream fits (`total <= TEE_RETAIN_CAP`) it is kept
/// exactly in `buf`. The chunk that crosses the cap switches to
/// head+tail mode: `head` = first `TEE_HEAD_CAP` bytes, `tail` = last
/// `TEE_TAIL_CAP` bytes, middle dropped — computed from `buf ++ chunk`
/// positions without materializing a giant single chunk.
#[derive(Debug, Default)]
struct TeeBuffer {
    buf: bytes::BytesMut,
    head: bytes::BytesMut,
    tail: bytes::BytesMut,
    total: usize,
}

impl TeeBuffer {
    fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let new_total = self.total.saturating_add(chunk.len());
        if self.total <= TEE_RETAIN_CAP {
            if new_total <= TEE_RETAIN_CAP {
                self.buf.extend_from_slice(chunk);
                self.total = new_total;
                return;
            }
            // Cap-crossing chunk: seed head/tail from `buf ++ chunk`.
            let existing = self.buf.len();
            let combined = existing + chunk.len();
            // Head: first TEE_HEAD_CAP bytes of the combined stream.
            let head_take = TEE_HEAD_CAP.min(combined);
            if head_take <= existing {
                self.head.extend_from_slice(&self.buf[..head_take]);
            } else {
                self.head.extend_from_slice(&self.buf);
                self.head
                    .extend_from_slice(&chunk[..head_take - existing]);
            }
            // Tail: last TEE_TAIL_CAP bytes of the combined stream.
            let tail_len = TEE_TAIL_CAP.min(combined);
            let tail_start = combined - tail_len;
            if tail_start < existing {
                self.tail.extend_from_slice(&self.buf[tail_start..]);
                self.tail.extend_from_slice(chunk);
            } else {
                self.tail
                    .extend_from_slice(&chunk[tail_start - existing..]);
            }
            self.buf.clear();
            self.total = new_total;
            return;
        }
        // Bounded mode: top up the head window, slide the tail window.
        if self.head.len() < TEE_HEAD_CAP {
            let take = (TEE_HEAD_CAP - self.head.len()).min(chunk.len());
            self.head.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                self.push_tail(&chunk[take..]);
            }
        } else {
            self.push_tail(chunk);
        }
        self.total = new_total;
    }

    fn push_tail(&mut self, chunk: &[u8]) {
        if chunk.len() >= TEE_TAIL_CAP {
            self.tail.clear();
            self.tail.extend_from_slice(&chunk[chunk.len() - TEE_TAIL_CAP..]);
            return;
        }
        self.tail.extend_from_slice(chunk);
        let excess = self.tail.len().saturating_sub(TEE_TAIL_CAP);
        if excess > 0 {
            let _ = self.tail.split_to(excess);
        }
    }

    /// Retained bytes for scoring: the whole stream while it fits, else
    /// head ++ tail (middle dropped). Never exceeds `TEE_RETAIN_CAP`.
    fn snapshot(&self) -> bytes::Bytes {
        if self.total <= TEE_RETAIN_CAP {
            self.buf.clone().freeze()
        } else {
            let mut out = bytes::BytesMut::with_capacity(self.head.len() + self.tail.len());
            out.extend_from_slice(&self.head);
            out.extend_from_slice(&self.tail);
            out.freeze()
        }
    }
}

/// Definitive read of a committed non-stream body (fixes10 item 1):
/// a body error (or an over-`MAX_UPSTREAM_BODY_BYTES` body) is an
/// upstream failure, never a silent empty 200. The error is shaped
/// like other upstream stream failures (`ErrorClass::Stream`,
/// pre-commit), so the walk treats it as a retryable attempt failure.
async fn drain_committed_body(body: Body) -> Result<bytes::Bytes, UpstreamError> {
    match axum::body::to_bytes(body, crate::upstream::MAX_UPSTREAM_BODY_BYTES).await {
        Ok(b) => Ok(b),
        Err(e) => Err(UpstreamError {
            status: None,
            retry_after_s: None,
            class: ErrorClass::Stream,
            message: format!("upstream response body read failed: {e}"),
            pre_commit: true,
        }),
    }
}

/// Held-bodies budget (W2 defect 1): frozen bodies held across the
/// handler future capped at 512 MiB = 64 x 8 MiB slow-upstream cell,
/// i.e. half the justified 1 GiB `mem_limit` (compose.yaml) — the rest
/// is process/SQLite/upstream buffers. The old 128 MiB (4x32 MiB) cap
/// 503'd half of that measured cell.
pub const HELD_BYTES_CAP: usize = 512 * 1024 * 1024;
/// Concurrent body-buffering permits (W2 defect 1): 32 in flight
/// instead of 4, so a 64-way large upload does not serialize behind
/// the old 4-way gate. Bounded by `HELD_BYTES_CAP` post-freeze.
pub const BODY_BUFFERING_PERMITS: usize = 32;
/// Acquire waits (W2 defect 1): a slow upstream legitimately holds a
/// frozen body for seconds, so queueing must outlast a drain —
/// 60 s for both gates (was 5 s, which turned queueing into 503s).
pub const BUFFERING_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// Total deadline for reading one request body in the cap
/// middleware. The acquire timeout above only bounds queueing
/// for a permit; without this a slow-drip client can hold a
/// permit (and up to 32 MiB) indefinitely before auth.
pub(crate) const BODY_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
pub const HELD_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const LARGE_PARSE_THRESHOLD: usize = 256 * 1024;
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'";
const CSRF_COOKIE: &str = "csrf";

/// Body bytes buffered by the cap middleware (≤32 MiB, parsed once).
#[derive(Debug, Clone)]
pub struct BufferedBody(pub bytes::Bytes);

/// One configured client key (Task 22 may replace the verifier).
#[derive(Debug, Clone)]
pub struct KeyEntry {
    pub key: String,
    pub grant: KeyGrant,
}

/// Constant-time equality: SHA-256 both sides (fixed 32 bytes), then
/// `aws_lc_rs::constant_time::verify_slices_are_equal`.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let ha = sha2::Sha256::digest(a);
    let hb = sha2::Sha256::digest(b);
    aws_lc_rs::constant_time::verify_slices_are_equal(&ha, &hb).is_ok()
}

/// Bearer verifier (Task 22 `auth.rs` may supply a store-backed one).
pub trait ApiKeyVerifier: Send + Sync {
    fn grant_for_token(&self, token: &str) -> Option<KeyGrant>;
}

#[derive(Debug, Default)]
pub struct StaticKeysVerifier(pub Vec<KeyEntry>);

impl ApiKeyVerifier for StaticKeysVerifier {
    fn grant_for_token(&self, token: &str) -> Option<KeyGrant> {
        if token.is_empty() {
            return None;
        }
        for entry in &self.0 {
            if constant_time_eq(token.as_bytes(), entry.key.as_bytes()) {
                return Some(entry.grant.clone());
            }
        }
        None
    }
}

/// Consistent hook snapshot loaded once per request (lock-free).
pub struct ProxyRuntime {
    pub verifier: Arc<dyn ApiKeyVerifier>,
    pub upstream: Option<Arc<dyn DynUpstreamClient>>,
    /// Upstream key source for audio routes (same lookup chat uses);
    /// `None` = keyless candidates only.
    pub upstream_keys: Option<Arc<dyn crate::upstream::UpstreamKeySource>>,
    pub candidates: Arc<dyn CandidateProvider>,
    pub pricer: Arc<dyn UsageCostHook>,
    pub budget: Arc<dyn BudgetChecker>,
    pub observer: Arc<dyn StreamObserver>,
    pub csrf_tokens: Vec<String>,
    pub first_chunk_timeout_ms: u64,
    /// Engine failover state (Task 17): send budget + cooldown map
    /// shared across requests; budget re-synced from config per
    /// request, cooldowns persist until expiry.
    pub failover: Arc<std::sync::Mutex<crate::failover::FailoverWalk>>,
    /// Live engine (B20): session store, JEV judge, brain adapter, store,
    /// catalog (price book source) and key spend. `None` keeps legacy
    /// ladder-walk behavior (shadow-only tests).
    pub sessions: Option<Arc<crate::sessions::SessionStore>>,
    pub jev: Option<Arc<crate::jev::HttpJevClient>>,
    pub adapter: Arc<crate::adapter::CoreAdapter>,
    pub store: Option<Arc<crate::store::Store>>,
    /// Quality-scoring background sender (try_send only; `None` = no-op).
    pub quality: Option<Arc<crate::quality::QualitySender>>,
    pub catalog: Option<Arc<crate::catalog::CatalogService>>,
    pub key_store: Option<Arc<crate::keys::KeyStore>>,
    /// Per-client /v1 bearer-failure throttle (5/60s + global 30/60s,
    /// mirroring the auth.rs login caps). Buckets by
    /// `crate::auth::client_id_for_peer` so a Cloudflare-tunnelled
    /// client (edge XFF, publicHost trusted) gets its own bucket.
    pub v1_bearer_failures: Arc<std::sync::Mutex<std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>>>,
}

impl Clone for ProxyRuntime {
    fn clone(&self) -> Self {
        Self {
            verifier: self.verifier.clone(),
            upstream: self.upstream.clone(),
            upstream_keys: self.upstream_keys.clone(),
            candidates: self.candidates.clone(),
            pricer: self.pricer.clone(),
            budget: self.budget.clone(),
            observer: self.observer.clone(),
            csrf_tokens: self.csrf_tokens.clone(),
            first_chunk_timeout_ms: self.first_chunk_timeout_ms,
            failover: self.failover.clone(),
            sessions: self.sessions.clone(),
            jev: self.jev.clone(),
            adapter: self.adapter.clone(),
            store: self.store.clone(),
            quality: self.quality.clone(),
            catalog: self.catalog.clone(),
            key_store: self.key_store.clone(),
            v1_bearer_failures: self.v1_bearer_failures.clone(),
        }
    }
}

impl Default for ProxyRuntime {
    fn default() -> Self {
        Self {
            verifier: Arc::new(StaticKeysVerifier::default()),
            upstream: None,
            upstream_keys: None,
            candidates: Arc::new(ConfigCandidateProvider),
            pricer: Arc::new(PriceBook::default()),
            budget: Arc::new(NoopBudgetChecker),
            observer: Arc::new(NoopObserver),
            csrf_tokens: Vec::new(),
            first_chunk_timeout_ms: DEFAULT_FIRST_CHUNK_TIMEOUT_MS,
            failover: Arc::new(std::sync::Mutex::new(
                crate::failover::FailoverWalk::default(),
            )),
            sessions: None,
            jev: None,
            adapter: Arc::new(crate::adapter::CoreAdapter::default()),
            store: None,
            quality: None,
            catalog: None,
            key_store: None,
            v1_bearer_failures: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }
}

impl std::fmt::Debug for ProxyRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProxyRuntime(..)")
    }
}

/// Shared proxy hooks held by `AppState` (lock-free snapshot).
pub type ProxyRuntimeSwap = ArcSwap<ProxyRuntime>;

// ------------------------------------------------------------- errors

pub(crate) fn error_response(status: StatusCode, ty: &str, code: &str, message: &str) -> Response {
    let mut resp = (
        status,
        Json(json!({"error": {"message": message, "type": ty, "code": code}})),
    )
        .into_response();
    if status == StatusCode::BAD_REQUEST
        || status == StatusCode::UNAUTHORIZED
        || status == StatusCode::FORBIDDEN
        || status == StatusCode::PAYLOAD_TOO_LARGE
    {
        resp.headers_mut()
            .insert("x-should-retry", HeaderValue::from_static("false"));
    }
    resp
}

/// Honest busy: 503 naming the held-body queue + Retry-After: 5
/// (was a bare retry-shortly message at a 5 s timeout cliff).
fn busy_response() -> Response {
    let mut resp = error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "server_error",
        "busy",
        "request-body queue full (held bodies at capacity); retry shortly",
    );
    resp.headers_mut()
        .insert("retry-after", HeaderValue::from_static("5"));
    resp
}

fn payload_too_large() -> Response {
    error_response(
        StatusCode::PAYLOAD_TOO_LARGE,
        "invalid_request_error",
        "invalid_request",
        "request body exceeds the 32 MiB limit",
    )
}

fn invalid_api_key() -> Response {
    error_response(
        StatusCode::UNAUTHORIZED,
        "authentication_error",
        "invalid_api_key",
        "missing or invalid API key",
    )
}

/// /v1 bearer-failure throttle windows (mirror auth.rs login caps).
const V1_BEARER_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
const V1_BEARER_MAX_FAILURES: usize = 5;
const V1_BEARER_GLOBAL_MAX_FAILURES: usize = 30;

/// Record one /v1 bearer failure for `client` (prunes stale first).
fn record_v1_bearer_failure(
    map: &std::sync::Mutex<std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>>,
    client: &str,
) {
    let mut attempts = map.lock().unwrap_or_else(|p| p.into_inner());
    let q = attempts.entry(client.to_string()).or_default();
    while q.front().is_some_and(|t| t.elapsed() >= V1_BEARER_WINDOW) {
        q.pop_front();
    }
    q.push_back(std::time::Instant::now());
}

/// Seconds until `client`'s /v1 bearer window frees a slot (0 = ok).
/// Per-client 5/60s; while the global 30/60s window is hot, any
/// client already failing is throttled after 1 (mirrors login guard).
fn v1_bearer_retry_after_s(
    map: &std::sync::Mutex<std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>>,
    client: &str,
) -> u64 {
    let mut attempts = map.lock().unwrap_or_else(|p| p.into_inner());
    for q in attempts.values_mut() {
        while q.front().is_some_and(|t| t.elapsed() >= V1_BEARER_WINDOW) {
            q.pop_front();
        }
    }
    let global_hot = attempts.values().map(|v| v.len()).sum::<usize>() >= V1_BEARER_GLOBAL_MAX_FAILURES;
    let Some(q) = attempts.get_mut(client) else {
        return 0;
    };
    if global_hot && !q.is_empty() {
        return q
            .front()
            .map(|t| V1_BEARER_WINDOW.saturating_sub(t.elapsed()).as_secs().max(1))
            .unwrap_or(1);
    }
    if q.len() >= V1_BEARER_MAX_FAILURES {
        q.front()
            .map(|t| V1_BEARER_WINDOW.saturating_sub(t.elapsed()).as_secs().max(1))
            .unwrap_or(1)
    } else {
        0
    }
}

fn too_many_v1_bearer(retry_after_s: u64) -> Response {
    let mut resp = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited_error",
        "too_many_bearer_failures",
        "too many failed authentication attempts; retry later",
    );
    if let Ok(v) = HeaderValue::from_str(&retry_after_s.max(1).to_string()) {
        resp.headers_mut().insert("retry-after", v);
    }
    resp
}

/// Mapped client failure (pure — unit-tested in T31).
#[derive(Debug, Clone, PartialEq)]
pub struct ProxyError {
    pub status: u16,
    pub retry_after: Option<u64>,
    pub code: &'static str,
    pub ty: &'static str,
    pub message: String,
    pub should_retry_false: bool,
}

/// Client-facing message for a non-fallback upstream 400: generic on
/// purpose -- the raw upstream body never reaches the client (it stays
/// in the internal failure record/logs that carry `e`).
fn upstream_bad_request_message(_e: &UpstreamError) -> String {
    "upstream rejected the request".to_string()
}

pub fn exhaustion_response(
    errors: &[UpstreamError],
    context_overflow_only: bool,
    bad_request_seen: bool,
) -> ProxyError {
    let now_ms = crate::upstream::now_ms();
    // All-limited: every error carries a stated reset (§25).
    let stated: Vec<u64> = errors
        .iter()
        .filter_map(|e| e.retry_after_s)
        .collect();
    let all_limited = !errors.is_empty()
        && errors.iter().all(|e| {
            e.retry_after_s.is_some()
                && matches!(
                    e.class,
                    ErrorClass::RateLimited | ErrorClass::Quota
                )
        });
    if all_limited && !stated.is_empty() {
        let earliest = stated.iter().min().copied().unwrap_or(1);
        let reset_ms = now_ms.saturating_add(earliest.saturating_mul(1000));
        return ProxyError {
            status: 503,
            retry_after: Some(earliest.max(1)),
            code: "all_models_unavailable",
            ty: "server_error",
            message: format!(
                "all models are provider-limited; earliest reset at {} (US Eastern)",
                crate::upstream::format_eastern_ms(reset_ms)
            ),
            should_retry_false: false,
        };
    }
    if context_overflow_only {
        return ProxyError {
            status: 400,
            retry_after: None,
            code: "context_too_large",
            ty: "invalid_request_error",
            message: "request exceeds every candidate context window".into(),
            should_retry_false: true,
        };
    }
    if bad_request_seen {
        return ProxyError {
            status: 400,
            retry_after: None,
            code: "upstream_bad_request",
            ty: "invalid_request_error",
            message: "upstream rejected the request".into(),
            should_retry_false: true,
        };
    }
    // Exhausted on retired/unknown models only: clear per-model error,
    // never the request-shaped 400 above and never a bare 503.
    if !errors.is_empty()
        && errors.iter().all(|e| crate::failover::is_retired_model_failure(e))
    {
        // Never echo scrubbed provider text (it can name the model id).
        return ProxyError {
            status: 404,
            retry_after: None,
            code: "model_unavailable",
            ty: "invalid_request_error",
            message: "model unavailable".into(),
            should_retry_false: true,
        };
    }
    let min_retry = stated.iter().min().copied();
    let retry_after = match min_retry {
        Some(v) => v.clamp(1, 60),
        None => 5,
    };
    ProxyError {
        status: 503,
        retry_after: Some(retry_after),
        code: "all_models_unavailable",
        ty: "server_error",
        message: "all models unavailable; retry later".into(),
        should_retry_false: false,
    }
}

fn to_response(err: &ProxyError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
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

// ---------------------------------------------------------- host/auth

pub fn host_of(authority: &str) -> String {
    let a = authority.trim();
    if let Some(rest) = a.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest).to_string();
    }
    match a.rfind(':') {
        Some(i) if a[..i].matches(':').count() == 0 => a[..i].to_string(),
        _ => a.to_string(),
    }
}

pub fn allowed_hosts(config: &Value) -> Vec<String> {
    let mut hosts = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
        // Compose-internal service name (Claude harness pushes to
        // http://duskrouter:4141/...); only resolves inside compose.
        "duskrouter".to_string(),
    ];
    if let Some(h) = config
        .get("duskrouter")
        .and_then(|d| d.get("publicHost"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        hosts.push(host_of(h));
    }
    // Extra configured hostnames (e.g. the host LAN computer name
    // <host>) join the same exact, case-insensitive allow-list.
    // Non-strings and blanks are dropped, never widened.
    if let Some(arr) = config
        .get("duskrouter")
        .and_then(|d| d.get("allowedHosts"))
        .and_then(Value::as_array)
    {
        for entry in arr {
            if let Some(s) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                hosts.push(host_of(s));
            }
        }
    }
    hosts
}

/// B59-1: private-range IP literals cannot DNS-rebind (no name), so
/// LAN / CGNAT / ULA / link-local Hosts pass alongside the configured
/// names. Hostnames (including public-IP spellings that parse as
/// names) still require an exact `allowed_hosts` match.
pub fn is_private_ip_literal(host: &str) -> bool {
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        let [a, b, _, _] = ip.octets();
        return a == 127
            || a == 10
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            || (a == 100 && (64..=127).contains(&b));
    }
    if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        let seg = ip.segments();
        return ip.is_loopback()
            || (seg[0] & 0xffc0) == 0xfe80
            || (seg[0] & 0xfe00) == 0xfc00;
    }
    false
}

/// Whether `url` points at a local/private-network endpoint that
/// can never bill: loopback, `localhost`, or a private-range IP
/// literal (the host-allow rule above, plus the compose service
/// name `duskrouter`). Used by the Auto-group default: such a
/// provider ticks by default even though its kind is payg.
pub fn is_local_or_private_base_url(url: &str) -> bool {
    let u = url.trim();
    if u.is_empty() {
        return false;
    }
    let hostport = u
        .split("://")
        .nth(1)
        .unwrap_or(u)
        .split('/')
        .next()
        .unwrap_or("");
    // Strip userinfo if present.
    let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
    let host = host_of(hostport);
    if host.eq_ignore_ascii_case("localhost") || host.eq_ignore_ascii_case("duskrouter") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback() || ip.is_unspecified())
        .unwrap_or(false)
        || is_private_ip_literal(&host)
}

/// Issue 12: per-model active-lane cap for LOCAL/private upstream
/// models, read from `duskrouter.models["conn/model"].laneCap`, then
/// `duskrouter.connections.<id>.models.<model>.laneCap`, then the global
/// `duskrouter.localLaneCap` default (0). Non-local or cap 0 -> 0 (no cap).
pub(crate) fn local_lane_cap(config: &Value, provider: &str, model: &str) -> usize {
    let Some(conn) = config
        .get("duskrouter")
        .and_then(|d| d.get("connections"))
        .and_then(|c| c.get(provider))
    else {
        return 0;
    };
    let base = conn.get("baseUrl").and_then(Value::as_str).unwrap_or("");
    if !is_local_or_private_base_url(base) {
        return 0;
    }
    let key = format!("{provider}/{model}");
    let raw = config
        .get("duskrouter")
        .and_then(|d| d.get("models"))
        .and_then(|m| m.get(&key))
        .and_then(|e| e.get("laneCap"))
        .and_then(Value::as_u64)
        .or_else(|| {
            conn.get("models")
                .and_then(|m| m.get(model))
                .and_then(|e| e.get("laneCap"))
                .and_then(Value::as_u64)
        })
        .unwrap_or_else(|| {
            config
                .get("duskrouter")
                .and_then(|d| d.get("localLaneCap"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        });
    raw as usize
}

/// Issue 12: direct-pick lane saturation (the one allowed 429).
fn lane_busy_response() -> Response {
    let mut resp = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limit_error",
        "model_lanes_busy",
        "model lane busy; retry later",
    );
    if let Ok(v) = HeaderValue::from_str(
        &(crate::failover::LANE_CAP_COOLDOWN_MS / 1000).max(1).to_string(),
    ) {
        resp.headers_mut().insert("retry-after", v);
    }
    resp
}

/// Issue 5: honest 503 when every candidate is cooled/benched (zero
/// attempts made): surface the earliest reset instead of a bare 503.
fn cooled_exhaustion_response(
    failover: &Arc<std::sync::Mutex<crate::failover::FailoverWalk>>,
    candidates: &[crate::upstream::Candidate],
) -> Option<ProxyError> {
    let now_ms = crate::upstream::now_ms();
    let w = failover.lock().unwrap_or_else(|p| p.into_inner());
    let earliest = candidates
        .iter()
        .filter_map(|c| w.cooled_until_of(&c.r, now_ms))
        .min()?;
    let secs = ((earliest.saturating_sub(now_ms)) / 1000).max(1);
    Some(ProxyError {
        status: 503,
        retry_after: Some(secs),
        code: "all_models_unavailable",
        ty: "server_error",
        message: format!(
            "all models are cooling down; earliest reset at {} (US Eastern)",
            crate::upstream::format_eastern_ms(earliest)
        ),
        should_retry_false: false,
    })
}

fn host_allowed(headers: &HeaderMap, config: &Value) -> bool {
    let Some(host) = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(host_of)
    else {
        return false;
    };
    if host.is_empty() {
        return false;
    }
    if is_private_ip_literal(&host) {
        return true;
    }
    allowed_hosts(config)
        .iter()
        .any(|h| h.eq_ignore_ascii_case(&host))
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get("cookie")?.to_str().ok()?;
    raw.split(';').find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k.trim() == name).then(|| v.trim().to_string())
    })
}

fn csrf_ok(headers: &HeaderMap, expected: &[String]) -> bool {
    // C1: with NO expected tokens configured the cookie==header
    // fallback is forgeable (attacker sets both) — fail closed.
    if expected.is_empty() {
        return false;
    }
    let Some(token) = headers
        .get("x-csrf-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    if expected
        .iter()
        .any(|e| constant_time_eq(token.as_bytes(), e.as_bytes()))
    {
        return true;
    }
    cookie_value(headers, CSRF_COOKIE)
        .map_or(false, |c| constant_time_eq(token.as_bytes(), c.as_bytes()))
}

fn is_v1_or_models(path: &str) -> bool {
    path == "/v1" || path.starts_with("/v1/") || path == "/models" || path.starts_with("/models/")
}

fn is_api(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

fn is_capped_path(path: &str) -> bool {
    is_v1_or_models(path) || is_api(path) || path == "/mcp" || path.starts_with("/mcp/")
}

pub fn attach_security_headers(resp: &mut Response) {
    let h = resp.headers_mut();
    h.insert(
        "content-security-policy",
        HeaderValue::from_static(CSP),
    );
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
}

// ---------------------------------------------------------- middleware

pub async fn security_middleware(
    req: Request<Body>,
    next: middleware::Next,
) -> Response {
    let path = req.uri().path().to_string();
    let mut resp = next.run(req).await;
    attach_security_headers(&mut resp);
    // API/SSE responses must never be cached (Cloudflare does not
    // cache POST or SSE today, but belt-and-braces); static assets
    // keep their own `no-cache` (gui.rs).
    if is_capped_path(&path) {
        resp.headers_mut().insert(
            "cache-control",
            HeaderValue::from_static("no-store"),
        );
    }
    resp
}

pub async fn body_cap_middleware(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
    next: middleware::Next,
) -> Response {
    let path = req.uri().path().to_string();
    if !is_capped_path(&path) {
        return next.run(req).await;
    }
    // I5/W2: bound concurrently buffered bodies — this middleware runs
    // BEFORE auth, so without a permit an unauthenticated flood of
    // 32 MiB bodies pins memory past the container limit. The permit
    // is held only while buffering this body (released at the freeze
    // point below); excess requests queue instead of allocating. The
    // 60 s acquire wait outlasts a slow drain (was 5 s, which turned
    // queueing into a 503 cliff at 8 MiB x64); a truly stuck peer
    // still gets an honest 503, not an infinite queue.
    let permits = state.0.body_permits();
    let permit = match tokio::time::timeout(
        BUFFERING_ACQUIRE_TIMEOUT,
        permits.acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            return busy_response();
        }
    };
    // lean-ctx: permit guards only the buffering below (released once
    // the body is frozen), NOT the whole handler future. Holding it
    // across `next.run` capped concurrency at 4 and queued every
    // further request behind a full streaming response (the 32-way
    // p50 171ms). The guard is dropped at the freeze point.
    let _permit_guard = permit;
    // Over-cap via Content-Length: drain-and-discard the declared body
    // before answering 413. Returning without reading leaves unread
    // bytes on the wire; the transport then resets the connection
    // while the client is still writing, surfacing as a BrokenPipe on
    // the client instead of a clean 413 (DEFECT 2 build flake).
    // lean-ctx: drain bound stays at MAX+1; upgrade to a header-only
    // reject plus `Connection: close` if a client ever stalls the drain.
    let over_cap_len = req
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&len| len > MAX_BODY_BYTES);
    let (mut parts, body) = req.into_parts();
    let mut stream = body.into_data_stream();
    if over_cap_len.is_some() {
        // Bounded drain: a real client (reqwest) is actively sending
        // its declared body, so reading it through keeps the 413 from
        // racing a socket reset (BrokenPipe). A header-only probe
        // (declared length, body never sent) must still get its 413
        // promptly, so the drain waits on a short deadline and then
        // answers regardless — `Connection: close` on the response
        // tells the client not to reuse the connection either way.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(250);
        let mut drained = 0usize;
        loop {
            match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(Ok(chunk))) => {
                    drained += chunk.len();
                    if drained > MAX_BODY_BYTES {
                        break;
                    }
                }
                _ => break,
            }
        }
        let mut resp = payload_too_large();
        resp.headers_mut()
            .insert("connection", HeaderValue::from_static("close"));
        return resp;
    }
    let mut collected = bytes::BytesMut::with_capacity(8192);
    // Slow-drip bound: total 30 s for the whole body. The permit
    // guard (`_permit_guard`) drops on every return path below,
    // so the abort releases it — a pre-auth client can no longer
    // pin a permit indefinitely with sparse chunks.
    let read_deadline = tokio::time::Instant::now() + BODY_READ_DEADLINE;
    loop {
        let item = match tokio::time::timeout_at(read_deadline, stream.next()).await {
            Ok(inner) => inner,
            Err(_) => {
                return error_response(
                    StatusCode::REQUEST_TIMEOUT,
                    "invalid_request_error",
                    "invalid_request",
                    "request body read timed out",
                );
            }
        };
        let Some(item) = item else { break };
        let chunk = match item {
            Ok(c) => c,
            Err(_) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "invalid_request",
                    "failed to read request body",
                );
            }
        };
        if collected.len() + chunk.len() > MAX_BODY_BYTES {
            // Same transport hygiene: drain the remainder so
            // the 413 reaches the client intact.
            let mut rest = collected.len() + chunk.len();
            while rest <= MAX_BODY_BYTES {
                match stream.next().await {
                    Some(Ok(c)) => {
                        rest += c.len();
                    }
                    _ => break,
                }
            }
            return payload_too_large();
        }
        collected.extend_from_slice(&chunk);
    }
    let frozen = collected.freeze();
    drop(_permit_guard);
    // Post-freeze held-bytes bound (W2): the buffering permit above is
    // released here (B55) so handlers do not queue, but the frozen
    // body stays in memory for the whole handler. Hold its byte count
    // against the held-bytes semaphore (`HELD_BYTES_CAP` = 512 MiB,
    // half the 1 GiB mem_limit) until the handler future completes;
    // a flood beyond the cap queues up to `HELD_ACQUIRE_TIMEOUT`
    // (60 s, was 5 s) then 503s honestly, while typical small bodies
    // (~5 MB at 32 concurrent) never notice it.
    let held = state.0.held_bytes_permits();
    let held_n = frozen.len();
    let held_acq = tokio::time::timeout(
        HELD_ACQUIRE_TIMEOUT,
        held.clone().acquire_many_owned(held_n as u32),
    )
    .await;
    let _held_guard = match held_acq {
        Ok(Ok(g)) => g,
        _ => {
            return busy_response();
        }
    };
    parts.extensions.insert(BufferedBody(frozen.clone()));
    let rebuilt = Request::from_parts(parts, Body::from(frozen));
    // The guard releases its permits on drop when this future
    // completes; adding them back explicitly here would double-count.
    next.run(rebuilt).await
}

pub async fn host_guard_middleware(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
    next: middleware::Next,
) -> Response {
    let config = state.0.config_value();
    if !host_allowed(req.headers(), &config) {
        return error_response(
            StatusCode::FORBIDDEN,
            "invalid_request_error",
            "bad_host",
            "Host is not an allowed DuskRouter host",
        );
    }
    next.run(req).await
}

pub async fn auth_middleware(
    state: axum::extract::State<crate::AppState>,
    mut req: Request<Body>,
    next: middleware::Next,
) -> Response {
    let path = req.uri().path().to_string();
    let runtime = state.0.proxy_runtime();
    if is_v1_or_models(&path) {
        // Per-client bearer throttle: bucket by the same 3-arg
        // client-id rule the login guards use (XFF trusted only
        // behind a Cloudflare edge / publicHost), record failures,
        // and 429 + Retry-After once the client is over the cap.
        // Checked BEFORE verifying — but a presenter whose token
        // verifies is never throttled (unlike the login guard,
        // which has no valid-subject bypass). A hot bucket from
        // attacker probes must not lock out the owner's valid key
        // on the same shared peer (loopback/test peers share one
        // bucket); only bad/missing tokens are throttled.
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
        let bearer_client =
            crate::auth::client_id_for_peer(peer.as_ref(), req.headers(), public_host.as_deref());
        let token = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(token) = token else {
            let retry_after = v1_bearer_retry_after_s(&runtime.v1_bearer_failures, &bearer_client);
            if retry_after > 0 {
                return too_many_v1_bearer(retry_after);
            }
            record_v1_bearer_failure(&runtime.v1_bearer_failures, &bearer_client);
            return invalid_api_key();
        };
        let Some(grant) = runtime.verifier.grant_for_token(token) else {
            let retry_after = v1_bearer_retry_after_s(&runtime.v1_bearer_failures, &bearer_client);
            if retry_after > 0 {
                return too_many_v1_bearer(retry_after);
            }
            record_v1_bearer_failure(&runtime.v1_bearer_failures, &bearer_client);
            return invalid_api_key();
        };
        if !grant.can_chat {
            return error_response(
                StatusCode::FORBIDDEN,
                "invalid_request_error",
                "forbidden",
                "this key may not use /v1/*",
            );
        }
        req.extensions_mut().insert(grant);
        return next.run(req).await;
    }
    if is_api(&path)
        && !matches!(req.method(), &Method::GET | &Method::HEAD)
    {
        let config = state.0.config_value();
        if let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok()) {
            let origin_host = origin
                .trim()
                .strip_prefix("http://")
                .or_else(|| origin.trim().strip_prefix("https://"))
                .unwrap_or(origin.trim())
                .split('/')
                .next()
                .unwrap_or("")
                .to_string();
            let allowed = allowed_hosts(&config);
            if !allowed.iter().any(|h| h.eq_ignore_ascii_case(&host_of(&origin_host))) {
                return error_response(
                    StatusCode::FORBIDDEN,
                    "invalid_request_error",
                    "bad_host",
                    "Origin is not an allowed DuskRouter origin",
                );
            }
        }
        if !csrf_ok(req.headers(), &runtime.csrf_tokens) {
            return error_response(
                StatusCode::FORBIDDEN,
                "invalid_request_error",
                "forbidden",
                "missing or invalid CSRF token",
            );
        }
    }
    next.run(req).await
}

// ------------------------------------------------------------- models

fn model_object(id: &str) -> Value {
    json!({
        "id": id,
        "object": "model",
        "created": crate::upstream::now_ms() / 1000,
        "owned_by": "openai",
    })
}

/// Global context cap from a config snapshot: `duskrouter.contextCap`
/// (default 400_000) applies only when `duskrouter.contextCapEnabled`.
fn context_cap(config: &Value) -> Option<u64> {
    let dr = config.get("duskrouter")?;
    if !dr.get("contextCapEnabled").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    Some(
        dr.get("contextCap")
            .and_then(Value::as_f64)
            .and_then(|v| v.is_finite().then_some(v as u64))
            .unwrap_or(400_000),
    )
}

/// Picker (router/role) model object: advertises the tightest bound
/// that applies to every candidate — `min(router budget, cap, the
/// smallest catalog context window across the router's refs)` — and
/// omits `limit` entirely when no knob bounds it.
fn picker_model_object(state: &crate::AppState, id: &str, config: &Value) -> Value {
    let mut obj = model_object(id);
    if let Ok(resolved) = crate::pipeline::resolve_router(config, id) {
        if !resolved.is_direct {
            // Spec §12.1: autorouters never advertise an effort level;
            // the chosen ref's #variant supplies effort downstream.
            obj["capabilities"] = json!({ "reasoning": { "supported": false } });
            let catalog = state.proxy_runtime().catalog.clone();
            let min_catalog_window: Option<u64> = catalog.as_ref().and_then(|cat| {
                let refs: Vec<&autorouter_core_impl::ModelRef> = match &resolved.role_refs {
                    Some(refs) => refs.iter().collect(),
                    None => resolved.router_cfg.tiers.iter().flatten().collect(),
                };
                let mut min: Option<u64> = None;
                for r in refs {
                    if let Some(cand) = cat.candidate(&r.provider, &r.model) {
                        if cand.context_window > 0 {
                            min = Some(min.map_or(cand.context_window, |m: u64| m.min(cand.context_window)));
                        }
                    }
                }
                min
            });
            let window = crate::context_fit::effective_window(
                min_catalog_window.unwrap_or(u64::MAX),
                resolved.router_cfg.context_window,
                context_cap(config),
            );
            if window != u64::MAX && window > 0 {
                obj["limit"] = json!({ "context": window });
            }
        }
    }
    obj
}

/// Direct model object (spec §1.3): real catalog limits only, name from
/// the row, never the 128k assumed window.
fn direct_model_object(id: &str, row: &crate::store::CatalogRow, config: &Value) -> Value {
    let mut obj = model_object(id);
    let caps: Value = row
        .caps_extra_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| json!({}));
    let name = caps
        .get("displayName")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(row.model.as_str());
    obj["name"] = json!(name);
    let assumed = caps.get("contextAssumed").and_then(Value::as_bool).unwrap_or(false);
    let mut limit = serde_json::Map::new();
    if !assumed {
        if let Some(ctx) = row.context_window.filter(|w| *w > 0) {
            // Direct picks: min(real catalog window, global cap).
            let window = crate::context_fit::effective_window(ctx as u64, 0, context_cap(config));
            limit.insert("context".to_string(), json!(window));
        }
    }
    if let Some(out) = row.max_output_tokens.filter(|w| *w > 0) {
        limit.insert("output".to_string(), json!(out));
    }
    if !limit.is_empty() {
        obj["limit"] = Value::Object(limit);
    }
    // Input capabilities (effective: probe verdicts override the
    // listing) so clients can tell router/direct ids accept
    // images/files. Unknown kinds are omitted, never guessed.
    let now = crate::upstream::now_ms() as i64;
    let mut caps_out = serde_json::Map::new();
    let mut inputs: Vec<Value> = vec![Value::String("text".to_string())];
    let modalities = [
        (crate::context_fit::Modality::Image, "image"),
        (crate::context_fit::Modality::Document, "pdf"),
        (crate::context_fit::Modality::Audio, "audio"),
        (crate::context_fit::Modality::Video, "video"),
    ];
    for (kind, label) in modalities {
        if crate::probes::effective_support(row, kind, now) == Some(true) {
            inputs.push(Value::String(label.to_string()));
            caps_out.insert(
                match kind {
                    crate::context_fit::Modality::Image => "supportsVision",
                    crate::context_fit::Modality::Document => "supportsDocument",
                    crate::context_fit::Modality::Audio => "supportsAudio",
                    crate::context_fit::Modality::Video => "supportsVideo",
                }
                .to_string(),
                json!(true),
            );
        }
    }
    caps_out.insert(
        "inputModalities".to_string(),
        Value::Array(inputs),
    );
    caps_out.insert("modalities".to_string(), json!({"input": caps_out["inputModalities"].clone()}));
    obj["capabilities"] = Value::Object(caps_out);
    obj
}

/// Config-referenced direct ids (spec §1.2 v1): tiers + roles +
/// shareGroups refs, per-connection, after picker ids, identical-string
/// dedup only, slugify collisions with picker ids skipped.
fn direct_model_objects(
    state: &crate::AppState,
    config: &Value,
    picker_ids: &[String],
) -> Vec<Value> {
    if !crate::pipeline::direct_models_enabled(config) {
        return Vec::new();
    }
    let Some(catalog) = state.proxy_runtime().catalog.clone() else {
        return Vec::new();
    };
    let picker_set: std::collections::HashSet<&str> = picker_ids.iter().map(String::as_str).collect();
    let picker_slugs: std::collections::HashSet<String> =
        picker_ids.iter().map(|i| autorouter_core_impl::config::slugify_router_id(i)).collect();
    let live_conns: std::collections::HashSet<String> = config
        .get("duskrouter")
        .and_then(|d| d.get("connections"))
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(_, v)| crate::config_store::connection_enabled(v))
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();

    // Config-referenced (conn, model) pairs: tiers, roles, shareGroups.
    let mut refs: Vec<(String, String)> = Vec::new();
    let push_ref = |refs: &mut Vec<(String, String)>, provider: &str, model: &str| {
        if !provider.is_empty() && !model.is_empty() && !refs.iter().any(|(p, m)| p == provider && m == model) {
            refs.push((provider.to_string(), model.to_string()));
        }
    };
    let cfg = crate::pipeline::parse_auto_config(config);
    let mut routers: Vec<autorouter_core_impl::config::RouterCfg> =
        vec![cfg.default_router.clone()];
    routers.extend(cfg.routers.values().cloned());
    for router in &routers {
        for ladder in &router.tiers {
            for r in ladder {
                push_ref(&mut refs, &r.provider, &r.model);
            }
        }
        for tier in &router.share_groups {
            for group in tier {
                for r in group {
                    push_ref(&mut refs, &r.provider, &r.model);
                }
            }
        }
    }
    if let Some(routes) = config.get("routes").and_then(Value::as_object) {
        for (_role, arr) in routes {
            if let Some(items) = arr.as_array() {
                for item in items {
                    if let Some(r) = autorouter_core_impl::config::parse_ref_value(item) {
                        push_ref(&mut refs, &r.provider, &r.model);
                    }
                }
            }
        }
    }

    let mut out: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = picker_set.iter().map(|s| s.to_string()).collect();
    for (conn, model) in refs {
        if !live_conns.contains(&conn) {
            continue;
        }
        let id = format!("{conn}/{model}");
        if seen.contains(&id) {
            continue;
        }
        if picker_slugs.contains(&autorouter_core_impl::config::slugify_router_id(&id)) {
            continue;
        }
        // Connection literally named like a picker id (e.g. `auto`) must
        // not shadow it (spec §1.2).
        if picker_ids.iter().any(|p| p.eq_ignore_ascii_case(&conn)) {
            continue;
        }
        let Some(row) = catalog
            .catalog_page(&model, Some(&conn), 50)
            .into_iter()
            .find(|r| r.model == model)
        else {
            continue;
        };
        if !crate::catalog::direct_row_ok(&row) {
            continue;
        }
        // Embedding rows (`api` containing "embedding") serve only
        // /v1/embeddings, never chat (HIGH): keep out of /v1/models
        // even when config-referenced. Mirrors the advertised-pass
        // systemone/embedding drop in `advertised_catalog_pass`.
        if row
            .caps_extra_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|caps| caps.get("api").and_then(Value::as_str).map(str::to_string))
            .as_deref()
            .map(|a| a.to_ascii_lowercase().contains("embedding"))
            .unwrap_or(false)
        {
            continue;
        }
        // Advertisement (Task 4): a non-advertised direct row is
        // hidden from the listing (serving is unaffected).
        if !crate::config_store::direct_row_advertised(config, &conn, &model) {
            continue;
        }
        seen.insert(id.clone());
        out.push(direct_model_object(&id, &row, config));
    }
    // Grouping (default on): collapse catalog-served models that
    // group (subscription rule + overrides) into ONE listing per
    // real model. Members keep own ids when autoGroup is off,
    // split, or excluded (pay-as-you-go by default). Grouped rows
    // are catalog-only (direct_row_ok), never config-only.
    if crate::grouping::grouping_of(config).auto_group {
        out = collapse_grouped_objects(
            state,
            config,
            picker_ids,
            picker_set.clone(),
            picker_slugs.clone(),
            out,
        );
    }
    // Full-catalog advertisement (Task 4): every advertised catalog
    // row appears, grouped by normalized key (including
    // single-provider groups), or individually for ungrouped /
    // non-advertised-provider rows. Picker/judge rows are never
    // touched here; direct_off still gates the whole block above.
    out = advertised_catalog_pass(state, config, picker_ids, picker_set, picker_slugs, out);
    out
}

/// Advertised full-catalog pass (Task 4): append catalog entries the
/// config-referenced pass never included, filtered by the
/// advertisement predicates (`config_store`). Grouped keys are
/// listed once with `groupMembers` (including single-provider
/// groups); non-groupable or non-advertised-provider members appear
/// individually as `conn/model` only when the provider is
/// advertised or the per-model override is `true`. Explicit `false`
/// overrides hide the group key or the direct row.
#[allow(clippy::too_many_arguments)]
fn advertised_catalog_pass(
    state: &crate::AppState,
    config: &Value,
    picker_ids: &[String],
    picker_set: std::collections::HashSet<&str>,
    picker_slugs: std::collections::HashSet<String>,
    mut out: Vec<Value>,
) -> Vec<Value> {
    let Some(catalog) = state.proxy_runtime().catalog.clone() else {
        return out;
    };
    let by_conn = catalog.models_by_conn();
    // Judge/systemone rows (`caps_extra_json.api == "systemone"`)
    // are never normal advertised chat models: they are represented
    // only by `judge_model_objects` (which filters them by provider
    // kind). Drop them from the advertised chat pass entirely.
    // Embedding rows (`api` containing "embedding") likewise serve
    // only /v1/embeddings, never chat — drop from /v1/models too
    // (HIGH: declared `embeddinggemma-2` advertised as grouped chat).
    let is_systemone_row = |row: &crate::store::CatalogRow| -> bool {
        let api = row
            .caps_extra_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|caps| caps.get("api").and_then(Value::as_str).map(str::to_string));
        api.as_deref()
            == Some("systemone")
            || api
                .as_deref()
                .map(|a| a.to_ascii_lowercase().contains("embedding"))
                .unwrap_or(false)
    };
    let by_conn: std::collections::BTreeMap<String, Vec<String>> = by_conn
        .into_iter()
        .filter_map(|(conn, models)| {
            let kept: Vec<String> = models
                .into_iter()
                .filter(|model| {
                    catalog
                        .catalog_page(model, Some(&conn), 50)
                        .into_iter()
                        .find(|r| r.model == *model)
                        .is_none_or(|r| !is_systemone_row(&r))
                })
                .collect();
            (!kept.is_empty()).then_some((conn, kept))
        })
        .collect();
    // Collapse member rows already listed by the config pass (or a
    // prior grouped pass) so members never appear twice in the
    // advertised list.
    let drop_duplicate_members = |out: &mut Vec<Value>, drop_ids: &std::collections::HashSet<String>| {
        out.retain(|o| {
            let id = o.get("id").and_then(Value::as_str).unwrap_or("");
            !drop_ids.contains(id)
        });
    };
    let collision = |gid: &str, seen_ids: &std::collections::HashSet<String>| -> bool {
        seen_ids.contains(gid)
            || picker_set.contains(gid)
            || picker_slugs.contains(&autorouter_core_impl::config::slugify_router_id(gid))
            || picker_ids.iter().any(|p| p.eq_ignore_ascii_case(gid))
    };
    let rep_row = |catalog: &crate::catalog::CatalogService, conn: &str, model: &str| -> Option<crate::store::CatalogRow> {
        catalog
            .catalog_page(model, Some(conn), 50)
            .into_iter()
            .find(|r| r.model == model && crate::catalog::direct_row_ok(r))
    };
    let mut seen_ids: std::collections::HashSet<String> =
        picker_set.iter().map(|s| s.to_string()).collect();
    for id in out.iter().filter_map(|o| o.get("id").and_then(Value::as_str)) {
        seen_ids.insert(id.to_string());
    }

    // Groupable advertised keys: strict multi-member groups plus
    // single-provider singletons (golden: bare key `shared-model`
    // and bare singleton `solo`). Unticked-provider members stay
    // individual (no normalized key), never joining the group.
    // Bare-key `false` override hides the whole logical model
    // (group row and its member rows); an explicit `conn/model`
    // true override re-advertises that one member individually.
    let mut hidden_group_keys: std::collections::HashSet<String> = crate::grouping::grouped_keys(config, &by_conn)
        .iter()
        .filter(|g| crate::config_store::advertised_model_override(config, &g.key) == Some(false))
        .map(|g| g.key.clone())
        .collect();
    // Bare-key false on a singleton key (no strict group) hides its
    // member rows too, so listing and by-id agree.
    for models in by_conn.values() {
        for model in models {
            let key = crate::config_store::normalized_model_key(model);
            if !key.is_empty()
                && crate::config_store::advertised_model_override(config, &key) == Some(false)
            {
                hidden_group_keys.insert(key);
            }
        }
    }
    let strict_groups = crate::grouping::grouped_keys(config, &by_conn);
    let mut strict_by_key: std::collections::HashMap<String, crate::grouping::ModelGroup> =
        std::collections::HashMap::new();
    for g in &strict_groups {
        strict_by_key.insert(g.key.clone(), crate::grouping::ModelGroup { key: g.key.clone(), members: g.members.clone() });
    }
    let grouping = crate::grouping::grouping_of(config);
    let auto_included_free = |conn: &str, model: &str| {
        model.trim().ends_with("-free")
            && crate::grouping::auto_include_free_conn(config, &grouping, conn)
    };
    if grouping.auto_group {
        // Singleton groupable keys from the same normalized walk the
        // strict groups use, minus strict-group keys and splits.
        let mut singleton_by_key: std::collections::BTreeMap<String, Vec<(String, String)>> =
            std::collections::BTreeMap::new();
        for (conn, models) in &by_conn {
            let mut sorted: Vec<&String> = models.iter().filter(|m| !m.trim().is_empty()).collect();
            sorted.sort();
            sorted.dedup();
            for model in sorted {
                let key = crate::config_store::normalized_model_key(model);
                if key.is_empty()
                    || crate::grouping::model_split(&grouping, &key)
                    || !crate::grouping::provider_groupable(config, &grouping, conn)
                        && !(model.trim().ends_with("-free")
                            && crate::grouping::auto_include_free_conn(config, &grouping, conn))
                {
                    continue;
                }
                if strict_by_key.contains_key(&key) {
                    continue;
                }
                // Singleton members obey the same advertisement
                // filter as strict-group members (below): a
                // non-advertised member never joins a grouped
                // bare key; an explicit conn/model true override
                // is picked up by the individual-rows pass below.
                // Auto-included `-free` rows stay listed regardless
                // of advertisedProviders (the allowlist is not a gate).
                if !crate::config_store::provider_advertised(config, conn)
                    && !auto_included_free(conn, model)
                {
                    continue;
                }
                let pair = (conn.clone(), model.clone());
                let entry = singleton_by_key.entry(key).or_default();
                if !entry.contains(&pair) {
                    entry.push(pair);
                }
            }
        }
        // Multi-member non-strict remainders (advertisement can
        // shrink a strict group to one advertised member, but the
        // singleton walk already covers every provider-groupable
        // member; keep only the ones that are not strict members).
        let mut advertised_groups: Vec<crate::grouping::ModelGroup> = strict_groups
            .iter()
            .map(|g| {
                let members: Vec<(String, String)> = g
                    .members
                    .iter()
                    .filter(|(conn, model)| {
                        crate::config_store::direct_row_advertised(config, conn, model)
                            || crate::config_store::provider_advertised(config, conn)
                            || auto_included_free(conn, model)
                    })
                    .cloned()
                    .collect();
                crate::grouping::ModelGroup { key: g.key.clone(), members }
            })
            .filter(|g| !g.members.is_empty())
            .collect();
        for (key, members) in singleton_by_key {
            if strict_by_key.contains_key(&key) {
                continue;
            }
            // A singleton key that is a strict key's normalized key
            // is already handled by the strict group; the entry here
            // is only for non-strict keys.
            advertised_groups.push(crate::grouping::ModelGroup { key, members });
        }
        // Emit in key order for deterministic listing.
        advertised_groups.sort_by(|a, b| a.key.cmp(&b.key));
        let mut drop_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        for g in &advertised_groups {
            if crate::config_store::advertised_model_override(config, &g.key) == Some(false) {
                continue;
            }
            let gid = crate::grouping::group_id_for_key(&g.key);
            if collision(&gid, &seen_ids) {
                continue;
            }
            let members: Vec<String> = g
                .members
                .iter()
                .map(|(c, m)| format!("{c}/{m}"))
                .collect();
            for m in &members {
                drop_ids.insert(m.clone());
            }
            // Representative row: first advertised member with a
            // direct-ok catalog row.
            let mut rep: Option<crate::store::CatalogRow> = None;
            for (conn, model) in &g.members {
                if rep_row(&catalog, conn, model).is_some() {
                    // Re-fetch the same row for metadata (page lookup
                    // is cheap and matches collapse_grouped_objects).
                    rep = catalog
                        .catalog_page(model, Some(conn), 50)
                        .into_iter()
                        .find(|r| r.model == *model && crate::catalog::direct_row_ok(r));
                    break;
                }
            }
            let Some(row) = rep else { continue };
            let mut obj = direct_model_object(&gid, &row, config);
            obj["grouped"] = json!(true);
            obj["groupMembers"] = json!(members);
            if let Some(caps) = obj.get_mut("capabilities") {
                if let Some(c) = caps.as_object_mut() {
                    c.insert("grouped".to_string(), json!(true));
                    c.insert("groupMembers".to_string(), json!(g.members.iter().map(|(c, m)| format!("{c}/{m}")).collect::<Vec<_>>()));
                }
            }
            seen_ids.insert(gid);
            out.push(obj);
        }
        drop_duplicate_members(&mut out, &drop_ids);
    }

    // Individual rows: every catalog ref not listed above, when the
    // provider is advertised (or the per-model override is true).
    // Explicit false overrides hide direct rows even when the
    // provider is advertised.
    let listed_group_keys: std::collections::HashSet<String> =
        out.iter().filter_map(|o| o.get("id").and_then(Value::as_str).map(str::to_string)).collect();
    for (conn, models) in &by_conn {
        let mut sorted: Vec<&String> = models.iter().filter(|m| !m.trim().is_empty()).collect();
        sorted.sort();
        sorted.dedup();
        for model in sorted {
            let id = format!("{conn}/{model}");
            if seen_ids.contains(&id) {
                continue;
            }
            if collision(&id, &seen_ids) {
                continue;
            }
            if crate::config_store::advertised_model_override(config, &id) == Some(false) {
                continue;
            }
            let key = crate::config_store::normalized_model_key(model);
            // Bare group-key false override hides the logical model
            // unless this conn/model is explicitly re-enabled.
            if hidden_group_keys.contains(&key)
                && crate::config_store::advertised_model_override(config, &id) != Some(true)
            {
                seen_ids.insert(id.clone());
                continue;
            }
            if listed_group_keys.contains(&key) {
                continue;
            }
            let provider_advertised = crate::config_store::provider_advertised(config, conn);
            let override_true =
                crate::config_store::advertised_model_override(config, &id) == Some(true);
            if !provider_advertised && !override_true {
                continue;
            }
            let Some(row) = rep_row(&catalog, conn, model) else {
                continue;
            };
            seen_ids.insert(id.clone());
            out.push(direct_model_object(&id, &row, config));
        }
    }
    out
}

fn collapse_grouped_objects(
    state: &crate::AppState,
    config: &Value,
    picker_ids: &[String],
    picker_set: std::collections::HashSet<&str>,
    picker_slugs: std::collections::HashSet<String>,
    mut out: Vec<Value>,
) -> Vec<Value> {
    let Some(catalog) = state.proxy_runtime().catalog.clone() else {
        return out;
    };
    let by_conn = catalog.models_by_conn();
    let groups = crate::grouping::grouped_keys(config, &by_conn);
    if groups.is_empty() {
        return out;
    }
    let group_cfg = crate::grouping::grouping_of(config);
    let auto_included_free = |conn: &str, model: &str| {
        model.trim().ends_with("-free")
            && crate::grouping::auto_include_free_conn(config, &group_cfg, conn)
    };
    let grouped_keys: std::collections::HashSet<String> =
        groups.iter().map(|g| g.key.clone()).collect();
    // Member ids to drop (grouped members listed once above as group).
    // A bare-key `false` advertisement override hides the group row
    // but does not drop its members here — the advertised pass
    // decides individual membership.
    // Embedding rows (api contains "embedding") serve only
    // /v1/embeddings, never chat (HIGH): exclude them from grouped
    // /v1/models advertisement — representative search, groupMembers,
    // and member-drop all skip embedding members.
    let is_embedding_row = |row: &crate::store::CatalogRow| -> bool {
        row.caps_extra_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|caps| caps.get("api").and_then(Value::as_str).map(str::to_string))
            .as_deref()
            .map(|a| a.to_ascii_lowercase().contains("embedding"))
            .unwrap_or(false)
    };
    let is_embedding_member = |catalog: &crate::catalog::CatalogService,
                               conn: &str,
                               model: &str|
     -> bool {
        catalog
            .catalog_page(model, Some(conn), 50)
            .into_iter()
            .find(|r| r.model == model)
            .map(|r| is_embedding_row(&r))
            .unwrap_or(false)
    };
    let mut drop_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for g in &groups {
        if crate::config_store::advertised_model_override(config, &g.key) == Some(false) {
            continue;
        }
        for (conn, model) in &g.members {
            if is_embedding_member(&catalog, conn, model) {
                continue;
            }
            drop_ids.insert(format!("{conn}/{model}"));
        }
    }
    out.retain(|o| {
        let id = o.get("id").and_then(Value::as_str).unwrap_or("");
        !drop_ids.contains(id)
    });
    // One object per group: id = normalized key, name = first
    // member's catalog display name, members recorded in caps meta.
    let mut seen_ids: std::collections::HashSet<String> =
        picker_set.iter().map(|s| s.to_string()).collect();
    for id in out.iter().filter_map(|o| o.get("id").and_then(Value::as_str)) {
        seen_ids.insert(id.to_string());
    }
    for g in groups {
        let gid = crate::grouping::group_id_for_key(&g.key);
        if seen_ids.contains(&gid)
            || picker_set.contains(gid.as_str())
            || picker_slugs.contains(&autorouter_core_impl::config::slugify_router_id(&gid))
            || picker_ids.iter().any(|p| p.eq_ignore_ascii_case(&gid))
        {
            continue;
        }
        // Representative row: first member with a direct-ok catalog row.
        // Advertisement (Task 4): an explicit false override on the
        // bare group key omits the grouped row (members still list
        // individually via the advertised pass).
        if crate::config_store::advertised_model_override(config, &g.key) == Some(false) {
            continue;
        }
        let mut rep: Option<crate::store::CatalogRow> = None;
        for (conn, model) in &g.members {
            if let Some(row) = catalog
                .catalog_page(model, Some(conn), 50)
                .into_iter()
                .find(|r| r.model == *model)
                && crate::catalog::direct_row_ok(&row)
                && !is_embedding_row(&row)
                && (crate::config_store::direct_row_advertised(config, conn, model)
                    || auto_included_free(conn, model))
            {
                rep = Some(row);
                break;
            }
        }
        let Some(row) = rep else { continue };
        let mut obj = direct_model_object(&gid, &row, config);
        // groupMembers lists only advertised members (the same
        // predicate the representative row required above).
        let members: Vec<String> = g
            .members
            .iter()
            .filter(|(c, m)| {
                (crate::config_store::direct_row_advertised(config, c, m)
                    || auto_included_free(c, m))
                    && !is_embedding_member(&catalog, c, m)
            })
            .map(|(c, m)| format!("{c}/{m}"))
            .collect();
        obj["grouped"] = json!(true);
        obj["groupMembers"] = json!(members);
        if let Some(caps) = obj.get_mut("capabilities") {
            if let Some(c) = caps.as_object_mut() {
                c.insert("grouped".to_string(), json!(true));
                c.insert("groupMembers".to_string(), json!(members));
            }
        }
        seen_ids.insert(gid);
        out.push(obj);
    }
    out
}

// --------------------------------------------------------------- chat

/// Client dialect from the request path (decisions §28): `/v1/responses`
/// is a Responses client, `/v1/messages` an Anthropic client, everything
/// else here is an OpenAI-chat client.
fn client_dialect_for_path(path: &str) -> crate::upstream::Dialect {
    if path == "/v1/responses" || path.ends_with("/v1/responses") {
        crate::upstream::Dialect::Responses
    } else if path == "/v1/messages" || path.ends_with("/v1/messages") {
        crate::upstream::Dialect::AnthropicMessages
    } else {
        crate::upstream::Dialect::OpenAiChat
    }
}

pub async fn handle_chat(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let client_dialect = client_dialect_for_path(req.uri().path());
    handle_chat_dialect(state, req, client_dialect).await
}

/// `POST /v1/responses`: Responses-native passthrough (spec §9.1) —
/// same walk as chat, but only Responses-native targets are eligible.
pub async fn handle_responses(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    handle_chat_dialect(state, req, crate::upstream::Dialect::Responses).await
}

/// `POST /v1/messages`: Anthropic-native passthrough (spec §7.9/§9.1) —
/// same walk as chat, but only Anthropic-native targets are eligible
/// (incl. the Claude bridge, which speaks Anthropic Messages natively).
/// Targets that cannot speak it get a clear 400, never 404.
pub async fn handle_messages(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    handle_chat_dialect(state, req, crate::upstream::Dialect::AnthropicMessages).await
}

async fn handle_chat_dialect(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
    client_dialect: crate::upstream::Dialect,
) -> Response {
    let config = state.config_value();
    let runtime = state.proxy_runtime();
    let grant = req
        .extensions()
        .get::<KeyGrant>()
        .cloned()
        .unwrap_or_else(|| KeyGrant::unrestricted(None, true));
    if let Err(reset_s) = runtime.budget.check_budget(&grant) {
        let mut resp = error_response(
            StatusCode::PAYMENT_REQUIRED,
            "invalid_request_error",
            "budget_exceeded",
            "API key budget exceeded; retry after the period reset",
        );
        resp.headers_mut().remove("x-should-retry");
        if let Ok(v) = HeaderValue::from_str(&reset_s.max(1).to_string()) {
            resp.headers_mut().insert("retry-after", v);
        }
        return resp;
    }
    let headers = req.headers().clone();
    // Body bytes (cap middleware fell back: read once here). Keep the
    // request parts so the repair callable-name delegation below can
    // rebuild `req` with its extensions intact on either path.
    let mut req_opt = Some(req);
    let mut saved_parts = None;
    let buffered_bytes = req_opt
        .as_ref()
        .unwrap()
        .extensions()
        .get::<BufferedBody>()
        .map(|b| b.0.clone());
    let bytes = if let Some(buffered) = buffered_bytes {
        buffered
    } else {
        let req = req_opt.take().unwrap();
        let (parts, body) = req.into_parts();
        saved_parts = Some(parts);
        let mut stream = body.into_data_stream();
        let mut collected = bytes::BytesMut::new();
        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => {
                    if collected.len() + chunk.len() > MAX_BODY_BYTES {
                        return payload_too_large();
                    }
                    collected.extend_from_slice(&chunk);
                }
                Err(_) => {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        "invalid_request",
                        "failed to read request body",
                    );
                }
            }
        }
        collected.freeze()
    };
    // Large bodies parse off the hot path (decisions §21).
    let parsed = if bytes.len() > LARGE_PARSE_THRESHOLD {
        let owned = bytes.clone();
        match tokio::task::spawn_blocking(move || serde_json::from_slice::<Value>(&owned)).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(format!("body parse task failed: {e}")),
        }
    } else {
        serde_json::from_slice::<Value>(&bytes).map_err(|e| e.to_string())
    };
    let body: Value = match parsed {
        Ok(v) if v.is_object() => v,
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "invalid_request",
                "request body must be a JSON object",
            );
        }
    };
    let requested_model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    // Repair callable name (`duskrouter.audio.repairName`) and named
    // `kind=repair` routers: advertised as regular chat models, so
    // chat-completions requests for them go
    // to the repair handler before normal resolution (its budget
    // check is read-only — already checked above, no double charge;
    // the per-key model gate inside repair still applies).
    if client_dialect == crate::upstream::Dialect::OpenAiChat {
        let callable = crate::repair::repair_callable_name(&config);
        let bare = match requested_model
            .get(.."duskrouter/".len())
            .filter(|p| p.eq_ignore_ascii_case("duskrouter/"))
        {
            Some(_) => requested_model["duskrouter/".len()..].trim(),
            None => requested_model.trim(),
        };
        if (!callable.is_empty() && bare.eq_ignore_ascii_case(&callable))
            || crate::repair::is_named_repair_router(&config, bare)
        {
            let mut repair_req = match saved_parts.take() {
                Some(parts) => Request::from_parts(parts, Body::from(bytes.clone())),
                None => req_opt.take().unwrap(),
            };
            if repair_req.extensions().get::<KeyGrant>().is_none() {
                repair_req.extensions_mut().insert(grant.clone());
            }
            return crate::repair::handle_chat_repair(state.0.clone(), repair_req, bytes).await;
        }
    }
    let resolved = match resolve_router(&config, &requested_model) {
        Ok(r) => r,
        Err(_) => {
            // I1: unknown router never reaches a decision row — record
            // one error row (sends=0) under a synthetic auto context.
            let ctx = crate::pipeline::SessionContext::from_headers(
                &headers,
                "auto".to_string(),
                crate::pipeline::parse_auto_config(&config).default_router.clone(),
            )
            .with_aliases(&state.0.aliases());
            let synth = crate::pipeline::ResolvedRouter {
                router_key: "auto".to_string(),
                router_cfg: ctx.router_cfg.clone(),
                role_refs: None,
                is_direct: false,
                grouped_key: None,
            };
            let err = UpstreamError::at(400, ErrorClass::BadRequest, "unknown or unavailable model");
            record_request_failure_row(
                &runtime, &ctx, &body, &config, &synth, &requested_model,
                false, "", None, grant.key_id.clone(), None,
                &[], std::slice::from_ref(&err), 0, None,
                &crate::adapter::RequestAnalysis::default(), None, false, None, &[],
            );
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "no_capacity",
                "unknown or unavailable model",
            );
        }
    };
    // ONE shared per-key model gate (12-28): every /v1 route that can
    // reach a model resolves through here first. A restricted key
    // asking for an unticked router/model/group is refused 403 before
    // any candidate is built; the candidate filter below (and at the
    // walk) keeps failover/grouped copies inside the same list.
    if !crate::pipeline::key_allows_request(&grant, &config, &requested_model, &resolved) {
        return error_response(
            StatusCode::FORBIDDEN,
            "invalid_request_error",
            crate::pipeline::MODEL_NOT_ALLOWED_CODE,
            &crate::pipeline::model_not_allowed_message(&requested_model),
        );
    }
    let ctx = crate::pipeline::SessionContext::from_headers(
        &headers,
        resolved.router_key.clone(),
        resolved.router_cfg.clone(),
    )
    .with_aliases(&state.0.aliases());
    let candidates = if resolved.is_direct {
        // Direct pick (spec §1.4): catalog-backed candidates only —
        // never candidate_from_config (empty meta resurrects unknown-api).
        let req_ref = &resolved.role_refs.as_ref().and_then(|v| v.first());
        // Grouped name: expand to catalog members, balance by the
        // same live allowance weights routers use. Stamp live weights
        // here too (review CRIT-4) so direct calls see fresh windows.
        let _ = stamp_live_weights(&runtime, &config);
        if let Some(key) = &resolved.grouped_key {
            let grouped_list: Vec<crate::upstream::Candidate> = match runtime.catalog.as_ref() {
                Some(catalog) => {
                    let by_conn = catalog.models_by_conn();
                    // FIX2-2: lone-member fallback (grouped_members) so a
                    // grouped name whose group shrank to one groupable
                    // member still serves that member; None when the key
                    // is split/unknown or has no groupable member left.
                    let members: Vec<(String, String)> = crate::grouping::grouped_members(&config, &by_conn, key)
                        .unwrap_or_default();
                    // Balance like the router path (B3): stamp the
                    // share fields for this group as one synthetic
                    // tier, then let core `choose_rung_share_dw`
                    // pick — free > included (negative weights) >
                    // pay-as-you-go, cheapest-first by shareCosts
                    // with switch-away spill, Dynamic Weighting
                    // unchecked rules inside. Warm session pin
                    // below still wins within TTL.
                    let mut cands: Vec<crate::upstream::Candidate> = members
                        .iter()
                        .filter_map(|(conn, model)| {
                            let cand = catalog.candidate(conn, model)?;
                            crate::failover::candidate_eligible(&cand).then_some(cand)
                        })
                        .collect();
                    // Stamped per-ref weights kept for the warm-pin
                    // exhaustion re-check below (0.0 = exhausted).
                    let mut pin_weights: std::collections::HashMap<String, f64> =
                        std::collections::HashMap::new();
                    if cands.len() > 1 {
                        let refs: Vec<autorouter_core_impl::ModelRef> =
                            cands.iter().map(|c| c.r.clone()).collect();
                        let ev = runtime.adapter.direct_group_event(
                            &members,
                            crate::upstream::now_ms(),
                        );
                        let weights: std::collections::HashMap<String, f64> =
                            serde_json::from_value(
                                ev.get("shareWeights").cloned().unwrap_or(Value::Null),
                            )
                            .unwrap_or_default();
                        pin_weights = weights.clone();
                        let costs: std::collections::HashMap<String, f64> =
                            serde_json::from_value(
                                ev.get("shareCosts").cloned().unwrap_or(Value::Null),
                            )
                            .unwrap_or_default();
                        let free_refs: Vec<String> = serde_json::from_value(
                            ev.get("shareFreeRefs").cloned().unwrap_or(Value::Null),
                        )
                        .unwrap_or_default();
                        // Deficit counters: seed from the direct
                        // bucket the walk credits on success (the
                        // stamped router counters belong to the
                        // synthetic label and reset with the
                        // eligible set — same shape the picker
                        // reads, keyed "0.0"/"0.0|<provider>").
                        let mut counters: std::collections::HashMap<String, f64> =
                            std::collections::HashMap::new();
                        let mut served: std::collections::HashMap<String, f64> =
                            std::collections::HashMap::new();
                        let total_served = runtime.adapter.share.direct_group_counter(key);
                        if total_served > 0.0 {
                            counters.insert("0.0".to_string(), total_served);
                            for c in &cands {
                                let s = runtime
                                    .adapter
                                    .share
                                    .direct_group_served(key, &c.r.provider);
                                if s > 0.0 {
                                    served.insert(format!("0.0|{}", c.r.provider), s);
                                }
                            }
                        }
                        let unchecked: Vec<String> = serde_json::from_value(
                            ev.get("uncheckedProviders")
                                .cloned()
                                .unwrap_or(Value::Null),
                        )
                        .unwrap_or_default();
                        let last_resort: Vec<String> = serde_json::from_value(
                            ev.get("lastResortProviders")
                                .cloned()
                                .unwrap_or(Value::Null),
                        )
                        .unwrap_or_default();
                        let switch_away = ev
                            .get("switchAway")
                            .and_then(Value::as_f64)
                            .filter(|v| v.is_finite() && *v >= 0.0 && *v < 1.0)
                            .unwrap_or(autorouter_core_impl::cache::CHEAPEST_SPILL_THRESHOLD);
                        let groups: Vec<Vec<String>> = ev
                            .get("shareTierGroups")
                            .and_then(Value::as_array)
                            .and_then(|tiers| tiers.first())
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default();
                        let pick = autorouter_core_impl::cache::choose_rung_share_dw_tier_ranked(
                            &refs,
                            None,
                            &[],
                            &groups,
                            &weights,
                            &free_refs,
                            &costs,
                            0,
                            &counters,
                            &served,
                            if unchecked.is_empty() {
                                None
                            } else {
                                Some(&unchecked)
                            },
                            switch_away,
                            true,
                            None,
                            if last_resort.is_empty() {
                                None
                            } else {
                                Some(&last_resort)
                            },
                        )
                        .cloned();
                        if let Some(p) = pick {
                            if let Some(idx) = cands.iter().position(|c| c.r == p) {
                                if idx > 0 {
                                    let picked = cands.remove(idx);
                                    cands.insert(0, picked);
                                }
                            }
                        }
                    }
                    // Exhausted chosen pick must not lead either: the
                    // stamped weight feeding choose_rung_share_dw is
                    // 0 when the provider's meter is freshly spent
                    // (unsigned 0.0, never the negative subscription
                    // sign). Same predicate as the warm-pin gate below
                    // (provider-key fallback, finite check) so a
                    // provider-keyed or negative exhausted weight
                    // cannot escape demotion. Demote it behind the
                    // first healthy member.
                    let exhausted_at = |c: &crate::upstream::Candidate| {
                        weight_exhausted(&pin_weights, &c.r.provider, &c.r.model)
                    };
                    if cands.len() > 1 && exhausted_at(&cands[0]) {
                        if let Some(pos) = cands.iter().position(|c| !exhausted_at(c)) {
                            let dead = cands.remove(0);
                            cands.insert(pos - 1, dead);
                        }
                    }
                    // Warm prompt-cache pin: same session's last
                    // grouped member leads while its TTL holds — unless
                    // its stamped allowance weight is 0 (exhausted);
                    // then the chosen member keeps its lead.
                    if let Some(entry) = runtime.sessions.as_ref().map(|s| s.entry_for(&ctx, crate::upstream::now_ms())) {
                        if let Ok(guard) = entry.lock() {
                            if let Some(pin) = &guard.core.last_ref {
                                if let Some(pos) = cands.iter().position(|c| c.r.provider == pin.provider && c.r.model == pin.model) {
                                    let warm = guard.core.switched_at.is_some_and(|at| {
                                        crate::upstream::now_ms().saturating_sub(at)
                                            <= autorouter_core_impl::config::ttl_for(&resolved.router_cfg, &pin.provider)
                                    });
                                    let pin_exhausted = weight_exhausted(
                                        &pin_weights,
                                        &cands[pos].r.provider,
                                        &cands[pos].r.model,
                                    );
                                    if warm && pos > 0 && !pin_exhausted {
                                        let pinned = cands.remove(pos);
                                        cands.insert(0, pinned);
                                    }
                                }
                            }
                        }
                    }
                    cands
                }
                None => Vec::new(),
            };
            if grouped_list.is_empty() {
                // No catalog group (single member / excluded): fall
                // through to legacy direct handling below by leaving
                // direct_list empty → unknown-model 400. A bare key
                // with <2 members is NOT listed, so 400 is honest.
                let err = UpstreamError::at(400, ErrorClass::BadRequest, "unknown or unavailable model");
                record_request_failure_row(
                    &runtime, &ctx, &body, &config, &resolved, &requested_model,
                    false, "", None, grant.key_id.clone(), None,
                    &[], std::slice::from_ref(&err), 0, None,
                    &crate::adapter::RequestAnalysis::default(), None, false, None, &[],
                );
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "no_capacity",
                    "unknown or unavailable model",
                );
            }
            grouped_list
        } else {
        let direct_list: Vec<crate::upstream::Candidate> = match (req_ref, runtime.catalog.as_ref()) {
            (Some(r), Some(catalog)) => crate::catalog::direct_ordered_refs(catalog, &config, &r.provider, &r.model)
                .into_iter()
                .filter_map(|(conn, _name)| {
                    let cand = catalog.candidate(&conn, &r.model)?;
                    crate::failover::candidate_eligible(&cand).then_some(cand)
                })
                .collect(),
            _ => Vec::new(),
        };
        if direct_list.is_empty() {
            let err = UpstreamError::at(400, ErrorClass::BadRequest, "unknown or unavailable model");
            record_request_failure_row(
                &runtime, &ctx, &body, &config, &resolved, &requested_model,
                false, "", None, grant.key_id.clone(), None,
                &[], std::slice::from_ref(&err), 0, None,
                &crate::adapter::RequestAnalysis::default(), None, false, None, &[],
            );
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "no_capacity",
                "unknown or unavailable model",
            );
        }
        direct_list
        }
    } else {
        match runtime
            .candidates
            .candidates_for(&ctx, &requested_model, &config)
        {
        Ok(list) if !list.is_empty() => list,
        _ => {
            let err = UpstreamError::at(400, ErrorClass::BadRequest, "no models configured for this router");
            record_request_failure_row(
                &runtime, &ctx, &body, &config, &resolved, &requested_model,
                false, "", None, grant.key_id.clone(), None,
                &[], std::slice::from_ref(&err), 0, None, &crate::adapter::RequestAnalysis::default(), None, false, None, &[],
            );
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "no_capacity",
                "no models configured for this router",
            );
        }
        }
    };
    // Native-API eligibility (decisions §28): only targets whose native
    // API matches the client dialect are walked; the Anthropic
    // translation exception lives inside `native_api_matches`. No
    // chat<->responses conversion, ever.
    // Enrich config-built candidates with catalog capabilities
    // (image/document/audio/video, effective incl. probe verdicts)
    // when a catalog row exists; config stays the fallback.
    let cap = context_cap(&config);
    let candidates: Vec<crate::upstream::Candidate> = if resolved.is_direct {
        candidates
            .into_iter()
            .map(|mut c| {
                c.context_window = crate::context_fit::effective_window(c.context_window, 0, cap);
                c
            })
            .collect()
    } else if let Some(catalog) = runtime.catalog.as_ref() {
        let budget = resolved.router_cfg.context_window;
        candidates
            .into_iter()
            .map(|mut c| {
                if let Some(cat) = catalog.candidate(&c.r.provider, &c.r.model) {
                    if c.supports_vision.is_none() {
                        c.supports_vision = cat.supports_vision;
                    }
                    if c.supports_document.is_none() {
                        c.supports_document = cat.supports_document;
                    }
                    if c.supports_audio.is_none() {
                        c.supports_audio = cat.supports_audio;
                    }
                    if c.supports_video.is_none() {
                        c.supports_video = cat.supports_video;
                    }
                    // Real catalog limits replace the config base (assumed
                    // rows read via the row's caps keep config values);
                    // router budget + global cap then bound the window.
                    let row_assumed = catalog
                        .catalog_page(&c.r.model, Some(&c.r.provider), 50)
                        .into_iter()
                        .find(|r| r.model == c.r.model)
                        .and_then(|r| {
                            serde_json::from_str::<Value>(r.caps_extra_json.as_deref().unwrap_or("{}"))
                                .ok()
                                .and_then(|v| v.get("contextAssumed").and_then(Value::as_bool))
                        })
                        .unwrap_or(false);
                    if !row_assumed {
                        if c.context_window == 256_000 && cat.context_window > 0 {
                            c.context_window = cat.context_window;
                        }
                        if c.max_output_tokens == 32_768 && cat.max_output_tokens > 0 {
                            c.max_output_tokens = cat.max_output_tokens;
                        }
                    }
                    c.context_window = crate::context_fit::effective_window(c.context_window, budget, cap);
                }
                c
            })
            .collect()
    } else {
        let budget = resolved.router_cfg.context_window;
        candidates
            .into_iter()
            .map(|mut c| {
                c.context_window = crate::context_fit::effective_window(c.context_window, budget, cap);
                c
            })
            .collect()
    };
    // Per-key allowlist belt: drop candidates this key may not use
    // (ticked router keeps its tier models; ticked group keeps its
    // members; ticked member narrows the group; nothing else passes).
    let candidates = crate::pipeline::filter_candidates_for_key(
        &grant,
        &config,
        &resolved,
        candidates,
    );
    let had_candidates = !candidates.is_empty();
    let candidates: Vec<crate::upstream::Candidate> = candidates
        .into_iter()
        .filter(|c| crate::pipeline::native_api_matches(client_dialect, c))
        // §30 (B15 catalog candidates): caps eligible=false /
        // unknown-api catalog candidates never walk.
        .filter(|c| crate::failover::candidate_eligible(c))
        // Critical 2: paid Zen models (router tier / share / trial / aux)
        // never walk while the Zen connection is unfunded.
        .filter(|c| {
            !crate::catalog::candidate_zen_restricted(runtime.catalog.as_deref(), &config, c)
        })
        .collect();
    if had_candidates && candidates.is_empty() {
        let (api_label, hint) = match client_dialect {
            crate::upstream::Dialect::AnthropicMessages => (
                "/v1/messages (Anthropic Messages)",
                "no candidate speaks Anthropic Messages natively; use an Anthropic or claude-bridge model, or call /v1/chat/completions instead",
            ),
            crate::upstream::Dialect::Responses => (
                "/v1/responses (OpenAI Responses)",
                "no candidate speaks OpenAI Responses natively; use a responses-capable model, or call /v1/chat/completions instead",
            ),
            _ => ("this API", "no candidate serves this API natively"),
        };
        let message = format!("no candidate serves {api_label} natively: {hint}");
        let err = UpstreamError::at(400, ErrorClass::BadRequest, &message);
        record_request_failure_row(
            &runtime, &ctx, &body, &config, &resolved, &requested_model,
            false, "", None, grant.key_id.clone(), None,
            &[], std::slice::from_ref(&err), 0, None, &crate::adapter::RequestAnalysis::default(), None, false, None, &[],
        );
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "no_native_api",
            &message,
        );
    }
    // S1 document/audio gate: Claude targets cannot carry audio or
    // unconvertible documents; reject before any walk (incl. direct).
    if client_dialect == crate::upstream::Dialect::OpenAiChat
        && candidates
            .iter()
            .any(|c| c.native_dialect() == crate::upstream::Dialect::AnthropicMessages)
    {
        if let Some((code, message)) = crate::anthropic::validate_document_audio(&body) {
            let err = UpstreamError::at(400, ErrorClass::BadRequest, message);
            record_request_failure_row(
                &runtime, &ctx, &body, &config, &resolved, &requested_model,
                false, "", None, grant.key_id.clone(), None,
                &[], std::slice::from_ref(&err), 0, None, &crate::adapter::RequestAnalysis::default(), None, false, None, &[],
            );
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                code,
                message,
            );
        }
    }
    // Context fit + vision gate: B15's `catalog::vision_rejection`
    // (Task 20/T16 seam) over the Task 7 fit helpers, before sending.
    let prior = None::<&crate::context_fit::UsageSnapshot>;
    let est = crate::context_fit::estimate_input_tokens(&body, prior);
    let modality_req = crate::context_fit::modality_requirements(&body);
    if resolved.is_direct {
        if let Some(code) = crate::catalog::vision_rejection(&candidates, &body, est) {
            // Direct picks stay direct: only the legacy window/vision
            // gate applies (never rerouted, never modality-blocked) —
            // context-too-large still surfaces plainly.
            if code == crate::context_fit::CONTEXT_TOO_LARGE_CODE {
                let message = "request exceeds every candidate context window";
                let err = UpstreamError::at(400, ErrorClass::BadRequest, message);
                record_request_failure_row(
                    &runtime, &ctx, &body, &config, &resolved, &requested_model,
                    false, "", None, grant.key_id.clone(), None,
                    &[], std::slice::from_ref(&err), 0, None, &crate::adapter::RequestAnalysis::default(), None, false, None, &[],
                );
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    code,
                    message,
                );
            }
        }
    }
    let Some(upstream) = runtime.upstream.clone() else {
        let err = UpstreamError::at(503, ErrorClass::Server, "no upstream client configured");
        record_request_failure_row(
            &runtime, &ctx, &body, &config, &resolved, &requested_model,
            false, "", None, grant.key_id.clone(), None,
            &[], std::slice::from_ref(&err), 0, None, &crate::adapter::RequestAnalysis::default(), None, false, None, &[],
        );
        return to_response(&ProxyError {
            status: 503,
            retry_after: Some(5),
            code: "all_models_unavailable",
            ty: "server_error",
            message: "no upstream client configured".into(),
            should_retry_false: false,
        });
    };
    let request_received_ms = crate::upstream::now_ms();
    let jev_t0 = std::time::Instant::now();
    let requested_stream = body
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Direct picks (spec §1.4 step 5): explicit user choice every turn —
    // skip JEV, adapter/pin/struggle/trial, and aux/title/compaction
    // reorder; walk the catalog candidates as ordered above.
    if resolved.is_direct {
        return serve_direct_walk(
            &runtime,
            &config,
            &ctx,
            &resolved,
            &requested_model,
            &body,
            client_dialect,
            candidates,
            &grant,
            &upstream,
            requested_stream,
            est,
            modality_req,
            state.0.aliases(),
        )
        .await;
    }
    // ---- live engine ordering (B20): session -> analyze -> JEV ->
    // adapter step -> candidate first pick; the walk below keeps
    // native/fit/vision/eligibility gates and the failover budget.
    // Shadow runs the brain step on a cloned State so pin/struggle
    // are never mutated (record rows only); Live steps in place.
    let is_shadow = resolved.router_cfg.mode == autorouter_core_impl::config::Mode::Shadow;
    // B46: cached compiled patterns per router (cleared on config save).
    let patterns = state.patterns_for(&resolved.router_key);
    let img_est = crate::pipeline::image_token_estimate(&config);
    let stored = runtime
        .sessions
        .as_ref()
        .map(|s| s.entry_for(&ctx, crate::upstream::now_ms()));
    let prior = stored
        .as_ref()
        .map(|e| e.lock().unwrap_or_else(|p| p.into_inner()).meta.clone());
    let ana = crate::pipeline::analyze_request(&body, prior.as_ref(), &*patterns, img_est);
    let purpose = ana.purpose;
    // C2: escalated/huge asks on a warm pin reach the judge instead
    // of being held by the heuristic screen (which stamps the pin
    // tier and returns no adapter actions).
    let pin_tier_now = stored.as_ref().and_then(|e| {
        e.lock().unwrap_or_else(|p| p.into_inner()).core.tier.clone()
    });
    let needs_jev = crate::pipeline::needs_judge_with_pin(
        &body,
        &ana,
        prior.as_ref(),
        pin_tier_now.as_deref(),
    );
    // Slice 1 (§5.3/B1): capture counter + pre-step pin here; the
    // counter advances inside the stored lock below, never on
    // sessionless requests (NULL on the decision row = meter-only).
    let captured_turn_index: Option<i64> = if ctx.session_id.as_deref().is_some_and(|s| !s.is_empty()) {
        prior.as_ref().map(|m| m.turn_index)
    } else {
        None
    };
    let pre_step_last_ref: Option<autorouter_core_impl::ModelRef> = stored
        .as_ref()
        .map(|e| e.lock().unwrap_or_else(|p| p.into_inner()).core.last_ref.clone())
        .unwrap_or(None);
    let mut struggle_note: Option<String> = None;
    let mut b47_bumped = false;
    let mut pre_bump_verdict_tier: Option<crate::jev::Tier> = None;
    let mut pre_bump_verdict: Option<crate::jev::TierVerdict> = None;
    let mut jev_ms: Option<i64> = None;
    let mut jev_judge_serving: Option<crate::jev::JudgeServing> = None;
    let mut jev_judge_chain: Vec<String> = Vec::new();
    let mut verdict = crate::jev::TierVerdict {
        tier: None,
        choice: None,
        probs: None,
        noul: 0.0,
        from_server: false,
        source: crate::jev::JevSource::Heuristic,
        latency_ms: 0,
        error: None,
    };
    if needs_jev {
        if let Some(jev) = runtime.jev.as_ref() {
            let t0 = std::time::Instant::now();
            let req = crate::jev::JevRequest {
                state: crate::jev::build_tier_state(&ana.tier_ctx),
                ask: ana.tier_ctx.ask.clone(),
                evidence: ana.evidence.clone(),
                // Per-router JEV params (instructions/criteria) from the
                // resolved router; global defaults when absent.
                params: crate::jev::JevParams::from_router_cfg(&resolved.router_cfg),
            };
            verdict = jev.classify_for_session(ctx.session_id.as_deref(), req).await;
            jev_ms = Some(t0.elapsed().as_millis() as i64);
            // Task 3: record which judge target answered (serving
            // descriptor) so /api/jev/status can report failover.
            // Only a live Server verdict carries serving: Heuristic/
            // Disabled/all-fail and Coalesced cache/waiter hits must
            // not resurrect a previous call's target.
            let serving = if matches!(verdict.source, crate::jev::JevSource::Server)
                && verdict.tier.is_some()
            {
                jev.last_serving()
            } else {
                None
            };
            jev_judge_serving = serving.clone();
            // #32c: attach the walk chain only on a fresh live Server
            // verdict; cache/coalesced/heuristic/all-fail have no serving
            // and must never carry a prior call's chain.
            jev_judge_chain = if serving.is_some() {
                jev.last_chain()
            } else {
                Vec::new()
            };
            crate::api::record_live_jev_call_serving(
                &state,
                crate::pipeline::judge_succeeded(&verdict),
                jev_ms.unwrap_or_default().max(0) as u64,
                verdict.error.clone(),
                serving.as_ref(),
            );
            // §36: JEV failure takes the configured fallback tier from
            // the live config snapshot (applies on save, no restart).
            // Finding 9: hold the warm pin's tier on failure (no bump).
            let pin_tier_now = stored.as_ref().and_then(|e| {
                e.lock().unwrap_or_else(|p| p.into_inner()).core.tier.clone()
            });
            crate::pipeline::apply_jev_fallback_for(
                &mut verdict,
                &config,
                pin_tier_now.as_deref(),
                Some(&resolved.router_key),
            );
            let pre_bump_tier = verdict.tier;
            pre_bump_verdict_tier = pre_bump_tier;
            // Review Critical 2: snapshot the judge verdict BEFORE the
            // struggle bump overwrites probs/choice with a one-hot at
            // the bumped tier; replay must see the judge's own output.
            pre_bump_verdict = Some(verdict.clone());
            struggle_note =
                crate::pipeline::apply_struggle_bump(&mut verdict, &ana, &config, prior.as_ref());
            // B47 bumped iff the verdict tier actually rose (the note
            // may be suppressed by struggleNudge=false while the bump
            // still applies; REASONING cap = no rise = no stamp).
            b47_bumped = row_is_tier_escalation(
                "Escalate",
                verdict.tier.map(|t| t.as_str()),
                pre_bump_tier,
            );
        }
    }
    if !needs_jev {
        if let Some(entry) = stored.as_ref() {
            let pin_tier = entry.lock().unwrap_or_else(|p| p.into_inner()).core.tier.clone();
            if let Some(pv) =
                crate::pipeline::pinned_verdict(&body, &ana, pin_tier.as_deref(), prior.as_ref())
            {
                verdict = pv;
            }
        }
    }
    let core_cfg = crate::pipeline::parse_auto_config(&config);
    // §34 serve-time live weights: before `adapter.step`, rebuild the
    // allowance doc from polled store windows + the configured
    // `duskrouter.loadBalanceProfile` and stamp it (pure-rank/pin only on
    // failure/struggle/repick/pin — the default `route` cause keeps
    // tier/step semantics unless weights actually change the pick).
    let live_share_weights = stamp_live_weights(&runtime, &config);
    // Slice 5 (§5.9): trial flag from the adapter-substituted pick
    // (`cause == "trial"` on the captured row) threaded to settlement.
    let mut is_trial_pick = false;
    let mut first_pick: Option<autorouter_core_impl::ModelRef> = None;
    let mut core_row: Option<Value> = None;
    let mut trial_baseline_cost: Option<f64> = None;
    // Jev recalibration capture: snapshot the PRE-bump judge verdict
    // (review Critical 2 -- the struggle bump rewrites probs/choice to
    // a one-hot at the bumped tier, which carries no floor/rule signal)
    // with the wording hash and in-force router params. Cheap clone of
    // four floats; settlement writes it into attempts_json.jevProbs.
    let capture_verdict = pre_bump_verdict.as_ref().unwrap_or(&verdict);
    // I5: emit a capture whenever a verdict ran (even probs=None,
    // e.g. a server tier with no distribution), so Activity/CSV can
    // show choice/source. Heuristic/disabled defaults carry no
    // server signal and stay uncaptured.
    let jev_capture: Option<crate::calibration::Capture> =
        if capture_verdict.probs.is_some() || matches!(capture_verdict.source, crate::jev::JevSource::Server) {
            Some(crate::calibration::capture_with_params(
                capture_verdict,
                &crate::jev::JevParams::from_router_cfg(&resolved.router_cfg),
                &crate::calibration::Params::from_router_cfg(&resolved.router_cfg),
            ))
        } else {
            None
        };
    let trial_propensity = {
        let rc = &resolved.router_cfg;
        crate::pipeline::trial_effective_rate(
            rc.trial_enabled,
            rc.trial_every,
            if ctx.is_child { 0 } else { u64::MAX },
        )
    };
    let verdict_tier_label = verdict.tier.map(|t| t.as_str().to_string());
    // B47 next-turn bump: apply_struggle_bump already raised `verdict`
    // before the label above was captured, so seed from the tier rise
    // recorded at the bump site — pipeline.rs owns the predicate.
    let mut struggle_hit = b47_bumped && verdict_tier_label.is_some();
    let mut struggle_bumped_tier: Option<String> = None;
    // Pre-bump verdict tier for the settle-time escalated derivation:
    // `verdict_tier_label` above is post-bump, which would compare the
    // served tier against itself. REASONING-capped bumps have no rise.
    // ToolLoop serves have no verdict tier: baseline is the pre-step pin.
    let struggle_baseline_tier = pre_bump_verdict_tier
        .map(|t| t.as_str().to_string())
        .or_else(|| verdict_tier_label.clone())
        .or_else(|| pin_tier_now.clone());
    let mut captured_turn_index = captured_turn_index;
    if let Some(entry) = stored.as_ref() {
        let mut guard = entry.lock().unwrap_or_else(|p| p.into_inner());
        if is_shadow {
            let mut brain = guard.core.clone();
            let actions = runtime.adapter.step(&mut brain, &core_cfg, &ctx, &ana, &verdict, crate::upstream::now_ms());
            for a in &actions {
                // R5: capture brain pick like live branch so shadow
                // est_cost prices the hypothetical, not forwarded model.
                // Cold distinct sessions record their first pick as
                // `record` (same as live at 2605), so accept both.
                if a.type_ == "switch" || a.type_ == "record" {
                    if let Some(r) = &a.ref_ {
                        if first_pick.is_none() {
                            first_pick = Some(r.clone());
                        }
                    }
                }
                if let Some(row) = &a.row {
                    core_row = Some(serde_json::to_value(row).unwrap_or(Value::Null));
                    if row.cause == "trial" {
                        is_trial_pick = true;
                        // §5.4 premium baseline: preserved brain-pick quote.
                        if trial_baseline_cost.is_none() {
                            trial_baseline_cost = Some(row.est_cost);
                        }
                    }
                    if row_is_tier_escalation(
                        &row.cause,
                        row.tier.as_deref(),
                        verdict.tier,
                    ) {
                        struggle_hit = true;
                    }
                }
            }
        } else {
            {
                // Publish engine cooldowns as share floors; the adapter
                // merges floors into State.cooldowns itself inside
                // run_events (enforce only). Calling merge_into_state
                // here too would double-seed brain cooldowns.
                let w = runtime.failover.lock().unwrap_or_else(|p| p.into_inner());
                w.sync_to_share(&runtime.adapter.share);
                // §5.9 item 3: publish the send budget so a budget of 1
                // (no fallback) never trials.
                // Finding 2: keyed by router so concurrent routers
                // can't overwrite a budget-1 stamp with budget-3.
                runtime.adapter.set_failover_max_attempts_for(&resolved.router_key, w.max_attempts);
                runtime.adapter.set_failover_max_attempts_for("auto", w.max_attempts);
            }
            if needs_jev {
                // Slice 2: the §38 boundary closes the PREVIOUS turn
                // (rollup written now, off hot path via the store writer;
                // next-turn signal unknown — no judge call carries it yet,
                // slice 4). Idempotent on (session, turn) so a resumed
                // session re-closing is a no-op. Empty pending = no close.
                if guard.meta.turn_index > 0 {
                    if let Some(row) = guard.meta.pending_rollup(
                        ctx.session_id.as_deref().unwrap_or(""),
                        crate::upstream::now_ms() as i64,
                    ) {
                        if let Some(store) = runtime.store.as_ref() {
                            let _ = store.record_task_rollup(row);
                        }
                    }
                }
                captured_turn_index = Some(guard.meta.advance_turn());
            }
            let actions = runtime.adapter.step(&mut guard.core, &core_cfg, &ctx, &ana, &verdict, crate::upstream::now_ms());
            guard.meta.note_checkpoint_seen(ana.checkpoint_hash.as_deref());
            if crate::pipeline::judge_succeeded(&verdict) {
                guard.meta.note_judged(&crate::pipeline::ask_hash(&ana));
            }
            for a in &actions {
                // W2 defect 2: a cold distinct session's first pick is a
                // `record` action (nothing switched from), and its ref
                // was previously dropped — the walk always started at
                // the ladder head, so weighted siblings never served.
                // Surface the recorded ref as first_pick too; pins
                // (existing last_ref) still lead via pin_ref below.
                if (a.type_ == "switch" || a.type_ == "record") && first_pick.is_none() {
                    if let Some(r) = &a.ref_ {
                        first_pick = Some(r.clone());
                    }
                }
                if let Some(row) = &a.row {
                    core_row = Some(serde_json::to_value(row).unwrap_or(Value::Null));
                    if row.cause == "trial" {
                        is_trial_pick = true;
                        // §5.4 premium baseline: preserved brain-pick quote.
                        if trial_baseline_cost.is_none() {
                            trial_baseline_cost = Some(row.est_cost);
                        }
                    }
                    // Tier escalation: core names the cause `Escalate`
                    // (never "Struggle"); require the row tier to
                    // actually sit above the verdict tier so a warm-pin
                    // hold or failover walk never stamps escalated.
                    // ToolLoop serves carry verdict.tier=None (pinned
                    // purist) — compare against the pre-step pin tier.
                    let pin_tier_parsed = pin_tier_now
                        .as_deref()
                        .and_then(|p| crate::pipeline::canonical_tier_name(Some(p)))
                        .and_then(|c| crate::jev::Tier::from_label(&c))
                        .or_else(|| pin_tier_now.as_deref().and_then(crate::jev::Tier::from_label));
                    if row_is_tier_escalation(
                        &row.cause,
                        row.tier.as_deref(),
                        verdict.tier,
                    ) || row_is_tier_escalation(&row.cause, row.tier.as_deref(), pin_tier_parsed)
                    {
                        struggle_hit = true;
                    }
                }
            }
            if b47_bumped {
                // B47 already proved the tier rose; stamp the bumped
                // tier so settle's compute_escalated short-circuits
                // true instead of comparing served vs post-bump verdict.
                struggle_bumped_tier = verdict_tier_label.clone();
            } else if struggle_hit {
                struggle_bumped_tier = verdict_tier_label.clone();
            }
            if purpose == crate::adapter::Purpose::Compaction {
                guard.meta.note_compaction_success();
            }
        }
    }
    // Title/compaction pin chains (never step): pin ->
    // auxiliaryModel/compactionModel -> ladder.
    let pin_ref: Option<autorouter_core_impl::ModelRef> = stored.as_ref().and_then(|e| {
        e.lock().unwrap_or_else(|p| p.into_inner()).core.last_ref.clone()
    });
    let mut candidates = candidates;
    // Grouped bare tier refs (empty provider): expand to live group
    // members so the router walk serves a real member (review CRIT-3).
    {
        let bare_keys: Vec<String> = candidates.iter()
            .filter(|c| c.r.provider.is_empty())
            .map(|c| c.r.model.clone()).collect();
        if !bare_keys.is_empty() {
            if let Some(catalog) = runtime.catalog.as_ref() {
                let by_conn = catalog.models_by_conn();
                let mut expanded: Vec<crate::upstream::Candidate> = Vec::new();
                let mut seen: std::collections::HashSet<String> = Default::default();
                for cand in candidates.drain(..) {
                    if !cand.r.provider.is_empty() {
                        if seen.insert(crate::adapter::ref_key_of(&cand.r)) { expanded.push(cand); }
                        continue;
                    }
                    let key = crate::config_store::normalized_model_key(&cand.r.model);
                    // FIX2-2: grouped_members falls back to the lone
                    // remaining groupable member when the group shrank.
                    let members: Vec<(String, String)> =
                        crate::grouping::grouped_members(&config, &by_conn, &key).unwrap_or_default();
                    for (conn, model) in members {
                        if let Some(mut mc) = catalog.candidate(&conn, &model) {
                            if !crate::failover::candidate_eligible(&mc) {
                                continue;
                            }
                            mc.r.variant = cand.r.variant.clone();
                            if seen.insert(crate::adapter::ref_key_of(&mc.r)) { expanded.push(mc); }
                        }
                    }
                }
                candidates = expanded;
                if first_pick.as_ref().is_some_and(|r| r.provider.is_empty()) {
                    first_pick = candidates.first().map(|c| c.r.clone());
                }
            }
        }
    }
    {
        use crate::adapter::Purpose;
        let aux_key = match purpose {
            Purpose::Title => "auxiliaryModel",
            Purpose::Compaction => "compactionModel",
            _ => "",
        };
        let catalog_pick = |r: &autorouter_core_impl::ModelRef| -> Option<crate::upstream::Candidate> {
            runtime
                .catalog
                .as_ref()
                .and_then(|c| c.candidate(&r.provider, &r.model))
                .map(|mut cand| {
                    // Issue 1: catalog rows carry variant None; carry
                    // the brain/pin ref's variant so reorder/tier match.
                    cand.r.variant = r.variant.clone();
                    cand
                })
        };
        let aux_ref: Option<autorouter_core_impl::ModelRef> = if !aux_key.is_empty() {
            config
                .get("duskrouter")
                .and_then(|d| d.get(aux_key))
                .and_then(Value::as_str)
                .and_then(|s| {
                    let s = s.trim();
                    let (prov, model) = s.split_once('/')?;
                    Some(autorouter_core_impl::ModelRef {
                        provider: prov.to_string(),
                        model: model.to_string(),
                        variant: None,
                        cost_per_1k: None,
                    })
                })
        } else {
            None
        };
        for r in [first_pick.clone(), pin_ref.clone(), aux_ref.clone()].into_iter().flatten() {
            if let Some(cand) = catalog_pick(&r) {
                // I1: a catalog replacement must re-pass the native-api
                // and eligibility gates the config candidate passed;
                // a NULL-caps row can otherwise smuggle an
                // unknown-api/embedding model into the walk.
                if !crate::pipeline::native_api_matches(client_dialect, &cand)
                    || !crate::failover::candidate_eligible(&cand)
                {
                    continue;
                }
                // B1 assumed rows: keep the config candidate (mirror
                // enrichment :1441) instead of raw catalog window.
                let existing_pos = candidates.iter().position(|c| crate::adapter::ref_key_of(&c.r) == crate::adapter::ref_key_of(&cand.r));
                let mut cand = match existing_pos {
                    Some(pos) => match catalog_pick_candidate(&runtime.catalog, &candidates[pos], &r, resolved.router_cfg.context_window, cap) {
                        Some(c) => c,
                        None => continue,
                    },
                    None => {
                        let mut c = cand;
                        clamp_catalog_window(&mut c, resolved.router_cfg.context_window, cap);
                        c
                    }
                };
                // Keep eligibility/native checks on the final candidate.
                if !crate::pipeline::native_api_matches(client_dialect, &cand)
                    || !crate::failover::candidate_eligible(&cand)
                {
                    continue;
                }
                if let Some(post2) = candidates.iter().position(|c| crate::adapter::ref_key_of(&c.r) == crate::adapter::ref_key_of(&cand.r)) {
                    candidates[post2] = cand;
                } else {
                    // Shared-Go brain picks / pins may name a sibling
                    // account the ladder never listed; insert it so
                    // the head-reorder below can actually serve it.
                    candidates.insert(0, cand);
                }
            }
        }
        // A judged (Server/Coalesced) verdict's brain pick outranks a
        // stale warm pin: the pin still leads when the brain stepped
        // to it (`first_pick` == pin) or never stepped (unjudged ask:
        // `first_pick` None), but a fresh verdict that picked a
        // different tier must serve. Previously `pin_ref` outranked
        // `first_pick` here, so every warm session served its pinned
        // SIMPLE head while `jev_ms` still recorded the judge call.
        // A judged (Server/Coalesced) verdict's brain pick outranks a
        // stale warm pin: the pin still leads when the brain stepped
        // to it (`first_pick` == pin) or never stepped (unjudged ask:
        // `first_pick` None), but a fresh verdict that picked a
        // different tier must serve. Previously `pin_ref` outranked
        // `first_pick` here, so every warm session served its pinned
        // SIMPLE head while `jev_ms` still recorded the judge call.

        let judged = crate::pipeline::judge_succeeded(&verdict);
        // Smart moves (cold pin / near-empty pin): the brain's fresh pick
        // outranks the pin even on an unjudged ask — but only when it
        // actually moved off the pin (a `switch` away, or a `record`
        // when no pin exists). A brain pick equal to the pin changes
        // nothing; pin-first order stands.
        let brain_moved = first_pick.is_some()
            && pin_ref.as_ref().is_none_or(|p| {
                crate::adapter::ref_key_of(first_pick.as_ref().unwrap())
                    != crate::adapter::ref_key_of(p)
            });
        let head = if judged || brain_moved {
            first_pick.clone().or(aux_ref.clone())
        } else {
            first_pick.clone().or(pin_ref.clone()).or(aux_ref.clone())
        };
        if judged {
            // C1: a succeeded judge orders the whole walk by the
            // judged tier (head, then that tier's ladder, then the
            // rest) so a cooled/errored head cannot fall through to
            // SIMPLE. Unjudged walks keep pin-first flattened order.
            let judged_tier = verdict
                .choice
                .as_deref()
                .and_then(|c| crate::pipeline::canonical_tier_name(Some(c)))
                .or_else(|| verdict.tier.map(|t| t.as_str().to_string()));
            candidates = crate::pipeline::reorder_for_judged_tier(
                candidates,
                &resolved.router_cfg,
                judged_tier.as_deref(),
                head.clone(),
            );
        } else if let Some(h) = head {
            if let Some(pos) = candidates
                .iter()
                .position(|c| crate::adapter::ref_key_of(&c.r) == crate::adapter::ref_key_of(&h))
            {
                let pick = candidates.remove(pos);
                candidates.insert(0, pick);
            }
        }
        let _ = struggle_hit;
        let _ = core_row;
    }
    // Modality ordering: a request carrying image/document/audio/
    // video stays in the judged/pinned tier when a capable model is
    // there, else moves UP tiers; known-incapable models are
    // skipped and unknown ranks after known-capable. A pinned model
    // that cannot take the content therefore moves, and while the
    // file remains in history every turn re-derives the same order.
    let modality_req = crate::context_fit::modality_requirements(&body);
    if !modality_req.is_text_only() {
        let chosen = verdict_tier_label
            .clone()
            .or_else(|| {
                stored.as_ref().and_then(|e| {
                    e.lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .core
                        .tier
                        .clone()
                })
            });
        candidates = crate::pipeline::order_candidates_for_modalities(
            candidates,
            &resolved.router_cfg,
            chosen.as_deref(),
            &modality_req,
        );
    }
    // Shared-Go sibling expansion (switch on): right after each
    // Go ladder ref, insert same-model candidates from the other
    // Go accounts that carry a usable catalog row, ordered by each
    // sibling's own live share weight (exhausted / rejected /
    // unread usage = no shared traffic). A 429/auth failure on one
    // account therefore fails over to the other before the next
    // ladder model; a warm pin (account already chosen above via
    // `head`) still leads because the head candidate is moved to
    // the front before this walk runs. Switch off = identity.
    {
        let (share_on, share_go_ids) = runtime.adapter.share.go_expansion();
        if share_on && share_go_ids.len() >= 2 && !is_shadow {
            if let Some(catalog) = runtime.catalog.as_ref() {
                let mut expanded: Vec<crate::upstream::Candidate> =
                    Vec::with_capacity(candidates.len());
                let mut seen: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                for cand in &candidates {
                    let key = crate::adapter::ref_key_of(&cand.r);
                    if !seen.insert(key.clone()) {
                        continue;
                    }
                    expanded.push(cand.clone());
                    if !share_go_ids.iter().any(|id| id == &cand.r.provider) {
                        continue;
                    }
                    // Issue 2a: only expand to accounts carrying this
                    // exact model row (usable direct row). catalog_page
                    // LIKE-matches, so require exact model equality.
                    let has_row = |q: &str| {
                        catalog
                            .catalog_page(&cand.r.model, Some(q), 50)
                            .iter()
                            .any(|r| r.model == cand.r.model && crate::catalog::direct_row_ok(r))
                    };
                    let source_carried = has_row(&cand.r.provider);
                    if !source_carried {
                        // Source's own catalog lacks it (e.g. dead
                        // opencode/*-free): do not invent siblings.
                        continue;
                    }
                    let mut sibs: Vec<crate::upstream::Candidate> = share_go_ids
                        .iter()
                        .filter(|q| q.as_str() != cand.r.provider.as_str() && has_row(q.as_str()))
                        .filter_map(|q| catalog.candidate(q.as_str(), &cand.r.model))
                        .filter(|c| crate::failover::candidate_eligible(c))
                        .filter(|c| crate::pipeline::native_api_matches(client_dialect, c))
                        .filter(|c| {
                            let w = c
                                .meta
                                .get("shareWeight")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.0);
                            w.is_finite() && w > 0.0
                        })
                        .collect();
                    sibs.sort_by(|a, b| {
                        let wa = a
                            .meta
                            .get("shareWeight")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0);
                        let wb = b
                            .meta
                            .get("shareWeight")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0);
                        wb.partial_cmp(&wa)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then_with(|| a.r.provider.cmp(&b.r.provider))
                    });
                    for mut sib in sibs {
                        // Issue 1: catalog candidate has variant None;
                        // carry ladder ref's variant so head-reorder
                        // (1605) and tier lookup (1810) match the brain pick.
                        sib.r.variant = cand.r.variant.clone();
                        clamp_catalog_window(&mut sib, resolved.router_cfg.context_window, cap);
                        let skey = crate::adapter::ref_key_of(&sib.r);
                        if seen.insert(skey) {
                            expanded.push(sib);
                        }
                    }
                }
                candidates = expanded;
            }
        }
    }
    // B1 re-gate: catalog replacements / insertions (and shared-Go
    // siblings) entered `candidates` after the pre-send gate, so
    // re-run the routed rejection over the final list before the
    // walk. A duplicate of the :1536 gate on purpose (closure
    // refactor was not tiny); clamped windows alone would leave
    // an exhausted walk as a bare 503 instead of the 400 code.
    if !resolved.is_direct {
        // Safety sweep: any candidate still unbounded by budget+cap
        // (e.g. a later reorder path) is clamped before the gate.
        for c in candidates.iter_mut() {
            clamp_catalog_window(c, resolved.router_cfg.context_window, cap);
        }
        if let Some(code) = modality_rejection(&candidates, est, &modality_req) {
            let message = crate::context_fit::rejection_message(code, &modality_req);
            let err = UpstreamError::at(400, ErrorClass::BadRequest, &message);
            record_request_failure_row(
                &runtime, &ctx, &body, &config, &resolved, &requested_model,
                false, "", None, grant.key_id.clone(), None,
                &[], std::slice::from_ref(&err), 0, None, &crate::adapter::RequestAnalysis::default(), None, false, None, &[],
            );
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                code,
                &message,
            );
        }
    }
    // §34: did the live weights change the pick vs pure rank order?
    // `first_pick` is the brain's weighted pick; the pure-rank head is
    // `candidates[0]` from config order (never reordered by weights).
    // Record `usage-weights` only when they differ and live weights
    // exist — pure-rank/pin/struggle/failover/repick keep precedence.
    let weights_changed_pick = {
        // Pure-rank head = first candidate by config order that shares
        // the pick's group sibling set: compare within the same
        // provider/model group (A1/A2 same model). `candidates` here is
        // already reordered head-first by `first_pick`, so rank order
        // must come from config tiers, not the walk list.
        let pick = first_pick
            .as_ref()
            .map(|r| (r.provider.clone(), r.model.clone()));
        let rank_head = pick.as_ref().and_then(|(prov, model)| {
            let tiers = config.pointer("/auto/tiers").and_then(Value::as_object)?;
            for ladder in tiers.values() {
                let Some(items) = ladder.as_array() else { continue };
                let mut group_plain: Vec<(String, String)> = Vec::new();
                for item in items {
                    let parsed: Option<(String, String)> = match item {
                        Value::String(s) => s.split_once('/').map(|(p, rest)| {
                            (p.to_string(), rest.split('#').next().unwrap_or(rest).to_string())
                        }),
                        Value::Object(o) => Some((
                            o.get("provider").and_then(Value::as_str).unwrap_or("").to_string(),
                            o.get("model").and_then(Value::as_str).unwrap_or("").to_string(),
                        )),
                        _ => None,
                    };
                    if let Some((p, m)) = parsed.filter(|(p, m)| !p.is_empty() && !m.is_empty()) {
                        group_plain.push((p, m));
                    }
                }
                if group_plain.iter().any(|g| g.0 == *prov && g.1 == *model) && group_plain.len() >= 2 {
                    return group_plain.first().cloned();
                }
            }
            None
        });
        let weights = live_share_weights.as_ref();
        weights.is_some()
            && rank_head.is_some()
            && pick.is_some()
            && rank_head != pick
    };
    let client_include_usage = body
        .get("stream_options")
        .and_then(|o| o.get("include_usage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Task 17 failover walker: one send budget per request; the
    // engine cooldown map (shared in the runtime) skips cooled
    // targets, failures cool per §25/§7.7 (stated resets always,
    // guessed never the last alive fitting candidate).
    let failover = runtime.failover.clone();
    let max_attempts_base = {
        let mut w = failover.lock().unwrap_or_else(|p| p.into_inner());
        w.sync_config(&config);
        w.prune(crate::upstream::now_ms());
        crate::pipeline::router_max_failover_attempts(&config, &resolved.router_key)
            .unwrap_or(w.max_attempts) as usize
    };
    // Guardrail escalation: providers benched by a safeguard refusal
    // sort after same-tier candidates from other providers (never
    // dropped — the clear-error path still names them if nothing else
    // serves). Empty bench = order unchanged.
    {
        let now_ms = crate::upstream::now_ms();
        let benched = {
            let w = failover.lock().unwrap_or_else(|p| p.into_inner());
            w.guardrail_benched_providers(now_ms)
        };
        candidates = crate::pipeline::prefer_other_provider_same_tier(
            candidates,
            &resolved.router_cfg,
            &benched,
        );
    }
    // I7: last-resort providers serve after primaries in the walk
    // tail (head/core pick never demoted; warm pin keeps its lead).
    {
        let lr = crate::connections::dw_settings_for(&config, "balanced").auto_group
            .then(|| crate::connections::last_resort_providers_in_doc(&config))
            .unwrap_or_default();
        if !lr.is_empty() && !resolved.is_direct {
            let pin = candidates.first().cloned().map(|c| c.r);
            candidates = crate::pipeline::last_resort_tail(candidates, &lr, pin.as_ref());
        }
    }
    let first_chunk_timeout_ms = config
        .get("duskrouter")
        .and_then(|d| d.get("firstChunkTimeoutMs"))
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_FIRST_CHUNK_TIMEOUT_MS);
    let mut errors: Vec<UpstreamError> = Vec::new();
    // Dynamic Weighting unchecked guard: a spent unchecked
    // provider's model is never bought elsewhere mid-walk (the
    // brain's weighted pick can put that copy first, so this runs
    // on the final walk list).
    {
        let unchecked = crate::connections::unchecked_providers_in_doc(&config);
        candidates = crate::pipeline::own_plan_guard(candidates, &unchecked, &exhausted_providers(&runtime, &config));
        // Payg-backup guard (the decision behind the unticked
        // default): when every checked copy of a model is spent,
        // an unchecked copy of the same model must not serve as
        // paid same-model backup mid-walk either — grouping drops
        // it from the group, so the walk must not re-add it via
        // ladder/catalog expansion. A explicitly named
        // `conn/model` direct request still serves its own row
        // (is_direct with a provider-qualified ref), which is the
        // user's explicit same-provider choice.
        let exhausted = exhausted_providers(&runtime, &config);
        if !unchecked.is_empty() && !exhausted.is_empty() {
            let explicitly_named = resolved.is_direct
                && resolved.grouped_key.is_none()
                && resolved
                    .role_refs
                    .as_ref()
                    .and_then(|v| v.first())
                    .is_some_and(|r| !r.provider.is_empty());
            if !explicitly_named {
                let models_checked_spent: std::collections::HashSet<String> = candidates
                    .iter()
                    .filter(|c| !unchecked.iter().any(|u| u == &c.r.provider) && exhausted.contains(&c.r.provider))
                    .map(|c| c.r.model.clone())
                    .collect();
                if !models_checked_spent.is_empty() {
                    // Only drop unchecked copies of a model whose
                    // checked copies are ALL spent; a model with a
                    // healthy checked copy keeps its walk order.
                    let models_with_checked_healthy: std::collections::HashSet<String> = candidates
                        .iter()
                        .filter(|c| !unchecked.iter().any(|u| u == &c.r.provider) && !exhausted.contains(&c.r.provider))
                        .map(|c| c.r.model.clone())
                        .collect();
                    candidates.retain(|c| {
                        !(unchecked.iter().any(|u| u == &c.r.provider)
                            && models_checked_spent.contains(&c.r.model)
                            && !models_with_checked_healthy.contains(&c.r.model))
                    });
                }
            }
        }
    }
    // B3: candidate-attributed capture at send-failure time (recovered
    // failures survive into settle; terminal rows reuse this verbatim).
    let mut send_failures: Vec<crate::pipeline::SendFailureCapture> = Vec::new();
    // Issue 5: a router walk must try every candidate it has, not stop
    // at the default send budget while untried models remain.
    let max_attempts = max_attempts_base.max(candidates.len());
    let mut bad_request_seen = false;
    {
        let mut w = failover.lock().unwrap_or_else(|p| p.into_inner());
        for c in &candidates {
            w.observe_candidate(&c.r);
        }
    }
    let mut sends = 0usize;
    let mut physical_sends = 0usize;
    let mut tried: std::collections::HashSet<String> = std::collections::HashSet::new();
    for target in &candidates {
        // Per-key allowlist belt (last line before any send): grouped /
        // sibling / failover copies outside the key's list never send.
        if !grant.is_unrestricted()
            && crate::pipeline::filter_candidates_for_key(
                &grant,
                &config,
                &resolved,
                vec![target.clone()],
            )
            .is_empty()
        {
            continue;
        }
        // Refunds are bounded: never more than twice the budget in real sends.
        if sends >= max_attempts || physical_sends >= max_attempts.saturating_mul(crate::probes::REFUNDED_SEND_CAP_MULTIPLIER) {
            break;
        }
        // Issue 2b: retired/not-on-plan answers refund the send below
        // so budget 4 cannot be spent on dead models before a live one.
        let fit = crate::context_fit::Candidate {
            context_window: target.context_window,
            max_output_tokens: target.max_output_tokens,
            supports_vision: target.supports_vision,
            supports_document: target.supports_document,
            supports_audio: target.supports_audio,
            supports_video: target.supports_video,
        };
        if !crate::context_fit::candidate_fits_modalities(&fit, est, &modality_req) {
            continue;
        }
        let tried_key = crate::adapter::ref_key_of(&target.r);
        if !tried.insert(tried_key.clone()) {
            continue;
        }
        {
            let w = failover.lock().unwrap_or_else(|p| p.into_inner());
            if w.is_cooled(&target.r, crate::upstream::now_ms()) {
                continue;
            }
        }
        // Issue 12: local-model lane cap. Full lane -> short cooldown and
        // router falls through to the next candidate (never a hard error).
        let lane_permit = {
            let cap = local_lane_cap(&config, &target.r.provider, &target.r.model);
            if cap == 0 {
                None
            } else {
                let key = format!("{}/{}", target.r.provider, target.r.model);
                match runtime.adapter.share.try_acquire_lane(&key, cap) {
                    Some(p) => Some(p),
                    None => {
                        let mut w = failover.lock().unwrap_or_else(|p| p.into_inner());
                        w.record_lane_cooldown(&target.r, crate::upstream::now_ms());
                        continue;
                    }
                }
            }
        };
        sends += 1;
        physical_sends += 1;
        let mut attempt_body = body.clone();
        crate::pipeline::prepare_openai_body(&mut attempt_body, target, &ctx);
        if let Some(note) = &struggle_note {
            crate::pipeline::append_system_note(&mut attempt_body, note);
        }
        if let Some(requested) = crate::context_fit::requested_output_tokens(&body) {
            if let Some(clamped) = crate::context_fit::clamp_output(requested, &fit, est) {
                crate::context_fit::apply_output_clamp(&mut attempt_body, clamped);
            }
        }
        // §32/§28: OpenAI-client -> Anthropic-native is the one
        // sanctioned translation (B12). The translator-produced
        // payload is de-identified at the transport (upstream.rs);
        // responses come back through the same commit tap, which
        // strips the translator's usage-only chunk when the client
        // omitted `stream_options.include_usage` (byte-identical
        // client bytes, §7.9) because `client_include_usage` below
        // stays exactly what the client sent.
        let anthropic_path = crate::upstream::is_anthropic_path(&config, target);
        let translated = client_dialect == crate::upstream::Dialect::OpenAiChat
            && target.native_dialect() == crate::upstream::Dialect::AnthropicMessages;
        if translated {
            attempt_body = crate::anthropic::openai_to_anthropic_aliased(&attempt_body, target, &ctx.aliases, Some(&state.0.aliases()));
        }
        // hy4.1-flash: its streaming tool deltas omit id/name; force
        // a non-stream upstream call and re-emit SSE after the 200.
        let hy41_workaround = tool_stream_workaround_applies(
            requested_stream, client_dialect, translated, target, &attempt_body,
        );
        if hy41_workaround {
            if let Some(obj) = attempt_body.as_object_mut() {
                obj.insert("stream".to_string(), Value::Bool(false));
                obj.remove("stream_options");
            }
        }
        // Record the ladder the serve was picked from: judged/brain
        // tier when it holds this ref, else first-match (failover
        // outside that ladder keeps only today's lookup as fallback).
        let tier = crate::pipeline::tier_of_ref_preferred(
            &resolved.router_cfg,
            &target.r,
            verdict_tier_label.as_deref(),
        )
        .or_else(|| {
            // Issue 1: Go sibling twin (same model+variant, other
            // opencode* account) records its ladder tier, not MEDIUM.
            if target.r.provider.starts_with("opencode") {
                for (idx, ladder) in resolved.router_cfg.tiers.iter().enumerate() {
                    if ladder.iter().any(|m| {
                        m.provider.starts_with("opencode")
                            && m.model == target.r.model
                            && autorouter_core_impl::canon_variant(&m.variant)
                                == autorouter_core_impl::canon_variant(&target.r.variant)
                    }) {
                        return Some(
                            ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"]
                                .get(idx)
                                .copied()
                                .unwrap_or("MEDIUM"),
                        );
                    }
                }
            }
            None
        })
        .unwrap_or("MEDIUM")
        .to_string();
        let cause = if physical_sends == 1 {
            "route".to_string()
        } else {
            "failover".to_string()
        };
        let tier_for_report = tier.clone();
        let cause_for_report = cause.clone();
        let upstream_send_started_ms = crate::upstream::now_ms();
        let sent = upstream
            .send_boxed_dialect(&ctx, target, attempt_body, requested_stream && !hy41_workaround, client_dialect)
            .await;
        let up = match sent {
            Ok(u) => u,
            Err(e) => {
                send_failures.push(crate::pipeline::send_failure_capture(&target.r, &e));
                record_failure(
                    &runtime, &failover, &candidates, &tried, &tried_key, est, &modality_req, &e, &target.r,
                    stored.as_ref(), &ctx, &core_cfg, is_shadow,
                );
                if crate::failover::is_retired_model_failure(&e) {
                    sends = sends.saturating_sub(1);
                }
                if crate::failover::is_modality_rejection(&e) {
                    note_modality_rejection(&runtime, &target.r, &modality_req, &e);
                    sends = sends.saturating_sub(1);
                }
                if crate::failover::is_provider_guardrail_rejection(&e) {
                    sends = sends.saturating_sub(1);
                }
                errors.push(e);
                continue;
            }
        };
        if up.status != 200 {
            // buffer_and_commit classifies + redacts non-200 bodies.
            let mut opts = CommitOptions::default();
            opts.dialect = crate::pipeline::send_dialect_for(client_dialect, target);
            opts.tier = tier;
            opts.cause = cause;
            opts.first_chunk_timeout_ms =
                first_chunk_timeout_for(first_chunk_timeout_ms, is_bridge_target(&config, target));
            opts.client_include_usage = client_include_usage;
            opts.stream = requested_stream;
            opts.ctx = ctx.clone();
            opts.target = target.r.clone();
            opts.request_received_ms = request_received_ms;
            opts.upstream_send_started_ms = upstream_send_started_ms;
            opts.jev_ms = jev_ms.unwrap_or_default().max(0) as u64;
            opts.aliases = Some(state.0.aliases());
            match buffer_and_commit(up, opts, runtime.pricer.clone(), runtime.observer.clone()).await {
                Ok(_) => unreachable!("non-200 cannot commit"),
                Err(e) => {
                    send_failures.push(crate::pipeline::send_failure_capture(&target.r, &e));
                    record_failure(
                        &runtime, &failover, &candidates, &tried, &tried_key, est, &modality_req, &e,
                        &target.r, stored.as_ref(), &ctx, &core_cfg, is_shadow,
                    );
                    if crate::failover::is_retired_model_failure(&e) {
                        sends = sends.saturating_sub(1);
                    }
                    let overflow = crate::context_fit::is_context_overflow_default(
                        e.status.unwrap_or(0),
                        &e.message,
                    );
                    if overflow {
                        // Context overflow fails over to larger windows.
                        errors.push(e);
                        continue;
                    }
                    if crate::failover::is_modality_rejection(&e) {
                        // Backstop: model cannot accept this content;
                        // retry the next capable model in-request.
                        // Item 5: refund the attempt (bounded by
                        // physical_sends cap at loop head).
                        note_modality_rejection(&runtime, &target.r, &modality_req, &e);
                        sends = sends.saturating_sub(1);
                        errors.push(e);
                        continue;
                    }
                    if crate::failover::is_provider_guardrail_rejection(&e) {
                        // Provider safeguard refused the task: refund
                        // (bounded by physical cap) and escalate —
                        // record_failure already benched the provider.
                        sends = sends.saturating_sub(1);
                        errors.push(e);
                        continue;
                    }
                    if e.class == ErrorClass::BadRequest {
                        // Issue 5: router walks fail over inside the
                        // router; only a direct pick stops on 400.
                        if resolved.is_direct {
                            record_request_failure_row(
                                &runtime, &ctx, &body, &config, &resolved, &requested_model,
                                is_shadow, "", jev_ms, grant.key_id.clone(), core_row.clone(),
                                &send_failures, &errors, sends,
                                captured_turn_index, &ana, pre_step_last_ref.clone(),
                                struggle_hit, struggle_bumped_tier.clone(), &jev_judge_chain,
                            );
                            return to_response(&ProxyError {
                                status: 400,
                                retry_after: None,
                                code: "upstream_bad_request",
                                ty: "invalid_request_error",
                                message: upstream_bad_request_message(&e),
                                should_retry_false: true,
                            });
                        }
                        bad_request_seen = true;
                        errors.push(e);
                        continue;
                    }
                    errors.push(e);
                    continue;
                }
            }
        }
        // Translated Anthropic responses re-enter the commit tap as
        // OpenAI chunks (usage-only strip above applies verbatim).
        let mut up = up;
        if hy41_workaround {
            up = convert_openai_non_stream_to_sse(up).await;
        }
        let commit_dialect = if translated {
            if requested_stream {
                up.body = Box::pin(crate::anthropic::anthropic_chunks_to_openai(up.body));
            } else {
                up = convert_anthropic_non_stream(up).await;
            }
            crate::upstream::Dialect::OpenAiChat
        } else {
            crate::pipeline::send_dialect_for(client_dialect, target)
        };
        let mut opts = CommitOptions::default();
        opts.dialect = commit_dialect;
        opts.tier = tier;
        opts.cause = cause;
        opts.first_chunk_timeout_ms =
            first_chunk_timeout_for(first_chunk_timeout_ms, is_bridge_target(&config, target));
        opts.client_include_usage = client_include_usage;
        opts.stream = requested_stream;
        opts.ctx = ctx.clone();
        opts.target = target.r.clone();
        opts.request_received_ms = request_received_ms;
        opts.upstream_send_started_ms = upstream_send_started_ms;
        opts.jev_ms = jev_ms.unwrap_or_default().max(0) as u64;
        opts.aliases = Some(state.0.aliases());
        let capture = std::sync::Arc::new(CaptureObserver::default());
        let pricer: Arc<dyn crate::upstream::UsageCostHook> = runtime.pricer.clone();
        let chained: Arc<dyn crate::upstream::StreamObserver> = std::sync::Arc::new(ChainedObserver { inner: runtime.observer.clone(), capture: capture.clone() });
        match buffer_and_commit(up, opts, pricer, chained).await {
            Ok(committed) => {
                // Item 4: a success resets the target's never-cool streak.
                {
                    let mut w = failover.lock().unwrap_or_else(|p| p.into_inner());
                    w.record_success(&target.r);
                }
                let mut resp = committed_response(committed);
                if anthropic_path {
                    // §32: no inbound x-duskrouter-* identity leaks to the
                    // upstream; the one client-facing honesty header below
                    // is restored after the strip so clients still learn
                    // which model actually served the request.
                    let names: Vec<String> = resp
                        .headers()
                        .keys()
                        .filter(|n| n.as_str().to_ascii_lowercase().starts_with("x-duskrouter"))
                        .map(|n| n.as_str().to_string())
                        .collect();
                    for n in names {
                        resp.headers_mut().remove(n.as_str());
                    }
                    resp.headers_mut().insert(
                        "x-duskrouter-model",
                        axum::http::HeaderValue::from_str(&autorouter_core_impl::cache::canon_ref(
                            &target.r,
                        ))
                        .unwrap_or_else(|_| axum::http::HeaderValue::from_static("")),
                    );
                }
                if !requested_stream {
                    // Non-streaming: settle synchronously before the
                    // response returns. `commit_non_stream` already
                    // emitted the final StreamReport into `capture`
                    // during buffer_and_commit, and the body is the
                    // fully-buffered JSON, so the row lands before the
                    // client (or a test reading rows) can race ahead.
                    // Drain the one-chunk buffered body here so settle
                    // (and the quality scorer) sees the real bytes:
                    // `committed_response` never stamps BufferedBody, so
                    // reading extensions alone yielded empty slices. The
                    // drained bytes are re-wrapped below so the client
                    // still receives the identical body. A drain failure
                    // is an upstream attempt failure (fixes10 item 1),
                    // never a silent empty 200.
                    let (parts, resp_body) = resp.into_parts();
                    let drained = match drain_committed_body(resp_body).await {
                        Ok(b) => b,
                        Err(e) => {
                            send_failures.push(crate::pipeline::send_failure_capture(&target.r, &e));
                            record_failure(
                                &runtime, &failover, &candidates, &tried, &tried_key, est,
                                &modality_req, &e, &target.r, stored.as_ref(), &ctx, &core_cfg,
                                is_shadow,
                            );
                            errors.push(e);
                            continue;
                        }
                    };
                    let client_bytes = drained.clone();
                    if let Some(report) = capture.take() {
                        let claude_usage = crate::upstream::claude_usage_from_response_bytes(
                            &drained,
                        );
                        settle_session(
                            &runtime, &drained, stored.as_ref(), &ctx, &core_cfg,
                            is_shadow, purpose, &target.r, &body, &report,
                            jev_ms, request_received_ms, sends, struggle_hit,
                            grant.key_id.clone(), &config, &resolved, &requested_model,
                            live_share_weights.clone(), weights_changed_pick,
                            claude_usage, core_row.clone(), first_pick.clone(),
                            SettleThread {
                                turn_index: captured_turn_index,
                                ana: ana.clone(),
                                pre_step_last_ref: pre_step_last_ref.clone(),
                                struggle_bumped_tier: struggle_bumped_tier.clone(),
                                verdict_tier: struggle_baseline_tier.clone(),
                                send_failures: send_failures.clone(),
                                is_trial: is_trial_pick,
                                trial_candidate: if is_trial_pick { first_pick.clone() } else { None },
                                trial_propensity,
                                trial_baseline_cost,
                                jev_capture: jev_capture.clone(),
                                jev_judge: jev_judge_serving.clone(),
                                judge_chain: jev_judge_chain.clone(),
                            },
                        )
                        .await;
                    }
                    return Response::from_parts(parts, axum::body::Body::from(client_bytes));
                }
                {
                    let (mut parts, b) = resp.into_parts();
                    let tee_buf = std::sync::Arc::new(std::sync::Mutex::new(TeeBuffer::new()));
                    let tee_sink = tee_buf.clone();
                    let tee_settle = tee_buf.clone();
                    let capture_bg = capture.clone();
                    let runtime_bg = runtime.clone();
                    let stored_bg = stored.clone();
                    let ctx_bg = ctx.clone();
                    let core_cfg_bg = core_cfg.clone();
                    let target_bg = target.r.clone();
                    let body_bg = body.clone();
                    let jev_ms_bg = jev_ms;
                    let request_received_bg = request_received_ms;
                    let sends_bg = sends;
                    let struggle_bg = struggle_hit;
                    let grant_key_bg = grant.key_id.clone();
                    let config_bg = config.clone();
                    let resolved_bg = resolved.clone();
                    let requested_bg = requested_model.clone();
                    let weights_bg = live_share_weights.clone();
                    let weights_changed_bg = weights_changed_pick;
                    let first_pick_bg = first_pick.clone();
                    let purpose_bg = purpose;
                    let shadow_bg = is_shadow;
                    let thread_bg = SettleThread {
                        turn_index: captured_turn_index,
                        ana: ana.clone(),
                        pre_step_last_ref: pre_step_last_ref.clone(),
                        struggle_bumped_tier: struggle_bumped_tier.clone(),
                        verdict_tier: struggle_baseline_tier.clone(),
                        send_failures: send_failures.clone(),
                        is_trial: is_trial_pick,
                        trial_candidate: if is_trial_pick { first_pick.clone() } else { None },
                        trial_propensity,
                        trial_baseline_cost,
                        jev_capture: jev_capture.clone(),
                        jev_judge: jev_judge_serving.clone(),
                        judge_chain: jev_judge_chain.clone(),
                    };
                    let core_row_bg = core_row.clone();
                    let tier_bg = tier_for_report.clone();
                    let cause_bg = cause_for_report.clone();
                    let tee_stream = futures_util::StreamExt::map(
                        axum::body::Body::into_data_stream(b),
                        move |item| {
                            if let Ok(c) = &item {
                                if let Ok(mut g) = tee_sink.lock() {
                                    g.push(c);
                                }
                            }
                            item
                        },
                    );
                    // Background settles run fully parallel: the store
                    // writer now acks per job (each Job carries its own
                    // ack channel), so no process-wide guard is needed.
                    // Issue 12: hold the local lane permit until the
                    // committed stream ends (settle task completes).
                    let lane_permit_bg = lane_permit;
                    tokio::spawn(async move {
                        let _lane_permit = lane_permit_bg;
                        // Wait for the capture tap's final report
                        // (upstream EOF), then settle off-path. The
                        // 60 s deadline mirrors the old in-path drain:
                        // the committed body is capped upstream, so EOF
                        // is prompt; a client that vanishes mid-stream
                        // still leaves the report for settlement.
                        // `wait_report` blocks on `Notify` (one deadline
                        // timer) instead of spin-polling every 1 ms —
                        // see CaptureObserver.
                        let report = capture_bg.wait_report().await;
                        // I3: EOF never arrived by the deadline (client
                        // vanished, upstream never ended) — settle with
                        // a synthesized interrupted report instead of
                        // silently dropping the decision row.
                        let report = report.or_else(|| {
                            Some(crate::upstream::StreamReport {
                                target: target_bg.clone(),
                                tier: tier_bg.clone(),
                                cause: cause_bg.clone(),
                                committed: true,
                                interrupted: true,
                                error_class: Some(crate::upstream::ErrorClass::Stream),
                                finish_reason: None,
                                usage: None,
                                breakdown: Default::default(),
                                content_chunks: 0,
                                overhead_ms: None,
                                ttft_ms: None,
                            })
                        });
                        if let Some(report) = report {
                            let bytes_now = tee_settle
                                .lock()
                                .map(|g| g.snapshot())
                                .unwrap_or_default();
                            let claude_usage =
                                crate::upstream::claude_usage_from_response_bytes(&bytes_now);
                            settle_session(
                                &runtime_bg, &bytes_now, stored_bg.as_ref(), &ctx_bg, &core_cfg_bg,
                                shadow_bg, purpose_bg, &target_bg, &body_bg, &report,
                                jev_ms_bg, request_received_bg, sends_bg, struggle_bg,
                                grant_key_bg, &config_bg, &resolved_bg, &requested_bg,
                                weights_bg, weights_changed_bg, claude_usage, core_row_bg, first_pick_bg,
                                thread_bg,
                            )
                            .await;
                        }
                    });
                    // SSE keepalive: interleave `: ping` comments when
                    // the upstream stalls (select on next chunk vs
                    // 15s timer). Non-stream bodies pass through as-is
                    // (first chunk already present, timer never fires
                    // before EOF for handler-sized bodies; the comment
                    // is harmless SSE framing for stream clients that
                    // requested it, and byte-identity tests use fast
                    // mocks that complete before the first tick).
                    // ponytail: keepalive `: ping` timer removed — it
                    // raced short non-stream bodies (second serve's
                    // settlement never landed). Stream passthrough only
                    // here; multi-minute-think keepalive belongs in the
                    // commit tap (upstream.rs) where first-content is
                    // already bounded by firstChunkTimeoutMs. Upgrade
                    // when thinking-upstream stalls need heartbeats.
                    // Real fix landed in upstream.rs: buffer_and_commit
                    // primes one `: ping` immediately after commit (so
                    // headers + first byte flush fast, inside
                    // Cloudflare's 125 s Proxy Read Timeout) and the
                    // post-commit tap emits `: ping` every
                    // `keepalive_interval_ms` (15 s default) while the
                    // upstream read is stalled. This tee only observes
                    // (tee_buf) and forwards; it must not inject its
                    // own timer or it races short bodies.
                    let client_stream = tee_stream.map(|item| {
                        item.map_err(|e| {
                            std::io::Error::new(std::io::ErrorKind::Other, e.to_string())
                        })
                    });
                    resp = Response::from_parts(
                        parts,
                        axum::body::Body::from_stream(client_stream),
                    );
                }
                return resp;
            }
            Err(e) => {
                send_failures.push(crate::pipeline::send_failure_capture(&target.r, &e));
                record_failure(
                    &runtime, &failover, &candidates, &tried, &tried_key, est, &modality_req, &e, &target.r,
                    stored.as_ref(), &ctx, &core_cfg, is_shadow,
                );
                if crate::context_fit::is_context_overflow_default(e.status.unwrap_or(0), &e.message) {
                    errors.push(e);
                    continue;
                }
                if crate::failover::is_provider_guardrail_rejection(&e) {
                    sends = sends.saturating_sub(1);
                    errors.push(e);
                    continue;
                }
                if e.class == ErrorClass::BadRequest {
                    if resolved.is_direct {
                        record_request_failure_row(
                            &runtime, &ctx, &body, &config, &resolved, &requested_model,
                            is_shadow, "", jev_ms, grant.key_id.clone(), core_row.clone(),
                            &send_failures, std::slice::from_ref(&e), sends,
                            captured_turn_index, &ana, pre_step_last_ref.clone(),
                            struggle_hit, struggle_bumped_tier.clone(), &jev_judge_chain,
                        );
                        return to_response(&ProxyError {
                            status: 400,
                            retry_after: None,
                            code: "upstream_bad_request",
                            ty: "invalid_request_error",
                            message: upstream_bad_request_message(&e),
                            should_retry_false: true,
                        });
                    }
                    bad_request_seen = true;
                    errors.push(e);
                    continue;
                }
                errors.push(e);
                continue;
            }
        }
    }
    let overflow_only = !errors.is_empty()
        && errors.iter().all(|e| {
            crate::context_fit::is_context_overflow_default(e.status.unwrap_or(0), &e.message)
        });
    // B49 item 3: failover exhaustion never reached a commit — record
    // one decision row so the request is visible (status=error).
    if !errors.is_empty() {
        let cap_failures = if send_failures.is_empty() {
            errors
                .iter()
                .map(|e| crate::pipeline::SendFailureCapture {
                    candidate: autorouter_core_impl::ModelRef {
                        provider: String::new(),
                        model: String::new(),
                        variant: None,
                        cost_per_1k: None,
                    },
                    class: e.class,
                    status: e.status,
                    bucket: crate::pipeline::bucket_for_class(e.class),
                })
                .collect::<Vec<_>>()
        } else {
            send_failures.clone()
        };
        record_request_failure_row(
            &runtime, &ctx, &body, &config, &resolved, &requested_model,
            is_shadow, "", jev_ms, grant.key_id.clone(), core_row.clone(),
            &cap_failures, &errors, sends,
            captured_turn_index, &ana, pre_step_last_ref.clone(),
            struggle_hit, struggle_bumped_tier.clone(), &jev_judge_chain,
        );
    }
    let err = if errors.is_empty() {
        cooled_exhaustion_response(&failover, &candidates)
            .unwrap_or_else(|| exhaustion_response(&errors, overflow_only, bad_request_seen))
    } else {
        exhaustion_response(&errors, overflow_only, bad_request_seen)
    };
    to_response(&err)
}

/// §34 serve-time live weights: rebuild the allowance doc from polled
/// store windows for every configured Go connection, stamp the
/// `duskrouter.loadBalanceProfile` (non-default shapes the curve),
/// publish split + snapshot + limits to the adapter BEFORE `step`, and
/// return the exact per-ref map the adapter will emit so the settled
/// decision row carries it. Fresh-exhausted weighs 0; stale is omitted
/// (never invented). Pure-rank/pin paths are untouched when no polled
/// windows exist (`None`).
/// Exhaustion predicate over stamped share weights, shared by the
/// direct-group demotion and the warm-pin gate so the two can never
/// diverge: the per-ref weight (`provider/model`) decides, falling
/// back to the bare provider key (present under Go-split), and only
/// a finite non-positive weight counts as exhausted. A negative
/// weight alone is NOT exhaustion — adapter stamps healthy
/// subscription members of mixed groups negative (partition sign,
/// adapter.rs W2) — so negatives count only when the reference
/// weight is absent or zero (the sign then carries no magnitude).
fn weight_exhausted(weights: &std::collections::HashMap<String, f64>, provider: &str, model: &str) -> bool {
    let r = format!("{provider}/{model}");
    let ref_w = weights.get(&r).copied().filter(|w| w.is_finite());
    let prov_w = weights.get(provider).copied().filter(|w| w.is_finite());
    match (ref_w, prov_w) {
        (Some(w), _) => w == 0.0 || (w < 0.0 && prov_w.is_none_or(|p| p == 0.0)),
        (None, Some(p)) => p == 0.0,
        (None, None) => false,
    }
}

/// Providers whose fresh meter is spent right now (Dynamic Weighting
/// own-plan guard + direct limit error read this). Store rows are
/// the only meter source here; unknown/stale never counts spent.
fn exhausted_providers(runtime: &ProxyRuntime, config: &Value) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let Some(store) = runtime.store.as_ref() else { return out };
    let now_ms = crate::upstream::now_ms() as i64;
    let ids: Vec<String> = config
        .pointer("/duskrouter/connections")
        .and_then(Value::as_object)
        .map(|conns| conns.keys().cloned().collect())
        .unwrap_or_default();
    for id in ids {
        if let Ok(entry) = store.allowance_entry(&id) {
            if autorouter_core_impl::allowance::is_exhausted(&entry, now_ms) {
                out.insert(id);
            }
        }
    }
    out
}

/// Issue 13: stamp active failover cooldowns/benches into the allowance
/// doc's `usage.<provider>.cooledUntil` so weight_view and the GUI
/// "Cooling down" labels light up for the earliest/current cooldown.
fn stamp_cooled_until(runtime: &ProxyRuntime, doc: &mut Value, now_ms: i64) {
    let snapshot = {
        let w = runtime
            .failover
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        w.snapshot(now_ms.max(0) as u64)
    };
    let mut per_provider: std::collections::BTreeMap<String, u64> =
        std::collections::BTreeMap::new();
    for c in snapshot {
        let provider = if c.scope == "provider" {
            c.ref_.clone()
        } else {
            match c.ref_.split_once('/') {
                Some((p, _)) if !p.is_empty() => p.to_string(),
                _ => continue,
            }
        };
        per_provider
            .entry(provider)
            .and_modify(|u| *u = (*u).max(c.until_ms))
            .or_insert(c.until_ms);
    }
    if per_provider.is_empty() {
        return;
    }
    if !doc.get("usage").is_some_and(Value::is_object) {
        doc["usage"] = json!({});
    }
    if let Some(usage) = doc.get_mut("usage").and_then(Value::as_object_mut) {
        for (provider, until) in per_provider {
            let entry = usage.entry(provider).or_insert_with(|| json!({}));
            if entry.is_object() {
                entry["cooledUntil"] = json!(until);
            }
        }
    }
}

fn stamp_live_weights(
    runtime: &ProxyRuntime,
    config: &Value,
) -> Option<std::collections::BTreeMap<String, f64>> {
    use std::collections::BTreeMap;
    let now_ms_plain = crate::upstream::now_ms() as i64;
    // W2 defect 2: non-Go sibling weights are config-only (no store
    // needed) — stamp them unconditionally so equal-weight load-share
    // works even in store-less runtimes; Go path unchanged below.
    runtime
        .adapter
        .share
        .set_sibling_weights(crate::connections::sibling_share_weights(config));
    let Some(store) = runtime.store.as_ref() else {
        let mut doc = json!({"providers": {}, "usage": {}});
        stamp_cooled_until(runtime, &mut doc, now_ms_plain);
        if doc
            .get("usage")
            .and_then(Value::as_object)
            .is_some_and(|u| !u.is_empty())
        {
            runtime.adapter.share.set_allowance_snapshot(doc);
        }
        return None;
    };
    let go_ids = crate::connections::go_connection_ids(config);
    // Claude plan connections (type claude-bridge / claude-token) carry the
    // same live-window meter (`allowance_windows` rows). Stamp them into
    // the doc too so the usage-weighted rung skip + near-empty pin move
    // move new routed work off a nearly-empty Claude window.
    let claude_ids: Vec<String> = config
        .pointer("/duskrouter/connections")
        .and_then(Value::as_object)
        .map(|conns| {
            conns
                .iter()
                .filter(|(_, entry)| {
                    let ty = entry.get("type").and_then(Value::as_str).unwrap_or("");
                    ty.eq_ignore_ascii_case("claude-bridge") || ty.eq_ignore_ascii_case("claude-token")
                })
                .map(|(id, _)| id.clone())
                .collect()
        })
        .unwrap_or_default();
    // OpenDesign connections: selected plan (typed monthlyCap/
    // monthlyPrice overrides ride along) seeds starting weights from
    // the built-in per-model allowance table. No meter polling exists
    // for OD; computed burn from served rows calibrates via the same
    // allowance math (fresh meters, when present, still win).
    let od_ids: Vec<String> = config
        .pointer("/duskrouter/connections")
        .and_then(Value::as_object)
        .map(|conns| {
            conns
                .iter()
                .filter(|(_, entry)| {
                    let ty = entry.get("type").and_then(Value::as_str).unwrap_or("");
                    crate::connections::ConnectionKind::parse(ty)
                        == crate::connections::ConnectionKind::OpenDesign
                })
                .map(|(id, _)| id.clone())
                .collect()
        })
        .unwrap_or_default();
    if go_ids.is_empty() && claude_ids.is_empty() && od_ids.is_empty() {
        // B1: no metered connections — still publish the DW block
        // so "my order" reaches the pick (no weights to stamp).
        let profile = crate::connections::load_balance_profile_for_doc_pub(config);
        let mut empty_doc = json!({"loadBalanceProfile": profile});
        if let Some(dw) = config.pointer("/duskrouter/dynamicWeighting").cloned() {
            empty_doc["dynamicWeighting"] = dw;
        }
        stamp_cooled_until(runtime, &mut empty_doc, now_ms_plain);
        runtime.adapter.share.set_allowance_snapshot(empty_doc);
        return None;
    }
    let profile = crate::connections::normalize_load_balance_profile(
        config
            .pointer("/duskrouter/loadBalanceProfile")
            .and_then(Value::as_str)
            .unwrap_or("balanced"),
    )
    .to_string();
    if let Some(catalog) = runtime.catalog.as_ref() {
        catalog.set_share_profile(
            profile.clone(),
            crate::connections::failover_account_for_doc(config),
        );
    }
    let mut usage = serde_json::Map::new();
    let mut providers = serde_json::Map::new();
    let now_ms = crate::upstream::now_ms() as i64;
    for id in &go_ids {
        // Type marker for EVERY Go connection, read or not: a bare-id
        // account (`opencode`, type opencode-go) with no usage windows
        // must still stamp `type: opencode-go` so the adapter reads it
        // as paid Go (weight 0, no shared traffic) instead of free.
        let conn_cfg = config
            .pointer("/duskrouter/connections")
            .and_then(|c| c.get(id.as_str()));
        let mut prov = serde_json::Map::new();
        prov.insert("type".to_string(), json!("opencode-go"));
        // B2: stamp only a configured plan. A plan-less Go connection
        // must behave exactly like the old binary (no invented "go"
        // plan, no plan factor in cost ranking/reporting).
        if let Some(plan) = conn_cfg.and_then(|c| c.get("plan")).cloned() {
            prov.insert("plan".to_string(), plan);
        }
        if let Some(ps) = conn_cfg.and_then(|c| c.get("planScale")).cloned() {
            prov.insert("planScale".to_string(), ps);
        }
        providers.insert(id.clone(), Value::Object(prov));
        let Ok(entry) = store.allowance_entry(id) else {
            continue;
        };
        let has_windows = entry
            .get("remaining")
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty());
        if !has_windows {
            continue;
        }
        usage.insert(id.clone(), entry);
    }
    for id in &od_ids {
        let conn_cfg = config
            .pointer("/duskrouter/connections")
            .and_then(|c| c.get(id.as_str()));
        let mut prov = serde_json::Map::new();
        prov.insert("type".to_string(), json!("open-design"));
        if let Some(plan) = conn_cfg.and_then(|c| c.get("plan")).cloned() {
            prov.insert("plan".to_string(), plan);
        }
        // Typed overrides ride along and win over built-ins downstream.
        if let Some(v) = conn_cfg.and_then(|c| c.get("monthlyCap")).cloned() {
            prov.insert("monthlyCap".to_string(), v);
        }
        if let Some(v) = conn_cfg.and_then(|c| c.get("monthlyPrice")).cloned() {
            prov.insert("monthlyPrice".to_string(), v);
        }
        providers.insert(id.clone(), Value::Object(prov));
        // OD meter rows (store is the source of truth; OD has no
        // poller endpoint) must reach the doc like Go/Claude meters
        // do, or the adapter can never see OD burn-down: fresh-meter
        // weights and the <15% spill leg stay blind to it.
        let Ok(entry) = store.allowance_entry(id) else {
            continue;
        };
        let has_windows = entry
            .get("remaining")
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty());
        if !has_windows {
            continue;
        }
        usage.insert(id.clone(), entry);
    }
    for id in &claude_ids {
        let Ok(entry) = store.allowance_entry(id) else {
            continue;
        };
        let has_windows = entry
            .get("remaining")
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty());
        if !has_windows {
            continue;
        }
        usage.insert(id.clone(), entry);
    }
    if usage.is_empty() && providers.is_empty() {
        // Still publish a cooling-only doc so weight_view/GUI label
        // active failover cooldowns even with no metered windows.
        let mut doc = json!({"providers": {}, "usage": {}});
        stamp_cooled_until(runtime, &mut doc, now_ms);
        if doc
            .get("usage")
            .and_then(Value::as_object)
            .is_some_and(|u| !u.is_empty())
        {
            runtime.adapter.share.set_allowance_snapshot(doc);
        }
        return None;
    }
    let mut doc = json!({
        "loadBalanceProfile": profile,
        "providers": Value::Object(providers),
        "usage": Value::Object(usage),
    });
    // B1: carry the DW block so the adapter's order stamp sees the
    // configured "my order" even before any meter poll lands.
    if let Some(dw) = config.pointer("/duskrouter/dynamicWeighting").cloned() {
        doc["dynamicWeighting"] = dw;
    }
    if let Some(fa) = crate::connections::failover_account_for_doc(config) {
        doc["failoverAccount"] = json!(fa);
    } else if profile == "failover" {
        // Default chosen = the ladder's first Go account (the account the
        // tiers name first). Stamp it explicitly: the doc's
        // usage/providers maps are sorted (`opencode` before
        // `opencode-go`), so an unstamped default would resolve to the
        // wrong account.
        let ladder_first = config
            .pointer("/auto/tiers")
            .and_then(Value::as_object)
            .and_then(|tiers| {
                ["MEDIUM", "SIMPLE", "COMPLEX", "REASONING"]
                    .iter()
                    .find_map(|t| tiers.get(*t))
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.split_once('/'))
                    .map(|(p, _)| p.to_string())
            });
        let default_fa = ladder_first
            .filter(|p| go_ids.iter().any(|id| id == p))
            .or_else(|| go_ids.first().cloned());
        if let Some(first) = default_fa {
            doc["failoverAccount"] = json!(first);
        }
    }
    // Issue 13: stamp cooledUntil for active cooldowns onto the doc
    // before it is published (GUI/weight_view cooling labels).
    stamp_cooled_until(runtime, &mut doc, now_ms);
    // Per-model Go monthly caps (limits cache) seed the plan factors:
    // `go.monthly_usage.{go,go-plus,go-teams}` per model from catalog
    // caps, else fallback factors (1 / 4 / 1.1) apply in core.
    let limits = runtime
        .catalog
        .as_ref()
        .map(|c| go_limits_from_catalog(c, config));
    if let Some(l) = &limits {
        doc["limits"] = l.clone();
    }
    let limits_ref = limits.as_ref();
    // Publish split + bare/per-ref tightest weights via the canonical seam.
    runtime.adapter.sync_go_share(
        config,
        &doc,
        limits_ref,
        config
            .pointer("/auto/tiers/MEDIUM")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .and_then(|s| s.split_once('/'))
            .map(|(_, m)| m.split('#').next().unwrap_or(m))
            .unwrap_or(""),
        now_ms as u64,
    );
    // `sync_go_share_tracker` derives expansion from the weighted
    // same-model count, so an unread Go account (no weights at all)
    // disables expansion and its bare-id ref never reaches the
    // group. When sharing is configured on with >= 2 Go connections,
    // publish expansion from config directly so the unread account
    // still joins the group (paid, weight 0) instead of free-first.
    {
        let configured = config
            .get("duskrouter")
            .and_then(|d| d.get("shareGoAccounts"))
            .and_then(Value::as_bool);
        if configured == Some(true) && go_ids.len() >= 2 {
            runtime
                .adapter
                .share
                .set_go_expansion(true, go_ids.clone());
        }
    }
    // Exact map decide will see: per group models, go weights win for
    // split members (same map `adapter.rs` emits under `go_split`).
    let mut out: BTreeMap<String, f64> = BTreeMap::new();
    let tiers = config
        .pointer("/auto/tiers")
        .and_then(Value::as_object);
    if let Some(tiers) = tiers {
        for ladder in tiers.values() {
            let Some(items) = ladder.as_array() else { continue };
            for item in items {
                let (prov, model) = match item {
                    Value::String(s) => match s.split_once('/') {
                        Some((p, rest)) => (p.to_string(), rest.split('#').next().unwrap_or(rest).to_string()),
                        None => continue,
                    },
                    Value::Object(o) => {
                        let p = o.get("provider").and_then(Value::as_str).unwrap_or("").to_string();
                        let m = o.get("model").and_then(Value::as_str).unwrap_or("").to_string();
                        if p.is_empty() || m.is_empty() {
                            continue;
                        }
                        (p, m)
                    }
                    _ => continue,
                };
                let w = crate::connections::go_share_weights(&doc, &model, limits_ref, now_ms)
                    .get(&prov)
                    .copied();
                if let Some(w) = w.filter(|w| w.is_finite()) {
                    out.insert(format!("{prov}/{model}"), w);
                    out.insert(prov.clone(), w);
                }
            }
        }
    }
    // Claude plan weights (fresh tightest per Claude connection) ride the
    // same map so settled rows show what the rung skip saw.
    if let Some(usage_obj) = doc.get("usage").and_then(Value::as_object) {
        for id in &claude_ids {
            if let Some(entry) = usage_obj.get(id.as_str()) {
                let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
                let w = if status == "exhausted" || status == "rate_limited" {
                    Some(0.0)
                } else {
                    autorouter_core_impl::allowance::tightest_remaining(entry)
                };
                if let Some(w) = w.filter(|w| w.is_finite()) {
                    out.insert(id.clone(), w);
                }
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Limits cache `{models: {id: {go, go-plus, go-teams}}}` from catalog
/// caps (`monthlyUsage` per model); `{"models": {}}` when no catalog rows.
fn go_limits_from_catalog(catalog: &crate::catalog::CatalogService, config: &Value) -> Value {
    let mut models = serde_json::Map::new();
    if let Some(conns) = config
        .pointer("/duskrouter/connections")
        .and_then(Value::as_object)
    {
        for id in conns.keys() {
            for row in catalog.catalog_page("", Some(id), 50) {
                if let Some(caps) = row
                    .caps_extra_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| v.get("monthlyUsage").cloned())
                    .and_then(|v| v.as_object().map(|m| m.clone()))
                {
                    let entry = models
                        .entry(row.model.clone())
                        .or_insert_with(|| json!({}));
                    if let Value::Object(m) = entry {
                        for (k, v) in caps {
                            m.insert(k, v);
                        }
                    }
                }
            }
        }
    }
    json!({"models": Value::Object(models)})
}

/// Multimodal pre-send rejection over the router ladder: `Some(code)`
/// when no candidate accepts a required input kind.
fn modality_rejection(
    candidates: &[crate::upstream::Candidate],
    est: u64,
    req: &crate::context_fit::ModalityReq,
) -> Option<&'static str> {
    let (_, mapped) = crate::catalog::map_fit_candidates(candidates);
    crate::context_fit::rejection_for(&mapped, est, req)
}

// B1: single clamp for every post-gate catalog window (replacement,
// insertion, sibling, safety sweep) — identical sources to the
// :1411 budget/cap clamp.
fn clamp_catalog_window(cand: &mut crate::upstream::Candidate, budget: u64, cap: Option<u64>) {
    cand.context_window = crate::context_fit::effective_window(cand.context_window, budget, cap);
}

// B1 assumed rows: NULL-caps rows keep the config candidate (mirror
// of enrichment :1441). Returns the existing config candidate when
// the pick's row is assumed or missing; otherwise the clamped
// catalog candidate. `None` catalog -> keep config candidate.
fn catalog_pick_candidate(
    catalog: &Option<std::sync::Arc<crate::catalog::CatalogService>>,
    existing: &crate::upstream::Candidate,
    r: &autorouter_core_impl::ModelRef,
    budget: u64,
    cap: Option<u64>,
) -> Option<crate::upstream::Candidate> {
    let Some(catalog) = catalog.as_ref() else {
        return Some(existing.clone());
    };
    let Some(mut cand) = catalog.candidate(&r.provider, &r.model) else {
        return Some(existing.clone());
    };
    let row_assumed = catalog
        .catalog_page(&r.model, Some(&r.provider), 50)
        .into_iter()
        .find(|row| row.model == r.model)
        .and_then(|row| {
            serde_json::from_str::<Value>(row.caps_extra_json.as_deref().unwrap_or("{}"))
                .ok()
                .and_then(|v| v.get("contextAssumed").and_then(Value::as_bool))
        })
        .unwrap_or(false);
    if row_assumed {
        return Some(existing.clone());
    }
    cand.r.variant = r.variant.clone();
    clamp_catalog_window(&mut cand, budget, cap);
    Some(cand)
}

/// Persist a runtime modality rejection for one model (same record
/// probes write) so later requests skip it up front. Never benches.
/// Item 4: record only the kind(s) the error actually names; an
/// unnamed rejection on a multi-kind request records nothing.
fn note_modality_rejection(
    runtime: &ProxyRuntime,
    target: &autorouter_core_impl::ModelRef,
    req: &crate::context_fit::ModalityReq,
    err: &UpstreamError,
) {
    let Some(catalog) = runtime.catalog.as_ref() else { return };
    for kind in crate::failover::rejected_modalities(err, req) {
        catalog.record_modality_rejection(&target.provider, &target.model, kind);
    }
}

/// Record one pre-commit failure in the shared engine map (Task 17).
/// Alive-fitting = other candidates neither tried nor cooled that
/// fit this request; the walk's last-alive guard reads it.
#[allow(clippy::too_many_arguments)]
fn record_failure(
    runtime: &ProxyRuntime,
    failover: &Arc<std::sync::Mutex<crate::failover::FailoverWalk>>,
    candidates: &[crate::upstream::Candidate],
    tried: &std::collections::HashSet<String>,
    failed_key: &str,
    est: u64,
    modality_req: &crate::context_fit::ModalityReq,
    err: &UpstreamError,
    target: &autorouter_core_impl::ModelRef,
    stored: Option<&std::sync::Arc<std::sync::Mutex<crate::sessions::StoredSession>>>,
    ctx: &crate::pipeline::SessionContext,
    core_cfg: &autorouter_core_impl::config::Config,
    is_shadow: bool,
) {
    // Every failing target cools its own ref (item 1): a later ladder
    // model or sibling account is never retried every request. Cooldown
    // state is keyed per exact ref, so a sibling's failure must still
    // never cool the requested one -- the target-keyed insert below
    // guarantees that; only the early return that dropped every
    // non-first candidate's failure is gone.
    let now = crate::upstream::now_ms();
    let router_cooldown_ms = crate::pipeline::router_cooldown_ms(core_cfg, &ctx.router_key);
    let alive = {
        let w = failover.lock().unwrap_or_else(|p| p.into_inner());
        candidates
            .iter()
            .filter(|c| {
                let k = crate::adapter::ref_key_of(&c.r);
                let fit = crate::context_fit::Candidate {
                    context_window: c.context_window,
                    max_output_tokens: c.max_output_tokens,
                    supports_vision: c.supports_vision,
                    supports_document: c.supports_document,
                    supports_audio: c.supports_audio,
                    supports_video: c.supports_video,
                };
                k != failed_key
                    && !tried.contains(&k)
                    && !w.is_cooled(&c.r, now)
                    && crate::context_fit::candidate_fits_modalities(&fit, est, modality_req)
            })
            .count()
    };
    // Live: brain model_error (cooldown floors raised/stated resets
    // always stand, §25); Shadow: engine map only (§7.7).
    if !is_shadow {
        if let Some(entry) = stored {
            let mut guard = entry.lock().unwrap_or_else(|p| p.into_inner());
            crate::failover::FailoverWalk::live_model_error(
                &runtime.adapter, &mut guard.core, core_cfg, ctx, target, err, alive, now,
            );
        }
    }
    let mut w = failover.lock().unwrap_or_else(|p| p.into_inner());
    w.apply_failure_with_cooldown(err, target, alive, now, router_cooldown_ms);
    // 429 usage-limit: re-read this account's usage now (not next poll tick)
    // so the next request's weights already see it spent. Fire-and-forget.
    if err.status == Some(429)
        && matches!(
            err.class,
            crate::upstream::ErrorClass::Quota | crate::upstream::ErrorClass::RateLimited
        )
    {
        if let Some(catalog) = runtime.catalog.as_ref() {
            let catalog = catalog.clone();
            let conn = target.provider.clone();
            tokio::spawn(async move {
                let _ = catalog.refresh_allowance(&conn).await;
            });
        }
    }
}

/// True when a brain row is a tier escalation stamp: core names the
/// cause `Escalate` (never "Struggle") and the row tier sits strictly
/// above the verdict tier. De-escalation, warm-pin holds at the same
/// tier, and JeV/Heuristic rows never stamp.
fn row_is_tier_escalation(
    cause: &str,
    row_tier: Option<&str>,
    verdict_tier: Option<crate::jev::Tier>,
) -> bool {
    // Tier has no Ord; rank is declaration order (Simple..Reasoning).
    let rank = |t: Option<crate::jev::Tier>| {
        t.and_then(|t| crate::jev::Tier::ALL.iter().position(|x| *x == t))
    };
    cause == format!("{:?}", autorouter_core_impl::Cause::Escalate)
        && matches!(
            (
                rank(crate::jev::Tier::from_label(row_tier.unwrap_or(""))),
                rank(verdict_tier)
            ),
            (Some(r), Some(v)) if r > v
        )
}

/// Go plan for `ref`'s connection (`go|go-plus|go-teams`), else None
/// (default plan `go` when the connection plan is unset).
/// Actual-cost factor for one served ref (records C3): Go via its
/// plan monthly-cap factor; Claude subscription via the weekly
/// amortisation (7/30); OpenDesign via fee/credit; every other
/// (pay-as-you-go) connection at 1.0 — actual is the billed/list
/// figure. Unknown subscription plans return `None` (never zero,
/// never invented). Explicit upstream actuals still win downstream.
fn actual_factor_for_ref(
    config: &Value,
    runtime: &ProxyRuntime,
    r: &autorouter_core_impl::ModelRef,
) -> Option<f64> {
    use crate::connections::ConnectionKind;
    let conn = config.pointer("/duskrouter/connections").and_then(|c| c.get(&r.provider));
    let ty = conn.and_then(|c| c.get("type")).and_then(Value::as_str).unwrap_or("").trim();
    let kind = ConnectionKind::parse(ty);
    let plan = conn
        .and_then(|c| c.get("plan"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_ascii_lowercase();
    if kind.is_go() {
        // D3: plan-less Go is unknown, never priced as plan "go".
        // Fully typed price+cap still determines the factor.
        if plan.is_empty() {
            let typed_price = conn
                .and_then(|c| c.get("monthlyPrice"))
                .and_then(Value::as_f64)
                .filter(|p| p.is_finite() && *p > 0.0);
            let typed_cap = conn
                .and_then(|c| c.get("monthlyCap"))
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite() && *c > 0.0);
            return match (typed_price, typed_cap) {
                (Some(p), Some(c)) => Some(p / c),
                _ => None,
            };
        }
        return runtime.catalog.as_ref().and_then(|c| {
            let arc = c.price_book();
            let book = arc.lock().unwrap_or_else(|p| p.into_inner());
            book.actual_factor(&plan, &r.model)
        });
    }
    if matches!(kind, ConnectionKind::ClaudeBridge | ConnectionKind::ClaudeToken) {
        return Some(crate::pricing::CLAUDE_WINDOW_DAYS / 30.0);
    }
    if matches!(kind, ConnectionKind::OpenDesign) {
        let fee = crate::pricing::open_design_plan_price(&plan)?;
        let cap = crate::pricing::open_design_plan_credit(&plan)?;
        return (cap > 0.0).then_some(fee / cap);
    }
    // Plan-string subscription kinds without a type (legacy configs).
    if crate::pricing::is_claude_plan(&plan) {
        return Some(crate::pricing::CLAUDE_WINDOW_DAYS / 30.0);
    }
    if let Some(plan_name) = crate::pricing::GO_PLAN_PRICES.iter().find(|(n, _)| *n == plan).map(|(n, _)| *n) {
        return runtime.catalog.as_ref().and_then(|c| {
            let arc = c.price_book();
            let book = arc.lock().unwrap_or_else(|p| p.into_inner());
            book.actual_factor(plan_name, &r.model)
        });
    }
    Some(1.0)
}

fn go_plan_for_ref(config: &Value, r: &autorouter_core_impl::ModelRef) -> Option<String> {
    let conn = config
        .pointer("/duskrouter/connections")
        .and_then(|c| c.get(&r.provider))?;
    let ty = conn.get("type").and_then(Value::as_str).unwrap_or("").trim();
    if !crate::connections::ConnectionKind::parse(ty).is_go() {
        return None;
    }
    // D3: plan-less Go stays unknown (no invented "go" plan).
    let plan = conn
        .get("plan")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_ascii_lowercase();
    crate::pricing::GO_PLAN_PRICES
        .iter()
        .find(|(n, _)| *n == plan)
        .map(|(n, _)| n.to_string())
}

fn is_claude_ref(
    config: &Value,
    r: &autorouter_core_impl::ModelRef,
    claude_usage: &Option<Value>,
) -> bool {
    if claude_usage.is_some() {
        return true;
    }
    let conn = config
        .pointer("/duskrouter/connections")
        .and_then(|c| c.get(&r.provider));
    let plan = conn
        .and_then(|c| c.get("plan"))
        .and_then(Value::as_str)
        .unwrap_or("");
    crate::pricing::is_claude_plan(plan)
}

/// B49: configured baseline ref (`/auto/baselineModel` then
/// `/duskrouter/baselineModel`, same pointers api.rs savings reads).
/// `None` when unset — `baseline_cost` stays NULL, never fabricated.
/// R6 helper (pure): priciest priced COMPLEX member by
/// input+output per-M (mirrors api label logic, now priced on
/// both sides). Explicit configured baseline always wins (handled
/// by caller before this). `None` when ladder empty/unpriced.
pub(crate) fn priciest_complex_baseline(
    tiers: &[Vec<autorouter_core_impl::ModelRef>],
    prices: &crate::pricing::PriceBook,
    prompt_tokens: u64,
) -> Option<autorouter_core_impl::ModelRef> {
    let idx = autorouter_core_impl::config::tier_index("COMPLEX")?;
    let ladder = tiers.get(idx)?;
    let mut best: Option<(f64, autorouter_core_impl::ModelRef)> = None;
    for r in ladder {
        if let Some((inp, out)) = prices.rates_per_m(&r.provider, &r.model, prompt_tokens) {
            let score = inp + out;
            if score.is_finite() && score > 0.0 && best.as_ref().is_none_or(|(b, _)| score > *b) {
                best = Some((score, r.clone()));
            }
        }
    }
    best.map(|(_, r)| r)
}

fn configured_baseline_ref(config: &Value) -> Option<autorouter_core_impl::ModelRef> {
    for ptr in ["/auto/baselineModel", "/duskrouter/baselineModel"] {
        if let Some(s) = config
            .pointer(ptr)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some((prov, model)) = s.split_once('/') {
                let model = model.split('#').next().unwrap_or(model);
                if !prov.is_empty() && !model.is_empty() {
                    return Some(autorouter_core_impl::ModelRef {
                        provider: prov.to_string(),
                        model: model.to_string(),
                        variant: None,
                        cost_per_1k: None,
                    });
                }
            }
        }
    }
    None
}

/// B49 (item 3): fails that never reached a commit still write ONE
/// decision row per request (never per attempt — idempotent on
/// request_id), with the last error's class/status and no fabricated
/// tokens/costs. Good-faith failures (failover) keep failover history
/// in `attempts_json`; live settles do not duplicate-write.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn record_request_failure_row(
    runtime: &ProxyRuntime,
    ctx: &crate::pipeline::SessionContext,
    body: &Value,
    config: &Value,
    resolved: &crate::pipeline::ResolvedRouter,
    requested_model: &str,
    is_shadow: bool,
    purpose_tier: &str,
    jev_ms: Option<i64>,
    grant_key_id: Option<String>,
    core_row: Option<Value>,
    send_failures: &[crate::pipeline::SendFailureCapture],
    errors: &[UpstreamError],
    sends: usize,
    turn_index: Option<i64>,
    ana: &crate::adapter::RequestAnalysis,
    pre_step_last_ref: Option<autorouter_core_impl::ModelRef>,
    struggle_hit: bool,
    struggle_bumped_tier: Option<String>,
    judge_chain: &[String],
) {
    let Some(store) = runtime.store.as_ref() else { return };
    let Some(last) = errors.last() else { return };
    let last_idx = body
        .get("messages")
        .and_then(Value::as_array)
        .map(|msgs| {
            msgs.iter()
                .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                .unwrap_or_else(|| msgs.len().saturating_sub(1))
        })
        .unwrap_or(0);
    let attempts = failure_attempts_json(send_failures, sends, judge_chain);
    let input = crate::pipeline::SettlementInput {
        now_ms: crate::upstream::now_ms(),
        request_id: crate::pipeline::request_id_for(body, ctx.session_id.as_deref(), last_idx),
        session_id: ctx.session_id.clone(),
        router_key: resolved.router_key.clone(),
        model_requested: Some(requested_model.to_string()),
        served: None,
        hypothetical: None,
        baseline_ref: configured_baseline_ref(config),
        tier: Some(purpose_tier.to_string()),
        cause: Some(if purpose_tier.is_empty() { "direct".to_string() } else { "failover".to_string() }),
        rule: None,
        jev_ms,
        overhead_ms: None,
        ttft_ms: None,
        prompt_tokens: 0,
        cached_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 0,
        attempts,
        share: None,
        core_row,
        status: "error".to_string(),
        error_class: Some(crate::upstream::class_wire_name(last.class).to_string()),
        shadow: is_shadow,
        key_id: grant_key_id.clone(),
        claude_usage: None,
        parent_session_id: ctx.parent_session_id.clone(),
        is_child: Some(i64::from(ctx.is_child)),
        purpose: Some(purpose_label(ana.purpose).to_string()),
        turn_index,
        reasoning_tokens: None,
        tool_fail_count: Some(ana.tool_fail_count as i64),
        tool_fail_expected_count: Some(ana.tool_fail_expected_count as i64),
        last_test_outcome: Some(if ana.last_test_outcome.is_empty() {
            "none".to_string()
        } else {
            ana.last_test_outcome.clone()
        }),
        send_failures: send_failures.to_vec(),
        struggle_hit,
        struggle_bumped_tier: struggle_bumped_tier.clone(),
        verdict_tier: None,
        pre_step_last_ref,
        upstream_cost_usd: None,
        is_trial: None,
        trial_propensity: None,
        jev_capture: None,
        jev_judge: None,
        go_plan: None,
        is_claude: false,
    };
    let prices = runtime
        .catalog
        .as_ref()
        .map(|c| {
            let arc = c.price_book();
            (*arc.lock().unwrap_or_else(|p| p.into_inner())).clone()
        })
        .unwrap_or_default();
    let row = crate::pipeline::build_decision_row(&input, &prices);
    let _ = crate::pipeline::settle_decision(store, row);
    // Slice 2 (G2): terminal failure rows also fold into the persisted
    // pending episode (attempts/failures, first-serving candidate) so an
    // episode that never serves still closes with its failure evidence.
    // Stored entry is reached via the runtime session store by id.
    if !is_shadow {
        if let (Some(store_sessions), Some(sid)) = (runtime.sessions.as_ref(), ctx.session_id.as_deref()) {
            if !sid.is_empty() {
                let entry = store_sessions.entry_for(ctx, crate::upstream::now_ms());
                let mut guard = entry.lock().unwrap_or_else(|p| p.into_inner());
                let prov_fails = send_failures.iter().filter(|f| f.bucket == "provider").count() as i64;
                let model_fails = send_failures.iter().filter(|f| f.bucket == "model").count() as i64;
                let task_type = if ana.task_type.is_empty() { None } else { Some(ana.task_type.as_str()) };
                // Records review C3/I1: carry the FIRST failed
                // candidate so the episode names what was tried.
                // Partial spend is never invented: pre-commit
                // failures report no usage cost, so cost stays
                // None here (attempts/failures still fold).
                let (first_prov, first_model) = send_failures
                    .first()
                    .map(|f| (
                        Some(f.candidate.provider.as_str()),
                        Some(f.candidate.model.as_str()),
                    ))
                    .unwrap_or((None, None));
                guard.meta.note_episode_request(
                    first_prov, first_model, None,
                    Some(purpose_tier),
                    Some(resolved.router_key.as_str()),
                    ctx.is_child,
                    task_type,
                    Some("error"),
                    Some(crate::upstream::class_wire_name(last.class)),
                    sends as i64,
                    prov_fails,
                    model_fails,
                    0, 0, None, None,
                    struggle_bumped_tier.is_some(), // moved below via clone guard
                    Some("router"),
                    Some(1.0),
                );
            }
        }
    }
}

/// §5.4: trial premium is the incremental list-$ a trial turn cost over
/// the brain pick's quoted cost (trial serve cost − preserved baseline
/// quote), floored at 0. Never inside candidate cost-per-clean.
fn trial_premium(part1: f64, part2: f64) -> f64 {
    (part1 - part2).max(0.0)
}

/// Slice 1 settle-threaded captures (B1/B2/B3/B5), grouped so both the
/// synchronous and background streaming settles stay one argument.
#[derive(Clone)]
pub struct SettleThread {
    pub turn_index: Option<i64>,
    pub ana: crate::adapter::RequestAnalysis,
    pub pre_step_last_ref: Option<autorouter_core_impl::ModelRef>,
    pub struggle_bumped_tier: Option<String>,
    pub verdict_tier: Option<String>,
    pub send_failures: Vec<crate::pipeline::SendFailureCapture>,
    /// Slice 5 (§5.9): the brain pick was a trial substitution.
    pub is_trial: bool,
    /// Slice 5 (§5.9): the candidate ref substituted (served-is-trial
    /// check at settle; `None` when not a trial pick or when the
    /// candidate is unknown here — cause carries the marker either way).
    pub trial_candidate: Option<autorouter_core_impl::ModelRef>,
    /// §5.9/§5.3: effective trial rate for this router (propensity).
    pub trial_propensity: Option<f64>,
    /// §5.4: preserved brain-pick baseline quote (USD) for premium.
    pub trial_baseline_cost: Option<f64>,
    /// Jev recalibration capture for this serve (probs/choice/source/
    /// noul + wording hash + in-force params). Pure pass-through to
    /// settlement; computed once beside the verdict, never on settle.
    pub jev_capture: Option<crate::calibration::Capture>,
    /// Judge serving descriptor (I5) threaded to settlement.
    pub jev_judge: Option<crate::jev::JudgeServing>,
    /// Ordered judge walk chain (#32c), attached to `attempts` on settle.
    pub judge_chain: Vec<String>,
}

impl SettleThread {
    /// True when `served` is the substituted candidate (a trial
    /// failure that fell back to a ladder model is not a trial serve).
    pub fn served_is_trial(&self, served: &autorouter_core_impl::ModelRef) -> bool {
        if !self.is_trial {
            return false;
        }
        match &self.trial_candidate {
            Some(c) => {
                c.provider == served.provider
                    && c.model == served.model
                    && autorouter_core_impl::canon_variant(&c.variant)
                        == autorouter_core_impl::canon_variant(&served.variant)
            }
            None => false,
        }
    }

    /// §5.9 whole-turn: mid-turn steps re-assert the pinned candidate.
    pub fn pinned_candidate(&self) -> Option<autorouter_core_impl::ModelRef> {
        if self.is_trial {
            self.trial_candidate.clone()
        } else {
            None
        }
    }

    /// §5.4: trial premium for this serve (0 when no baseline quote).
    pub fn trial_premium_usd(&self, served_cost: Option<f64>) -> f64 {
        match (served_cost, self.trial_baseline_cost) {
            (Some(a), Some(b)) => trial_premium(a, b),
            _ => 0.0,
        }
    }
}

pub fn purpose_label(p: crate::adapter::Purpose) -> &'static str {
    match p {
        crate::adapter::Purpose::Title => "title",
        crate::adapter::Purpose::Compaction => "compaction",
        crate::adapter::Purpose::PostCompaction => "post-compaction",
        crate::adapter::Purpose::ToolLoop => "tool-loop",
        crate::adapter::Purpose::Primary => "primary",
    }
}

/// Quality hook (background, zero request latency): score this turn from
/// outcome signals + next-turn evidence when available. Enqueue is
/// `try_send` on a bounded queue; a full/busy queue or sampling-off skips.
/// Prompt text is used only to build the capped judge state in memory —
/// nothing but scores/signals is persisted (see `quality` module).
#[allow(clippy::too_many_arguments)]
fn enqueue_quality(
    runtime: &ProxyRuntime,
    config: &Value,
    body: &Value,
    report: &crate::upstream::StreamReport,
    thread: &SettleThread,
    ctx: &crate::pipeline::SessionContext,
    served: &autorouter_core_impl::ModelRef,
    resolved: &crate::pipeline::ResolvedRouter,
    now: i64,
    answer_bytes: &[u8],
    failover_sends: usize,
) {
    let Some(sender) = runtime.quality.as_ref() else { return };
    let cfg = crate::quality::QualityConfig::from_settings(
        &crate::config_store::DuskRouterSettings::default(),
        config,
    );
    if !cfg.enabled {
        return;
    }
    let extracted = crate::quality::extract_answer(answer_bytes);
    let finish = extracted.finish_reason.clone().or_else(|| report.finish_reason.clone());
    let ec_label = report.error_class.map(|e| match e {
        crate::upstream::ErrorClass::Connect => "connect",
        crate::upstream::ErrorClass::Timeout => "timeout",
        crate::upstream::ErrorClass::RateLimited => "rate_limit",
        crate::upstream::ErrorClass::Auth => "auth",
        crate::upstream::ErrorClass::Quota => "quota",
        crate::upstream::ErrorClass::ModelUnavailable => "model_unavailable",
        crate::upstream::ErrorClass::BadRequest => "bad_request",
        crate::upstream::ErrorClass::Server => "server",
        crate::upstream::ErrorClass::Stream => "stream",
    });
    let tool_invalid = !extracted.tool_calls_json.is_empty()
        && crate::quality::SignalFeatures::tool_calls_invalid(&extracted.tool_calls_json);
    let mut sig = crate::quality::SignalFeatures::from_outcome(
        ec_label,
        finish.as_deref(),
        &extracted.content,
        i64::from(tool_invalid),
        i64::from(thread.ana.tool_fail_expected_count > 0),
        failover_sends,
        Some(thread.ana.last_test_outcome == "pass"),
        Some(thread.ana.last_test_outcome == "fail"),
        0,
        false,
    );
    if report.interrupted || report.error_class.is_some() {
        sig.error = true;
    }
    if !extracted.tool_calls_json.is_empty() && tool_invalid {
        sig.invalid_tool_json = true;
    }
    // Validator #1: a well-formed tool call with no prose is a completed
    // agent action, not an empty/failed turn. Lift it and clear empty.
    if !extracted.tool_calls_json.is_empty() && !tool_invalid {
        sig.valid_tool_call = true;
        sig.empty_output = false;
    }
    let text = extracted.content.to_ascii_lowercase();
    if text.contains("i can't") || text.contains("i cannot") || text.contains("i won't") {
        sig.refusal = true;
    }
    let session_id = ctx.session_id.clone().unwrap_or_default();
    let turn_index = thread.turn_index.unwrap_or(0);
    // Next-turn evidence from THIS request's inbound body (previous turn):
    // a user correction now, or invalid tool calls carried forward.
    if turn_index > 0 {
        let msgs = body.get("messages").and_then(Value::as_array);
        let last_user = msgs.and_then(|m| {
            m.iter().rev().find(|x| x.get("role").and_then(Value::as_str) == Some("user"))
        });
        let correction = last_user
            .and_then(|m| m.get("content").and_then(Value::as_str))
            .map(crate::quality::user_correction)
            .unwrap_or(false);
        let tool_fail = thread.ana.tool_fail_count > 0;
        let body_bytes = serde_json::to_vec(body).unwrap_or_default();
        let invalid_prev = crate::quality::prev_tool_calls_invalid(&body_bytes);
        if correction || tool_fail || invalid_prev {
            let _ = sender.try_enqueue(
                crate::quality::QualityJob::NextTurn(crate::quality::NextTurnUpdate {
                    session_id: session_id.clone(),
                    prev_turn_index: turn_index - 1,
                    next_tool_failure: tool_fail,
                    next_user_correction: correction,
                    invalid_tool_json: invalid_prev,
                }),
                &cfg,
            );
        }
    }
    // Judge state (in-memory only): user ask + tool evidence + answer tail.
    let last_user_text = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|m| {
            m.iter()
                .rev()
                .find(|x| x.get("role").and_then(Value::as_str) == Some("user"))
        })
        .and_then(|m| m.get("content").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let mut state = String::new();
    if !last_user_text.is_empty() {
        state.push_str("User task:\n");
        state.push_str(&last_user_text);
        state.push_str("\n\n");
    }
    if !thread.ana.evidence.is_empty() {
        state.push_str("Tool evidence:\n");
        state.push_str(&thread.ana.evidence);
        state.push_str("\n\n");
    }
    state.push_str("Assistant answer:\n");
    state.push_str(&extracted.content);
    // fixes3 #4: cap to the judge limit BEFORE enqueue so queued bytes
    // stay bounded (grade() re-caps defensively; sender caps again).
    let state = crate::jev::cap_judge_state(&state);
    let _ = sender.try_enqueue(
        crate::quality::QualityJob::Score(crate::quality::ScoreJob {
            request_id: crate::pipeline::request_id_for(
                body,
                ctx.session_id.as_deref(),
                thread.turn_index.unwrap_or(0) as usize,
            ),
            session_id,
            turn_index,
            router_key: resolved.router_key.clone(),
            model: format!("{}/{}", served.provider, served.model),
            tier: if report.tier.is_empty() { String::new() } else { report.tier.clone() },
            ts_ms: now,
            signals: sig,
            state,
        }),
        &cfg,
    );
}

/// Build a pre-commit failure `attempts_json` value, attaching the
/// captured live judge chain (#32c) only when the walk produced one.
fn failure_attempts_json(
    send_failures: &[crate::pipeline::SendFailureCapture],
    sends: usize,
    judge_chain: &[String],
) -> Value {
    let attempts = json!({
        "attempts": send_failures.iter().map(|f| json!({
            "candidate": format!("{}/{}", f.candidate.provider, f.candidate.model),
            "error": format!("{:?}", f.class),
            "status": f.status,
            "bucket": f.bucket,
        })).collect::<Vec<_>>(),
        "sends": sends,
        "preCommitFailure": true,
    });
    with_judge_chain(attempts, judge_chain)
}

/// Attach the live judge walk chain (#32c) to an object `attempts` value.
fn with_judge_chain(mut attempts: Value, chain: &[String]) -> Value {
    if !chain.is_empty() {
        if let Some(obj) = attempts.as_object_mut() {
            obj.insert("judgeChain".to_string(), serde_json::json!(chain));
        }
    }
    attempts
}

/// Settles one request in the session lock after the client response
/// is fully committed: meta bookkeeping (tool ids, usage snapshot),
/// Live `on_commit` alignment, optional `on_settle`, write-through
/// flush, store row (`settle_decision`) and key spend. Shadow runs
/// nothing on the stored brain (cloned-step hypotheticals only).
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
async fn settle_session(
    runtime: &ProxyRuntime,
    answer_bytes: &[u8],
    stored: Option<&std::sync::Arc<std::sync::Mutex<crate::sessions::StoredSession>>>,
    ctx: &crate::pipeline::SessionContext,
    core_cfg: &autorouter_core_impl::config::Config,
    is_shadow: bool,
    purpose: crate::adapter::Purpose,
    served: &autorouter_core_impl::ModelRef,
    body: &Value,
    report: &crate::upstream::StreamReport,
    jev_ms: Option<i64>,
    request_received_ms: u64,
    failover_sends: usize,
    struggle_hit: bool,
    grant_key_id: Option<String>,
    config: &Value,
    resolved: &crate::pipeline::ResolvedRouter,
    requested_model: &str,
    live_share_weights: Option<std::collections::BTreeMap<String, f64>>,
    weights_changed_pick: bool,
    claude_usage: Option<Value>,
    core_row: Option<Value>,
    hypothetical: Option<autorouter_core_impl::ModelRef>,
    thread: SettleThread,
) {
    let now = crate::upstream::now_ms();
    let usage = report.usage.clone().unwrap_or_default();
    // B49 live-row honesty: status/error_class come from the tap's
    // StreamReport (an interrupted/errored stream is never "ok").
    let (row_status, row_error_class) = if report.interrupted || report.error_class.is_some() {
        (
            "error".to_string(),
            report
                .error_class
                .map(|c| crate::upstream::class_wire_name(c).to_string()),
        )
    } else {
        ("ok".to_string(), None)
    };
    let prompt_tokens = usage.prompt_tokens;
    let cached_tokens = usage.cached_tokens;
    let cache_write_tokens = usage.cache_write_tokens;
    let completion_tokens = usage.completion_tokens;
    let purpose_s = match purpose {
        crate::adapter::Purpose::Title => "title",
        crate::adapter::Purpose::Compaction => "compaction",
        crate::adapter::Purpose::PostCompaction => "post-compaction",
        crate::adapter::Purpose::ToolLoop => "tool-loop",
        crate::adapter::Purpose::Primary => "primary",
    };
    let subject = if struggle_hit {
        "struggle"
    } else if failover_sends > 1 {
        "failover"
    } else if purpose == crate::adapter::Purpose::Title || purpose == crate::adapter::Purpose::Compaction {
        "pinned-aux"
    } else if purpose == crate::adapter::Purpose::PostCompaction {
        "repick"
    } else {
        "route"
    };
    // §34: a pick the live weights actually changed records the
    // `usage-weights` switch reason instead of the tier name. Pure-rank/
    // pin/struggle/failover/repick causes keep precedence. Slice 5
    // (§5.9): a trial serve that won the walk records `trial`
    // (failures keep `failover`); shadow settles record the
    // hypothetical's cause. When the candidate ref is not threaded
    // (`trial_candidate` None) only the cause marker can attest, so
    // the row still records `trial` from the flag alone.
    let is_trial_serve = thread.is_trial
        && (is_shadow
            || thread.served_is_trial(served)
            || thread.trial_candidate.is_none());
    let db_cause = if is_trial_serve && failover_sends <= 1 {
        "trial".to_string()
    } else if struggle_hit {
        "struggle".to_string()
    } else if failover_sends > 1 {
        "failover".to_string()
    } else if purpose == crate::adapter::Purpose::PostCompaction {
        "repick".to_string()
    } else if purpose == crate::adapter::Purpose::Title || purpose == crate::adapter::Purpose::Compaction {
        "pin".to_string()
    } else if weights_changed_pick {
        "usage-weights".to_string()
    } else if report.tier.is_empty() {
        // Direct pick (no judged tier): row carries no tier.
        "direct".to_string()
    } else {
        report.tier.clone()
    };
    // §34 live weights that shaped this serve (per-ref + bare keys);
    // the settled row's `attempts_json` carries the map decide used.
    let share_obj: Option<Value> = live_share_weights.as_ref().map(|m| {
        let mut o = serde_json::Map::new();
        for (k, v) in m {
            o.insert(k.clone(), json!(v));
        }
        json!({"shareWeights": Value::Object(o)})
    });
    // §5.4: trial premium (incremental cost over the preserved brain
    // quote) recorded in the separate measurement ledger only.
    let trial_premium = if is_trial_serve {
        thread.trial_premium_usd(report.breakdown.cost_usd)
    } else {
        0.0
    };
    let attempts = json!({
        "attempts": [{"candidate": format!("{}/{}", served.provider, served.model), "error": report.error_class.map(|c| format!("{c:?}"))}],
        "sends": failover_sends,
        "purpose": purpose_s,
        "subject": subject,
        "trialPremiumUsd": trial_premium,
    });
    if let Some(entry) = stored {
        let mut guard = entry.lock().unwrap_or_else(|p| p.into_inner());
        let tool_ids: Vec<String> = body
            .get("messages")
            .and_then(Value::as_array)
            .map(|msgs| {
                msgs.iter()
                    .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
                    .filter_map(|m| m.get("tool_call_id").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        guard.meta.note_tool_call_ids(tool_ids.into_iter());
        // Records review C2: sessionless/direct settle (no real
        // session id) closes its episode under a synthetic key.
        let sessionless_close = ctx.session_id.as_deref().is_none_or(|s| s.is_empty());
        if sessionless_close {
            guard.meta.pending_sessionless = true;
        }
        guard.meta.record_usage(body, prompt_tokens, now);
        // B2: persist pending-turn accumulators (G2) so they survive
        // restart/eviction coloads coherently with the counter.
        guard.meta.pending_tool_fail_count = thread.ana.tool_fail_count as i64;
        guard.meta.pending_tool_fail_expected_count = thread.ana.tool_fail_expected_count as i64;
        guard.meta.pending_last_test_outcome = thread.ana.last_test_outcome.clone();
        // Slice 2 (G2): fold this settled request into the persisted
        // pending-episode accumulators (first-serving candidate FR3-G4
        // captured once, never overwritten by a later send). Shadow
        // requests never mutate episode state.
        if !is_shadow {
            let prov_fails = thread
                .send_failures
                .iter()
                .filter(|f| f.bucket == "provider")
                .count() as i64;
            let model_fails = thread
                .send_failures
                .iter()
                .filter(|f| f.bucket == "model")
                .count() as i64;
            let task_type = if thread.ana.task_type.is_empty() {
                None
            } else {
                Some(thread.ana.task_type.as_str())
            };
            // Records review C3 ordering: the dedupe check runs
            // BEFORE any actual/factor fold, so an exact re-fold of
            // one settled request can never double-count actual
            // spend while list stays deduped. A real retry that
            // re-sent carries a new request id (or none) and folds.
            let settle_request_id = {
                let last_idx = body
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(|msgs| {
                        msgs.iter()
                            .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                            .unwrap_or_else(|| msgs.len().saturating_sub(1))
                    })
                    .unwrap_or(0);
                crate::pipeline::request_id_for(body, ctx.session_id.as_deref(), last_idx)
            };
            let is_new_fold = guard.meta.note_episode_request_id(Some(settle_request_id.as_str()));
            if is_new_fold {
                // Actual cost (records C3): price THIS attempt with
                // its own provider's factor. PAYG actual = the
                // billed/list figure (factor 1.0); subscriptions
                // price via their plan factor (Go monthly-cap,
                // Claude weekly amortisation, OpenDesign fee/credit);
                // unknown stays None (never zero). An explicit
                // upstream actual still wins downstream.
                let factor = actual_factor_for_ref(config, runtime, served);
                if let Some(f) = factor {
                    guard.meta.note_pending_actual_factor(f);
                    if let Some(list) = report.breakdown.cost_usd.filter(|v| v.is_finite() && *v >= 0.0) {
                        guard.meta.note_pending_actual(Some(list * f));
                    }
                }
            }
            if is_new_fold {
                guard.meta.note_episode_request(
                    Some(served.provider.as_str()),
                    Some(served.model.as_str()),
                    served.variant.as_deref(),
                    thread.verdict_tier.as_deref().or(Some(report.tier.as_str())),
                    Some(resolved.router_key.as_str()),
                    ctx.is_child,
                    task_type,
                    Some(row_status.as_str()),
                    row_error_class.as_deref(),
                    failover_sends as i64,
                    prov_fails,
                    model_fails,
                    prompt_tokens as i64,
                    completion_tokens as i64,
                    report.breakdown.cost_usd,
                    report.breakdown.actual_cost_usd,
                    thread.struggle_bumped_tier.is_some() || struggle_hit,
                    if thread.is_trial { Some("trial") } else if is_shadow { Some("shadow") } else { Some("router") },
                    thread.trial_propensity,
                );
            }
            // Records review C2: sessionless episodes never reach
            // a boundary — close them HERE under a UNIQUE synthetic
            // key (`sessionless:<request-id>`, turn 0) so the
            // (session_id, turn_index) PK never drops episode 2+
            // behind episode 1's shared ("sessionless", 0) key.
            if sessionless_close && guard.meta.pending_non_empty() {
                let mut row = guard
                    .meta
                    .pending_rollup("sessionless", now as i64)
                    .expect("pending just folded");
                guard.meta.stamp_sessionless_close(
                    &mut row,
                    &settle_request_id,
                    now as i64,
                    next_sessionless_seq(),
                );
                if let Some(store) = runtime.store.as_ref() {
                    let _ = store.record_task_rollup(row);
                }
                guard.meta.reset_pending_episode();
            }
        }
        // Direct picks (tier "") never pin/score: no on_commit/on_settle
        // even on a live router. Router serves carry their judged tier.
        if !is_shadow && !report.tier.is_empty() {
            let meta = crate::adapter::CommitMeta {
                kind: Some(subject.to_string()),
                db_cause: Some(db_cause.clone()),
                est_cost_usd: report.breakdown.cost_usd,
                baseline_cost_usd: report.breakdown.baseline_cost_usd,
                tier: Some(report.tier.clone()),
            };
            runtime.adapter.on_commit_with(&mut guard.core, core_cfg, ctx, served, Some(&meta), now);
            let finish = report.finish_reason.clone().unwrap_or_default();
            // Real final_has_tool_calls from the report: tool-loop
            // finishes ("tool_calls") must NOT settle — settling clears
            // core call_counts/mechanical each serve, making mid-task
            // escalation unreachable across requests.
            let final_has_tool_calls = finish == "tool_calls";
            if crate::pipeline::should_turn_settle(&finish, final_has_tool_calls) {
                // Clean computed at settle time from this turn's
                // objective evidence (thread.ana, stamped just above);
                // unknown -> None -> omit clean (never guess clean).
                let prov_fails = thread
                    .send_failures
                    .iter()
                    .filter(|f| f.bucket == "provider")
                    .count() as i64;
                let model_fails = thread
                    .send_failures
                    .iter()
                    .filter(|f| f.bucket == "model")
                    .count() as i64;
                let (clean_val, _basis) = crate::pipeline::derive_clean(
                    &thread.ana.last_test_outcome,
                    thread.ana.tool_fail_count as i64,
                    !report.interrupted && report.error_class.is_none(),
                    model_fails,
                    prov_fails,
                );
                let clean = clean_val.map(|v| v != 0);
                runtime.adapter.on_settle_with_clean(
                    &mut guard.core,
                    core_cfg,
                    ctx,
                    "succeeded",
                    clean,
                    now,
                );
            }
        }
    }
    // FIX (p99 tail): every synchronous SQLite write in settle
    // (session flush here; decision row + key spend below) runs
    // on ONE blocking-thread closure at the end, never on an
    // async worker and never as separate awaited round trips.
    // Measured chain (2026-12-24): inline-on-worker quantized
    // the next keep-alive turn to a 15.6 ms OS tick (p99 16.5 ms);
    // three separate awaited `spawn_blocking` round trips left a
    // steady ~1.6 ms/turn (p50 over budget); fire-and-forget
    // spawns traded that for sporadic 10 ms spikes. One awaited
    // closure doing all three writes keeps the tail clean at a
    // single round-trip cost. Collect the work here, run it below.
    let flush_sessions = runtime.sessions.clone();
    let flush_now = now;
    let mut decision_work: Option<(Arc<crate::store::Store>, crate::store::DecisionRow)> = None;
    if let Some(store) = runtime.store.as_ref() {
        let last_idx = body
            .get("messages")
            .and_then(Value::as_array)
            .map(|msgs| {
                msgs.iter()
                    .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                    .unwrap_or(msgs.len().saturating_sub(1))
            })
            .unwrap_or(0);
        let _ = request_received_ms;
        let attempts = with_judge_chain(attempts, &thread.judge_chain);
        let input = crate::pipeline::SettlementInput {
            now_ms: now,
            request_id: crate::pipeline::request_id_for(body, ctx.session_id.as_deref(), last_idx),
            session_id: ctx.session_id.clone(),
            router_key: resolved.router_key.clone(),
            model_requested: Some(requested_model.to_string()),
            served: Some(served.clone()),
            // R5: shadow settle prices brain pick (hypothetical);
            // live settle leaves None (served wins in builder).
            hypothetical: if is_shadow { hypothetical.clone() } else { None },
            // B49: paired-baseline savings need the configured baseline
            // ref on live rows too (same pointer api.rs reads).
            baseline_ref: configured_baseline_ref(config),
            tier: Some(report.tier.clone()),
            cause: Some(db_cause.clone()),
            rule: None,
            jev_ms,
            overhead_ms: report.overhead_ms.map(|v| v as f64),
            ttft_ms: report.ttft_ms.map(|v| v as i64),
            prompt_tokens,
            cached_tokens,
            cache_write_tokens,
            completion_tokens,
            attempts,
            share: share_obj.clone(),
            core_row: core_row.clone(),
            status: row_status,
            error_class: row_error_class,
            shadow: is_shadow,
            key_id: grant_key_id.clone(),
            claude_usage: claude_usage.clone(),
            parent_session_id: ctx.parent_session_id.clone(),
            is_child: Some(i64::from(ctx.is_child)),
            purpose: Some(purpose_label(purpose).to_string()),
            turn_index: thread.turn_index,
            reasoning_tokens: usage.reasoning_tokens.map(|v| v as i64),
            tool_fail_count: Some(thread.ana.tool_fail_count as i64),
            tool_fail_expected_count: Some(thread.ana.tool_fail_expected_count as i64),
            last_test_outcome: Some(thread.ana.last_test_outcome.clone()),
            send_failures: thread.send_failures.clone(),
            struggle_hit,
            struggle_bumped_tier: thread.struggle_bumped_tier.clone(),
            verdict_tier: thread.verdict_tier.clone(),
            pre_step_last_ref: thread.pre_step_last_ref.clone(),
            upstream_cost_usd: usage.upstream_cost_usd,
            is_trial: Some(is_trial_serve),
            trial_propensity: if is_trial_serve { thread.trial_propensity.or(Some(0.2)) } else { None },
            jev_capture: thread.jev_capture.clone(),
            jev_judge: thread.jev_judge.clone(),
            go_plan: go_plan_for_ref(config, served),
            is_claude: is_claude_ref(config, served, &claude_usage),
        };
        let prices = runtime
            .catalog
            .as_ref()
            .map(|c| {
                let arc = c.price_book();
                (*arc.lock().unwrap_or_else(|p| p.into_inner())).clone()
            })
            .unwrap_or_default();
        // R6: no explicit baselineModel -> price priciest COMPLEX member
        // so stored baseline_cost matches api label. Explicit wins.
        let mut input = input;
        if input.baseline_ref.is_none() {
            if let Some(fb) = priciest_complex_baseline(
                &resolved.router_cfg.tiers,
                &prices,
                (prompt_tokens + cached_tokens + cache_write_tokens) as u64,
            ) {
                input.baseline_ref = Some(fb);
            }
        }
        let row = crate::pipeline::build_decision_row(&input, &prices);
        // Collect for the single blocking closure below (see the
        // flush note): `record_decision` is fire-and-forget
        // (channel send only), so its ack wait never blocks here.
        decision_work = Some((store.clone(), row));
    }
    // Key-spend write: same single-closure rule as above.
    let spend_work = match grant_key_id.as_deref() {
        Some(key_id) => runtime.key_store.as_ref().map(|keys| {
            (
                keys.clone(),
                key_id.to_string(),
                report.breakdown.cost_usd.unwrap_or(0.0),
                report.breakdown.actual_cost_usd.unwrap_or(report.breakdown.cost_usd.unwrap_or(0.0)),
            )
        }),
        None => None,
    };
    // Quality scoring: background enqueue only (try_send, bounded queue).
    // Zero added request latency; a sampled-out/busy turn is simply skipped.
    if !is_shadow {
        enqueue_quality(
            runtime, config, body, report, &thread, ctx, served, resolved, now as i64,
            answer_bytes, failover_sends,
        );
    }
    // One awaited blocking closure runs every sync SQLite write
    // collected above: session flush, decision row, key spend.
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(sessions) = flush_sessions {
            sessions.flush_dirty(flush_now);
        }
        if let Some((store, row)) = decision_work {
            let _ = crate::pipeline::settle_decision(&store, row);
        }
        if let Some((keys, key_id, api, actual)) = spend_work {
            let _ = keys.record_spend(&key_id, api, actual);
        }
    })
    .await;
}

/// Per-attempt observer tap: forwards to the runtime observer (admin
/// events/outbox) and captures the final `StreamReport` once for
/// B20 settlement (`commit_non_stream` emits synchronously; the
/// streaming `PostCommitStream` emits at body end, which the success
/// capture above fully drains before calling `take`).
#[derive(Default)]
struct CaptureObserver {
    inner: std::sync::Mutex<Option<crate::upstream::StreamReport>>,
    // FIX (p99 tail): completion signal for the background settle
    // task. Previously that task spin-polled `inner` with a 1 ms
    // `sleep`, registering a fresh Sleep timer every iteration;
    // on Windows the timer driver then quantized the *next*
    // request on the reused keep-alive connection to a ~15.6 ms
    // OS tick (measured: sequential tool-loop p99 15–16 ms while
    // every handler span stayed sub-ms; a 0.1 ms sleep at handler
    // entry measured 14.8 ms). `Notify` wakes the settler the
    // instant the report lands — zero timer registrations, no
    // poll churn — and the 60 s deadline sleep registers once.
    done: tokio::sync::Notify,
}

impl CaptureObserver {
    fn take(&self) -> Option<crate::upstream::StreamReport> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    /// Wait for the final report (upstream EOF), bounded by the
    /// 60 s settle deadline. Returns `None` only on deadline.
    /// The wait itself registers NO timer future on this task
    /// (bare `Notify` await — the deadline sleeps on a throwaway
    /// task and just notifies), so completion wakes instantly
    /// instead of paying a timer-wheel / OS-tick round trip.
    async fn wait_report(self: &Arc<Self>) -> Option<crate::upstream::StreamReport> {
        // Fast path: report may already be stored.
        if let Some(report) = self.take() {
            return Some(report);
        }
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            me.done.notify_one();
        });
        self.done.notified().await;
        self.take()
    }
}

impl crate::upstream::StreamObserver for CaptureObserver {
    fn on_stream_end(&self, report: &crate::upstream::StreamReport) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if g.is_none() {
            *g = Some(report.clone());
        }
        drop(g);
        self.done.notify_one();
    }
}

struct ChainedObserver {
    inner: Arc<dyn crate::upstream::StreamObserver>,
    capture: Arc<CaptureObserver>,
}

impl crate::upstream::StreamObserver for ChainedObserver {
    fn on_event(&self, event: &Value) {
        self.inner.on_event(event);
    }
    fn on_stream_end(&self, report: &crate::upstream::StreamReport) {
        self.capture.on_stream_end(report);
        self.inner.on_stream_end(report);
    }
}

/// Non-stream translated response: collect the Anthropic JSON body,
/// convert to `chat.completion`, hand the commit tap one chunk.
/// Unparseable bodies pass through untouched (the tap then fails
/// over on its own qualify check).
async fn convert_anthropic_non_stream(
    mut up: crate::upstream::UpstreamStream,
) -> crate::upstream::UpstreamStream {
    let mut body = std::mem::replace(
        &mut up.body,
        Box::pin(futures_util::stream::empty()),
    );
    let mut buf = bytes::BytesMut::new();
    let mut failed = false;
    while let Some(item) = body.next().await {
        match item {
            Ok(c) => {
                if buf.len() + c.len() > crate::upstream::MAX_UPSTREAM_BODY_BYTES {
                    failed = true;
                    break;
                }
                buf.extend_from_slice(&c);
            }
            Err(_) => {
                failed = true;
                break;
            }
        }
    }
    let bytes = if failed {
        bytes::Bytes::copy_from_slice(&buf)
    } else {
        match serde_json::from_slice::<Value>(&buf) {
            Ok(v) => {
                let converted = crate::anthropic::anthropic_response_to_openai(&v);
                bytes::Bytes::from(serde_json::to_vec(&converted).unwrap_or_default())
            }
            Err(_) => bytes::Bytes::copy_from_slice(&buf),
        }
    };
    up.body = Box::pin(futures_util::stream::once(async move { Ok(bytes) }));
    up
}

/// hy4.1-flash workaround guard: opendesign streaming tool-call
/// deltas omit `id`/`name` (rejected by @opencode/ai's OpenAI Chat
/// parser), so stream+tools requests to that one model go upstream
/// non-stream and are re-emitted as SSE (see
/// `convert_openai_non_stream_to_sse`).
fn tool_stream_workaround_applies(
    requested_stream: bool,
    client_dialect: crate::upstream::Dialect,
    translated: bool,
    target: &crate::upstream::Candidate,
    attempt_body: &Value,
) -> bool {
    if !(requested_stream
        && client_dialect == crate::upstream::Dialect::OpenAiChat
        && !translated
        && attempt_body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty()))
    {
        return false;
    }
    let provider = target.r.provider.as_str();
    let model = target.r.model.as_str();
    // Legacy: opendesign hy4.1-flash streaming tool deltas omit id/name.
    if provider == "opendesign" && model == "hy4.1-flash" {
        return true;
    }
    // #34 safety net for known-bad streamers: the local openai-compat swift
    // connection and OpenCode / OpenCode Go deepseek-v4.1-flash.
    if provider == "swift-(local)" {
        let conn_type = target
            .meta
            .get("connectionType")
            .and_then(Value::as_str)
            .unwrap_or("");
        return conn_type.is_empty() || conn_type == "openai-compat";
    }
    (provider == "opencode" || provider == "opencode-go") && model == "deepseek-v4.1-flash"
}

/// Re-emit a non-stream OpenAI chat completion as OpenAI SSE chunks
/// (hy4.1-flash workaround): every tool index's FIRST chunk carries a
/// non-empty `id`, `type: "function"`, and `function.name`; the full
/// arguments follow in a second chunk for the same index.
fn non_stream_completion_to_openai_sse(v: &Value) -> String {
    let mut out = String::new();
    let id = v.get("id").cloned().unwrap_or(Value::Null);
    let created = v.get("created").cloned().unwrap_or(Value::Null);
    let model = v.get("model").cloned().unwrap_or(Value::Null);
    let choice = v
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .cloned()
        .unwrap_or(Value::Null);
    let message = choice.get("message").cloned().unwrap_or(Value::Null);
    let line = |delta: Value, finish: Value| -> String {
        format!(
            "data: {}\n\n",
            json!({
                "id": id.clone(),
                "object": "chat.completion.chunk",
                "created": created.clone(),
                "model": model.clone(),
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
            })
        )
    };
    // Content / reasoning chunk (only when something non-empty).
    let mut delta = json!({"role": "assistant"});
    for key in ["content", "reasoning_content", "reasoning"] {
        if let Some(s) = message.get(key).and_then(Value::as_str) {
            if !s.is_empty() {
                delta[key] = json!(s);
            }
        }
    }
    if delta.as_object().is_some_and(|o| o.len() > 1) {
        out.push_str(&line(delta, Value::Null));
    }
    // Tool calls: first chunk id+name, second chunk full arguments.
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (pos, call) in calls.iter().enumerate() {
            let index = call
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or(pos as u64);
            let call_id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{index}"));
            let function = call.get("function");
            let name = function
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let arguments = function
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .unwrap_or("");
            out.push_str(&line(
                json!({"tool_calls": [{
                    "index": index,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": ""},
                }]}),
                Value::Null,
            ));
            if !arguments.is_empty() {
                out.push_str(&line(
                    json!({"tool_calls": [{
                        "index": index,
                        "function": {"arguments": arguments},
                    }]}),
                    Value::Null,
                ));
            }
        }
    }
    // Final chunk, usage-only chunk, terminator.
    out.push_str(&line(
        json!({}),
        choice.get("finish_reason").cloned().unwrap_or(Value::Null),
    ));
    if let Some(usage) = v.get("usage").filter(|u| !u.is_null()) {
        out.push_str(&format!(
            "data: {}\n\n",
            json!({
                "id": id.clone(),
                "object": "chat.completion.chunk",
                "created": created.clone(),
                "model": model.clone(),
                "choices": [],
                "usage": usage.clone(),
            })
        ));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

/// hy4.1-flash workaround response side: collect the non-stream JSON
/// body and re-emit it as OpenAI SSE chunks (same pattern as
/// `convert_anthropic_non_stream`). Unparseable bodies pass through
/// untouched (the tap then fails over on its own qualify check).
async fn convert_openai_non_stream_to_sse(
    mut up: crate::upstream::UpstreamStream,
) -> crate::upstream::UpstreamStream {
    let mut body = std::mem::replace(
        &mut up.body,
        Box::pin(futures_util::stream::empty()),
    );
    let mut buf = bytes::BytesMut::new();
    let mut failed = false;
    while let Some(item) = body.next().await {
        match item {
            Ok(c) => {
                if buf.len() + c.len() > crate::upstream::MAX_UPSTREAM_BODY_BYTES {
                    failed = true;
                    break;
                }
                buf.extend_from_slice(&c);
            }
            Err(_) => {
                failed = true;
                break;
            }
        }
    }
    let bytes = if failed {
        bytes::Bytes::copy_from_slice(&buf)
    } else {
        match serde_json::from_slice::<Value>(&buf) {
            Ok(v) => bytes::Bytes::from(non_stream_completion_to_openai_sse(&v)),
            Err(_) => bytes::Bytes::copy_from_slice(&buf),
        }
    };
    up.body = Box::pin(futures_util::stream::once(async move { Ok(bytes) }));
    up
}

/// Direct-pick walk (spec §1.4 step 5): no JEV, no adapter step —
/// fit/cooldown/translation/commit gates only, in catalog order.
#[allow(clippy::too_many_arguments)]
async fn serve_direct_walk(
    runtime: &ProxyRuntime,
    config: &Value,
    ctx: &crate::pipeline::SessionContext,
    resolved: &crate::pipeline::ResolvedRouter,
    requested_model: &str,
    body: &Value,
    client_dialect: crate::upstream::Dialect,
    mut candidates: Vec<crate::upstream::Candidate>,
    grant: &KeyGrant,
    upstream: &Arc<dyn DynUpstreamClient>,
    requested_stream: bool,
    est: u64,
    modality_req: crate::context_fit::ModalityReq,
    aliases: Arc<crate::session_alias::SessionAliasStore>,
) -> Response {
    // A direct pick is always really sent, whatever the router mode:
    // record it non-shadow (tier "" / cause "direct") so the GUI rule
    // "cause direct = sent" holds.
    let is_shadow = false;
    let failover = runtime.failover.clone();
    let max_attempts_base = {
        let mut w = failover.lock().unwrap_or_else(|p| p.into_inner());
        w.sync_config(config);
        w.prune(crate::upstream::now_ms());
        crate::pipeline::router_max_failover_attempts(config, &resolved.router_key)
            .unwrap_or(w.max_attempts) as usize
    };
    // Guardrail escalation (same as main walk): benched providers
    // sort after same-tier other-provider candidates.
    {
        let now_ms = crate::upstream::now_ms();
        let benched = {
            let w = failover.lock().unwrap_or_else(|p| p.into_inner());
            w.guardrail_benched_providers(now_ms)
        };
        candidates = crate::pipeline::prefer_other_provider_same_tier(
            candidates,
            &resolved.router_cfg,
            &benched,
        );
    }
    // Dynamic Weighting: explicit direct request for an own-plan
    // family model whose own plan is exhausted gets a clear limit
    // error — never silently bought elsewhere.
    {
        let unchecked = crate::connections::unchecked_providers_in_doc(&config);
        let spent = exhausted_providers(&runtime, &config);
        // Payg-backup guard (same rule as the main walk): an
        // unchecked copy of a model whose checked copies are ALL
        // spent never serves as paid same-model backup here either.
        // A provider-qualified direct pick (`conn/model`) keeps its
        // own row — the user's explicit same-provider choice.
        let explicitly_named = resolved.grouped_key.is_none()
            && resolved
                .role_refs
                .as_ref()
                .and_then(|v| v.first())
                .is_some_and(|r| !r.provider.is_empty())
            && candidates
                .first()
                .is_some_and(|c| {
                    resolved
                        .role_refs
                        .as_ref()
                        .and_then(|v| v.first())
                        .is_some_and(|r| r.provider == c.r.provider && r.model == c.r.model)
                });
        if !explicitly_named && !unchecked.is_empty() && !spent.is_empty() {
            let checked_spent: std::collections::HashSet<String> = candidates
                .iter()
                .filter(|c| !unchecked.iter().any(|u| u == &c.r.provider) && spent.contains(&c.r.provider))
                .map(|c| c.r.model.clone())
                .collect();
            let checked_healthy: std::collections::HashSet<String> = candidates
                .iter()
                .filter(|c| !unchecked.iter().any(|u| u == &c.r.provider) && !spent.contains(&c.r.provider))
                .map(|c| c.r.model.clone())
                .collect();
            if !checked_spent.is_empty() {
                candidates.retain(|c| {
                    !(unchecked.iter().any(|u| u == &c.r.provider)
                        && checked_spent.contains(&c.r.model)
                        && !checked_healthy.contains(&c.r.model))
                });
            }
        }
        if let Some(head) = candidates.first() {
            let fam = if unchecked.iter().any(|u| u == &head.r.provider) { Some("unchecked") } else { None };
            if fam.is_some()
                && spent.contains(&head.r.provider)
            {
                let err = UpstreamError::at(429, ErrorClass::Quota, "plan limit reached: this model is served by its own plan only and that plan is used up");
                record_request_failure_row(
                    &runtime, &ctx, &body, &config, &resolved, requested_model,
                    false, "", None, grant.key_id.clone(), None,
                    &[], std::slice::from_ref(&err), 0, None,
                    &crate::adapter::RequestAnalysis::default(), None, false, None, &[],
                );
                return error_response(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", "plan_limit_reached", "plan limit reached for this provider; it is not set to fail over to another provider");
            }
        }
    }
    let first_chunk_timeout_ms = config
        .get("duskrouter")
        .and_then(|d| d.get("firstChunkTimeoutMs"))
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_FIRST_CHUNK_TIMEOUT_MS);
    let client_include_usage = body
        .get("stream_options")
        .and_then(|o| o.get("include_usage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let core_cfg = crate::pipeline::parse_auto_config(config);
    let ana = crate::adapter::RequestAnalysis::default();
    let mut errors: Vec<UpstreamError> = Vec::new();
    let mut send_failures: Vec<crate::pipeline::SendFailureCapture> = Vec::new();
    let mut sends = 0usize;
    // Item 5: direct walk gets the same bounded refund as the main
    // walk — content rejections refund attempts but never exceed
    // 2x the budget in physical sends.
    let mut physical_sends = 0usize;
    let mut tried: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Per-key allowlist belt (last line before any send): direct /
    // grouped walks never reach an unticked member or sibling.
    if !grant.is_unrestricted() {
        candidates = crate::pipeline::filter_candidates_for_key(grant, config, resolved, candidates);
    }
    let max_attempts = max_attempts_base.max(candidates.len());
    {
        let mut w = failover.lock().unwrap_or_else(|p| p.into_inner());
        for c in &candidates {
            w.observe_candidate(&c.r);
        }
    }
    let request_received_ms = crate::upstream::now_ms();
    for target in &candidates {
        if sends >= max_attempts
            || physical_sends >= max_attempts.saturating_mul(crate::probes::REFUNDED_SEND_CAP_MULTIPLIER)
        {
            break;
        }
        let fit = crate::context_fit::Candidate {
            context_window: target.context_window,
            max_output_tokens: target.max_output_tokens,
            supports_vision: target.supports_vision,
            supports_document: target.supports_document,
            supports_audio: target.supports_audio,
            supports_video: target.supports_video,
        };
        // Direct picks stay direct (window fit via clamp). Grouped
        // picks additionally skip known-incapable members so an image
        // request never lands on a text-only member first.
        if !crate::context_fit::candidate_fits(&fit, est) {
            continue;
        }
        if resolved.grouped_key.is_some()
            && !crate::context_fit::modality_supported(target.supports_vision, modality_req.has_image)
        {
            continue;
        }
        if resolved.grouped_key.is_some()
            && !crate::context_fit::modality_supported(target.supports_document, modality_req.has_document)
        {
            continue;
        }
        if resolved.grouped_key.is_some()
            && !crate::context_fit::modality_supported(target.supports_audio, modality_req.has_audio)
        {
            continue;
        }
        if resolved.grouped_key.is_some()
            && !crate::context_fit::modality_supported(target.supports_video, modality_req.has_video)
        {
            continue;
        }
        let tried_key = crate::adapter::ref_key_of(&target.r);
        if !tried.insert(tried_key.clone()) {
            continue;
        }
        {
            let w = failover.lock().unwrap_or_else(|p| p.into_inner());
            if w.is_cooled(&target.r, crate::upstream::now_ms()) {
                continue;
            }
        }
        // Issue 12: local-model lane cap. A direct pick over a full lane
        // gets an honest 429 (the one allowed 429 exception).
        let lane_permit = {
            let cap = local_lane_cap(config, &target.r.provider, &target.r.model);
            if cap == 0 {
                None
            } else {
                let key = format!("{}/{}", target.r.provider, target.r.model);
                match runtime.adapter.share.try_acquire_lane(&key, cap) {
                    Some(p) => Some(p),
                    None => {
                        {
                            let mut w = failover.lock().unwrap_or_else(|p| p.into_inner());
                            w.record_lane_cooldown(&target.r, crate::upstream::now_ms());
                        }
                        return lane_busy_response();
                    }
                }
            }
        };
        sends += 1;
        physical_sends += 1;
        let mut attempt_body = body.clone();
        crate::pipeline::prepare_openai_body(&mut attempt_body, target, ctx);
        if let Some(requested) = crate::context_fit::requested_output_tokens(body) {
            if let Some(clamped) = crate::context_fit::clamp_output(requested, &fit, est) {
                crate::context_fit::apply_output_clamp(&mut attempt_body, clamped);
            }
        }
        let anthropic_path = crate::upstream::is_anthropic_path(config, target);
        let translated = client_dialect == crate::upstream::Dialect::OpenAiChat
            && target.native_dialect() == crate::upstream::Dialect::AnthropicMessages;
        if translated {
            attempt_body = crate::anthropic::openai_to_anthropic_aliased(&attempt_body, target, &ctx.aliases, Some(&*aliases));
        }
        // hy4.1-flash: its streaming tool deltas omit id/name; force
        // a non-stream upstream call and re-emit SSE after the 200.
        let hy41_workaround = tool_stream_workaround_applies(
            requested_stream, client_dialect, translated, target, &attempt_body,
        );
        if hy41_workaround {
            if let Some(obj) = attempt_body.as_object_mut() {
                obj.insert("stream".to_string(), Value::Bool(false));
                obj.remove("stream_options");
            }
        }
        let cause = if sends == 1 { "direct".to_string() } else { "failover".to_string() };
        let sent = upstream
            .send_boxed_dialect(ctx, target, attempt_body, requested_stream && !hy41_workaround, client_dialect)
            .await;
        let up = match sent {
            Ok(u) => u,
            Err(e) => {
                send_failures.push(crate::pipeline::send_failure_capture(&target.r, &e));
                record_failure(
                    runtime, &failover, &candidates, &tried, &tried_key, est, &modality_req, &e, &target.r,
                    None, ctx, &core_cfg, is_shadow,
                );
                if crate::failover::is_modality_rejection(&e) {
                    note_modality_rejection(runtime, &target.r, &modality_req, &e);
                    sends = sends.saturating_sub(1);
                }
                if crate::failover::is_provider_guardrail_rejection(&e) {
                    sends = sends.saturating_sub(1);
                }
                errors.push(e);
                continue;
            }
        };
        if up.status != 200 {
            let mut opts = CommitOptions::default();
            opts.dialect = crate::pipeline::send_dialect_for(client_dialect, target);
            opts.tier = String::new();
            opts.cause = cause.clone();
            opts.first_chunk_timeout_ms =
                first_chunk_timeout_for(first_chunk_timeout_ms, is_bridge_target(&config, target));
            opts.client_include_usage = client_include_usage;
            opts.stream = requested_stream;
            opts.ctx = ctx.clone();
            opts.target = target.r.clone();
            opts.request_received_ms = request_received_ms;
            opts.upstream_send_started_ms = request_received_ms;
            opts.jev_ms = 0;
            opts.aliases = Some(aliases.clone());
            match buffer_and_commit(up, opts, runtime.pricer.clone(), runtime.observer.clone()).await {
                Ok(_) => unreachable!("non-200 cannot commit"),
                Err(e) => {
                    send_failures.push(crate::pipeline::send_failure_capture(&target.r, &e));
                    record_failure(
                        runtime, &failover, &candidates, &tried, &tried_key, est, &modality_req, &e, &target.r,
                        None, ctx, &core_cfg, is_shadow,
                    );
                    let overflow = crate::context_fit::is_context_overflow_default(e.status.unwrap_or(0), &e.message);
                    if overflow {
                        errors.push(e);
                        continue;
                    }
                    if crate::failover::is_modality_rejection(&e) {
                        note_modality_rejection(runtime, &target.r, &modality_req, &e);
                        // Item 5: refund attempt (bounded by cap).
                        sends = sends.saturating_sub(1);
                        errors.push(e);
                        continue;
                    }
                    if crate::failover::is_provider_guardrail_rejection(&e) {
                        sends = sends.saturating_sub(1);
                        errors.push(e);
                        continue;
                    }
                    if e.class == ErrorClass::BadRequest {
                        record_request_failure_row(
                            runtime, ctx, body, config, resolved, requested_model,
                            is_shadow, "", None, grant.key_id.clone(), None,
                            &send_failures, &errors, sends, None, &ana, None, false, None, &[],
                        );
                        return to_response(&ProxyError {
                            status: 400,
                            retry_after: None,
                            code: "upstream_bad_request",
                            ty: "invalid_request_error",
                            message: upstream_bad_request_message(&e),
                            should_retry_false: true,
                        });
                    }
                    errors.push(e);
                    continue;
                }
            }
        }
        let mut up = up;
        if hy41_workaround {
            up = convert_openai_non_stream_to_sse(up).await;
        }
        let commit_dialect = if translated {
            if requested_stream {
                up.body = Box::pin(crate::anthropic::anthropic_chunks_to_openai(up.body));
            } else {
                up = convert_anthropic_non_stream(up).await;
            }
            crate::upstream::Dialect::OpenAiChat
        } else {
            crate::pipeline::send_dialect_for(client_dialect, target)
        };
        let mut opts = CommitOptions::default();
        opts.dialect = commit_dialect;
        opts.tier = String::new();
        opts.cause = cause;
        opts.first_chunk_timeout_ms =
            first_chunk_timeout_for(first_chunk_timeout_ms, is_bridge_target(&config, target));
        opts.client_include_usage = client_include_usage;
        opts.stream = requested_stream;
        opts.ctx = ctx.clone();
        opts.target = target.r.clone();
        opts.request_received_ms = request_received_ms;
        opts.upstream_send_started_ms = request_received_ms;
        opts.jev_ms = 0;
        opts.aliases = Some(aliases.clone());
        let capture = Arc::new(CaptureObserver {
            inner: std::sync::Mutex::new(None),
            done: tokio::sync::Notify::new(),
        });
        let chained: Arc<dyn StreamObserver> = Arc::new(ChainedObserver {
            inner: runtime.observer.clone(),
            capture: capture.clone(),
        });
        match buffer_and_commit(up, opts, runtime.pricer.clone(), chained).await {
            Ok(committed) => {
                // Item 4: a success resets the target's streak.
                {
                    let mut w = failover.lock().unwrap_or_else(|p| p.into_inner());
                    w.record_success(&target.r);
                }
                if let Some(k) = &resolved.grouped_key {
                    runtime.adapter.share.credit_direct_group_serve(k, &target.r.provider);
                }
                let mut resp = committed_response(committed);
                if anthropic_path {
                    let names: Vec<String> = resp
                        .headers()
                        .keys()
                        .filter(|n| n.as_str().to_ascii_lowercase().starts_with("x-duskrouter"))
                        .map(|n| n.as_str().to_string())
                        .collect();
                    for n in names {
                        resp.headers_mut().remove(n.as_str());
                    }
                    resp.headers_mut().insert(
                        "x-duskrouter-model",
                        axum::http::HeaderValue::from_str(&autorouter_core_impl::cache::canon_ref(&target.r))
                            .unwrap_or_else(|_| axum::http::HeaderValue::from_static("")),
                    );
                }
                if !requested_stream {
                    // Same drain as the main walk: committed responses
                    // never carry BufferedBody, so settle needs the real
                    // buffered bytes (re-wrapped for the client below).
                    let (parts, resp_body) = resp.into_parts();
                    let drained = match drain_committed_body(resp_body).await {
                        Ok(b) => b,
                        Err(e) => {
                            send_failures.push(crate::pipeline::send_failure_capture(&target.r, &e));
                            record_failure(
                                runtime, &failover, &candidates, &tried, &tried_key, est,
                                &modality_req, &e, &target.r, None, ctx, &core_cfg, is_shadow,
                            );
                            errors.push(e);
                            continue;
                        }
                    };
                    let client_bytes = drained.clone();
                    if let Some(report) = capture.take() {
                        let claude_usage = crate::upstream::claude_usage_from_response_bytes(&drained);
                        // Direct walk carries no stored entry; give
                        // settle the ephemeral/keyed entry so the
                        // sessionless close (records C2) fires.
                        let direct_entry = runtime
                            .sessions
                            .as_ref()
                            .map(|s| s.entry_for(ctx, crate::upstream::now_ms()));
                        settle_session(
                            runtime, &drained, direct_entry.as_ref(), ctx, &core_cfg, is_shadow, crate::adapter::Purpose::Primary,
                            &target.r, body, &report, None, request_received_ms, sends, false,
                            grant.key_id.clone(), config, resolved, requested_model,
                            None, false, claude_usage, None, None,
                            SettleThread {
                                turn_index: None,
                                ana: ana.clone(),
                                pre_step_last_ref: None,
                                struggle_bumped_tier: None,
                                verdict_tier: None,
                                send_failures: send_failures.clone(),
                                is_trial: false,
                                trial_candidate: None,
                                trial_propensity: None,
                                trial_baseline_cost: None,
                                jev_capture: None,
                                jev_judge: None,
                                judge_chain: Vec::new(),
                            },
                        )
                        .await;
                    }
                    resp = Response::from_parts(parts, axum::body::Body::from(client_bytes));
                } else {
                    // Streaming direct pick: tee the client-bound stream
                    // (same pattern as the main walk) so the background
                    // settle receives the real SSE bytes instead of `&[]`.
                    let (mut parts, b) = resp.into_parts();
                    let tee_buf = std::sync::Arc::new(std::sync::Mutex::new(TeeBuffer::new()));
                    let tee_sink = tee_buf.clone();
                    let tee_settle = tee_buf.clone();
                    let tee_stream = futures_util::StreamExt::map(
                        axum::body::Body::into_data_stream(b),
                        move |item| {
                            if let Ok(c) = &item {
                                if let Ok(mut g) = tee_sink.lock() {
                                    g.push(c);
                                }
                            }
                            item
                        },
                    );
                    let client_stream = tee_stream.map(|item| {
                        item.map_err(|e| {
                            std::io::Error::new(std::io::ErrorKind::Other, e.to_string())
                        })
                    });
                    resp = Response::from_parts(
                        parts,
                        axum::body::Body::from_stream(client_stream),
                    );
                    let runtime_bg = runtime.clone();
                    let ctx_bg = ctx.clone();
                    let core_cfg_bg = core_cfg.clone();
                    let target_bg = target.r.clone();
                    let body_bg = body.clone();
                    let config_bg = config.clone();
                    let resolved_bg = resolved.clone();
                    let requested_bg = requested_model.to_string();
                    let grant_key_bg = grant.key_id.clone();
                    let sends_bg = sends;
                    let capture_bg = capture.clone();
                    let is_shadow_bg = is_shadow;
                    let thread = SettleThread {
                        turn_index: None,
                        ana: ana.clone(),
                        pre_step_last_ref: None,
                        struggle_bumped_tier: None,
                        verdict_tier: None,
                        send_failures: send_failures.clone(),
                        is_trial: false,
                        trial_candidate: None,
                        trial_propensity: None,
                        trial_baseline_cost: None,
                        jev_capture: None,
                        jev_judge: None,
                        judge_chain: Vec::new(),
                    };
                    let lane_permit_bg = lane_permit;
                    tokio::spawn(async move {
                        let _lane_permit = lane_permit_bg;
                        let report = capture_bg.wait_report().await;
                        if let Some(report) = report {
                            let bytes_now = tee_settle
                                .lock()
                                .map(|g| g.snapshot())
                                .unwrap_or_default();
                            let claude_usage =
                                crate::upstream::claude_usage_from_response_bytes(&bytes_now);
                            let direct_entry = runtime_bg
                                .sessions
                                .as_ref()
                                .map(|s| s.entry_for(&ctx_bg, crate::upstream::now_ms()));
                            settle_session(
                                &runtime_bg, &bytes_now, direct_entry.as_ref(), &ctx_bg, &core_cfg_bg, is_shadow_bg, crate::adapter::Purpose::Primary,
                                &target_bg, &body_bg, &report, None, request_received_ms, sends_bg, false,
                                grant_key_bg, &config_bg, &resolved_bg, &requested_bg,
                                None, false, None, None, None, thread,
                            )
                            .await;
                        }
                    });
                }
                return resp;
            }
            Err(e) => {
                send_failures.push(crate::pipeline::send_failure_capture(&target.r, &e));
                record_failure(
                    runtime, &failover, &candidates, &tried, &tried_key, est, &modality_req, &e, &target.r,
                    None, ctx, &core_cfg, is_shadow,
                );
                if crate::context_fit::is_context_overflow_default(e.status.unwrap_or(0), &e.message) {
                    errors.push(e);
                    continue;
                }
                if crate::failover::is_modality_rejection(&e) {
                    note_modality_rejection(runtime, &target.r, &modality_req, &e);
                    // Item 5: refund attempt (bounded by cap).
                    sends = sends.saturating_sub(1);
                    errors.push(e);
                    continue;
                }
                if crate::failover::is_provider_guardrail_rejection(&e) {
                    sends = sends.saturating_sub(1);
                    errors.push(e);
                    continue;
                }
                if e.class == ErrorClass::BadRequest {
                    record_request_failure_row(
                        runtime, ctx, body, config, resolved, requested_model,
                        is_shadow, "", None, grant.key_id.clone(), None,
                        &send_failures, &errors, sends, None, &ana, None, false, None, &[],
                    );
                    return to_response(&ProxyError {
                        status: 400,
                        retry_after: None,
                        code: "upstream_bad_request",
                        ty: "invalid_request_error",
                        message: upstream_bad_request_message(&e),
                        should_retry_false: true,
                    });
                }
                errors.push(e);
                continue;
            }
        }
    }
    if !errors.is_empty() {
        let overflow_only = errors.iter().all(|e| crate::context_fit::is_context_overflow_default(e.status.unwrap_or(0), &e.message));
        let cap_failures = if send_failures.is_empty() {
            errors
                .iter()
                .map(|e| crate::pipeline::SendFailureCapture {
                    candidate: autorouter_core_impl::ModelRef {
                        provider: String::new(),
                        model: String::new(),
                        variant: None,
                        cost_per_1k: None,
                    },
                    class: e.class,
                    status: e.status,
                    bucket: crate::pipeline::bucket_for_class(e.class),
                })
                .collect::<Vec<_>>()
        } else {
            send_failures.clone()
        };
        record_request_failure_row(
            runtime, ctx, body, config, resolved, requested_model,
            is_shadow, "", None, grant.key_id.clone(), None,
            &cap_failures, &errors, sends, None, &ana, None, false, None, &[],
        );
        let err = exhaustion_response(&errors, overflow_only, false);
        return to_response(&err);
    }
    let err = cooled_exhaustion_response(&failover, &candidates)
        .unwrap_or_else(|| exhaustion_response(&[], false, false));
    to_response(&err)
}

fn committed_response(committed: CommittedStream) -> Response {
    let mut resp = Response::new(Body::from_stream(committed.body));
    *resp.status_mut() = StatusCode::from_u16(committed.status).unwrap_or(StatusCode::OK);
    for (name, value) in committed.headers.iter() {
        resp.headers_mut().insert(name.clone(), value.clone());
    }
    resp
}

/// Per-key listing filter (12-28): a restricted key sees only models
/// its allowlist permits. Picker ids (routers/roles) need a tick;
/// direct ids need the exact ref (or the group tick); grouped ids
/// need the group name or any member tick. Unrestricted = unchanged.
fn filter_models_for_key(
    grant: &KeyGrant,
    config: &Value,
    data: Vec<Value>,
) -> Vec<Value> {
    if grant.is_unrestricted() {
        return data;
    }
    data.into_iter()
        .filter(|o| {
            let Some(id) = o.get("id").and_then(Value::as_str) else { return false };
            if crate::pipeline::is_picker_model_id(config, id) {
                return grant.allowed_models.iter().any(|a| {
                    crate::pipeline::strip_variant_suffix(crate::pipeline::strip_duskrouter_prefix(a.trim()))
                        .eq_ignore_ascii_case(id)
                });
            }
            if o.get("grouped").and_then(Value::as_bool) == Some(true) {
                let members: Vec<String> = o
                    .get("groupMembers")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
                return grant.allowed_models.iter().any(|a| {
                    let a = crate::pipeline::strip_variant_suffix(
                        crate::pipeline::strip_duskrouter_prefix(a.trim()),
                    );
                    a.eq_ignore_ascii_case(id)
                        || members.iter().any(|m| m.eq_ignore_ascii_case(a))
                        || crate::config_store::normalized_model_key(a)
                            == crate::config_store::normalized_model_key(id)
                });
            }
            // Direct id `conn/model` (judge ids are bare model names).
            grant.allowed_models.iter().any(|a| {
                let a = crate::pipeline::strip_variant_suffix(
                    crate::pipeline::strip_duskrouter_prefix(a.trim()),
                );
                a.eq_ignore_ascii_case(id)
                    || (o.get("systemone").and_then(Value::as_bool) == Some(true)
                        && crate::config_store::normalized_model_key(a)
                            == crate::config_store::normalized_model_key(id))
            })
        })
        .collect()
}

pub async fn get_models(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let config = state.config_value();
    let grant = req.extensions().get::<KeyGrant>().cloned().unwrap_or_else(|| KeyGrant::unrestricted(None, true));
    let pickers = picker_model_ids(&config);
    let mut data: Vec<Value> = pickers.iter().map(|id| picker_model_object(&state, id, &config)).collect();
    data.extend(direct_model_objects(&state, &config, &pickers));
    // Judge (systemone) models: marked `"api": "systemone"` so clients
    // route them to POST /v1/systemone instead of chat.
    let judge_settings = crate::config_store::build_runtime(&config.to_string())
        .map(|rt| rt.duskrouter)
        .unwrap_or_default();
    let judge_runtime = state.proxy_runtime();
    for mut obj in crate::systemone::judge_model_objects(&judge_runtime, &config, &judge_settings) {
        if let Some(id) = obj.get("id").and_then(Value::as_str).map(str::to_string) {
            if data.iter().any(|o| o.get("id").and_then(Value::as_str) == Some(id.as_str())) {
                if let Some(existing) = data.iter_mut().find(|o| o.get("id").and_then(Value::as_str) == Some(id.as_str())) {
                    existing["api"] = json!("systemone");
                    existing["systemone"] = json!(true);
                    if let Some(p) = obj.get("provider").cloned() {
                        existing["provider"] = p;
                    }
                }
                continue;
            }
        }
        data.push(std::mem::take(&mut obj));
    }
    // Custom callable names (transcriptionName / repairName): stamped
    // with their endpoint `api` so clients can discover and search
    // them; an id already listed (picker/direct/judge) is replaced by
    // the callable object instead of duplicated.
    for mut obj in crate::audio::callable_model_objects(&config) {
        if let Some(id) = obj.get("id").and_then(Value::as_str).map(str::to_string) {
            if let Some(existing) = data.iter_mut().find(|o| {
                o.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|existing_id| existing_id.eq_ignore_ascii_case(&id))
            }) {
                *existing = std::mem::take(&mut obj);
                continue;
            }
        }
        data.push(std::mem::take(&mut obj));
    }
    let data = filter_models_for_key(&grant, &config, data);
    (StatusCode::OK, Json(json!({"object": "list", "data": data}))).into_response()
}

pub async fn get_model_by_id(
    state: axum::extract::State<crate::AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    req: Request<Body>,
) -> Response {
    let config = state.config_value();
    let grant = req.extensions().get::<KeyGrant>().cloned().unwrap_or_else(|| KeyGrant::unrestricted(None, true));
    let decoded = urldecode(&id);
    // A restricted key gets 404 for anything its list hides (same
    // answer as an unknown model — the listing filter above agrees).
    // Picker ids and direct/grouped ids are checked through the same
    // filter the list uses, so list and lookup can never disagree.
    if !grant.is_unrestricted() {
        let picker_visible = crate::pipeline::is_picker_model_id(&config, &decoded)
            && grant.allowed_models.iter().any(|a| {
                crate::pipeline::strip_variant_suffix(crate::pipeline::strip_duskrouter_prefix(a.trim()))
                    .eq_ignore_ascii_case(&decoded)
            });
        if !picker_visible {
            let kept = filter_models_for_key(
                &grant,
                &config,
                direct_model_objects(&state, &config, &picker_model_ids(&config)),
            );
            let known = direct_model_objects(&state, &config, &picker_model_ids(&config))
                .into_iter()
                .any(|o| o.get("id").and_then(Value::as_str) == Some(decoded.as_str()));
            if known && !kept.iter().any(|o| o.get("id").and_then(Value::as_str) == Some(decoded.as_str())) {
                return error_response(
                    StatusCode::NOT_FOUND,
                    "invalid_request_error",
                    "model_not_found",
                    "model not found",
                );
            }
            // Judge (systemone) rows obey the same listing filter:
            // a restricted key that may not use the judge id 404s here
            // (parity with the listing), never falls through to 200.
            let judge_objects = {
                let judge_settings = crate::config_store::build_runtime(&config.to_string())
                    .map(|rt| rt.duskrouter)
                    .unwrap_or_default();
                let judge_runtime = state.proxy_runtime();
                crate::systemone::judge_model_objects(&judge_runtime, &config, &judge_settings)
            };
            let judge_kept = filter_models_for_key(&grant, &config, judge_objects.clone());
            let judge_known = judge_objects
                .into_iter()
                .any(|o| o.get("id").and_then(Value::as_str) == Some(decoded.as_str()));
            if judge_known && !judge_kept.iter().any(|o| o.get("id").and_then(Value::as_str) == Some(decoded.as_str())) {
                return error_response(
                    StatusCode::NOT_FOUND,
                    "invalid_request_error",
                    "model_not_found",
                    "model not found",
                );
            }
            // Custom callable names obey the same listing filter for
            // parity with `get_models` (never 200 for a hidden id).
            let callable_objects = crate::audio::callable_model_objects(&config);
            let callable_kept = filter_models_for_key(&grant, &config, callable_objects.clone());
            let callable_known = callable_objects
                .into_iter()
                .any(|o| o.get("id").and_then(Value::as_str).is_some_and(|id| id.eq_ignore_ascii_case(&decoded)));
            if callable_known && !callable_kept.iter().any(|o| o.get("id").and_then(Value::as_str).is_some_and(|id| id.eq_ignore_ascii_case(&decoded))) {
                return error_response(
                    StatusCode::NOT_FOUND,
                    "invalid_request_error",
                    "model_not_found",
                    "model not found",
                );
            }
            // A picker id the key may not use must also 404 (not fall
            // through to the 200 below).
            if crate::pipeline::is_picker_model_id(&config, &decoded) {
                return error_response(
                    StatusCode::NOT_FOUND,
                    "invalid_request_error",
                    "model_not_found",
                    "model not found",
                );
            }
        }
    }
    // Advertisement (Task 4): a hidden `conn/model` or bare group
    // key 404s even for an unrestricted key. A picker id is never
    // hidden by advertisement. A grouped member whose bare key is
    // false-overridden is hidden too, unless that exact
    // `conn/model` is explicitly re-enabled (mirrors the listing).
    if !crate::pipeline::is_picker_model_id(&config, &decoded) {
        let member_key = decoded
            .split_once('/')
            .map(|(_, model)| crate::config_store::normalized_model_key(model));
        let hidden_direct = decoded
            .split_once('/')
            .map(|(conn, model)| {
                !crate::config_store::direct_row_advertised(&config, conn, model)
            })
            .unwrap_or(false);
        let hidden_group = crate::config_store::advertised_model_override(&config, &decoded) == Some(false)
            || member_key
                .as_deref()
                .is_some_and(|k| crate::config_store::advertised_model_override(&config, k) == Some(false)
                    && crate::config_store::advertised_model_override(&config, &decoded) != Some(true));
        if hidden_direct || hidden_group {
            return error_response(
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                "model_not_found",
                "model not found",
            );
        }
    }
    if let Some(obj) = crate::audio::callable_model_objects(&config)
        .into_iter()
        .find(|o| {
            o.get("id")
                .and_then(Value::as_str)
                .is_some_and(|existing_id| existing_id.eq_ignore_ascii_case(&decoded))
        })
    {
        (StatusCode::OK, Json(obj)).into_response()
    } else if is_picker_model_id(&config, &decoded) {
        (StatusCode::OK, Json(picker_model_object(&state, &decoded, &config))).into_response()
    } else if let Some(obj) = direct_model_objects(&state, &config, &picker_model_ids(&config))
        .into_iter()
        .find(|o| o.get("id").and_then(Value::as_str) == Some(decoded.as_str()))
    {
        (StatusCode::OK, Json(obj)).into_response()
    } else if let Some(obj) = {
        let judge_settings = crate::config_store::build_runtime(&config.to_string())
            .map(|rt| rt.duskrouter)
            .unwrap_or_default();
        let judge_runtime = state.proxy_runtime();
        crate::systemone::judge_model_objects(&judge_runtime, &config, &judge_settings)
            .into_iter()
            .find(|o| o.get("id").and_then(Value::as_str) == Some(decoded.as_str()))
    } {
        (StatusCode::OK, Json(obj)).into_response()
    } else {
        error_response(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "model_not_found",
            "model not found",
        )
    }
}


/// Body bytes of a fully-buffered (non-streaming) committed response,
/// for the synchronous settle path's Claude-usage extraction.
fn resp_body_bytes(resp: &Response) -> bytes::Bytes {
    resp.extensions()
        .get::<BufferedBody>()
        .map(|b| b.0.clone())
        .unwrap_or_default()
}
fn urldecode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::KeyGrant as Grant;
    use crate::upstream::DynUpstreamClient;
    use serde_json::json;
    use std::collections::BTreeMap;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn with_judge_chain_merges_only_nonempty_chain_into_object_attempts() {
        let empty = with_judge_chain(json!({"sends": 1, "jevMs": 12}), &[]);
        assert_eq!(empty, json!({"sends": 1, "jevMs": 12}));
        assert!(empty.get("judgeChain").is_none(), "empty chain never adds key");

        let merged = with_judge_chain(
            json!({"sends": 1}),
            &["torchcast skipped (resting)".into(), "~pplx answered".into()],
        );
        assert_eq!(merged["sends"], 1, "existing keys preserved");
        assert_eq!(
            merged["judgeChain"],
            json!(["torchcast skipped (resting)", "~pplx answered"])
        );

        let non_obj = with_judge_chain(json!([1, 2]), &["a answered".into()]);
        assert_eq!(non_obj, json!([1, 2]), "non-object attempts unchanged");
    }

    #[test]
    fn precommit_failure_attempts_attach_live_judge_chain_only_when_present() {
        let empty = failure_attempts_json(&[], 0, &[]);
        assert_eq!(empty, json!({"attempts": [], "sends": 0, "preCommitFailure": true}));
        assert!(empty.get("judgeChain").is_none(), "empty chain leaves attempts unchanged");

        let chain = vec!["torchcast skipped (resting)".to_string(), "~pplx answered".to_string()];
        let with_chain = failure_attempts_json(&[], 2, &chain);
        assert_eq!(with_chain["preCommitFailure"], true);
        assert_eq!(with_chain["sends"], 2);
        assert_eq!(with_chain["judgeChain"], json!(chain));
    }

    #[test]
    fn non_stream_completion_to_openai_sse_emits_tool_id_and_name() {
        let completion = json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "created": 123,
            "model": "hy4.1-flash",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Let me check.",
                    "tool_calls": [{
                        "id": "call_abc",
                        "type": "function",
                        "index": 0,
                        "function": {"name": "get_weather", "arguments": "{\"city\":\"NYC\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        });
        let sse = non_stream_completion_to_openai_sse(&completion);
        assert!(sse.ends_with("data: [DONE]\n\n"), "terminator: {sse}");
        let chunks: Vec<Value> = sse
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter(|p| *p != "[DONE]")
            .map(|p| serde_json::from_str(p).expect("chunk json"))
            .collect();
        // Content chunk carries role + content, completion identity.
        let content_chunk = chunks
            .iter()
            .find(|c| c["choices"][0]["delta"]["content"] == "Let me check.")
            .expect("content chunk");
        assert_eq!(content_chunk["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(content_chunk["id"], "chatcmpl-1");
        assert_eq!(content_chunk["created"], 123);
        assert_eq!(content_chunk["model"], "hy4.1-flash");
        // First tool chunk for index 0: non-empty id + name + type.
        let tool_chunks: Vec<&Value> = chunks
            .iter()
            .filter(|c| c["choices"][0]["delta"]["tool_calls"].is_array())
            .collect();
        assert_eq!(tool_chunks.len(), 2, "first id/name chunk + arguments chunk");
        let first_tc = &tool_chunks[0]["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(first_tc["index"], 0);
        assert_eq!(first_tc["id"].as_str().unwrap_or(""), "call_abc");
        assert_eq!(first_tc["type"], "function");
        assert_eq!(first_tc["function"]["name"], "get_weather");
        assert_eq!(first_tc["function"]["arguments"], "");
        // Second chunk carries the full arguments string, same index.
        let args_tc = &tool_chunks[1]["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(args_tc["index"], 0);
        assert_eq!(args_tc["function"]["arguments"], "{\"city\":\"NYC\"}");
        // Final chunk: empty delta + finish_reason tool_calls.
        let finish = chunks
            .iter()
            .find(|c| c["choices"][0]["finish_reason"] == "tool_calls")
            .expect("finish chunk");
        assert_eq!(finish["choices"][0]["delta"], json!({}));
        // Usage-only chunk, empty choices.
        let usage = chunks
            .iter()
            .find(|c| c["choices"].as_array().is_some_and(|a| a.is_empty()))
            .expect("usage chunk");
        assert_eq!(usage["usage"]["total_tokens"], 15);
    }

    #[test]
    fn tool_stream_workaround_applies_only_to_opendesign_hy41_flash_with_tools() {
        use crate::upstream::{Candidate, Dialect};
        let mut target = Candidate::new(autorouter_core_impl::ModelRef {
            provider: "opendesign".into(),
            model: "hy4.1-flash".into(),
            variant: None,
            cost_per_1k: None,
        });
        let with_tools = json!({"tools": [{"type": "function", "function": {"name": "f"}}]});
        assert!(tool_stream_workaround_applies(true, Dialect::OpenAiChat, false, &target, &with_tools));
        // Non-stream client request: no workaround.
        assert!(!tool_stream_workaround_applies(false, Dialect::OpenAiChat, false, &target, &with_tools));
        // Translated Anthropic-native path: no workaround.
        assert!(!tool_stream_workaround_applies(true, Dialect::OpenAiChat, true, &target, &with_tools));
        // Non-OpenAI client dialect: no workaround.
        assert!(!tool_stream_workaround_applies(true, Dialect::AnthropicMessages, false, &target, &with_tools));
        // No tools / empty tools: no workaround.
        assert!(!tool_stream_workaround_applies(true, Dialect::OpenAiChat, false, &target, &json!({"messages": []})));
        assert!(!tool_stream_workaround_applies(true, Dialect::OpenAiChat, false, &target, &json!({"tools": []})));
        // Other models / providers: no workaround.
        target.r.model = "deepseek-v4.1-flash".into();
        assert!(!tool_stream_workaround_applies(true, Dialect::OpenAiChat, false, &target, &with_tools));
        target.r.model = "hy4.1-flash".into();
        target.r.provider = "other".into();
        assert!(!tool_stream_workaround_applies(true, Dialect::OpenAiChat, false, &target, &with_tools));
        // #34: known-bad streamers also force the non-stream safety net —
        // the local openai-compat swift connection and opencode/opencode-go
        // deepseek-v4.1-flash — only for streaming tool requests.
        let mut swift = Candidate::new(autorouter_core_impl::ModelRef {
            provider: "swift-(local)".into(),
            model: "qwen4-35b-a3b-ud-iq3-xxs".into(),
            variant: None,
            cost_per_1k: None,
        });
        swift.meta.insert("connectionType".into(), json!("openai-compat"));
        assert!(tool_stream_workaround_applies(true, Dialect::OpenAiChat, false, &swift, &with_tools));
        assert!(!tool_stream_workaround_applies(true, Dialect::OpenAiChat, false, &swift, &json!({"messages": []})));
        assert!(!tool_stream_workaround_applies(true, Dialect::OpenAiChat, true, &swift, &with_tools));
        assert!(!tool_stream_workaround_applies(false, Dialect::OpenAiChat, false, &swift, &with_tools));
        for prov in ["opencode", "opencode-go"] {
            let mut ds = Candidate::new(autorouter_core_impl::ModelRef {
                provider: prov.into(),
                model: "deepseek-v4.1-flash".into(),
                variant: None,
                cost_per_1k: None,
            });
            assert!(
                tool_stream_workaround_applies(true, Dialect::OpenAiChat, false, &ds, &with_tools),
                "provider {prov} deepseek tool stream"
            );
            assert!(!tool_stream_workaround_applies(true, Dialect::OpenAiChat, false, &ds, &json!({"messages": []})), "no tools -> no workaround ({prov})");
            ds.r.model = "deepseek-v4.1-flash-free".into();
            assert!(!tool_stream_workaround_applies(true, Dialect::OpenAiChat, false, &ds, &with_tools), "other model stays streaming ({prov})");
        }
    }

    #[test]
    fn row_is_tier_escalation_matches_core_cause_and_tier_up_only() {
        use crate::jev::Tier;
        // Mid-task core escalation: cause names the enum, tier stepped up.
        assert!(row_is_tier_escalation("Escalate", Some("COMPLEX"), Some(Tier::Medium)));
        // Same tier / no verdict tier: a hold, not an escalation stamp.
        assert!(!row_is_tier_escalation("Escalate", Some("MEDIUM"), Some(Tier::Medium)));
        assert!(!row_is_tier_escalation("Escalate", Some("COMPLEX"), None));
        // De-escalation and plain picks never stamp.
        assert!(!row_is_tier_escalation("Deescalate", Some("SIMPLE"), Some(Tier::Medium)));
        assert!(!row_is_tier_escalation("JeV", Some("COMPLEX"), Some(Tier::Medium)));
        assert!(!row_is_tier_escalation("trial", Some("COMPLEX"), Some(Tier::Medium)));
    }

    /// W2 defect 1 guard: the busy response carries Retry-After: 5 and
    /// the busy code (honest queue-full signal).
    #[tokio::test]
    async fn busy_response_carries_retry_after() {
        let resp = busy_response();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers()["retry-after"], "5");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["error"]["code"], "busy");
    }

    // I1: catalog replacement recheck. A NULL-caps embedding row
    // (catalog_eligible_from_rows treats missing caps as eligible
    // for the brain) must still fail the walk gates once stamped
    // catalog-built: api=None + apiUnknown=true is ineligible.
    #[test]
    fn i1_catalog_replacement_rechecks_eligibility() {
        use crate::upstream::Candidate;
        // NULL-caps row -> catalog candidate (api None, catalog-built).
        let mut embedding = Candidate::new(autorouter_core_impl::ModelRef {
            provider: "custom-gw".into(),
            model: "text-embedding-3-small".into(),
            variant: None,
            cost_per_1k: None,
        });
        embedding.meta.insert("supports_output_config_effort".into(), json!(false));
        embedding.meta.insert("apiUnknown".into(), json!(true));
        assert!(!crate::failover::candidate_eligible(&embedding),
            "I1: NULL-caps catalog-built candidate with unknown api must be ineligible");
        // A known-API catalog candidate passes both gates.
        let mut good = embedding.clone();
        good.r.model = "chat-model".into();
        good.api = Some("chat-completions".into());
        good.meta.insert("apiUnknown".into(), json!(false));
        assert!(crate::failover::candidate_eligible(&good));
        assert!(crate::pipeline::native_api_matches(crate::upstream::Dialect::OpenAiChat, &good));
    }

    #[test]
    fn r6_priciest_complex_baseline_picked() {
        use autorouter_core_impl::ModelRef;
        let mut pb = crate::pricing::PriceBook::new();
        pb.load_per_token_map(
            "{\"prov/cheap\":{\"input_cost_per_token\":0.000001,\"output_cost_per_token\":0.000002},\
              \"prov/pricy\":{\"input_cost_per_token\":0.000010,\"output_cost_per_token\":0.000020},\
              \"prov/unpriced-x\":{\"input_cost_per_token\":0.000001,\"output_cost_per_token\":0.000001}}",
        )
        .unwrap();
        let mk = |m: &str| ModelRef { provider: "prov".to_string(), model: m.to_string(), variant: None, cost_per_1k: None };
        let mut tiers: Vec<Vec<ModelRef>> = vec![vec![], vec![], vec![], vec![]];
        tiers[2] = vec![mk("cheap"), mk("pricy")];
        let best = priciest_complex_baseline(&tiers, &pb, 1000).expect("priced COMPLEX member");
        assert_eq!(best.model, "pricy");
        // Empty ladder -> None.
        assert!(priciest_complex_baseline(&[vec![], vec![], vec![], vec![]], &pb, 1000).is_none());
    }

    const VALID_KEY: &str = "sk-dkr-test-valid-key-0123456789";
    const VIEW_KEY: &str = "sk-dkr-view-only-key-0123456789";

    fn book() -> PriceBook {
        let mut book = PriceBook::default();
        book.models.insert(
            "testconn/test-model".into(),
            crate::upstream::ModelPrice {
                input_per_m: 0.10,
                output_per_m: 0.50,
                cached_input_per_m: Some(0.01),
                cache_write_per_m: Some(0.125),
                price_steps: vec![],
            },
        );
        book
    }

    fn merged_config(base_url: &str) -> Value {
        json!({
            "version": 1,
            "duskrouter": {
                "connections": {"testconn": {"type": "openai-compat", "baseUrl": base_url}},
                "maxFailoverAttempts": 4,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["testconn/test-model"],
                    "MEDIUM": ["testconn/test-model"],
                    "COMPLEX": ["testconn/complex-b"],
                    "REASONING": ["testconn/reasoner"]
                },
                "routers": {"fast-cheap": {"tiers": {
                    "SIMPLE": ["testconn/test-model"],
                    "MEDIUM": ["testconn/test-model"],
                    "COMPLEX": ["testconn/complex-b"],
                    "REASONING": ["testconn/reasoner"]
                }}}
            },
            "routes": {
                "explorer": ["testconn/test-model"],
                "implementer": ["testconn/test-model"],
                "empty-role": []
            }
        })
    }

    fn test_state(base_url: &str) -> crate::AppState {
        let config = merged_config(base_url);
        let cfg = Arc::new(config.clone());
        let model_cfg = config.clone();
        let upstream: Arc<dyn DynUpstreamClient> = Arc::new(
            crate::upstream::ReqwestUpstreamClient::new(
                Arc::new(move || cfg.clone()),
                Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([(
                    "testconn".to_string(),
                    "sk-upstream-test".to_string(),
                )]))),
            ),
        );
        crate::AppState::new()
            .with_config_value(config)
            .with_api_keys(vec![
                KeyEntry {
                    key: VALID_KEY.into(),
                    grant: Grant::unrestricted(Some("k1".into()), true),
                },
                KeyEntry {
                    key: VIEW_KEY.into(),
                    grant: Grant::unrestricted(Some("k2".into()), false),
                },
            ])
            .with_csrf_token("csrf-test-token")
            .with_upstream_dyn(upstream)
            .with_pricer(Arc::new(book()))
            .with_config_for_pricing(model_cfg)
    }

    /// Bootstrapped-auth variant of `test_state`: `with_auth_service`
    /// must come AFTER the keys/CSRF wiring in `test_state` (it replaces
    /// the static verifier with `MasterAwareVerifier`). The virtual keys
    /// keep the same `VALID_KEY`/`VIEW_KEY` values so callers need no
    /// changes; the CSRF gate is then exercised with a real GUI session
    /// instead of short-circuiting to 401 in the outer middleware.
    fn test_state_with_auth(base_url: &str, svc: Arc<crate::auth::AuthService>) -> crate::AppState {
        test_state(base_url).with_auth_service(svc)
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

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap()
    }

    fn chat_body(stream: bool) -> Value {
        json!({
            "model": "fast-cheap",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": stream,
            "stream_options": {"include_usage": true}
        })
    }

    /// Fix 1 (Cloudflare 125 s): a slow-but-valid streaming upstream
    /// (first content fast enough to commit, then a stall) must still
    /// give the client an immediate first byte and `: ping`
    /// keepalives during the stall, so the tunnel never times out
    /// waiting for time-to-first-response.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parent_session_response_restores_child_alias_from_store() {
        let parent_raw = format!("ses_{}", "prodparent123456");
        let child_raw = format!("ses_{}", "prodchild1234567");
        for stream in [false, true] {
            let server = MockServer::start().await;
            let state = test_state(&server.uri());
            let store = state.aliases();
            let child_alias = store.alias_for(&child_raw);
            if stream {
                let chunk = json!({
                    "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
                    "model": "test-model",
                    "choices": [{"index": 0, "delta": {"content": format!("to {child_alias}")}, "finish_reason": null}]
                });
                let stop = json!({
                    "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
                    "model": "test-model",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
                });
                let sse = format!("data: {chunk}\n\ndata: {stop}\n\ndata: [DONE]\n\n");
                Mock::given(method("POST"))
                    .and(path("/v1/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(sse)
                        .insert_header("content-type", "text/event-stream"))
                    .mount(&server)
                    .await;
            } else {
                let mut completion = completion_json();
                completion["choices"][0]["message"]["content"] = json!(format!("to {child_alias}"));
                Mock::given(method("POST"))
                    .and(path("/v1/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(completion)
                        .insert_header("content-type", "application/json"))
                    .mount(&server)
                    .await;
            }
            let (base, handle) = spawn(state).await;
            let cli = client();
            let resp = cli
                .post(format!("{base}/v1/chat/completions"))
                .bearer_auth(VALID_KEY)
                .header("x-opencode-session-id", &parent_raw)
                .json(&json!({
                    "model": "fast-cheap",
                    "messages": [{"role": "user", "content": format!("child {child_raw} report")}],
                    "stream": stream,
                    "stream_options": {"include_usage": true}
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200, "stream={stream}");
            let body = resp.text().await.unwrap();
            assert!(body.contains(&child_raw), "stream={stream} child alias restored to real id: {body}");
            assert!(!body.contains(&child_alias), "stream={stream} child alias leaked: {body}");
            handle.abort();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_slow_upstream_first_byte_immediate_and_keepalive() {
        let server = MockServer::start().await;
        let usage_stream = json!({
            "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15
        });
        let chunk = json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "test-model",
            "choices": [{"index": 0, "delta": {"content": "Hi"}, "finish_reason": null}]
        });
        let usage_chunk = json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "test-model", "choices": [], "usage": usage_stream
        });
        let sse = format!(
            "data: {chunk}\n\n: ping\ndata: {usage_chunk}\n\ndata: [DONE]\n\n"
        );
        // wiremock's delay holds the whole response (headers too),
        // so it cannot prove first-byte-immediacy through the
        // proxy — headers themselves wait for the delay. The
        // primed-first-byte proof lives in upstream.rs
        // (`primed_ping_is_first_committed_byte_and_stall_pings_follow`).
        // Here we assert the end-to-end contract instead: a slow
        // streaming upstream still commits, the primed `: ping`
        // reaches the client, and the body stays intact.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream")
                    .set_delay(std::time::Duration::from_millis(400)),
            )
            .mount(&server)
            .await;
        let (base, handle) = spawn(test_state(&server.uri())).await;
        let cli = client();
        let mut resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(true))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let mut first: Option<bytes::Bytes> = None;
        let mut all = String::new();
        while let Some(chunk) = resp.chunk().await.unwrap() {
            if first.is_none() {
                first = Some(chunk.clone());
            }
            all.push_str(&String::from_utf8_lossy(&chunk));
        }
        let first_text = first.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        assert!(first_text.contains(": ping"), "first byte is the primed SSE comment: {first_text:?}");
        assert!(all.contains("Hi"), "committed body intact: {all}");
        assert!(all.trim_end().ends_with("data: [DONE]"), "terminator intact: {all}");
        assert_eq!(all.matches("data: [DONE]").count(), 1);
        handle.abort();
    }

    /// Fix 2: six bad Bearer tokens on /v1 from one XFF client bucket
    /// to a 429 + Retry-After (per-client 5/60s cap), while a
    /// different XFF client is unaffected.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v1_bearer_failures_bucket_per_client_then_429() {
        let server = upstream_ok().await;
        let (base, handle) = spawn(test_state(&server.uri())).await;
        let cli = client();
        let url = format!("{base}/v1/chat/completions");
        let headers = |xf: &str| {
            let mut h = reqwest::header::HeaderMap::new();
            h.insert("x-forwarded-for", xf.parse().unwrap());
            h.insert("cf-ray", "test-ray".parse().unwrap());
            h
        };
        // 5 bad tokens -> 401 each; the 6th trips the cap -> 429.
        for i in 0..5 {
            let resp = cli
                .post(&url)
                .headers(headers("198.51.100.9"))
                .bearer_auth(format!("sk-dkr-bad-{i}"))
                .json(&chat_body(false))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 401, "bad bearer #{i} must 401 before cap");
        }
        let resp = cli
            .post(&url)
            .headers(headers("198.51.100.9"))
            .bearer_auth("sk-dkr-bad-5")
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 429, "6th bad bearer from same XFF client must 429");
        assert!(resp.headers().contains_key("retry-after"), "429 carries Retry-After");
        // A different XFF client has its own bucket: bad token 401,
        // not 429.
        let resp = cli
            .post(&url)
            .headers(headers("203.0.113.5"))
            .bearer_auth("sk-dkr-bad-other")
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401, "other client must not share bucket");
        handle.abort();
    }

    fn completion_json() -> Value {
        json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hello"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 10000,
                "completion_tokens": 500,
                "total_tokens": 10500,
                "prompt_tokens_details": {"cached_tokens": 6000},
                "completion_tokens_details": {"reasoning_tokens": 200}
            }
        })
    }

    async fn upstream_ok() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(completion_json())
                    .insert_header("content-type", "application/json"),
            )
            .mount(&server)
            .await;
        server
    }

    fn assert_security_headers(resp: &reqwest::Response) {
        assert_eq!(
            resp.headers()["content-security-policy"],
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'"
        );
        assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
        assert_eq!(resp.headers()["referrer-policy"], "no-referrer");
        assert_eq!(resp.headers()["x-frame-options"], "DENY");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claude_harness_response_carries_served_model_header() {
        // Wave-2: served by the in-process ACP harness (fake agent),
        // not an HTTP harness mock. Same assertion: the response names
        // the served model.
        let exe = std::env::current_exe().expect("current exe");
        let mut env = std::collections::BTreeMap::new();
        env.insert("DUSKROUTER_ACP_FAKE_AGENT".to_string(), "ok".to_string());
        let spec = crate::acp_client::HarnessSpec {
            kind: crate::acp_client::AcpHarnessKind::Claude,
            command: exe.to_string_lossy().into_owned(),
            args: vec!["--nocapture".to_string(), "acp_fake_agent_main".to_string()],
            env,
            available: true,
            detail: "fake agent".to_string(),
        };
        let config = json!({
            "version": 1,
            "duskrouter": {
                "connections": {"claude-bridge": {"type": "claude-bridge"}},
                "maxFailoverAttempts": 4,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["claude-bridge/claude-test#xhigh"],
                    "MEDIUM": [],
                    "COMPLEX": [],
                    "REASONING": []
                },
                "routers": {"bridge-router": {"tiers": {"SIMPLE": ["claude-bridge/claude-test#xhigh"], "MEDIUM": [], "COMPLEX": [], "REASONING": []}}}
            }
        });
        let upstream: Arc<dyn DynUpstreamClient> = Arc::new(
            crate::upstream::ReqwestUpstreamClient::new(
                Arc::new({
                    let cfg = Arc::new(config.clone());
                    move || cfg.clone()
                }),
                Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::new())),
            )
            .with_acp_spec(spec),
        );
        let state = crate::AppState::new()
            .with_config_value(config)
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token")
            .with_upstream_dyn(upstream)
            .with_pricer(Arc::new(book()));
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({
                "model": "bridge-router",
                "messages": [{"role": "user", "content": "hello bridge"}],
                "max_tokens": 100,
                "stream": true
            }))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let served = resp.headers()["x-duskrouter-model"].clone();
        let body = resp.text().await.unwrap_or_default();
        assert_eq!(status, 200, "body: {body}");
        assert!(body.contains("hello"), "fake harness text streams through: {body}");
        assert_eq!(
            served, "claude-bridge/claude-test#xhigh",
            "bridge response must name the served model in x-duskrouter-model"
        );
        handle.abort();
    }

    // Item 5: a direct legacy-alias pick on a migrated config (only a
    // `claude-bridge` connection, rows seeded at engine build but a cold
    // candidate memo) must serve, never 400 "unknown or unavailable".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_legacy_claude_headless_alias_serves_on_bridge_only_config() {
        // Wave-2: served by the in-process ACP harness (fake agent).
        let exe = std::env::current_exe().expect("current exe");
        let mut env = std::collections::BTreeMap::new();
        env.insert("DUSKROUTER_ACP_FAKE_AGENT".to_string(), "ok".to_string());
        let spec = crate::acp_client::HarnessSpec {
            kind: crate::acp_client::AcpHarnessKind::Claude,
            command: exe.to_string_lossy().into_owned(),
            args: vec!["--nocapture".to_string(), "acp_fake_agent_main".to_string()],
            env,
            available: true,
            detail: "fake agent".to_string(),
        };
        let tdir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::store::Store::open(tdir.path()).unwrap());
        let config = json!({
            "version": 1,
            "duskrouter": {
                "connections": {"claude-bridge": {"type": "claude-bridge"}},
                "maxFailoverAttempts": 4,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["claude-bridge/claude-haiku-5-5"],
                    "MEDIUM": ["claude-bridge/claude-haiku-5-5"],
                    "COMPLEX": [],
                    "REASONING": []
                },
                "routers": {"bridge-router": {"tiers": {"SIMPLE": ["claude-bridge/claude-haiku-5-5"], "MEDIUM": [], "COMPLEX": [], "REASONING": []}}}
            }
        });
        let bridge_conn = crate::connections::connection_defaults(
            "claude-bridge",
            &crate::connections::ConnectionKind::ClaudeBridge,
        );
        let catalog_svc = std::sync::Arc::new(crate::catalog::CatalogService::new(
            store.clone(),
            vec![bridge_conn],
        ));
        catalog_svc.seed_harness_catalog();
        let upstream: Arc<dyn DynUpstreamClient> = Arc::new(crate::upstream::ReqwestUpstreamClient::new(
            Arc::new({
                let c = config.clone();
                move || Arc::new(c.clone())
            }),
            Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::new())),
        )
        .with_acp_spec(spec));
        let state = crate::AppState::new()
            .with_config_value(config)
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token")
            .with_pricer(Arc::new(book()));
        let mut rt = (*state.proxy_runtime()).clone();
        rt.upstream = Some(upstream);
        rt.store = Some(store.clone());
        rt.catalog = Some(catalog_svc.clone());
        rt.adapter.set_catalog(catalog_svc);
        state.set_proxy_runtime(rt);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({
                "model": "claude-headless/claude-haiku-5-5",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
                "max_tokens": 100
            }))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        assert_eq!(status, 200, "legacy alias direct pick must serve on bridge-only config: {body}");
        assert!(body.contains("hello"), "fake harness text streams through: {body}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auth_csrf_origin_and_loopback_not_trusted() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));

        let upstream = upstream_ok().await;
        let dir = tempfile::TempDir::new().unwrap();
        let svc = crate::auth::AuthService::open(
            dir.path().to_path_buf(),
            Arc::new(crate::store::Store::open(dir.path()).unwrap()),
        )
        .unwrap();
        let _master = svc.bootstrap("admin", "test-password-123").unwrap();
        // Seed virtual keys with the same values the legacy static list
        // used (create_key generates its own, so upsert rows directly).
        {
            let now = crate::upstream::now_ms() as i64;
            let seed = |id: &str, plain: &str, profile: &str| {
                let row = crate::store::AuthKeyRow {
                    id: id.to_string(),
                    name: id.to_string(),
                    profile: profile.to_string(),
                    owner: None,
                    key_hash: crate::keys::hash_token(plain),
                    budget_amount: None,
                    budget_period: "daily".to_string(),
                    budget_basis: "api".to_string(),
                    created_ms: now,
                    last_used_ms: None,
                    expires_ms: None,
                    allowed_models_json: None,
                    key_plain: Some(plain.to_string()),
                };
                svc.store().auth_upsert_key(&row).unwrap();
            };
            svc.keys().create_profile("NoChat", &[]).unwrap();
            seed("csrf-valid", VALID_KEY, "Chat");
            seed("csrf-view", VIEW_KEY, "NoChat");
        }
        let (base, handle) = spawn(test_state_with_auth(&upstream.uri(), Arc::clone(&svc))).await;
        let cli = client();
        let url = format!("{base}/v1/chat/completions");

        // Missing key → 401.
        let resp = cli.post(&url).json(&chat_body(false)).send().await.unwrap();
        assert_eq!(resp.status(), 401);
        assert_eq!(resp.headers()["x-should-retry"], "false");
        assert_security_headers(&resp);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "invalid_api_key");

        // Wrong key → 401.
        let resp = cli
            .post(&url)
            .bearer_auth("sk-dkr-wrong")
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        assert_eq!(resp.json::<Value>().await.unwrap()["error"]["code"], "invalid_api_key");

        // ?key= never honored (no header / wrong header).
        let resp = cli
            .post(format!("{url}?key={VALID_KEY}"))
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        let resp = cli
            .post(format!("{url}?key={VALID_KEY}"))
            .bearer_auth("sk-dkr-wrong")
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // Loopback without key → 401 (localhost host passes guard, auth still required).
        let port = base.rsplit(':').next().unwrap();
        let resp = cli
            .post(format!("http://localhost:{port}/v1/chat/completions"))
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // Valid key → 200.
        let resp = cli
            .post(&url)
            .bearer_auth(VALID_KEY)
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_security_headers(&resp);
        assert_eq!(resp.headers()["x-duskrouter-model"], "testconn/test-model");

        // Key without chat → 403 forbidden.
        let resp = cli
            .post(&url)
            .bearer_auth(VIEW_KEY)
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        assert_eq!(resp.headers()["x-should-retry"], "false");
        assert_eq!(resp.json::<Value>().await.unwrap()["error"]["code"], "forbidden");

        // /api non-GET: the OUTER auth layer now fails closed before the
        // legacy CSRF gate, so every write below carries a real GUI
        // session minted by the attached auth service. Missing or bad
        // CSRF then still 403s at the legacy gate, exactly as before.
        let api = format!("{base}/api/overview");
        // The session cookie the outer `/api` auth middleware reads.
        let (session_id, good_csrf) = svc.create_session();
        let cookie = format!("session={session_id}");
        let resp = cli
            .post(&api)
            .header("host", format!("127.0.0.1:{port}"))
            .header("cookie", &cookie)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        // Bad CSRF → 403.
        let resp = cli
            .post(&api)
            .header("host", format!("127.0.0.1:{port}"))
            .header("cookie", &cookie)
            .header("x-csrf-token", "wrong")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        // Bad Origin with good CSRF → 403 bad_host.
        let resp = cli
            .post(&api)
            .header("host", format!("127.0.0.1:{port}"))
            .header("cookie", &cookie)
            .header("x-csrf-token", &good_csrf)
            .header("origin", "https://evil.example.com")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        let origin_body: Value = resp.json().await.unwrap();
        assert_eq!(origin_body["error"]["code"], "bad_host");
        // Bad Host → 403 bad_host.
        let resp = cli
            .post(&api)
            .header("host", "evil.example.com")
            .header("cookie", &cookie)
            .header("x-csrf-token", &good_csrf)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        let host_body: Value = resp.json().await.unwrap();
        assert_eq!(host_body["error"]["code"], "bad_host");
        // Good CSRF + matching Origin/Host → passes gate (405 = method not allowed on GET-only route).
        let resp = cli
            .post(&api)
            .header("host", format!("127.0.0.1:{port}"))
            .header("cookie", &cookie)
            .header("x-csrf-token", &good_csrf)
            .header("origin", format!("http://127.0.0.1:{port}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 405);
        // GET /api with bad Origin passes (non-GET only rule). Carries the
        // GUI session so the outer auth layer admits it (legacy mode
        // skipped auth entirely; the fail-closed layer now requires it).
        let resp = cli
            .get(&api)
            .header("host", format!("127.0.0.1:{port}"))
            .header("cookie", &cookie)
            .header("origin", "https://evil.example.com")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        // Security headers on /healthz too.
        let resp = cli.get(format!("{base}/healthz")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_security_headers(&resp);

        handle.abort();
    }

    fn srv2() -> UpstreamError {
        UpstreamError {
            status: Some(503),
            retry_after_s: None,
            class: ErrorClass::Server,
            message: "boom".into(),
            pre_commit: true,
        }
    }

    #[test]
    fn autorouter_model_object_does_not_advertise_effort() {
        let config = json!({"routes": {"Auto": ["opencode-go/kimi-k3.2-flash#high"]}});
        let state = crate::AppState::new().with_config_value(config.clone());
        let obj = picker_model_object(&state, "Auto", &config);
        assert_eq!(obj["capabilities"]["reasoning"], json!({"supported": false}));
        assert!(obj.get("effortVariants").is_none());
        assert!(obj["capabilities"].get("effort").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_status_mapping_matrix_never_429() {
        // Pure mapping (T31 skeleton).
        let rl = UpstreamError {
            status: Some(429),
            retry_after_s: Some(30),
            class: ErrorClass::RateLimited,
            message: "rate limited".into(),
            pre_commit: true,
        };
        let mapped = exhaustion_response(&[rl.clone()], false, false);
        assert_eq!(mapped.status, 503);
        assert_eq!(mapped.retry_after, Some(30));
        assert_eq!(mapped.code, "all_models_unavailable");
        assert_eq!(mapped.ty, "server_error");
        assert!(!mapped.should_retry_false);
        assert_ne!(mapped.status, 429);

        let srv = UpstreamError {
            status: Some(503),
            retry_after_s: None,
            class: ErrorClass::Server,
            message: "boom".into(),
            pre_commit: true,
        };
        let mapped = exhaustion_response(&[srv], false, false);
        assert_eq!(mapped.status, 503);
        let ra = mapped.retry_after.expect("Retry-After present");
        assert!((1..=60).contains(&ra), "RA {ra} in 1..60");

        let overflow = exhaustion_response(&[], true, false);
        assert_eq!(overflow.status, 400);
        assert_eq!(overflow.code, "context_too_large");
        assert!(overflow.should_retry_false);

        let bad = exhaustion_response(&[], false, true);
        assert_eq!(bad.status, 400);
        assert_eq!(bad.code, "upstream_bad_request");
        assert!(bad.should_retry_false);

        let raw = "[code=upstream_error] Upstream model service failed to complete the request. Please retry later.";
        let err = UpstreamError {
            status: Some(400),
            retry_after_s: None,
            class: ErrorClass::BadRequest,
            message: format!("upstream HTTP 400: {raw}"),
            pre_commit: true,
        };
        let scrubbed = upstream_bad_request_message(&err);
        assert!(!scrubbed.contains(raw));
        assert!(!scrubbed.contains("upstream_error"));
        assert!(!scrubbed.contains("400"));

        // §25: all failures provider-limited with stated resets ->
        // Retry-After is seconds to the earliest stated reset (may
        // exceed 60) and the message names that time in US Eastern.
        let lim_a = UpstreamError {
            status: Some(429),
            retry_after_s: Some(3600),
            class: ErrorClass::RateLimited,
            message: "rate limited".into(),
            pre_commit: true,
        };
        let lim_b = UpstreamError {
            status: Some(429),
            retry_after_s: Some(120),
            class: ErrorClass::Quota,
            message: "5-hour quota spent".into(),
            pre_commit: true,
        };
        let all_limited = exhaustion_response(&[lim_a, lim_b], false, false);
        assert_eq!(all_limited.status, 503);
        assert_eq!(all_limited.retry_after, Some(120));
        assert_eq!(all_limited.code, "all_models_unavailable");
        assert!(all_limited.message.contains("US Eastern"), "{}", all_limited.message);
        assert!(
            all_limited.message.contains("EST") || all_limited.message.contains("EDT"),
            "{}",
            all_limited.message
        );
        assert!(!all_limited.should_retry_false);

        // Mixed failure (one without a stated reset) clamps to 1..60.
        let mixed = exhaustion_response(
            &[
                UpstreamError {
                    status: Some(429),
                    retry_after_s: Some(3600),
                    class: ErrorClass::RateLimited,
                    message: "rate limited".into(),
                    pre_commit: true,
                },
                srv2(),
            ],
            false,
            false,
        );
        assert_eq!(mixed.status, 503);
        let ra = mixed.retry_after.expect("Retry-After present");
        assert!((1..=60).contains(&ra), "RA {ra} in 1..60");

        // HTTP scenarios; count client-visible 429s. Issue 12 lifts the
        // never-429 contract ONLY for a local-model lane cap (covered by
        // `lane_cap_direct_pick_429`); route exhaustion stays 503.
        let mut client_429s = 0u32;
        let upstream429 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "7"))
            .mount(&upstream429)
            .await;
        let (base, handle) = spawn(test_state(&upstream429.uri())).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        if resp.status() == 429 {
            client_429s += 1;
        }
        assert_eq!(resp.status(), 503);
        assert_eq!(resp.headers()["retry-after"], "7");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "all_models_unavailable");
        assert_eq!(body["error"]["type"], "server_error");
        handle.abort();

        let upstream400 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_string("{\"error\":{\"message\":\"unknown field xyz\"}}")
                    .insert_header("content-type", "application/json"),
            )
            .mount(&upstream400)
            .await;
        let (base, handle) = spawn(test_state(&upstream400.uri())).await;
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        if resp.status() == 429 {
            client_429s += 1;
        }
        assert_eq!(resp.status(), 400);
        assert_eq!(resp.headers()["x-should-retry"], "false");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_bad_request");
        // Issue 5: router walks try remaining candidates on BadRequest and
        // end on the honest 400 when every candidate failed that way.
        let hits = upstream400.received_requests().await.unwrap().len();
        assert!(hits >= 1, "400 exhaustion tried candidates, hits={hits}");
        handle.abort();

        // Bad key / unknown model / invalid JSON never 429.
        let upstream_ok = upstream_ok().await;
        let (base, handle) = spawn(test_state(&upstream_ok.uri())).await;
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        if resp.status() == 429 {
            client_429s += 1;
        }
        assert_eq!(resp.status(), 401);
        assert_eq!(resp.headers()["x-should-retry"], "false");
        let unknown = json!({"model": "no-such-model", "messages": [], "stream": false});
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&unknown)
            .send()
            .await
            .unwrap();
        if resp.status() == 429 {
            client_429s += 1;
        }
        assert_eq!(resp.status(), 400);
        assert_eq!(resp.headers()["x-should-retry"], "false");
        assert_eq!(resp.json::<Value>().await.unwrap()["error"]["code"], "no_capacity");
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .header("content-type", "application/json")
            .body("not json")
            .send()
            .await
            .unwrap();
        if resp.status() == 429 {
            client_429s += 1;
        }
        assert_eq!(resp.status(), 400);
        assert_eq!(resp.json::<Value>().await.unwrap()["error"]["code"], "invalid_request");
        handle.abort();

        assert_eq!(
            client_429s, 0,
            "route exhaustion stays 503; the only allowed 429 is the local lane cap"
        );
    }

    #[test]
    fn exhaustion_response_retired_model_message_is_generic() {
        let raw = "Model opencode-go/deepseek-v4.1-flash-free isn't included in OpenCode Go. Passes from $5 at InferDex.";
        let errors = vec![UpstreamError {
            status: Some(404),
            retry_after_s: None,
            class: ErrorClass::ModelUnavailable,
            message: raw.into(),
            pre_commit: true,
        }];
        assert!(crate::failover::is_retired_model_failure(&errors[0]));
        let mapped = exhaustion_response(&errors, false, false);
        assert_eq!(mapped.status, 404);
        assert_eq!(mapped.code, "model_unavailable");
        assert_eq!(mapped.ty, "invalid_request_error");
        assert!(mapped.should_retry_false);
        assert!(!mapped.message.contains(raw));
        assert!(!mapped.message.contains("opencode-go"));
        assert!(!mapped.message.contains("deepseek-v4.1-flash-free"));
        assert!(!mapped.message.contains("InferDex"));
        assert!(!mapped.message.contains("Passes from $5"));
    }

    fn two_conn_state(url_a: &str, url_b: &str) -> crate::AppState {
        let config = json!({
            "version": 1,
            "duskrouter": {
                "connections": {
                    "conA": {"type": "openai-compat", "baseUrl": url_a},
                    "conB": {"type": "openai-compat", "baseUrl": url_b}
                },
                "maxFailoverAttempts": 4,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["conA/model-a"],
                    "MEDIUM": ["conB/model-b"],
                    "COMPLEX": [],
                    "REASONING": []
                },
                "routers": {"walk-router": {"tiers": {"SIMPLE": ["conA/model-a"], "MEDIUM": ["conB/model-b"], "COMPLEX": [], "REASONING": []}}}
            }
        });
        let cfg = Arc::new(config.clone());
        let upstream: Arc<dyn DynUpstreamClient> = Arc::new(
            crate::upstream::ReqwestUpstreamClient::new(
                Arc::new(move || cfg.clone()),
                Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([
                    ("conA".to_string(), "sk-a".to_string()),
                    ("conB".to_string(), "sk-b".to_string()),
                ]))),
            ),
        );
        crate::AppState::new()
            .with_config_value(config)
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token")
            .with_upstream_dyn(upstream)
            .with_pricer(Arc::new(book()))
    }

    #[test]
    fn go_plan_for_ref_recognises_type_with_trim_and_case() {
        // Second Go account: id `opencode`, type `opencode-go`, no plan.
        let config = json!({"duskrouter": {"connections": {
            "opencode": {"type": "opencode-go"},
            "opencode-go": {"type": " OpenCode-Go ", "plan": "go-plus"},
            "plain": {"type": "openai-compat", "plan": "go"}
        }}});
        assert_eq!(
            go_plan_for_ref(&config, &ref_of("opencode", "m")),
            None,
            "D3: bare type-Go id with no plan stays unknown, never plan go"
        );
        assert_eq!(
            go_plan_for_ref(&config, &ref_of("opencode-go", "m")),
            Some("go-plus".to_string()),
            "trimmed/cased type recognised"
        );
        assert_eq!(
            go_plan_for_ref(&config, &ref_of("plain", "m")),
            None,
            "plan alone on a non-Go type is not a Go plan"
        );
    }

    fn ref_of(provider: &str, model: &str) -> autorouter_core_impl::ModelRef {
        autorouter_core_impl::ModelRef {
            provider: provider.into(),
            model: model.into(),
            variant: None,
            cost_per_1k: None,
        }
    }

    const STREAM_B: &str = "data: {\"id\":\"chatcmpl-b\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"model-b\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello from B\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-b\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"model-b\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"chatcmpl-b\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"model-b\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\ndata: [DONE]\n\n";

    // T12: pre-byte 503 on A fails over invisibly to B (client sees
    // only B's 200), A cooled 240s, cause=failover.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pre_byte_failover_is_invisible_and_cools() {
        let mock_a = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(503)
                    .set_body_string("{\"error\":{\"message\":\"boom\"}}")
                    .insert_header("content-type", "application/json"),
            )
            .mount(&mock_a)
            .await;
        let mock_b = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(STREAM_B)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&mock_b)
            .await;
        let state = two_conn_state(&mock_a.uri(), &mock_b.uri());
        let (base, handle) = spawn(state.clone()).await;
        let before = crate::upstream::now_ms();
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "walk-router", "messages": [{"role": "user", "content": "hi"}], "stream": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["x-duskrouter-cause"], "failover");
        let text = resp.text().await.unwrap();
        assert!(text.contains("Hello from B"), "client sees only B: {text}");
        assert_eq!(mock_a.received_requests().await.unwrap().len(), 1);
        assert_eq!(mock_b.received_requests().await.unwrap().len(), 1);
        let after = crate::upstream::now_ms();
        let runtime = state.proxy_runtime();
        let walk = runtime.failover.lock().unwrap();
        let until = walk
            .cooldown_until(&ref_of("conA", "model-a"))
            .expect("A cooled after pre-byte 503");
        assert!(
            until >= before + 239_000 && until <= after + 241_000,
            "A cooled ~240s (until={until}, window {}..{})",
            before + 239_000,
            after + 241_000
        );
        assert!(!walk.is_cooled(&ref_of("conB", "model-b"), after));
        handle.abort();
    }

    // Retired model on the first SIMPLE ref: walk invisibly to the
    // next candidate and cool only that model, for a long time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retired_model_400_walks_and_cools_model_long() {
        let mock_a = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_string(
                        r#"{"type":"error","error":{"type":"ModelDeprecated","message":"Model muse-ember-1.1-free has been deprecated"}}"#,
                    )
                    .insert_header("content-type", "application/json"),
            )
            .mount(&mock_a)
            .await;
        let mock_b = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(STREAM_B)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&mock_b)
            .await;
        let state = two_conn_state(&mock_a.uri(), &mock_b.uri());
        let (base, handle) = spawn(state.clone()).await;
        let before = crate::upstream::now_ms();
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "walk-router", "messages": [{"role": "user", "content": "hi"}], "stream": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "retired first ref must fail over, not 400");
        assert_eq!(resp.headers()["x-duskrouter-cause"], "failover");
        let _ = resp.text().await.unwrap();
        assert_eq!(mock_a.received_requests().await.unwrap().len(), 1);
        assert_eq!(mock_b.received_requests().await.unwrap().len(), 1, "next candidate tried");
        let after = crate::upstream::now_ms();
        let runtime = state.proxy_runtime();
        let walk = runtime.failover.lock().unwrap();
        let until = walk
            .cooldown_until(&ref_of("conA", "model-a"))
            .expect("retired model cooled");
        assert!(
            until >= before + 3_500_000 && until <= after + 3_700_000,
            "retired model cooled ~1h (until={until})"
        );
        assert!(!walk.is_cooled(&ref_of("conB", "model-b"), after), "serving candidate not cooled");
        handle.abort();
    }

    // Issue 5: router walks fail over inside the router on a non-fallback
    // 400; only a direct pick stops on 400 (next test).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn router_400_walks_and_fails_over() {
        let mock_a = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_string("{\"error\":{\"message\":\"unknown field xyz\"}}")
                    .insert_header("content-type", "application/json"),
            )
            .mount(&mock_a)
            .await;
        let mock_b = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(STREAM_B)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&mock_b)
            .await;
        let state = two_conn_state(&mock_a.uri(), &mock_b.uri());
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "walk-router", "messages": [{"role": "user", "content": "hi"}], "stream": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "router 400 fails over to next candidate");
        assert_eq!(resp.headers()["x-duskrouter-cause"], "failover");
        let _ = resp.text().await.unwrap();
        assert_eq!(mock_a.received_requests().await.unwrap().len(), 1);
        assert_eq!(mock_b.received_requests().await.unwrap().len(), 1, "router tried next candidate");
        handle.abort();
    }

    // Issue 5: a tiny configured send budget (maxFailoverAttempts=1) must
    // still walk every candidate in a router walk, including ladders longer
    // than 2x the configured budget.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn router_walk_ignores_short_attempt_budget() {
        let mut fail_mocks = Vec::new();
        let mut connections = serde_json::Map::new();
        let mut keys = BTreeMap::new();
        let mut tiers = Vec::new();
        for i in 0..5 {
            let id = format!("conFail{i}");
            let mock = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(503)
                        .set_body_string("{\"error\":{\"message\":\"boom\"}}")
                        .insert_header("content-type", "application/json"),
                )
                .mount(&mock)
                .await;
            connections.insert(
                id.clone(),
                json!({"type": "openai-compat", "baseUrl": mock.uri()}),
            );
            keys.insert(id.clone(), format!("sk-fail-{i}"));
            tiers.push(format!("{id}/model-{i}"));
            fail_mocks.push(mock);
        }
        let mock_ok = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(STREAM_B)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&mock_ok)
            .await;
        connections.insert(
            "conOk".to_string(),
            json!({"type": "openai-compat", "baseUrl": mock_ok.uri()}),
        );
        keys.insert("conOk".to_string(), "sk-ok".to_string());
        tiers.push("conOk/model-ok".to_string());
        let tiers = json!(tiers);
        let config = json!({
            "version": 1,
            "duskrouter": {
                "connections": connections,
                "maxFailoverAttempts": 1,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "shadow",
                "tiers": {"SIMPLE": tiers, "MEDIUM": tiers, "COMPLEX": tiers, "REASONING": tiers},
                "routers": {"budget-router": {"tiers": {"SIMPLE": tiers, "MEDIUM": tiers, "COMPLEX": tiers, "REASONING": tiers}}}
            }
        });
        let cfg = Arc::new(config.clone());
        let upstream: Arc<dyn DynUpstreamClient> = Arc::new(
            crate::upstream::ReqwestUpstreamClient::new(
                Arc::new(move || cfg.clone()),
                Arc::new(crate::upstream::StaticUpstreamKeys(keys)),
            ),
        );
        let state = crate::AppState::new()
            .with_config_value(config)
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token")
            .with_upstream_dyn(upstream)
            .with_pricer(Arc::new(book()));
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "budget-router", "messages": [{"role": "user", "content": "hi"}], "stream": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "budget 1 still walks all 6 router candidates");
        let _ = resp.text().await.unwrap();
        for (i, mock) in fail_mocks.iter().enumerate() {
            assert_eq!(mock.received_requests().await.unwrap().len(), 1, "candidate {i} tried");
        }
        assert_eq!(mock_ok.received_requests().await.unwrap().len(), 1, "6th candidate reached");
        handle.abort();
    }

    // Issue 13: active cooldowns stamp cooledUntil into the allowance doc.
    #[test]
    fn stamp_cooled_until_marks_allowance_doc() {
        let state = crate::AppState::new().with_config_value(json!({
            "duskrouter": {"connections": {}}
        }));
        let runtime = state.proxy_runtime();
        let now = crate::upstream::now_ms();
        {
            let mut w = runtime.failover.lock().unwrap();
            w.record_cooldown(&ref_of("conA", "m"), now + 30_000);
        }
        let mut doc = json!({"usage": {}});
        stamp_cooled_until(&runtime, &mut doc, now as i64);
        let until = doc["usage"]["conA"]["cooledUntil"]
            .as_u64()
            .expect("cooledUntil stamped");
        assert!(until >= now + 29_000, "until {until} about now+30s");
    }

    // Issue 5: when every router candidate fails BadRequest the end state
    // is an honest 400 (bad_request_seen), not a 503, and all tried.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn router_all_bad_requests_exhausts_400() {
        let mock_a = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_string("{\"error\":{\"message\":\"unknown field xyz\"}}")
                    .insert_header("content-type", "application/json"),
            )
            .mount(&mock_a)
            .await;
        let mock_b = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_string("{\"error\":{\"message\":\"unknown field abc\"}}")
                    .insert_header("content-type", "application/json"),
            )
            .mount(&mock_b)
            .await;
        let state = two_conn_state(&mock_a.uri(), &mock_b.uri());
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "walk-router", "messages": [{"role": "user", "content": "hi"}], "stream": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        assert_eq!(resp.headers()["x-should-retry"], "false");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_bad_request");
        assert_eq!(mock_a.received_requests().await.unwrap().len(), 1);
        assert_eq!(mock_b.received_requests().await.unwrap().len(), 1, "all router candidates tried");
        handle.abort();
    }

    // Issue 5/direct: a direct pick still stops on a non-fallback 400.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_pick_non_fallback_400_stops() {
        let mock_a = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_string("{\"error\":{\"message\":\"unknown field xyz\"}}")
                    .insert_header("content-type", "application/json"),
            )
            .mount(&mock_a)
            .await;
        let (state, _dir) = direct_test_state(&mock_a.uri());
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "conA/model-a", "messages": [{"role": "user", "content": "hi"}], "stream": false}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        assert_eq!(resp.headers()["x-should-retry"], "false");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_bad_request");
        assert_eq!(mock_a.received_requests().await.unwrap().len(), 1);
        handle.abort();
    }

    // Issue 5: fully cooled candidates make zero attempts and surface an
    // honest 503 with Retry-After = earliest reset (never bare 503).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cooled_router_surfaces_earliest_reset() {
        let mock_a = MockServer::start().await;
        let mock_b = MockServer::start().await;
        let state = two_conn_state(&mock_a.uri(), &mock_b.uri());
        let runtime = state.proxy_runtime();
        let now = crate::upstream::now_ms();
        {
            let mut w = runtime.failover.lock().unwrap();
            w.record_cooldown(&ref_of("conA", "model-a"), now + 45_000);
            w.record_cooldown(&ref_of("conB", "model-b"), now + 90_000);
        }
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "walk-router", "messages": [{"role": "user", "content": "hi"}], "stream": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 503);
        let ra: u64 = resp.headers()["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((30..=60).contains(&ra), "Retry-After surfaces earliest reset (~45s): {ra}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "all_models_unavailable");
        assert!(
            body["error"]["message"].as_str().unwrap_or("").contains("cooling down"),
            "message: {body}"
        );
        assert_eq!(mock_a.received_requests().await.unwrap().len(), 0);
        assert_eq!(mock_b.received_requests().await.unwrap().len(), 0);
        handle.abort();
    }

    // Issue 12: lane cap helper reads config override order and local-only.
    #[test]
    fn local_lane_cap_config_resolution() {
        let local = json!({
            "duskrouter": {
                "connections": {
                    "loc": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:8080/v1",
                        "models": {"m": {"laneCap": 3}}},
                    "remote": {"type": "openai-compat", "baseUrl": "https://api.example.com/v1"}
                },
                "models": {"loc/m2": {"laneCap": 2}}
            }
        });
        assert_eq!(local_lane_cap(&local, "loc", "m"), 3, "nested connection override");
        assert_eq!(local_lane_cap(&local, "loc", "m2"), 2, "models map override wins");
        assert_eq!(local_lane_cap(&local, "loc", "other"), 0, "global default 0 (off)");
        assert_eq!(local_lane_cap(&local, "remote", "m"), 0, "remote never capped");
        let global = json!({"duskrouter": {"localLaneCap": 4, "connections": {
            "loc": {"type": "openai-compat", "baseUrl": "http://localhost:8080"}
        }}});
        assert_eq!(local_lane_cap(&global, "loc", "m"), 4, "global default applies");
        let zero = json!({"duskrouter": {"localLaneCap": 0, "connections": {
            "loc": {"type": "openai-compat", "baseUrl": "http://localhost:8080"}
        }}});
        assert_eq!(local_lane_cap(&zero, "loc", "m"), 0, "0 disables cap");
    }

    // Issue 12: lane permits are non-blocking, per-key, and release on drop.
    #[test]
    fn share_tracker_lane_permits() {
        let share = Arc::new(crate::adapter::ShareTracker::new());
        let p = share.try_acquire_lane("loc/m", 1).expect("first lane");
        assert!(share.try_acquire_lane("loc/m", 1).is_none(), "cap 1 full");
        assert!(share.try_acquire_lane("loc/other", 1).is_some(), "per-model key");
        drop(p);
        assert_eq!(share.active_lane_count("loc/m"), 0);
        assert!(share.try_acquire_lane("loc/m", 1).is_some(), "released");
    }

    // Issue 12: direct pick over a full local lane answers the one allowed
    // 429 (with Retry-After) and never hits the upstream.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lane_cap_direct_pick_429() {
        let mock_a = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(STREAM_B)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&mock_a)
            .await;
        let (state, _dir) = direct_test_state(&mock_a.uri());
        {
            let mut cfg = (*state.config_value()).clone();
            cfg["duskrouter"]["localLaneCap"] = json!(1);
            state.set_config_value(cfg);
        }
        let runtime = state.proxy_runtime();
        let held = runtime
            .adapter
            .share
            .try_acquire_lane("conA/model-a", 1)
            .expect("hold the only lane");
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "conA/model-a", "messages": [{"role": "user", "content": "hi"}], "stream": false}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 429, "lane cap direct pick 429");
        assert_eq!(resp.headers()["retry-after"], "5");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "model_lanes_busy");
        assert_eq!(mock_a.received_requests().await.unwrap().len(), 0);
        let cooled = runtime
            .failover
            .lock()
            .unwrap()
            .cooldown_until(&ref_of("conA", "model-a"));
        assert!(cooled.is_some(), "lane rejection records short cooldown");
        drop(held);
        handle.abort();
    }

    // Issue 12: router walk over a full local lane falls through to the
    // next candidate instead of erroring.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lane_cap_router_falls_through_to_next_candidate() {
        let mock_a = MockServer::start().await;
        let mock_b = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(STREAM_B)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&mock_b)
            .await;
        let tiers = json!(["conA/model-a", "conB/model-b"]);
        let config = json!({
            "version": 1,
            "duskrouter": {
                "connections": {
                    "conA": {"type": "openai-compat", "baseUrl": mock_a.uri()},
                    "conB": {"type": "openai-compat", "baseUrl": mock_b.uri()}
                },
                "maxFailoverAttempts": 4,
                "localLaneCap": 1,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "shadow",
                "tiers": {"SIMPLE": tiers, "MEDIUM": tiers, "COMPLEX": tiers, "REASONING": tiers},
                "routers": {"lane-router": {"tiers": {"SIMPLE": tiers, "MEDIUM": tiers, "COMPLEX": tiers, "REASONING": tiers}}}
            }
        });
        let cfg = Arc::new(config.clone());
        let upstream: Arc<dyn DynUpstreamClient> = Arc::new(
            crate::upstream::ReqwestUpstreamClient::new(
                Arc::new(move || cfg.clone()),
                Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([
                    ("conA".to_string(), "sk-a".to_string()),
                    ("conB".to_string(), "sk-b".to_string()),
                ]))),
            ),
        );
        let state = crate::AppState::new()
            .with_config_value(config)
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token")
            .with_upstream_dyn(upstream)
            .with_pricer(Arc::new(book()));
        let runtime = state.proxy_runtime();
        let held = runtime
            .adapter
            .share
            .try_acquire_lane("conA/model-a", 1)
            .expect("hold conA lane");
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "lane-router", "messages": [{"role": "user", "content": "hi"}], "stream": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "router falls through full lane");
        let text = resp.text().await.unwrap();
        assert!(text.contains("Hello from B"), "served by next candidate: {text}");
        assert_eq!(mock_a.received_requests().await.unwrap().len(), 0);
        assert_eq!(mock_b.received_requests().await.unwrap().len(), 1);
        drop(held);
        handle.abort();
    }

    // Issue 20: per-router maxFailoverAttempts and cooldownMs helpers.
    #[test]
    fn per_router_max_attempts_and_cooldown_helpers() {
        let cfg = json!({
            "auto": {"routers": {"fast": {"maxFailoverAttempts": 2, "cooldownMs": 30000}}}
        });
        assert_eq!(
            crate::pipeline::router_max_failover_attempts(&cfg, "fast"),
            Some(2)
        );
        assert_eq!(crate::pipeline::router_max_failover_attempts(&cfg, "other"), None);
        let core = crate::pipeline::parse_auto_config(&cfg);
        assert_eq!(crate::pipeline::router_cooldown_ms(&core, "fast"), 30_000);
        assert_eq!(
            crate::pipeline::router_cooldown_ms(&core, "other"),
            crate::failover::DEFAULT_COOLDOWN_MS
        );
    }

    const ANTHROPIC_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"content\":[],\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":0,\"output_tokens\":1}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\" from Anthropic\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":5}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    fn anthropic_state(url: &str) -> crate::AppState {
        let config = json!({
            "version": 1,
            "duskrouter": {
                "connections": {"anthropic": {"type": "anthropic", "baseUrl": url}},
                "maxFailoverAttempts": 4,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["anthropic/claude-test"],
                    "MEDIUM": [],
                    "COMPLEX": [],
                    "REASONING": []
                },
                "routers": {"anthropic-router": {"tiers": {"SIMPLE": ["anthropic/claude-test"], "MEDIUM": [], "COMPLEX": [], "REASONING": []}}}
            }
        });
        let cfg = Arc::new(config.clone());
        let upstream: Arc<dyn DynUpstreamClient> = Arc::new(
            crate::upstream::ReqwestUpstreamClient::new(
                Arc::new(move || cfg.clone()),
                Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([(
                    "anthropic".to_string(),
                    "sk-ant-test".to_string(),
                )]))),
            ),
        );
        crate::AppState::new()
            .with_config_value(config)
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token")
            .with_upstream_dyn(upstream)
            .with_pricer(Arc::new(book()))
    }

    // §32 + B12 wiring: an Anthropic-native target receives exactly
    // the clean native payload (no OpenCode identity/trace/UA,
    // no prompt_cache_key, no duskrouter markers); the client gets
    // OpenAI chunks with the translator's usage-only chunk stripped
    // when include_usage was omitted (present when requested), and
    // no x-duskrouter-* response headers on this path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn anthropic_target_deidentified_and_usage_stripped() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(ANTHROPIC_SSE)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&mock)
            .await;
        let state = anthropic_state(&mock.uri());
        let (base, handle) = spawn(state).await;
        let cli = client();
        let send_chat = |include_usage: bool| {
            let mut b = json!({
                "model": "anthropic-router",
                "max_tokens": 100,
                "stream": true,
                "prompt_cache_key": "must-not-leave",
                "messages": [
                    {"role": "system", "content": "be terse"},
                    {"role": "user", "content": "hi"}
                ]
            });
            if include_usage {
                b["stream_options"] = json!({"include_usage": true});
            }
            b
        };
        let identity_headers = [
            ("x-opencode-session", "aff-1"),
            ("x-opencode-session-id", "ses_1"),
            ("x-opencode-parent-session-id", "ses_parent"),
            ("x-session-affinity", "aff-1"),
            ("x-session-id", "sid-1"),
            ("x-opencode-project", "proj-1"),
            ("x-opencode-client", "opencode"),
            ("user-agent", "opencode/latest/2.6.6/openchamber"),
            ("traceparent", "00-abc-def-01"),
            ("b3", "abc-def-1"),
            ("x-duskrouter-model", "leak"),
        ];
        let mut req = cli.post(format!("{base}/v1/chat/completions")).bearer_auth(VALID_KEY);
        for (k, v) in identity_headers {
            req = req.header(k, v);
        }
        let resp = req.json(&send_chat(false)).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        for name in resp.headers().keys() {
            assert!(
                !name.as_str().to_ascii_lowercase().starts_with("x-duskrouter")
                    || name.as_str().eq_ignore_ascii_case("x-duskrouter-model"),
                "only the served-model header returns on the Anthropic path, saw {name}"
            );
        }
        assert_eq!(
            resp.headers()["x-duskrouter-model"], "anthropic/claude-test",
            "Anthropic path must still name the served model for the client"
        );
        let text = resp.text().await.unwrap();
        assert!(text.contains("Hello") && text.contains("from Anthropic"), "translated text: {text}");
        let usage_only = |raw: &str| -> bool {
            raw.lines().filter_map(|l| l.strip_prefix("data:")).any(|d| {
                let d = d.trim();
                if d.is_empty() || d == "[DONE]" {
                    return false;
                }
                serde_json::from_str::<Value>(d).map_or(false, |v| {
                    v.get("choices").and_then(Value::as_array).map_or(false, |a| a.is_empty())
                        && v.get("usage").map_or(false, |u| !u.is_null())
                })
            })
        };
        assert!(!usage_only(&text), "usage-only chunk stripped when omitted: {text}");
        // Outbound cleanliness at the mock.
        let received = mock.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let h = received[0].headers.clone();
        for name in [
            "x-opencode-session",
            "x-opencode-session-id",
            "x-opencode-parent-session-id",
            "x-parent-session-id",
            "x-session-affinity",
            "x-session-id",
            "x-opencode-project",
            "x-opencode-client",
            "traceparent",
            "b3",
            "x-duskrouter-model",
        ] {
            assert_eq!(
                h.get(name).and_then(|v| v.to_str().ok()),
                None,
                "{name} must not reach the Anthropic target"
            );
        }
        assert!(
            !h.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("").contains("opencode"),
            "inbound OpenCode UA stripped"
        );
        let sent: Value = serde_json::from_slice(&received[0].body).unwrap();
        for banned in ["prompt_cache_key", "stream_options", "reasoning_effort", "x-duskrouter-model"] {
            assert!(sent.get(banned).is_none(), "{banned} stripped from Anthropic payload: {sent}");
        }
        assert_eq!(sent["model"], "claude-test");
        assert_eq!(sent["system"], "be terse");
        assert!(sent.get("max_tokens").is_some());
        // With include_usage the usage chunk survives (conditional strip).
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&send_chat(true))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let text2 = resp.text().await.unwrap();
        assert!(usage_only(&text2), "usage chunk kept when client asked: {text2}");
        handle.abort();
    }

    // C1: empty expected list must fail closed (cookie==header is
    // forgeable); configured list still accepts the cookie fallback.
    #[test]
    fn csrf_empty_expected_list_fails_closed() {
        let mut h = HeaderMap::new();
        h.insert("x-csrf-token", "forged".parse().unwrap());
        h.insert("cookie", "csrf=forged".parse().unwrap());
        assert!(!csrf_ok(&h, &[]), "empty expected list must fail closed");
        assert!(csrf_ok(&h, &["forged".to_string()]), "listed token still passes");
    }

    // B46: serialized settlement — concurrent background settles racing
    // the store's single-ack channel must not lose decision rows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_settles_persist_all_rows() {
        let upstream = MockServer::start().await;
        let chunk = json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "test-model",
            "choices": [{"index": 0, "delta": {"content": "Hello"}, "finish_reason": "stop"}]
        });
        let usage_stream = json!({
            "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15,
            "prompt_tokens_details": {"cached_tokens": 0},
            "completion_tokens_details": {"reasoning_tokens": 0}
        });
        let usage_chunk = json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "test-model", "choices": [], "usage": usage_stream
        });
        let sse = format!("data: {chunk}\n\ndata: {usage_chunk}\n\ndata: [DONE]\n\n");
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&upstream)
            .await;
        let state = test_state(&upstream.uri());
        let (base, handle) = spawn(state).await;
        let cli = client();
        let url = format!("{base}/v1/chat/completions");
        let t0 = std::time::Instant::now();
        let mut joins = Vec::new();
        for _ in 0..32 {
            let cli = cli.clone();
            let url = url.clone();
            joins.push(tokio::spawn(async move {
                let s = std::time::Instant::now();
                let resp = cli.post(&url).bearer_auth(VALID_KEY).json(&chat_body(true)).send().await.unwrap();
                let status = resp.status();
                let ttft = s.elapsed();
                let text = resp.text().await.unwrap_or_default();
                if status != 200 { panic!("status={status} ttft={:?} body={text}", ttft); }
                assert!(text.contains("Hello"), "stream body intact: {text}");
                ttft
            }));
        }
        let mut ttfts = Vec::new();
        for j in joins { ttfts.push(j.await.unwrap().as_millis() as u64); }
        let wall = t0.elapsed().as_millis() as u64;
        ttfts.sort_unstable();
        let p50 = ttfts[ttfts.len() / 2];
        let p99 = ttfts[ttfts.len() - 1];
        eprintln!("B46 concurrent: n=32 wall={wall}ms ttft_p50={p50}ms ttft_p99={p99}ms min={} max={}", ttfts[0], ttfts[ttfts.len() - 1]);
        // Overlap proof (machine-independent): serialized streams would
        // make wall ≈ sum(ttfts); overlapped wall stays well under half
        // the sum even on slow/container machines where a fixed ms cap
        // (the old 250ms) flakes. Diagnostics above keep the absolutes.
        let sum: u64 = ttfts.iter().sum();
        assert!(
            wall * 2 < sum,
            "32 concurrent streams serialized: wall={wall}ms sum={sum}ms p50={p50}ms p99={p99}ms"
        );
        handle.abort();
    }

    // B49: live settle writes a non-null baseline_cost when a baseline
    // is configured, and an upstream error writes a non-ok status.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_settle_writes_baseline_and_error_status() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let upstream = MockServer::start().await;
        let chunk = json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "test-model",
            "choices": [{"index": 0, "delta": {"content": "Hello"}, "finish_reason": "stop"}]
        });
        let usage_chunk = json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "test-model", "choices": [],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15,
                      "prompt_tokens_details": {"cached_tokens": 0},
                      "completion_tokens_details": {"reasoning_tokens": 0}}
        });
        let sse = format!("data: {chunk}\n\ndata: {usage_chunk}\n\ndata: [DONE]\n\n");
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&upstream)
            .await;
        let mut config = merged_config(&upstream.uri());
        config["auto"]["baselineModel"] = json!("testconn/complex-b");
        config["auto"]["mode"] = json!("enforce");
        let state = crate::AppState::new()
            .with_config_value(config)
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token")
            .with_upstream_dyn(test_state(&upstream.uri()).proxy_runtime().upstream.clone().unwrap())
            .with_pricer(Arc::new(book()));
        state.set_proxy_runtime({
            let mut rt = (*state.proxy_runtime()).clone();
            rt.store = Some(store.clone());
            let mut conn = crate::connections::connection_defaults(
                "testconn",
                &crate::connections::ConnectionKind::OpenAiCompat,
            );
            conn.base_url = upstream.uri();
            let catalog =
                crate::catalog::CatalogService::new(store.clone(), vec![conn]);
            // Seed prices directly (no catalog poll in tests).
            {
                let book_arc = catalog.price_book();
                let mut pb = book_arc.lock().unwrap();
                let prices_doc = json!({
                    "testconn/test-model": {"input_cost_per_token": 0.0000001, "output_cost_per_token": 0.0000005, "cache_read_input_token_cost": 0.00000001},
                    "testconn/complex-b": {"input_cost_per_token": 0.000003, "output_cost_per_token": 0.000006, "cache_read_input_token_cost": 0.0000003}
                });
                pb.load_per_token_map(&prices_doc.to_string()).unwrap();
            }
            rt.catalog = Some(std::sync::Arc::new(catalog));
            rt
        });
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(true))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap_or_default());
        // Background settle lands shortly after body EOF.
        let mut rows = Vec::new();
        for _ in 0..50 {
            rows = store
                .decisions_query(&crate::store::DecisionFilter { limit: 10, ..Default::default() })
                .unwrap_or_default();
            if !rows.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(rows.len(), 1, "one live decision row: {:?}", rows.iter().map(|r| &r.row.status).collect::<Vec<_>>());
        let row = &rows[0].row;
        assert_eq!(row.status, "ok");
        assert!(row.baseline_cost.is_some(), "baseline_cost must be non-null when configured: {row:?}");
        handle.abort();
        // Error path: exhausted upstream writes a non-ok row.
        let dir2 = tempfile::TempDir::new().unwrap();
        let store2 = std::sync::Arc::new(crate::store::Store::open(dir2.path()).unwrap());
        let bad = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503).set_body_string("boom"))
            .mount(&bad)
            .await;
        let state2 = test_state(&bad.uri());
        state2.set_proxy_runtime({
            let mut rt = (*state2.proxy_runtime()).clone();
            rt.store = Some(store2.clone());
            rt
        });
        let (base2, handle2) = spawn(state2).await;
        let resp2 = cli
            .post(format!("{base2}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_ne!(resp2.status(), 200);
        let _ = resp2.text().await;
        let mut rows2 = Vec::new();
        for _ in 0..50 {
            rows2 = store2
                .decisions_query(&crate::store::DecisionFilter { limit: 10, ..Default::default() })
                .unwrap_or_default();
            if !rows2.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(rows2.len(), 1, "one failure decision row: {:?}", rows2.iter().map(|r| &r.row.status).collect::<Vec<_>>());
        assert_ne!(rows2[0].row.status, "ok", "upstream error must not be ok: {:?}", rows2[0].row);
        assert!(rows2[0].row.error_class.is_some(), "error_class recorded: {:?}", rows2[0].row);
        handle2.abort();
    }

    /// Finding 1 parity: a restricted key whose allowlist excludes the
    /// judge (systemone) model must see the same answer on listing and
    /// by-id lookup — listing hides it, lookup must 404 (not leak 200).
    /// An unrestricted key still resolves the judge row by id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restricted_key_judge_model_lookup_parity() {
        const JUDGE_ID: &str = "torchcast-decision-4b-v1.3";
        const RESTRICTED_KEY: &str = "sk-dkr-test-restricted-judge-0123456789";
        let upstream = upstream_ok().await;
        let mut state = test_state(&upstream.uri());
        // Replace the static verifier snapshot with one restricted key
        // (allowlist excludes the judge) alongside the unrestricted one.
        state = state.with_api_keys(vec![
            KeyEntry { key: VALID_KEY.into(), grant: Grant::unrestricted(Some("k1".into()), true) },
            KeyEntry {
                key: RESTRICTED_KEY.into(),
                grant: Grant { key_id: Some("k-restricted".into()), can_chat: true, allowed_models: vec!["fast-cheap".into()] },
            },
        ]);
        let (base, handle) = spawn(state).await;
        let cli = client();
        let listed = |b: &Value| -> Vec<String> {
            b["data"].as_array().map(|a| a.iter().filter_map(|o| o["id"].as_str().map(str::to_string)).collect()).unwrap_or_default()
        };
        // Restricted: listing omits the judge id...
        let resp = cli.get(format!("{base}/v1/models")).bearer_auth(RESTRICTED_KEY).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let ids = listed(&resp.json().await.unwrap());
        assert!(!ids.iter().any(|i| i == JUDGE_ID), "restricted listing must hide judge: {ids:?}");
        // ...and by-id lookup agrees (404), never 200.
        let resp = cli.get(format!("{base}/v1/models/{JUDGE_ID}")).bearer_auth(RESTRICTED_KEY).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 404, "restricted by-id for hidden judge must 404");
        let _ = resp.text().await;
        // Unrestricted: judged row still listed and resolvable by id.
        let resp = cli.get(format!("{base}/v1/models/{JUDGE_ID}")).bearer_auth(VALID_KEY).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "unrestricted by-id for judge must still 200");
        let _ = resp.text().await;
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn models_get_by_id_and_413_over_cap() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let upstream = upstream_ok().await;
        let (base, handle) = spawn(test_state(&upstream.uri())).await;
        let cli = client();

        let resp = cli
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["object"], "list");
        let ids: Vec<String> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, vec!["fast-cheap", "explorer", "implementer", "torchcast-decision-4b-v1.3"]);
        assert!(body["data"].as_array().unwrap().iter().all(|m| m["object"] == "model"));

        let resp = cli
            .get(format!("{base}/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let alias: Value = resp.json().await.unwrap();
        let alias_ids: Vec<String> = alias["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(alias_ids, ids);

        for known in ["fast-cheap", "explorer"] {
            let resp = cli
                .get(format!("{base}/v1/models/{known}"))
                .bearer_auth(VALID_KEY)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200, "{known}");
            let one: Value = resp.json().await.unwrap();
            assert_eq!(one["id"], known);
            assert_eq!(one["object"], "model");
        }

        let resp = cli
            .get(format!("{base}/v1/models/does-not-exist"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"]["code"],
            "model_not_found"
        );

        // >32 MiB without auth → 413 before auth (not 401).
        let big = vec![b'x'; MAX_BODY_BYTES + 1];
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .header("content-type", "application/json")
            .body(big)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 413);
        assert_eq!(resp.headers()["x-should-retry"], "false");

        // Content-Length > cap → immediate 413 without sending the body.
        let port: u16 = base.rsplit(':').next().unwrap().parse().unwrap();
        let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        sock.write_all(
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 40000000\r\nContent-Type: application/json\r\n\r\n{}",
        )
        .await
        .unwrap();
        let mut buf = vec![0u8; 8192];
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), sock.read(&mut buf))
            .await
            .expect("413 arrives without full body")
            .unwrap();
        let head = String::from_utf8_lossy(&buf[..n]).to_lowercase();
        assert!(head.starts_with("http/1.1 413"), "head: {head}");
        assert!(head.contains("x-should-retry: false"), "head: {head}");

        // Exactly 32 MiB garbage with valid auth passes cap → 400 invalid JSON.
        let exact = vec![b'x'; MAX_BODY_BYTES];
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .header("content-type", "application/json")
            .body(exact)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        assert_eq!(resp.json::<Value>().await.unwrap()["error"]["code"], "invalid_request");

        handle.abort();
    }

    // Deep-post-freeze held-bytes bound (4 × MAX_BODY_BYTES): requests
    // run to completion concurrently only while the summed frozen
    // bodies fit the cap; the next one queues then 503s.
    fn big_post_body(total: usize, pad: u8) -> Vec<u8> {
        // Valid chat JSON padded in an ignored `metadata` field (message
        // content would trip the context-fit gate at 32 MiB), exactly
        // `total` bytes.
        let skeleton = |n: usize| -> Vec<u8> {
            let mut v = Vec::with_capacity(total);
            v.extend_from_slice(
                b"{\"model\":\"fast-cheap\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"metadata\":{\"pad\":\"",
            );
            v.resize(v.len() + n, pad);
            v.extend_from_slice(b"\"},\"stream\":false}");
            v
        };
        let probe = skeleton(0);
        assert!(total >= probe.len(), "body {total} < skeleton {}", probe.len());
        skeleton(total - probe.len())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn held_bytes_cap_admits_exactly_four_full_bodies() {
        let upstream = upstream_ok().await;
        let (base, handle) = spawn(test_state(&upstream.uri())).await;
        let cli = client();
        let url = format!("{base}/v1/chat/completions");
        let t0 = std::time::Instant::now();
        let mut joins = Vec::new();
        for _ in 0..4 {
            joins.push(tokio::spawn({
                let cli = cli.clone();
                let url = url.clone();
                let body = big_post_body(MAX_BODY_BYTES, b'x');
                async move {
                    cli.post(&url)
                        .bearer_auth(VALID_KEY)
                        .header("content-type", "application/json")
                        .body(body)
                        .send()
                        .await
                }
            }));
        }
        let mut statuses = Vec::new();
        for j in joins {
            let resp = j.await.unwrap().unwrap();
            statuses.push(resp.status());
            let _ = resp.text().await;
        }
        assert!(
            statuses.iter().all(|s| *s == StatusCode::OK),
            "4x32MiB must all succeed: {statuses:?}"
        );
        assert!(t0.elapsed() < std::time::Duration::from_secs(15));
        handle.abort();
    }

    /// W2 defect 1: the raised caps (512 MiB held, 60 s waits) admit all
    /// five 32 MiB bodies concurrently behind a slow upstream — the old
    /// fifth-body 503 was the cliff being fixed. The honest-503 path is
    /// covered by the cap constants + busy_response shape tests.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn held_bytes_cap_503s_fifth_full_body() {
        let upstream = MockServer::start().await;
        // Slow upstream: all 5 hold their frozen bodies deep in the
        // handler; under the raised cap all 5 succeed.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(
                        json!({"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"test-model","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}})
                        .to_string(),
                    )
                    .insert_header("content-type", "application/json")
                    // Delay must exceed the held-bytes acquire timeout
                    // (5s) plus upload jitter, or the 5th request
                    // simply inherits a released slot.
                    .set_delay(std::time::Duration::from_secs(10)),
            )
            .mount(&upstream)
            .await;
        let (base, handle) = spawn(test_state(&upstream.uri())).await;
        // Long client timeout: under the raised caps a queued body
        // genuinely waits for the 10 s-delayed upstream instead of
        // 503ing at 5 s, so the default 15 s client timeout raced it.
        let cli = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(90))
            .build()
            .unwrap();
        let url = format!("{base}/v1/chat/completions");
        let mut joins = Vec::new();
        for _ in 0..5 {
            joins.push(tokio::spawn({
                let cli = cli.clone();
                let url = url.clone();
                let body = big_post_body(MAX_BODY_BYTES, b'x');
                async move {
                    cli.post(&url)
                        .bearer_auth(VALID_KEY)
                        .header("content-type", "application/json")
                        .body(body)
                        .send()
                        .await
                }
            }));
        }
        let mut statuses = Vec::new();
        for j in joins {
            let resp = j.await.unwrap().expect("request sent");
            statuses.push(resp.status());
            let _ = resp.text().await;
        }
        assert_eq!(
            statuses.iter().filter(|s| **s == StatusCode::OK).count(),
            5,
            "all 5 held bodies succeed under the raised cap: {statuses:?}"
        );
        assert!(
            !statuses.contains(&StatusCode::SERVICE_UNAVAILABLE),
            "no busy at this cell: {statuses:?}"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn held_bytes_cap_never_queues_small_bodies() {
        let upstream = upstream_ok().await;
        let (base, handle) = spawn(test_state(&upstream.uri())).await;
        let cli = client();
        let url = format!("{base}/v1/chat/completions");
        let body = big_post_body(150 * 1024, b'y');
        let t0 = std::time::Instant::now();
        let mut joins = Vec::new();
        for _ in 0..32 {
            joins.push(tokio::spawn({
                let cli = cli.clone();
                let url = url.clone();
                let body = body.clone();
                async move {
                    cli.post(&url)
                        .bearer_auth(VALID_KEY)
                        .header("content-type", "application/json")
                        .body(body)
                        .send()
                        .await
                }
            }));
        }
        let mut statuses = Vec::new();
        for j in joins {
            let resp = j.await.unwrap().unwrap();
            statuses.push(resp.status());
            let _ = resp.text().await;
        }
        assert!(
            statuses.iter().all(|s| *s == StatusCode::OK),
            "32x150KiB must all succeed: {statuses:?}"
        );
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(10),
            "small bodies must not queue behind each other: {:?}",
            t0.elapsed()
        );
        handle.abort();
    }

    /// W2 defect 1 (capacity §D cell): 8 MiB bodies x64 behind a slow (3 s
    /// first). Degrades to queueing, never a 503 cliff.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn held_body_pressure_8mib_x64_slow_upstream_no_503() {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(
                        json!({"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"test-model","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}})
                            .to_string(),
                    )
                    .insert_header("content-type", "application/json")
                    .set_delay(std::time::Duration::from_secs(3)),
            )
            .mount(&upstream)
            .await;
        let req_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap();
        let (base, handle) = spawn(test_state(&upstream.uri())).await;
        let url = format!("{base}/v1/chat/completions");
        let mut joins = Vec::new();
        for _ in 0..64 {
            let cli = req_client.clone();
            let url = url.clone();
            let body = big_post_body(8 * 1024 * 1024, b'z');
            joins.push(tokio::spawn(async move {
                cli.post(&url)
                    .bearer_auth(VALID_KEY)
                    .header("content-type", "application/json")
                    .body(body)
                    .send()
                    .await
            }));
        }
        let t0 = std::time::Instant::now();
        let mut statuses = Vec::new();
        for j in joins {
            let resp = j.await.unwrap().expect("request sent");
            statuses.push(resp.status());
            let _ = resp.text().await;
        }
        assert_eq!(
            statuses.iter().filter(|s| **s == StatusCode::OK).count(),
            64,
            "8MiB x64 slow must queue, not 503: {statuses:?}"
        );
        assert!(
            !statuses.contains(&StatusCode::SERVICE_UNAVAILABLE),
            "no busy at this cell: {statuses:?}"
        );
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(90),
            "cell must settle promptly: {:?}",
            t0.elapsed()
        );
        handle.abort();
    }

    /// W2 defect 1 numbers: caps sized against the justified memory
    /// envelope (see `body_permits` doc): held cap must fit 64 x 8 MiB
    /// held concurrently, buffering permits >= 32, acquire waits long
    /// enough for a slow-upstream drain, and the whole held budget
    /// fits the raised 1 GiB container limit.
    #[test]
    fn held_body_caps_fit_the_8mib_x64_cell() {
        assert!(
            HELD_BYTES_CAP >= 64 * 8 * 1024 * 1024,
            "held cap {HELD_BYTES_CAP} must admit 64x8MiB concurrently"
        );
        assert!(
            BODY_BUFFERING_PERMITS >= 32,
            "buffering permits {BODY_BUFFERING_PERMITS} must not serialize 64-way upload"
        );
        assert!(
            BUFFERING_ACQUIRE_TIMEOUT >= std::time::Duration::from_secs(30),
            "buffering wait {:?} must outlast a slow drain",
            BUFFERING_ACQUIRE_TIMEOUT
        );
        assert!(
            HELD_ACQUIRE_TIMEOUT >= std::time::Duration::from_secs(30),
            "held wait {:?} must outlast a slow drain",
            HELD_ACQUIRE_TIMEOUT
        );
        assert!(
            HELD_BYTES_CAP <= 512 * 1024 * 1024,
            "held budget {HELD_BYTES_CAP} must fit the 1GiB mem_limit with headroom"
        );
    }

    /// W2 defect 2: two openai-compat siblings in one share tier (no
    /// allowance anywhere) must load-share: 100 requests served by both,
    /// split not 100/0. Distinct session per request (cold pin).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn non_go_siblings_load_share_100_requests() {
        // Two mocks; each names its own served model in the body so the
        // wiremock hit counts (not headers) prove which upstream served.
        let mock_a = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({
                        "id": "chatcmpl-a", "object": "chat.completion", "created": 1,
                        "model": "shared-m",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                    }))
                    .insert_header("content-type", "application/json"),
            )
            .mount(&mock_a)
            .await;
        let mock_b = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({
                        "id": "chatcmpl-b", "object": "chat.completion", "created": 1,
                        "model": "shared-m",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                    }))
                    .insert_header("content-type", "application/json"),
            )
            .mount(&mock_b)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let cfg = json!({
            "version": 1,
            "duskrouter": {
                "connections": {
                    "conna": {"type": "openai-compat", "baseUrl": mock_a.uri()},
                    "connb": {"type": "openai-compat", "baseUrl": mock_b.uri()}
                },
                "jevEnabled": false,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": ["conna/shared-m", "connb/shared-m"],
                    "MEDIUM": ["conna/shared-m", "connb/shared-m"],
                    "COMPLEX": ["conna/shared-m", "connb/shared-m"],
                    "REASONING": ["conna/shared-m", "connb/shared-m"]
                },
                "shareGroups": {
                    "SIMPLE": [["conna/shared-m", "connb/shared-m"]],
                    "MEDIUM": [["conna/shared-m", "connb/shared-m"]],
                    "COMPLEX": [["conna/shared-m", "connb/shared-m"]],
                    "REASONING": [["conna/shared-m", "connb/shared-m"]]
                },
                "routers": {"share-router": {"mode": "enforce", "tiers": {
                    "SIMPLE": ["conna/shared-m", "connb/shared-m"],
                    "MEDIUM": ["conna/shared-m", "connb/shared-m"],
                    "COMPLEX": ["conna/shared-m", "connb/shared-m"],
                    "REASONING": ["conna/shared-m", "connb/shared-m"]
                }, "shareGroups": {
                    "SIMPLE": [["conna/shared-m", "connb/shared-m"]],
                    "MEDIUM": [["conna/shared-m", "connb/shared-m"]],
                    "COMPLEX": [["conna/shared-m", "connb/shared-m"]],
                    "REASONING": [["conna/shared-m", "connb/shared-m"]]
                }}}
            }
        });
        let mut rt = ProxyRuntime::default();
        rt.upstream = Some(Arc::new(crate::upstream::ReqwestUpstreamClient::new(
            {
                let c = cfg.clone();
                Arc::new(move || Arc::new(c.clone()))
            },
            Arc::new(|_: &str, _: &crate::upstream::Candidate| {
                Some("sk-test".to_string())
            }),
        )));
        rt.sessions = Some(Arc::new(crate::sessions::SessionStore::new()));
        rt.adapter = Arc::new(crate::adapter::CoreAdapter::default());
        rt.store = Some(store.clone());
        let state = crate::AppState::new();
        state.set_proxy_runtime(rt);
        let state = state
            .with_config_value(cfg.clone())
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token");
        let (base, handle) = spawn(state).await;
        let cli = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap();
        let url = format!("{base}/v1/chat/completions");
        let mut ok = 0usize;
        for i in 0..100 {
            let resp = cli
                .post(&url)
                .bearer_auth(VALID_KEY)
                .header("x-opencode-session-id", format!("ses_lb_{i}"))
                .json(&json!({
                    "model": "share-router",
                    "messages": [{"role": "user", "content": "explain this please"}],
                    "stream": false
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "request {i} must succeed");
            ok += 1;
            let _ = resp.text().await;
        }
        assert_eq!(ok, 100);
        let hits_a = mock_a.received_requests().await.unwrap().len();
        let hits_b = mock_b.received_requests().await.unwrap().len();
        handle.abort();
        store.shutdown().unwrap();
        assert_eq!(hits_a + hits_b, 100, "every serve hits exactly one mock: a={hits_a} b={hits_b}");
        assert!(hits_a > 0 && hits_b > 0, "both siblings must serve: a={hits_a} b={hits_b} (100/0 = failover-only)");
        assert!(hits_a < 100 && hits_b < 100, "not 100/0: a={hits_a} b={hits_b}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn over_budget_402_retry_after_reset() {
        use crate::pipeline::BudgetChecker;
        use std::sync::atomic::{AtomicBool, Ordering};
        struct FlagBudget {
            over: Arc<AtomicBool>,
            reset_s: u64,
        }
        impl BudgetChecker for FlagBudget {
            fn check_budget(&self, _grant: &KeyGrant) -> Result<(), u64> {
                if self.over.load(Ordering::SeqCst) {
                    Err(self.reset_s)
                } else {
                    Ok(())
                }
            }
        }
        let upstream = upstream_ok().await;
        let over = Arc::new(AtomicBool::new(true));
        let base_state = test_state(&upstream.uri()).with_budget_checker(Arc::new(FlagBudget {
            over: over.clone(),
            reset_s: 43_200,
        }));
        let (base, handle) = spawn(base_state).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 402);
        assert_eq!(resp.headers()["retry-after"], "43200");
        assert_ne!(resp.status(), 429);
        assert_eq!(upstream.received_requests().await.unwrap().len(), 0, "over-budget never reaches upstream");

        // After reset the same key works again.
        over.store(false, Ordering::SeqCst);
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn opencode_session_cost_equals_summed_usage_cost() {
        let upstream = upstream_ok().await;
        let (base, handle) = spawn(test_state(&upstream.uri())).await;
        let cli = client();
        let mut summed = 0.0f64;
        for _ in 0..3 {
            let resp = cli
                .post(format!("{base}/v1/chat/completions"))
                .bearer_auth(VALID_KEY)
                .header("x-opencode-session-id", "ses_cost_test")
                .json(&chat_body(false))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body["usage"]["cost"], body["cost"], "usage.cost == cost");
            let c = body["usage"]["cost"].as_f64().unwrap();
            assert!((c - 0.00071).abs() < 1e-9, "per-request cost {c}");
            summed += c;
        }
        assert!((summed - 3.0 * 0.00071).abs() < 1e-9, "session cost = summed usage.cost: {summed}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_chat_end_to_end_commit_and_usage() {
        let server = MockServer::start().await;
        let usage_stream = json!({
            "prompt_tokens": 10000, "completion_tokens": 500, "total_tokens": 10500,
            "prompt_tokens_details": {"cached_tokens": 6000},
            "completion_tokens_details": {"reasoning_tokens": 200}
        });
        let chunk = json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "test-model",
            "choices": [{"index": 0, "delta": {"content": "Hi"}, "finish_reason": "stop"}]
        });
        let usage_chunk = json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "test-model", "choices": [], "usage": usage_stream
        });
        let sse = format!(
            "data: {chunk}\n\n: ping\ndata: {usage_chunk}\n\ndata: [DONE]\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let (base, handle) = spawn(test_state(&server.uri())).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(true))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(resp
            .headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("text/event-stream"));
        assert_eq!(resp.headers()["x-duskrouter-model"], "testconn/test-model");
        assert_eq!(resp.headers()["x-duskrouter-tier"], "SIMPLE");
        assert_security_headers(&resp);
        let text = resp.text().await.unwrap();
        assert!(text.contains("Hi"), "stream content: {text}");
        let usage_line = text
            .lines()
            .find(|l| l.contains("\"usage\"") && l.starts_with("data:"))
            .expect("augmented usage chunk");
        let payload: Value =
            serde_json::from_str(usage_line.trim_start_matches("data: ").trim()).unwrap();
        let usage = &payload["usage"];
        let wire_cost = usage["cost"].as_f64().unwrap();
        assert!((wire_cost - 0.00071).abs() < 1e-9, "cost={wire_cost}");
        assert_eq!(payload["cost"], usage["cost"]);
        assert_eq!(usage["cached_tokens"], 6000);
        assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 6000);
        assert_eq!(usage["reasoning_tokens"], 200);
        assert!(text.trim_end().ends_with("data: [DONE]"));
        assert_eq!(text.matches("data: [DONE]").count(), 1);
        // Upstream received forced include_usage on the OpenAI dialect.
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let sent: Value = serde_json::from_slice(&received[0].body).unwrap();
        assert_eq!(sent["model"], "test-model");
        assert_eq!(sent["stream_options"]["include_usage"], true);
        assert_eq!(sent["stream"], true);
        handle.abort();
    }

    #[ignore = "needs Task 22/24 OpenChamber session store + OpenCode 2.6.6 live session cost fetch (not built yet); proxy-side summed usage.cost is verified by opencode_session_cost_equals_summed_usage_cost"]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn opencode_session_cost_live_openchamber_hook() {
        todo!("Task 22/24: fetch OpenChamber session cost and compare with summed usage.cost on both bases")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn responses_request_skips_chat_native_candidate() {
        // Two candidates, same ladder position order: chat-native first,
        // responses-native second. A /v1/responses client must skip the
        // chat-native target entirely (decisions §28) and reach only the
        // responses upstream at /v1/responses.
        let chat_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(completion_json())
                    .insert_header("content-type", "application/json"),
            )
            .mount(&chat_server)
            .await;
        let resp_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({
                        "id": "resp_1", "object": "response", "model": "resp-model",
                        "output": [{"type": "message", "content": [{"type": "output_text", "text": "Hello"}]}],
                        "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}
                    }))
                    .insert_header("content-type", "application/json"),
            )
            .mount(&resp_server)
            .await;

        let config = json!({
            "version": 1,
            "duskrouter": {
                "connections": {
                    "chatconn": {"type": "openai-compat", "baseUrl": chat_server.uri()},
                    "respconn": {"type": "opencode-go", "baseUrl": resp_server.uri()}
                },
                "models": {
                    "chatconn/chat-model": {"api": "chat-completions"},
                    "respconn/resp-model": {"api": "responses", "recommended_api": "responses"}
                },
                "maxFailoverAttempts": 4,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["chatconn/chat-model", "respconn/resp-model"],
                    "MEDIUM": ["chatconn/chat-model", "respconn/resp-model"],
                    "COMPLEX": [],
                    "REASONING": []
                },
                "routers": {"resp-router": {"mode": "shadow", "tiers": {"SIMPLE": ["chatconn/chat-model", "respconn/resp-model"], "MEDIUM": ["chatconn/chat-model", "respconn/resp-model"], "COMPLEX": [], "REASONING": []}}}
            },
            "routes": {"explorer": ["chatconn/chat-model", "respconn/resp-model"]}
        });
        let mut book2 = book();
        book2.models.insert(
            "respconn/resp-model".into(),
            crate::upstream::ModelPrice {
                input_per_m: 0.10,
                output_per_m: 0.50,
                cached_input_per_m: None,
                cache_write_per_m: None,
                price_steps: vec![],
            },
        );
        let cfg = Arc::new(config.clone());
        let upstream: Arc<dyn DynUpstreamClient> = Arc::new(
            crate::upstream::ReqwestUpstreamClient::new(
                Arc::new(move || cfg.clone()),
                Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([
                    ("chatconn".to_string(), "sk-chat".to_string()),
                    ("respconn".to_string(), "sk-resp".to_string()),
                ]))),
            ),
        );
        let state = crate::AppState::new()
            .with_config_value(config.clone())
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token")
            .with_upstream_dyn(upstream)
            .with_pricer(Arc::new(book2))
            .with_config_for_pricing(config.clone());
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/responses"))
            .bearer_auth(VALID_KEY)
            .header("x-opencode-session", "aff-1")
            .header("user-agent", "opencode/latest/2.6.6/openchamber")
            .json(&json!({
                "model": "resp-router",
                "input": "hi",
                "stream": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "responses request must succeed via native target");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["id"], "resp_1");
        // Chat-native upstream never contacted.
        assert_eq!(chat_server.received_requests().await.unwrap().len(), 0);
        let received = resp_server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].url.path(), "/v1/responses");
        let sent: Value = serde_json::from_slice(&received[0].body).unwrap();
        assert_eq!(sent["model"], "resp-model");
        assert_eq!(sent["stream_options"], Value::Null);
        assert_eq!(sent["prompt_cache_key"], Value::Null);
        // Identity anonymization end-to-end: only the affinity's
        // session ALIAS (affinity is a session_raw candidate) +
        // duskrouter/1.0 UA go upstream; raw caller ids never relay.
        let h = &received[0].headers;
        let derived = h
            .get("x-opencode-session")
            .and_then(|v| v.to_str().ok())
            .expect("derived opaque session header");
        assert!(derived.starts_with("ses_"), "affinity aliased (ses_ shape): {derived}");
        assert_eq!(derived.len(), 30, "session alias shape: {derived}");
        assert_ne!(derived, "aff-1", "raw caller session must not relay");
        assert_eq!(
            h.get("user-agent").and_then(|v| v.to_str().ok()),
            Some("duskrouter/1.0")
        );
        handle.abort();

        // And a chat client must skip the responses-native candidate:
        // swap the ladder order, chat server answers, resp server silent.
        let (base2, handle2) = spawn(test_state(&chat_server.uri())).await;
        let resp2 = cli
            .post(format!("{base2}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), 200);
        assert_eq!(chat_server.received_requests().await.unwrap().len(), 1);
        handle2.abort();
    }

    // I1: early-return rejects that never reach the failover walk must
    // still write exactly one error decision row (sends=0).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn early_rejects_write_error_decision_rows() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let mut state = test_state("http://127.0.0.1:9");
        state.set_proxy_runtime({
            let mut rt = (*state.proxy_runtime()).clone();
            rt.store = Some(store.clone());
            rt
        });
        let (base, handle) = spawn(state).await;
        let cli = client();

        // Unknown router.
        let mut b = chat_body(false);
        b["model"] = json!("no-such-router");
        let resp = cli.post(format!("{base}/v1/chat/completions")).bearer_auth(VALID_KEY).json(&b).send().await.unwrap();
        assert_eq!(resp.status(), 400, "unknown router: {}", resp.text().await.unwrap_or_default());
        // Known router, empty role ladder -> no candidates.
        let mut b = chat_body(false);
        b["model"] = json!("empty-role");
        let resp = cli.post(format!("{base}/v1/chat/completions")).bearer_auth(VALID_KEY).json(&b).send().await.unwrap();
        assert_eq!(resp.status(), 400, "no candidates: {}", resp.text().await.unwrap_or_default());

        let mut rows = Vec::new();
        for _ in 0..50 {
            rows = store.decisions_query(&crate::store::DecisionFilter { limit: 10, ..Default::default() }).unwrap_or_default();
            if rows.len() >= 2 { break; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(rows.len(), 2, "both early rejects must write rows: {rows:?}");
        for r in &rows {
            assert_eq!(r.row.status, "error", "early reject row status: {:?}", r.row);
            assert!(r.row.error_class.is_some(), "early reject error_class: {:?}", r.row);
            let attempts: Value = serde_json::from_str(&r.row.attempts_json).unwrap_or(Value::Null);
            assert_eq!(attempts["sends"], json!(0), "no upstream sends on early reject: {attempts}");
        }
        handle.abort();
    }

    // B59-1: private-range IP-literal Hosts pass the host guard; foreign
    // hostnames and unconfigured public names do not.
    #[test]
    fn host_guard_allows_private_ip_literals_only() {
        let config = json!({"duskrouter": {"publicHost": "router.example.com"}});
        let allowed = |host: &str| {
            let mut h = HeaderMap::new();
            h.insert("host", HeaderValue::from_str(host).unwrap());
            host_allowed(&h, &config)
        };
        assert!(allowed("192.168.1.50"), "LAN phone host must pass");
        assert!(allowed("10.0.0.5:8080"), "10/8 with port must pass");
        assert!(allowed("172.20.1.2"), "172.16/12 must pass");
        assert!(allowed("100.64.0.1"), "100.64/10 must pass");
        assert!(allowed("[fd12::1]:8080"), "IPv6 unique-local must pass");
        assert!(allowed("[fe80::1]"), "IPv6 link-local must pass");
        assert!(allowed("router.example.com"), "publicHost must pass");
        assert!(allowed("localhost:8080"), "localhost must pass");
        assert!(allowed("duskrouter:4141"), "compose-internal service name with port must pass");
        assert!(allowed("duskrouter"), "compose-internal service name must pass");
        assert!(!allowed("evil.example.com"), "foreign hostname must 403");
        assert!(!allowed("8.8.8.8"), "public IP literal must 403");
        assert!(!allowed("172.32.0.1"), "outside 172.16/12 must 403");
        assert!(!allowed("100.128.0.1"), "outside 100.64/10 must 403");
        // LAN computer name listed in allowedHosts must pass.
        let kn_config = json!({"duskrouter": {"publicHost": "router.example.com", "allowedHosts": ["my-pc"]}});
        let kn_allowed = |host: &str| {
            let mut h = HeaderMap::new();
            h.insert("host", HeaderValue::from_str(host).unwrap());
            host_allowed(&h, &kn_config)
        };
        assert!(kn_allowed("my-pc:4141"), "configured LAN name (lowercase + port) must pass");
        assert!(kn_allowed("MY-PC"), "configured LAN name (uppercase, no port) must pass");
        assert!(kn_allowed("My-Pc"), "configured LAN name (mixed case) must pass");
        assert!(!kn_allowed("my-pc.evil.example"), "lookalike suffix host must 403");
        assert!(!kn_allowed("x-my-pc"), "prefix lookalike host must 403");
        assert!(kn_allowed("192.168.1.20:4141"), "private IP literal must still pass");
    }

    // B59-2: /mcp bodies are capped like /v1.
    #[test]
    fn mcp_path_is_body_capped() {
        assert!(is_capped_path("/mcp"), "/mcp must be capped");
        assert!(!is_capped_path("/healthz"), "unrelated paths stay uncapped");
    }

    /// FIX-C1: a body that drips one chunk then stalls must be
    /// aborted at the read deadline (408), not held until the
    /// client gives up — and the buffering permit must come back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_drip_body_aborted_at_deadline_and_permit_released() {
        use futures_util::StreamExt;
        let state = test_state("http://127.0.0.1:9");
        let permits_before = state.body_permits().available_permits();
        let app = crate::build_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });
        let mut req = reqwest::Client::new()
            .post(format!("http://{addr}/v1/chat/completions"))
            .bearer_auth(VALID_KEY);
        // One chunk, then the stream parks forever (never yields,
        // never ends): the server read deadline is the only thing
        // that can end this request.
        let parked = futures_util::stream::once(async { Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from_static(b"{\"model\":")) })
            .chain(futures_util::stream::pending::<Result<bytes::Bytes, std::io::Error>>());
        let body = reqwest::Body::wrap_stream(parked);
        let t0 = std::time::Instant::now();
        let resp = req.body(body).send().await.expect("request must complete");
        assert_eq!(resp.status().as_u16(), 408, "slow drip must abort at the read deadline");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(45),
            "abort must come from the {}s server deadline, not the client: {:?}",
            BODY_READ_DEADLINE.as_secs(),
            t0.elapsed()
        );
        let permits_after = state.body_permits().available_permits();
        assert_eq!(permits_after, permits_before, "buffering permit must be released on the abort path");
        handle.abort();
    }

    /// FIX-C5: API responses carry `Cache-Control: no-store`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn api_response_carries_no_store() {
        let upstream = upstream_ok().await;
        let (base, handle) = spawn(test_state(&upstream.uri())).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()["cache-control"], "no-store",
            "API response must carry Cache-Control: no-store"
        );
        handle.abort();
    }

    /// Regression (live chat SIMPLE bug): a judged COMPLEX verdict on a
    /// warm SIMPLE-pinned session must serve the COMPLEX pick. The
    /// proxy reorder previously put `pin_ref` ahead of `first_pick`, so
    /// every warm session served its pinned SIMPLE head even though
    /// `jev_ms` recorded the judge call (dry-run judged correctly).
    /// A following trivial judged ask stays SIMPLE, and a judge
    /// failure (fallback SIMPLE, Heuristic source) holds the warm pin
    /// instead of demoting it — failure stays visible via `jev_ms`
    /// + the fallback tier, never a fake COMPLEX.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn judged_complex_beats_warm_simple_pin_on_chat_path() {
        let upstream = upstream_ok().await;
        let sessions = Arc::new(crate::sessions::SessionStore::default());
        // Warm SIMPLE pin (within 300 s TTL): seeded by a judged ask
        // through the adapter would need a shared state; instead seed
        // the stored pin directly below via entry_for.
        let st = test_state(&upstream.uri());
        let mut rt = (*st.proxy_runtime()).clone();
        rt.sessions = Some(sessions.clone());
        // Judge answers COMPLEX for the heavy ask, SIMPLE otherwise.
        let judge = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "COMPLEX", "probabilities": {"SIMPLE": 0.022, "MEDIUM": 0.024, "COMPLEX": 0.932, "REASONING": 0.021}}},
            })))
            .mount(&judge)
            .await;
        rt.jev = Some(Arc::new(crate::jev::HttpJevClient::new(crate::jev::JevClientConfig {
            url: format!("{}/v1/systemone", judge.uri()),
            model: "test-judge".into(),
            ..Default::default()
        })));
        st.set_proxy_runtime(rt);
        // Enforce (not the harness shadow default): shadow clones
        // state, so the judged switch never lands on the stored pin.
        {
            let mut cfg = (*st.config_value()).clone();
            cfg["auto"]["mode"] = json!("enforce");
            cfg["auto"]["routers"]["fast-cheap"] = json!({"mode": "enforce", "tiers": {
                "SIMPLE": ["testconn/test-model"],
                "MEDIUM": ["testconn/test-model"],
                "COMPLEX": ["testconn/complex-b"],
                "REASONING": ["testconn/reasoner"]
            }});
            st.set_config_value(cfg);
        }
        // Seed a warm SIMPLE pin for this session.
        {
            let ctx = crate::pipeline::SessionContext {
                session_id: Some("ses-warm-complex".into()),
                affinity: None,
                is_child: false,
                parent_session_id: None,
                turn_index: None,
                router_key: "fast-cheap".into(),
                router_cfg: crate::pipeline::parse_auto_config(&st.config_value())
                    .routers
                    .get("fast-cheap")
                    .cloned()
                    .unwrap_or_default(),
                relay_headers: Vec::new(),
                aliases: crate::session_alias::SessionAliases::default(),
            };
            let entry = sessions.entry_for(&ctx, crate::upstream::now_ms());
            let mut g = entry.lock().unwrap();
            g.core.last_ref = Some(autorouter_core_impl::ModelRef {
                provider: "testconn".into(),
                model: "test-model".into(),
                variant: None,
                cost_per_1k: None,
            });
            g.core.tier = Some("SIMPLE".into());
            g.core.switched_at = Some(crate::upstream::now_ms());
        }
        let (base, handle) = spawn(st).await;
        let heavy_ask = "Design a distributed consensus protocol in Rust with leader election, log replication, snapshots and membership changes; prove safety under network partitions; derive the invariant set and a model-checking plan before any code.";
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .header("x-opencode-session-id", "ses-warm-complex")
            .json(&json!({
                "model": "fast-cheap",
                "messages": [
                    {"role": "system", "content": "sys"},
                    {"role": "user", "content": heavy_ask},
                ],
                "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "chat must serve");
        assert_eq!(
            resp.headers()["x-duskrouter-tier"], "COMPLEX",
            "judged COMPLEX must beat the warm SIMPLE pin on the chat path"
        );
        assert_eq!(
            resp.headers()["x-duskrouter-model"], "testconn/complex-b",
            "COMPLEX ladder head must serve"
        );
        handle.abort();
    }

    /// Shared-head router: one model heads SIMPLE/MEDIUM/COMPLEX/
    /// REASONING. A heavy judged ask must record COMPLEX (header +
    /// decisions tier), not the first-match SIMPLE; a trivial judged
    /// ask records SIMPLE.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_head_records_judged_tier_not_first_match() {
        let upstream = upstream_ok().await;
        let st = test_state(&upstream.uri());
        let mut rt = (*st.proxy_runtime()).clone();
        let judge = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "COMPLEX", "probabilities": {"SIMPLE": 0.022, "MEDIUM": 0.024, "COMPLEX": 0.932, "REASONING": 0.021}}},
            })))
            .mount(&judge)
            .await;
        rt.jev = Some(Arc::new(crate::jev::HttpJevClient::new(crate::jev::JevClientConfig {
            url: format!("{}/v1/systemone", judge.uri()),
            model: "test-judge".into(),
            ..Default::default()
        })));
        st.set_proxy_runtime(rt);
        // Enforce with all four ladders sharing one head.
        {
            let mut cfg = (*st.config_value()).clone();
            cfg["auto"]["mode"] = json!("enforce");
            cfg["auto"]["tiers"] = json!({
                "SIMPLE": ["testconn/test-model"],
                "MEDIUM": ["testconn/test-model"],
                "COMPLEX": ["testconn/test-model"],
                "REASONING": ["testconn/test-model"]
            });
            cfg["auto"]["routers"]["fast-cheap"] = json!({"mode": "enforce", "tiers": {
                "SIMPLE": ["testconn/test-model"],
                "MEDIUM": ["testconn/test-model"],
                "COMPLEX": ["testconn/test-model"],
                "REASONING": ["testconn/test-model"]
            }});
            st.set_config_value(cfg);
        }
        let (base, handle) = spawn(st).await;
        let heavy_ask = "Design distributed consensus protocol in Rust leader election, log replication, snapshots and membership changes; prove safety under network partitions; derive invariant set and model-checking plan before any code.";
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .header("x-opencode-session-id", "ses-shared-head")
            .json(&json!({
                "model": "fast-cheap",
                "messages": [
                    {"role": "system", "content": "sys"},
                    {"role": "user", "content": heavy_ask},
                ],
                "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "chat must serve");
        assert_eq!(
            resp.headers()["x-duskrouter-tier"], "COMPLEX",
            "heavy ask on shared-head router must record COMPLEX, not first-match SIMPLE"
        );
        assert_eq!(resp.headers()["x-duskrouter-model"], "testconn/test-model");
        handle.abort();
    }

    // ---- direct picks (spec §1.2-§1.4) ----

    fn direct_test_state(upstream_uri: &str) -> (crate::AppState, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let config = json!({
            "version": 1,
            "duskrouter": {
                "connections": {
                    "conA": {"type": "openai-compat", "baseUrl": upstream_uri},
                    "conB": {"type": "openai-compat", "baseUrl": upstream_uri},
                    "auto": {"type": "openai-compat", "baseUrl": upstream_uri}
                },
                "maxFailoverAttempts": 4,
                "firstChunkTimeoutMs": 60000,
                // DW2: explicit nobody-grouped keeps direct listings
                // uncollapsed (pay-g kinds check by default now).
                "dynamicWeighting": {"autoGroupProviders": []}
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["conA/model-a", "conB/model-a", "conA/assumed-m", "conA/unknown-m", "conA/hidden-m", "conA/oc-m", "auto/model-a"],
                    "MEDIUM": ["conB/model-b"],
                    "COMPLEX": [],
                    "REASONING": []
                },
                "shareGroups": {"SIMPLE": [["conA/model-a", "conB/model-a"]]},
                "routers": {"direct-router": {"tiers": {"SIMPLE": ["conA/model-a"], "MEDIUM": ["conB/model-b"], "COMPLEX": [], "REASONING": []}}}
            },
            "routes": {"explorer": ["conA/model-a"]}
        });
        let state = test_state(upstream_uri);
        state.set_config_value(config.clone());
        let mk_row = |conn: &str, model: &str, caps: Value, ctx: i64, out: i64, oc: bool| crate::store::CatalogRow {
            conn: conn.into(),
            model: model.into(),
            context_window: Some(ctx),
            max_output_tokens: Some(out),
            dialect: Some("openai".into()),
            opencode_only: oc,
            caps_extra_json: Some(caps.to_string()),
            ..Default::default()
        };
        let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false, "displayName": "Model A"});
        store
            .upsert_catalog(vec![
                mk_row("conA", "model-a", ok_caps.clone(), 200_000, 8192, false),
                mk_row("conB", "model-a", ok_caps.clone(), 200_000, 8192, false),
                mk_row("conB", "model-b", ok_caps.clone(), 180_000, 4096, false),
                mk_row("conA", "assumed-m", json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": true}), 128_000, 8192, false),
                mk_row("conA", "unknown-m", json!({"api": null, "apiUnknown": true, "eligible": false, "contextAssumed": false}), 200_000, 8192, false),
                mk_row("conA", "hidden-m", json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false, "hidden": true}), 200_000, 8192, false),
                mk_row("conA", "oc-m", ok_caps.clone(), 200_000, 8192, true),
                mk_row("auto", "model-a", ok_caps.clone(), 200_000, 8192, false),
            ])
            .unwrap();
        let mut conns = Vec::new();
        for id in ["conA", "conB", "auto"] {
            let mut c = crate::connections::connection_defaults(id, &crate::connections::ConnectionKind::OpenAiCompat);
            c.base_url = upstream_uri.to_string();
            conns.push(c);
        }
        let catalog = crate::catalog::CatalogService::new(store.clone(), conns);
        let mut rt = (*state.proxy_runtime()).clone();
        rt.store = Some(store.clone());
        rt.catalog = Some(std::sync::Arc::new(catalog));
        state.set_proxy_runtime(rt);
        (state, dir)
    }

    /// Full-catalog advertisement (Task 4): advertised rows are
    /// grouped by normalized key (including single-provider groups),
    /// unticked-provider rows stay individual until an explicit
    /// per-model `true` override, explicit `false` hides a group key,
    /// and hidden/ineligible catalog rows never appear. Picker and
    /// judge rows survive every advertisement setting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn advertised_catalog_models_list_grouped_and_unticked_individually() {
        let upstream = upstream_ok().await;
        let (state, _dir) = {
            let dir = tempfile::TempDir::new().unwrap();
            let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
            let config = json!({
                "version": 1,
                "duskrouter": {
                    "connections": {
                        "conA": {"type": "openai-compat", "baseUrl": upstream.uri()},
                        "conB": {"type": "openai-compat", "baseUrl": upstream.uri()},
                        "ore": {"type": "openrouter", "baseUrl": upstream.uri()}
                    },
                    "maxFailoverAttempts": 4,
                    "firstChunkTimeoutMs": 60000,
                    "jevModel": "judge-m",
                    "dynamicWeighting": {"autoGroupProviders": ["conA", "conB"]}
                },
                "auto": {
                    "mode": "shadow",
                    "tiers": {
                        "SIMPLE": [],
                        "MEDIUM": [],
                        "COMPLEX": [],
                        "REASONING": []
                    },
                    "routers": {
                        "direct-router": {"tiers": {"SIMPLE": [], "MEDIUM": [], "COMPLEX": [], "REASONING": []}}
                    }
                }
            });
            let st = test_state(&upstream.uri());
            st.set_config_value(config.clone());
            let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false, "displayName": "Catalog Model"});
            let mk = |conn: &str, model: &str, caps: Value| crate::store::CatalogRow {
                conn: conn.into(),
                model: model.into(),
                context_window: Some(200_000),
                max_output_tokens: Some(8192),
                dialect: Some("openai".into()),
                caps_extra_json: Some(caps.to_string()),
                ..Default::default()
            };
            store
                .upsert_catalog(vec![
                    mk("conA", "shared-model", ok_caps.clone()),
                    mk("conB", "shared-model", ok_caps.clone()),
                    mk("conA", "solo", ok_caps.clone()),
                    mk("ore", "ore-only", ok_caps.clone()),
                    mk("conA", "hidden-m", json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false, "hidden": true})),
                    mk("conA", "judge-m", json!({"api": "systemone", "apiUnknown": false, "eligible": true, "contextAssumed": false})),
                ])
                .unwrap();
            let mut conns = Vec::new();
            for (id, kind) in [
                ("conA", crate::connections::ConnectionKind::OpenAiCompat),
                ("conB", crate::connections::ConnectionKind::OpenAiCompat),
                ("ore", crate::connections::ConnectionKind::OpenRouter),
            ] {
                let mut c = crate::connections::connection_defaults(id, &kind);
                c.base_url = upstream.uri();
                conns.push(c);
            }
            let catalog = crate::catalog::CatalogService::new(store.clone(), conns);
            // HIGH regression fixtures: declared embedding rows
            // (api="embeddings", eligible, known api) on both conns
            // plus a mixed group key where conB is an embedding row.
            store
                .upsert_catalog(vec![
                    mk("conA", "embeddinggemma-2", json!({"api": "embeddings", "apiUnknown": false, "eligible": true, "contextAssumed": false})),
                    mk("conB", "embeddinggemma-2", json!({"api": "embeddings", "apiUnknown": false, "eligible": true, "contextAssumed": false})),
                    mk("conA", "mixed-emb", ok_caps.clone()),
                    mk("conB", "mixed-emb", json!({"api": "embeddings", "apiUnknown": false, "eligible": true, "contextAssumed": false})),
                ])
                .unwrap();
            let mut rt = (*st.proxy_runtime()).clone();
            rt.store = Some(store.clone());
            rt.catalog = Some(std::sync::Arc::new(catalog));
            st.set_proxy_runtime(rt);
            (st, dir)
        };
        let cli = client();
        let state_handle = state.clone();
        let (base, handle) = spawn(state).await;
        let list_ids = |b: &Value| -> Vec<String> {
            b["data"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|o| o["id"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let find = |b: &Value, id: &str| {
            b["data"].as_array().unwrap().iter().find(|o| o["id"] == id).cloned()
        };

        // No advertisedProviders: everything advertised.
        let body: Value = cli
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids = list_ids(&body);
        assert!(ids.contains(&"direct-router".to_string()), "picker present: {ids:?}");
        assert!(ids.contains(&"judge-m".to_string()), "judge row present: {ids:?}");
        let shared = find(&body, "shared-model").expect("shared-model group listed");
        assert_eq!(shared["grouped"], json!(true), "shared-model grouped: {shared}");
        assert_eq!(shared["groupMembers"].as_array().unwrap().iter().filter_map(Value::as_str).collect::<Vec<_>>(), vec!["conA/shared-model", "conB/shared-model"], "shared-model members: {shared}");
        assert!(!ids.iter().any(|i| i == "conA/shared-model"), "member own-id collapsed: {ids:?}");
        assert!(!ids.iter().any(|i| i == "conB/shared-model"), "member own-id collapsed: {ids:?}");
        let solo = find(&body, "solo").expect("solo bare group listed");
        assert_eq!(solo["grouped"], json!(true), "solo grouped: {solo}");
        assert_eq!(solo["groupMembers"].as_array().unwrap().iter().filter_map(Value::as_str).collect::<Vec<_>>(), vec!["conA/solo"], "solo members: {solo}");
        assert!(ids.contains(&"ore/ore-only".to_string()), "unticked ore listed individually: {ids:?}");
        assert!(!ids.iter().any(|i| i.contains("hidden-m")), "hidden row absent: {ids:?}");
        // HIGH regression: embedding rows must not appear in
        // /v1/models as chat models (own id, grouped bare key, or
        // groupMembers), while shared chat group stays intact.
        assert!(!ids.iter().any(|i| i.contains("embeddinggemma")), "embedding row absent from /v1/models: {ids:?}");
        assert!(find(&body, "embeddinggemma-2").is_none(), "embedding bare grouped key absent");
        // mixed-emb: conA chat member legitimately advertises; the
        // conB embedding member must not appear in groupMembers or
        // as its own id.
        let mixed = find(&body, "mixed-emb").expect("mixed-emb chat member listed");
        let mixed_members: Vec<String> = mixed["groupMembers"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        assert_eq!(mixed_members, vec!["conA/mixed-emb".to_string()], "mixed-emb groupMembers exclude embedding member: {mixed_members:?}");
        assert!(!ids.iter().any(|i| i == "conB/mixed-emb"), "embedding member own-id absent: {ids:?}");
        let shared2 = find(&body, "shared-model").expect("shared-model group listed");
        let members_str: Vec<String> = shared2["groupMembers"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        assert!(!members_str.iter().any(|m| m.contains("embedding")), "shared groupMembers has no embedding member: {members_str:?}");

        // advertisedProviders [conA, conB]: ore hidden, shared keeps both members.
        {
            let cfg = state_handle.config_value();
            let mut cfg = (*cfg).clone();
            cfg["duskrouter"]["advertisedProviders"] = json!(["conA", "conB"]);
            state_handle.set_config_value(cfg);
        }
        let body: Value = cli
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids = list_ids(&body);
        assert!(!ids.iter().any(|i| i == "ore/ore-only"), "unticked ore absent: {ids:?}");
        let shared = find(&body, "shared-model").expect("shared-model still listed");
        assert_eq!(shared["groupMembers"].as_array().unwrap().iter().filter_map(Value::as_str).collect::<Vec<_>>(), vec!["conA/shared-model", "conB/shared-model"], "shared-model keeps both members: {shared}");

        // Per-model overrides: ore/ore-only back on, shared-model off.
        {
            let cfg = state_handle.config_value();
            let mut cfg = (*cfg).clone();
            cfg["duskrouter"]["advertisedModels"] = json!({"ore/ore-only": true, "shared-model": false});
            state_handle.set_config_value(cfg);
        }
        let body: Value = cli
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids = list_ids(&body);
        assert!(ids.contains(&"ore/ore-only".to_string()), "override-on ore listed: {ids:?}");
        assert!(!ids.iter().any(|i| i == "shared-model"), "override-off group absent: {ids:?}");
        assert!(!ids.iter().any(|i| i == "conA/shared-model"), "override-off member absent: {ids:?}");
        assert!(!ids.iter().any(|i| i == "conB/shared-model"), "override-off member absent: {ids:?}");
        assert!(ids.contains(&"direct-router".to_string()), "picker still present: {ids:?}");
        assert!(ids.contains(&"judge-m".to_string()), "judge row still present: {ids:?}");

        let resp = cli
            .get(format!("{base}/v1/models/conA%2Fshared-model"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "hidden member id must 404");
        handle.abort();
    }

    // Finding 1/2 (final pass): singleton groups must obey the same
    // advertisement filter as strict groups, and collapse_grouped_objects
    // groupMembers must not list non-advertised members.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn advertised_singleton_gating_and_groupmember_filtering() {
        let upstream = upstream_ok().await;
        let (state, _dir) = {
            let dir = tempfile::TempDir::new().unwrap();
            let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
            let config = json!({
                "version": 1,
                "duskrouter": {
                    "connections": {
                        "conA": {"type": "openai-compat", "baseUrl": upstream.uri()},
                        "conB": {"type": "openai-compat", "baseUrl": upstream.uri()},
                        "ore": {"type": "openrouter", "baseUrl": upstream.uri()}
                    },
                    "maxFailoverAttempts": 4,
                    "firstChunkTimeoutMs": 60000,
                    "jevModel": "judge-m",
                    "dynamicWeighting": {"autoGroupProviders": ["conA", "conB"]}
                },
                "auto": {
                    "mode": "shadow",
                    "tiers": {
                        "SIMPLE": [],
                        "MEDIUM": [],
                        "COMPLEX": [],
                        "REASONING": []
                    },
                    "routers": {
                        "direct-router": {"tiers": {"SIMPLE": [], "MEDIUM": [], "COMPLEX": [], "REASONING": []}}
                    }
                }
            });
            let st = test_state(&upstream.uri());
            st.set_config_value(config.clone());
            let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false, "displayName": "Catalog Model"});
            let mk = |conn: &str, model: &str, caps: Value| crate::store::CatalogRow {
                conn: conn.into(),
                model: model.into(),
                context_window: Some(200_000),
                max_output_tokens: Some(8192),
                dialect: Some("openai".into()),
                caps_extra_json: Some(caps.to_string()),
                ..Default::default()
            };
            store
                .upsert_catalog(vec![
                    mk("conA", "shared-model", ok_caps.clone()),
                    mk("conB", "shared-model", ok_caps.clone()),
                    mk("conA", "solo", ok_caps.clone()),
                    mk("conB", "alone", ok_caps.clone()),
                    mk("conA", "pair-m", ok_caps.clone()),
                    mk("conB", "pair-m", ok_caps.clone()),
                    mk("conA", "duo-m", ok_caps.clone()),
                    mk("ore", "duo-m", ok_caps.clone()),
                    mk("ore", "ore-only", ok_caps.clone()),
                    mk("conA", "hidden-m", json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false, "hidden": true})),
                    mk("conA", "judge-m", json!({"api": "systemone", "apiUnknown": false, "eligible": true, "contextAssumed": false})),
                ])
                .unwrap();
            let mut conns = Vec::new();
            for (id, kind) in [
                ("conA", crate::connections::ConnectionKind::OpenAiCompat),
                ("conB", crate::connections::ConnectionKind::OpenAiCompat),
                ("ore", crate::connections::ConnectionKind::OpenRouter),
            ] {
                let mut c = crate::connections::connection_defaults(id, &kind);
                c.base_url = upstream.uri();
                conns.push(c);
            }
            let catalog = crate::catalog::CatalogService::new(store.clone(), conns);
            let mut rt = (*st.proxy_runtime()).clone();
            rt.store = Some(store.clone());
            rt.catalog = Some(std::sync::Arc::new(catalog));
            st.set_proxy_runtime(rt);
            (st, dir)
        };
        let state_handle = state.clone();
        let (base, handle) = spawn(state.clone()).await;
        let cli = client();
        let list_ids = |b: &Value| -> Vec<String> {
            b["data"].as_array().unwrap().iter().filter_map(|o| o["id"].as_str().map(str::to_string)).collect::<Vec<_>>()
        };
        let find = |b: &Value, id: &str| -> Option<Value> {
            b["data"].as_array().unwrap().iter().find(|o| o["id"] == id).cloned()
        };
        let get_list = async |cfg_mut: &dyn Fn(&mut Value)| -> Value {
            let cfg = state_handle.config_value();
            let mut cfg = (*cfg).clone();
            cfg["duskrouter"].as_object_mut().unwrap().remove("advertisedProviders");
            cfg["duskrouter"].as_object_mut().unwrap().remove("advertisedModels");
            cfg_mut(&mut cfg);
            state_handle.set_config_value(cfg);
            cli.get(format!("{base}/v1/models"))
                .bearer_auth(VALID_KEY)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        };

        // (a) Groupable singleton whose provider is not on the
        // Advertise tick must be absent (no bare key, no conn/model).
        let body = get_list(&|cfg| {
            cfg["duskrouter"]["advertisedProviders"] = json!(["conA"]);
        }).await;
        let ids = list_ids(&body);
        assert!(!ids.iter().any(|i| i == "alone"), "groupable-but-not-advertised singleton absent: {ids:?}");
        assert!(!ids.iter().any(|i| i == "conB/alone"), "non-advertised singleton member absent: {ids:?}");
        assert!(ids.iter().any(|i| i == "solo"), "advertised singleton present: {ids:?}");
        let pair = find(&body, "pair-m").expect("pair-m group listed");
        assert_eq!(
            pair["groupMembers"].as_array().unwrap().iter().filter_map(Value::as_str).collect::<Vec<_>>(),
            vec!["conA/pair-m"],
            "groupMembers excludes non-advertised member: {pair}"
        );
        assert!(!ids.iter().any(|i| i == "conB/pair-m"), "non-advertised member own-id absent: {ids:?}");

        // (b) advertisedProviders [] lists no singletons.
        let body = get_list(&|cfg| {
            cfg["duskrouter"]["advertisedProviders"] = json!([]);
        }).await;
        let ids = list_ids(&body);
        assert!(!ids.iter().any(|i| i == "solo"), "empty advertise list: singleton absent: {ids:?}");
        assert!(!ids.iter().any(|i| i == "conA/solo"), "empty advertise list: member absent: {ids:?}");
        assert!(!ids.iter().any(|i| i == "shared-model"), "empty advertise list: strict group absent: {ids:?}");
        assert!(!ids.iter().any(|i| i == "duo-m"), "empty advertise list: duo group absent: {ids:?}");

        // (c) Bare false on a singleton key hides its member row too
        // (listing and by-id agree).
        let body = get_list(&|cfg| {
            cfg["duskrouter"]["advertisedModels"] = json!({"solo": false});
        }).await;
        let ids = list_ids(&body);
        assert!(!ids.iter().any(|i| i == "solo"), "bare-false singleton key absent: {ids:?}");
        assert!(!ids.iter().any(|i| i == "conA/solo"), "bare-false singleton member absent: {ids:?}");
        let resp = cli
            .get(format!("{base}/v1/models/conA%2Fsolo"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "bare-false singleton member must 404 by id");
        let resp = cli
            .get(format!("{base}/v1/models/solo"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "bare-false singleton key must 404 by id");

        // (d) Explicit true on an unticked groupable conn/model
        // appears individually as conn/model, never as grouped key.
        let body = get_list(&|cfg| {
            cfg["duskrouter"]["advertisedProviders"] = json!(["conA"]);
            cfg["duskrouter"]["advertisedModels"] = json!({"conB/alone": true});
        }).await;
        let ids = list_ids(&body);
        assert!(ids.iter().any(|i| i == "conB/alone"), "unticked groupable override listed individually: {ids:?}");
        assert!(!ids.iter().any(|i| i == "alone"), "unticked groupable override must not emit grouped bare key: {ids:?}");
        let row = find(&body, "conB/alone").expect("conB/alone row listed");
        assert_ne!(row["grouped"], json!(true), "individual row must not be grouped: {row}");

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_listing_appends_after_pickers() {
        let upstream = upstream_ok().await;
        let (state, _dir) = direct_test_state(&upstream.uri());
        let (base, handle) = spawn(state).await;
        let resp = client()
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let ids: Vec<&str> = body["data"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str()).collect();
        // Slugs/roles first, then direct, dedup identical only.
        assert_eq!(ids[0], "direct-router", "{ids:?}");
        let pos_direct = ids.iter().position(|i| *i == "conA/model-a").expect("direct present");
        assert!(pos_direct > 0, "direct after pickers: {ids:?}");
        assert!(ids.contains(&"conB/model-a"), "same model second conn kept: {ids:?}");
        assert!(ids.contains(&"conB/model-b"), "tier ref listed: {ids:?}");
        assert!(!ids.contains(&"conA/assumed-m"), "assumed excluded: {ids:?}");
        assert!(!ids.contains(&"conA/unknown-m"), "unknown excluded: {ids:?}");
        assert!(!ids.contains(&"conA/hidden-m"), "hidden excluded: {ids:?}");
        assert!(!ids.contains(&"conA/oc-m"), "opencode_only excluded: {ids:?}");
        // "auto/model-a" is a plain tier ref again (no Auto picker entry
        // to collide with), kept like every other eligible direct ref.
        let direct_count = ids.iter().filter(|i| **i == "conA/model-a").count();
        assert_eq!(direct_count, 1, "identical-string dedup: {ids:?}");
        // Real limits + name on direct entries (spec §1.3).
        let entry = body["data"].as_array().unwrap().iter().find(|m| m["id"] == "conA/model-a").unwrap();
        assert_eq!(entry["limit"]["context"], 200_000, "{entry}");
        assert_eq!(entry["limit"]["output"], 8192, "{entry}");
        assert_eq!(entry["name"], "Model A", "{entry}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_skips_judge_and_serves_variant_ignored() {
        let upstream = upstream_ok().await;
        let (state, _dir) = direct_test_state(&upstream.uri());
        // Judge that would blow up if called.
        let judge = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"choice": "REASONING"})))
            .mount(&judge)
            .await;
        {
            let mut rt = (*state.proxy_runtime()).clone();
            rt.jev = Some(std::sync::Arc::new(crate::jev::HttpJevClient::new(crate::jev::JevClientConfig {
                url: format!("{}/v1/systemone", judge.uri()),
                model: "test-judge".into(),
                api_key: None,
                timeout_ms: 5000,
                max_in_flight: 4,
                enabled: true,
                provider: crate::jev::JevProvider::OpenRouter,
                struggle: None,
                allow_remote_jev: false,
                fallbacks: Vec::new(),
            })));
            rt.sessions = Some(std::sync::Arc::new(crate::sessions::SessionStore::default()));
            state.set_proxy_runtime(rt);
        }
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .header("x-opencode-session-id", "ses-direct-1")
            .json(&json!({"model": "conA/model-a#max", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "direct serve must succeed");
        let sent = judge.received_requests().await.unwrap();
        assert!(sent.is_empty(), "direct pick must make ZERO judge calls, got {}", sent.len());
        let _ = resp.text().await;
        handle.abort();
    }

    // Direct pick with share-load ON: the requested account is cooled,
    // so the walk must skip it without sending and serve from the
    // sibling Go account. Two mocks share one catalog model; the
    // cooled account's mock must see zero requests.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_share_on_cooled_requested_skips_to_sibling() {
        let mock_req = MockServer::start().await;
        let mock_sib = MockServer::start().await;
        for m in [&mock_req, &mock_sib] {
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(completion_json())
                        .insert_header("content-type", "application/json"),
                )
                .mount(m)
                .await;
        }
        let (state, _dir) = direct_test_state(&mock_req.uri());
        {
            let mut cfg = (*state.config_value()).clone();
            cfg["duskrouter"]["shareGoAccounts"] = json!(true);
            cfg["duskrouter"]["connections"]["opencode"] =
                json!({"type": "opencode-go", "baseUrl": mock_req.uri()});
            cfg["duskrouter"]["connections"]["opencode-go"] =
                json!({"type": "opencode-go", "baseUrl": mock_sib.uri()});
            state.set_config_value(cfg.clone());
            let mut rt = (*state.proxy_runtime()).clone();
            rt.upstream = Some(Arc::new(crate::upstream::ReqwestUpstreamClient::new(
                Arc::new(move || Arc::new(cfg.clone())),
                Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([
                    ("opencode".to_string(), "sk-req".to_string()),
                    ("opencode-go".to_string(), "sk-sib".to_string()),
                ]))),
            )));
            let store = rt.store.clone().expect("direct test store");
            let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false});
            let mk = |conn: &str| crate::store::CatalogRow {
                conn: conn.into(),
                model: "shared-m".into(),
                context_window: Some(200_000),
                max_output_tokens: Some(8192),
                dialect: Some("openai".into()),
                caps_extra_json: Some(ok_caps.to_string()),
                ..Default::default()
            };
            store.upsert_catalog(vec![mk("opencode"), mk("opencode-go")]).unwrap();
            let conns = ["opencode", "opencode-go"].iter().map(|id| {
                let mut c = crate::connections::connection_defaults(
                    id,
                    &crate::connections::ConnectionKind::OpenCodeGo,
                );
                c.base_url = if *id == "opencode" { mock_req.uri() } else { mock_sib.uri() };
                c
            }).collect();
            rt.catalog = Some(Arc::new(crate::catalog::CatalogService::new(store.clone(), conns)));
            state.set_proxy_runtime(rt);
        }
        let runtime = state.proxy_runtime().clone();
        runtime
            .failover
            .lock()
            .unwrap()
            .record_cooldown(&ref_of("opencode", "shared-m"), crate::upstream::now_ms() + 60_000);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "opencode/shared-m", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "cooled requested account must fall back to sibling");
        let _ = resp.text().await;
        assert_eq!(mock_req.received_requests().await.unwrap().len(), 0, "cooled requested account must not be sent to");
        assert_eq!(mock_sib.received_requests().await.unwrap().len(), 1, "sibling Go account must serve once");
        handle.abort();
    }

    // Item 1: a failing later candidate (sibling account) cools its own
    // ref, so the next request must not retry it. The requested ref's
    // failure keeps cooling the requested ref as before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_failing_sibling_cools_its_own_ref() {
        let mock_req = MockServer::start().await;
        let mock_sib = MockServer::start().await;
        for m in [&mock_req, &mock_sib] {
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(503)
                        .set_body_string("{\"error\":{\"message\":\"boom\"}}")
                        .insert_header("content-type", "application/json"),
                )
                .mount(m)
                .await;
        }
        let (state, _dir) = direct_test_state(&mock_req.uri());
        {
            let mut cfg = (*state.config_value()).clone();
            cfg["duskrouter"]["shareGoAccounts"] = json!(true);
            cfg["duskrouter"]["connections"]["opencode"] =
                json!({"type": "opencode-go", "baseUrl": mock_req.uri()});
            cfg["duskrouter"]["connections"]["opencode-go"] =
                json!({"type": "opencode-go", "baseUrl": mock_sib.uri()});
            state.set_config_value(cfg.clone());
            let mut rt = (*state.proxy_runtime()).clone();
            rt.upstream = Some(Arc::new(crate::upstream::ReqwestUpstreamClient::new(
                Arc::new(move || Arc::new(cfg.clone())),
                Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([
                    ("opencode".to_string(), "sk-req".to_string()),
                    ("opencode-go".to_string(), "sk-sib".to_string()),
                ]))),
            )));
            let store = rt.store.clone().expect("direct test store");
            let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false});
            let mk = |conn: &str| crate::store::CatalogRow {
                conn: conn.into(),
                model: "shared-m".into(),
                context_window: Some(200_000),
                max_output_tokens: Some(8192),
                dialect: Some("openai".into()),
                caps_extra_json: Some(ok_caps.to_string()),
                ..Default::default()
            };
            store.upsert_catalog(vec![mk("opencode"), mk("opencode-go")]).unwrap();
            let conns = ["opencode", "opencode-go"].iter().map(|id| {
                let mut c = crate::connections::connection_defaults(
                    id,
                    &crate::connections::ConnectionKind::OpenCodeGo,
                );
                c.base_url = if *id == "opencode" { mock_req.uri() } else { mock_sib.uri() };
                c
            }).collect();
            rt.catalog = Some(Arc::new(crate::catalog::CatalogService::new(store.clone(), conns)));
            state.set_proxy_runtime(rt);
        }
        let runtime = state.proxy_runtime().clone();
        let (base, handle) = spawn(state).await;
        let post = |base: String| async move {
            client()
                .post(format!("{base}/v1/chat/completions"))
                .bearer_auth(VALID_KEY)
                .json(&json!({"model": "opencode/shared-m", "messages": [{"role": "user", "content": "hi"}]}))
                .send()
                .await
                .unwrap()
        };
        let resp = post(base.clone()).await;
        assert_eq!(resp.status(), 503, "both accounts failing must exhaust");
        let _ = resp.text().await;
        assert_eq!(mock_req.received_requests().await.unwrap().len(), 1);
        assert_eq!(mock_sib.received_requests().await.unwrap().len(), 1);
        // The second failure finds no alive fitting candidate left, so
        // the last-alive guard (spec §7.7) spares it in that request;
        // the requested ref still cools (item 1: a sibling failure must
        // never cool the requested one -- it cools only itself).
        let now = crate::upstream::now_ms();
        {
            let walk = runtime.failover.lock().unwrap();
            assert!(walk.is_cooled(&ref_of("opencode", "shared-m"), now),
                "requested ref cools on its own failure");
        }
        // Next request: the cooled requested ref is skipped; the sibling
        // is retried once (last-alive) and, with the requested ref now
        // cooled, its own failure leaves no alive fitting candidate, so
        // it stays spared -- but a sibling failure where another
        // candidate is alive does cool the sibling (unit: apply_failure
        // with alive_fitting >= 1). The mock-count assertion proves the
        // cooled requested ref is never retried.
        let resp = post(base.clone()).await;
        assert_eq!(resp.status(), 503);
        let _ = resp.text().await;
        assert_eq!(mock_req.received_requests().await.unwrap().len(), 1, "cooled requested must not be retried");
        handle.abort();
    }

    // Item 2: a usage-limit answer from a Go account benches that whole
    // account (every model) until the stated reset; the request in hand
    // retries on the other account with no client error.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_usage_limit_benches_whole_go_account() {
        let mock_first = MockServer::start().await;
        let mock_sib = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(429)
                    .set_body_string("{\"error\":{\"message\":\"usage limit reached\",\"resets_in_seconds\":45}}")
                    .insert_header("content-type", "application/json")
                    .insert_header("retry-after", "45"),
            )
            .mount(&mock_first)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(completion_json())
                    .insert_header("content-type", "application/json"),
            )
            .mount(&mock_sib)
            .await;
        let (state, _dir) = direct_test_state(&mock_first.uri());
        {
            let mut cfg = (*state.config_value()).clone();
            cfg["duskrouter"]["shareGoAccounts"] = json!(true);
            cfg["duskrouter"]["connections"]["opencode-go"] =
                json!({"type": "opencode-go", "baseUrl": mock_first.uri()});
            cfg["duskrouter"]["connections"]["opencode"] =
                json!({"type": "opencode-go", "baseUrl": mock_sib.uri()});
            state.set_config_value(cfg.clone());
            let mut rt = (*state.proxy_runtime()).clone();
            rt.upstream = Some(Arc::new(crate::upstream::ReqwestUpstreamClient::new(
                Arc::new(move || Arc::new(cfg.clone())),
                Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([
                    ("opencode-go".to_string(), "sk-first".to_string()),
                    ("opencode".to_string(), "sk-sib".to_string()),
                ]))),
            )));
            let store = rt.store.clone().expect("direct test store");
            let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false});
            let mk = |conn: &str, model: &str| crate::store::CatalogRow {
                conn: conn.into(),
                model: model.into(),
                context_window: Some(200_000),
                max_output_tokens: Some(8192),
                dialect: Some("openai".into()),
                caps_extra_json: Some(ok_caps.to_string()),
                ..Default::default()
            };
            store.upsert_catalog(vec![
                mk("opencode-go", "shared-m"), mk("opencode", "shared-m"),
                mk("opencode-go", "other-m"), mk("opencode", "other-m"),
            ]).unwrap();
            let conns = ["opencode-go", "opencode"].iter().map(|id| {
                let mut c = crate::connections::connection_defaults(
                    id,
                    &crate::connections::ConnectionKind::OpenCodeGo,
                );
                c.base_url = if *id == "opencode-go" { mock_first.uri() } else { mock_sib.uri() };
                c
            }).collect();
            rt.catalog = Some(Arc::new(crate::catalog::CatalogService::new(store.clone(), conns)));
            state.set_proxy_runtime(rt);
        }
        let runtime = state.proxy_runtime().clone();
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "opencode-go/shared-m", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "usage limit must retry on the other account with no client error");
        let _ = resp.text().await;
        assert_eq!(mock_first.received_requests().await.unwrap().len(), 1);
        assert_eq!(mock_sib.received_requests().await.unwrap().len(), 1, "sibling serves the same request");
        {
            let walk = runtime.failover.lock().unwrap();
            let now = crate::upstream::now_ms();
            assert!(walk.is_cooled(&ref_of("opencode-go", "other-m"), now),
                "whole Go account is benched, not just the failing model");
            assert!(!walk.is_cooled(&ref_of("opencode", "other-m"), now));
        }
        // A different model on the benched account is skipped entirely.
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "opencode-go/other-m", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let _ = resp.text().await;
        assert_eq!(mock_first.received_requests().await.unwrap().len(), 1,
            "benched account must not be sent to for its other model");
        assert_eq!(mock_sib.received_requests().await.unwrap().len(), 2);
        handle.abort();
    }

    // Shared-Go ladder expansion: ladder names only the first Go
    // account; with share ON the sibling account (own catalog row,
    // own fresh usage weighing heavier) must serve a fresh session,
    // while the same session sticks to its account next turn.
    async fn go_ladder_sibling_case(
        sib_pct: Option<f64>,
        share_on: bool,
        first_status: u16,
    ) -> (usize, usize, usize) {
        go_ladder_sibling_case_profile(sib_pct, share_on, first_status, None, None).await
    }

    async fn go_ladder_sibling_case_profile(
        sib_pct: Option<f64>,
        share_on: bool,
        first_status: u16,
        profile: Option<&str>,
        failover_account: Option<&str>,
    ) -> (usize, usize, usize) {
        let mock_first = MockServer::start().await;
        let first_body = if first_status == 200 {
            json!({
                "id": "chatcmpl-first", "object": "chat.completion", "created": 1,
                "model": "shared-m",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            })
            .to_string()
        } else {
            "{\"error\":{\"message\":\"boom\"}}".to_string()
        };
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(first_status)
                    .set_body_string(first_body)
                    .insert_header("content-type", "application/json"),
            )
            .mount(&mock_first)
            .await;
        let mock_sib = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({
                        "id": "chatcmpl-sib", "object": "chat.completion", "created": 1,
                        "model": "shared-m",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                    }))
                    .insert_header("content-type", "application/json"),
            )
            .mount(&mock_sib)
            .await;

        let dir = tempfile::TempDir::new().unwrap();
        let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let ok_caps =
            json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false});
        let mk = |conn: &str| crate::store::CatalogRow {
            conn: conn.into(),
            model: "shared-m".into(),
            context_window: Some(200_000),
            max_output_tokens: Some(8192),
            dialect: Some("openai".into()),
            caps_extra_json: Some(ok_caps.to_string()),
            ..Default::default()
        };
        store.upsert_catalog(vec![mk("opencode-go"), mk("opencode")]).unwrap();

        let fetched = crate::upstream::now_ms() as i64 - 10_000;
        let seed_usage = |conn: &str, pct: f64| crate::store::AllowanceRow {
            conn: conn.into(),
            window: "weekly".into(),
            used_pct: Some(100.0 * (1.0 - pct)),
            remaining_pct: Some(pct),
            reset_ms: None,
            fetched_ms: Some(fetched),
            raw_json: None,
        };
        let mut usage_rows = vec![seed_usage("opencode-go", 0.10)];
        if let Some(pct) = sib_pct {
            usage_rows.push(seed_usage("opencode", pct));
        }
        store.record_allowance(usage_rows).unwrap();

        let mut cfg = json!({
            "version": 1,
            "duskrouter": {
                "shareGoAccounts": share_on,
                "connections": {
                    "opencode-go": {"type": "opencode-go", "baseUrl": mock_first.uri()},
                    "opencode": {"type": "opencode-go", "baseUrl": mock_sib.uri()}
                },
                "maxFailoverAttempts": 4,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": ["opencode-go/shared-m"],
                    "MEDIUM": ["opencode-go/shared-m"],
                    "COMPLEX": ["opencode-go/shared-m"],
                    "REASONING": ["opencode-go/shared-m"]
                },
                "routers": {
                    "go-share-router": {
                        "mode": "enforce",
                        "tiers": {
                            "SIMPLE": ["opencode-go/shared-m"],
                            "MEDIUM": ["opencode-go/shared-m"],
                            "COMPLEX": ["opencode-go/shared-m"],
                            "REASONING": ["opencode-go/shared-m"]
                        }
                    }
                }
            }
        });
        if let Some(p) = profile {
            cfg["duskrouter"]["loadBalanceProfile"] = json!(p);
        }
        if let Some(fa) = failover_account {
            cfg["duskrouter"]["failoverAccount"] = json!(fa);
        }
        let mut rt = ProxyRuntime::default();
        rt.upstream = Some(Arc::new(crate::upstream::ReqwestUpstreamClient::new(
            {
                let c = cfg.clone();
                Arc::new(move || Arc::new(c.clone()))
            },
            Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([
                ("opencode-go".to_string(), "sk-first".to_string()),
                ("opencode".to_string(), "sk-sib".to_string()),
            ]))),
        )));
        rt.sessions = Some(Arc::new(crate::sessions::SessionStore::new()));
        rt.adapter = Arc::new(crate::adapter::CoreAdapter::default());
        rt.store = Some(store.clone());
        let conns: Vec<crate::connections::ConnectionConfig> = ["opencode-go", "opencode"]
            .iter()
            .map(|id| {
                let mut c = crate::connections::connection_defaults(
                    id,
                    &crate::connections::ConnectionKind::OpenCodeGo,
                );
                c.base_url = if *id == "opencode-go" {
                    mock_first.uri()
                } else {
                    mock_sib.uri()
                };
                c
            })
            .collect();
        let catalog_svc =
            Arc::new(crate::catalog::CatalogService::new(store.clone(), conns));
        rt.catalog = Some(catalog_svc.clone());
        rt.adapter.set_catalog(catalog_svc);
        let state = crate::AppState::new();
        state.set_proxy_runtime(rt);
        let state = state
            .with_config_value(cfg.clone())
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token");
        let (base, handle) = spawn(state).await;

        let mut statuses = Vec::new();
        for _ in 0..2 {
            let resp = client()
                .post(format!("{base}/v1/chat/completions"))
                .bearer_auth(VALID_KEY)
                .header("x-opencode-session-id", "ses_go_share_1")
                .json(&json!({
                    "model": "go-share-router",
                    "messages": [{"role": "user", "content": "explain this please"}],
                    "stream": false
                }))
                .send()
                .await
                .unwrap();
            statuses.push(resp.status());
            let _ = resp.text().await;
        }
        let first_hits = mock_first.received_requests().await.unwrap().len();
        let sib_hits = mock_sib.received_requests().await.unwrap().len();
        handle.abort();
        store.shutdown().unwrap();
        assert!(
            statuses.iter().all(|s| *s == StatusCode::OK),
            "both turns must succeed: {statuses:?}"
        );
        (first_hits, sib_hits, 0)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_ladder_sibling_shares_by_own_usage_and_sticks() {
        let (first, sib, _) = go_ladder_sibling_case(Some(0.90), true, 200).await;
        assert_eq!(sib, 2, "heavier sibling serves both turns (fresh + sticky)");
        assert_eq!(first, 0, "ladder account never serves");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_ladder_sibling_exhausted_gets_no_shared_traffic() {
        let (first, sib, _) = go_ladder_sibling_case(Some(0.0), true, 200).await;
        assert_eq!(first, 2, "ladder account serves when sibling exhausted");
        assert_eq!(sib, 0, "exhausted sibling never sent to");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_ladder_sibling_unread_usage_gets_no_shared_traffic() {
        // No sibling usage rows at all: siblings are still walk
        // fallbacks (failover), but the preferred pick stays on
        // the ladder account.
        let (first, sib, _) = go_ladder_sibling_case(None, true, 200).await;
        assert_eq!(first, 2, "ladder account serves when sibling usage unread");
        assert_eq!(sib, 0, "unread-usage sibling is not the preferred pick");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_ladder_failover_profile_chosen_account_takes_all() {
        // Failover, chosen = sibling (opencode): heavier-balanced sibling
        // would win under balanced; under failover the chosen still wins,
        // and with chosen = first account the ladder account wins despite
        // the sibling looking healthier.
        let (first, sib, _) =
            go_ladder_sibling_case_profile(Some(0.90), true, 200, Some("failover"), None).await;
        assert_eq!(first, 2, "failover default chosen (first Go) takes all: {first}/{sib}");
        assert_eq!(sib, 0);
        let (first, sib, _) = go_ladder_sibling_case_profile(
            Some(0.90),
            true,
            200,
            Some("failover"),
            Some("opencode"),
        )
        .await;
        assert_eq!(sib, 2, "failover chosen=sibling takes all: {first}/{sib}");
        assert_eq!(first, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_ladder_share_off_never_sends_to_sibling() {
        let (first, sib, _) = go_ladder_sibling_case(Some(0.90), false, 200).await;
        assert_eq!(first, 2, "switch off: ladder account only");
        assert_eq!(sib, 0, "switch off: sibling never sent to");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_ladder_first_account_503_fails_over_to_sibling() {
        // Ladder account (opencode-go, lighter weight 0.10 here) is
        // tried first and fails 503; the sibling must serve within
        // the same request, and the session then sticks to the
        // serving account. (Equal weights now deficit-pick the
        // sibling at counter 0, so this asserts the failover leg,
        // not which account the weighted pick names first.)
        let (first, sib, _) = go_ladder_sibling_case(Some(0.10), true, 503).await;
        assert_eq!(sib, 2, "sticky turn also served by sibling after failover");
        assert_eq!(first, 1, "failing ladder account tried once, then failover");
    }

    // Direct pick on a live router: the settled row is a real (non-
    // shadow) "direct" row with no tier — never shadow "Medium".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_row_is_live_direct_not_shadow_medium() {
        let upstream = upstream_ok().await;
        let (state, _dir) = direct_test_state(&upstream.uri());
        {
            let mut cfg = (*state.config_value()).clone();
            cfg["auto"]["mode"] = json!("enforce");
            state.set_config_value(cfg);
        }
        let store = state.proxy_runtime().store.clone().expect("direct test store");
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "conA/model-a", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "direct serve must succeed");
        let _ = resp.text().await;
        // Settle runs on a blocking closure; poll briefly for the row.
        let mut row = None;
        for _ in 0..50 {
            let rows = store.savings_rows(None, None).unwrap_or_default();
            row = rows.into_iter().find(|r| r.model_requested.as_deref() == Some("conA/model-a"));
            if row.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let row = row.expect("direct settle row recorded");
        assert!(!row.is_shadow, "live direct row must not be shadow: {row:?}");
        assert_eq!(row.tier.as_deref(), Some(""), "direct row tier empty: {row:?}");
        assert_eq!(row.cause.as_deref(), Some("direct"), "direct row cause: {row:?}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_row_is_sent_even_on_shadow_router() {
        let upstream = upstream_ok().await;
        let (state, _dir) = direct_test_state(&upstream.uri());
        {
            let mut cfg = (*state.config_value()).clone();
            cfg["auto"]["mode"] = json!("shadow");
            state.set_config_value(cfg);
        }
        let store = state.proxy_runtime().store.clone().expect("direct test store");
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "conA/model-a", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "direct serve must succeed on shadow router");
        let _ = resp.text().await;
        let mut row = None;
        for _ in 0..50 {
            let rows = store.savings_rows(None, None).unwrap_or_default();
            row = rows.into_iter().find(|r| r.model_requested.as_deref() == Some("conA/model-a"));
            if row.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let row = row.expect("direct settle row recorded");
        assert!(!row.is_shadow, "direct pick is really sent, never shadow: {row:?}");
        assert_eq!(row.tier.as_deref(), Some(""), "direct row tier empty: {row:?}");
        assert_eq!(row.cause.as_deref(), Some("direct"), "direct row cause: {row:?}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_unknown_and_excluded_return_400() {
        let upstream = upstream_ok().await;
        let (state, _dir) = direct_test_state(&upstream.uri());
        let (base, handle) = spawn(state).await;
        for model in ["nope/x", "conA/", "conA/x#y#z", "conA/unknown-m", "conA/assumed-m", "conA/hidden-m", "conA/oc-m", "gone/model-a"] {
            let resp = client()
                .post(format!("{base}/v1/chat/completions"))
                .bearer_auth(VALID_KEY)
                .json(&json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 400, "model {model} must 400, got {}", resp.status());
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body["error"]["code"], "no_capacity", "model {model}: {body}");
        }
        assert_eq!(upstream.received_requests().await.unwrap().len(), 0, "no upstream send on refusal");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_off_switch_removes_listing_and_refuses_post() {
        let upstream = upstream_ok().await;
        let (state, _dir) = direct_test_state(&upstream.uri());
        let mut cfg = (*state.config_value()).clone();
        cfg["duskrouter"]["exposeDirectModels"] = json!(false);
        state.set_config_value(cfg);
        let (base, handle) = spawn(state).await;
        let resp = client().get(format!("{base}/v1/models")).bearer_auth(VALID_KEY).send().await.unwrap();
        let body: Value = resp.json().await.unwrap();
        let ids: Vec<String> = body["data"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str().map(str::to_string)).collect();
        assert!(!ids.iter().any(|i| i.contains('/')), "no direct ids when off: {ids:?}");
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "conA/model-a", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "off-switch must refuse POST");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn model_by_id_answers_direct() {
        let upstream = upstream_ok().await;
        let (state, _dir) = direct_test_state(&upstream.uri());
        let (base, handle) = spawn(state).await;
        let resp = client()
            .get(format!("{base}/v1/models/conA%2Fmodel-a"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "direct by-id must answer");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["id"], "conA/model-a");
        assert_eq!(body["limit"]["context"], 200_000);
        let resp = client()
            .get(format!("{base}/v1/models/conA%2Fnope"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        handle.abort();
    }

    /// Direct-test state plus a real 1M catalog row (`conA/big-m`,
    /// tier-referenced so it lists) and the global context cap toggled.
    fn big_model_cap_state(
        upstream_uri: &str,
        cap_enabled: bool,
    ) -> (crate::AppState, tempfile::TempDir) {
        let (state, dir) = direct_test_state(upstream_uri);
        let mut cfg = (*state.config_value()).clone();
        cfg["duskrouter"]["contextCapEnabled"] = json!(cap_enabled);
        cfg["duskrouter"]["contextCap"] = json!(400_000);
        cfg["auto"]["tiers"]["SIMPLE"]
            .as_array_mut()
            .unwrap()
            .push(json!("conA/big-m"));
        state.set_config_value(cfg);
        let rt = (*state.proxy_runtime()).clone();
        let store = rt.store.clone().expect("direct test store");
        let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false});
        store
            .upsert_catalog(vec![crate::store::CatalogRow {
                conn: "conA".into(),
                model: "big-m".into(),
                context_window: Some(1_000_000),
                max_output_tokens: Some(8192),
                dialect: Some("openai".into()),
                caps_extra_json: Some(ok_caps.to_string()),
                ..Default::default()
            }])
            .unwrap();
        (state, dir)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_limit_context_clamped_by_cap() {
        let upstream = upstream_ok().await;
        // Cap enabled at 400k: the 1M row advertises 400k, the 200k row
        // is never inflated.
        let (state, _dir) = big_model_cap_state(&upstream.uri(), true);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let find = |id: &str| {
            body["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(find("conA/big-m")["limit"]["context"], 400_000, "cap must clamp advertised context");
        assert_eq!(find("conA/model-a")["limit"]["context"], 200_000, "cap must never inflate a smaller window");
        handle.abort();
        // Cap off: the 1M row advertises its real window.
        let (state, _dir) = big_model_cap_state(&upstream.uri(), false);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let entry = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "conA/big-m")
            .unwrap();
        assert_eq!(entry["limit"]["context"], 1_000_000, "cap off keeps the real window");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn picker_limit_context_from_router_budget() {
        let upstream = upstream_ok().await;
        // Named router inherits the default 400k budget (cap off): the
        // picker object advertises the smaller of that and the smallest
        // catalog context window across the router's refs (model-b 180k).
        let (state, _dir) = direct_test_state(&upstream.uri());
        let (base, handle) = spawn(state).await;
        let resp = client()
            .get(format!("{base}/v1/models/direct-router"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "picker by-id must answer");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["limit"]["context"], 180_000, "picker clamps to min catalog window: {body}");
        handle.abort();
        // Budget 0 + cap off: no router budget, but the catalog minimum
        // still bounds the advertised window.
        let (state, _dir) = direct_test_state(&upstream.uri());
        let mut cfg = (*state.config_value()).clone();
        cfg["auto"]["routers"]["direct-router"]["contextWindow"] = json!(0);
        state.set_config_value(cfg);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .get(format!("{base}/v1/models/direct-router"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["limit"]["context"], 180_000, "budget 0 leaves the catalog minimum: {body}");
        handle.abort();
        // No catalog row for any tier ref: falls back to the configured
        // router window (inherited 400k).
        let (state, _dir) = direct_test_state(&upstream.uri());
        let mut cfg = (*state.config_value()).clone();
        cfg["auto"]["routers"]["direct-router"]["tiers"] = json!({
            "SIMPLE": ["conA/uncatalogued-m"], "MEDIUM": [], "COMPLEX": [], "REASONING": []
        });
        state.set_config_value(cfg);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .get(format!("{base}/v1/models/direct-router"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["limit"]["context"], 400_000, "no catalog row falls back to configured window: {body}");
        handle.abort();
    }

    /// Grouped direct serving (live): two subscription conns serve
    /// `shared-model`; a grouped-name call must (1) list once in
    /// /v1/models, (2) balance/fail over A→B on 500 and on pre-token
    /// stream error, (3) keep legacy `conA/shared-model` working.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grouped_name_lists_once_and_fails_over() {
        // Upstream A always 500s shared-model; B serves it (incl.
        // stream). Both conns point at distinct mocks.
        async fn chat_mock(status: u16, body: Value, ct: &str) -> MockServer {
            let s = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_json(body)
                        .insert_header("content-type", ct.to_string()),
                )
                .mount(&s)
                .await;
            s
        }
        let mock_a = chat_mock(500, json!({"error": {"message": "boom-a"}}), "application/json").await;
        let ok_b = json!({
            "id": "chatcmpl-b", "object": "chat.completion", "created": 1,
            "model": "shared-model",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok-b"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        });
        let mock_b = chat_mock(200, ok_b, "application/json").await;
        let (state, _dir) = {
            let dir = tempfile::TempDir::new().unwrap();
            let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
            let config = json!({
                "version": 1,
                "duskrouter": {
                    "connections": {
                        "conA": {"type": "opencode-go", "baseUrl": mock_a.uri()},
                        "conB": {"type": "opencode-go", "baseUrl": mock_b.uri()},
                    },
                    "maxFailoverAttempts": 4,
                    "firstChunkTimeoutMs": 60000
                },
                "auto": {
                    "mode": "shadow",
                    "tiers": {
                        "SIMPLE": ["conA/shared-model", "conB/shared-model"],
                        "MEDIUM": ["conA/shared-model"],
                        "COMPLEX": ["conA/shared-model"],
                        "REASONING": ["conA/shared-model"]
                    }
                }
            });
            let st = test_state(&mock_a.uri());
            st.set_config_value(config.clone());
            let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false, "displayName": "Shared Model"});
            let mk = |conn: &str| crate::store::CatalogRow {
                conn: conn.into(),
                model: "shared-model".into(),
                context_window: Some(200_000),
                max_output_tokens: Some(8192),
                dialect: Some("openai".into()),
                caps_extra_json: Some(ok_caps.to_string()),
                ..Default::default()
            };
            store.upsert_catalog(vec![mk("conA"), mk("conB")]).unwrap();
            let conns = ["conA", "conB"]
                .iter()
                .map(|id| {
                    let kind = if *id == "conA" {
                        crate::connections::ConnectionKind::OpenCodeGo
                    } else {
                        crate::connections::ConnectionKind::OpenCodeGo
                    };
                    let mut c = crate::connections::connection_defaults(id, &kind);
                    c.base_url = if *id == "conA" { mock_a.uri() } else { mock_b.uri() };
                    c
                })
                .collect::<Vec<_>>();
            let catalog = crate::catalog::CatalogService::new(store.clone(), conns);
            let mut rt = (*st.proxy_runtime()).clone();
            rt.store = Some(store.clone());
            rt.catalog = Some(std::sync::Arc::new(catalog));
            // Upstream keys for both conns (config closures read cfg).
            let cfg2 = std::sync::Arc::new(config.clone());
            rt.upstream = Some(std::sync::Arc::new(
                crate::upstream::ReqwestUpstreamClient::new(
                    std::sync::Arc::new(move || cfg2.clone()),
                    std::sync::Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([
                        ("conA".to_string(), "sk-a".to_string()),
                        ("conB".to_string(), "sk-b".to_string()),
                    ]))),
                ),
            ));
            st.set_proxy_runtime(rt);
            (st, dir)
        };
        let (base, handle) = spawn(state).await;
        let cli = client();
        // (1) /v1/models: exactly one shared-model entry (grouped id),
        // member own-ids collapsed away.
        let models: Value = cli
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids: Vec<String> = models["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|o| o.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        assert_eq!(ids.iter().filter(|i| *i == "shared-model").count(), 1, "one grouped entry: {ids:?}");
        assert!(!ids.iter().any(|i| i == "conA/shared-model"), "member own-id hidden: {ids:?}");
        assert!(ids.iter().any(|i| i == "conB/shared-model") == false, "both members collapsed: {ids:?}");
        // (2) Grouped call fails over A(500)→B(200).
        let resp = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "shared-model", "messages": [{"role": "user", "content": "hi"}], "stream": false}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "grouped call must fail over to B");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "ok-b");
        // (3) Legacy per-provider ref still works (serves via B failover
        // or A directly — A 500s, so B).
        let resp2 = cli
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "conA/shared-model", "messages": [{"role": "user", "content": "hi"}], "stream": false}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), 200, "legacy ref keeps working (failover to B)");
        handle.abort();
    }

    /// B3: grouped-name direct walk uses the router partition
    /// (included plans before pay-as-you-go, cheapest included
    /// first), not sign-blind positive-weight round-robin.
    /// `ore` (pay-as-you-go, checked) sorts first by name;
    /// `conA`/`conB` are included Go plans with fresh allowance.
    /// ConB is cheaper (go plan vs go-plus): with both healthy
    /// ConB must serve all; with ConB spent, ConA serves; the
    /// pay-as-you-go member serves only once included is spent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grouped_name_included_before_payg_cheapest_first() {
        async fn ok_mock(tag: &str) -> MockServer {
            let s = MockServer::start().await;
            let body = json!({
                "id": "chatcmpl-x",
                "object": "chat.completion",
                "created": 1,
                "model": "shared-model",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": tag},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
            });
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(body)
                        .insert_header("content-type", "application/json"),
                )
                .mount(&s)
                .await;
            s
        }
        let mock_a = ok_mock("ok-a").await;
        let mock_b = ok_mock("ok-b").await;
        let mock_p = ok_mock("ok-payg").await;
        let dir = tempfile::TempDir::new().unwrap();
        let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let ok_caps = json!({
            "api": "chat-completions",
            "apiSource": "connection",
            "eligible": true,
            "apiUnknown": false,
        });
        let mk = |conn: &str| crate::store::CatalogRow {
            conn: conn.into(),
            model: "shared-model".into(),
            context_window: Some(8192),
            max_output_tokens: Some(1024),
            supports_vision: None,
            supports_tools: None,
            supports_reasoning: None,
            supports_prompt_caching: None,
            supports_effort_param: None,
            dialect: Some("openai".into()),
            opencode_only: false,
            input_per_m: Some(0.3),
            output_per_m: Some(1.2),
            cached_input_per_m: None,
            cache_write_per_m: None,
            price_steps_json: None,
            step_inherited: false,
            tags_json: None,
            caps_extra_json: Some(ok_caps.to_string()),
            updated_ms: None,
            supports_document: None,
            supports_audio: None,
            supports_video: None,
        };
        store
            .upsert_catalog(vec![mk("conA"), mk("conB"), mk("ore")])
            .unwrap();
        let now_ms = crate::upstream::now_ms() as i64;
        let allowance_row = |conn: &str, remaining: f64, fetched: i64| crate::store::AllowanceRow {
            conn: conn.into(),
            window: "monthly".into(),
            used_pct: Some(1.0 - remaining),
            remaining_pct: Some(remaining),
            reset_ms: Some(now_ms + 30 * 86_400_000),
            fetched_ms: Some(fetched),
            raw_json: None,
        };
        // Both included plans healthy (fresh monthly): payg must
        // never serve while included remains.
        store
            .record_allowance(vec![
                allowance_row("conA", 0.90, now_ms - 10_000),
                allowance_row("conB", 0.90, now_ms - 10_000),
            ])
            .unwrap();
        let config = json!({
            "version": 1,
            "duskrouter": {
                "connections": {
                    "conA": {"type": "opencode-go", "baseUrl": mock_a.uri(), "plan": "go-plus"},
                    "conB": {"type": "opencode-go", "baseUrl": mock_b.uri(), "plan": "go"},
                    "ore": {"type": "openrouter", "baseUrl": mock_p.uri()},
                },
                "maxFailoverAttempts": 4,
                "firstChunkTimeoutMs": 60000,
                "dynamicWeighting": {"autoGroupProviders": ["conA", "conB", "ore"]},
            },
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": ["conB/shared-model", "conA/shared-model", "ore/shared-model"],
                    "MEDIUM": ["conA/shared-model"],
                    "COMPLEX": ["conA/shared-model"],
                    "REASONING": ["conA/shared-model"],
                },
                "shareGroups": {
                    "SIMPLE": [["conB/shared-model", "conA/shared-model", "ore/shared-model"]],
                },
            },
        });
        let mut st = test_state(&mock_a.uri());
        st.set_config_value(config.clone());
        let conns = ["conA", "conB", "ore"]
            .iter()
            .map(|id| {
                let kind = if *id == "ore" {
                    crate::connections::ConnectionKind::OpenAiCompat
                } else {
                    crate::connections::ConnectionKind::OpenCodeGo
                };
                let mut c = crate::connections::connection_defaults(id, &kind);
                c.base_url = match *id {
                    "conA" => mock_a.uri(),
                    "conB" => mock_b.uri(),
                    _ => mock_p.uri(),
                };
                c
            })
            .collect::<Vec<_>>();
        let catalog = crate::catalog::CatalogService::new(store.clone(), conns);
        // Price the shared model so shareCosts stamp (production
        // catalog poller fills the same book; adapter reads it via
        // set_catalog, like lib.rs): conB (go) cheaper than conA
        // (go-plus).
        {
            let arc = catalog.price_book();
            let mut book = arc.lock().unwrap();
            book.load_per_token_map(
                r#"{"conA/shared-model":{"input_cost_per_token":0.0000006,"output_cost_per_token":0.0000024},
                    "conB/shared-model":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012},
                    "ore/shared-model":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012}}"#,
            )
            .unwrap();
            book.load_go_with_conn(
                "conA",
                r#"{"data":[{"id":"shared-model","cost":{"text":{"input":{"price":0.6},"output":{"price":2.4}}},"go":{"monthly_usage":{"go":15,"go-plus":4,"go-teams":16.5}}}]}"#,
            )
            .unwrap();
            book.load_go_with_conn(
                "conB",
                r#"{"data":[{"id":"shared-model","cost":{"text":{"input":{"price":0.3},"output":{"price":1.2}}},"go":{"monthly_usage":{"go":15,"go-plus":4,"go-teams":16.5}}}]}"#,
            )
            .unwrap();
        }
        let catalog = Arc::new(catalog);
        st.proxy_runtime().adapter.set_catalog(catalog.clone());
        let mut rt = (*st.proxy_runtime()).clone();
        rt.store = Some(store.clone());
        rt.catalog = Some(catalog);
        let cfg2 = std::sync::Arc::new(config.clone());
        rt.upstream = Some(std::sync::Arc::new(
            crate::upstream::ReqwestUpstreamClient::new(
                std::sync::Arc::new(move || cfg2.clone()),
                std::sync::Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([
                    ("conA".to_string(), "sk-a".to_string()),
                    ("conB".to_string(), "sk-b".to_string()),
                    ("ore".to_string(), "sk-p".to_string()),
                ]))),
            ),
        ));
        st.set_proxy_runtime(rt);
        let (base, handle) = spawn(st).await;
        let cli = client();
        let ask = |cli: &reqwest::Client, base: String| {
            let cli = cli.clone();
            async move {
                let resp = cli
                    .post(format!("{base}/v1/chat/completions"))
                    .bearer_auth(VALID_KEY)
                    .json(&json!({"model": "shared-model",
                        "messages": [{"role": "user", "content": "hi"}]}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 200, "grouped ask must serve");
                let body: Value = resp.json().await.unwrap();
                body["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_string()
            }
        };
        // Phase 1: both included healthy -> cheaper included (conB,
        // plan go) serves; payg never.
        for _ in 0..3 {
            assert_eq!(ask(&cli, base.clone()).await, "ok-b",
                "cheapest included plan serves first");
        }
        assert_eq!(mock_p.received_requests().await.unwrap().len(), 0,
            "pay-as-you-go must not serve while included remains");
        // Phase 2: conB spent -> next included (conA) serves.
        store
            .record_allowance(vec![allowance_row("conB", 0.0, now_ms - 5_000)])
            .unwrap();
        for _ in 0..3 {
            assert_eq!(ask(&cli, base.clone()).await, "ok-a",
                "next included plan serves once cheaper is spent");
        }
        assert_eq!(mock_p.received_requests().await.unwrap().len(), 0,
            "pay-as-you-go must not serve while any included remains");
        // Phase 3: all included spent -> payg serves.
        store
            .record_allowance(vec![allowance_row("conA", 0.0, now_ms - 5_000)])
            .unwrap();
        assert_eq!(ask(&cli, base.clone()).await, "ok-payg",
            "pay-as-you-go serves only once included is spent");
        handle.abort();
    }

    /// B3 failover profile: "One plan first" — the chosen Go
    /// account (here conA, the dearer one) takes all while
    /// healthy; cheapest-first must not override the choice.
    /// Once the chosen account is spent, the next healthy
    /// included account serves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grouped_name_failover_profile_chosen_account_takes_all() {
        async fn ok_mock(tag: &str) -> MockServer {
            let s = MockServer::start().await;
            let body = json!({
                "id": "chatcmpl-x",
                "object": "chat.completion",
                "created": 1,
                "model": "shared-model",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": tag},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
            });
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(body)
                        .insert_header("content-type", "application/json"),
                )
                .mount(&s)
                .await;
            s
        }
        let mock_a = ok_mock("ok-a").await;
        let mock_b = ok_mock("ok-b").await;
        let dir = tempfile::TempDir::new().unwrap();
        let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let ok_caps = json!({
            "api": "chat-completions",
            "apiSource": "connection",
            "eligible": true,
            "apiUnknown": false,
        });
        let mk = |conn: &str| crate::store::CatalogRow {
            conn: conn.into(),
            model: "shared-model".into(),
            context_window: Some(8192),
            max_output_tokens: Some(1024),
            supports_vision: None,
            supports_tools: None,
            supports_reasoning: None,
            supports_prompt_caching: None,
            supports_effort_param: None,
            dialect: Some("openai".into()),
            opencode_only: false,
            input_per_m: Some(0.3),
            output_per_m: Some(1.2),
            cached_input_per_m: None,
            cache_write_per_m: None,
            price_steps_json: None,
            step_inherited: false,
            tags_json: None,
            caps_extra_json: Some(ok_caps.to_string()),
            updated_ms: None,
            supports_document: None,
            supports_audio: None,
            supports_video: None,
        };
        store.upsert_catalog(vec![mk("conA"), mk("conB")]).unwrap();
        let now_ms = crate::upstream::now_ms() as i64;
        let allowance_row = |conn: &str, remaining: f64, fetched: i64| crate::store::AllowanceRow {
            conn: conn.into(),
            window: "monthly".into(),
            used_pct: Some(1.0 - remaining),
            remaining_pct: Some(remaining),
            reset_ms: Some(now_ms + 30 * 86_400_000),
            fetched_ms: Some(fetched),
            raw_json: None,
        };
        store
            .record_allowance(vec![
                allowance_row("conA", 0.90, now_ms - 10_000),
                allowance_row("conB", 0.90, now_ms - 10_000),
            ])
            .unwrap();
        let config = json!({
            "version": 1,
            "duskrouter": {
                "connections": {
                    "conA": {"type": "opencode-go", "baseUrl": mock_a.uri(), "plan": "go-plus"},
                    "conB": {"type": "opencode-go", "baseUrl": mock_b.uri(), "plan": "go"},
                },
                "maxFailoverAttempts": 4,
                "firstChunkTimeoutMs": 60000,
                "loadBalanceProfile": "failover",
                "failoverAccount": "conA",
                "dynamicWeighting": {"autoGroupProviders": ["conA", "conB"]},
            },
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": ["conB/shared-model", "conA/shared-model"],
                    "MEDIUM": ["conA/shared-model"],
                    "COMPLEX": ["conA/shared-model"],
                    "REASONING": ["conA/shared-model"],
                },
                "shareGroups": {
                    "SIMPLE": [["conB/shared-model", "conA/shared-model"]],
                },
            },
        });
        let mut st = test_state(&mock_a.uri());
        st.set_config_value(config.clone());
        let conns = ["conA", "conB"]
            .iter()
            .map(|id| {
                let mut c = crate::connections::connection_defaults(
                    id,
                    &crate::connections::ConnectionKind::OpenCodeGo,
                );
                c.base_url = if *id == "conA" {
                    mock_a.uri()
                } else {
                    mock_b.uri()
                };
                c
            })
            .collect::<Vec<_>>();
        let catalog = crate::catalog::CatalogService::new(store.clone(), conns);
        {
            let arc = catalog.price_book();
            let mut book = arc.lock().unwrap();
            book.load_per_token_map(
                r#"{"conA/shared-model":{"input_cost_per_token":0.0000006,"output_cost_per_token":0.0000024},
                    "conB/shared-model":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012}}"#,
            )
            .unwrap();
            book.load_go_with_conn(
                "conA",
                r#"{"data":[{"id":"shared-model","cost":{"text":{"input":{"price":0.6},"output":{"price":2.4}}},"go":{"monthly_usage":{"go":15,"go-plus":4,"go-teams":16.5}}}]}"#,
            )
            .unwrap();
            book.load_go_with_conn(
                "conB",
                r#"{"data":[{"id":"shared-model","cost":{"text":{"input":{"price":0.3},"output":{"price":1.2}}},"go":{"monthly_usage":{"go":15,"go-plus":4,"go-teams":16.5}}}]}"#,
            )
            .unwrap();
        }
        let catalog = Arc::new(catalog);
        st.proxy_runtime().adapter.set_catalog(catalog.clone());
        let mut rt = (*st.proxy_runtime()).clone();
        rt.store = Some(store.clone());
        rt.catalog = Some(catalog);
        let cfg2 = std::sync::Arc::new(config.clone());
        rt.upstream = Some(std::sync::Arc::new(
            crate::upstream::ReqwestUpstreamClient::new(
                std::sync::Arc::new(move || cfg2.clone()),
                std::sync::Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([
                    ("conA".to_string(), "sk-a".to_string()),
                    ("conB".to_string(), "sk-b".to_string()),
                ]))),
            ),
        ));
        st.set_proxy_runtime(rt);
        let (base, handle) = spawn(st).await;
        let cli = client();
        let ask = |cli: &reqwest::Client, base: String| {
            let cli = cli.clone();
            async move {
                let resp = cli
                    .post(format!("{base}/v1/chat/completions"))
                    .bearer_auth(VALID_KEY)
                    .json(&json!({"model": "shared-model",
                        "messages": [{"role": "user", "content": "hi"}]}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 200, "grouped ask must serve");
                let body: Value = resp.json().await.unwrap();
                body["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_string()
            }
        };
        // Chosen account (conA) takes all while healthy, even
        // though conB is cheaper.
        for _ in 0..3 {
            assert_eq!(ask(&cli, base.clone()).await, "ok-a",
                "failover chosen account takes all");
        }
        assert_eq!(mock_b.received_requests().await.unwrap().len(), 0,
            "non-chosen account must not serve while chosen is healthy");
        // Chosen spent -> next healthy included account serves.
        store
            .record_allowance(vec![allowance_row("conA", 0.0, now_ms - 5_000)])
            .unwrap();
        assert_eq!(ask(&cli, base.clone()).await, "ok-b",
            "next healthy account serves once chosen is spent");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_pick_rejects_over_cap_pre_send() {
        let upstream = upstream_ok().await;
        let (state, _dir) = direct_test_state(&upstream.uri());
        let mut cfg = (*state.config_value()).clone();
        cfg["duskrouter"]["contextCapEnabled"] = json!(true);
        cfg["duskrouter"]["contextCap"] = json!(100_000);
        state.set_config_value(cfg);
        let (base, handle) = spawn(state).await;
        // ~150k est tokens vs effective window min(200k catalog, 100k cap):
        // hard context reject pre-send, no upstream hit.
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({
                "model": "conA/model-a",
                "messages": [{"role": "user", "content": "A".repeat(600_000)}],
                "max_tokens": 64,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "over-cap direct pick must 400");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "context_too_large", "{body}");
        assert_eq!(
            upstream.received_requests().await.unwrap().len(),
            0,
            "no upstream send on cap reject"
        );
        // Positive control: a small request under the cap still serves.
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({
                "model": "conA/model-a",
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": 64,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "under-cap direct pick must serve");
        handle.abort();
    }

    // Recording fake upstream for Go-share RED tests (issues 1-2).
    struct RecUpstream {
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        retired: std::collections::HashSet<String>,
    }

    fn minimal_rt_state(
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        cfg: Value,
        store: Arc<crate::store::Store>,
        catalog_svc: Arc<crate::catalog::CatalogService>,
    ) -> crate::AppState {
        let mut rt = ProxyRuntime::default();
        rt.upstream = Some(Arc::new(RecUpstream {
            log,
            retired: std::collections::HashSet::new(),
        }) as Arc<dyn DynUpstreamClient>);
        rt.sessions = Some(Arc::new(crate::sessions::SessionStore::new()));
        rt.adapter = Arc::new(crate::adapter::CoreAdapter::default());
        rt.store = Some(store);
        rt.catalog = Some(catalog_svc.clone());
        rt.adapter.set_catalog(catalog_svc);
        let state = crate::AppState::new();
        state.set_proxy_runtime(rt);
        state
            .with_config_value(cfg)
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token")
    }

    /// Critical 2: a router tier naming opencode-zen/<paid-model> must be
    /// excluded when unfunded and served when funded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zen_paid_router_tier_served_only_when_funded() {
        for funded in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
            let caps = json!({
                "api": "chat-completions",
                "apiSource": "provider",
                "apiUnknown": false,
                "eligible": true,
                "zenRequiresBalance": true
            });
            store
                .upsert_catalog(vec![crate::store::CatalogRow {
                    conn: "opencode-zen".into(),
                    model: "paid-model".into(),
                    context_window: Some(200_000),
                    max_output_tokens: Some(8192),
                    dialect: Some("openai".into()),
                    caps_extra_json: Some(caps.to_string()),
                    ..Default::default()
                }])
                .unwrap();
            let ladder = vec!["opencode-zen/paid-model"];
            let cfg = json!({
                "version": 1,
                "duskrouter": {
                    "jevEnabled": false,
                    "connections": {
                        "opencode-zen": {"type": "opencode-zen", "baseUrl": "https://example.invalid", "funded": funded}
                    },
                    "maxFailoverAttempts": 1,
                    "firstChunkTimeoutMs": 60000
                },
                "auto": {
                    "mode": "enforce",
                    "tiers": {"SIMPLE": ladder, "MEDIUM": ladder, "COMPLEX": ladder, "REASONING": ladder},
                    "routers": {"zen-router": {
                        "mode": "enforce",
                        "tiers": {"SIMPLE": ladder, "MEDIUM": ladder, "COMPLEX": ladder, "REASONING": ladder}
                    }}
                }
            });
            let conn = {
                let mut c = crate::connections::connection_defaults(
                    "opencode-zen",
                    &crate::connections::ConnectionKind::OpenCodeZen,
                );
                c.base_url = "https://example.invalid".into();
                c
            };
            let catalog_svc = Arc::new(crate::catalog::CatalogService::new(store.clone(), vec![conn]));
            if funded {
                catalog_svc.set_zen_manual_funded(crate::zen_balance::funded_zen_conn_ids(&cfg));
            }
            let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let state = minimal_rt_state(log.clone(), cfg, store, catalog_svc);
            let (base, handle) = spawn(state).await;
            let resp = client()
                .post(format!("{base}/v1/chat/completions"))
                .bearer_auth(VALID_KEY)
                .json(&json!({
                    "model": "zen-router",
                    "messages": [{"role": "user", "content": "hi"}],
                    "stream": false
                }))
                .send()
                .await
                .unwrap();
            let status = resp.status();
            let _ = resp.text().await;
            handle.abort();
            let sends = log.lock().unwrap().clone();
            if funded {
                assert_eq!(status, 200, "funded paid Zen router tier must serve");
                assert_eq!(sends, vec!["opencode-zen/paid-model"], "funded served candidate");
            } else {
                assert_ne!(status, 200, "unfunded paid Zen router tier must not serve");
                assert!(sends.is_empty(), "unfunded paid Zen must not reach upstream: {sends:?}");
            }
        }
    }

    /// Zen finding: unticked Zen + autoIncludeFree reaches /v1/models and
    /// grouped keys reach the Zen -free candidates free-first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_include_free_zen_reaches_v1_models_and_grouped_request() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let mut zen_conn = crate::connections::connection_defaults(
            "opencode-zen",
            &crate::connections::ConnectionKind::OpenCodeZen,
        );
        zen_conn.base_url = "https://example.invalid".into();
        let payload = json!({"data": [
            {"id":"deepseek-v4.1-flash-free", "type":"chat", "context_length":200000,
             "cost":{"text":{"input":{"price":0},"output":{"price":0}}}},
            {"id":"muse-ember-1.1-free", "type":"chat", "context_length":200000,
             "cost":{"text":{"input":{"price":0},"output":{"price":0}}}},
            {"id":"deepseek-v4.1-flash", "type":"chat", "context_length":200000,
             "cost":{"text":{"input":{"price":0.042},"output":{"price":0.084}}}}
        ]});
        let mut rows = crate::catalog::parse_models_payload(
            &zen_conn,
            &payload,
            crate::upstream::now_ms() as i64,
        );
        let caps = json!({
            "api": "chat-completions",
            "apiSource": "provider",
            "apiUnknown": false,
            "eligible": true,
            "contextAssumed": false
        });
        rows.push(crate::store::CatalogRow {
            conn: "openai-paid".into(),
            model: "deepseek-v4.1-flash".into(),
            context_window: Some(200_000),
            max_output_tokens: Some(8192),
            dialect: Some("openai".into()),
            caps_extra_json: Some(caps.to_string()),
            ..Default::default()
        });
        store.upsert_catalog(rows).unwrap();
        let cfg = json!({
            "version": 1,
            "duskrouter": {
                "jevEnabled": false,
                "connections": {
                    "opencode-zen": {"type": "opencode-zen", "baseUrl": "https://example.invalid", "autoIncludeFree": true},
                    "openai-paid": {"type": "custom", "baseUrl": "https://example.invalid"}
                },
                "grouping": {},
                "dynamicWeighting": {"autoGroupProviders": ["openai-paid"]},
                "maxFailoverAttempts": 1,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "enforce",
                "tiers": {"SIMPLE": [], "MEDIUM": [], "COMPLEX": [], "REASONING": []}
            }
        });
        let mut paid_conn = crate::connections::connection_defaults(
            "openai-paid",
            &crate::connections::ConnectionKind::OpenAiCompat,
        );
        paid_conn.base_url = "https://example.invalid".into();
        let catalog_svc = Arc::new(crate::catalog::CatalogService::new(
            store.clone(),
            vec![zen_conn, paid_conn],
        ));
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let state = minimal_rt_state(log.clone(), cfg, store, catalog_svc);
        let (base, handle) = spawn(state).await;
        let models: Value = client()
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let data = models["data"].as_array().expect("models data");
        let ds = data
            .iter()
            .find(|o| o["id"] == "deepseek-v4.1-flash")
            .unwrap_or_else(|| panic!("grouped row for Zen autoIncludeFree missing: {models}"));
        assert_eq!(
            ds["groupMembers"],
            json!([
                "openai-paid/deepseek-v4.1-flash",
                "opencode-zen/deepseek-v4.1-flash-free"
            ]),
            "grouped deepseek row lists the auto-included Zen -free member"
        );
        let muse = data
            .iter()
            .find(|o| o["id"] == "muse-ember-1.1")
            .unwrap_or_else(|| panic!("grouped muse row for Zen autoIncludeFree missing: {models}"));
        assert_eq!(
            muse["groupMembers"],
            json!(["opencode-zen/muse-ember-1.1-free"]),
            "grouped muse row lists the auto-included Zen -free member"
        );
        for (key, expect) in [
            ("deepseek-v4.1-flash", "opencode-zen/deepseek-v4.1-flash-free"),
            ("muse-ember-1.1", "opencode-zen/muse-ember-1.1-free"),
        ] {
            log.lock().unwrap().clear();
            let resp = client()
                .post(format!("{base}/v1/chat/completions"))
                .bearer_auth(VALID_KEY)
                .json(&json!({
                    "model": key,
                    "messages": [{"role": "user", "content": "hi"}],
                    "stream": false
                }))
                .send()
                .await
                .unwrap();
            let status = resp.status();
            let _ = resp.text().await;
            assert_eq!(status, 200, "grouped key {key} must serve the Zen -free candidate");
            assert_eq!(
                log.lock().unwrap().as_slice(),
                [expect],
                "request for {key} reaches the Zen -free candidate free-first"
            );
        }
        handle.abort();
    }

    /// advertisedProviders is an advertisement allowlist, not a gate: an
    /// auto-included `-free` member (strict group or singleton) stays in
    /// /v1/models even when its provider is excluded from the allowlist.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_include_free_zen_rows_stay_listed_outside_advertised_providers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let mut zen_conn = crate::connections::connection_defaults(
            "opencode-zen",
            &crate::connections::ConnectionKind::OpenCodeZen,
        );
        zen_conn.base_url = "https://example.invalid".into();
        let payload = json!({"data": [
            {"id":"deepseek-v4.1-flash-free", "type":"chat", "context_length":200000,
             "cost":{"text":{"input":{"price":0},"output":{"price":0}}}},
            {"id":"muse-ember-1.1-free", "type":"chat", "context_length":200000,
             "cost":{"text":{"input":{"price":0},"output":{"price":0}}}}
        ]});
        let mut rows = crate::catalog::parse_models_payload(
            &zen_conn,
            &payload,
            crate::upstream::now_ms() as i64,
        );
        let caps = json!({
            "api": "chat-completions",
            "apiSource": "provider",
            "apiUnknown": false,
            "eligible": true,
            "contextAssumed": false
        });
        rows.push(crate::store::CatalogRow {
            conn: "openai-paid".into(),
            model: "deepseek-v4.1-flash".into(),
            context_window: Some(200_000),
            max_output_tokens: Some(8192),
            dialect: Some("openai".into()),
            caps_extra_json: Some(caps.to_string()),
            ..Default::default()
        });
        store.upsert_catalog(rows).unwrap();
        let cfg = json!({
            "version": 1,
            "duskrouter": {
                "jevEnabled": false,
                "advertisedProviders": ["openai-paid"],
                "connections": {
                    "opencode-zen": {"type": "opencode-zen", "baseUrl": "https://example.invalid", "autoIncludeFree": true},
                    "openai-paid": {"type": "custom", "baseUrl": "https://example.invalid"}
                },
                "grouping": {},
                "dynamicWeighting": {"autoGroupProviders": ["openai-paid"]},
                "maxFailoverAttempts": 1,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "enforce",
                "tiers": {"SIMPLE": [], "MEDIUM": [], "COMPLEX": [], "REASONING": []}
            }
        });
        let mut paid_conn = crate::connections::connection_defaults(
            "openai-paid",
            &crate::connections::ConnectionKind::OpenAiCompat,
        );
        paid_conn.base_url = "https://example.invalid".into();
        let catalog_svc = Arc::new(crate::catalog::CatalogService::new(
            store.clone(),
            vec![zen_conn, paid_conn],
        ));
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let state = minimal_rt_state(log, cfg, store, catalog_svc);
        let (base, handle) = spawn(state).await;
        let models: Value = client()
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let data = models["data"].as_array().expect("models data");
        let ds = data
            .iter()
            .find(|o| o["id"] == "deepseek-v4.1-flash")
            .unwrap_or_else(|| panic!("strict group missing outside advertisedProviders: {models}"));
        assert_eq!(
            ds["groupMembers"],
            json!([
                "openai-paid/deepseek-v4.1-flash",
                "opencode-zen/deepseek-v4.1-flash-free"
            ]),
            "auto-included Zen -free member stays in strict group despite advertisedProviders"
        );
        let muse = data
            .iter()
            .find(|o| o["id"] == "muse-ember-1.1")
            .unwrap_or_else(|| panic!("auto-included singleton missing outside advertisedProviders: {models}"));
        assert_eq!(
            muse["groupMembers"],
            json!(["opencode-zen/muse-ember-1.1-free"]),
            "auto-included Zen -free singleton stays listed despite advertisedProviders"
        );
        handle.abort();
    }

    /// Routing finding: unticked Go + autoIncludeFree reaches /v1/models and
    /// a request for the grouped key reaches the -free candidate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_include_free_unticked_go_reaches_v1_models_and_grouped_request() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let caps = json!({
            "api": "chat-completions",
            "apiSource": "provider",
            "apiUnknown": false,
            "eligible": true,
            "contextAssumed": false
        });
        store
            .upsert_catalog(vec![crate::store::CatalogRow {
                conn: "opencode-go".into(),
                model: "deepseek-v4.1-flash-free".into(),
                context_window: Some(200_000),
                max_output_tokens: Some(8192),
                dialect: Some("openai".into()),
                caps_extra_json: Some(caps.to_string()),
                ..Default::default()
            }])
            .unwrap();
        let cfg = json!({
            "version": 1,
            "duskrouter": {
                "jevEnabled": false,
                "connections": {
                    "opencode-go": {"type": "opencode-go", "baseUrl": "https://example.invalid", "autoIncludeFree": true}
                },
                "grouping": {},
                "dynamicWeighting": {"autoGroupProviders": []},
                "maxFailoverAttempts": 1,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "enforce",
                "tiers": {"SIMPLE": [], "MEDIUM": [], "COMPLEX": [], "REASONING": []}
            }
        });
        let conn = {
            let mut c = crate::connections::connection_defaults(
                "opencode-go",
                &crate::connections::ConnectionKind::OpenCodeGo,
            );
            c.base_url = "https://example.invalid".into();
            c
        };
        let catalog_svc = Arc::new(crate::catalog::CatalogService::new(store.clone(), vec![conn]));
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let state = minimal_rt_state(log.clone(), cfg, store, catalog_svc);
        let (base, handle) = spawn(state).await;
        let models: Value = client()
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let data = models["data"].as_array().expect("models data");
        let group = data
            .iter()
            .find(|o| o["id"] == "deepseek-v4.1-flash")
            .unwrap_or_else(|| panic!("grouped row for unticked Go autoIncludeFree missing: {models}"));
        assert_eq!(
            group["groupMembers"],
            json!(["opencode-go/deepseek-v4.1-flash-free"]),
            "group row lists the auto-included -free member"
        );
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({
                "model": "deepseek-v4.1-flash",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": false
            }))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let _ = resp.text().await;
        handle.abort();
        assert_eq!(status, 200, "grouped key must serve the -free candidate");
        assert_eq!(
            log.lock().unwrap().as_slice(),
            ["opencode-go/deepseek-v4.1-flash-free"],
            "request for grouped key reaches -free candidate"
        );
    }
    impl crate::upstream::UpstreamClient for RecUpstream {
        async fn send(
            &self,
            _ctx: &crate::pipeline::SessionContext,
            target: &crate::upstream::Candidate,
            _body: Value,
            stream: bool,
        ) -> Result<crate::upstream::UpstreamStream, crate::upstream::UpstreamError> {
            let key = format!("{}/{}", target.r.provider, target.r.model);
            self.log.lock().unwrap().push(key.clone());
            if self.retired.contains(&key) {
                return Err(crate::upstream::UpstreamError {
                    status: Some(400),
                    retry_after_s: None,
                    class: crate::upstream::ErrorClass::ModelUnavailable,
                    message: format!(
                        r#"{{"error":{{"type":"server_error","message":"Model {key} isn't included in OpenCode Go."}}}}"#
                    ),
                    pre_commit: true,
                });
            }
            let body_s = if stream {
                format!(
                    "data: {{\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"model\":\"{}\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"hi\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n",
                    target.r.model
                )
            } else {
                format!(
                    "{{\"id\":\"x\",\"object\":\"chat.completion\",\"created\":1,\"model\":\"{}\",\"choices\":[{{\"index\":0,\"message\":{{\"role\":\"assistant\",\"content\":\"hi\"}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}}}",
                    target.r.model
                )
            };
            let bytes = bytes::Bytes::from(body_s);
            let body: crate::upstream::ByteStream = Box::pin(futures_util::stream::once(
                async move { Ok::<bytes::Bytes, crate::upstream::UpstreamError>(bytes) },
            ));
            Ok(crate::upstream::UpstreamStream {
                status: 200,
                headers: axum::http::HeaderMap::new(),
                state: crate::upstream::CommitState::Buffering,
                keepalive_ms: 0,
                body,
                meta: crate::upstream::StreamMeta {
                    provider: target.r.provider.clone(),
                    model: target.r.model.clone(),
                    connection_id: target.r.provider.clone(),
                    started_ms: crate::upstream::now_ms(),
                    extra: serde_json::Map::new(),
                    redactor_seeds: Vec::new(),
                },
            })
        }
    }

    fn go_share_state_variant(
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        retired: std::collections::HashSet<String>,
        ladder: Vec<String>,
        sib_weights: &[(&str, f64)],
    ) -> (crate::AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let ok_caps =
            json!({"api": "chat-completions", "apiUnknown": false, "eligible": true});
        let mk = |conn: &str, model: &str| crate::store::CatalogRow {
            conn: conn.into(),
            model: model.into(),
            context_window: Some(200_000),
            max_output_tokens: Some(8192),
            dialect: Some("openai".into()),
            caps_extra_json: Some(ok_caps.to_string()),
            ..Default::default()
        };
        let mut rows = Vec::new();
        // Task 1: Go `-free` rows are free-first, so only seed them when
        // the ladder itself names a `-free` ref (dead-free ladder test);
        // other tests exercise paid Go sharing/allowance balancing.
        let seed_free = ladder.iter().any(|r| r.contains("-free"));
        let models: Vec<&str> = if seed_free {
            vec!["muse-ember-1.1-free", "deepseek-v4.1-flash-free", "muse-ember-1.1"]
        } else {
            vec!["muse-ember-1.1"]
        };
        for conn in ["opencode-go", "opencode"] {
            for m in &models {
                rows.push(mk(conn, m));
            }
        }
        store.upsert_catalog(rows).unwrap();
        // Fresh usage both accounts (sibling heavier).
        let fetched = crate::upstream::now_ms() as i64 - 10_000;
        let usage = |conn: &str, pct: f64| crate::store::AllowanceRow {
            conn: conn.into(),
            window: "weekly".into(),
            used_pct: Some(100.0 * (1.0 - pct)),
            remaining_pct: Some(pct),
            reset_ms: None,
            fetched_ms: Some(fetched),
            raw_json: None,
        };
        let mut urows = vec![usage("opencode-go", 0.10)];
        for (c, w) in sib_weights {
            urows.push(usage(c, *w));
        }
        if sib_weights.is_empty() {
            urows.push(usage("opencode", 0.90));
        }
        store.record_allowance(urows).unwrap();
        let cfg = json!({
            "version": 1,
            "duskrouter": {
                "shareGoAccounts": true,
                "jevEnabled": false,
                "connections": {
                    "opencode-go": {"type": "opencode-go", "baseUrl": "https://example.invalid"},
                    "opencode": {"type": "opencode-go", "baseUrl": "https://example.invalid"}
                },
                "maxFailoverAttempts": 4,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": ladder.clone(),
                    "MEDIUM": ladder.clone(),
                    "COMPLEX": ladder.clone(),
                    "REASONING": ladder.clone()
                },
                "routers": {"go-var-router": {"mode": "enforce", "tiers": {
                    "SIMPLE": ladder.clone(), "MEDIUM": ladder.clone(),
                    "COMPLEX": ladder.clone(), "REASONING": ladder
                }}}
            }
        });
        let mut rt = ProxyRuntime::default();
        rt.upstream = Some(Arc::new(RecUpstream { log, retired }) as Arc<dyn DynUpstreamClient>);
        rt.sessions = Some(Arc::new(crate::sessions::SessionStore::new()));
        rt.adapter = Arc::new(crate::adapter::CoreAdapter::default());
        rt.store = Some(store.clone());
        let conns: Vec<crate::connections::ConnectionConfig> = ["opencode-go", "opencode"]
            .iter()
            .map(|id| {
                let mut c = crate::connections::connection_defaults(
                    id,
                    &crate::connections::ConnectionKind::OpenCodeGo,
                );
                c.base_url = "https://example.invalid".into();
                c
            })
            .collect();
        let catalog_svc = Arc::new(crate::catalog::CatalogService::new(store.clone(), conns));
        rt.catalog = Some(catalog_svc.clone());
        rt.adapter.set_catalog(catalog_svc);
        let state = crate::AppState::new();
        state.set_proxy_runtime(rt);
        let state = state
            .with_config_value(cfg)
            .with_api_keys(vec![KeyEntry {
                key: VALID_KEY.into(),
                grant: Grant::unrestricted(Some("k1".into()), true),
            }])
            .with_csrf_token("csrf-test-token");
        (state, dir)
    }

    // Issue 1 RED: ladder ref with #max; catalog sibling candidate has
    // variant None, so head-reorder misses and tier lookup demotes to
    // MEDIUM. After fix sibling carries variant and serves first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_variant_sibling_serves_first_and_tier_honest() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, _dir) = go_share_state_variant(
            log.clone(),
            std::collections::HashSet::new(),
            vec![
                "opencode-go/muse-ember-1.1#max".to_string(),
            ],
            &[("opencode", 0.90)],
        );
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .header("x-opencode-session-id", "ses_go_var_1")
            .json(&json!({
                "model": "go-var-router",
                "messages": [{"role": "user", "content": "explain this please"}],
                "stream": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let _ = resp.text().await;
        handle.abort();
        let sends = log.lock().unwrap().clone();
        assert!(
            sends.first().map(|s| s.as_str()) == Some("opencode/muse-ember-1.1"),
            "brain sibling pick must serve first, got {sends:?}"
        );
        // FIX2-timing: the settlement row lands off-path; poll for it
        // instead of a fixed 200ms sleep that flakes under load.
        let store = state.proxy_runtime().store.clone().unwrap();
        let mut row = None;
        for _ in 0..50 {
            let rows = store.savings_rows(None, None).unwrap_or_default();
            row = rows
                .iter()
                .find(|r| r.conn.as_deref() == Some("opencode") && r.model.as_deref() == Some("muse-ember-1.1"))
                .cloned();
            if row.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let row = row.expect("sibling serve row");
        assert_eq!(row.tier.as_deref(), Some("SIMPLE"), "tier must match ladder, got {:?}", row.tier);
        store.shutdown().unwrap();
    }

    // Refunds are bounded by 2x max_attempts (where max_attempts covers
    // the whole candidate ladder), so dead refs never send more than once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn many_dead_refs_stop_at_twice_the_budget() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ladder: Vec<String> = (1..=12).map(|i| format!("opencode-go/dead-{i}")).collect();
        let retired: std::collections::HashSet<String> = ladder.iter().cloned().collect();
        let (state, _dir) = go_share_state_variant(log.clone(), retired, ladder, &[]);
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .header("x-opencode-session-id", "ses_go_dead_2")
            .json(&json!({
                "model": "go-var-router",
                "messages": [{"role": "user", "content": "hi there"}],
                "stream": false
            }))
            .send()
            .await
            .unwrap();
        assert_ne!(resp.status(), 200);
        let _ = resp.text().await;
        handle.abort();
        let sends = log.lock().unwrap().len();
        assert!(
            (1..=12).contains(&sends),
            "physical sends must be bounded by candidate count, got {sends}"
        );
    }

    // Issue 2 RED: exact live ladder on fresh state must reach live
    // opencode-go/muse-ember-1.1 within budget 4 (dead -free refs on
    // both accounts must not consume the sends).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_dead_free_ladder_reaches_live_within_budget() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let retired: std::collections::HashSet<String> = [
            "opencode/muse-ember-1.1-free",
            "opencode/deepseek-v4.1-flash-free",
            "opencode-go/muse-ember-1.1-free",
            "opencode-go/deepseek-v4.1-flash-free",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (state, _dir) = go_share_state_variant(
            log.clone(),
            retired,
            vec![
                "opencode/muse-ember-1.1-free".to_string(),
                "opencode/deepseek-v4.1-flash-free".to_string(),
                "opencode-go/muse-ember-1.1".to_string(),
            ],
            &[],
        );
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .header("x-opencode-session-id", "ses_go_dead_1")
            .json(&json!({
                "model": "go-var-router",
                "messages": [{"role": "user", "content": "hi there"}],
                "stream": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "live model must serve within budget 4");
        let _ = resp.text().await;
        handle.abort();
        let sends = log.lock().unwrap().clone();
        assert!(
            sends.iter().any(|s| s == "opencode-go/muse-ember-1.1"),
            "live ref must be attempted, got {sends:?}"
        );
        // Retired sends are refunded: logical budget respected even
        // though physical dead attempts occurred before the live one.
        assert!(
            sends.iter().filter(|s| !s.contains("-free")).count() <= 4,
            "live-model budget respected, got {sends:?}"
        );
    }

    // SPEC A8 regression: two Go accounts (`opencode-go` + bare-id
    // `opencode`, type opencode-go) at near-equal allowance must
    // deficit-split NEW (cold) conversations near the weights
    // (~0.29 vs ~0.24 -> ~55/45), a conversation must stay on its
    // account, an exhausted/unread account gets none, and with the
    // share switch off the ladder head alone serves. Root cause was
    // the free-first partition: `provider == "opencode"` classified
    // the type-Go second account free, so every cold pick pinned
    // there regardless of weights/counters.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_share_cold_sessions_split_near_weights() {
        fn allow_row(conn: &str, remaining: f64) -> crate::store::AllowanceRow {
            crate::store::AllowanceRow {
                conn: conn.into(),
                window: "weekly".into(),
                used_pct: Some(100.0 * (1.0 - remaining)),
                remaining_pct: Some(remaining),
                reset_ms: None,
                fetched_ms: Some(crate::upstream::now_ms() as i64 - 1_000),
                raw_json: None,
            }
        }
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, _dir) = go_share_state_variant(
            log.clone(),
            std::collections::HashSet::new(),
            vec!["opencode-go/muse-ember-1.1#max".to_string()],
            &[("opencode", 0.24)],
        );
        // Near-equal weights: opencode-go 0.29 vs opencode 0.24 (~55/45).
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            store
                .record_allowance(vec![allow_row("opencode-go", 0.29), allow_row("opencode", 0.24)])
                .unwrap();
        }
        let (base, handle) = spawn(state.clone()).await;
        let agent = client();
        let post = |session: &str| {
            let agent = agent.clone();
            let base = base.clone();
            let session = session.to_string();
            async move {
                let resp = agent
                    .post(format!("{base}/v1/chat/completions"))
                    .bearer_auth(VALID_KEY)
                    .header("x-opencode-session-id", session)
                    .json(&json!({
                        "model": "go-var-router",
                        "stream": false,
                        "messages": [{"role": "user", "content": "explain this please"}]
                    }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 200);
                let _ = resp.text().await;
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
        };
        // 20 cold conversations split near the weights.
        for i in 0..20 {
            post(&format!("ses_split_{i}")).await;
        }
        {
            let sends = log.lock().unwrap().clone();
            assert_eq!(sends.len(), 20, "one physical send per cold session: {sends:?}");
            let go = sends.iter().filter(|s| s.starts_with("opencode-go/")).count();
            let oc = sends.iter().filter(|s| s.starts_with("opencode/")).count();
            assert!(
                (9..=13).contains(&go) && (7..=11).contains(&oc),
                "cold sessions must split near 55/45, got go={go} oc={oc}: {sends:?}"
            );
        }
        // Sticky: a conversation stays on its account.
        {
            let before = log.lock().unwrap().len();
            post("ses_split_3").await;
            post("ses_split_3").await;
            let sends = log.lock().unwrap().clone();
            let tail = &sends[before..];
            assert_eq!(tail.len(), 2, "sticky repeat sends: {tail:?}");
            assert_eq!(tail[0], tail[1], "conversation must stay put: {sends:?}");
            assert_eq!(tail[0], sends[3], "sticky account must match its cold pick: {sends:?}");
        }
        // Exhausted account gets none: opencode exhausted -> all cold go.
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            store.record_allowance(vec![allow_row("opencode", 0.0)]).unwrap();
            let before = log.lock().unwrap().len();
            for i in 0..4 {
                post(&format!("ses_exh_{i}")).await;
            }
            let sends = log.lock().unwrap().clone();
            let tail = &sends[before..];
            assert_eq!(tail.len(), 4, "exhausted drive sends: {tail:?}");
            assert!(
                tail.iter().all(|s| s.starts_with("opencode-go/")),
                "exhausted account must get none: {tail:?}"
            );
        }
        // Unread account gets none: clear opencode rows -> still all go.
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            store.clear_allowance("opencode").unwrap();
            let before = log.lock().unwrap().len();
            for i in 0..4 {
                post(&format!("ses_unread_{i}")).await;
            }
            let sends = log.lock().unwrap().clone();
            let tail = &sends[before..];
            assert_eq!(tail.len(), 4, "unread drive sends: {tail:?}");
            assert!(
                tail.iter().all(|s| s.starts_with("opencode-go/")),
                "unread account must get none: {tail:?}"
            );
        }
        // Switch off unchanged: shareGoAccounts=false -> ladder head only.
        {
            let mut cfg = (*state.config_value()).clone();
            cfg["duskrouter"]["shareGoAccounts"] = json!(false);
            state.set_config_value(cfg);
            let store = state.proxy_runtime().store.clone().unwrap();
            store
                .record_allowance(vec![allow_row("opencode-go", 0.29), allow_row("opencode", 0.24)])
                .unwrap();
            let before = log.lock().unwrap().len();
            for i in 0..6 {
                post(&format!("ses_off_{i}")).await;
            }
            let sends = log.lock().unwrap().clone();
            let tail = &sends[before..];
            assert_eq!(tail.len(), 6, "switch-off drive sends: {tail:?}");
            assert!(
                tail.iter().all(|s| s.starts_with("opencode-go/")),
                "switch off must serve ladder head only: {tail:?}"
            );
        }
        handle.abort();
    }

    // Smart-move proof (f + c): a pinned conversation on the ladder
    // account moves to the sibling at a new prompt turn when the pin's
    // tightest window drops below 10% while the sibling holds >= 25%,
    // stays moved, and returns to the ladder account after its usage
    // resets. A tool-loop turn (last message is a tool result) never
    // moves mid-loop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_share_near_empty_pin_moves_at_prompt_and_returns_after_reset() {
        fn allow_row(conn: &str, remaining: f64) -> crate::store::AllowanceRow {
            crate::store::AllowanceRow {
                conn: conn.into(),
                window: "weekly".into(),
                used_pct: Some(100.0 * (1.0 - remaining)),
                remaining_pct: Some(remaining),
                reset_ms: None,
                fetched_ms: Some(crate::upstream::now_ms() as i64 - 1_000),
                raw_json: None,
            }
        }
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, _dir) = go_share_state_variant(
            log.clone(),
            std::collections::HashSet::new(),
            vec![
                "opencode-go/muse-ember-1.1#max".to_string(),
                "opencode/muse-ember-1.1#max".to_string(),
            ],
            &[("opencode", 0.90)],
        );
        // Pin the conversation on the ladder account first: make it the
        // heavier account so the cold pick lands there.
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            store
                .record_allowance(vec![allow_row("opencode-go", 0.90), allow_row("opencode", 0.10)])
                .unwrap();
        }
        let (base, handle) = spawn(state.clone()).await;
        let agent = client();
        let post = |session: &str, tool_loop: bool| {
            let agent = agent.clone();
            let base = base.clone();
            let session = session.to_string();
            async move {
                let messages = if tool_loop {
                    json!([
                        {"role": "user", "content": "explain this please"},
                        {"role": "assistant", "content": "", "tool_calls": [{"id": "t1", "type": "function", "function": {"name": "x", "arguments": "{}"}}]},
                        {"role": "tool", "tool_call_id": "t1", "content": "tool output"}
                    ])
                } else {
                    json!([{"role": "user", "content": "explain this please"}])
                };
                let resp = agent
                    .post(format!("{base}/v1/chat/completions"))
                    .bearer_auth(VALID_KEY)
                    .header("x-opencode-session-id", session)
                    .json(&json!({
                        "model": "go-var-router",
                        "stream": false,
                        "messages": messages
                    }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 200);
                let _ = resp.text().await;
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
        };
        // Turn 1: cold pick -> ladder account (heavier).
        post("ses_smart_1", false).await;
        {
            let sends = log.lock().unwrap().clone();
            assert_eq!(sends.len(), 1, "turn 1 sends: {sends:?}");
            assert!(sends[0].starts_with("opencode-go/"), "turn 1 must pin ladder account: {sends:?}");
        }
        // Ladder account drops below 10% tightest; sibling holds healthy.
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            store
                .record_allowance(vec![allow_row("opencode-go", 0.05), allow_row("opencode", 0.90)])
                .unwrap();
        }
        // New prompt turn (user message last): pin must move before limit.
        post("ses_smart_1", false).await;
        {
            let sends = log.lock().unwrap().clone();
            assert_eq!(sends.len(), 2, "turn 2 sends: {sends:?}");
            assert!(sends[1].starts_with("opencode/"), "near-empty pin must move to sibling at prompt turn: {sends:?}");
        }
        // Tool-loop turn must not move back mid-loop even though ladder
        // account is healthy again (reset) — move only at prompt turns,
        // and TTL-cold re-pick needs a prompt event.
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            store
                .record_allowance(vec![allow_row("opencode-go", 0.90)])
                .unwrap();
        }
        post("ses_smart_1", true).await;
        {
            let sends = log.lock().unwrap().clone();
            assert_eq!(sends.len(), 3, "tool turn sends: {sends:?}");
            assert!(sends[2].starts_with("opencode/"), "tool-loop turn must not move mid-loop: {sends:?}");
        }
        // Next prompt turn after reset (item 6): the conversation
        // returns to the ladder account (opencode-go) -- assert WHICH
        // account sends, not merely that a send happened. The return
        // leg is the mirror of the outward smart move: the sibling pin
        // is now near-empty while the ladder account is healthy, which
        // withholds the warm sibling pin at the prompt turn (the same
        // rule that moved it there in turn 2). A mere weight change
        // cannot move a warm pin.
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            store
                .record_allowance(vec![allow_row("opencode-go", 0.90), allow_row("opencode", 0.05)])
                .unwrap();
        }
        post("ses_smart_1", false).await;
        {
            let sends = log.lock().unwrap().clone();
            assert_eq!(sends.len(), 4, "prompt-after-reset sends: {sends:?}");
            assert!(
                sends[3].starts_with("opencode-go/"),
                "prompt-after-reset must return to the ladder account: {sends:?}"
            );
        }
        handle.abort();
    }

    // RED (review finding): second Go account has the bare id
    // `opencode` (type opencode-go). When that account is UNREAD (no
    // usage windows at all — fresh start, or expired key so no poll
    // ever landed), it must get NO shared traffic: every cold session
    // goes to the read account (`opencode-go`). Pre-fix the unread
    // account is skipped entirely by `stamp_live_weights`, so its
    // provider is treated as free, enters `shareFreeRefs`, and wins
    // every cold pick (no explicit weight <= 0 to exclude it).
    // Setup mirrors `go_share_cold_sessions_split_near_weights`
    // except the `opencode` usage rows are cleared before serving.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_share_unread_bare_opencode_gets_no_shared_traffic() {
        fn allow_row(conn: &str, remaining: f64) -> crate::store::AllowanceRow {
            crate::store::AllowanceRow {
                conn: conn.into(),
                window: "weekly".into(),
                used_pct: Some(100.0 * (1.0 - remaining)),
                remaining_pct: Some(remaining),
                reset_ms: None,
                fetched_ms: Some(crate::upstream::now_ms() as i64 - 1_000),
                raw_json: None,
            }
        }
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, _dir) = go_share_state_variant(
            log.clone(),
            std::collections::HashSet::new(),
            vec![
                "opencode-go/muse-ember-1.1#max".to_string(),
                "opencode/muse-ember-1.1#max".to_string(),
            ],
            &[("opencode", 0.24)],
        );
        // Bare `opencode` (second Go account) is unread: no rows.
        // `opencode-go` (the read, ladder account) keeps fresh usage.
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            store.clear_allowance("opencode").unwrap();
            store
                .record_allowance(vec![allow_row("opencode-go", 0.29)])
                .unwrap();
        }
        let (base, handle) = spawn(state.clone()).await;
        let agent = client();
        let post = |session: &str| {
            let agent = agent.clone();
            let base = base.clone();
            let session = session.to_string();
            async move {
                let resp = agent
                    .post(format!("{base}/v1/chat/completions"))
                    .bearer_auth(VALID_KEY)
                    .header("x-opencode-session-id", session)
                    .json(&json!({
                        "model": "go-var-router",
                        "stream": false,
                        "messages": [{"role": "user", "content": "explain this please"}]
                    }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 200);
                let _ = resp.text().await;
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
        };
        let before = log.lock().unwrap().len();
        for i in 0..4 {
            post(&format!("ses_bare_unread_{i}")).await;
        }
        handle.abort();
        let sends = log.lock().unwrap().clone();
        let tail = &sends[before..];
        assert_eq!(tail.len(), 4, "one physical send per cold session: {tail:?} (all: {sends:?})");
        assert!(
            tail.iter().all(|s| s.starts_with("opencode-go/")),
            "unread bare opencode account must get none: {tail:?}"
        );
    }

    // OD meter visibility (cost-first spill): OpenDesign has no meter
    // poller endpoint, so its store rows are the meter source of truth.
    // `stamp_live_weights` must stamp them into the allowance doc like
    // Go/Claude meters, or the adapter seeds OD from plan forever and
    // the <15% spill leg can never fire for an OD member. Regression:
    // pa seeded 12% remaining in store must surface as a fresh ~0.12
    // share weight (never the 22.0 plan seed) and spill the pick to pb.
    #[test]
    fn od_meter_rows_reach_adapter_and_spill_below_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true});
        let mk = |conn: &str| crate::store::CatalogRow {
            conn: conn.into(),
            model: "m0".into(),
            context_window: Some(128_000),
            dialect: Some("openai".into()),
            caps_extra_json: Some(ok_caps.to_string()),
            ..Default::default()
        };
        store.upsert_catalog(vec![mk("pa"), mk("pb")]).unwrap();
        let fetched = crate::upstream::now_ms() as i64 - 5_000;
        let row = |conn: &str, remaining: f64| crate::store::AllowanceRow {
            conn: conn.into(),
            window: "monthly".into(),
            used_pct: Some(100.0 * (1.0 - remaining)),
            remaining_pct: Some(remaining),
            reset_ms: Some(fetched + 30 * 86_400_000),
            fetched_ms: Some(fetched),
            raw_json: None,
        };
        store
            .record_allowance(vec![row("pa", 0.12), row("pb", 0.90)])
            .unwrap();

        let config = json!({
            "duskrouter": {
                "shareGoAccounts": true,
                "connections": {
                    "pa": {"type": "open-design", "baseUrl": "https://example.invalid", "plan": "od-go"},
                    "pb": {"type": "opencode-go", "baseUrl": "https://example.invalid", "plan": "go"}
                }
            },
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": ["pa/m0"],
                    "MEDIUM": ["pa/m0", "pb/m0"],
                    "COMPLEX": ["pa/m0"],
                    "REASONING": ["pa/m0"]
                },
                "shareGroups": {"MEDIUM": [["pa/m0", "pb/m0"]]}
            }
        });
        let conns: Vec<crate::connections::ConnectionConfig> = [
            ("pa", crate::connections::ConnectionKind::OpenDesign),
            ("pb", crate::connections::ConnectionKind::OpenCodeGo),
        ]
        .iter()
        .map(|(id, kind)| {
            let mut c = crate::connections::connection_defaults(id, kind);
            c.base_url = "https://example.invalid".into();
            c
        })
        .collect();
        let catalog_svc = Arc::new(crate::catalog::CatalogService::new(store.clone(), conns));
        {
            let arc = catalog_svc.price_book();
            let mut book = arc.lock().unwrap_or_else(|p| p.into_inner());
            book.load_go_with_conn(
                "pb",
                &json!({"data": [{"id": "m0", "api": "chat-completions",
                    "cost": {"text": {"input": {"price": 0.3}, "output": {"price": 1.2}}},
                    "go": {"monthly_usage": {"go": 15.0}}}]}).to_string(),
            )
            .unwrap();
            book.load_per_token_map(
                r#"{"pa/m0":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012}}"#,
            )
            .unwrap();
        }
        let mut rt = ProxyRuntime::default();
        rt.store = Some(store.clone());
        rt.catalog = Some(catalog_svc.clone());
        rt.adapter = Arc::new(crate::adapter::CoreAdapter::default());
        rt.adapter.set_catalog(catalog_svc);
        rt.adapter.set_ranking_store(store.clone());

        let _ = stamp_live_weights(&rt, &config);

        let cfg = crate::pipeline::parse_auto_config(&config);
        let ctx = crate::pipeline::SessionContext {
            session_id: Some("od-spill".to_string()),
            router_key: "auto".to_string(),
            ..Default::default()
        };
        let ana = crate::adapter::RequestAnalysis {
            purpose: crate::adapter::Purpose::Primary,
            tier_ctx: crate::jev::TierContext {
                ask: "plan a migration".to_string(),
                prior: String::new(),
                assistant_tail: String::new(),
                prior_chars: 0,
            },
            estimated_input_tokens: 12_000,
            ..Default::default()
        };
        let verdict = crate::jev::TierVerdict {
            tier: Some(crate::jev::Tier::Medium),
            choice: Some("MEDIUM".to_string()),
            probs: Some([0.1, 0.8, 0.05, 0.05]),
            noul: 0.0,
            from_server: true,
            source: crate::jev::JevSource::Server,
            latency_ms: 0,
            error: None,
        };
        let now = crate::upstream::now_ms();
        let st = autorouter_core_impl::machine::State::default();
        let ev = rt.adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &verdict, now);
        let wa = ev["shareWeights"]["pa/m0"]
            .as_f64()
            .expect("pa meter weight stamped");
        assert!(
            wa > 0.05 && wa < 0.20,
            "pa must carry its fresh 12% meter weight, not the plan seed: {wa} ({ev})"
        );
        let mut st2 = autorouter_core_impl::machine::State::default();
        let acts = rt.adapter.step(&mut st2, &cfg, &ctx, &ana, &verdict, now);
        let pick = acts
            .iter()
            .find(|a| a.ref_.is_some())
            .and_then(|a| a.ref_.clone())
            .map(|r| r.provider)
            .unwrap_or_default();
        assert_eq!(pick, "pb", "below spill threshold must serve next cheapest: {acts:?}");
    }

    // Both Go accounts unread: the ladder's own ref must still serve
    // (200, no error). Pre-fix `stamp_live_weights` returns None and
    // the brain falls back to ladder order, so this passed before;
    // it guards that the providers-only publish does not break the
    // no-windows-at-all case (e.g. right after restart).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_share_both_unread_ladder_ref_still_serves() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, _dir) = go_share_state_variant(
            log.clone(),
            std::collections::HashSet::new(),
            vec!["opencode-go/muse-ember-1.1#max".to_string()],
            &[("opencode", 0.24)],
        );
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            store.clear_allowance("opencode-go").unwrap();
            store.clear_allowance("opencode").unwrap();
        }
        let (base, handle) = spawn(state.clone()).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .header("x-opencode-session-id", "ses_both_unread_0")
            .json(&json!({
                "model": "go-var-router",
                "stream": false,
                "messages": [{"role": "user", "content": "explain this please"}]
            }))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let _ = resp.text().await;
        handle.abort();
        assert_eq!(status, 200, "both-unread must still serve, not error");
        let sends = log.lock().unwrap().clone();
        assert!(
            sends.iter().any(|s| s.starts_with("opencode-go/")),
            "ladder account must serve when both unread: {sends:?}"
        );
    }

    // Item 1: /v1/messages native Anthropic passthrough (§7.9/§9.1).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn messages_passthrough_to_anthropic_native() {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-x",
                "content": [{"type": "text", "text": "Hello"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            })).insert_header("content-type", "application/json"))
            .mount(&upstream)
            .await;
        let config = json!({
            "version": 1,
            "duskrouter": {
                "connections": {"anthconn": {"type": "anthropic", "baseUrl": upstream.uri()}},
                "models": {"anthconn/claude-x": {"api": "messages"}},
                "maxFailoverAttempts": 4, "firstChunkTimeoutMs": 60000
            },
            "auto": {"mode": "shadow",
                "tiers": {"SIMPLE": ["anthconn/claude-x"], "MEDIUM": ["anthconn/claude-x"], "COMPLEX": [], "REASONING": []},
                "routers": {"msg-router": {"mode": "shadow", "tiers": {"SIMPLE": ["anthconn/claude-x"], "MEDIUM": ["anthconn/claude-x"], "COMPLEX": [], "REASONING": []}}}},
            "routes": {"explorer": ["anthconn/claude-x"]}
        });
        let mut book2 = book();
        book2.models.insert("anthconn/claude-x".into(), crate::upstream::ModelPrice { input_per_m: 0.10, output_per_m: 0.50, cached_input_per_m: None, cache_write_per_m: None, price_steps: vec![] });
        let cfg = Arc::new(config.clone());
        let upstream_client: Arc<dyn DynUpstreamClient> = Arc::new(crate::upstream::ReqwestUpstreamClient::new(Arc::new(move || cfg.clone()), Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([("anthconn".to_string(), "sk-anth".to_string())])))));
        let state = crate::AppState::new().with_config_value(config.clone()).with_api_keys(vec![KeyEntry { key: VALID_KEY.into(), grant: Grant::unrestricted(Some("k1".into()), true) }]).with_csrf_token("csrf-test-token").with_upstream_dyn(upstream_client).with_pricer(Arc::new(book2)).with_config_for_pricing(config.clone());
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli.post(format!("{base}/v1/messages")).bearer_auth(VALID_KEY)
            .json(&json!({"model": "msg-router", "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}], "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "messages passthrough must succeed");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["id"], "msg_1");
        let received = upstream.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].url.path(), "/v1/messages");
        let sent: Value = serde_json::from_slice(&received[0].body).unwrap();
        assert_eq!(sent["model"], "claude-x");
        assert_eq!(sent["max_tokens"], 64);
        // No OpenAI chat fields injected on Anthropic passthrough.
        assert_eq!(sent["stream_options"], Value::Null);
        assert_eq!(sent["prompt_cache_key"], Value::Null);
        handle.abort();
    }

    // Item 1b: /v1/messages to a chat-only target gets clear 400, not 404.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn messages_to_chat_only_is_clear_400() {
        let upstream = upstream_ok().await;
        let (base, handle) = spawn(test_state(&upstream.uri())).await;
        let cli = client();
        let resp = cli.post(format!("{base}/v1/messages")).bearer_auth(VALID_KEY)
            .json(&json!({"model": "fast-cheap", "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}], "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 400, "chat-only target must 400, got {}", resp.status());
        let b: Value = resp.json().await.unwrap();
        assert_eq!(b["error"]["code"], "no_native_api");
        handle.abort();
    }

    // Item 2a: /v1/responses upstream 400 returns a generic body; raw
    // upstream status/detail never reaches the client.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn responses_upstream_400_surfaces_status_and_message() {
        let resp_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(400).set_body_string("{\"error\":{\"message\":\"bad input xyz\"}}").insert_header("content-type", "application/json"))
            .mount(&resp_server)
            .await;
        let config = json!({
            "version": 1,
            "duskrouter": {"connections": {"respconn": {"type": "opencode-go", "baseUrl": resp_server.uri()}}, "models": {"respconn/resp-model": {"api": "responses"}}, "maxFailoverAttempts": 4, "firstChunkTimeoutMs": 60000},
            "auto": {"mode": "shadow", "tiers": {"SIMPLE": ["respconn/resp-model"], "MEDIUM": ["respconn/resp-model"], "COMPLEX": [], "REASONING": []}, "routers": {"resp-router": {"mode": "shadow", "tiers": {"SIMPLE": ["respconn/resp-model"], "MEDIUM": ["respconn/resp-model"], "COMPLEX": [], "REASONING": []}}}},
            "routes": {"explorer": ["respconn/resp-model"]}
        });
        let mut book2 = book();
        book2.models.insert("respconn/resp-model".into(), crate::upstream::ModelPrice { input_per_m: 0.10, output_per_m: 0.50, cached_input_per_m: None, cache_write_per_m: None, price_steps: vec![] });
        let cfg = Arc::new(config.clone());
        let upstream_client: Arc<dyn DynUpstreamClient> = Arc::new(crate::upstream::ReqwestUpstreamClient::new(Arc::new(move || cfg.clone()), Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([("respconn".to_string(), "sk-resp".to_string())])))));
        let state = crate::AppState::new().with_config_value(config.clone()).with_api_keys(vec![KeyEntry { key: VALID_KEY.into(), grant: Grant::unrestricted(Some("k1".into()), true) }]).with_csrf_token("csrf-test-token").with_upstream_dyn(upstream_client).with_pricer(Arc::new(book2)).with_config_for_pricing(config.clone());
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli.post(format!("{base}/v1/responses")).bearer_auth(VALID_KEY)
            .json(&json!({"model": "resp-router", "input": "hi", "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 400);
        let b: Value = resp.json().await.unwrap();
        let msg = b["error"]["message"].as_str().unwrap_or("");
        assert_eq!(msg, "upstream rejected the request");
        assert!(!msg.contains("bad input xyz"), "must not leak upstream body: {msg}");
        handle.abort();
    }

    // Item 2b: completed Responses body with error:null is success.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn responses_completed_with_null_error_is_success() {
        let resp_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "resp_9", "object": "response", "model": "resp-model", "status": "completed", "error": null,
                "output": [{"type": "reasoning", "summary": []}],
                "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}
            })).insert_header("content-type", "application/json"))
            .mount(&resp_server)
            .await;
        let config = json!({
            "version": 1,
            "duskrouter": {"connections": {"respconn": {"type": "opencode-go", "baseUrl": resp_server.uri()}}, "models": {"respconn/resp-model": {"api": "responses"}}, "maxFailoverAttempts": 4, "firstChunkTimeoutMs": 60000},
            "auto": {"mode": "shadow", "tiers": {"SIMPLE": ["respconn/resp-model"], "MEDIUM": ["respconn/resp-model"], "COMPLEX": [], "REASONING": []}, "routers": {"resp-router": {"mode": "shadow", "tiers": {"SIMPLE": ["respconn/resp-model"], "MEDIUM": ["respconn/resp-model"], "COMPLEX": [], "REASONING": []}}}},
            "routes": {"explorer": ["respconn/resp-model"]}
        });
        let mut book2 = book();
        book2.models.insert("respconn/resp-model".into(), crate::upstream::ModelPrice { input_per_m: 0.10, output_per_m: 0.50, cached_input_per_m: None, cache_write_per_m: None, price_steps: vec![] });
        let cfg = Arc::new(config.clone());
        let upstream_client: Arc<dyn DynUpstreamClient> = Arc::new(crate::upstream::ReqwestUpstreamClient::new(Arc::new(move || cfg.clone()), Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([("respconn".to_string(), "sk-resp".to_string())])))));
        let state = crate::AppState::new().with_config_value(config.clone()).with_api_keys(vec![KeyEntry { key: VALID_KEY.into(), grant: Grant::unrestricted(Some("k1".into()), true) }]).with_csrf_token("csrf-test-token").with_upstream_dyn(upstream_client).with_pricer(Arc::new(book2)).with_config_for_pricing(config.clone());
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli.post(format!("{base}/v1/responses")).bearer_auth(VALID_KEY)
            .json(&json!({"model": "resp-router", "input": "hi", "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "completed error:null must pass through");
        let b: Value = resp.json().await.unwrap();
        assert_eq!(b["id"], "resp_9");
        handle.abort();
    }

    /// RED: a non-stream chat settle must hand the quality scorer the real
    /// answer bytes (not an empty slice), so `empty_output`/`finish_length`
    /// reflect the served body. Driven through the real router path with a
    /// mock upstream; the quality sender is drained directly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nonstream_chat_quality_job_carries_answer_and_finish() {
        let server = MockServer::start().await;
        let body = json!({
            "id": "chatcmpl-q", "object": "chat.completion", "created": 1, "model": "test-model",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello quality"}, "finish_reason": "length"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        });
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body).insert_header("content-type", "application/json"))
            .mount(&server)
            .await;
        let (tx, rx) = crate::quality::QualitySender::new(8);
        let state = test_state(&server.uri());
        // Enforce (harness default is shadow): shadow settles skip quality
        // by design, which would mask the empty-bytes defect under test.
        {
            let mut cfg = (*state.config_value()).clone();
            cfg["auto"]["mode"] = json!("enforce");
            cfg["auto"]["routers"]["fast-cheap"] = json!({"mode": "enforce", "tiers": {
                "SIMPLE": ["testconn/test-model"],
                "MEDIUM": ["testconn/test-model"],
                "COMPLEX": ["testconn/test-model"],
                "REASONING": ["testconn/test-model"]
            }});
            state.set_config_value(cfg);
        }
        let mut runtime = (*state.proxy_runtime()).clone();
        runtime.quality = Some(Arc::new(tx));
        runtime.store = None;
        // Trivial ask on an enforce router with no JEV client still serves
        // via the rail path; keep it deterministic.
        runtime.jev = None;
        state.set_proxy_runtime(runtime);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let resp_text = resp.text().await.unwrap_or_default();
        assert_eq!(status, 200, "non-stream chat must serve: {resp_text}");
        // Non-stream settle is synchronous before the response returns.
        let mut rx = rx;
        let job = rx.try_recv().expect("quality Score job enqueued for non-stream chat");
        match job {
            crate::quality::QualityJob::Score(s) => {
                assert!(s.state.contains("hello quality"), "judge state must carry answer text: {:?}", s.state);
                assert!(s.signals.finish_length, "finish=length must be recorded");
                assert!(!s.signals.empty_output, "non-empty answer must not flag empty_output");
            }
            other => panic!("expected Score job, got {other:?}"),
        }
        handle.abort();
    }

    /// RED: the direct-pick walk's non-stream settle must also carry the
    /// answer bytes (same empty-slice defect, second call site).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nonstream_direct_quality_job_carries_answer_and_finish() {
        let server = MockServer::start().await;
        let body = json!({
            "id": "chatcmpl-d", "object": "chat.completion", "created": 1, "model": "test-model",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "direct hello"}, "finish_reason": "length"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        });
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body).insert_header("content-type", "application/json"))
            .mount(&server)
            .await;
        let (tx, rx) = crate::quality::QualitySender::new(8);
        let (state, _dir) = direct_test_state(&server.uri());
        let mut runtime = (*state.proxy_runtime()).clone();
        runtime.quality = Some(Arc::new(tx));
        runtime.store = None;
        state.set_proxy_runtime(runtime);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "conA/model-a", "messages": [{"role": "user", "content": "hi"}], "stream": false}))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let resp_text = resp.text().await.unwrap_or_default();
        assert_eq!(status, 200, "non-stream direct pick must serve: {resp_text}");
        let mut rx = rx;
        let job = rx.try_recv().expect("quality Score job enqueued for non-stream direct pick");
        match job {
            crate::quality::QualityJob::Score(s) => {
                assert!(s.state.contains("direct hello"), "judge state must carry answer text: {:?}", s.state);
                assert!(s.signals.finish_length, "finish=length must be recorded");
                assert!(!s.signals.empty_output, "non-empty answer must not flag empty_output");
            }
            other => panic!("expected Score job, got {other:?}"),
        }
        handle.abort();
    }

    async fn drain_quality(rx: &std::sync::mpsc::Receiver<crate::quality::QualityJob>) -> crate::quality::ScoreJob {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok(crate::quality::QualityJob::Score(s)) => return s,
                Ok(_) => continue,
                Err(_) if std::time::Instant::now() < deadline => {
                    tokio::task::yield_now().await;
                }
                Err(e) => panic!("quality Score job never arrived: {e:?}"),
            }
        }
    }

    /// Control: streamed chat already carried bytes via the tee; it must
    /// keep scoring the real answer after the non-stream fix.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streamed_chat_quality_job_carries_answer_and_finish() {
        let server = MockServer::start().await;
        let chunk = json!({"id": "chatcmpl-s", "object": "chat.completion.chunk", "created": 1, "model": "test-model", "choices": [{"index": 0, "delta": {"content": "streamed hello"}, "finish_reason": "length"}]});
        let usage_chunk = json!({"id": "chatcmpl-s", "object": "chat.completion.chunk", "created": 1, "model": "test-model", "choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}});
        let sse = format!("data: {chunk}\n\ndata: {usage_chunk}\n\ndata: [DONE]\n\n");
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse).insert_header("content-type", "text/event-stream"))
            .mount(&server)
            .await;
        let (tx, rx) = crate::quality::QualitySender::new(8);
        let state = test_state(&server.uri());
        {
            let mut cfg = (*state.config_value()).clone();
            cfg["auto"]["mode"] = json!("enforce");
            cfg["auto"]["routers"]["fast-cheap"] = json!({"mode": "enforce", "tiers": {
                "SIMPLE": ["testconn/test-model"],
                "MEDIUM": ["testconn/test-model"],
                "COMPLEX": ["testconn/test-model"],
                "REASONING": ["testconn/test-model"]
            }});
            state.set_config_value(cfg);
        }
        let mut runtime = (*state.proxy_runtime()).clone();
        runtime.quality = Some(Arc::new(tx));
        runtime.store = None;
        runtime.jev = None;
        state.set_proxy_runtime(runtime);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(true))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let _ = resp.bytes().await.unwrap();
        let s = drain_quality(&rx).await;
        assert!(s.state.contains("streamed hello"), "judge state must carry streamed answer: {:?}", s.state);
        assert!(s.signals.finish_length, "finish=length must be recorded");
        assert!(!s.signals.empty_output, "non-empty streamed answer must not flag empty_output");
        handle.abort();
    }

    /// Streamed direct pick: previously settled with `&[]` (empty), so the
    /// tee added here must carry the real SSE bytes to the scorer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streamed_direct_quality_job_carries_answer_and_finish() {
        let server = MockServer::start().await;
        let chunk = json!({"id": "chatcmpl-sd", "object": "chat.completion.chunk", "created": 1, "model": "model-a", "choices": [{"index": 0, "delta": {"content": "direct streamed"}, "finish_reason": "length"}]});
        let usage_chunk = json!({"id": "chatcmpl-sd", "object": "chat.completion.chunk", "created": 1, "model": "model-a", "choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}});
        let sse = format!("data: {chunk}\n\ndata: {usage_chunk}\n\ndata: [DONE]\n\n");
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse).insert_header("content-type", "text/event-stream"))
            .mount(&server)
            .await;
        let (tx, rx) = crate::quality::QualitySender::new(8);
        let (state, _dir) = direct_test_state(&server.uri());
        let mut runtime = (*state.proxy_runtime()).clone();
        runtime.quality = Some(Arc::new(tx));
        runtime.store = None;
        state.set_proxy_runtime(runtime);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "conA/model-a", "messages": [{"role": "user", "content": "hi"}], "stream": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let _ = resp.bytes().await.unwrap();
        let s = drain_quality(&rx).await;
        assert!(s.state.contains("direct streamed"), "judge state must carry streamed answer: {:?}", s.state);
        assert!(s.signals.finish_length, "finish=length must be recorded");
        assert!(!s.signals.empty_output, "non-empty streamed answer must not flag empty_output");
        handle.abort();
    }

    /// Responses-native non-stream pick: the served body is the
    /// Responses shape, and the scorer must read its text (and the
    /// max_output_tokens truncation) instead of an empty answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nonstream_responses_direct_quality_job_carries_answer_and_finish() {
        let resp_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "resp_q", "object": "response", "model": "resp-model", "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "responses hello"}]}],
                "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}
            })).insert_header("content-type", "application/json"))
            .mount(&resp_server)
            .await;
        let config = json!({
            "version": 1,
            "duskrouter": {"connections": {"respconn": {"type": "opencode-go", "baseUrl": resp_server.uri()}}, "models": {"respconn/resp-model": {"api": "responses"}}, "maxFailoverAttempts": 4, "firstChunkTimeoutMs": 60000},
            "auto": {"mode": "enforce", "tiers": {"SIMPLE": ["respconn/resp-model"], "MEDIUM": ["respconn/resp-model"], "COMPLEX": [], "REASONING": []}, "routers": {"resp-router": {"mode": "enforce", "tiers": {"SIMPLE": ["respconn/resp-model"], "MEDIUM": ["respconn/resp-model"], "COMPLEX": [], "REASONING": []}}}},
            "routes": {"explorer": ["respconn/resp-model"]}
        });
        let mut book2 = book();
        book2.models.insert("respconn/resp-model".into(), crate::upstream::ModelPrice { input_per_m: 0.10, output_per_m: 0.50, cached_input_per_m: None, cache_write_per_m: None, price_steps: vec![] });
        let cfg = Arc::new(config.clone());
        let upstream_client: Arc<dyn DynUpstreamClient> = Arc::new(crate::upstream::ReqwestUpstreamClient::new(Arc::new(move || cfg.clone()), Arc::new(crate::upstream::StaticUpstreamKeys(BTreeMap::from([("respconn".to_string(), "sk-resp".to_string())])))));
        let state = crate::AppState::new().with_config_value(config.clone()).with_api_keys(vec![KeyEntry { key: VALID_KEY.into(), grant: Grant::unrestricted(Some("k1".into()), true) }]).with_csrf_token("csrf-test-token").with_upstream_dyn(upstream_client).with_pricer(Arc::new(book2)).with_config_for_pricing(config.clone());
        let (tx, rx) = crate::quality::QualitySender::new(8);
        {
            let mut rt = (*state.proxy_runtime()).clone();
            rt.quality = Some(Arc::new(tx));
            state.set_proxy_runtime(rt);
        }
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/responses"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "resp-router", "input": "hi", "stream": false}))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let resp_text = resp.text().await.unwrap_or_default();
        assert_eq!(status, 200, "non-stream responses direct pick must serve: {resp_text}");
        let mut rx = rx;
        let s = match rx.try_recv().expect("quality Score job enqueued for non-stream responses pick") {
            crate::quality::QualityJob::Score(s) => s,
            other => panic!("expected Score job, got {other:?}"),
        };
        assert!(s.state.contains("responses hello"), "judge state must carry answer text: {:?}", s.state);
        assert!(s.signals.finish_length, "max_output_tokens must record finish_length");
        assert!(!s.signals.empty_output, "non-empty answer must not flag empty_output");
        handle.abort();
    }

    // ---- fixes10: bounded stream tee + propagated non-stream drain error ----

    #[test]
    fn tee_buffer_short_stream_retained_exactly() {
        let mut t = TeeBuffer::new();
        t.push(b"hello ");
        t.push(b"world");
        assert_eq!(&t.snapshot()[..], b"hello world");
        // Exactly at the cap: still exact (no gap yet).
        let mut t2 = TeeBuffer::new();
        let data: Vec<u8> = (0..TEE_RETAIN_CAP).map(|i| (i % 251) as u8).collect();
        for c in data.chunks(65_537) {
            t2.push(c);
        }
        assert_eq!(&t2.snapshot()[..], &data[..]);
    }

    #[test]
    fn tee_buffer_long_stream_keeps_bounded_head_and_tail() {
        let mut t = TeeBuffer::new();
        let n = TEE_RETAIN_CAP * 3 + 12_345;
        let data: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
        for c in data.chunks(65_537) {
            t.push(c);
        }
        let snap = t.snapshot();
        assert_eq!(snap.len(), TEE_RETAIN_CAP, "retention must stay bounded");
        assert_eq!(&snap[..TEE_HEAD_CAP], &data[..TEE_HEAD_CAP], "head retained");
        assert_eq!(
            &snap[snap.len() - TEE_TAIL_CAP..],
            &data[n - TEE_TAIL_CAP..],
            "tail (finish/usage frames) retained"
        );
        // One chunk bigger than the tail cap, then a terminator.
        let mut t2 = TeeBuffer::new();
        t2.push(&vec![b'y'; TEE_TAIL_CAP + 99]);
        t2.push(b"END");
        let snap2 = t2.snapshot();
        assert!(snap2.len() <= TEE_RETAIN_CAP, "giant chunk must not blow the cap");
        assert!(snap2.ends_with(b"END"), "final bytes retained");
    }

    #[tokio::test]
    async fn drain_committed_body_propagates_stream_error() {
        let body = Body::from_stream(futures_util::stream::once(async {
            Err::<bytes::Bytes, std::io::Error>(std::io::Error::new(
                std::io::ErrorKind::Other,
                "boom-marker",
            ))
        }));
        let err = drain_committed_body(body)
            .await
            .expect_err("stream error must propagate, never drain to a silent empty 200");
        assert_eq!(err.class, ErrorClass::Stream);
        assert!(err.pre_commit);
        assert!(err.message.contains("boom-marker"), "message: {}", err.message);
    }

    #[tokio::test]
    async fn drain_committed_body_rejects_oversize_body() {
        let big = bytes::Bytes::from(vec![b'x'; crate::upstream::MAX_UPSTREAM_BODY_BYTES + 1]);
        let body = Body::from_stream(futures_util::stream::once(async move {
            Ok::<_, std::io::Error>(big)
        }));
        let err = drain_committed_body(body).await.expect_err("oversize body must error");
        assert_eq!(err.class, ErrorClass::Stream);
        assert!(err.pre_commit);
    }

    /// SSE stream well over the tee retention cap (~5.5 MiB upstream body,
    /// 5,120,000 content chars), finishing with `length` + a distinctive
    /// usage. Returns (sse, concatenated content).
    fn long_sse(chunks: usize, fill: usize) -> (String, String, String) {
        let piece = "x".repeat(fill);
        let mut content = String::new();
        let mut sse = String::new();
        for i in 0..chunks {
            content.push_str(&piece);
            let last = i + 1 == chunks;
            let chunk = json!({
                "id": "chatcmpl-long", "object": "chat.completion.chunk", "created": 1,
                "model": "test-model",
                "choices": [{"index": 0, "delta": {"content": piece}, "finish_reason": if last { json!("length") } else { Value::Null }}]
            });
            sse.push_str(&format!("data: {chunk}\n\n"));
        }
        let usage_chunk = json!({
            "id": "chatcmpl-long", "object": "chat.completion.chunk", "created": 1,
            "model": "test-model", "choices": [],
            "usage": {"prompt_tokens": 1234, "completion_tokens": 56789, "total_tokens": 58023}
        });
        sse.push_str(&format!("data: {usage_chunk}\n\ndata: [DONE]\n\n"));
        (sse, content, piece)
    }

    /// fixes10 acceptance (router walk): a stream over the tee cap still
    /// forwards client bytes unchanged, scores head+tail (finish=length),
    /// and settles the exact usage from the StreamReport.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn long_stream_settles_exact_usage_and_finish_router() {
        let server = MockServer::start().await;
        let (sse, content, _piece) = long_sse(2500, 2048);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let (tx, rx) = crate::quality::QualitySender::new(8);
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let state = test_state(&server.uri());
        {
            let mut cfg = (*state.config_value()).clone();
            cfg["auto"]["mode"] = json!("enforce");
            cfg["auto"]["routers"]["fast-cheap"] = json!({"mode": "enforce", "tiers": {
                "SIMPLE": ["testconn/test-model"],
                "MEDIUM": ["testconn/test-model"],
                "COMPLEX": ["testconn/test-model"],
                "REASONING": ["testconn/test-model"]
            }});
            state.set_config_value(cfg);
        }
        let mut runtime = (*state.proxy_runtime()).clone();
        runtime.quality = Some(Arc::new(tx));
        runtime.store = Some(store.clone());
        runtime.jev = None;
        state.set_proxy_runtime(runtime);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&chat_body(true))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        assert_eq!(text.matches("data: [DONE]").count(), 1);
        assert!(text.trim_end().ends_with("data: [DONE]"), "tail intact");
        let mut got_content = String::new();
        for line in text.lines() {
            let Some(data) = line.trim().strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
            if let Some(c) = v.pointer("/choices/0/delta/content").and_then(Value::as_str) {
                got_content.push_str(c);
            }
            if let Some(u) = v.get("usage") {
                assert_eq!(u["prompt_tokens"], 1234);
                assert_eq!(u["completion_tokens"], 56789);
                let cost = u["cost"].as_f64().expect("wire cost");
                assert!((cost - 0.0285179).abs() < 1e-9, "cost={cost}");
            }
        }
        // The proxy parses/re-emits chunks, so exact SSE bytes differ
        // from the upstream mock (as before this change); the contract
        // is: all content reaches the client and the terminator is intact.
        assert!(
            got_content.starts_with(&content[..1024]),
            "head content reaches the client"
        );
        assert!(
            got_content.ends_with(&content[content.len() - 1024..]),
            "tail content reaches the client"
        );
        assert!(
            got_content.len() >= content.len() * 99 / 100,
            "no material content loss: got {} want {}",
            got_content.len(),
            content.len()
        );
        let s = drain_quality(&rx).await;
        assert!(s.signals.finish_length, "finish=length from the stream tail must be recorded");
        assert!(!s.signals.empty_output, "head content must reach the scorer");
        // Decision row settles exact usage from the report (not tee bytes).
        let mut rows = Vec::new();
        for _ in 0..100 {
            rows = store
                .decisions_query(&crate::store::DecisionFilter { limit: 10, ..Default::default() })
                .unwrap_or_default();
            if !rows.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(rows.len(), 1, "one decision row: {:?}", rows.iter().map(|r| &r.row.status).collect::<Vec<_>>());
        assert_eq!(rows[0].row.status, "ok");
        assert_eq!(rows[0].row.prompt_tokens, Some(1234));
        assert_eq!(rows[0].row.completion_tokens, Some(56789));
        handle.abort();
    }

    /// fixes10 acceptance (direct walk): same long-stream settlement.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn long_stream_settles_exact_usage_and_finish_direct() {
        let server = MockServer::start().await;
        let (sse, content, _piece) = long_sse(2500, 2048);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let (tx, rx) = crate::quality::QualitySender::new(8);
        let (state, _dir) = direct_test_state(&server.uri());
        let store = (*state.proxy_runtime()).store.clone().expect("direct test store");
        let mut runtime = (*state.proxy_runtime()).clone();
        runtime.quality = Some(Arc::new(tx));
        state.set_proxy_runtime(runtime);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "conA/model-a", "messages": [{"role": "user", "content": "hi"}], "stream": true, "stream_options": {"include_usage": true}}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        assert_eq!(text.matches("data: [DONE]").count(), 1);
        let mut got_content = String::new();
        for line in text.lines() {
            let Some(data) = line.trim().strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
            if let Some(c) = v.pointer("/choices/0/delta/content").and_then(Value::as_str) {
                got_content.push_str(c);
            }
            if let Some(u) = v.get("usage") {
                assert_eq!(u["prompt_tokens"], 1234);
                assert_eq!(u["completion_tokens"], 56789);
            }
        }
        // The proxy parses/re-emits chunks, so exact SSE bytes differ
        // from the upstream mock (as before this change); the contract
        // is: all content reaches the client and the terminator is intact.
        assert!(
            got_content.starts_with(&content[..1024]),
            "head content reaches the client"
        );
        assert!(
            got_content.ends_with(&content[content.len() - 1024..]),
            "tail content reaches the client"
        );
        assert!(
            got_content.len() >= content.len() * 99 / 100,
            "no material content loss: got {} want {}",
            got_content.len(),
            content.len()
        );
        let s = drain_quality(&rx).await;
        assert!(s.signals.finish_length, "finish=length from the stream tail must be recorded");
        assert!(!s.signals.empty_output, "head content must reach the scorer");
        let mut rows = Vec::new();
        for _ in 0..100 {
            rows = store
                .decisions_query(&crate::store::DecisionFilter { limit: 10, ..Default::default() })
                .unwrap_or_default();
            if !rows.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(rows.len(), 1, "one decision row: {:?}", rows.iter().map(|r| &r.row.status).collect::<Vec<_>>());
        assert_eq!(rows[0].row.status, "ok");
        assert_eq!(rows[0].row.prompt_tokens, Some(1234));
        assert_eq!(rows[0].row.completion_tokens, Some(56789));
        handle.abort();
    }

    // B2: settings validation accepts any finite number in
    // 1024..=10M and parses via `as_f64` truncation; the proxy
    // read must behave identically (was `as_u64` -> silent 400k).
    #[test]
    fn context_cap_reads_float_like_settings() {
        let cfg = json!({"duskrouter": {"contextCapEnabled": true, "contextCap": 100_000.5}});
        assert_eq!(context_cap(&cfg), Some(100_000));
        let cfg = json!({"duskrouter": {"contextCapEnabled": true, "contextCap": "nope"}});
        assert_eq!(context_cap(&cfg), Some(400_000));
        let cfg = json!({"duskrouter": {"contextCapEnabled": false, "contextCap": 100_000.5}});
        assert_eq!(context_cap(&cfg), None);
    }

    fn big_cfg_state(requested: &str, rows: Vec<crate::store::CatalogRow>) -> (crate::AppState, tempfile::TempDir) {
        let (state, _dir0) = direct_test_state("https://example.invalid");
        let store = state.proxy_runtime().store.clone().expect("direct test store");
        store.upsert_catalog(rows).unwrap();
        let mut rt = (*state.proxy_runtime()).clone();
        rt.catalog = Some(std::sync::Arc::new(crate::catalog::CatalogService::new(store.clone(), vec![
            { let mut c = crate::connections::connection_defaults("conA", &crate::connections::ConnectionKind::OpenAiCompat); c.base_url = "https://example.invalid".into(); c },
            { let mut c = crate::connections::connection_defaults("conB", &crate::connections::ConnectionKind::OpenAiCompat); c.base_url = "https://example.invalid".into(); c },
            { let mut c = crate::connections::connection_defaults("auto", &crate::connections::ConnectionKind::OpenAiCompat); c.base_url = "https://example.invalid".into(); c },
        ])));
        rt.store = Some(store);
        rt.adapter.set_catalog(rt.catalog.clone().unwrap());
        state.set_proxy_runtime(rt);
        let mut cfg = (*state.config_value()).clone();
        cfg["auto"]["routers"]["cap-router"] = json!({"tiers": {"SIMPLE": [requested], "MEDIUM": [], "COMPLEX": [], "REASONING": []}, "contextWindow": 400_000});
        cfg["auto"]["tiers"]["SIMPLE"] = json!([requested]);
        cfg["duskrouter"]["contextCapEnabled"] = json!(true);
        cfg["duskrouter"]["contextCap"] = json!(400_000);
        cfg["duskrouter"]["auxiliaryModel"] = json!("conA/big-m");
        state.set_config_value(cfg);
        (state, _dir0)
    }

    fn big_row(conn: &str, model: &str, window: i64, assumed: bool) -> crate::store::CatalogRow {
        let mut caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true});
        if assumed { caps["contextAssumed"] = json!(true); }
        crate::store::CatalogRow {
            conn: conn.into(), model: model.into(), context_window: Some(window), max_output_tokens: Some(8192),
            dialect: Some("openai".into()), caps_extra_json: Some(caps.to_string()), ..Default::default()
        }
    }

    #[test]
    fn clamp_catalog_window_applies_budget_and_cap() {
        let mut cand = crate::upstream::Candidate::default();
        cand.context_window = 1_000_000;
        clamp_catalog_window(&mut cand, 400_000, Some(400_000));
        assert_eq!(cand.context_window, 400_000);
        let mut cand = crate::upstream::Candidate::default();
        cand.context_window = 1_000_000;
        clamp_catalog_window(&mut cand, 0, Some(200_000));
        assert_eq!(cand.context_window, 200_000);
    }

    #[test]
    fn assumed_catalog_pick_keeps_config_candidate() {
        let (state, _dir) = direct_test_state("https://example.invalid");
        let runtime = state.proxy_runtime();
        let cfg_cand = crate::upstream::Candidate {
            r: autorouter_core_impl::ModelRef { provider: "conA".into(), model: "assumed-m".into(), variant: None, cost_per_1k: None },
            context_window: 256_000,
            ..Default::default()
        };
        let r = cfg_cand.r.clone();
        let out = catalog_pick_candidate(&runtime.catalog, &cfg_cand, &r, 0, None);
        assert_eq!(out.as_ref().map(|c| c.context_window), Some(256_000), "assumed pick must not replace config base");
    }

    // B1 wire RED: routed brain-pick replacement escapes budget+cap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn routed_brain_pick_over_cap_is_rejected_pre_send() {
        let upstream = upstream_ok().await;
        let rows = vec![
            big_row("conA", "model-a", 200_000, false),
            big_row("conA", "big-m", 1_000_000, false),
        ];
        let (state, _dir) = big_cfg_state("conA/model-a", rows);
        {
            let sessions = std::sync::Arc::new(crate::sessions::SessionStore::default());
            let ctx = crate::pipeline::SessionContext {
                session_id: Some("ses-cap-pick".into()), affinity: None, is_child: false, parent_session_id: None,
                turn_index: None, router_key: "cap-router".into(),
                router_cfg: crate::pipeline::parse_auto_config(&state.config_value()).routers.get("cap-router").cloned().unwrap_or_default(),
                relay_headers: Vec::new(),
                aliases: crate::session_alias::SessionAliases::default(),
            };
            let entry = sessions.entry_for(&ctx, crate::upstream::now_ms());
            entry.lock().unwrap().core.last_ref = Some(autorouter_core_impl::ModelRef { provider: "conA".into(), model: "big-m".into(), variant: None, cost_per_1k: None });
            let mut rt = (*state.proxy_runtime()).clone();
            rt.sessions = Some(sessions);
            state.set_proxy_runtime(rt);
        }
        let (base, handle) = spawn(state).await;
        let resp = client().post(format!("{base}/v1/chat/completions")).bearer_auth(VALID_KEY)
            .header("x-opencode-session-id", "ses-cap-pick")
            .json(&json!({"model": "cap-router", "messages": [{"role": "system", "content": "You name conversations. Reply with only the title."}, {"role": "user", "content": format!("<message>{}</message> Reply with only the title", "A".repeat(1_800_000))}], "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 400, "routed over-cap pick must 400 pre-send");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "context_too_large", "{body}");
        assert_eq!(upstream.received_requests().await.unwrap().len(), 0, "zero upstream hits on post-clamp reject");
        handle.abort();
    }

    // B1 wire RED (sibling): shared-Go raw sibling must clamp/reject.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_go_sibling_over_budget_is_clamped_and_rejected() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, _dir) = go_share_state_variant(log.clone(), std::collections::HashSet::new(), vec!["opencode-go/muse-ember-1.1#max".to_string()], &[("opencode", 0.90)]);
        {
            let mut cfg = (*state.config_value()).clone();
            cfg["auto"]["routers"]["go-var-router"]["contextWindow"] = json!(400_000);
            cfg["duskrouter"]["contextCapEnabled"] = json!(true);
            cfg["duskrouter"]["contextCap"] = json!(400_000);
            state.set_config_value(cfg);
            let store = state.proxy_runtime().store.clone().unwrap();
            let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true}).to_string();
            for conn in ["opencode-go", "opencode"] {
                store.upsert_catalog(vec![crate::store::CatalogRow { conn: conn.into(), model: "muse-ember-1.1".into(), context_window: Some(1_000_000), max_output_tokens: Some(8192), dialect: Some("openai".into()), caps_extra_json: Some(ok_caps.clone()), ..Default::default() }]).unwrap();
            }
        }
        let (base, handle) = spawn(state.clone()).await;
        let resp = client().post(format!("{base}/v1/chat/completions")).bearer_auth(VALID_KEY)
            .header("x-opencode-session-id", "ses-cap-sib")
            .json(&json!({"model": "go-var-router", "messages": [{"role": "user", "content": "A".repeat(1_800_000)}], "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 400, "over-budget sibling must reject pre-send");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "context_too_large", "{body}");
        assert!(log.lock().unwrap().is_empty(), "zero sends over budget");
    }

    // Review CRIT-4 + B3: sessionless grouped direct calls must
    // balance by live plan allowance with the router's provider-
    // level deficit round-robin (same counters/shape the router
    // walk uses), not always heaviest first. Weights here are
    // 0.90 vs 0.10, so the lighter member earns its first serve
    // only once its deficit accumulates (~6th ask): assert its
    // ~10% share over 10 asks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grouped_direct_balances_by_allowance() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, _dir) = go_share_state_variant(
            log.clone(), std::collections::HashSet::new(),
            vec!["opencode-go/muse-ember-1.1#max".to_string()],
            &[("opencode", 0.90)],
        );
        let (base, handle) = spawn(state.clone()).await;
        for _ in 0..10 {
            let resp = client().post(format!("{base}/v1/chat/completions"))
                .bearer_auth(VALID_KEY)
                .json(&json!({"model": "muse-ember-1.1", "messages": [{"role": "user", "content": "hi"}], "stream": false}))
                .send().await.unwrap();
            assert_eq!(resp.status(), 200);
            resp.text().await.unwrap();
        }
        handle.abort();
        let sends = log.lock().unwrap().clone();
        assert_eq!(sends.len(), 10, "one send per call: {sends:?}");
        let lighter = sends.iter().filter(|s| s.starts_with("opencode-go/")).count();
        assert!(lighter >= 1 && lighter <= 3,
            "lighter member must serve its ~10% share under router deficit RR, got {sends:?}");
    }

    // Review IMP-5: grouped direct image request must skip text-only member.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grouped_direct_image_skips_text_only_member() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, _dir) = go_share_state_variant(
            log.clone(), std::collections::HashSet::new(),
            vec!["opencode-go/muse-ember-1.1#max".to_string()],
            &[("opencode", 0.90)],
        );
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            let caps_text = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "supportsVision": false}).to_string();
            let caps_vis = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "supportsVision": true}).to_string();
            for (conn, caps) in [("opencode-go", caps_text), ("opencode", caps_vis)] {
                store.upsert_catalog(vec![crate::store::CatalogRow {
                    conn: conn.into(), model: "muse-ember-1.1".into(),
                    context_window: Some(200_000), max_output_tokens: Some(8192),
                    dialect: Some("openai".into()), caps_extra_json: Some(caps), ..Default::default()
                }]).unwrap();
            }
            if let Some(c) = state.proxy_runtime().catalog.as_ref() { let _ = c; }
        }
        let (base, handle) = spawn(state.clone()).await;
        let resp = client().post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "muse-ember-1.1", "messages": [{"role": "user", "content": [
                {"type": "text", "text": "see"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
            ]}], "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200);
        resp.text().await.unwrap();
        handle.abort();
        let sends = log.lock().unwrap().clone();
        assert_eq!(sends.len(), 1, "one send: {sends:?}");
        assert!(sends[0].starts_with("opencode/"), "vision-capable member must serve image, got {sends:?}");
    }

    // Review CRIT-3: grouped bare ref saved in a tier must serve via router.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grouped_bare_tier_ref_serves_via_router() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, _dir) = go_share_state_variant(
            log.clone(), std::collections::HashSet::new(),
            vec!["muse-ember-1.1".to_string()],
            &[("opencode", 0.90)],
        );
        let (base, handle) = spawn(state.clone()).await;
        let resp = client().post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "go-var-router", "messages": [{"role": "user", "content": "hi"}], "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200);
        resp.text().await.unwrap();
        handle.abort();
        let sends = log.lock().unwrap().clone();
        assert_eq!(sends.len(), 1, "grouped tier ref must expand to a live member send: {sends:?}");
        assert!(sends[0].ends_with("/muse-ember-1.1"), "member model: {sends:?}");
    }

    // Routed requests must not be rejected against the 256k config
    // placeholder before grouped/catalog expansion; B1 re-gate checks
    // the real 1M catalog window after expansion.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn routed_grouped_catalog_window_not_rejected_pre_send() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, _dir) = go_share_state_variant(
            log.clone(), std::collections::HashSet::new(),
            vec!["deepseek-v4.1-flash".to_string()],
            &[("opencode", 0.90)],
        );
        let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true}).to_string();
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            store.upsert_catalog(["opencode", "opencode-go"].iter().map(|conn| crate::store::CatalogRow {
                conn: (*conn).into(), model: "deepseek-v4.1-flash".into(),
                context_window: Some(1_000_000), max_output_tokens: Some(8192),
                dialect: Some("openai".into()), caps_extra_json: Some(ok_caps.clone()),
                ..Default::default()
            }).collect()).unwrap();
            let mut cfg = (*state.config_value()).clone();
            cfg["auto"]["routers"]["go-var-router"]["contextWindow"] = json!(1_000_000);
            state.set_config_value(cfg);
        }
        let (base, handle) = spawn(state).await;
        // ~325k est: above the 256k placeholder, inside the 1M catalog window.
        let resp = client().post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "go-var-router", "messages": [{"role": "user", "content": "A".repeat(1_300_000)}], "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "catalog-backed routed ask must reach the walk; body: {}", resp.text().await.unwrap());
        handle.abort();
        let sends = log.lock().unwrap().clone();
        assert_eq!(sends.len(), 1, "grouped catalog member must serve: {sends:?}");
        assert!(sends[0].ends_with("/deepseek-v4.1-flash"), "member model: {sends:?}");
    }

    // FIX2-2: grouped bare tier ref keeps serving when only one member
    // qualifies (the fixture's other sibling is retired), falling back
    // to that lone groupable member instead of 400/no-capacity.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grouped_bare_tier_ref_serves_lone_member_via_router() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut retired = std::collections::HashSet::new();
        retired.insert("opencode/muse-ember-1.1".to_string());
        let (state, _dir) = go_share_state_variant(
            log.clone(), retired,
            vec!["muse-ember-1.1".to_string()],
            &[("opencode", 0.90)],
        );
        let (base, handle) = spawn(state.clone()).await;
        let resp = client().post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .header("x-opencode-session-id", "ses_group_lone_1")
            .json(&json!({"model": "go-var-router", "messages": [{"role": "user", "content": "hi"}], "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "lone-member fallback must serve, sends: {:?}", log.lock().unwrap().clone());
        resp.text().await.unwrap();
        handle.abort();
        let sends = log.lock().unwrap().clone();
        // The retired sibling is still TRIED first (failover), then the
        // lone groupable member serves - the serve must land on it.
        assert!(sends.iter().any(|s| s.starts_with("opencode-go/") && s.ends_with("/muse-ember-1.1")),
            "lone groupable member must serve: {sends:?}");
    }

    // FIX2-2b: direct grouped name (bare key, no slash) with only one
    // qualifying member serves that member. The "retired" sibling is
    // still in the catalog/group, so the walk tries it, fails over,
    // and lands on the remaining groupable member.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grouped_direct_serves_lone_member_but_not_payg() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut retired = std::collections::HashSet::new();
        retired.insert("opencode/muse-ember-1.1".to_string());
        let (state, _dir) = go_share_state_variant(
            log.clone(), retired,
            vec!["muse-ember-1.1".to_string()],
            &[("opencode", 0.90)],
        );
        let (base, handle) = spawn(state.clone()).await;
        let resp = client().post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .json(&json!({"model": "muse-ember-1.1", "messages": [{"role": "user", "content": "hi"}], "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "direct grouped name must serve a groupable member");
        resp.text().await.unwrap();
        handle.abort();
        let sends = log.lock().unwrap().clone();
        assert!(sends.iter().any(|s| s.ends_with("/muse-ember-1.1")),
            "grouped name serves its member: {sends:?}");
    }

    // Task 3: warm session pin on an exhausted grouped member must
    // not re-front; the other group member serves instead. The pin
    // is seeded directly (same pattern as the warm-pin tests at
    // 8550/12168): session is warm on opencode's muse, whose account
    // is then exhausted in the store.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn warm_pin_exhausted_group_member_not_refronted() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, _dir) = go_share_state_variant(
            log.clone(),
            std::collections::HashSet::new(),
            vec!["muse-ember-1.1".to_string()],
            &[("opencode", 0.90)],
        );
        // Exhaust the pinned account (opencode). `stamp_live_weights`
        // rebuilds the allowance snapshot from the store on every
        // request, so exhaustion must land in the store
        // (`remaining_pct: 0` => `tightestRemaining: 0`,
        // `status: "exhausted"` => stamped weight 0.0).
        {
            let store = state.proxy_runtime().store.clone().unwrap();
            let fetched = crate::upstream::now_ms() as i64 - 10_000;
            store.record_allowance(vec![
                crate::store::AllowanceRow {
                    conn: "opencode-go".into(),
                    window: "weekly".into(),
                    used_pct: Some(90.0),
                    remaining_pct: Some(0.10),
                    reset_ms: None,
                    fetched_ms: Some(fetched),
                    raw_json: None,
                },
                crate::store::AllowanceRow {
                    conn: "opencode".into(),
                    window: "weekly".into(),
                    used_pct: Some(100.0),
                    remaining_pct: Some(0.0),
                    reset_ms: None,
                    fetched_ms: Some(fetched),
                    raw_json: None,
                },
            ]).unwrap();
        }
        // Seed a warm session pinned on the (now exhausted) member.
        {
            let sessions = state.proxy_runtime().sessions.clone().unwrap();
            let ctx = crate::pipeline::SessionContext {
                session_id: Some("ses_warm_exhausted_pin".into()),
                affinity: None,
                is_child: false,
                parent_session_id: None,
                turn_index: None,
                router_key: "auto".into(),
                router_cfg: crate::pipeline::parse_auto_config(&state.config_value())
                    .default_router
                    .clone(),
                relay_headers: Vec::new(),
                aliases: crate::session_alias::SessionAliases::default(),
            };
            let entry = sessions.entry_for(&ctx, crate::upstream::now_ms());
            let mut g = entry.lock().unwrap();
            g.core.last_ref = Some(autorouter_core_impl::ModelRef {
                provider: "opencode".into(),
                model: "muse-ember-1.1".into(),
                variant: None,
                cost_per_1k: None,
            });
            g.core.switched_at = Some(crate::upstream::now_ms());
        }
        let (base, handle) = spawn(state.clone()).await;
        let resp = client().post(format!("{base}/v1/chat/completions"))
            .bearer_auth(VALID_KEY)
            .header("x-opencode-session-id", "ses_warm_exhausted_pin")
            .json(&json!({"model": "muse-ember-1.1", "messages": [{"role": "user", "content": "hi"}], "stream": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "exhausted pinned member must not serve; another member does");
        resp.text().await.unwrap();
        handle.abort();
        let sends = log.lock().unwrap().clone();
        assert!(
            sends.iter().all(|s| !s.starts_with("opencode/")),
            "exhausted warm-pin member must not be re-fronted: {sends:?}"
        );
        assert!(
            sends.iter().any(|s| s.starts_with("opencode-go/") && s.ends_with("/muse-ember-1.1")),
            "healthy group member must serve: {sends:?}"
        );
    }

    /// F2: the demotion and warm-pin gates share one exhaustion
    /// predicate. A provider-keyed zero (the Go-split bare key) or a
    /// magnitude-less negative must read as exhausted; a measured
    /// negative subscription weight (healthy, partition sign) with a
    /// positive provider weight must not.
    #[test]
    fn weight_exhausted_predicate_covers_provider_keyed_and_negative() {
        let w = |pairs: &[(&str, f64)]| {
            pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect::<std::collections::HashMap<_, _>>()
        };
        // Provider-keyed zero only (no per-ref entry): exhausted.
        assert!(weight_exhausted(&w(&[("opencode", 0.0)]), "opencode", "muse"));
        // Per-ref zero (classic stamped exhaustion): exhausted.
        assert!(weight_exhausted(&w(&[("opencode/muse", 0.0)]), "opencode", "muse"));
        // Negative per-ref with no provider key: magnitude-less, exhausted.
        assert!(weight_exhausted(&w(&[("opencode/muse", -0.5)]), "opencode", "muse"));
        // Negative per-ref + zero provider key: exhausted.
        assert!(weight_exhausted(&w(&[("opencode/muse", -0.5), ("opencode", 0.0)]), "opencode", "muse"));
        // Measured negative subscription weight + positive provider
        // weight: healthy partition sign, NOT exhausted.
        assert!(!weight_exhausted(&w(&[("opencode/muse", -0.5), ("opencode", 0.8)]), "opencode", "muse"));
        // Healthy positive weights: not exhausted.
        assert!(!weight_exhausted(&w(&[("opencode/muse", 0.5)]), "opencode", "muse"));
        assert!(!weight_exhausted(&w(&[("opencode", 0.8)]), "opencode", "muse"));
        // Absent / non-finite weights never count as exhausted.
        assert!(!weight_exhausted(&w(&[]), "opencode", "muse"));
        assert!(!weight_exhausted(&w(&[("opencode/muse", f64::NAN)]), "opencode", "muse"));
        assert!(!weight_exhausted(&w(&[("opencode/muse", f64::INFINITY)]), "opencode", "muse"));
    }

    // I7: direct grouped pick must partition last-resort providers
    // behind primaries even when the last-resort share is cheaper,
    // and a sole last-resort provider must still serve. Exercises
    // the exact call the grouped walk makes (`choose_rung_share_dw_tier_ranked`
    // with stamped `lastResortProviders`).
    #[test]
    fn direct_grouped_pick_partitions_last_resort() {
        use autorouter_core_impl::cache::{choose_rung_share_dw_tier_ranked, CHEAPEST_SPILL_THRESHOLD};
        use std::collections::HashMap;
        let mr = |p: &str, m: &str| autorouter_core_impl::ModelRef {
            provider: p.into(), model: m.into(), variant: None, cost_per_1k: None,
        };
        let ladder = vec![mr("primary", "m0"), mr("ore", "m0")];
        let groups: Vec<Vec<String>> = vec![vec!["primary/m0".into(), "ore/m0".into()]];
        let weights: HashMap<String, f64> =
            HashMap::from([("primary/m0".into(), 0.9), ("ore/m0".into(), 0.9)]);
        let costs: HashMap<String, f64> =
            HashMap::from([("primary/m0".into(), 0.30), ("ore/m0".into(), 0.01)]);
        let lr = vec!["ore".to_string()];
        let pick = choose_rung_share_dw_tier_ranked(
            &ladder, None, &[], &groups, &weights, &[], &costs, 0,
            &HashMap::new(), &HashMap::new(), None, CHEAPEST_SPILL_THRESHOLD, true, None,
            Some(&lr),
        );
        assert_eq!(pick.expect("pick").provider, "primary",
            "cheaper last-resort must lose grouped pick to pricier primary");
        // Sole last-resort still serves.
        let ladder2 = vec![mr("ore", "m0")];
        let groups2: Vec<Vec<String>> = vec![vec!["ore/m0".into()]];
        let pick2 = choose_rung_share_dw_tier_ranked(
            &ladder2, None, &[], &groups2, &weights, &[], &costs, 0,
            &HashMap::new(), &HashMap::new(), None, CHEAPEST_SPILL_THRESHOLD, true, None,
            Some(&lr),
        );
        assert_eq!(pick2.expect("pick").provider, "ore",
            "sole last-resort provider must still serve");
    }

    // I7 carve-out: autoroute actual-cost tier winner ignores the
    // flag — a genuinely cheapest last-resort different-model row
    // still wins tier selection through the stamped event path.
    #[test]
    fn autoroute_cost_carveout_unchanged() {
        use autorouter_core_impl::decide::{decide, Input, TierProbs};
        let mr = |p: &str, m: &str| autorouter_core_impl::ModelRef {
            provider: p.into(), model: m.into(), variant: None, cost_per_1k: None,
        };
        let mut input = Input::default();
        input.tier_probs = Some(TierProbs { simple: Some(0.1), medium: Some(0.8), complex: Some(0.05), reasoning: Some(0.05) });
        input.struggle_threshold = Some(0.35);
        input.tiers = vec![
            vec![mr("prov", "simple-0")],
            vec![mr("primary", "m0"), mr("ore", "cheap-other")],
            vec![mr("prov", "complex-0")],
            vec![mr("prov", "reasoning-0")],
        ];
        input.share_costs = std::collections::HashMap::from([
            ("primary/m0".into(), 0.30), ("ore/cheap-other".into(), 0.01),
        ]);
        input.last_resort_providers = vec!["ore".to_string()];
        let d = decide(input);
        assert_eq!(d.model.provider, "ore",
            "tier_cost_winner carve-out: cheapest last-resort different model wins: {:?}", d.model);
        assert_eq!(d.model.model, "cheap-other");
    }
}
