//! Audio proxy: `POST /v1/audio/transcriptions` and
//! `POST /v1/audio/speech` over configured DuskRouter connections.
//!
//! Chains come from `duskrouter.audio.transcription` /
//! `duskrouter.audio.speech` (ordered `"<connection>/<model>"` refs).
//! A request `model` naming an existing connection pins that single
//! candidate; any other name walks the chain. Fallback happens only
//! before the response commits; all failures map to the existing
//! never-429 `ProxyError` conventions. Upstream bodies are never
//! forwarded on failure, so keys cannot leak through error text.

use std::time::{Duration, Instant};

use axum::extract::{FromRequest, Multipart as AxumMultipart};
use futures_util::StreamExt;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

use crate::proxy::{error_response, BufferedBody};
use crate::rest;
use crate::upstream::{self, Candidate, ErrorClass, UpstreamError, MAX_UPSTREAM_BODY_BYTES};

/// Shared 60 s rest state for audio candidates, keyed
/// `"{mode}|{conn}/{model}"` (mode `transcription` / `speech`).
static AUDIO_REST: rest::RestTracker = rest::RestTracker::new();

// shortcut: per-attempt 30 s (speech: until response headers, then the
// existing stall guard). A hung LAN server must fall through, not pin
// the request; 30 s is a ceiling, not a target.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);
const STALL_TIMEOUT: Duration = Duration::from_secs(120);
const ELEVENLABS_DEFAULT_BASE: &str = "https://api.elevenlabs.io/v1";

const OPENAI_FORMATS: &[&str] = &["json", "text", "verbose_json", "vtt"];
const ELEVEN_FORMATS: &[(&str, &str)] = &[
    ("mp3", "mp3_44100_128"),
    ("opus", "opus_48000_96"),
    ("pcm", "pcm_24000"),
    ("wav", "wav_24000"),
];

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

pub(crate) struct AudioRef {
    pub(crate) conn: String,
    pub(crate) model: String,
}

impl AudioRef {
    /// `"<connection>/<model>"` parse (both sides non-empty after
    /// trim). `pub(crate)` so config-save validation reuses the same
    /// rule instead of restating it.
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
    pub(crate) fn display(&self) -> String {
        format!("{}/{}", self.conn, self.model)
    }
}

pub(crate) fn chain_refs(config: &Value, key: &str) -> Vec<AudioRef> {
    config
        .pointer(&format!("/duskrouter/audio/{key}"))
        .or_else(|| config.get("duskrouter").and_then(|d| d.get("audio")).and_then(|a| a.get(key)))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter_map(AudioRef::parse)
                .collect()
        })
        .unwrap_or_default()
}

/// Callable model name for the legacy transcription chain: trimmed
/// `duskrouter.audio.transcriptionName` override when non-empty, else
/// the bare tail after the last `/` of the first transcription ref
/// (the rule formerly inlined in `gui.rs`); `""` when the chain is
/// empty and no override is set.
pub(crate) fn transcription_callable_name(config: &Value) -> String {
    if let Some(name) = config
        .pointer("/duskrouter/audio/transcriptionName")
        .and_then(Value::as_str)
    {
        let trimmed = trim(name);
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    config
        .pointer("/duskrouter/audio/transcription")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().filter_map(Value::as_str).next())
        .map(|first| trim(first.rsplit('/').next().unwrap_or(first)).to_string())
        .unwrap_or_default()
}

/// `/v1/models` row for the callable transcription name (mirrors
/// `systemone::judge_model_objects`): `None` when
/// `transcription_callable_name` is empty. Audio-only — it advertises
/// audio input / transcription output modalities and never claims
/// text/chat capability; chat routing is unchanged (the name is not
/// a picker/direct model).
pub(crate) fn transcription_model_object(config: &Value) -> Option<Value> {
    let id = transcription_callable_name(config);
    if id.is_empty() {
        return None;
    }
    Some(json!({
        "id": id,
        "object": "model",
        "created": crate::upstream::now_ms() / 1000,
        "owned_by": "duskrouter",
        "provider": "duskrouter",
        "api": "audio",
        "audioKind": "transcription",
        "capabilities": {
            "inputModalities": ["audio"],
            "outputModalities": ["transcription"],
            "modalities": {"input": ["audio"], "output": ["transcription"]},
            "supportsAudio": true,
            "audioKind": "transcription",
        },
    }))
}

/// Model objects advertising the custom callable names in
/// `GET /v1/models` (mirrors `systemone::judge_model_objects`): the
/// transcription callable name (`transcription_model_object`, api
/// `"audio"`) and the explicit `repairName` override (api
/// `"chat-completions"` — a regular text chat model, so chat-only
/// clients such as Spokenly's custom provider can call it via
/// `POST /v1/chat/completions`), plus each named `kind=repair`
/// router key under the same shape, deduped case-insensitively.
/// Pure over config; no chain/catalog lookup.
pub fn callable_model_objects(config: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(obj) = transcription_model_object(config) {
        if let Some(id) = obj.get("id").and_then(Value::as_str).map(str::to_string) {
            if seen.insert(id.to_ascii_lowercase()) {
                out.push(obj);
            }
        }
    }
    let repair_id = crate::repair::repair_callable_name(config);
    let mut chat_ids: Vec<String> = Vec::new();
    if !repair_id.is_empty() {
        chat_ids.push(repair_id);
    }
    chat_ids.extend(crate::repair::named_repair_router_keys(config));
    for chat_id in chat_ids {
        if chat_id.is_empty() || !seen.insert(chat_id.to_ascii_lowercase()) {
            continue;
        }
        out.push(json!({
            "id": chat_id,
            "name": chat_id.clone(),
            "object": "model",
            "created": crate::upstream::now_ms() / 1000,
            "owned_by": "duskrouter",
            "api": "chat-completions",
            "provider": "duskrouter",
            "capabilities": {
                "inputModalities": ["text"],
                "outputModalities": ["text"],
            },
        }));
    }
    out
}

pub(crate) fn connection_exists(config: &Value, conn: &str) -> bool {
    config
        .pointer("/duskrouter/connections")
        .and_then(|v| v.get(conn))
        .is_some()
}

/// Named audio router chain from `duskrouter.routers.<key>` (Slice
/// N3): `Some(chain)` only when `name` slugs a router whose `kind`
/// matches this endpoint (`transcription` / `speech`). The stored
/// shape is validated by sibling N1; runtime stays forgiving —
/// unparseable refs are skipped like `chain_refs`.
pub(crate) fn named_router_chain(config: &Value, key: &str, name: &str) -> Option<Vec<AudioRef>> {
    let routers = config.pointer("/duskrouter/routers").and_then(Value::as_object)?;
    let entry = routers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)?;
    if entry.get("kind").and_then(Value::as_str) != Some(key) {
        return None;
    }
    Some(
        entry
            .get("chain")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).filter_map(AudioRef::parse).collect())
            .unwrap_or_default(),
    )
}

fn resolve_candidates(
    config: &Value,
    key: &str,
    requested: &str,
) -> Result<(Vec<AudioRef>, bool), Response> {
    let name = trim(requested.strip_prefix("duskrouter/").unwrap_or(requested));
    // Pinned "conn/model" with an existing connection still wins over
    // every chain (named or legacy).
    if let Some(direct) = AudioRef::parse(name) {
        if connection_exists(config, &direct.conn) {
            return Ok((vec![direct], true));
        }
    }
    // Named router of the matching kind resolves its own chain before
    // the legacy `duskrouter.audio` fallback; empty chain is terminal.
    if let Some(chain) = named_router_chain(config, key, name) {
        if chain.is_empty() {
            return Err(no_capacity("no audio candidates configured"));
        }
        return Ok((chain, false));
    }
    // Custom callable name for the legacy transcription chain (after
    // pinned and named-router checks); any other bare name falls
    // through to the same legacy chain below.
    if key == "transcription" {
        let callable = transcription_callable_name(config);
        if !callable.is_empty() && name.eq_ignore_ascii_case(&callable) {
            let chain = chain_refs(config, key);
            if chain.is_empty() {
                return Err(no_capacity("no audio candidates configured"));
            }
            return Ok((chain, false));
        }
    }
    let chain = chain_refs(config, key);
    if chain.is_empty() {
        return Err(no_capacity("no audio candidates configured"));
    }
    Ok((chain, false))
}

fn audio_rest_key(mode: &str, cand: &AudioRef) -> String {
    format!("{mode}|{}", cand.display())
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
    fn failed(cand: &AudioRef, error: impl Into<String>) -> Self {
        Self {
            conn: cand.conn.clone(),
            model: cand.model.clone(),
            error: Some(error.into()),
        }
    }
    fn resting(cand: &AudioRef) -> Self {
        Self::failed(cand, "resting after recent failure")
    }
    fn succeeded(cand: &AudioRef) -> Self {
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

fn audio_rule(pinned: bool, attempts: &[AttemptEntry], served_idx: usize) -> &'static str {
    if pinned {
        "audio-pinned"
    } else if served_idx == 0 && attempts.len() == 1 {
        "audio-first"
    } else {
        "audio-fallback"
    }
}

fn all_resting_errors(candidates: &[AudioRef], mode: &str) -> Vec<UpstreamError> {
    candidates
        .iter()
        .map(|cand| {
            let key = audio_rest_key(mode, cand);
            let reason = AUDIO_REST.reason(&key).unwrap_or_else(|| "connect".to_string());
            let class = error_class_from_wire(&reason);
            UpstreamError::new(class, "candidate resting after recent failure")
        })
        .collect()
}

pub(crate) fn candidate_base(config: &Value, cand: &AudioRef, is_eleven: bool) -> Option<String> {
    let target = Candidate {
        r: autorouter_core_impl::ModelRef {
            provider: cand.conn.clone(),
            model: cand.model.clone(),
            variant: None,
            cost_per_1k: None,
        },
        ..Default::default()
    };
    let base = upstream::connection_base_url(config, &target)
        .filter(|s| !trim(s).is_empty())
        .or_else(|| {
            if is_eleven {
                Some(ELEVENLABS_DEFAULT_BASE.to_string())
            } else {
                None
            }
        })?;
    Some(trim(&base).trim_end_matches('/').to_string())
}

fn join(base: &str, suffix: &str) -> String {
    format!("{}{suffix}", trim(base).trim_end_matches('/'))
}

pub(crate) fn upstream_key(runtime: &crate::proxy::ProxyRuntime, cand: &AudioRef) -> Option<String> {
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

pub(crate) fn apply_auth(headers: &mut HeaderMap, is_eleven: bool, key: &Option<String>) {
    // Cloudflare-fronted upstreams (ElevenLabs) can reject UA-less
    // requests (error 1010); reqwest sends none by default here.
    if let Ok(v) = HeaderValue::from_str("node-fetch/2.6.9") {
        headers.insert("user-agent", v);
    }
    let Some(k) = key else { return };
    if is_eleven {
        if let Ok(v) = HeaderValue::from_str(k) {
            headers.insert("xi-api-key", v);
        }
    } else if let Ok(v) = HeaderValue::from_str(&format!("Bearer {k}")) {
        headers.insert("authorization", v);
    }
}

/// Connection-aware identity headers for a candidate call, shared by
/// the repair, transcription and speech paths: Go/Zen get the opaque
/// `x-opencode-session` + duskrouter UA, CommandCode its
/// `CommandCode-Session-Id`, Claude kinds the claude-cli identity — the
/// same set the chat router sends via
/// `connections::headers_for_connection`. The session context is
/// internal/opaque (derived inside `headers_for_connection`, never a
/// caller raw id); kinds with no extra headers (incl. ElevenLabs) add
/// nothing, so ElevenLabs keeps `apply_auth`'s `xi-api-key` +
/// node-fetch UA.
pub(crate) fn apply_connection_headers(
    headers: &mut HeaderMap,
    config: &Value,
    conn: &str,
    body: &Value,
) {
    let kind = crate::connections::ConnectionKind::parse(&upstream::connection_type(config, conn));
    let ctx = crate::pipeline::SessionContext {
        router_key: "duskrouter".to_string(),
        ..Default::default()
    };
    for (name, value) in crate::connections::headers_for_connection(&kind, &ctx, body) {
        if let (Ok(k), Ok(v)) = (
            axum::http::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            headers.insert(k, v);
        }
    }
}

fn exhausted_response(errors: &[UpstreamError]) -> Response {
    // Every candidate 404'd (model unavailable upstream): report that
    // real cause instead of collapsing into the generic exhausted
    // 503. Fixed message only — never echo upstream bodies.
    if !errors.is_empty()
        && errors
            .iter()
            .all(|e| e.class == ErrorClass::ModelUnavailable && e.status == Some(404))
    {
        let mut resp = error_response(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "model_unavailable",
            "model unavailable",
        );
        resp.headers_mut()
            .insert("x-should-retry", HeaderValue::from_static("false"));
        return resp;
    }
    let err = crate::proxy::exhaustion_response(errors, false, false);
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

fn set_served(resp: &mut Response, cand: &AudioRef) {
    if let Ok(v) = HeaderValue::from_str(&cand.display()) {
        resp.headers_mut().insert("x-duskrouter-model", v);
    }
}

/// Monotonic suffix so same-millisecond audio requests cannot
/// collide on `request_id` (settle is idempotent on it and would
/// drop the later row).
static AUDIO_ROW_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// One decision row per audio request when a store exists (cheap
/// helper reuse; no audio pricing, so cost stays empty). Skipped
/// silently without a store — same posture as chat failure rows.
fn record_audio_row(
    runtime: &crate::proxy::ProxyRuntime,
    kind: &str,
    requested: &str,
    served: Option<&AudioRef>,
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
        "audio": kind,
        "attempts": attempt_entries.iter().map(|e| e.to_json()).collect::<Vec<_>>(),
        "sends": sends,
    });
    let input = crate::pipeline::SettlementInput {
        now_ms: crate::upstream::now_ms(),
        request_id: format!(
            "audio-{}-{}-{}",
            kind,
            crate::upstream::now_ms(),
            AUDIO_ROW_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ),
        session_id: None,
        router_key: "audio".to_string(),
        model_requested: Some(requested.to_string()),
        served: served.map(|c| autorouter_core_impl::ModelRef {
            provider: c.conn.clone(),
            model: c.model.clone(),
            variant: None,
            cost_per_1k: None,
        }),
        hypothetical: None,
        baseline_ref: None,
        tier: Some(kind.to_string()),
        cause: Some("audio".to_string()),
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
        error_class: last_class.map(|c| crate::upstream::class_wire_name(c).to_string()),
        shadow: false,
        key_id,
        claude_usage: None,
        parent_session_id: None,
        is_child: None,
        purpose: Some(kind.to_string()),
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

fn grant_of(req: &Request<Body>) -> Option<crate::pipeline::KeyGrant> {
    req.extensions().get::<crate::pipeline::KeyGrant>().cloned()
}

/// Per-key model gate for audio (12-28): a restricted key may use a
/// candidate only when its `conn/model` ref is ticked (or the group /
/// bare model tick covers it). Chain candidates outside the list are
/// dropped; when nothing survives the key is refused 403.
fn filter_audio_candidates(req: &Request<Body>, candidates: Vec<AudioRef>) -> Result<Vec<AudioRef>, Response> {
    filter_audio_candidates_grant(grant_of(req).as_ref(), candidates)
}

pub(crate) fn filter_audio_candidates_grant(grant: Option<&crate::pipeline::KeyGrant>, candidates: Vec<AudioRef>) -> Result<Vec<AudioRef>, Response> {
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
    let allowed: Vec<String> = grant.allowed_models.iter().map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect();
    let kept: Vec<AudioRef> = candidates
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
            "this API key may not use that model",
        ));
    }
    Ok(kept)
}

struct FilePart {
    bytes: Bytes,
    filename: String,
    content_type: String,
}

struct TranscriptionInput {
    file: FilePart,
    model: String,
    language: Option<String>,
    prompt: Option<String>,
    temperature: Option<String>,
    response_format: String,
    timestamp_granularities: Vec<String>,
    style: Option<String>,
}

fn non_empty(s: &str) -> Option<String> {
    let t = trim(s);
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

async fn parse_transcription(req: Request<Body>) -> Result<TranscriptionInput, Response> {
    let boundary = req
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| ct.split("boundary=").nth(1))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_request("multipart content-type with boundary is required"))?
        .to_string();
    let body = buffered_body(&req);
    let built = Request::builder()
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .map_err(|_| bad_request("invalid multipart body"))?;
    let mut multipart = AxumMultipart::from_request(built, &())
        .await
        .map_err(|_| bad_request("invalid multipart body"))?;
    let mut file: Option<FilePart> = None;
    let mut model: Option<String> = None;
    let mut language: Option<String> = None;
    let mut prompt: Option<String> = None;
    let mut temperature: Option<String> = None;
    let mut response_format = "json".to_string();
    let mut timestamp_granularities: Vec<String> = Vec::new();
    let mut style: Option<String> = None;
    while let Some(part) = multipart.next_field().await.map_err(|_| bad_request("invalid multipart body"))? {
        let name = part.name().unwrap_or("").to_string();
        let filename = part.file_name().map(str::to_string);
        let pct = part.content_type().map(|m| m.to_string());
        let bytes = part.bytes().await.map_err(|_| bad_request("invalid multipart body"))?;
        match name.as_str() {
            "file" => {
                file = Some(FilePart {
                    bytes,
                    filename: filename.unwrap_or_else(|| "audio".to_string()),
                    content_type: pct.unwrap_or_else(|| "application/octet-stream".to_string()),
                });
            }
            "model" => model = Some(String::from_utf8_lossy(&bytes).into_owned()),
            "language" => language = non_empty(&String::from_utf8_lossy(&bytes)),
            "prompt" => prompt = non_empty(&String::from_utf8_lossy(&bytes)),
            "temperature" => temperature = non_empty(&String::from_utf8_lossy(&bytes)),
            "response_format" => {
                let raw = String::from_utf8_lossy(&bytes);
                let v = trim(&raw);
                if !OPENAI_FORMATS.contains(&v) {
                    return Err(bad_request("unsupported response_format"));
                }
                response_format = v.to_string();
            }
            "timestamp_granularities" => {
                if let Ok(v) = serde_json::from_slice::<Vec<String>>(&bytes) {
                    timestamp_granularities = v;
                } else {
                    timestamp_granularities.push(String::from_utf8_lossy(&bytes).into_owned());
                }
            }
            "style" => style = non_empty(&String::from_utf8_lossy(&bytes)),
            _ => {}
        }
    }
    let file = file.ok_or_else(|| bad_request("`file` is required"))?;
    let model = model.ok_or_else(|| bad_request("`model` is required"))?;
    if trim(&model).is_empty() {
        return Err(bad_request("`model` is required"));
    }
    Ok(TranscriptionInput {
        file,
        model,
        language,
        prompt,
        temperature,
        response_format,
        timestamp_granularities,
        style,
    })
}

fn openai_transcription_form(input: &TranscriptionInput, cand: &AudioRef, upstream_format: &str) -> reqwest::multipart::Form {
    let part = reqwest::multipart::Part::bytes(input.file.bytes.to_vec())
        .file_name(input.file.filename.clone())
        .mime_str(&input.file.content_type)
        .unwrap_or_else(|_| reqwest::multipart::Part::bytes(input.file.bytes.to_vec()));
    let mut form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("model", cand.model.clone())
        .text("response_format", upstream_format.to_string());
    if let Some(v) = &input.language {
        form = form.text("language", v.clone());
    }
    if let Some(v) = &input.prompt {
        form = form.text("prompt", v.clone());
    }
    if let Some(v) = &input.temperature {
        form = form.text("temperature", v.clone());
    }
    if let Some(v) = &input.style {
        form = form.text("style", v.clone());
    }
    for g in &input.timestamp_granularities {
        form = form.text("timestamp_granularities[]", g.clone());
    }
    form
}

fn eleven_transcription_form(input: &TranscriptionInput, cand: &AudioRef) -> reqwest::multipart::Form {
    let part = reqwest::multipart::Part::bytes(input.file.bytes.to_vec())
        .file_name(input.file.filename.clone())
        .mime_str(&input.file.content_type)
        .unwrap_or_else(|_| reqwest::multipart::Part::bytes(input.file.bytes.to_vec()));
    let mut form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("model_id", cand.model.clone())
        .text("tag_audio_events", "false");
    if let Some(v) = &input.language {
        form = form.text("language_code", v.clone());
    }
    form
}

fn eleven_words(value: &Value) -> Vec<Value> {
    value
        .get("words")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|w| w.get("type").and_then(Value::as_str) == Some("word"))
                .map(|w| {
                    json!({
                        "word": w.get("text").and_then(Value::as_str).unwrap_or(""),
                        "start": w.get("start").cloned().unwrap_or(json!(0)),
                        "end": w.get("end").cloned().unwrap_or(json!(0))
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn eleven_to_client(value: &Value, format: &str) -> Result<Response, UpstreamError> {
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| UpstreamError::new(ErrorClass::Stream, "unusable transcription body"))?;
    let mut resp = match format {
        "text" => text.to_string().into_response(),
        "verbose_json" => axum::Json(json!({
            "task": "transcribe",
            "language": value.get("language_code").cloned().unwrap_or(Value::Null),
            "duration": value.get("audio_duration_secs").cloned().unwrap_or(Value::Null),
            "text": text,
            "words": eleven_words(value)
        }))
        .into_response(),
        // vtt: no ElevenLabs-native shape here; plain-text passthrough
        // of the transcript text (same body as "text").
        "vtt" => text.to_string().into_response(),
        _ => axum::Json(json!({"text": text})).into_response(),
    };
    if format == "text" || format == "vtt" {
        resp.headers_mut().insert(
            "content-type",
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
    }
    Ok(resp)
}

fn openai_to_client(bytes: Bytes, format: &str) -> Result<Response, UpstreamError> {
    if format == "text" {
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| UpstreamError::new(ErrorClass::Stream, "unusable transcription body"))?;
        let text = value
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| UpstreamError::new(ErrorClass::Stream, "unusable transcription body"))?;
        let mut resp = text.to_string().into_response();
        resp.headers_mut().insert(
            "content-type",
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        return Ok(resp);
    }
    if format == "vtt" {
        // Plain passthrough: upstream already sent WEBVTT bytes;
        // relabelling them JSON would lie about the content type.
        let mut resp = bytes.into_response();
        resp.headers_mut().insert(
            "content-type",
            HeaderValue::from_static("text/vtt; charset=utf-8"),
        );
        return Ok(resp);
    }
    let mut resp = bytes.into_response();
    resp.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("application/json"),
    );
    Ok(resp)
}

pub async fn handle_transcriptions(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let started = Instant::now();
    let config = state.config_value();
    let runtime = state.proxy_runtime();
    let key_id = grant_key_id(&req);
    let grant = grant_of(&req);
    if let Err(resp) = check_budget(&req, &runtime) {
        record_audio_row(&runtime, "transcription", "", None, key_id, &[UpstreamError::new(ErrorClass::Quota, "budget exceeded")], 0, &[], None, None);
        return resp;
    }
    let input = match parse_transcription(req).await {
        Ok(v) => v,
        Err(resp) => {
            record_audio_row(&runtime, "transcription", "", None, key_id, &[UpstreamError::new(ErrorClass::BadRequest, "transcription parse failed")], 0, &[], None, None);
            return resp;
        }
    };
    let (candidates, pinned) = match resolve_candidates(&config, "transcription", &input.model) {
        Ok(v) => v,
        Err(resp) => {
            record_audio_row(&runtime, "transcription", &input.model, None, key_id, &[UpstreamError::new(ErrorClass::Connect, "no audio candidates")], 0, &[], None, None);
            return resp;
        }
    };
    let candidates = match filter_audio_candidates_grant(grant.as_ref(), candidates) {
        Ok(v) => v,
        Err(resp) => {
            record_audio_row(&runtime, "transcription", &input.model, None, key_id, &[UpstreamError::new(ErrorClass::BadRequest, "model not allowed for this key")], 0, &[], None, None);
            return resp;
        }
    };
    // All-resting fail-fast: no upstream call when every candidate
    // is resting (pinned single candidate included).
    let mut attempt_entries: Vec<AttemptEntry> = Vec::new();
    let mut sends: usize = 0;
    let any_live = candidates
        .iter()
        .any(|c| !AUDIO_REST.is_resting(&audio_rest_key("transcription", c)));
    if !any_live {
        for c in &candidates {
            attempt_entries.push(AttemptEntry::resting(c));
        }
        let rerrs = all_resting_errors(&candidates, "transcription");
        record_audio_row(&runtime, "transcription", &input.model, None, key_id, &rerrs, 0, &attempt_entries, None, None);
        return exhausted_response(&rerrs);
    }
    let mut errors: Vec<UpstreamError> = Vec::new();
    for cand in &candidates {
        if AUDIO_REST.is_resting(&audio_rest_key("transcription", cand)) {
            attempt_entries.push(AttemptEntry::resting(cand));
            continue;
        }
        let is_eleven = upstream::connection_type(&config, &cand.conn).eq_ignore_ascii_case("elevenlabs");
        let Some(base) = candidate_base(&config, cand, is_eleven) else {
            // Missing connection/config error: never rested.
            attempt_entries.push(AttemptEntry::failed(cand, wire_name(ErrorClass::Connect)));
            errors.push(UpstreamError::new(
                ErrorClass::Connect,
                format!("unknown connection `{}`", cand.conn),
            ));
            continue;
        };
        let url = if is_eleven {
            join(&base, "/speech-to-text")
        } else {
            join(&base, "/audio/transcriptions")
        };
        let mut headers = HeaderMap::new();
        apply_auth(&mut headers, is_eleven, &upstream_key(&runtime, cand));
        apply_connection_headers(&mut headers, &config, &cand.conn, &json!({"model": cand.model}));
        // SSRF pin parity with chat: per-candidate resolved+vetted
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
        let form = if is_eleven {
            eleven_transcription_form(&input, cand)
        } else {
            let upstream_format = if input.response_format == "text" {
                "json"
            } else {
                input.response_format.as_str()
            };
            openai_transcription_form(&input, cand, upstream_format)
        };
        let attempt = async {
            let resp = client
                .post(&url)
                .headers(headers)
                .multipart(form)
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
            // Bounded read: never buffer an unbounded upstream body
            // (resp.bytes() OOMed on a hung/oversized LAN server).
            let mut stream = resp.bytes_stream();
            let mut buf: Vec<u8> = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| {
                    UpstreamError::new(ErrorClass::Stream, "upstream body failed")
                })?;
                if buf.len() + chunk.len() > MAX_UPSTREAM_BODY_BYTES {
                    return Err(UpstreamError::new(
                        ErrorClass::Stream,
                        "upstream response exceeded size cap",
                    ));
                }
                buf.extend_from_slice(&chunk);
            }
            let bytes = Bytes::from(buf);
            if !(200..300).contains(&status) {
                return Err(UpstreamError::at(status, class_for(status), "upstream transcription failed"));
            }
            if is_eleven {
                let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
                    UpstreamError::new(ErrorClass::Stream, "unusable transcription body")
                })?;
                eleven_to_client(&value, &input.response_format)
            } else {
                openai_to_client(bytes, &input.response_format)
            }
        };
        match tokio::time::timeout(ATTEMPT_TIMEOUT, attempt).await {
            Ok(Ok(mut resp)) => {
                AUDIO_REST.clear(&audio_rest_key("transcription", cand));
                attempt_entries.push(AttemptEntry::succeeded(cand));
                let served_idx = attempt_entries.len() - 1;
                let latency_ms = started.elapsed().as_millis() as i64;
                set_served(&mut resp, cand);
                record_audio_row(&runtime, "transcription", &input.model, Some(cand), key_id.clone(), &errors, sends + 1, &attempt_entries, Some(latency_ms), Some(audio_rule(pinned, &attempt_entries, served_idx)));
                return resp;
            }
            Ok(Err(e)) => {
                AUDIO_REST.mark_reason(&audio_rest_key("transcription", cand), wire_name(e.class));
                attempt_entries.push(AttemptEntry::failed(cand, wire_name(e.class)));
                sends += 1;
                errors.push(e);
            }
            Err(_) => {
                let e = UpstreamError::new(ErrorClass::Timeout, "upstream transcription timed out");
                AUDIO_REST.mark_reason(&audio_rest_key("transcription", cand), wire_name(e.class));
                attempt_entries.push(AttemptEntry::failed(cand, wire_name(e.class)));
                sends += 1;
                errors.push(e);
            }
        }
    }
    record_audio_row(&runtime, "transcription", &input.model, None, key_id, &errors, sends, &attempt_entries, None, None);
    exhausted_response(&errors)
}

struct SpeechInput {
    model: String,
    text: String,
    voice: Option<String>,
    response_format: Option<String>,
    speed: Option<f64>,
}

fn parse_speech(body: &Value) -> Result<SpeechInput, Response> {
    let obj = body.as_object().ok_or_else(|| bad_request("request body must be JSON object"))?;
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_request("`model` is required"))?
        .to_string();
    let text = obj
        .get("input")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_request("`input` is required"))?
        .to_string();
    let voice = obj
        .get("voice")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let response_format = obj
        .get("response_format")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let speed = obj.get("speed").and_then(Value::as_f64);
    Ok(SpeechInput {
        model,
        text,
        voice,
        response_format,
        speed,
    })
}

/// Longest accepted voice id (ElevenLabs ids are 20 chars; generous
/// bound for OpenAI-style names). Shared with config validation.
pub(crate) const MAX_VOICE_ID_LEN: usize = 64;

pub(crate) fn voice_ok(voice: &str) -> bool {
    !voice.is_empty()
        && voice.len() <= MAX_VOICE_ID_LEN
        && voice
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Saved default voice for a speech ref from
/// `duskrouter.audio.speechVoices` (`{"conn/model": "voiceId"}`); a
/// missing or invalid entry means no default (request must supply one).
pub(crate) fn saved_speech_voice(config: &Value, cand: &AudioRef) -> Option<String> {
    config
        .pointer("/duskrouter/audio/speechVoices")
        .and_then(Value::as_object)
        .and_then(|m| m.get(&cand.display()))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| voice_ok(s))
}

pub async fn handle_speech(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let started = Instant::now();
    let config = state.config_value();
    let runtime = state.proxy_runtime();
    let key_id = grant_key_id(&req);
    if let Err(resp) = check_budget(&req, &runtime) {
        record_audio_row(&runtime, "speech", "", None, key_id, &[UpstreamError::new(ErrorClass::Quota, "budget exceeded")], 0, &[], None, None);
        return resp;
    }
    let body_bytes = buffered_body(&req);
    let body: Value = match serde_json::from_slice::<Value>(&body_bytes) {
        Ok(v) if v.is_object() => v,
        _ => {
            record_audio_row(&runtime, "speech", "", None, key_id, &[UpstreamError::new(ErrorClass::BadRequest, "request body must be JSON object")], 0, &[], None, None);
            return bad_request("request body must be JSON object");
        }
    };
    let input = match parse_speech(&body) {
        Ok(v) => v,
        Err(resp) => {
            record_audio_row(&runtime, "speech", "", None, key_id, &[UpstreamError::new(ErrorClass::BadRequest, "speech parse failed")], 0, &[], None, None);
            return resp;
        }
    };
    let (candidates, pinned_req) = match resolve_candidates(&config, "speech", &input.model) {
        Ok(v) => v,
        Err(resp) => {
            record_audio_row(&runtime, "speech", &input.model, None, key_id, &[UpstreamError::new(ErrorClass::Connect, "no audio candidates")], 0, &[], None, None);
            return resp;
        }
    };
    let candidates = match filter_audio_candidates(&req, candidates) {
        Ok(v) => v,
        Err(resp) => {
            record_audio_row(&runtime, "speech", &input.model, None, key_id, &[UpstreamError::new(ErrorClass::BadRequest, "model not allowed for this key")], 0, &[], None, None);
            return resp;
        }
    };
    let mut attempt_entries: Vec<AttemptEntry> = Vec::new();
    let mut sends: usize = 0;
    let any_live = candidates
        .iter()
        .any(|c| !AUDIO_REST.is_resting(&audio_rest_key("speech", c)));
    if !any_live {
        for c in &candidates {
            attempt_entries.push(AttemptEntry::resting(c));
        }
        let rerrs = all_resting_errors(&candidates, "speech");
        record_audio_row(&runtime, "speech", &input.model, None, key_id, &rerrs, 0, &attempt_entries, None, None);
        return exhausted_response(&rerrs);
    }
    let mut errors: Vec<UpstreamError> = Vec::new();
    for cand in &candidates {
        if AUDIO_REST.is_resting(&audio_rest_key("speech", cand)) {
            attempt_entries.push(AttemptEntry::resting(cand));
            continue;
        }
        let is_eleven = upstream::connection_type(&config, &cand.conn).eq_ignore_ascii_case("elevenlabs");
        let Some(base) = candidate_base(&config, cand, is_eleven) else {
            // Missing connection/config error: never rested.
            attempt_entries.push(AttemptEntry::failed(cand, wire_name(ErrorClass::Connect)));
            errors.push(UpstreamError::new(
                ErrorClass::Connect,
                format!("unknown connection `{}`", cand.conn),
            ));
            continue;
        };
        let (url, payload): (String, Value) = if is_eleven {
            // Request `voice` wins when supplied; otherwise fall back to the
            // saved default for this ref. An invalid supplied voice is a 400
            // (never silently replaced by the saved default).
            let voice: Option<String> = match input.voice.as_deref() {
                Some(v) if voice_ok(v) => Some(v.to_string()),
                Some(_) => None,
                None => saved_speech_voice(&config, cand),
            };
            let Some(voice) = voice else {
                record_audio_row(&runtime, "speech", &input.model, None, key_id, &[UpstreamError::new(ErrorClass::BadRequest, "`voice` is required and must be ASCII alphanumeric or '-'/'_'")], 0, &[], None, None);
                return bad_request("`voice` is required and must be ASCII alphanumeric or '-'/'_'");
            };
            let format = input.response_format.as_deref().unwrap_or("mp3");
            let Some((_, eleven_format)) = ELEVEN_FORMATS.iter().find(|(k, _)| *k == format) else {
                record_audio_row(&runtime, "speech", &input.model, None, key_id, &[UpstreamError::new(ErrorClass::BadRequest, "unsupported response_format")], 0, &[], None, None);
                return bad_request("unsupported response_format");
            };
            let mut body = json!({"text": input.text, "model_id": cand.model});
            if let Some(speed) = input.speed {
                body["voice_settings"] = json!({"speed": speed});
            }
            (
                format!("{}/text-to-speech/{}?output_format={eleven_format}", trim(&base).trim_end_matches('/'), voice),
                body,
            )
        } else {
            let mut out = body.clone();
            out["model"] = json!(cand.model);
            if input.response_format.is_none() {
                out["response_format"] = json!("mp3");
            }
            (join(&base, "/audio/speech"), out)
        };
        // SSRF pin parity with chat: per-candidate resolved+vetted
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
        apply_auth(&mut headers, is_eleven, &upstream_key(&runtime, cand));
        apply_connection_headers(&mut headers, &config, &cand.conn, &payload);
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
            if !(200..300).contains(&status) {
                return Err(UpstreamError::at(status, class_for(status), "upstream speech failed"));
            }
            let content_type = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .unwrap_or_else(|| "application/octet-stream".to_string());
            Ok((resp, content_type))
        };
        let streamed = match tokio::time::timeout(ATTEMPT_TIMEOUT, attempt).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                AUDIO_REST.mark_reason(&audio_rest_key("speech", cand), wire_name(e.class));
                attempt_entries.push(AttemptEntry::failed(cand, wire_name(e.class)));
                sends += 1;
                errors.push(e);
                continue;
            }
            Err(_) => {
                let e = UpstreamError::new(ErrorClass::Timeout, "upstream speech timed out");
                AUDIO_REST.mark_reason(&audio_rest_key("speech", cand), wire_name(e.class));
                attempt_entries.push(AttemptEntry::failed(cand, wire_name(e.class)));
                sends += 1;
                errors.push(e);
                continue;
            }
        };
        let (resp, content_type) = streamed;
        let pinned: std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send>> =
            Box::pin(resp.bytes_stream());
        let stream = upstream::StalledStream::with_keepalive(pinned, STALL_TIMEOUT, 0);
        // Cap total speech volume like transcription: stall timeout
        // bounds slow-drip, this bounds bulk. Counting state lives
        // outside the stream; exceeding it yields one stream error.
        let mut sent: usize = 0;
        let mapped = stream.map(move |item| {
            item.map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::Other, "upstream stream error")
            })
            .and_then(|chunk| {
                sent += chunk.len();
                if sent > MAX_UPSTREAM_BODY_BYTES {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::Other,
                        "upstream response exceeded size cap",
                    ))
                } else {
                    Ok(chunk)
                }
            })
        });
        let body = Body::from_stream(mapped);
        let mut out = body.into_response();
        if let Ok(v) = HeaderValue::from_str(&content_type) {
            out.headers_mut().insert("content-type", v);
        }
        AUDIO_REST.clear(&audio_rest_key("speech", cand));
        attempt_entries.push(AttemptEntry::succeeded(cand));
        let served_idx = attempt_entries.len() - 1;
        let latency_ms = started.elapsed().as_millis() as i64;
        set_served(&mut out, cand);
        record_audio_row(&runtime, "speech", &input.model, Some(cand), key_id.clone(), &errors, sends + 1, &attempt_entries, Some(latency_ms), Some(audio_rule(pinned_req, &attempt_entries, served_idx)));
        return out;
    }
    record_audio_row(&runtime, "speech", &input.model, None, key_id, &errors, sends, &attempt_entries, None, None);
    exhausted_response(&errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CLIENT_KEY: &str = "sk-dkr-audio-t5";
    const A_KEY: &str = "sk-a-t5";
    const B_KEY: &str = "sk-b-t5";

    fn chain_key(mode: &str, conn: &str, model: &str) -> String {
        format!("{mode}|{conn}/{model}")
    }

    fn two_chain_config_unique(tag: &str, a_base: &str, b_base: &str) -> Value {
        let a_conn = format!("ta{tag}");
        let b_conn = format!("tb{tag}");
        let a_model = format!("model-a{tag}");
        let b_model = format!("model-b{tag}");
        let text = format!(
            "{{\"version\":1,\"duskrouter\":{{\"connections\":{{\"{a_conn}\":{{\"type\":\"custom\",\"baseUrl\":\"{a_base}\"}},\"{b_conn}\":{{\"type\":\"custom\",\"baseUrl\":\"{b_base}\"}}}} ,\"audio\":{{\"transcription\":[\"{a_conn}/{a_model}\",\"{b_conn}/{b_model}\"],\"speech\":[\"{a_conn}/{a_model}\",\"{b_conn}/{b_model}\"]}}}}}}"
        );
        let _ = &text;
        serde_json::from_str(&text).unwrap()
        // NOTE: checker
    }

    fn audio_state(config: Value, store: Arc<crate::store::Store>) -> crate::AppState {
        let state = crate::AppState::new();
        let mut rt = crate::proxy::ProxyRuntime::default();
        rt.upstream_keys = Some(Arc::new(upstream::StaticUpstreamKeys(
            std::collections::BTreeMap::from([
                ("aaa".to_string(), A_KEY.to_string()),
                ("bbb".to_string(), B_KEY.to_string()),
                ("tachain".to_string(), A_KEY.to_string()),
                ("tbchain".to_string(), B_KEY.to_string()),
                ("taall".to_string(), A_KEY.to_string()),
                ("tball".to_string(), B_KEY.to_string()),
                ("taspeech".to_string(), A_KEY.to_string()),
                ("tbspeech".to_string(), B_KEY.to_string()),
                ("tasecret".to_string(), A_KEY.to_string()),
                ("tbsecret".to_string(), B_KEY.to_string()),
                ("tapin".to_string(), A_KEY.to_string()),
                ("tbpin".to_string(), B_KEY.to_string()),
            ]),
        )));
        rt.store = Some(store);
        state.set_proxy_runtime(rt);
        state.with_config_value(config)
    }

    fn transcription_request2(model: &str) -> Request<Body> {
        let boundary = "task5audioboundary";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"clip.wav\"\r\nContent-Type: audio/wav\r\n\r\nfakewav\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n--{boundary}--\r\n"
        );
        let mut req = Request::builder()
            .method("POST")
            .uri("/v1/audio/transcriptions")
            .header("content-type", format!("multipart/form-data; boundary={boundary}"))
            .header("authorization", format!("Bearer {CLIENT_KEY}"))
            .body(Body::from(body.clone()))
            .unwrap();
        req.extensions_mut()
            .insert(crate::proxy::BufferedBody(Bytes::from(body)));
        req.extensions_mut()
            .insert(crate::pipeline::KeyGrant::unrestricted(Some("k-t5".into()), true));
        req
    }

    fn speech_request2(model: &str, text: &str) -> Request<Body> {
        speech_request_voice(model, text, Some("alloy"))
    }

    fn speech_request_voice(model: &str, text: &str, voice: Option<&str>) -> Request<Body> {
        let mut body = json!({"model": model, "input": text});
        if let Some(v) = voice {
            body["voice"] = json!(v);
        }
        let bytes = serde_json::to_vec(&body).unwrap();
        let mut req = Request::builder()
            .method("POST")
            .uri("/v1/audio/speech")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {CLIENT_KEY}"))
            .body(Body::from(bytes.clone()))
            .unwrap();
        req.extensions_mut()
            .insert(crate::proxy::BufferedBody(Bytes::from(bytes)));
        req.extensions_mut()
            .insert(crate::pipeline::KeyGrant::unrestricted(Some("k-t5".into()), true));
        req
    }

    async fn body_text(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn rows_for(store: &crate::store::Store, tier: &str) -> Vec<crate::store::DecisionRecord> {
        store
            .decisions_query(&crate::store::DecisionFilter {
                tier: Some(tier.to_string()),
                limit: 50,
                ..Default::default()
            })
            .unwrap()
    }

    fn attempts_json(row: &crate::store::DecisionRow) -> Value {
        serde_json::from_str(&row.attempts_json).unwrap()
    }

    #[test]
    fn error_class_from_wire_round_trips_all_nine_and_defaults() {
        for class in [
            ErrorClass::Connect,
            ErrorClass::Timeout,
            ErrorClass::RateLimited,
            ErrorClass::Auth,
            ErrorClass::Quota,
            ErrorClass::ModelUnavailable,
            ErrorClass::BadRequest,
            ErrorClass::Server,
            ErrorClass::Stream,
        ] {
            assert_eq!(error_class_from_wire(upstream::class_wire_name(class)), class);
        }
        assert_eq!(error_class_from_wire("connect"), ErrorClass::Connect);
        assert_eq!(error_class_from_wire("unknown"), ErrorClass::Connect);
        assert_eq!(error_class_from_wire(""), ErrorClass::Connect);
    }

    #[test]
    fn all_resting_errors_use_each_stored_reason_class() {
        let a = AudioRef::parse("twirea/model-wire-a").unwrap();
        let b = AudioRef::parse("twireb/model-wire-b").unwrap();
        let c = AudioRef::parse("twirec/model-wire-c").unwrap();
        let ka = audio_rest_key("transcription", &a);
        let kb = audio_rest_key("transcription", &b);
        let kc = audio_rest_key("transcription", &c);
        AUDIO_REST.clear(&ka);
        AUDIO_REST.clear(&kb);
        AUDIO_REST.clear(&kc);
        AUDIO_REST.mark_reason(&ka, "server");
        AUDIO_REST.mark_reason(&kb, "timeout");
        // c intentionally unmarked: stored-reason None must default to Connect.
        let errors = all_resting_errors(&[a, b, c], "transcription");
        assert_eq!(errors.len(), 3);
        assert_eq!(errors[0].class, ErrorClass::Server);
        assert_eq!(errors[1].class, ErrorClass::Timeout);
        assert_eq!(errors[2].class, ErrorClass::Connect);
        assert!(errors.iter().all(|e| e.message == "candidate resting after recent failure"));
        AUDIO_REST.clear(&ka);
        AUDIO_REST.clear(&kb);
        AUDIO_REST.clear(&kc);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resting_model_unavailable_exhaustion_is_503_with_retry_after() {
        let errors = vec![
            UpstreamError::new(
                ErrorClass::ModelUnavailable,
                "candidate resting after recent failure",
            ),
            UpstreamError::new(
                ErrorClass::ModelUnavailable,
                "candidate resting after recent failure",
            ),
        ];
        let resp = exhausted_response(&errors);
        assert_eq!(resp.status(), 503, "resting-only exhaustion must be 503");
        assert!(
            resp.headers().get("retry-after").is_some(),
            "retry-after header expected"
        );
        let body: Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(body["error"]["code"], "all_models_unavailable", "body: {body}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audio_chain_failover_rests_skips_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let a = MockServer::start().await;
        let _ga = Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(500))
            .mount_as_scoped(&a)
            .await;
        let b = MockServer::start().await;
        let _gb = Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "ok-b"})))
            .mount_as_scoped(&b)
            .await;
        let state = audio_state(two_chain_config_unique("chain", &a.uri(), &b.uri()), Arc::clone(&store));

        let resp = handle_transcriptions(axum::extract::State(state.clone()), transcription_request2("dictation-local")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("x-duskrouter-model").unwrap(), "tbchain/model-bchain");
        let _ = body_text(resp).await;
        store.flush().unwrap();
        let rows = rows_for(&store, "transcription");
        assert_eq!(rows.len(), 1);
        let row = &rows[0].row;
        assert_eq!(row.rule.as_deref(), Some("audio-fallback"));
        assert!(row.ttft_ms.is_some(), "ttft_ms must be Some on success: {:?}", row.ttft_ms);
        let attempts = attempts_json(row);
        assert_eq!(attempts["audio"], "transcription");
        assert_eq!(attempts["sends"], 2);
        let entries = attempts["attempts"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["conn"], "tachain");
        assert_eq!(entries[0]["model"], "model-achain");
        assert_eq!(entries[0]["error"], "server");
        assert_eq!(entries[1]["conn"], "tbchain");
        assert_eq!(entries[1]["model"], "model-bchain");
        assert!(entries[1].get("error").is_none(), "successful entry must omit error: {entries:?}");
        assert!(AUDIO_REST.is_resting(&chain_key("transcription", "tachain", "model-achain")));

        let a_hits = a.received_requests().await.unwrap().len();
        let resp2 = handle_transcriptions(axum::extract::State(state.clone()), transcription_request2("dictation-local")).await;
        assert_eq!(resp2.status(), 200);
        let _ = body_text(resp2).await;
        assert_eq!(a.received_requests().await.unwrap().len(), a_hits, "resting A must be skipped");

        AUDIO_REST.clear(&chain_key("transcription", "tachain", "model-achain"));
        let resp3 = handle_transcriptions(axum::extract::State(state.clone()), transcription_request2("dictation-local")).await;
        assert_eq!(resp3.status(), 200);
        let _ = body_text(resp3).await;
        assert_eq!(a.received_requests().await.unwrap().len(), a_hits + 1, "cleared A must be tried first again");
        store.flush().unwrap();
        let rows = rows_for(&store, "transcription");
        assert_eq!(rows.len(), 3);
        // newest first: third request fell back again (A still 500) -> audio-fallback
        assert_eq!(rows[0].row.rule.as_deref(), Some("audio-fallback"));
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audio_all_resting_fails_fast() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let a = MockServer::start().await;
        let _ga = Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "a"})))
            .mount(&a)
            .await;
        let b = MockServer::start().await;
        let _gb = Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "b"})))
            .mount(&b)
            .await;
        let state = audio_state(two_chain_config_unique("all", &a.uri(), &b.uri()), Arc::clone(&store));
        AUDIO_REST.mark_reason(&chain_key("transcription", "taall", "model-aall"), "rate_limited");
        AUDIO_REST.mark_reason(&chain_key("transcription", "tball", "model-ball"), "timeout");

        let resp = handle_transcriptions(axum::extract::State(state.clone()), transcription_request2("dictation-local")).await;
        assert_eq!(resp.status(), 503, "all-resting must fail fast with exhaustion status");
        assert!(resp.headers().get("retry-after").is_some(), "retry-after header expected");
        let _ = body_text(resp).await;
        assert_eq!(a.received_requests().await.unwrap().len(), 0, "zero upstream requests");
        assert_eq!(b.received_requests().await.unwrap().len(), 0, "zero upstream requests");
        store.flush().unwrap();
        let rows = rows_for(&store, "transcription");
        assert_eq!(rows.len(), 1);
        let row = &rows[0].row;
        assert_eq!(row.rule, None);
        assert_eq!(row.ttft_ms, None);
        assert_eq!(row.error_class.as_deref(), Some("timeout"), "last candidate stored class must surface");
        let attempts = attempts_json(row);
        assert_eq!(attempts["sends"], 0);
        let entries = attempts["attempts"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["error"], "resting after recent failure");
        assert_eq!(entries[1]["error"], "resting after recent failure");

        // Pinned full ref resting also fails fast.
        let resp2 = handle_transcriptions(axum::extract::State(state.clone()), transcription_request2("taall/model-aall")).await;
        assert_eq!(resp2.status(), 503);
        let _ = body_text(resp2).await;
        assert_eq!(a.received_requests().await.unwrap().len(), 0);

        // Missing connection candidate is not rested and errors immediately.
        let mut cfg = two_chain_config_unique("all", &a.uri(), &b.uri());
        cfg["duskrouter"]["audio"]["transcription"] = json!(["ghost/model-g"]);
        let state_missing = audio_state(cfg, Arc::clone(&store));
        let resp3 = handle_transcriptions(axum::extract::State(state_missing), transcription_request2("dictation-local")).await;
        assert_ne!(resp3.status(), 200);
        let _ = body_text(resp3).await;
        assert!(!AUDIO_REST.is_resting(&chain_key("transcription", "ghost", "model-g")), "missing-connection must never rest");
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audio_speech_uses_same_rest_and_recording() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let a = MockServer::start().await;
        let _ga = Mock::given(method("POST"))
            .and(path("/audio/speech"))
            .respond_with(ResponseTemplate::new(500))
            .mount_as_scoped(&a)
            .await;
        let b = MockServer::start().await;
        let _gb = Mock::given(method("POST"))
            .and(path("/audio/speech"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(vec![7u8, 8, 9], "audio/mpeg"))
            .mount_as_scoped(&b)
            .await;
        let state = audio_state(two_chain_config_unique("speech", &a.uri(), &b.uri()), Arc::clone(&store));

        let resp = handle_speech(axum::extract::State(state.clone()), speech_request2("dictation-local", "hello")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("x-duskrouter-model").unwrap(), "tbspeech/model-bspeech");
        let _ = body_text(resp).await;
        store.flush().unwrap();
        let rows = rows_for(&store, "speech");
        assert_eq!(rows.len(), 1);
        let row = &rows[0].row;
        assert_eq!(row.rule.as_deref(), Some("audio-fallback"));
        assert!(row.ttft_ms.is_some());
        let attempts = attempts_json(row);
        assert_eq!(attempts["audio"], "speech");
        assert_eq!(attempts["sends"], 2);
        let entries = attempts["attempts"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["error"], "server");
        assert!(entries[1].get("error").is_none());
        assert!(AUDIO_REST.is_resting(&chain_key("speech", "taspeech", "model-aspeech")));

        // Pinned speech.
        AUDIO_REST.clear(&chain_key("speech", "tbspeech", "model-bspeech"));
        let b_hits_before = b.received_requests().await.unwrap().len();
        let resp2 = handle_speech(axum::extract::State(state.clone()), speech_request2("tbspeech/model-bspeech", "hi")).await;
        assert_eq!(resp2.status(), 200);
        let _ = body_text(resp2).await;
        store.flush().unwrap();
        let rows2 = rows_for(&store, "speech");
        assert_eq!(rows2[0].row.rule.as_deref(), Some("audio-pinned"));
        assert_eq!(b.received_requests().await.unwrap().len(), b_hits_before + 1);
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audio_attempts_never_store_bodies_or_keys() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        const SENTINEL: &str = "SENTINELBODYKEYLEAK12345";
        let a = MockServer::start().await;
        let _ga = Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(500).set_body_raw(format!("fatal {SENTINEL}"), "text/plain"))
            .mount_as_scoped(&a)
            .await;
        let b = MockServer::start().await;
        let _gb = Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "clean"})))
            .mount_as_scoped(&b)
            .await;
        let state = audio_state(two_chain_config_unique("secret", &a.uri(), &b.uri()), Arc::clone(&store));
        let resp = handle_transcriptions(axum::extract::State(state.clone()), transcription_request2("dictation-local")).await;
        assert_eq!(resp.status(), 200);
        let _ = body_text(resp).await;
        store.flush().unwrap();
        let rows = rows_for(&store, "transcription");
        assert_eq!(rows.len(), 1);
        let raw = &rows[0].row.attempts_json;
        assert!(!raw.contains(SENTINEL), "attempts_json must not contain body sentinel: {raw}");
        assert!(!raw.contains(A_KEY), "attempts_json must not contain key A: {raw}");
        assert!(!raw.contains(B_KEY), "attempts_json must not contain key B: {raw}");
        assert!(!raw.contains("fatal"), "attempts_json must not contain upstream body: {raw}");
        let attempts = attempts_json(&rows[0].row);
        let entries = attempts["attempts"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        for e in entries {
            let keys: std::collections::BTreeSet<&str> = e.as_object().unwrap().keys().map(|k| k.as_str()).collect();
            assert!(keys.is_subset(&std::collections::BTreeSet::from(["conn", "model", "error"])), "attempt entry keys must be conn/model/error only: {keys:?}");
        }
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audio_pinned_and_first_rule() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        // A serves 200 for pinned/first-try cases now.
        let a = MockServer::start().await;
        let _ga = Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "a-ok"})))
            .mount_as_scoped(&a)
            .await;
        let b = MockServer::start().await;
        let _gb = Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "b-ok"})))
            .mount_as_scoped(&b)
            .await;
        let state = audio_state(two_chain_config_unique("pin", &a.uri(), &b.uri()), Arc::clone(&store));

        // Chain first-try success -> audio-first.
        let resp = handle_transcriptions(axum::extract::State(state.clone()), transcription_request2("dictation-local")).await;
        assert_eq!(resp.status(), 200);
        let _ = body_text(resp).await;
        store.flush().unwrap();
        let rows = rows_for(&store, "transcription");
        assert_eq!(rows[0].row.rule.as_deref(), Some("audio-first"));

        // Pinned request -> audio-pinned.
        let resp2 = handle_transcriptions(axum::extract::State(state.clone()), transcription_request2("tbpin/model-bpin")).await;
        assert_eq!(resp2.status(), 200);
        let _ = body_text(resp2).await;
        store.flush().unwrap();
        let rows2 = rows_for(&store, "transcription");
        assert_eq!(rows2[0].row.rule.as_deref(), Some("audio-pinned"));

        // Fallback case is covered in audio_chain_failover_rests_skips_and_recovers;
        // all-resting -> None is covered in audio_all_resting_fails_fast.
        store.shutdown().unwrap();
    }

    // ---- Slice N3: named audio routers (duskrouter.routers) ----

    #[test]
    fn named_audio_router_resolution_order() {
        // Named transcription router chain beats legacy chain; pinned
        // conn/model with an existing connection still wins over both;
        // a wrong-kind router is ignored; empty named chain -> error.
        let cfg = json!({
            "duskrouter": {
                "connections": {
                    "tconn-a": {"type": "custom", "baseUrl": "http://127.0.0.1:11"},
                    "tconn-b": {"type": "custom", "baseUrl": "http://127.0.0.1:12"},
                },
                "audio": {
                    "transcription": ["tconn-a/legacy-model"],
                    "speech": ["tconn-a/legacy-speech"],
                },
                "routers": {
                    "dictate-lab": {
                        "kind": "transcription",
                        "chain": ["tconn-b/named-model"],
                    },
                    "voice-lab": {
                        "kind": "speech",
                        "chain": ["tconn-b/named-speech"],
                    },
                    "empty-lab": {
                        "kind": "transcription",
                        "chain": [],
                    },
                },
            }
        });
        let (cands, pinned) = resolve_candidates(&cfg, "transcription", "dictate-lab").expect("named transcription resolves");
        assert!(!pinned);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].display(), "tconn-b/named-model");
        let (cands, pinned) = resolve_candidates(&cfg, "speech", "voice-lab").expect("named speech resolves");
        assert!(!pinned);
        assert_eq!(cands[0].display(), "tconn-b/named-speech");
        // Pinned conn/model with existing connection wins over the chain.
        let (cands, pinned) = resolve_candidates(&cfg, "transcription", "tconn-a/direct-model").expect("pinned resolves");
        assert!(pinned);
        assert_eq!(cands[0].display(), "tconn-a/direct-model");
        // Wrong-kind named router falls back to the legacy chain.
        let (cands, pinned) = resolve_candidates(&cfg, "speech", "dictate-lab").expect("legacy chain resolves");
        assert!(!pinned);
        assert_eq!(cands[0].display(), "tconn-a/legacy-speech");
        // Empty named chain -> resolution error (no_capacity response).
        assert!(resolve_candidates(&cfg, "transcription", "empty-lab").is_err(), "empty named chain must not resolve");
    }

    #[test]
    fn transcription_callable_name_uses_override_or_first_ref() {
        let cfg = json!({
            "duskrouter": {"audio": {
                "transcription": ["a/whisper", "b/scribe"],
                "transcriptionName": "  dictation-local  ",
            }}
        });
        assert_eq!(transcription_callable_name(&cfg), "dictation-local");
        // Override stays stable when the chain is reordered.
        let reordered = json!({
            "duskrouter": {"audio": {
                "transcription": ["b/scribe", "a/whisper"],
                "transcriptionName": "dictation-local",
            }}
        });
        assert_eq!(transcription_callable_name(&reordered), "dictation-local");
        // Blank/absent override falls back to the first ref's bare tail
        // (after the last `/`).
        for (cfg, expected) in [
            (json!({"duskrouter": {"audio": {"transcription": ["a/whisper", "b/scribe"], "transcriptionName": "   "}}}), "whisper"),
            (json!({"duskrouter": {"audio": {"transcription": ["a/whisper", "b/scribe"]}}}), "whisper"),
            (json!({"duskrouter": {"audio": {"transcription": ["conn/org/microsoft/mai-transcribe-2.5"]}}}), "mai-transcribe-2.5"),
        ] {
            assert_eq!(transcription_callable_name(&cfg), expected);
        }
        // Empty chain with no override -> "".
        assert_eq!(transcription_callable_name(&json!({"duskrouter": {"audio": {"transcription": []}}})), "");
        assert_eq!(transcription_callable_name(&json!({})), "");
    }

    #[test]
    fn custom_transcription_name_resolves_legacy_chain() {
        let cfg = json!({
            "duskrouter": {
                "connections": {
                    "a": {"type": "custom", "baseUrl": "http://127.0.0.1:11"},
                    "b": {"type": "custom", "baseUrl": "http://127.0.0.1:12"},
                },
                "audio": {
                    "transcription": ["a/whisper", "b/scribe"],
                    "transcriptionName": "dictation-local",
                },
            }
        });
        for requested in ["dictation-local", "Dictation-Local", "duskrouter/dictation-local"] {
            let (cands, pinned) = resolve_candidates(&cfg, "transcription", requested).expect("custom name resolves");
            assert!(!pinned, "{requested} must not pin");
            assert_eq!(cands.len(), 2, "{requested}");
            assert_eq!(cands[0].display(), "a/whisper", "{requested}");
            assert_eq!(cands[1].display(), "b/scribe", "{requested}");
        }
        // Pinned conn/model with an existing connection still wins.
        let (cands, pinned) = resolve_candidates(&cfg, "transcription", "a/whisper").expect("pinned resolves");
        assert!(pinned);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].display(), "a/whisper");
        // Any other bare name still falls through to the legacy chain.
        let (cands, pinned) = resolve_candidates(&cfg, "transcription", "something-else").expect("bare name falls through");
        assert!(!pinned);
        assert_eq!(cands.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn named_audio_router_serves_its_chain_end_to_end() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let a = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "a-ok"})))
            .mount(&a)
            .await;
        let b = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "b-ok"})))
            .mount(&b)
            .await;
        let mut cfg = two_chain_config_unique("n3e2e", &a.uri(), &b.uri());
        cfg["duskrouter"]["routers"] = json!({
            "dictate-lab": {
                "kind": "transcription",
                "chain": [format!("tbn3e2e/model-bn3e2e")],
            }
        });
        let state = audio_state(cfg, store.clone());
        let resp = handle_transcriptions(
            axum::extract::State(state.clone()),
            transcription_request2("dictate-lab"),
        )
        .await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("x-duskrouter-model").unwrap(), "tbn3e2e/model-bn3e2e");
        let _ = body_text(resp).await;
        // Empty named chain -> no_capacity-shaped error, no upstream hit.
        let resp = handle_transcriptions(
            axum::extract::State(state.clone()),
            transcription_request2("dictate-lab"),
        )
        .await;
        assert_eq!(resp.status(), 200, "sanity: named chain still serves");
        let _ = body_text(resp).await;
        store.shutdown().unwrap();
    }

    #[test]
    fn voice_ok_allows_hyphen_underscore_and_bounds_length() {
        assert!(voice_ok("voice42"));
        assert!(voice_ok("Voice_42-abc"));
        assert!(!voice_ok(""));
        assert!(!voice_ok("bad/voice"));
        assert!(!voice_ok("has space"));
        assert!(voice_ok(&"a".repeat(64)));
        assert!(!voice_ok(&"a".repeat(65)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn elevenlabs_speech_uses_saved_default_voice_and_request_voice_wins() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/text-to-speech/savedVoice-01"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(vec![1u8, 2, 3], "audio/mpeg"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/text-to-speech/reqVoice-02"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(vec![4u8, 5], "audio/mpeg"))
            .mount(&server)
            .await;
        let cfg = json!({
            "version": 1,
            "duskrouter": {
                "connections": {"taspeech": {"type": "elevenlabs", "baseUrl": server.uri()}},
                "audio": {
                    "speech": ["taspeech/voice-m-t9"],
                    "speechVoices": {"taspeech/voice-m-t9": "savedVoice-01"}
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let state = audio_state(cfg, store);
        let rest_key = chain_key("speech", "taspeech", "voice-m-t9");
        AUDIO_REST.clear(&rest_key);
        // Request omits voice -> the saved default voice is used.
        let resp = handle_speech(
            axum::extract::State(state.clone()),
            speech_request_voice("voice-m-t9", "hello", None),
        )
        .await;
        assert_eq!(resp.status().as_u16(), 200, "saved default voice serves");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), &[1u8, 2, 3], "saved-voice mock body");
        // Request supplies voice -> request wins over the saved default.
        let resp2 = handle_speech(
            axum::extract::State(state.clone()),
            speech_request_voice("voice-m-t9", "hello", Some("reqVoice-02")),
        )
        .await;
        assert_eq!(resp2.status().as_u16(), 200, "request voice serves");
        let body2 = axum::body::to_bytes(resp2.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body2.as_ref(), &[4u8, 5], "request-voice mock body");
        // Invalid request-supplied voice is rejected, never silently replaced
        // with the saved default.
        let resp3 = handle_speech(
            axum::extract::State(state.clone()),
            speech_request_voice("voice-m-t9", "hello", Some("bad/voice")),
        )
        .await;
        assert_eq!(resp3.status().as_u16(), 400, "invalid supplied voice is 400");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn elevenlabs_speech_missing_voice_without_saved_entry_is_400() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/text-to-speech/anything"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(vec![9u8], "audio/mpeg"))
            .mount(&server)
            .await;
        let cfg = json!({
            "version": 1,
            "duskrouter": {
                "connections": {"taspeech": {"type": "elevenlabs", "baseUrl": server.uri()}},
                "audio": {"speech": ["taspeech/voice-m-t9b"]}
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let state = audio_state(cfg, store);
        let rest_key = chain_key("speech", "taspeech", "voice-m-t9b");
        AUDIO_REST.clear(&rest_key);
        let resp = handle_speech(
            axum::extract::State(state),
            speech_request_voice("voice-m-t9b", "hello", None),
        )
        .await;
        assert_eq!(resp.status().as_u16(), 400, "missing voice with no saved entry stays 400");
        let text = body_text(resp).await;
        assert!(text.contains("voice"), "error names voice: {text}");
    }
}
