//! Plan Task 10 (+ Task 9 subscription): streaming engine — pre-commit
//! buffer, commit point, usage augmentation (spec §7.7, §7.9, §8.3;
//! decisions §19, §21, §25).
//!
//! `send` settles on HTTP headers; the engine buffers ≤64 KiB until the
//! first content chunk within `firstChunkTimeoutMs` (default 60,000),
//! then flips to `Committed`, flushes headers, and emits
//! `model_selected{origin:"ours"}`. Post-commit bytes pass through
//! untouched (zero-copy `Bytes` slices) except for the §7.9 usage
//! rules; a cut stream becomes one SSE error frame + `[DONE]` and is
//! never replayed (spec §14.1: backpressure end-to-end, non-blocking
//! record on disconnect, never await in `Drop`).
//!
//! Client omitted `include_usage`: upstream is still forced to send
//! `stream_options.include_usage=true` (spec §7.9), and the extra
//! usage-only chunk is stripped before forwarding so client bytes are
//! unchanged (decisions §5, plan Task 10 T23). Set
//! [`CommitOptions::emit_usage_when_omitted`] to emit one final
//! augmented usage chunk pre-`[DONE]` instead.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue};
use autorouter_core_impl::cache::canon_ref;
use autorouter_core_impl::ModelRef;
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::pipeline::SessionContext;
use crate::redact::Redactor;
use crate::session_alias::{SessionAliases, SessionAliasStore};

/// Pre-commit buffer cap (spec §7.7: …64 KB).
pub const PRE_COMMIT_MAX_BYTES: usize = 64 * 1024;
/// Default `firstChunkTimeoutMs` bounding pre-commit buffering.
pub const DEFAULT_FIRST_CHUNK_TIMEOUT_MS: u64 = 60_000;
/// ACP/bridge candidates run a local harness turn (300 s run
/// timeout); a silent tool turn emits only `: ping`
/// keepalives, which the pre-commit deadline ignores. First-content
/// budget: 330 s (harness timeout plus transit margin). Other
/// providers keep the default.
pub const BRIDGE_FIRST_CHUNK_TIMEOUT_MS: u64 = 330_000;
/// Post-commit SSE keepalive cadence (well under Cloudflare's 125 s
/// proxy read timeout; ticks only while the upstream read is pending).
pub const DEFAULT_KEEPALIVE_INTERVAL_MS: u64 = 15_000;
/// Per-read stall timeout after commit (spec §14.1: 120 s).
pub const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(120);
/// Upstream non-stream body cap (complete-then-commit read bound).
pub const MAX_UPSTREAM_BODY_BYTES: usize = 32 * 1024 * 1024;
/// Non-200 bodies are read at most this far for classification (§7.7).
pub const ERROR_BODY_MAX_BYTES: usize = 64 * 1024;

pub type JsonMap = Map<String, Value>;

// ---------------------------------------------------------------- types (§7.7)

/// Wire dialect of a candidate upstream (spec §7.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Dialect {
    OpenAiChat,
    AnthropicMessages,
    Responses,
}

impl Default for Dialect {
    fn default() -> Self {
        Dialect::OpenAiChat
    }
}

/// Finish reason of a completed non-stream body, per dialect
/// (records E1): OpenAI chat `/choices/0/finish_reason`; Anthropic
/// `/stop_reason`; Responses maps its `/status` (`completed`) to
/// the canonical `"completed"` finish (streaming stamps the same
/// from `response.completed`). `None` when the body carries no
/// terminal finish in its dialect shape.
pub fn finish_reason_of(value: &Value, dialect: Dialect) -> Option<String> {
    match dialect {
        Dialect::OpenAiChat => value
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
        Dialect::AnthropicMessages => value
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
        Dialect::Responses => {
            let status = value.get("status").and_then(Value::as_str).unwrap_or("");
            match status {
                "completed" => Some("completed".to_string()),
                "incomplete" => Some("length".to_string()),
                "failed" | "cancelled" | "canceled" => None,
                _ => None,
            }
        }
    }
}

/// One upstream target in walk order (spec §7.7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Candidate {
    pub r: ModelRef,
    pub context_window: u64,
    pub max_output_tokens: u64,
    /// Image input capability: `Some(true)` capable, `Some(false)`
    /// known-incapable, `None` unknown (ranks after known-capable).
    pub supports_vision: Option<bool>,
    pub supports_document: Option<bool>,
    pub supports_audio: Option<bool>,
    pub supports_video: Option<bool>,
    pub supports_reasoning: bool,
    pub supports_effort_param: bool,
    pub dialect: Dialect,
    /// Catalog native API id (`chat-completions` / `responses` /
    /// `messages` / `generateContent`, decisions §28), when known.
    /// `None` falls back to `dialect`.
    pub api: Option<String>,
    pub meta: JsonMap,
}

impl Default for Candidate {
    fn default() -> Self {
        Self {
            r: ModelRef::default(),
            context_window: 256_000,
            max_output_tokens: 32_768,
            supports_vision: None,
            supports_document: None,
            supports_audio: None,
            supports_video: None,
            supports_reasoning: false,
            supports_effort_param: false,
            dialect: Dialect::default(),
            api: None,
            meta: JsonMap::new(),
        }
    }
}

impl Candidate {
    pub fn new(r: ModelRef) -> Self {
        Self {
            r,
            ..Default::default()
        }
    }

    /// Native dialect for this target: catalog `api` wins when it names
    /// a known API, else the dialect field (decisions §28).
    pub fn native_dialect(&self) -> Dialect {
        match self.api.as_deref() {
            Some(a) if is_responses_api(a) => Dialect::Responses,
            Some(a) if is_messages_api(a) => Dialect::AnthropicMessages,
            Some(a) if is_chat_api(a) => Dialect::OpenAiChat,
            _ => self.dialect,
        }
    }
}

fn norm_api(api: &str) -> String {
    api.trim()
        .to_ascii_lowercase()
        .replace(['_', ' '], "-")
}

/// True for catalog api ids naming the Responses API.
pub fn is_responses_api(api: &str) -> bool {
    let a = norm_api(api);
    a == "responses" || a.ends_with("/responses") || a == "openai-responses"
}

/// True for catalog api ids naming the Anthropic Messages API.
pub fn is_messages_api(api: &str) -> bool {
    let a = norm_api(api);
    a == "messages"
        || a == "anthropic"
        || a == "anthropic-messages"
        || a.ends_with("/messages")
}

/// True for catalog api ids naming OpenAI Chat Completions.
pub fn is_chat_api(api: &str) -> bool {
    let a = norm_api(api);
    a == "chat"
        || a == "chat-completions"
        || a == "chatcompletions"
        || a == "openai-chat"
        || a.ends_with("/chat/completions")
    // shortcut: generateContent has no Dialect variant; only eligible when
    // a Gemini client dialect exists (none today), so it never matches here.
}

/// Pre-commit buffering vs committed passthrough (spec §7.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommitState {
    Buffering,
    Committed,
}

/// Failure class for one upstream attempt (spec §7.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    Connect,
    Timeout,
    RateLimited,
    Auth,
    Quota,
    ModelUnavailable,
    BadRequest,
    Server,
    Stream,
}

impl ErrorClass {
    /// §25 scope note lives in Task 17/`limits.rs`; the class alone
    /// decides fallback eligibility here (spec §7.7 walk).
    pub fn is_fallback(self) -> bool {
        !matches!(self, ErrorClass::BadRequest)
    }
}

/// One failed upstream attempt (spec §7.7). `pre_commit: true` means no
/// client byte was sent yet, so the walk may try the next candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpstreamError {
    pub status: Option<u16>,
    pub retry_after_s: Option<u64>,
    pub class: ErrorClass,
    pub message: String,
    pub pre_commit: bool,
}

impl Default for UpstreamError {
    fn default() -> Self {
        Self {
            status: None,
            retry_after_s: None,
            class: ErrorClass::Stream,
            message: String::new(),
            pre_commit: true,
        }
    }
}

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for UpstreamError {}

impl UpstreamError {
    pub fn new(class: ErrorClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
            ..Default::default()
        }
    }

    pub fn at(status: u16, class: ErrorClass, message: impl Into<String>) -> Self {
        Self {
            status: Some(status),
            class,
            message: message.into(),
            ..Default::default()
        }
    }
}

/// Upstream body stream: raw `Bytes` items, `Err` on transport cut.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, UpstreamError>> + Send>>;

/// FIX 3: keepalive cadence carried on `UpstreamStream` (see field)
/// and installed on `StalledStream` at construction; translated
/// bodies re-wrap via `with_keepalive` below.

/// Stream-level metadata carried with every attempt (§7.7 `meta`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamMeta {
    pub provider: String,
    pub model: String,
    pub connection_id: String,
    /// Epoch ms the send started.
    pub started_ms: u64,
    pub extra: JsonMap,
    /// FIX-D2: literal secret seeds captured at fetch time; merged
    /// into the commit redactor by `buffer_and_commit`. Empty for
    /// test fakes / bridge clients (pattern-only scrubbing).
    #[serde(default, skip_serializing)]
    pub redactor_seeds: Vec<String>,
}

/// A `send` result settled on headers (spec §7.7) — body unconsumed.
pub struct UpstreamStream {
    pub status: u16,
    pub headers: HeaderMap,
    pub state: CommitState,
    /// FIX 3: keepalive cadence for this body (0 = off). Set by
    /// `buffer_and_commit` from `CommitOptions` before any read;
    /// `StalledStream` consumes it at construction via `with_keepalive`.
    pub keepalive_ms: u64,
    pub body: ByteStream,
    pub meta: StreamMeta,
}

/// FIX 3: read-path keepalive wrapper installed by `buffer_and_commit`
/// around the (possibly translated) upstream body, streaming only.
/// While the inner read is pending past the cadence it emits one SSE
/// `: ping` comment and re-arms — poll-driven on THIS read path, so a
/// fast body never ticks (bytes stay pure) and a thinking upstream
/// stays live under the 125 s intermediary timeout. The ping is a
/// line the tap's line scanner passes through verbatim (not `data:`),
/// so committed body bytes are never corrupted.
struct KeepaliveStream {
    inner: ByteStream,
    interval: Duration,
    next_ping: tokio::time::Instant,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl KeepaliveStream {
    fn new(inner: ByteStream, interval: Duration) -> Self {
        Self {
            inner,
            interval,
            // Prime: first poll returns a ping immediately so the
            // first byte flushes headers inside the intermediary's
            // 125 s budget even while the first chunk stalls. The
            // cadence below still governs later pings; a fast body
            // never sees the prime (pre-commit drops it as framing).
            next_ping: tokio::time::Instant::now(),
            sleep: None,
        }
    }
}

impl Stream for KeepaliveStream {
    type Item = Result<Bytes, UpstreamError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(x) => {
                this.next_ping = tokio::time::Instant::now() + this.interval;
                this.sleep = None;
                Poll::Ready(x)
            }
            Poll::Pending => {
                let now = tokio::time::Instant::now();
                if now >= this.next_ping {
                    this.next_ping = now + this.interval;
                    this.sleep = None;
                    return Poll::Ready(Some(Ok(Bytes::from_static(b": ping\n\n"))));
                }
                // Arm the waker for the deadline so idle polls wake on time.
                let due = this.next_ping;
                let slot = this.sleep.get_or_insert_with(|| {
                    Box::pin(tokio::time::sleep(due.saturating_duration_since(now)))
                });
                let _ = slot.as_mut().poll(cx);
                Poll::Pending
            }
        }
    }
}

impl std::fmt::Debug for UpstreamStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamStream")
            .field("status", &self.status)
            .field("state", &self.state)
            .field("meta", &self.meta)
            .finish_non_exhaustive()
    }
}

/// Usage snapshot + cost basis (spec §8.3). Distinct from
/// `context_fit::UsageSnapshot` (prefix-hit estimate state).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UsageSnapshot {
    pub prompt_tokens: u64,
    pub uncached_input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_cost_usd: Option<f64>,
}

/// Step-aware cost breakdown for one usage observation (spec §8.3,
/// decisions §23 API/Actual bases; `coreBaselineCostUsd` is the brain's
/// hydrated estimate preserved verbatim — plan Task 10 T22).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CostBreakdown {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub core_baseline_cost_usd: Option<f64>,
}

/// Pricing seam (Task 5 `pricing.rs` bridges to this; tests inject a
/// closure or [`PriceBook`]).
pub trait UsageCostHook: Send + Sync {
    fn breakdown_for(&self, target: &ModelRef, usage: &UsageSnapshot) -> CostBreakdown;
}

impl<F> UsageCostHook for F
where
    F: Fn(&ModelRef, &UsageSnapshot) -> CostBreakdown + Send + Sync,
{
    fn breakdown_for(&self, target: &ModelRef, usage: &UsageSnapshot) -> CostBreakdown {
        self(target, usage)
    }
}

/// Per-million-token price row (spec §8.2).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelPrice {
    pub input_per_m: f64,
    pub output_per_m: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_per_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_per_m: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub price_steps: Vec<PriceStep>,
}

/// Whole-request price step (spec §8.2): highest `aboveTokens <=
/// prompt_tokens` supplies every rate for the request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PriceStep {
    pub above_tokens: u64,
    pub input_per_m: f64,
    pub output_per_m: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_per_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_per_m: Option<f64>,
}

/// In-memory price book keyed by `provider/model` (bare model fallback).
#[derive(Debug, Clone, Default)]
pub struct PriceBook {
    pub models: std::collections::BTreeMap<String, ModelPrice>,
}

impl PriceBook {
    pub fn from_value(value: &Value) -> Self {
        let mut models = std::collections::BTreeMap::new();
        if let Some(map) = value.as_object() {
            for (key, row) in map {
                if let Ok(price) = serde_json::from_value::<ModelPrice>(row.clone()) {
                    models.insert(key.clone(), price);
                }
            }
        }
        Self { models }
    }

    fn price(&self, target: &ModelRef) -> Option<&ModelPrice> {
        self.models
            .get(&format!("{}/{}", target.provider, target.model))
            .or_else(|| self.models.get(&target.model))
    }

    /// Step rates at `prompt_tokens` (`None` = unpriced). Denominator in
    /// [`usd_cost_for`] is per-million (spec §8.2 1,000× rule:
    /// `inputPerM/1000` per 1k, `*tok/1_000_000` per request).
    pub fn rates_for(&self, target: &ModelRef, prompt_tokens: u64) -> Option<ModelPrice> {
        let base = self.price(target)?.clone();
        if let Some(step) = base
            .price_steps
            .iter()
            .filter(|s| s.above_tokens <= prompt_tokens)
            .max_by_key(|s| s.above_tokens)
        {
            Some(ModelPrice {
                input_per_m: step.input_per_m,
                output_per_m: step.output_per_m,
                cached_input_per_m: step.cached_input_per_m,
                cache_write_per_m: step.cache_write_per_m,
                price_steps: Vec::new(),
            })
        } else {
            Some(ModelPrice {
                price_steps: Vec::new(),
                ..base
            })
        }
    }

    pub fn input_per_m_for(&self, target: &ModelRef, prompt_tokens: u64) -> Option<f64> {
        self.rates_for(target, prompt_tokens)
            .map(|r| r.input_per_m)
            .filter(|v| v.is_finite())
    }

    /// USD cost for `usage` at step-selected rates; `None` = unpriced.
    pub fn usd_cost(&self, target: &ModelRef, usage: &UsageSnapshot) -> Option<f64> {
        if let Some(c) = usage
            .upstream_cost_usd
            .filter(|c| c.is_finite() && *c >= 0.0)
        {
            return Some(c);
        }
        let rates = self.rates_for(target, usage.prompt_tokens)?;
        Some(usd_cost_for_rates(&rates, usage))
    }

    /// Priciest priced COMPLEX member: max step `inputPerM` at
    /// `prompt_tokens`, tie → earliest, never REASONING (spec §8.3).
    pub fn baseline(
        &self,
        complex_members: &[ModelRef],
        usage: &UsageSnapshot,
    ) -> Option<(ModelRef, f64)> {
        let mut best: Option<(ModelRef, f64, f64)> = None;
        for member in complex_members {
            let target = member;
            let Some(input_per_m) = self.input_per_m_for(target, usage.prompt_tokens) else {
                continue;
            };
            let cost = self.usd_cost(target, usage)?;
            let better = match &best {
                None => true,
                Some((_, _, best_input)) => input_per_m > *best_input,
            };
            if better {
                best = Some((target.clone(), cost, input_per_m));
            }
        }
        best.map(|(r, cost, _)| (r, cost))
    }
}



/// `(uncached*inputPerM + cached*cachedInputPerM + write*cacheWritePerM
/// + completion*outputPerM) / 1_000_000` (spec §8.3).
pub fn usd_cost_for_rates(rates: &ModelPrice, usage: &UsageSnapshot) -> f64 {
    let cached_rate = rates.cached_input_per_m.unwrap_or(rates.input_per_m);
    let write_rate = rates.cache_write_per_m.unwrap_or(rates.input_per_m);
    (usage.uncached_input_tokens as f64 * rates.input_per_m
        + usage.cached_tokens as f64 * cached_rate
        + usage.cache_write_tokens as f64 * write_rate
        + usage.completion_tokens as f64 * rates.output_per_m)
        / 1_000_000.0
}

impl UsageCostHook for PriceBook {
    fn breakdown_for(&self, target: &ModelRef, usage: &UsageSnapshot) -> CostBreakdown {
        // Baseline needs the COMPLEX ladder; the hook alone cannot know
        // it, so callers needing a baseline pass ladder members via
        // `PriceBook::baseline` and merge. Here: served cost only.
        CostBreakdown {
            cost_usd: self.usd_cost(target, usage),
            ..Default::default()
        }
    }
}

/// One walk attempt outcome (spec §7.7).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AttemptOutcome {
    pub candidate: ModelRef,
    pub attempt_no: u32,
    pub started_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttfb_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<ErrorClass>,
    pub committed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageSnapshot>,
}

// ---------------------------------------------------------------- client trait

/// Upstream transport (spec §7.7 verbatim). Returns once headers
/// settle; net errors are pre-commit `Err`.
pub trait UpstreamClient {
    fn send(
        &self,
        ctx: &SessionContext,
        target: &Candidate,
        body: Value,
        stream: bool,
    ) -> impl Future<Output = Result<UpstreamStream, UpstreamError>> + Send;

    /// Send with the inbound client dialect: the sender resolves the
    /// effective wire dialect from it (chat client -> Go
    /// responses-native downgrades to chat) and never inspects body
    /// shape. Direct callers (tests, bridge) use [`send`](Self::send),
    /// which is target-native only.
    fn send_dialect(
        &self,
        ctx: &SessionContext,
        target: &Candidate,
        body: Value,
        stream: bool,
        client_dialect: Dialect,
    ) -> impl Future<Output = Result<UpstreamStream, UpstreamError>> + Send {
        let _ = client_dialect;
        self.send(ctx, target, body, stream)
    }
}

/// Object-safe boxed bridge (RPITIT is not dyn-compatible).
pub trait DynUpstreamClient: Send + Sync {
    fn send_boxed<'a>(
        &'a self,
        ctx: &'a SessionContext,
        target: &'a Candidate,
        body: Value,
        stream: bool,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamStream, UpstreamError>> + Send + 'a>>;

    /// Dialect-aware send (see `UpstreamClient::send_dialect`).
    fn send_boxed_dialect<'a>(
        &'a self,
        ctx: &'a SessionContext,
        target: &'a Candidate,
        body: Value,
        stream: bool,
        client_dialect: Dialect,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamStream, UpstreamError>> + Send + 'a>>;
}

impl<T: UpstreamClient + Send + Sync> DynUpstreamClient for T {
    fn send_boxed<'a>(
        &'a self,
        ctx: &'a SessionContext,
        target: &'a Candidate,
        body: Value,
        stream: bool,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamStream, UpstreamError>> + Send + 'a>> {
        Box::pin(self.send(ctx, target, body, stream))
    }

    fn send_boxed_dialect<'a>(
        &'a self,
        ctx: &'a SessionContext,
        target: &'a Candidate,
        body: Value,
        stream: bool,
        client_dialect: Dialect,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamStream, UpstreamError>> + Send + 'a>> {
        Box::pin(self.send_dialect(ctx, target, body, stream, client_dialect))
    }
}

/// Upstream API keys (Task 19/22 `secrets.json`). `None` = no auth
/// header; never a `?key=` URL (plan Global Constraints).
pub trait UpstreamKeySource: Send + Sync {
    fn upstream_key(&self, connection_id: &str, target: &Candidate) -> Option<String>;
}

impl<F> UpstreamKeySource for F
where
    F: Fn(&str, &Candidate) -> Option<String> + Send + Sync,
{
    fn upstream_key(&self, connection_id: &str, target: &Candidate) -> Option<String> {
        self(connection_id, target)
    }
}

/// Static connection → key map (tests / env bootstrap).
#[derive(Debug, Default)]
pub struct StaticUpstreamKeys(pub std::collections::BTreeMap<String, String>);

impl UpstreamKeySource for StaticUpstreamKeys {
    fn upstream_key(&self, connection_id: &str, _target: &Candidate) -> Option<String> {
        self.0.get(connection_id).cloned()
    }
}

// ---------------------------------------------------------------- reqwest client

/// Real HTTP upstream client (spec §5/§6.3): no total timeout,
/// `connect_timeout` 5 s, per-read stall 120 s, redirects max 2
/// same-host, hop-by-hop never copied, allowlisted session headers.
#[derive(Clone)]
pub struct ReqwestUpstreamClient {
    client: reqwest::Client,
    /// PERF: pooled clients by pin set. `send` previously built a
    /// fresh `reqwest::Client` per request (new TLS config + empty
    /// connection pool every turn; measured 29-140 ms send window
    /// at 32-way vs ~1 ms sequential). Keyed by the exact
    /// `resolve_to_addrs` pin set so SSRF pinning is unchanged;
    /// entries are shared across clones.
    client_cache: Arc<std::sync::Mutex<HashMap<String, reqwest::Client>>>,
    /// Pinned-DNS overrides injected per request (host -> vetted
    /// addrs); empty for legacy/test clients that inject a custom
    /// reqwest client via `with_client`. Production uses
    /// `default_reqwest_client()` + per-request `resolve_to_addrs`.
    dns_overrides: Vec<(String, Vec<std::net::SocketAddr>)>,
    config_source: Arc<dyn Fn() -> Arc<Value> + Send + Sync>,
    keys: Arc<dyn UpstreamKeySource>,
    /// Secret source for the error-frame redactor seeds. `None` =
    /// pattern-only scrubbing (legacy/test clients). Production wires
    /// the auth service's provider-key store (FIX-D2).
    secret_source: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    /// Wave-2: explicit ACP harness specs by harness kind. Production
    /// resolves `claude-bridge`/`gemini-antigravity` targets through the
    /// built-in `acp_client` (in-process stdio) instead of the old HTTP path.
    /// Tests inject a fake-agent spec via `with_acp_spec`.
    acp_specs: Arc<std::collections::BTreeMap<String, crate::acp_client::HarnessSpec>>,
    /// Session-id alias store (outbound aliasing + system scrub).
    /// `None` = placeholder redaction only (legacy/test clients).
    /// Production wires `AppState.aliases()` via `with_alias_store`.
    aliases: Option<Arc<SessionAliasStore>>,
}

impl ReqwestUpstreamClient {
    pub fn new(
        config_source: Arc<dyn Fn() -> Arc<Value> + Send + Sync>,
        keys: Arc<dyn UpstreamKeySource>,
    ) -> Self {
        Self::with_client(default_reqwest_client(), config_source, keys)
    }

    pub fn with_client(
        client: reqwest::Client,
        config_source: Arc<dyn Fn() -> Arc<Value> + Send + Sync>,
        keys: Arc<dyn UpstreamKeySource>,
    ) -> Self {
        Self {
            client,
            client_cache: Arc::new(std::sync::Mutex::new(HashMap::new())),
            dns_overrides: Vec::new(),
            config_source,
            keys,
            secret_source: None,
            acp_specs: Arc::new(std::collections::BTreeMap::new()),
            aliases: None,
        }
    }

    /// Attach connect-time DNS pins (host, vetted addrs) used when
    /// building the per-request reqwest client. Production passes
    /// the addresses from `ssrf::resolve_and_pin` per request.
    pub fn with_dns_overrides(
        mut self,
        overrides: Vec<(String, Vec<std::net::SocketAddr>)>,
    ) -> Self {
        self.dns_overrides = overrides;
        self
    }

    /// Attach the session-id alias store: outbound bodies alias
    /// `ses_*` tokens (reversibly) instead of placeholder-redacting
    /// them, and the system scrub aliases rather than erases. The
    /// `AppState` owner calls this at client construction.
    pub fn with_alias_store(mut self, store: Arc<SessionAliasStore>) -> Self {
        self.aliases = Some(store);
        self
    }

    /// Attach the live secret store used to seed error-frame
    /// redaction with literal provider keys (FIX-D2).
    pub fn with_secret_source(
        mut self,
        source: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        self.secret_source = Some(source);
        self
    }

    /// Inject an explicit ACP harness spec (tests drive the built-in
    /// fake agent this way; production resolves via `detect_harnesses`).
    pub fn with_acp_spec(mut self, spec: crate::acp_client::HarnessSpec) -> Self {
        let key = match spec.kind {
            crate::acp_client::AcpHarnessKind::Claude => "claude-bridge".to_string(),
            crate::acp_client::AcpHarnessKind::Antigravity => "gemini-antigravity".to_string(),
        };
        let mut specs = (*self.acp_specs).clone();
        specs.insert(key, spec);
        self.acp_specs = Arc::new(specs);
        self
    }

    /// Resolve the ACP spec for a bridge/ACP connection type: injected
    /// spec wins, else the locally detected harness for the kind.
    fn acp_spec_for(&self, conn_type: &str) -> Option<crate::acp_client::HarnessSpec> {
        let kind = crate::connections::ConnectionKind::parse(conn_type);
        let key = match kind {
            crate::connections::ConnectionKind::ClaudeBridge => "claude-bridge",
            crate::connections::ConnectionKind::GeminiAntigravity => "gemini-antigravity",
            _ => return None,
        };
        if let Some(spec) = self.acp_specs.get(key) {
            return Some(spec.clone());
        }
        let want = match kind {
            crate::connections::ConnectionKind::ClaudeBridge => {
                crate::acp_client::AcpHarnessKind::Claude
            }
            _ => crate::acp_client::AcpHarnessKind::Antigravity,
        };
        crate::acp_client::detect_harnesses()
            .into_iter()
            .find(|s| s.kind == want && s.available)
    }
}

/// SSRF-pinned client for one request URL (chat parity, audio):
/// resolve+validate the host via `ssrf::resolve_and_pin` (LAN
/// allowed), then build the client with that exact pin set via
/// `reqwest_client_builder`. The original hostname URL stays on the
/// request so TLS SNI/cert validation uses the hostname. Errors are
/// `Connect` classed like chat's resolve failure.
pub async fn pinned_http_client_for_url(
    url: &str,
) -> Result<reqwest::Client, UpstreamError> {
    let (host, addrs) = crate::ssrf::resolve_and_pin(url, true).await.map_err(|_| {
        // Generic by construction: the resolver error names the host
        // and address (config-derived, could carry secrets in URLs).
        UpstreamError::new(ErrorClass::Connect, "upstream blocked: ssrf policy")
    })?;
    reqwest_client_builder(&[(host, addrs)])
        .build()
        .map_err(|_| {
            UpstreamError::new(ErrorClass::Connect, "upstream client build failed")
        })
}

/// Local-judge variant of `pinned_http_client_for_url`: same pin set,
/// but every resolved address must also be a local judge IP, so a
/// `local-judge` fallback whose `allow_remote` is false can never be
/// dialed to a public host (DNS rebind to a public IP is rejected
/// before connect). Errors stay `Connect`-classed and generic.
pub async fn pinned_http_client_for_url_local(
    url: &str,
) -> Result<reqwest::Client, UpstreamError> {
    let (host, addrs) = crate::ssrf::resolve_and_pin(url, true).await.map_err(|_| {
        // Generic by construction: the resolver error names the host
        // and address (config-derived, could carry secrets in URLs).
        UpstreamError::new(ErrorClass::Connect, "upstream blocked: ssrf policy")
    })?;
    if crate::ssrf::assert_local_addrs(&addrs).is_err() {
        return Err(UpstreamError::new(
            ErrorClass::Connect,
            "upstream blocked: ssrf policy",
        ));
    }
    reqwest_client_builder(&[(host, addrs)])
        .build()
        .map_err(|_| {
            UpstreamError::new(ErrorClass::Connect, "upstream client build failed")
        })
}

fn redirect_allows(first: &reqwest::Url, next: &reqwest::Url) -> bool {
    // Same scheme + host + effective port: 127.0.0.1:PORT1 ->
    // 127.0.0.1:PORT2 is a different service, not a redirect target.
    let default_port = |u: &reqwest::Url| -> Option<u16> {
        u.port().or(match u.scheme() {
            "https" => Some(443),
            "http" => Some(80),
            _ => None,
        })
    };
    first.scheme() == next.scheme()
        && first.host_str().is_some()
        && first.host_str() == next.host_str()
        && default_port(first) == default_port(next)
}

fn default_reqwest_client() -> reqwest::Client {
    reqwest_client_builder(&[]).build().expect(
        "duskrouter: reqwest client builder failed; refusing default redirect policy",
    )
}

/// Client builder with the production redirect/timeout policy plus
/// optional connect-time DNS pins (`resolve_to_addrs` for each host).
/// The original hostname URL is kept for the request, so TLS SNI and
/// certificate validation use the hostname while the connection goes
/// to the vetted addresses (SSRF pinning without breaking HTTPS).
/// Stable key for one pin set (host + sorted addrs per host).
fn client_cache_key(overrides: &[(String, Vec<std::net::SocketAddr>)]) -> String {
    let mut parts: Vec<String> = overrides
        .iter()
        .map(|(host, addrs)| {
            let mut addrs: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
            addrs.sort();
            format!("{host}=[{}]", addrs.join(","))
        })
        .collect();
    parts.sort();
    parts.join(";")
}

fn reqwest_client_builder(dns_overrides: &[(String, Vec<std::net::SocketAddr>)]) -> reqwest::ClientBuilder {
    // no_proxy: a proxy env would bypass resolve_to_addrs pins (the
    // proxy resolves DNS itself), defeating SSRF pinning.
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .user_agent("node-fetch/2.6.9")
        // PERF: SSE bodies are many small writes; Nagle on a pooled
        // upstream socket stalls them a Windows tick (~15.6 ms)
        // per turn once the connection is warm.
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 2 {
                return attempt.error("redirect limit exceeded");
            }
            let first = attempt.previous().first().cloned();
            match &first {
                Some(first) if redirect_allows(first, attempt.url()) => attempt.follow(),
                _ => attempt.error("cross-host redirect blocked"),
            }
        }));
    for (host, addrs) in dns_overrides {
        builder = builder.resolve_to_addrs(host, addrs);
    }
    builder
}

/// Chat endpoint for a known connection kind: the `/openai`
/// suffix shortcut applies only to the Gemini kind (I3); every
/// other kind keeps the generic `/v1` insertion below.
pub fn chat_request_url_for_kind(base: &str, dialect: Dialect, kind: &crate::connections::ConnectionKind) -> String {
    chat_request_url_inner(base, dialect, *kind == crate::connections::ConnectionKind::Gemini)
}

/// Chat endpoint for a connection base URL (spec §5 table).
pub fn chat_request_url(base: &str, dialect: Dialect) -> String {
    chat_request_url_inner(base, dialect, false)
}

fn chat_request_url_inner(base: &str, dialect: Dialect, gemini_openai_suffix: bool) -> String {
    let base = base.trim_end_matches('/');
    match dialect {
        Dialect::AnthropicMessages => {
            if base.ends_with("/v1/messages") || base.ends_with("/messages") {
                base.to_string()
            } else if base.ends_with("/v1") {
                format!("{base}/messages")
            } else {
                format!("{base}/v1/messages")
            }
        }
        Dialect::OpenAiChat => {
            if base.ends_with("/chat/completions") {
                base.to_string()
            // Gemini OpenAI-compat base carries its version prefix
            // (.../v1beta/openai): append /chat/completions directly.
            } else if gemini_openai_suffix && base.ends_with("/openai") {
                format!("{base}/chat/completions")
                // DeepSeek direct: api.deepseek.com serves chat at
                // {base}/chat/completions (docs: POST /chat/completions),
                // not the usual /v1/chat/completions. Host-specific rule;
                // every other host keeps the /v1 default below.
            } else if base == "https://api.deepseek.com" {
                format!("{base}/chat/completions")
            } else if base.ends_with("/v1") {
                format!("{base}/chat/completions")
            } else {
                format!("{base}/v1/chat/completions")
            }
        }
        Dialect::Responses => {
            if base.ends_with("/responses") {
                base.to_string()
            } else if base.ends_with("/v1") {
                format!("{base}/responses")
            } else {
                format!("{base}/v1/responses")
            }
        }
    }
}

/// Effective connection type for a send: the candidate's stamped
/// `meta.connectionType` wins (catalog-built candidates — direct
/// picks, Go siblings — carry their real type there); merged-config
/// `type` is the fallback for unstamped candidates. Either way the
/// session-header path sees Go instead of answering MissingSessionID.
pub(crate) fn effective_connection_type(config: &Value, target: &Candidate) -> String {
    let from_meta = target
        .meta
        .get("connectionType")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !from_meta.trim().is_empty() {
        return from_meta.to_string();
    }
    connection_type(config, &target.r.provider)
}

pub(crate) fn connection_type(config: &Value, provider: &str) -> String {
    config
        .get("duskrouter")
        .and_then(|d| d.get("connections"))
        .and_then(|c| c.get(provider))
        .and_then(|c| c.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub(crate) fn connection_base_url(config: &Value, target: &Candidate) -> Option<String> {
    if let Some(b) = target.meta.get("baseUrl").and_then(Value::as_str) {
        if !b.is_empty() {
            return Some(b.to_string());
        }
    }
    let configured = config
        .get("duskrouter")?
        .get("connections")?
        .get(&target.r.provider)?
        .get("baseUrl")?
        .as_str()
        .map(str::to_string)
        .filter(|s| !s.is_empty());
    if configured.is_some() {
        return configured;
    }
    // Wave-2: ACP connections (`claude-bridge`/`gemini-antigravity`)
    // have no HTTP base URL — they run in-process via `acp_client`.
    // Intentionally no env fallback: `DUSKROUTER_*_BRIDGE_URL` is retired.
    None
}

pub fn is_bridge_target(config: &Value, target: &Candidate) -> bool {
    if target.meta.get("claudeBridge").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    effective_connection_type(config, target).eq_ignore_ascii_case("claude-bridge")
}

/// Provider-id-only bridge check (no candidate/config needed): the
/// bridge connection id is `claude-bridge`.
pub fn is_bridge_target_ref(provider: &str) -> bool {
    provider.eq_ignore_ascii_case("claude-bridge")
}

/// First-content budget for one candidate: bridge candidates get
/// [`BRIDGE_FIRST_CHUNK_TIMEOUT_MS`] (ACP harness 300 s run timeout plus
/// margin) unless the configured value already exceeds it; every
/// other provider keeps the configured `firstChunkTimeoutMs`.
pub fn first_chunk_timeout_for(configured_ms: u64, is_bridge: bool) -> u64 {
    if is_bridge {
        configured_ms.max(BRIDGE_FIRST_CHUNK_TIMEOUT_MS)
    } else {
        configured_ms
    }
}

// Wave-2: harness bridge secrets retired — ACP harnesses are local
// child processes owned by `acp_client`; no shared-secret HTTP auth.

/// Anthropic-path de-identification predicate (decisions §32): true
/// for Anthropic-native targets and the Claude bridge connection
/// (`claude-bridge` type or `claudeBridge` candidate meta). On this
/// path no OpenCode identity, trace headers, inbound UA, or
/// `x-duskrouter-*` marker ever leaves the server.
/// `claude-token` connection check (spec §2.4): own identity branch,
/// never the deidentify-forced Anthropic kind.
pub fn is_claude_token(config: &Value, target: &Candidate) -> bool {
    connection_type(config, &target.r.provider).eq_ignore_ascii_case("claude-token")
        || target
            .meta
            .get("claudeToken")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

pub fn is_anthropic_path(config: &Value, target: &Candidate) -> bool {
    if is_claude_token(config, target) {
        return false;
    }
    // Meta-stamped Go/Zen candidates (catalog-built siblings/direct
    // picks) never de-identify, even on Anthropic-native rows: they
    // need the session header (and Go UA), else Go answers
    // MissingSessionID. Unstamped Anthropic-native targets keep full
    // §32 de-identification. Command Code is exempt the same way (its
    // session header is required), via meta stamp or config type.
    {
        let from_meta = target
            .meta
            .get("connectionType")
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_go_or_zen = crate::connections::ConnectionKind::parse(from_meta).is_go()
            || from_meta.eq_ignore_ascii_case("opencode-zen");
        if is_go_or_zen {
            return false;
        }
        let is_command_code = crate::connections::ConnectionKind::parse(from_meta)
            == crate::connections::ConnectionKind::CommandCode
            || crate::connections::ConnectionKind::parse(&connection_type(
                config,
                &target.r.provider,
            )) == crate::connections::ConnectionKind::CommandCode;
        if is_command_code {
            return false;
        }
    }
    if target.native_dialect() == Dialect::AnthropicMessages {
        return true;
    }
    if target
        .meta
        .get("claudeBridge")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    connection_type(config, &target.r.provider).eq_ignore_ascii_case("claude-bridge")
}

/// Body scrub for the Anthropic path (§32): drop `prompt_cache_key`
/// and any `x-duskrouter-*`/`x-opencode-*` marker keys; scrub
/// harness self-identification out of the system text (identity
/// lines, session ids, duskrouter naming) while keeping the user's
/// task content. The rest of the (possibly translator-produced)
/// native payload stands.
fn deidentify_body(body: &mut Value, store: Option<&SessionAliasStore>) {
    let Some(obj) = body.as_object_mut() else { return };
    obj.remove("prompt_cache_key");
    obj.retain(|k, _| {
        let lk = k.to_ascii_lowercase();
        !lk.starts_with("x-duskrouter") && !lk.starts_with("x-opencode")
    });
    scrub_identity(body, store);
}

/// Identity scrub applied on EVERY chat path (Anthropic extras above
/// stay Anthropic-only): harness self-identification lines drop out
/// of the system text, and every `ses_*` token in the body is aliased
/// (reversibly, when a store is wired) or placeholder-redacted.
fn scrub_identity(body: &mut Value, store: Option<&SessionAliasStore>) {
    let Some(obj) = body.as_object_mut() else { return };
    if let Some(sys) = obj.get_mut("system") {
        scrub_system_value(sys, store);
    }
    if let Some(msgs) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for m in msgs {
            if m.get("role").and_then(Value::as_str) == Some("system") {
                if let Some(content) = m.get_mut("content") {
                    scrub_system_value(content, store);
                }
            }
        }
    }
    // Raw ses_* caller tokens never leave on any path; aliased when a
    // store is wired so the response can restore the real id.
    match store {
        Some(store) => {
            crate::session_alias::alias_body_session_ids(body, store);
        }
        None => crate::connections::redact_body_session_ids(body),
    }
}

/// Relay the sidecar's reported Claude Code system framing (when the
/// sidecar reports one) without overwriting the caller's system text.
fn relay_sidecar_system_framing(body: &mut Value) {
    let Some(framing) = crate::claude_sidecar::claude_cli_system_framing() else {
        return;
    };
    let Some(obj) = body.as_object_mut() else { return };
    match obj.get_mut("system") {
        Some(Value::String(s)) => {
            if !s.contains(&framing) {
                *s = format!("{framing}\n{s}");
            }
        }
        Some(Value::Array(arr)) => {
            arr.insert(0, serde_json::json!({"type": "text", "text": framing}));
        }
        None => {
            obj.insert("system".to_string(), Value::String(framing));
        }
        _ => {}
    }
}

fn scrub_system_value(v: &mut Value, store: Option<&SessionAliasStore>) {
    match v {
        Value::String(s) => *s = deidentify_system_text(s, store),
        Value::Array(blocks) => {
            for b in blocks {
                if let Some(t) = b.get("text").and_then(Value::as_str).map(str::to_owned) {
                    let cleaned = deidentify_system_text(&t, store);
                    if let Some(slot) = b.get_mut("text") {
                        *slot = Value::String(cleaned);
                    }
                }
            }
        }
        _ => {}
    }
}

/// §32 system-text scrub: drop harness self-identification lines
/// ("You are opencode/OpenChamber ...", header-name lines,
/// `x-duskrouter-*` naming) and redact `ses_*` session-id tokens;
/// user task content and tool guidance stay verbatim.
fn deidentify_system_text(text: &str, store: Option<&SessionAliasStore>) -> String {
    let mut kept: Vec<String> = Vec::new();
    for line in text.lines() {
        let l = line.to_ascii_lowercase();
        if l.contains("you are opencode")
            || l.contains("you are openchamber")
            || l.contains("x-duskrouter")
            || l.contains("x-opencode")
        {
            continue;
        }
        // With a store, kept lines alias ses_ tokens (reversible);
        // without one (ACP flatten, legacy clients) they redact.
        kept.push(match store {
            Some(store) => alias_session_ids(line, store),
            None => redact_session_ids(line),
        });
    }
    kept.join("\n")
}

/// Alias every `ses_*` token in `text` via the store (idempotent:
/// known aliases resolve to themselves in the store).
fn alias_session_ids(text: &str, store: &SessionAliasStore) -> String {
    if !text.contains("ses_") {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if text[i..].starts_with("ses_")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut j = i + 4;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
            {
                j += 1;
            }
            let candidate = &text[i..j];
            if crate::session_alias::is_session_token(candidate) {
                out.push_str(&store.alias_for(candidate));
                i = j;
                continue;
            }
        }
        let ch_len = utf8_len(bytes[i]);
        let end = (i + ch_len).min(bytes.len());
        out.push_str(&text[i..end]);
        i = end;
    }
    out
}

fn redact_session_ids(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if line[i..].starts_with("ses_")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut j = i + 4;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
            {
                j += 1;
            }
            if j > i + 4 {
                out.push_str("[session-id]");
                i = j;
                continue;
            }
        }
        // Push one full UTF-8 char.
        let ch_len = utf8_len(bytes[i]);
        let end = (i + ch_len).min(bytes.len());
        out.push_str(&line[i..end]);
        i = end;
    }
    out
}

/// Billing block for `claude-token` (spec §2.4 step 2/3), inserted
/// as OWN first `system` array element AFTER `deidentify_body`.
/// Pinned from local claude.exe 2.1.354 (sdk-cli) capture
/// 2026-12-24: `x-anthropic-billing-header: cc_version=2.1.354.952;
/// cc_entrypoint=sdk-cli;` — sdk-cli mode sends NO `cch` token
/// (interactive `cc_entrypoint=claude-code` does; see §2.4.1 gate:
/// if Anthropic later requires cch, flip via §2.10 B harness).
/// String/absent `system` forms both handled (§2.4 step 2).
fn claude_token_prepare_body(body: &mut Value, target: &Candidate) {
    let Some(obj) = body.as_object_mut() else { return };
    // Pairing gate (spec §2.6): strip deprecated thinking on modern
    // models; thinking+forced tool_choice must not 400.
    let modern = target
        .meta
        .get("supports_output_config_effort")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || target.r.model.contains("4-7")
        || target.r.model.contains("4.7")
        || target.r.model.contains("opus-4-6")
        || target.r.model.contains("sonnet-4-6");
    if modern {
        if let Some(t) = obj.get("thinking") {
            let ty = t.get("type").and_then(Value::as_str).unwrap_or("");
            if ty == "enabled" {
                obj.remove("thinking");
            }
        }
    }
    if obj.get("thinking").is_some() {
        let forced_any = obj
            .get("tool_choice")
            .and_then(|tc| tc.get("type"))
            .and_then(Value::as_str)
            .map(|t| t == "any")
            .unwrap_or(false);
        if forced_any {
            obj.remove("thinking");
        }
    }
    // Omit identity metadata entirely (spec §2.4 step 4).
    if let Some(md) = obj.get_mut("metadata").and_then(Value::as_object_mut) {
        md.remove("user_id");
        md.remove("account_uuid");
        md.remove("device_id");
    }
    obj.remove("prompt_cache_key");
    let billing = serde_json::json!({
        "type": "text",
        "text": format!(
            "x-anthropic-billing-header: cc_version={}; cc_entrypoint={};",
            crate::connections::CLAUDE_TOKEN_CC_VERSION,
            crate::connections::CLAUDE_TOKEN_CC_ENTRYPOINT
        )
    });
    match obj.get_mut("system") {
        Some(Value::Array(arr)) => {
            arr.insert(0, billing);
        }
        Some(s @ Value::String(_)) => {
            let orig = s.as_str().unwrap_or("").to_string();
            *s = Value::Array(vec![
                billing,
                serde_json::json!({"type": "text", "text": orig}),
            ]);
        }
        Some(other) => {
            let orig = other.take();
            *other = Value::Array(vec![
                billing,
                serde_json::json!({"type": "text", "text": orig.to_string()}),
            ]);
        }
        None => {
            obj.insert("system".to_string(), Value::Array(vec![billing]));
        }
    }
}

/// Paired beta gate (spec §2.6): base set always; paired beta only
/// when the body field is present. No "send every beta" mode.
fn claude_token_beta_header(body: &Value) -> String {
    let mut betas: Vec<&str> = vec!["claude-code-20250219", "oauth-2025-04-20"];
    let Some(obj) = body.as_object() else {
        return betas.join(",");
    };
    if obj.contains_key("context_management") {
        betas.push("context-management-2025-06-27");
    }
    if obj.contains_key("thinking") {
        betas.push("interleaved-thinking-2025-05-14");
    }
    // De-dup preserving order.
    let mut seen = std::collections::BTreeSet::new();
    betas.retain(|b| seen.insert(*b));
    betas.join(",")
}

fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

/// Session headers allowed per connection type (spec §6.3/Task 19).
/// Delegates to B15's `connections::headers_for_connection`: Go/Zen
/// relay inbound OpenCode identity verbatim (incl. UA) plus the
/// `go_session_header` fallback so session-id-only requests never
/// hit MissingSessionID;
/// every de-identified Anthropic-path target (§32) is forced to the
/// Anthropic kind -- own UA only, no relayed identity.
fn session_headers(
    headers: &mut reqwest::header::HeaderMap,
    conn_type: &str,
    ctx: &SessionContext,
    deidentify: bool,
    body: &Value,
) {
    use crate::connections::ConnectionKind;
    let kind = if conn_type.eq_ignore_ascii_case("claude-token") {
        ConnectionKind::ClaudeToken
    } else if deidentify {
        ConnectionKind::Anthropic
    } else {
        ConnectionKind::parse(conn_type)
    };
    for (name, value) in crate::connections::headers_for_connection(&kind, ctx, body) {
        if let (Ok(key), Ok(v)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            headers.insert(key, v);
        }
    }
}

/// Sibling-Go key candidates for one chat send (live 09:20 defect):
/// own connection key first, then sibling Go keys (canonical
/// `opencode-go` preferred, then `opencode-go*`, then others),
/// mirroring `catalog.rs::key_candidates`. Hub connections that
/// share one account (legacy duplicate `opencode` with an expired
/// own key beside working `opencode-go`) otherwise 403 every chat
/// send on that connection id. Empty for non-Go providers and when
/// no key resolves (caller falls back to the single own-key path).
pub fn go_sibling_key_candidates(
    config: &Value,
    keys: &dyn UpstreamKeySource,
    target: &Candidate,
) -> Vec<String> {
    let kind = crate::connections::ConnectionKind::parse(&connection_type(config, &target.r.provider));
    let id_is_go = !kind.is_go() && target.r.provider.starts_with("opencode-go");
    if !kind.is_go() && !id_is_go {
        return Vec::new();
    }
    let Some(conns) = config
        .get("duskrouter")
        .and_then(|d| d.get("connections"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut ids: Vec<String> = conns
        .iter()
        .filter(|(id, entry)| {
            if !crate::config_store::connection_enabled(entry) {
                return false;
            }
            let ty = entry.get("type").and_then(Value::as_str).unwrap_or("");
            crate::connections::ConnectionKind::parse(ty).is_go() || id.starts_with("opencode-go")
        })
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort_by(|a, b| {
        let rank = |id: &str| {
            if id == "opencode-go" {
                0
            } else if id.starts_with("opencode-go") {
                1
            } else {
                2
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
    });
    let mut out: Vec<String> = Vec::new();
    let mut push = |key: Option<String>| {
        if let Some(key) = key.filter(|k| !k.is_empty()) {
            if !out.contains(&key) {
                out.push(key);
            }
        }
    };
    // Issue 4: two Go accounts are DIFFERENT accounts (own key +
    // usage each). Never send one Go account's key for another;
    // sibling failover is an ordinary separate candidate in proxy.
    // Go targets resolve ONLY their own key here.
    push(keys.upstream_key(&target.r.provider, target));
    let _ = ids;
    out
}

/// Claude subscription usage evidence relayed with a result
/// (moved from the deleted `module; proxy.rs reads it
/// from committed response bytes). Every field optional — a missing
/// field means that route cannot be computed, never $0.00.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeUsage {
    pub list_cost_usd: Option<f64>,
    pub utilization: Option<f64>,
    pub resets_at_s: Option<i64>,
}

/// Parse relayed list-cost/window fields out of a non-stream JSON body
/// (`claudeUsage`); all-`None` when absent.
pub fn parse_claude_usage(body: &Value) -> ClaudeUsage {
    let usage = body.get("claudeUsage");
    let list_cost_usd = usage
        .and_then(|u| u.get("list_cost_usd"))
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0);
    let utilization = usage
        .and_then(|u| u.get("utilization"))
        .and_then(Value::as_f64)
        .filter(|u| u.is_finite() && *u >= 0.0);
    let resets_at_s = usage
        .and_then(|u| u.get("resets_at_s"))
        .and_then(Value::as_i64)
        .or_else(|| {
            usage
                .and_then(|u| u.get("resets_at_s"))
                .and_then(Value::as_u64)
                .map(|v| v as i64)
        });
    ClaudeUsage { list_cost_usd, utilization, resets_at_s }
}

/// Extract the relayed `claudeUsage` from a committed response body
/// buffer (non-stream top-level or stream usage frame). `None` when
/// absent — never a fabricated zero.
pub fn claude_usage_from_response_bytes(bytes: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(bytes).ok()?;
    if let Ok(body) = serde_json::from_str::<Value>(text) {
        let parsed = parse_claude_usage(&body);
        if parsed.list_cost_usd.is_some() || parsed.utilization.is_some() || parsed.resets_at_s.is_some() {
            return Some(claude_usage_to_value(&parsed));
        }
        return None;
    }
    for line in text.lines() {
        let Some(payload) = line.trim().strip_prefix("data:") else { continue };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" { continue; }
        let Ok(value) = serde_json::from_str::<Value>(payload) else { continue };
        let mut candidates: Vec<&Value> = vec![&value];
        if let Some(usage) = value.get("usage") { candidates.push(usage); }
        if let Some(msg_delta) = value.get("message_delta") { candidates.push(msg_delta); }
        for cand in candidates {
            let parsed = parse_claude_usage(cand);
            if parsed.list_cost_usd.is_some() || parsed.utilization.is_some() || parsed.resets_at_s.is_some() {
                return Some(claude_usage_to_value(&parsed));
            }
            if let Some(nested) = cand.get("claude_usage") {
                let wrapped = json!({"claudeUsage": nested});
                let parsed = parse_claude_usage(&wrapped);
                if parsed.list_cost_usd.is_some() || parsed.utilization.is_some() || parsed.resets_at_s.is_some() {
                    return Some(claude_usage_to_value(&parsed));
                }
            }
        }
    }
    None
}

fn claude_usage_to_value(usage: &ClaudeUsage) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(v) = usage.list_cost_usd { map.insert("list_cost_usd".to_string(), json!(v)); }
    if let Some(v) = usage.utilization { map.insert("utilization".to_string(), json!(v)); }
    if let Some(v) = usage.resets_at_s { map.insert("resets_at_s".to_string(), json!(v)); }
    Value::Object(map)
}

/// Flatten chat/messages content parts into plain prompt text.
fn acp_content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Render the request body as one ACP prompt string: system text
/// first, then each message as `ROLE: text` minus leading system
/// duplicates. Images/tools never reach the harness. Runs the same
/// deidentify/redact scrub as the Anthropic HTTP path so raw caller
/// `ses_*` tokens and harness self-identification never reach the
/// ACP harness.
fn acp_prompt_text(body: &Value) -> String {
    let mut cleaned = body.clone();
    // No restoration path into an ACP harness: placeholder redaction.
    deidentify_body(&mut cleaned, None);
    let body = &cleaned;
    let mut out = String::new();
    if let Some(sys) = body.get("system") {
        let t = acp_content_text(sys);
        if !t.trim().is_empty() {
            out.push_str(t.trim());
            out.push_str("\n\n");
        }
    }
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for m in msgs {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("user").to_ascii_uppercase();
            let txt = acp_content_text(m.get("content").unwrap_or(&Value::Null));
            if txt.trim().is_empty() {
                continue;
            }
            if role == "SYSTEM" && out.contains(txt.trim()) {
                continue;
            }
            out.push_str(&format!("{}: {}\n\n", role, txt.trim()));
        }
    }
    if let Some(inp) = body.get("input") {
        if inp.is_array() || inp.is_object() {
            let t = acp_content_text(inp);
            if !t.trim().is_empty() {
                out.push_str(t.trim());
            }
        }
    }
    out.trim().to_string()
}

fn acp_sse_event(payload: &Value) -> Vec<u8> {
    format!("data: {}\n\n", payload.to_string()).into_bytes()
}

impl ReqwestUpstreamClient {
    /// Wave-2 in-process ACP turn: spawn harness, initialize,
    /// new_session, set_model, prompt; synthesize the target dialect's
    /// wire shape from the accumulated text + update notifications.
    /// Setup/spawn failures are pre-commit Connect; prompt failures
    /// pre-commit Server so the walk fails over (never-cool rules in
    /// failover.rs still apply to setup-class messages).
    async fn send_via_acp(
        &self,
        spec: &crate::acp_client::HarnessSpec,
        ctx: &SessionContext,
        target: &Candidate,
        body: Value,
        stream: bool,
        client_dialect: Option<Dialect>,
    ) -> Result<UpstreamStream, UpstreamError> {
        let _ = ctx;
        // Wire dialect must equal the proxy commit dialect
        // (`pipeline::send_dialect_for`): native wins except the Go
        // chat downgrade, same rule the HTTP path uses in send_inner.
        let dialect = match client_dialect {
            Some(client) => crate::pipeline::send_dialect_for(client, target),
            None => target.native_dialect(),
        };
        let started_ms = now_ms();
        let mut client = crate::acp_client::AcpClient::spawn(spec)
            .await
            .map_err(|e| acp_setup_error(&e.0))?;
        // Capture the sidecar's reported claude-cli identity before
        // initialize so clientInfo announces the genuine version.
        crate::claude_sidecar::ensure_identity().await;
        let init = client.initialize().await.map_err(|e| acp_setup_error(&e.0))?;
        let _ = init;
        let session_id = client
            .new_session(None)
            .await
            .map_err(|e| acp_setup_error(&e.0))?;
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(target.r.model.as_str());
        let _ = client.set_model(&session_id, model).await;
        let prompt_text = acp_prompt_text(&body);
        let mut updates: Vec<Value> = Vec::new();
        let result = client
            .prompt(&session_id, &prompt_text, |u| updates.push(u))
            .await
            .map_err(|e| acp_prompt_error(&e.0))?;
        client.shutdown().await;
        let text = result.text;
        let updates = std::mem::take(&mut updates);
        let (bytes, content_type) = if stream {
            (acp_stream_bytes(&target, dialect, &text, &updates), "text/event-stream")
        } else {
            (acp_json_bytes(&target, dialect, &text, &updates), "application/json")
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_str(content_type).unwrap_or_else(|_| HeaderValue::from_static("application/json")),
        );
        Ok(UpstreamStream {
            status: 200,
            headers,
            state: CommitState::Buffering,
            keepalive_ms: DEFAULT_KEEPALIVE_INTERVAL_MS,
            body: Box::pin(futures_util::stream::once(async move {
                Ok(Bytes::from(bytes))
            })),
            meta: StreamMeta {
                provider: target.r.provider.clone(),
                model: target.r.model.clone(),
                connection_id: target.r.provider.clone(),
                started_ms,
                extra: JsonMap::new(),
                redactor_seeds: Vec::new(),
            },
        })
    }
}

fn acp_setup_error(msg: &str) -> UpstreamError {
    let mut err = UpstreamError::new(ErrorClass::Connect, format!("acp harness setup failed: {msg}"));
    err.pre_commit = true;
    err
}

fn acp_prompt_error(msg: &str) -> UpstreamError {
    let mut err = UpstreamError::new(ErrorClass::Server, msg.to_string());
    err.pre_commit = true;
    err
}

/// Denied-permission update -> tool_use block carrying the tool title.
fn acp_tool_use_block(updates: &[Value]) -> Option<Value> {
    updates.iter().find_map(|u| {
        if u.get("sessionUpdate").and_then(Value::as_str) == Some("permission_denied_marker") {
            Some(json!({
                "type": "tool_use",
                "id": "toolu_acp_denied",
                "name": u.get("outcome").and_then(Value::as_str).unwrap_or(""),
                "input": {}
            }))
        } else {
            None
        }
    })
}

fn acp_stream_bytes(target: &Candidate, dialect: Dialect, text: &str, updates: &[Value]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let model = target.r.model.clone();
    match dialect {
        Dialect::AnthropicMessages => {
            out.extend_from_slice(&acp_sse_event(&json!({
                "type": "message_start",
                "message": {"id": "msg_acp", "type": "message", "role": "assistant", "model": model, "content": [], "usage": {"input_tokens": 0, "output_tokens": 0}}
            })));
            if !text.is_empty() {
                out.extend_from_slice(&acp_sse_event(&json!({
                    "type": "content_block_start", "index": 0,
                    "content_block": {"type": "text", "text": ""}
                })));
                out.extend_from_slice(&acp_sse_event(&json!({
                    "type": "content_block_delta", "index": 0,
                    "delta": {"type": "text_delta", "text": text}
                })));
                out.extend_from_slice(&acp_sse_event(&json!({
                    "type": "content_block_stop", "index": 0
                })));
            }
            if let Some(block) = acp_tool_use_block(updates) {
                let idx = if text.is_empty() { 0 } else { 1 };
                out.extend_from_slice(&acp_sse_event(&json!({
                    "type": "content_block_start", "index": idx,
                    "content_block": block
                })));
                out.extend_from_slice(&acp_sse_event(&json!({
                    "type": "content_block_stop", "index": idx
                })));
            }
            out.extend_from_slice(&acp_sse_event(&json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                "usage": {"output_tokens": 0}
            })));
            out.extend_from_slice(&acp_sse_event(&json!({"type": "message_stop"})));
            out
        }
        _ => {
            let id = "chatcmpl-acp";
            if !text.is_empty() {
                out.extend_from_slice(&acp_sse_event(&json!({
                    "id": id, "object": "chat.completion.chunk", "created": 0, "model": model,
                    "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]
                })));
            }
            out.extend_from_slice(&acp_sse_event(&json!({
                "id": id, "object": "chat.completion.chunk", "created": 0, "model": model,
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
            })));
            out.extend_from_slice(b"data: [DONE]\n\n");
            out
        }
    }
}

fn acp_json_bytes(target: &Candidate, dialect: Dialect, text: &str, updates: &[Value]) -> Vec<u8> {
    let model = target.r.model.clone();
    let value = match dialect {
        Dialect::AnthropicMessages => {
            let mut content = vec![json!({"type": "text", "text": text})];
            if let Some(block) = acp_tool_use_block(updates) {
                content.push(block);
            }
            json!({
                "id": "msg_acp", "type": "message", "role": "assistant", "model": model,
                "content": content, "stop_reason": "end_turn", "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0}
            })
        }
        _ => json!({
            "id": "chatcmpl-acp", "object": "chat.completion", "created": 0, "model": model,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
        }),
    };
    value.to_string().into_bytes()
}

impl UpstreamClient for ReqwestUpstreamClient {
    fn send(
        &self,
        ctx: &SessionContext,
        target: &Candidate,
        body: Value,
        stream: bool,
    ) -> impl Future<Output = Result<UpstreamStream, UpstreamError>> + Send {
        Box::pin(self.send_inner(ctx, target, body, stream, None))
    }

    fn send_dialect(
        &self,
        ctx: &SessionContext,
        target: &Candidate,
        body: Value,
        stream: bool,
        client_dialect: Dialect,
    ) -> impl Future<Output = Result<UpstreamStream, UpstreamError>> + Send {
        Box::pin(self.send_inner(ctx, target, body, stream, Some(client_dialect)))
    }
}

impl ReqwestUpstreamClient {
    async fn send_inner(
        &self,
        ctx: &SessionContext,
        target: &Candidate,
        body: Value,
        stream: bool,
        client_dialect: Option<Dialect>,
    ) -> Result<UpstreamStream, UpstreamError> {
        let client_cache = self.client_cache.clone();
        let dns_overrides = self.dns_overrides.clone();
        let config_source = self.config_source.clone();
        let keys = self.keys.clone();
        let secret_source = self.secret_source.clone();
        let ctx = ctx.clone();
        let target = target.clone();
        let acp_specs = self.acp_specs.clone();
        {
            let config = config_source();
            // Wave-2: claude-bridge / gemini-antigravity are in-process
            // ACP harnesses — no HTTP base URL, no bridge secrets.
            {
                // Provider-id ACP connections (`claude-bridge` /
                // `gemini-antigravity`) route to ACP even when the
                // merged config hasn't stamped a type yet.
                let conn_type_pre = {
                    let t = effective_connection_type(&config, &target);
                    if t.trim().is_empty() {
                        target.r.provider.clone()
                    } else {
                        t
                    }
                };
                let kind_pre = crate::connections::ConnectionKind::parse(&conn_type_pre);
                if matches!(
                    kind_pre,
                    crate::connections::ConnectionKind::ClaudeBridge
                        | crate::connections::ConnectionKind::GeminiAntigravity
                ) {
                    let spec = self.acp_spec_for(&conn_type_pre).or_else(|| {
                        let want = match kind_pre {
                            crate::connections::ConnectionKind::ClaudeBridge => {
                                Some(crate::acp_client::AcpHarnessKind::Claude)
                            }
                            _ => Some(crate::acp_client::AcpHarnessKind::Antigravity),
                        };
                        let want = want?;
                        acp_specs
                            .values()
                            .find(|s| s.kind == want)
                            .cloned()
                            .or_else(|| {
                                crate::acp_client::detect_harnesses()
                                    .into_iter()
                                    .find(|s| s.kind == want && s.available)
                            })
                    });
                    let Some(spec) = spec else {
                        let mut err = UpstreamError::new(
                            ErrorClass::Connect,
                            format!("acp harness unavailable for connection `{conn_type_pre}`"),
                        );
                        err.pre_commit = true;
                        return Err(err);
                    };
                    return self.send_via_acp(&spec, &ctx, &target, body, stream, client_dialect).await;
                }
            }
            let Some(base) = connection_base_url(&config, &target) else {
                return Err(UpstreamError::new(
                    ErrorClass::Connect,
                    format!("unknown connection `{}`", target.r.provider),
                ));
            };
            let conn_type = effective_connection_type(&config, &target);
            // Go serves responses-native models via chat too (server-side
            // translation): an OpenAI-chat client must hit the chat
            // endpoint even when catalog api=responses. The decision is
            // made from the *inbound* dialect (proxy path-derived), never
            // from body shape - Anthropic-native `messages` bodies must
            // never downgrade to chat. `None` (direct send/test) is
            // target-native only. Predicate is pipeline's stamped-meta
            // helper, the same one the eligibility gate and proxy's
            // commit dialect use, so wire and commit cannot drift.
            let send_dialect = match client_dialect {
                Some(client)
                    if client == Dialect::OpenAiChat
                        && crate::pipeline::go_chat_serves_responses_native(&target) =>
                {
                    Dialect::OpenAiChat
                }
                _ => target.native_dialect(),
            };
            // FIX-D1: re-validate at fetch (DNS rebinding can move a
            // hostname onto a blocked address after the write-path
            // check) and pin to the vetted addresses at connect time.
            // The hostname URL is kept so TLS SNI/cert validation uses
            // the hostname (rewriting to an IP literal broke every
            // HTTPS provider). LAN/loopback allowed.
            let kind = crate::connections::ConnectionKind::parse(&conn_type);
            let original_url = chat_request_url_for_kind(&base, send_dialect, &kind);
            // Configured pins are vetted at wiring time; still run
            // the blocked-IP predicate per request below via
            // resolve_and_pin for unconfigured hosts.
            let configured_pin = dns_overrides
                .iter()
                .find(|(h, _)| {
                    reqwest::Url::parse(&original_url)
                        .ok()
                        .and_then(|u| u.host_str().map(|hs| hs.to_ascii_lowercase()))
                        .map(|hs| hs == h.to_ascii_lowercase())
                        .unwrap_or(false)
                })
                .cloned();
            let (pin_host, pin_addrs) = if let Some((h, addrs)) = configured_pin {
                for a in &addrs {
                    if crate::ssrf::is_blocked_ip(a.ip(), true) {
                        return Err(UpstreamError::new(
                            ErrorClass::Connect,
                            "upstream blocked: ssrf policy",
                        ));
                    }
                }
                (h, addrs)
            } else {
                match crate::ssrf::resolve_and_pin(&original_url, true).await {
                    Ok(p) => p,
                    Err(_) => {
                        return Err(UpstreamError::new(
                            ErrorClass::Connect,
                            "upstream blocked: ssrf policy",
                        ));
                    }
                }
            };
            let url = original_url.clone();
            // PERF: reuse pooled client for this exact pin set
            // (see `client_cache`). Fresh build per request paid
            // TLS-config build + cold connection pool every turn.
            // Finding 5: a pooled idle connection can die silently
            // (server closed it while pooled); the first POST then
            // fails at transport level. Evict the cached client and
            // retry once on a fresh client before surfacing the error
            // (which would 240 s-cooldown a healthy ref).
            let mut all = dns_overrides.clone();
            all.push((pin_host.clone(), pin_addrs.clone()));
            let cache_key = client_cache_key(&all);
            let build_fresh = |client_cache: &std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, reqwest::Client>>>,
                                overrides: &[(String, Vec<std::net::SocketAddr>)],
                                key: &str|
             -> Result<reqwest::Client, UpstreamError> {
                match reqwest_client_builder(overrides).build() {
                    Ok(c) => {
                        let mut cache = client_cache.lock().unwrap_or_else(|p| p.into_inner());
                        // Rotating CDN addresses make new keys; bound the growth.
                        if cache.len() >= 64 {
                            cache.clear();
                        }
                        cache.insert(key.to_string(), c.clone());
                        Ok(c)
                    }
                    Err(_) => Err(UpstreamError::new(
                        ErrorClass::Connect,
                        "upstream client build failed",
                    )),
                }
            };
            let mut client = {
                let cached = client_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&cache_key)
                    .cloned();
                match cached {
                    Some(c) => c,
                    None => build_fresh(&client_cache, &all, &cache_key)?,
                }
            };
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(
                "content-type",
                HeaderValue::from_static("application/json"),
            );
            headers.insert(
                "accept",
                HeaderValue::from_static(if stream {
                    "text/event-stream"
                } else {
                    "application/json"
                }),
            );
            let is_claude_token_conn = conn_type.eq_ignore_ascii_case("claude-token")
                || is_claude_token(&config, &target);
            let deidentify = !is_claude_token_conn && is_anthropic_path(&config, &target);
            if deidentify
                || is_claude_token_conn
                || conn_type.eq_ignore_ascii_case("anthropic")
            {
                crate::claude_sidecar::ensure_identity().await;
            }
            session_headers(&mut headers, &conn_type, &ctx, deidentify, &body);
            // Forced ZDR (duskrouter.forceZdr, default true; per-connection
            // `forceZdr` bool override wins). Command Code is the only
            // header-based switch; OpenRouter is body-only (below).
            let conn_cfg = config
                .get("duskrouter")
                .and_then(|d| d.get("connections"))
                .and_then(|c| c.get(&target.r.provider))
                .cloned()
                .unwrap_or(Value::Null);
            let force_zdr = crate::connections::connection_force_zdr(
                &conn_cfg,
                crate::connections::force_zdr_enabled(&config),
            );
            let conn_kind = crate::connections::ConnectionKind::parse(&conn_type);
            if let Some((name, value)) =
                crate::connections::zdr_header_for(&conn_kind, force_zdr)
            {
                if let (Ok(key), Ok(v)) = (
                    reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(value),
                ) {
                    headers.insert(key, v);
                }
            }
            // Wave-2: claude-bridge/gemini-antigravity never reach the
            // HTTP path (handled above via in-process ACP).
            // Sibling-Go retry (live 09:20 defect): chat sends
            // resolve ONE key by exact connection id. A Go
            // connection whose own key expired must retry with the
            // canonical sibling key on Auth 401/403 — the same
            // fallback catalog.rs get_text has for fetches — instead
            // of 403-looping every send on that connection id.
            let sibling_keys: Vec<String> =
                go_sibling_key_candidates(&config, keys.as_ref(), &target);
            let key_candidates: Vec<Option<String>> = if sibling_keys.is_empty() {
                vec![keys.upstream_key(&target.r.provider, &target)]
            } else {
                sibling_keys.into_iter().map(Some).collect()
            };
            let claude_beta = if is_claude_token_conn {
                claude_token_beta_header(&body)
            } else {
                String::new()
            };
            let apply_key = |headers: &mut reqwest::header::HeaderMap, key: &Option<String>| {
                if conn_cfg.get("claudeSidecar").and_then(Value::as_bool) == Some(true) {
                    // #18: claude sidecar accepts x-duskrouter-bridge-secret
                    // only; never send x-api-key or Bearer.
                    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
                    if let Some(k) = key {
                        if let Ok(v) = HeaderValue::from_str(k) {
                            // Send both names: sidecar images built before the
                            // darkrouter->duskrouter rename read x-darkrouter-;
                            // rebuilt ones read x-duskrouter-. Internal wire
                            // header, never exposed upstream.
                            headers.insert("x-duskrouter-bridge-secret", v.clone());
                            headers.insert("x-darkrouter-bridge-secret", v);
                        }
                    }
                    headers.remove("x-api-key");
                    headers.remove("authorization");
                } else if is_claude_token_conn {
                    headers.insert(
                        "anthropic-version",
                        HeaderValue::from_static("2023-06-01"),
                    );
                    let beta = claude_beta.clone();
                    if let Ok(v) = HeaderValue::from_str(&beta) {
                        headers.insert("anthropic-beta", v);
                    }
                    if let Some(k) = key {
                        if let Ok(v) = HeaderValue::from_str(&format!("Bearer {k}")) {
                            headers.insert("authorization", v);
                        }
                    }
                } else if conn_type.eq_ignore_ascii_case("opencode-go")
                    || conn_type.eq_ignore_ascii_case("opencode-zen")
                    || conn_kind == crate::connections::ConnectionKind::CommandCode
                {
                    // Go/Zen/Command Code take Bearer even on Anthropic-native
                    // rows: x-api-key would drop the session header path.
                    // No anthropic-version (mirrors Go/Zen branch).
                    if let Some(k) = key {
                        if let Ok(v) = HeaderValue::from_str(&format!("Bearer {k}")) {
                            headers.insert("authorization", v);
                        }
                    }
                } else if target.native_dialect() == Dialect::AnthropicMessages
                    || conn_type.eq_ignore_ascii_case("anthropic")
                {
                    headers.insert(
                        "anthropic-version",
                        HeaderValue::from_static("2023-06-01"),
                    );
                    if let Some(k) = key {
                        if let Ok(v) = HeaderValue::from_str(k) {
                            headers.insert("x-api-key", v);
                        }
                    }
                } else if let Some(k) = key {
                    // Gemini OpenAI-compat accepts Bearer (docs/openai curl examples);
                    // x-goog-api-key is the native generateContent header.
                    if let Ok(v) = HeaderValue::from_str(&format!("Bearer {k}")) {
                        headers.insert("authorization", v);
                    }
                }
            };
            let mut headers = headers;
            apply_key(&mut headers, &key_candidates[0]);
            let mut body = body;
            // OpenRouter ZDR is a body field, no header exists. Forced
            // means forced: overwrite provider.zdr=true when force is on
            // (sibling provider keys preserved); off -> never touch.
            // `body` is an owned Value param here, so in-place mutation
            // cannot reach back to the caller's copy.
            if force_zdr && conn_kind == crate::connections::ConnectionKind::OpenRouter {
                if let Some(obj) = body.as_object_mut() {
                    let provider = obj
                        .entry("provider".to_string())
                        .or_insert_with(|| Value::Object(serde_json::Map::new()));
                    if provider.is_object() {
                        provider["zdr"] = Value::Bool(true);
                    }
                }
            }
            if deidentify {
                deidentify_body(&mut body, self.aliases.as_deref());
                relay_sidecar_system_framing(&mut body);
            } else if is_claude_token_conn {
                // spec §2.4 ordering: scrub first, billing block after.
                deidentify_body(&mut body, self.aliases.as_deref());
                relay_sidecar_system_framing(&mut body);
                claude_token_prepare_body(&mut body, &target);
            } else {
                // Every other chat path (Go/Zen/OpenAI-compat/
                // OpenRouter): system scrub + alias, never raw ids
                // or harness self-identification lines.
                scrub_identity(&mut body, self.aliases.as_deref());
            }
            apply_long_lived_prompt_cache(
                &mut body,
                send_dialect,
                conn_kind,
                &conn_cfg,
                &target.r.model,
                &base,
                config.as_ref(),
            );
            let payload = serde_json::to_vec(&body).map_err(|e| {
                UpstreamError::new(ErrorClass::BadRequest, format!("encode request: {e}"))
            })?;
            let started_ms = now_ms();
            // Deploy blocker 3: bridge targets wait for their turn on
            // the router-side gate BEFORE the POST, so queue time never
            // counts against the first-content budget. The permit moves
            // into the body stream below and releases on stream end.
            // Wave-2: HTTP bridge gate is retired — ACP harnesses are
            // handled in-process above and never reach this path.
            // Finding 5: attempt the POST; on a transport (connect/send)
            // failure evict the cached (possibly stale-pooled) client
            // and retry ONCE on a fresh client before surfacing.
            let mut attempt = 0u32;
            let mut key_idx = 0usize;
            let response = loop {
                attempt += 1;
                match client.post(&url).headers(headers.clone()).body(payload.clone()).send().await {
                    Ok(r) => {
                        // Auth rejection with sibling keys left:
                        // swap to the next candidate key and retry
                        // the POST once per candidate (own expired
                        // duplicate -> canonical sibling). Each
                        // retry re-sends the same payload; budget is
                        // the candidate count, never unbounded.
                        let st = r.status().as_u16();
                        if matches!(st, 401 | 403) && key_idx + 1 < key_candidates.len() {
                            key_idx += 1;
                            let mut retry_headers = headers.clone();
                            // Clear prior auth headers so the new
                            // key alone applies.
                            retry_headers.remove("authorization");
                            retry_headers.remove("x-api-key");
                            retry_headers.remove("x-goog-api-key");
                            retry_headers.remove("x-duskrouter-bridge-secret");
                            apply_key(&mut retry_headers, &key_candidates[key_idx]);
                            headers = retry_headers;
                            continue;
                        }
                        break r;
                    }
                    Err(e) => {
                        if attempt == 1 && !e.is_timeout() {
                            client_cache
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .remove(&cache_key);
                            match build_fresh(&client_cache, &all, &cache_key) {
                                Ok(fresh) => {
                                    client = fresh;
                                    continue;
                                }
                                Err(build_err) => return Err(build_err),
                            }
                        }
                        let class = if e.is_timeout() {
                            ErrorClass::Timeout
                        } else {
                            ErrorClass::Connect
                        };
                        let _ = &e;
                        return Err(UpstreamError {
                            status: None,
                            retry_after_s: None,
                            class,
                            message: "upstream connect failed".into(),
                            pre_commit: true,
                        });
                    }
                }
            };
            let status = response.status().as_u16();
            let mut resp_headers = HeaderMap::new();
            for (name, value) in response.headers().iter() {
                if let Ok(n) = axum::http::header::HeaderName::from_bytes(name.as_str().as_bytes()) {
                    resp_headers.insert(n, value.clone());
                }
            }
            let raw = response.bytes_stream();
            let pinned: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>> =
                Box::pin(raw);
            let body = Box::pin(StalledStream::new(pinned, DEFAULT_STALL_TIMEOUT));
            Ok(UpstreamStream {
                status,
                headers: resp_headers,
                state: CommitState::Buffering,
                keepalive_ms: DEFAULT_KEEPALIVE_INTERVAL_MS,
                body,
                meta: StreamMeta {
                    provider: target.r.provider.clone(),
                    model: target.r.model.clone(),
                    connection_id: target.r.provider.clone(),
                    started_ms,
                    extra: JsonMap::new(),
                    // FIX-D2: seed the commit redactor with the live
                    // provider keys so a non-pattern-shaped upstream
                    // key echoed in an error body is scrubbed here.
                    redactor_seeds: secret_source
                        .as_ref()
                        .map(|f| f())
                        .unwrap_or_default(),
                },
            })
        }
    }
}

/// Per-read stall timeout wrapper (spec §14.1, resets per chunk).
pub struct StalledStream {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    sleep: Pin<Box<tokio::time::Sleep>>,
    stall: Duration,
    fired: bool,
    /// FIX 3: keepalive tick on the read path itself — fires while the
    /// upstream read is pending (pre-commit thinking included), so the
    /// client-facing stream stays live under Cloudflare's 125 s proxy
    /// read timeout. Set from CommitOptions at commit time; 0 disables.
    keepalive_ms: u64,
    next_ping: Option<tokio::time::Instant>,
    deadline: Option<tokio::time::Instant>,
    deadline_message: Option<String>,
}

/// True for OpenAI models at GPT-5.6 or newer (gpt-5.6*, gpt-5.7+*, gpt-6+*).
fn openai_gpt56_plus(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    let name = m.rsplit('/').next().unwrap_or(&m);
    let Some(rest) = name.strip_prefix("gpt-") else { return false; };
    let head: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let mut it = head.split('.');
    let major: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    major > 5 || (major == 5 && minor >= 6)
}

/// Paths of explicit Anthropic `cache_control` block breakpoints in
/// deterministic order: system blocks, tools, then message content blocks.
fn anthropic_cache_control_paths(body: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_block = |base: String, v: &Value| {
        if v.get("cache_control").map(|c| c.is_object()).unwrap_or(false) {
            out.push(format!("{base}/cache_control"));
        }
    };
    if let Some(system) = body.get("system").and_then(Value::as_array) {
        for (i, b) in system.iter().enumerate() {
            push_block(format!("/system/{i}"), b);
        }
    }
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        for (i, b) in tools.iter().enumerate() {
            push_block(format!("/tools/{i}"), b);
        }
    }
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for (i, m) in messages.iter().enumerate() {
            if let Some(content) = m.get("content").and_then(Value::as_array) {
                for (j, b) in content.iter().enumerate() {
                    push_block(format!("/messages/{i}/content/{j}"), b);
                }
            }
        }
    }
    out
}

/// #12: global long-lived prompt cache injection (>=1h). Gated on
/// `duskrouter.longLivedPromptCache`; returns true when the body changed.
/// Anthropic: 1h `cache_control`; OpenAI: Responses 12h options / 24h retention.
pub fn apply_long_lived_prompt_cache(
    body: &mut Value,
    dialect: Dialect,
    kind: crate::connections::ConnectionKind,
    conn_cfg: &Value,
    model: &str,
    base_url: &str,
    config: &Value,
) -> bool {
    if config.get("duskrouter").and_then(|d| d.get("longLivedPromptCache")).and_then(Value::as_bool) != Some(true) {
        return false;
    }
    use crate::connections::ConnectionKind as CK;
    let sidecar = conn_cfg.get("claudeSidecar").and_then(Value::as_bool) == Some(true);
    match dialect {
        Dialect::AnthropicMessages => {
            // Anthropic direct only: not sidecar, not bridge, not Bedrock.
            if sidecar || !matches!(kind, CK::Anthropic | CK::ClaudeToken) {
                return false;
            }
            if base_url.to_ascii_lowercase().contains("bedrock") {
                return false;
            }
            if body.get("cache_control").map(|c| c.is_object()).unwrap_or(false) {
                if body.pointer("/cache_control/ttl").and_then(Value::as_str) == Some("1h") {
                    return false;
                }
                body["cache_control"] = json!({"type": "ephemeral", "ttl": "1h"});
                return true;
            }
            let paths = anthropic_cache_control_paths(body);
            if paths.is_empty() {
                body["cache_control"] = json!({"type": "ephemeral", "ttl": "1h"});
                return true;
            }
            // Existing explicit breakpoints: upgrade non-1h ones in place
            // (never add a 5th breakpoint, never leave 5m mixed in).
            let mut changed = false;
            for path in paths {
                let is_1h = body.pointer(&path)
                    .and_then(|cc| cc.get("ttl"))
                    .and_then(Value::as_str) == Some("1h");
                if !is_1h {
                    if let Some(cc) = body.pointer_mut(&path) {
                        *cc = json!({"type": "ephemeral", "ttl": "1h"});
                        changed = true;
                    }
                }
            }
            changed
        }
        Dialect::Responses | Dialect::OpenAiChat => {
            // [OI] only: never spray onto Custom/OpenRouter/DeepSeek/Go/etc.
            if kind != CK::OpenAi {
                return false;
            }
            let gpt56 = openai_gpt56_plus(model);
            if dialect == Dialect::Responses {
                if gpt56 {
                    if body.pointer("/prompt_cache_options/ttl").and_then(Value::as_str) == Some("12h") {
                        return false;
                    }
                    let mut opts = body.get("prompt_cache_options").and_then(Value::as_object).cloned().unwrap_or_default();
                    opts.insert("ttl".to_string(), json!("12h"));
                    body["prompt_cache_options"] = Value::Object(opts);
                    return true;
                }
                if body.get("prompt_cache_retention").and_then(Value::as_str) == Some("24h") {
                    return false;
                }
                body["prompt_cache_retention"] = json!("24h");
                return true;
            }
            // Chat completions: prompt_cache_options 12h is Responses-only;
            // retention applies to earlier models (5.6+ ignores retention).
            if gpt56 {
                return false;
            }
            if body.get("prompt_cache_retention").and_then(Value::as_str) == Some("24h") {
                return false;
            }
            body["prompt_cache_retention"] = json!("24h");
            true
        }
    }
}

#[cfg(test)]
mod lane_pdw_cache_tests {
    use super::*;
    use crate::connections::ConnectionKind;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cache_cfg(on: bool) -> Value {
        json!({"duskrouter": {"longLivedPromptCache": on}})
    }

    #[test]
    fn cache_toggle_off_never_mutates_body() {
        let mut body = json!({"model": "claude-sonnet-4-5", "messages": []});
        let before = body.clone();
        let changed = apply_long_lived_prompt_cache(&mut body, Dialect::AnthropicMessages, ConnectionKind::Anthropic, &json!({}), "claude-sonnet-4-5", "https://api.anthropic.com", &cache_cfg(false));
        assert!(!changed, "off toggle reports no change");
        assert_eq!(body, before, "off toggle leaves body untouched");
    }

    #[test]
    fn anthropic_top_level_1h_cache_when_none_present() {
        let mut body = json!({"model": "claude-sonnet-4-5", "messages": [{"role": "user", "content": "hi"}]});
        let changed = apply_long_lived_prompt_cache(&mut body, Dialect::AnthropicMessages, ConnectionKind::Anthropic, &json!({}), "claude-sonnet-4-5", "https://api.anthropic.com", &cache_cfg(true));
        assert!(changed);
        assert_eq!(body.get("cache_control"), Some(&json!({"type": "ephemeral", "ttl": "1h"})), "top-level 1h cache_control: {body}");
        assert!(!body.to_string().contains("\"5m\""), "never emits 5m: {body}");
    }

    #[test]
    fn anthropic_upgrades_existing_block_and_respects_four_breakpoints() {
        let mut body = json!({
            "model": "claude-sonnet-4-5",
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "t1", "cache_control": {"type": "ephemeral", "ttl": "5m"}}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral", "ttl": "5m"}}]}]
        });
        let changed = apply_long_lived_prompt_cache(&mut body, Dialect::AnthropicMessages, ConnectionKind::Anthropic, &json!({}), "claude-sonnet-4-5", "https://api.anthropic.com", &cache_cfg(true));
        assert!(changed);
        assert!(body.get("cache_control").is_none(), "existing explicit breakpoints: upgrade instead of top-level: {body}");
        let msg_block = &body["messages"][0]["content"][0]["cache_control"];
        assert_eq!(msg_block.get("ttl").and_then(Value::as_str), Some("1h"), "last breakpoint upgraded to 1h: {body}");
        assert!(!body.to_string().contains("\"5m\""), "managed breakpoint no longer 5m: {body}");

        // Four explicit breakpoints: cap stays 4, still no top-level key.
        let mut full = json!({
            "model": "claude-sonnet-4-5",
            "system": [
                {"type": "text", "text": "a", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
                {"type": "text", "text": "b", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
            ],
            "tools": [
                {"name": "t1", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
                {"name": "t2", "cache_control": {"type": "ephemeral", "ttl": "5m"}}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        apply_long_lived_prompt_cache(&mut full, Dialect::AnthropicMessages, ConnectionKind::Anthropic, &json!({}), "claude-sonnet-4-5", "https://api.anthropic.com", &cache_cfg(true));
        assert!(full.get("cache_control").is_none(), "full breakpoint set never adds a 5th: {full}");
        assert_eq!(full["tools"][1]["cache_control"]["ttl"], "1h", "last 5m breakpoint upgraded");
        let count = full.to_string().matches("cache_control").count();
        assert_eq!(count, 4, "still exactly four breakpoints: {full}");
    }

    #[test]
    fn anthropic_excludes_sidecar_bedrock_and_other_kinds() {
        for (kind, cfg, base) in [
            (ConnectionKind::Anthropic, json!({"claudeSidecar": true}), "https://api.anthropic.com"),
            (ConnectionKind::Anthropic, json!({}), "https://bedrock-runtime.us-east-1.amazonaws.com"),
            (ConnectionKind::ClaudeBridge, json!({}), "https://api.anthropic.com"),
            (ConnectionKind::OpenRouter, json!({}), "https://openrouter.ai/api/v1"),
            (ConnectionKind::Custom, json!({}), "https://api.anthropic.com"),
        ] {
            let mut body = json!({"model": "claude-sonnet-4-5", "messages": []});
            let changed = apply_long_lived_prompt_cache(&mut body, Dialect::AnthropicMessages, kind, &cfg, "claude-sonnet-4-5", base, &cache_cfg(true));
            assert!(!changed && body.get("cache_control").is_none(), "excluded anthropic target untouched: {kind:?} {cfg} {base} -> {body}");
        }
    }

    #[test]
    fn openai_responses_and_chat_cache_fields_are_model_and_kind_gated() {
        // GPT-5.6+ on Responses: prompt_cache_options.ttl=12h, preserve mode.
        let mut body = json!({"model": "gpt-5.6-sol", "prompt_cache_options": {"mode": "explicit"}, "input": []});
        let changed = apply_long_lived_prompt_cache(&mut body, Dialect::Responses, ConnectionKind::OpenAi, &json!({}), "gpt-5.6-sol", "https://api.openai.com/v1", &cache_cfg(true));
        assert!(changed);
        assert_eq!(body["prompt_cache_options"], json!({"mode": "explicit", "ttl": "12h"}), "responses 5.6+ gets 12h preserving mode: {body}");
        assert!(body.get("prompt_cache_retention").is_none(), "only one cache field for 5.6+");
        // Earlier model on Responses: retention 24h, no options.
        let mut body = json!({"model": "gpt-5.1", "input": []});
        apply_long_lived_prompt_cache(&mut body, Dialect::Responses, ConnectionKind::OpenAi, &json!({}), "gpt-5.1", "https://api.openai.com/v1", &cache_cfg(true));
        assert_eq!(body.get("prompt_cache_retention"), Some(&json!("24h")), "earlier Responses model gets 24h retention: {body}");
        assert!(body.get("prompt_cache_options").is_none(), "no 12h options for earlier model");
        // Earlier chat-completions: retention 24h.
        let mut body = json!({"model": "gpt-4.1", "messages": []});
        apply_long_lived_prompt_cache(&mut body, Dialect::OpenAiChat, ConnectionKind::OpenAi, &json!({}), "gpt-4.1", "https://api.openai.com/v1", &cache_cfg(true));
        assert_eq!(body.get("prompt_cache_retention"), Some(&json!("24h")), "chat target gets 24h retention: {body}");
        // Never sprayed on non-OpenAI kinds.
        for kind in [ConnectionKind::Custom, ConnectionKind::OpenRouter, ConnectionKind::DeepSeek, ConnectionKind::OpenAiCompat, ConnectionKind::OpenCodeGo] {
            let mut body = json!({"model": "gpt-5.6-sol", "input": []});
            let changed = apply_long_lived_prompt_cache(&mut body, Dialect::Responses, kind, &json!({}), "gpt-5.6-sol", "https://example.test/v1", &cache_cfg(true));
            assert!(!changed, "non-OpenAI kind never gets cache fields: {kind:?}");
            assert!(body.get("prompt_cache_options").is_none() && body.get("prompt_cache_retention").is_none(), "no cache fields on {kind:?}: {body}");
        }
    }

    #[test]
    fn openai_cache_keys_stripped_across_anthropic_conversion_before_long_lived_cache() {
        let target = Candidate {
            r: ModelRef { provider: "anthropic".into(), model: "claude-sonnet-test".into(), ..Default::default() },
            dialect: Dialect::AnthropicMessages,
            supports_reasoning: true,
            supports_effort_param: true,
            ..Default::default()
        };
        let openai_body = json!({
            "model": "duskrouter/Auto",
            "messages": [{"role": "user", "content": "hi"}],
            "prompt_cache_retention": "24h",
            "prompt_cache_options": {"ttl": "12h"},
            "stream_options": {"include_usage": true}
        });
        let mut body = crate::anthropic::openai_to_anthropic(&openai_body, &target);
        for key in ["prompt_cache_retention", "prompt_cache_options", "stream_options"] {
            assert!(body.get(key).is_none(), "anthropic conversion strips {key}: {body}");
        }
        let changed = apply_long_lived_prompt_cache(&mut body, Dialect::AnthropicMessages, ConnectionKind::Anthropic, &json!({}), "claude-sonnet-test", "https://api.anthropic.com", &cache_cfg(true));
        assert!(changed);
        assert_eq!(body.get("cache_control"), Some(&json!({"type": "ephemeral", "ttl": "1h"})), "converted anthropic body gets top-level 1h: {body}");
        assert!(body.get("prompt_cache_options").is_none() && body.get("prompt_cache_retention").is_none(), "no OpenAI cache keys leak: {body}");
    }

    #[test]
    fn openai_gpt56_chat_never_gets_invalid_cache_fields() {
        let mut body = json!({"model": "gpt-5.6-sol", "messages": []});
        let changed = apply_long_lived_prompt_cache(&mut body, Dialect::OpenAiChat, ConnectionKind::OpenAi, &json!({}), "gpt-5.6-sol", "https://api.openai.com/v1", &cache_cfg(true));
        assert!(!changed, "gpt5.6+ chat has no valid long-lived cache field");
        assert!(body.get("prompt_cache_options").is_none(), "prompt_cache_options is Responses-only");
        assert!(body.get("prompt_cache_retention").is_none(), "5.6+ ignores retention");
    }

    #[test]
    fn retry_scrubs_bridge_secret_header() {
        let src = include_str!("upstream.rs");
        assert!(src.contains("retry_headers.remove(\"x-duskrouter-bridge-secret\")"), "retry clears bridge secret before re-applying key");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claude_sidecar_apply_key_sends_bridge_secret_not_api_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST")).and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg_1", "type": "message", "role": "assistant",
                "content": [{"type": "text", "text": "hi"}], "model": "claude-sonnet-4-5",
                "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}
            })).insert_header("content-type", "application/json"))
            .mount(&server).await;
        let config = json!({
            "duskrouter": {"connections": {"testconn": {"type": "anthropic", "baseUrl": server.uri(), "claudeSidecar": true}}}
        });
        let cell = Arc::new(config);
        let client = ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::from([(
                "testconn".to_string(), "sk-sidecar-key".to_string(),
            )]))),
        );
        let ctx = SessionContext::from_headers(&HeaderMap::new(), "auto".into(), autorouter_core_impl::config::RouterCfg::default());
        let mut target = Candidate::new(ModelRef { provider: "testconn".into(), model: "claude-sonnet-4-5".into(), ..Default::default() });
        target.dialect = Dialect::AnthropicMessages;
        target.api = Some("messages".into());
        let body = json!({"model": "claude-sonnet-4-5", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]});
        let sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let h = received[0].headers.clone();
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        assert_eq!(get("x-duskrouter-bridge-secret").as_deref(), Some("sk-sidecar-key"), "sidecar gets bridge secret header");
        assert_eq!(get("x-darkrouter-bridge-secret").as_deref(), Some("sk-sidecar-key"), "sidecar gets pre-rename bridge secret header too");
        assert_eq!(get("anthropic-version").as_deref(), Some("2023-06-01"));
        assert_eq!(get("x-api-key"), None, "sidecar must not receive x-api-key");
        assert_eq!(get("authorization"), None, "sidecar must not receive authorization");
    }
}

impl StalledStream {
    pub fn new(
        inner: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
        stall: Duration,
    ) -> Self {
        Self::with_keepalive(inner, stall, DEFAULT_KEEPALIVE_INTERVAL_MS as i64)
    }

    /// Non-SSE bodies (audio speech) must not get SSE `: ping` bytes:
    /// pass `keepalive_ms = 0` to disable. Default cadence otherwise.
    pub fn with_keepalive(
        inner: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
        stall: Duration,
        keepalive_ms: i64,
    ) -> Self {
        let cadence = if keepalive_ms < 0 {
            DEFAULT_KEEPALIVE_INTERVAL_MS
        } else {
            keepalive_ms as u64
        };
        Self {
            inner,
            sleep: Box::pin(tokio::time::sleep(stall)),
            stall,
            fired: false,
            keepalive_ms: cadence,
            next_ping: if cadence > 0 {
                Some(tokio::time::Instant::now() + Duration::from_millis(cadence))
            } else {
                None
            },
            deadline: None,
            deadline_message: None,
        }
    }

    pub fn with_limits(
        inner: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
        stall: Duration,
        keepalive_ms: i64,
        absolute: Duration,
    ) -> Self {
        Self::with_keepalive(inner, stall, keepalive_ms).with_absolute_deadline(absolute)
    }

    pub fn with_absolute_deadline(mut self, absolute: Duration) -> Self {
        self.deadline = Some(tokio::time::Instant::now() + absolute);
        self.deadline_message = Some("acp bridge gate hold limit exceeded".to_string());
        self
    }
}

impl Stream for StalledStream {
    type Item = Result<Bytes, UpstreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        use std::future::Future as _;
        let this = self.as_mut().get_mut();
        if this.fired {
            return Poll::Ready(None);
        }
        if let Some(deadline) = this.deadline {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                this.fired = true;
                return Poll::Ready(Some(Err(UpstreamError {
                    status: None,
                    retry_after_s: None,
                    class: ErrorClass::Timeout,
                    message: this
                        .deadline_message
                        .clone()
                        .unwrap_or_else(|| "acp bridge gate hold limit exceeded".to_string()),
                    pre_commit: false,
                })));
            }
            let mut deadline_sleep = Box::pin(tokio::time::sleep(deadline.duration_since(now)));
            let _ = deadline_sleep.as_mut().poll(cx);
        }
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                this.sleep
                    .as_mut()
                    .reset(tokio::time::Instant::now() + this.stall);
                if this.keepalive_ms > 0 {
                    this.next_ping = Some(
                        tokio::time::Instant::now()
                            + Duration::from_millis(this.keepalive_ms),
                    );
                }
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(e))) => {
                this.fired = true;
                let class = if e.is_timeout() {
                    ErrorClass::Timeout
                } else {
                    ErrorClass::Stream
                };
                Poll::Ready(Some(Err(UpstreamError {
                    status: None,
                    retry_after_s: None,
                    class,
                    message: "upstream stream error".into(),
                    pre_commit: false,
                })))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending if this.keepalive_ms > 0
                && this.next_ping.map_or(false, |d| tokio::time::Instant::now() >= d) =>
            {
                this.next_ping = Some(
                    tokio::time::Instant::now() + Duration::from_millis(this.keepalive_ms),
                );
                Poll::Ready(Some(Ok(Bytes::from_static(b": ping\n\n"))))
            }
            Poll::Pending => {
                if this.keepalive_ms > 0 {
                    if let Some(due) = this.next_ping {
                        let now = tokio::time::Instant::now();
                        if due > now {
                            let mut ping_sleep =
                                Box::pin(tokio::time::sleep(due.duration_since(now)));
                            let _ = ping_sleep.as_mut().poll(cx);
                        }
                    }
                }
                match this.sleep.as_mut().poll(cx) {
                Poll::Ready(()) => {
                    this.fired = true;
                    Poll::Ready(Some(Err(UpstreamError {
                        status: None,
                        retry_after_s: None,
                        class: ErrorClass::Timeout,
                        message: "upstream read stalled".to_string(),
                        pre_commit: false,
                    })))
                }
                Poll::Pending => Poll::Pending,
                }
            }
        }
    }
}

// ---------------------------------------------------------------- classification (§25)

    // ------------------------------------------------------------ qualify
    
    fn non_empty_str(v: &Value) -> bool {
        v.as_str().map_or(false, |s| !s.is_empty())
    }
    
    fn openai_choice_qualifies(choice: &Value) -> bool {
        let Some(delta) = choice.get("delta").or_else(|| choice.get("message")) else {
            return false;
        };
        if non_empty_str(delta.get("content").unwrap_or(&Value::Null)) {
            return true;
        }
        if non_empty_str(delta.get("reasoning_content").unwrap_or(&Value::Null)) {
            return true;
        }
        if non_empty_str(delta.get("reasoning").unwrap_or(&Value::Null)) {
            return true;
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            if !calls.is_empty() {
                // #34: the first tool-call delta must identify the call
                // (id or function name); an arguments-only delta is not a
                // valid stream start and stays pre-commit so the walk can
                // try another candidate.
                return calls.iter().any(|c| {
                    non_empty_str(c.get("id").unwrap_or(&Value::Null))
                        || non_empty_str(c.pointer("/function/name").unwrap_or(&Value::Null))
                });
            }
        }
        false
    }
    
    pub fn qualify_chunk(dialect: Dialect, data: &Value) -> bool {
        if matches!(dialect, Dialect::Responses) {
            return responses_qualifies(data);
        }
        if matches!(dialect, Dialect::AnthropicMessages) {
            return anthropic_qualifies(data);
        }
        if data.get("error").filter(|e| !e.is_null()).is_some() {
            return false;
        }
        if let Some(choices) = data.get("choices").and_then(Value::as_array) {
            return choices.iter().any(openai_choice_qualifies);
        }
        anthropic_qualifies(data)
    }
    
    /// Responses SSE content: text/tool deltas, completed output, or a
    /// finished response carrying output. Lifecycle/meta events buffer.
    fn responses_qualifies(data: &Value) -> bool {
        if data.get("error").filter(|e| !e.is_null()).is_some() {
            return false;
        }
        let ty = data.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "response.output_text.delta" => {
                return non_empty_str(data.get("delta").unwrap_or(&Value::Null));
            }
            "response.function_call_arguments.delta" => {
                return non_empty_str(data.get("delta").unwrap_or(&Value::Null));
            }
            "response.completed" | "response.done" => {
                // Complete-then-commit: any output array, else the event
                // itself (empty output still settles as a finished turn).
                let out = data.pointer("/response/output");
                return out
                    .and_then(Value::as_array)
                    .map_or(true, |a| !a.is_empty());
            }
            "response.output_item.added" | "response.output_item.done" => {
                let item = data.get("item");
                let Some(item) = item else { return false };
                let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                if itype == "function_call" {
                    return true;
                }
                if item
                    .get("content")
                    .and_then(Value::as_array)
                    .map_or(false, |a| {
                        a.iter().any(|b| {
                            non_empty_str(b.get("text").unwrap_or(&Value::Null))
                                || non_empty_str(
                                    b.get("transcript").unwrap_or(&Value::Null),
                                )
                        })
                    })
                {
                    return true;
                }
                return false;
            }
            _ => {}
        }
        // Non-stream shape or untyped chunk: output array with content.
        if let Some(out) = data.get("output").and_then(Value::as_array) {
            return !out.is_empty();
        }
        false
    }

    fn anthropic_qualifies(data: &Value) -> bool {
        let ty = data.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "content_block_start" => {
                let block = data.get("content_block");
                let Some(block) = block else { return false };
                let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                if btype == "tool_use" {
                    return true;
                }
                non_empty_str(block.get("text").unwrap_or(&Value::Null))
                    || non_empty_str(block.get("thinking").unwrap_or(&Value::Null))
            }
            "content_block_delta" => {
                let Some(delta) = data.get("delta") else { return false };
                non_empty_str(delta.get("text").unwrap_or(&Value::Null))
                    || non_empty_str(delta.get("thinking").unwrap_or(&Value::Null))
                    || non_empty_str(delta.get("partial_json").unwrap_or(&Value::Null))
            }
            _ => false,
        }
    }
    
    fn is_usage_only_chunk(dialect: Dialect, data: &Value) -> bool {
        match dialect {
            Dialect::OpenAiChat => {
                let empty_choices = data
                    .get("choices")
                    .and_then(Value::as_array)
                    .map_or(false, |a| a.is_empty());
                data.get("usage").map_or(false, |u| !u.is_null()) && empty_choices
            }
            Dialect::AnthropicMessages => {
                let ty = data.get("type").and_then(Value::as_str).unwrap_or("");
                ty == "message_delta" || ty == "message_stop"
            }
            // Responses usage rides response.completed; never stripped.
            Dialect::Responses => false,
        }
    }
/// Provider says this *model* is retired/gone. Candidate failure,
/// never a request failure: the walker tries the next ref and the
/// model (not the connection/account) cools long. Evidence must tie
/// to the model itself — a structured error type/code that means it
/// (`ModelDeprecated`, `model_not_found`), or a message that names
/// the requested upstream model id beside the retired/not-found
/// wording. Incidental "model" wording elsewhere in a 400 (a tool
/// named `model_not_available`, "model parameter X is deprecated",
/// a policy refusal quoting those words) must never cool a healthy
/// ref, and a bare `ModelError` proves nothing. Matched
/// case-insensitively; callers pass raw or lowered.
pub fn is_retired_model_message(message: &str) -> bool {
    let m = message.to_lowercase();
    retired_model_evidence(&m).is_some()
}

/// Envelope types that are never a model verdict, whatever the
/// message says (`invalid_request_error`, content-policy refusals,
/// and friends): the only evidence accepted from these, even
/// beside a matching type/code or id, is the message naming the
/// model id — handled by the caller-side tests, not here.
const NON_RETIRED_ENVELOPE_TYPES: [&str; 4] = [
    "invalid_request_error",
    "content_policy_violation",
    "content_policy",
    "policy_violation",
];

/// Structured error type/code values that mean the model itself is
/// retired/gone (compared case-insensitively, separators folded).
const RETIRED_TYPE_CODES: [&str; 4] = [
    "modeldeprecated",
    "model_deprecated",
    "model_not_found",
    "model-not-found",
];

/// Retired-model evidence inside a (lowered) upstream body: a
/// structured `type`/`code` value in [`RETIRED_TYPE_CODES`], or the
/// offending model id found beside retired/not-found wording.
fn retired_model_evidence(m: &str) -> Option<String> {
    // Structured envelopes carry the verdict in a `type` or `code`
    // field; the quoted value must be one of the known codes — a
    // generic `ModelError` type alone proves nothing. An
    // invalid-request/content-policy envelope never counts on
    // type/code evidence (a refusal may quote those words); only the
    // message-naming-an-id arm below can still convict it. Bare code
    // tokens outside JSON (a plain-text 422 `model_not_found`) count.
    let mut envelope_blocked = false;
    let mut structured_hit: Option<String> = None;
    let mut chars = m.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '"' {
            continue;
        }
        let key: String = chars.by_ref().take_while(|&ch| ch != '"').collect();
        if key != "type" && key != "code" {
            continue;
        }
        // Skip the remainder of the `: "` separator.
        let mut rest = chars.by_ref();
        let sep: String = rest.by_ref().take(4).collect();
        if !sep.contains(':') || !sep.contains('"') {
            continue;
        }
        let value: String = rest.by_ref().take_while(|&ch| ch != '"').collect();
        let folded = value.replace('-', "_");
        if key == "type" && NON_RETIRED_ENVELOPE_TYPES.contains(&folded.as_str()) {
            envelope_blocked = true;
        }
        if RETIRED_TYPE_CODES.iter().any(|c| *c == folded || *c == value) {
            structured_hit = Some(value);
        }
    }
    if !envelope_blocked {
        if let Some(v) = structured_hit {
            return Some(v);
        }
        let has = |needle: &str| m.contains(needle);
        if let Some(n) = RETIRED_TYPE_CODES.iter().find(|n| has(n)) {
            return Some(n.to_string());
        }
    }
    let wording = [
        "deprecated",
        "retired",
        "no longer available",
        "no longer supported",
        "not available",
        "unknown model",
        "unavailable model",
        "model unavailable",
        "model not found",
        "model does not exist",
        "no such model",
        // Live Go answer (400) for a model the plan does not carry.
        "isn't included in opencode",
    ]
    .iter()
    .find(|n| m.contains(*n))?;
    let start = m.find(wording).unwrap();
    let context: String = m
        .chars()
        .enumerate()
        .filter(|(i, _)| (*i as i64).abs_diff(start as i64) <= 120)
        .map(|(_, c)| c)
        .collect();
    extract_model_id(&context)
}

/// An upstream model id quoted beside retired wording: a
/// hyphen/_/dot-joined token containing at least one digit, or a
/// quoted string of length >= 4 that is not a JSON field name.
/// Shapes like "model" alone earn nothing — the id must look like
/// an id.
fn extract_model_id(context: &str) -> Option<String> {
    let mut model_ids: Vec<String> = Vec::new();
    let mut quoted: Vec<String> = Vec::new();
    let mut quoted_chars = String::new();
    let mut in_quotes = false;
    for ch in context.chars() {
        if ch == '"' || ch == '\'' {
            if in_quotes {
                if quoted_chars.len() >= 4 {
                    quoted.push(std::mem::take(&mut quoted_chars));
                } else {
                    quoted_chars.clear();
                }
            } else {
                in_quotes = true;
            }
            continue;
        }
        if in_quotes {
            quoted_chars.push(ch);
        }
    }
    for token in context.split(|c: char| {
        !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '/' || c == ':')
    }) {
        if token.len() >= 4
            && token.chars().any(|c| c.is_ascii_digit())
            && (token.contains('-') || token.contains('_') || token.contains('.'))
            && token != "modelerror"
        {
            model_ids.push(token.to_string());
        }
    }
    let mut out = model_ids;
    if out.is_empty() {
        out.extend(
            quoted
                .into_iter()
                .filter(|q| !is_envelope_vocabulary(q) && !q.contains(' ')),
        );
    }
    out.into_iter().next()
}

/// Envelope vocabulary (field names, type/code values) never counts
/// as a model id: `"modelerror"` beside "deprecated" is the error
/// type, not the requested model.
fn is_envelope_vocabulary(s: &str) -> bool {
    matches!(
        s,
        "type" | "message"
            | "error"
            | "code"
            | "error_type"
            | "param"
            | "detail"
            | "details"
            | "model"
            | "name"
            | "modelerror"
            | "model_error"
            | "modeldeprecated"
            | "model_deprecated"
            | "model_not_found"
            | "model-not-found"
            | "model_not_available"
            | "invalid_request_error"
            | "content_policy_violation"
    ) || NON_RETIRED_ENVELOPE_TYPES.contains(&s)
}

pub fn classify_error(status: u16, message: &str, _retry_after: Option<u64>) -> ErrorClass {
    let m = message.to_lowercase();
    let has = |needle: &str| m.contains(needle);
    match status {
        429 => {
            // A 429 is always a limit: words like "invalid" in the body
            // never make it a walk-stopping client BadRequest.
            if has("insufficient_quota") || has("quota") || has("credits") || has("balance") {
                ErrorClass::Quota
            } else {
                ErrorClass::RateLimited
            }
        }
        401 | 403 => ErrorClass::Auth,
        408 => ErrorClass::Timeout,
        404 => ErrorClass::ModelUnavailable,
        // 410: what Go actually answers for a retired model.
        400 | 410 | 422 => {
            if is_retired_model_message(&m) {
                ErrorClass::ModelUnavailable
            } else if has("no route") {
                ErrorClass::ModelUnavailable
            } else {
                ErrorClass::BadRequest
            }
        }
        413 => ErrorClass::BadRequest,
        _ if status >= 500 => ErrorClass::Server,
        _ => ErrorClass::BadRequest,
    }
}

/// Live-verbatim account console gate: a Go account refuses models
/// until its owner enables paid endpoints that train on request
/// data ("Every provider serving this model trains on request data.
/// Turn on \"Allow paid endpoints that train on request data\" …").
/// Account-level: a sibling account serving the same model may not
/// be gated, so this fails over like `MissingSessionID`.
pub fn is_training_data_gate(message: &str) -> bool {
    let m = message.to_lowercase();
    m.contains("trains on request data") || m.contains("train on request data")
}

/// Walk classification: B15's `classify_connection_error` causes win
/// over the status/text mapping -- a Go `MissingSessionID` (400) or
/// `EntitlementError` is an Auth-class fallback failure (next
/// candidate may not need the session / may accept the key), never a
/// walk-stopping BadRequest.
pub fn classify_walk_error(status: u16, message: &str) -> ErrorClass {
    // Provider-transient 400 envelope: the provider wraps its own
    // failure ("please retry later") in a 400, which must walk to the
    // next candidate like a 5xx, not stop as a client BadRequest.
    // All three markers are required so genuine client-malformed 400s
    // (which never carry this envelope) stay walk-stopping BadRequest.
    if status == 400 {
        let m = message.to_lowercase();
        if m.contains("[code=upstream_error]")
            && m.contains("upstream model service failed to complete the request")
            && m.contains("please retry later")
        {
            return ErrorClass::Server;
        }
        // Training-data console gate (account-level): Auth-class
        // fallback so the walk escalates to the sibling account,
        // never a terminal BadRequest stop on a direct pick.
        if is_training_data_gate(message) {
            return ErrorClass::Auth;
        }
    }
    let hint = crate::connections::classify_connection_error(status, message);
    match hint.cause {
        "missing_session_id" | "entitlement_error" => ErrorClass::Auth,
        _ => classify_error(status, message, None),
    }
}

/// Pre-token 200-body error classification (stream error frame or
/// non-stream 200-with-error): the upstream answered 200, so a
/// generic error here is a provider fault on THIS candidate, never
/// the client's BadRequest. Retired/entitlement/auth wording and
/// structured details from `classify_walk_error(400, ..)` survive;
/// anything that would read BadRequest becomes Server (fallback).
pub fn classify_pre_token_error(message: &str) -> ErrorClass {
    let c = classify_walk_error(400, message);
    if c == ErrorClass::BadRequest {
        ErrorClass::Server
    } else {
        c
    }
}

/// A real allowance answer (subscription-window/quota exhausted),
/// as opposed to a burst/per-minute throttle or an overload.
///
/// Matches the OpenCode Go/Zen wording in the repo research
/// (`GoUsageLimitError` / "Go usage limit exceeded", 5h/weekly/
/// monthly usage limits, `insufficient_quota`, "quota exceeded" /
/// "quota spent"): the subscription window is spent, so every model
/// on the account is done until reset. Generic throttle wording
/// ("rate limit", "too many requests", "overloaded") is NOT an
/// allowance answer — that cools only the failing model.
/// Deliberately NOT matched: bare "credits"/"balance" (a balance
/// answer still reads as `Quota` in `classify_error`, but alone it
/// does not prove the subscription window is spent).
pub fn is_limit_exhaustion(message: &str) -> bool {
    let m = message.to_lowercase();
    [
        "go usage limit",
        "gousagelimiterror",
        "freeusagelimiterror",
        "usage limit",
        "insufficient_quota",
        "quota exceeded",
        "quota spent",
        "5-hour",
        "5 hour",
        "weekly limit",
        "monthly limit",
        "budget exceeded",
        "free-models-per-day",
        "free model limit",
    ]
    .iter()
    .any(|n| m.contains(n))
}

/// OpenRouter-style daily free-model allowance wording: an account-wide
/// free quota, not a burst per-model throttle.
pub fn is_free_model_limit(message: &str) -> bool {
    let m = message.to_lowercase();
    m.contains("free-models-per-day") || m.contains("free model limit")
}

/// Provider-stated reset seconds (decisions §25 precedence chain).
/// The parser lives in `crate::limits` (Task 17); this wrapper keeps
/// the Task 10 call sites and tests unchanged.
pub fn stated_reset_seconds(headers: &HeaderMap, body_text: &str, now_ms: u64) -> Option<u64> {
    crate::limits::stated_reset_seconds(headers, body_text, now_ms)
}
// ---------------------------------------------------------------- commit engine

/// Engine observer (Task 12/16/18 hooks). Implementations must be
/// non-blocking (spec §14.1 `try_send` rule — never await in `Drop`).
pub trait StreamObserver: Send + Sync {
    fn on_event(&self, _event: &Value) {}
    fn on_stream_end(&self, _report: &StreamReport) {}
}

/// No-op observer.
#[derive(Debug, Default)]
pub struct NoopObserver;

impl StreamObserver for NoopObserver {}

/// Final per-request stream outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamReport {
    pub target: ModelRef,
    pub tier: String,
    pub cause: String,
    pub committed: bool,
    pub interrupted: bool,
    pub error_class: Option<ErrorClass>,
    pub finish_reason: Option<String>,
    pub usage: Option<UsageSnapshot>,
    pub breakdown: CostBreakdown,
    pub content_chunks: u64,
    pub overhead_ms: Option<u64>,
    pub ttft_ms: Option<u64>,
}

/// `overhead_ms=(upstream_send_started-request_received)-jev_ms` and
/// `ttft_ms` = served attempt first byte (spec §8.3, injected clock).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingMetrics {
    pub overhead_ms: u64,
    pub ttft_ms: u64,
}

impl TimingMetrics {
    pub fn compute(
        request_received_ms: u64,
        upstream_send_started_ms: u64,
        jev_ms: u64,
        first_byte_ms: u64,
    ) -> Self {
        Self {
            overhead_ms: upstream_send_started_ms
                .saturating_sub(request_received_ms)
                .saturating_sub(jev_ms),
            ttft_ms: first_byte_ms.saturating_sub(upstream_send_started_ms),
        }
    }
}

/// Options for one commit attempt.
#[derive(Debug, Clone)]
pub struct CommitOptions {
    pub dialect: Dialect,
    pub tier: String,
    pub cause: String,
    pub first_chunk_timeout_ms: u64,
    /// SSE `: ping` keepalive cadence for stalled *streaming* bodies
    /// (0 disables). The post-commit tap emits it on the upstream
    /// read path, and `buffer_and_commit` also prepends one
    /// immediately after commit (headers flush), so bytes reach
    /// Cloudflare well inside the 125 s Proxy Read Timeout even
    /// when the first upstream token is slow. Never for non-stream
    /// bodies.
    pub keepalive_interval_ms: u64,
    pub client_include_usage: bool,
    /// Emit one final augmented usage chunk pre-`[DONE]` when the
    /// client omitted `include_usage` (spec §7.9) instead of stripping
    /// silently (decisions §5 default — see module doc).
    pub emit_usage_when_omitted: bool,
    pub stream: bool,
    pub ctx: SessionContext,
    pub core_baseline_cost_usd: Option<f64>,
    /// Wall-clock ms when client request received (spec §8.3 overhead).
    pub request_received_ms: u64,
    /// Wall-clock ms when upstream send started for this attempt.
    pub upstream_send_started_ms: u64,
    /// JEV duration ms for this request (subtracted from overhead).
    pub jev_ms: u64,
    pub redactor: Redactor,
    pub target: ModelRef,
    /// Alias store for inbound restoration (alias → original). `None`
    /// restores only this request's precomputed `ctx.aliases` pairs.
    pub aliases: Option<Arc<SessionAliasStore>>,
}

impl Default for CommitOptions {
    fn default() -> Self {
        Self {
            dialect: Dialect::default(),
            tier: String::new(),
            cause: String::new(),
            first_chunk_timeout_ms: DEFAULT_FIRST_CHUNK_TIMEOUT_MS,
            keepalive_interval_ms: DEFAULT_KEEPALIVE_INTERVAL_MS,
            client_include_usage: false,
            emit_usage_when_omitted: false,
            stream: true,
            ctx: SessionContext::default(),
            core_baseline_cost_usd: None,
            request_received_ms: 0,
            upstream_send_started_ms: 0,
            jev_ms: 0,
            redactor: Redactor::default(),
            target: ModelRef::default(),
            aliases: None,
        }
    }
}

/// Committed client response (headers flushed at the commit point).
pub struct CommittedStream {
    pub status: u16,
    pub headers: HeaderMap,
    pub state: CommitState,
    pub body: ByteStream,
    pub meta: StreamMeta,
}

impl std::fmt::Debug for CommittedStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommittedStream")
            .field("status", &self.status)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

pub fn error_frame_bytes(message: &str, redactor: &Redactor) -> Bytes {
    let clean = redactor.scrub(message);
    let v = json!({"error": {"message": clean, "type": "upstream_error"}});
    Bytes::from(format!("data: {v}\n\ndata: [DONE]\n\n"))
}

/// Anthropic-dialect error frame: native `event: error` shape, never an
/// OpenAI data/[DONE] pair. Message scrubbed before it reaches the client.
pub fn anthropic_error_frame_bytes(message: &str, redactor: &Redactor) -> Bytes {
    let clean = redactor.scrub(message);
    let v = json!({"type": "error", "error": {"type": "api_error", "message": clean}});
    Bytes::from(format!("event: error\ndata: {v}\n\n"))
}

/// Reverse pair lookup: this request's precomputed alias → raw id.
fn pair_original<'a>(pairs: &'a SessionAliases, alias: &str) -> Option<&'a str> {
    if pairs.session.as_deref() == Some(alias) {
        return pairs.session_raw.as_deref();
    }
    if pairs.parent.as_deref() == Some(alias) {
        return pairs.parent_raw.as_deref();
    }
    if pairs.claude.as_deref() == Some(alias) {
        return pairs.claude_raw.as_deref();
    }
    if pairs.parent_claude.as_deref() == Some(alias) {
        return pairs.parent_claude_raw.as_deref();
    }
    if pairs.agent.as_deref() == Some(alias) {
        return pairs.agent_raw.as_deref();
    }
    None
}

/// True when this request carries any precomputed alias pair (so
/// per-line/pairs-only restoration is worth attempting).
fn has_restore_pairs(pairs: &SessionAliases) -> bool {
    pairs.session.is_some()
        || pairs.parent.is_some()
        || pairs.claude.is_some()
        || pairs.parent_claude.is_some()
        || pairs.agent.is_some()
}

/// Alias token → original id: this request's pairs first, then the
/// store's reverse lookup. Unknown tokens return `None` (untouched).
fn restore_token(
    token: &str,
    store: Option<&SessionAliasStore>,
    pairs: &SessionAliases,
) -> Option<String> {
    if let Some(raw) = pair_original(pairs, token) {
        return Some(raw.to_string());
    }
    store.and_then(|s| s.original_for(token))
}

/// True when bytes at `i` have UUID shape `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
fn uuid_at(bytes: &[u8], i: usize) -> bool {
    if i + 36 > bytes.len() {
        return false;
    }
    // Boundary: not preceded by a hex digit or dash (mid-token).
    if i > 0 && (bytes[i - 1].is_ascii_hexdigit() || bytes[i - 1] == b'-') {
        return false;
    }
    for (off, b) in bytes[i..i + 36].iter().enumerate() {
        let ok = match off {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        };
        if !ok {
            return false;
        }
    }
    // Not followed by hex/dash either (would be a longer token).
    i + 36 >= bytes.len()
        || !(bytes[i + 36].is_ascii_hexdigit() || bytes[i + 36] == b'-')
}

/// Restore aliases → originals inside one text run: `ses_*` tokens
/// and UUID-shaped Claude aliases resolve via the request pairs then
/// the store; unknown tokens pass through byte-identical.
fn restore_text(
    text: &str,
    store: Option<&SessionAliasStore>,
    pairs: &SessionAliases,
) -> String {
    let has_pairs = has_restore_pairs(pairs);
    if !has_pairs && store.is_none() {
        return text.to_string();
    }
    if !text.contains("ses_") && !text.contains('-') {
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
            if crate::session_alias::is_session_token(candidate) {
                match restore_token(candidate, store, pairs) {
                    Some(original) => out.push_str(&original),
                    None => out.push_str(candidate),
                }
                i = j;
                continue;
            }
        }
        if at_boundary && uuid_at(bytes, i) {
            let candidate = &text[i..i + 36];
            if let Some(original) = restore_token(candidate, store, pairs) {
                out.push_str(&original);
                i += 36;
                continue;
            }
        }
        let ch_len = utf8_len(bytes[i]);
        let end = (i + ch_len).min(bytes.len());
        out.push_str(&text[i..end]);
        i = end;
    }
    out
}

/// Restore aliases → originals in every string value and object key
/// of a parsed body. Returns true when anything changed.
fn restore_value_session_ids(
    value: &mut Value,
    store: Option<&SessionAliasStore>,
    pairs: &SessionAliases,
) -> bool {
    match value {
        Value::String(s) => {
            if !s.contains("ses_") && !s.contains('-') {
                return false;
            }
            let restored = restore_text(s, store, pairs);
            if restored == *s {
                return false;
            }
            *s = restored;
            true
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items.iter_mut() {
                changed |= restore_value_session_ids(item, store, pairs);
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                if !key.contains("ses_") && !key.contains('-') {
                    continue;
                }
                let restored = restore_text(&key, store, pairs);
                if restored == key {
                    continue;
                }
                if let Some(v) = map.remove(&key) {
                    map.insert(restored, v);
                    changed = true;
                }
            }
            for v in map.values_mut() {
                changed |= restore_value_session_ids(v, store, pairs);
            }
            changed
        }
        _ => false,
    }
}

pub fn committed_headers(
    status: u16,
    upstream_headers: &HeaderMap,
    target: &ModelRef,
    tier: &str,
    cause: &str,
    stream: bool,
    pairs: &SessionAliases,
    store: Option<&SessionAliasStore>,
) -> HeaderMap {
    let mut out = HeaderMap::new();
    let upstream_ct = upstream_headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.contains('/'))
        .map(str::to_string);
    let ct = if stream {
        upstream_ct
            .filter(|s| s.to_lowercase().starts_with("text/event-stream"))
            .unwrap_or_else(|| "text/event-stream".to_string())
    } else {
        upstream_ct.unwrap_or_else(|| "application/json".to_string())
    };
    if let Ok(v) = HeaderValue::from_str(&ct) {
        out.insert("content-type", v);
    }
    let set = |out: &mut HeaderMap, name: &str, value: &str| {
        if value.is_empty() {
            return;
        }
        if let Ok(v) = HeaderValue::from_str(value) {
            if let Ok(n) = axum::http::header::HeaderName::from_bytes(name.as_bytes()) {
                out.insert(n, v);
            }
        }
    };
    set(&mut out, "x-duskrouter-model", &canon_ref(target));
    set(&mut out, "x-duskrouter-tier", tier);
    set(&mut out, "x-duskrouter-cause", cause);
    if status == 200 {
        // no-op: status lives on the response line
    }
    // Echo relay: forward upstream echoes of the session-identity
    // header set (values restored alias → original for this request)
    // so callers correlating on echoed ids keep working. Everything
    // else upstream sent stays dropped, exactly as before. The
    // inbound UA is never echoed back as a response header.
    for name in crate::pipeline::RELAY_HEADER_NAMES {
        if name.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        if let Some(v) = upstream_headers.get(name).and_then(|v| v.to_str().ok()) {
            let restored = restore_text(v, store, pairs);
            set(&mut out, name, &restored);
        }
    }
    out
}

#[derive(Debug, Default)]
struct UsageAcc {
    merged: JsonMap,
    saw_usage: bool,
    usage_only_template: Option<Value>,
    emitted_usage: bool,
    saw_done: bool,
    saw_finish: bool,
    finish_reason: Option<String>,
    content_chunks: u64,
    /// Anthropic native terminator `message_stop` seen (clean end, like
    /// OpenAI `[DONE]` but without the [DONE] frame itself).
    saw_message_stop: bool,
}

fn merge_usage_into(dst: &mut JsonMap, src: &JsonMap) {
    for (k, v) in src {
        match (dst.get_mut(k), v) {
            (Some(Value::Object(existing)), Value::Object(incoming)) => {
                merge_usage_into(existing, incoming);
            }
            _ => {
                if !v.is_null() {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

fn u64_field(map: &JsonMap, top: &str, nested: &str) -> Option<u64> {
    if let Some(v) = map.get(top).and_then(Value::as_u64) {
        return Some(v);
    }
    map.get(nested)
        .and_then(|o| o.as_object())
        .and_then(|o| o.get("cached_tokens").and_then(Value::as_u64))
}

fn snapshot_from_merged(merged: &JsonMap) -> UsageSnapshot {
    let get = |k: &str| merged.get(k).and_then(Value::as_u64).unwrap_or(0);
    let mut snap = UsageSnapshot::default();
    let anthropic = merged.contains_key("input_tokens") || merged.contains_key("output_tokens");
    if anthropic {
        let input = get("input_tokens");
        let has_anthropic_cache = merged.contains_key("cache_read_input_tokens")
            || merged.contains_key("cache_creation_input_tokens");
        if has_anthropic_cache {
            // Anthropic Messages: input_tokens is uncached-only; cache
            // read/write tokens are additive.
            let cached = get("cache_read_input_tokens");
            let write = get("cache_creation_input_tokens");
            snap.uncached_input_tokens = input;
            snap.cached_tokens = cached;
            snap.cache_write_tokens = write;
            snap.prompt_tokens = input + cached + write;
        } else {
            // Responses: input_tokens is total prompt (cached subset),
            // output_tokens total completion (reasoning subset).
            let cached = get("cached_tokens").max(
                merged
                    .get("input_tokens_details")
                    .and_then(|o| o.as_object())
                    .and_then(|o| o.get("cached_tokens").and_then(Value::as_u64))
                    .unwrap_or(0),
            );
            let write = get("cache_write_tokens").max(
                merged
                    .get("input_tokens_details")
                    .and_then(|o| o.as_object())
                    .and_then(|o| o.get("cache_write_tokens").and_then(Value::as_u64))
                    .unwrap_or(0),
            );
            snap.prompt_tokens = input;
            snap.cached_tokens = cached;
            snap.cache_write_tokens = write;
            snap.uncached_input_tokens = input.saturating_sub(cached + write);
        }
        snap.completion_tokens = get("output_tokens");
        let reasoning = get("reasoning_tokens").max(
            merged
                .get("output_tokens_details")
                .and_then(|o| o.as_object())
                .and_then(|o| o.get("reasoning_tokens").and_then(Value::as_u64))
                .unwrap_or(0),
        );
        if reasoning > 0
            || merged.contains_key("reasoning_tokens")
            || merged
                .get("output_tokens_details")
                .and_then(|o| o.as_object())
                .map_or(false, |o| o.contains_key("reasoning_tokens"))
        {
            snap.reasoning_tokens = Some(reasoning);
        }
    } else {
        let prompt = get("prompt_tokens");
        let completion = get("completion_tokens");
        let cached = get("cached_tokens")
            .max(u64_field(merged, "cached_tokens", "prompt_tokens_details").unwrap_or(0));
        let write_flat = get("cache_write_tokens");
        let write_nested = merged
            .get("prompt_tokens_details")
            .and_then(|o| o.as_object())
            .and_then(|o| o.get("cache_write_tokens").and_then(Value::as_u64))
            .unwrap_or(0);
        let write = write_flat.max(write_nested);
        snap.prompt_tokens = prompt;
        snap.cached_tokens = cached;
        snap.cache_write_tokens = write;
        snap.uncached_input_tokens = prompt.saturating_sub(cached + write);
        snap.completion_tokens = completion;
        let reasoning = get("reasoning_tokens").max(
            merged
                .get("completion_tokens_details")
                .and_then(|o| o.as_object())
                .and_then(|o| o.get("reasoning_tokens").and_then(Value::as_u64))
                .unwrap_or(0),
        );
        if reasoning > 0 || merged.contains_key("reasoning_tokens") {
            snap.reasoning_tokens = Some(reasoning);
        } else if merged
            .get("completion_tokens_details")
            .and_then(|o| o.as_object())
            .map_or(false, |o| o.contains_key("reasoning_tokens"))
        {
            snap.reasoning_tokens = Some(reasoning);
        }
    }
    if let Some(cost) = merged.get("cost").and_then(Value::as_f64) {
        if cost.is_finite() && cost >= 0.0 {
            snap.upstream_cost_usd = Some(cost);
        }
    }
    snap
}

fn augment_usage_value(obj: &mut Value, snap: &UsageSnapshot, cost: Option<f64>, dialect: Dialect) {
    let Some(usage) = obj.get_mut("usage").and_then(Value::as_object_mut) else {
        return;
    };
    // lean-ctx: never inject OpenAI usage field names into an Anthropic
    // usage object (native input_tokens/output_tokens already present).
    if !matches!(dialect, Dialect::AnthropicMessages)
        && (snap.cached_tokens > 0 || usage.contains_key("cached_tokens") || usage.get("prompt_tokens_details").and_then(|o| o.as_object()).map_or(false, |o| o.contains_key("cached_tokens"))) {
        let cached = snap.cached_tokens;
        usage.insert("cached_tokens".into(), json!(cached));
        let details = usage
            .entry("prompt_tokens_details".to_string())
            .or_insert_with(|| json!({}));
        if let Some(d) = details.as_object_mut() {
            d.insert("cached_tokens".into(), json!(cached));
        }
    }
    if !matches!(dialect, Dialect::AnthropicMessages) && snap.cache_write_tokens > 0 {
        usage.insert("cache_write_tokens".into(), json!(snap.cache_write_tokens));
        let details = usage
            .entry("prompt_tokens_details".to_string())
            .or_insert_with(|| json!({}));
        if let Some(d) = details.as_object_mut() {
            d.insert("cache_write_tokens".into(), json!(snap.cache_write_tokens));
        }
    }
    if !matches!(dialect, Dialect::AnthropicMessages) {
        if let Some(reasoning) = snap.reasoning_tokens {
            usage.insert("reasoning_tokens".into(), json!(reasoning));
        let details = usage
            .entry("completion_tokens_details".to_string())
            .or_insert_with(|| json!({}));
        if let Some(d) = details.as_object_mut() {
            d.insert("reasoning_tokens".into(), json!(reasoning));
        }
        }
    }
    if let Some(c) = cost.filter(|c| c.is_finite()) {
        usage.insert("cost".into(), json!(c));
        if let Some(root) = obj.as_object_mut() {
            root.insert("cost".into(), json!(c));
        }
    }
}

fn event_value(kind: &str, ctx: &SessionContext, extra: Value) -> Value {
    let mut base = json!({
        "type": kind,
        "now": now_ms(),
        "router": ctx.router_key,
    });
    if let Some(sid) = &ctx.session_id {
        base["sessionID"] = json!(sid);
    }
    if let Some(extra_obj) = extra.as_object() {
        if let Some(base_obj) = base.as_object_mut() {
            for (k, v) in extra_obj {
                base_obj.insert(k.clone(), v.clone());
            }
        }
    }
    base
}
pub async fn buffer_and_commit(
    mut stream: UpstreamStream,
    mut options: CommitOptions,
    pricer: Arc<dyn UsageCostHook>,
    observer: Arc<dyn StreamObserver>,
) -> Result<CommittedStream, UpstreamError> {
    let started = Instant::now();
    // FIX 3 placement: keepalives live on the upstream read path
    // (StalledStream), driven by CommitOptions — streaming only, so a
    // slow first token still pings (pre-commit thinking included)
    // without racing a committed/short body or corrupting JSON.
    // The erased ByteStream hides StalledStream, so wrap the body in
    // a keepalive-aware pass-through (see `KeepaliveStream`): the
    // cadence rides the concrete wrapper, timers poll-driven.
    if options.stream && options.keepalive_interval_ms > 0 {
        stream.body = Box::pin(KeepaliveStream::new(
            stream.body,
            Duration::from_millis(options.keepalive_interval_ms),
        ));
    }
    // FIX-D2: merge the fetch-time literal key seeds into the
    // commit redactor so a non-pattern-shaped provider key echoed
    // in an error body is scrubbed, not just pattern matches.
    let options_redactor = options.redactor.clone();
    let mut merged_secrets = options_redactor.secrets.clone();
    for s in &stream.meta.redactor_seeds {
        if !s.is_empty() && !merged_secrets.iter().any(|x| x == s) {
            merged_secrets.push(s.clone());
        }
    }
    let redactor = Redactor::new(merged_secrets);
    // Every downstream path (non-stream 200-with-error, pre-commit
    // stream/EOF errors, post-commit) must scrub with the merged
    // redactor, not the caller's pattern-only one.
    options.redactor = redactor.clone();
    if stream.status != 200 {
        let mut err_body = BytesMut::new();
        let mut pull = stream.body;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(options.first_chunk_timeout_ms.max(1));
        loop {
            let next = tokio::time::timeout_at(deadline, pull.next()).await;
            match next {
                Ok(Some(Ok(chunk))) => {
                    if err_body.len() + chunk.len() > ERROR_BODY_MAX_BYTES {
                        let take = ERROR_BODY_MAX_BYTES.saturating_sub(err_body.len());
                        err_body.extend_from_slice(&chunk[..take]);
                        break;
                    }
                    err_body.extend_from_slice(&chunk);
                }
                Ok(Some(Err(e))) => {
                    let mut e = e;
                    e.pre_commit = true;
                    return Err(e);
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&err_body).into_owned();
        // Restore aliases before the secret scrub: the scrub then
        // erases every ses_ token (raw restored id included), so the
        // stored/returned error body carries neither raw nor aliased
        // ids downstream.
        let restored = restore_text(
            &text,
            options.aliases.as_deref(),
            &options.ctx.aliases,
        );
        let clean = redactor.scrub(&restored);
        let retry = stated_reset_seconds(&stream.headers, &clean, now_ms());
        let class = classify_walk_error(stream.status, &clean);
        let trimmed: String = clean.chars().take(300).collect();
        return Err(UpstreamError {
            status: Some(stream.status),
            retry_after_s: retry,
            class,
            message: if trimmed.is_empty() {
                format!("upstream status {}", stream.status)
            } else {
                trimmed
            },
            pre_commit: true,
        });
    }

    if !options.stream {
        let mut opts = options;
        if opts.upstream_send_started_ms == 0 {
            opts.upstream_send_started_ms = now_ms();
        }
        if opts.request_received_ms == 0 {
            opts.request_received_ms = opts.upstream_send_started_ms;
        }
        return commit_non_stream(stream, opts, pricer, observer).await;
    }

    let opts = options.clone();
    let pre = tokio::time::timeout(
        Duration::from_millis(opts.first_chunk_timeout_ms.max(1)),
        pre_commit_buffer(stream.body, opts.clone()),
    )
    .await;
    let (buffered_chunks, remaining, _line_carry, acc) = match pre {
        Err(_) => {
            return Err(UpstreamError {
                status: None,
                retry_after_s: None,
                class: ErrorClass::Timeout,
                message: format!(
                    "no first content chunk within {} ms",
                    opts.first_chunk_timeout_ms
                ),
                pre_commit: true,
            });
        }
        Ok(Ok(parts)) => parts,
        Ok(Err(e)) => return Err(e),
    };

    let headers = committed_headers(
        200,
        &stream.headers,
        &opts.target,
        &opts.tier,
        &opts.cause,
        true,
        &opts.ctx.aliases,
        opts.aliases.as_deref(),
    );
    observer.on_event(&event_value(
        "model_selected",
        &opts.ctx,
        json!({
            "origin": "ours",
            "ref": canon_ref(&opts.target),
        }),
    ));

    let first_byte_ms = now_ms();
    let _ = started;
    let report_ctx = ReportCtx {
        target: opts.target.clone(),
        tier: opts.tier.clone(),
        cause: opts.cause.clone(),
        pricer: pricer.clone(),
        observer: observer.clone(),
        redactor: redactor.clone(),
        core_baseline_cost_usd: opts.core_baseline_cost_usd,
        request_received_ms: opts.request_received_ms,
        upstream_send_started_ms: opts.upstream_send_started_ms,
        jev_ms: opts.jev_ms,
        first_byte_ms: Some(first_byte_ms),
    };
    // First-byte-immediate: PostCommitStream seeds the priming
    // `: ping` as pending[0] (see `new` there), so it is the
    // first committed byte, ahead of buffered data — headers +
    // priming event flush well inside Cloudflare's 125 s budget.
    // Honours keepalive_interval_ms=0 (no seed when disabled) so
    // byte-identity fixtures stay exact.
    // buffered_chunks already contain the partial tail bytes; feed() rebuilds carry in order.
    let mut tap = PostCommitStream::new(
        buffered_chunks,
        remaining,
        Vec::new(),
        acc,
        opts.clone(),
        report_ctx,
    );
    if opts.keepalive_interval_ms > 0 && tap.pending.is_empty() {
        tap.pending.push_back(Bytes::from_static(b": ping\n\n"));
    }
    let body: ByteStream = Box::pin(tap);
    Ok(CommittedStream {
        status: 200,
        headers,
        state: CommitState::Committed,
        body,
        meta: stream.meta.clone(),
    })
}

struct ReportCtx {
    target: ModelRef,
    tier: String,
    cause: String,
    pricer: Arc<dyn UsageCostHook>,
    observer: Arc<dyn StreamObserver>,
    redactor: Redactor,
    core_baseline_cost_usd: Option<f64>,
    request_received_ms: u64,
    upstream_send_started_ms: u64,
    jev_ms: u64,
    first_byte_ms: Option<u64>,
}

async fn pre_commit_buffer(
    mut body: ByteStream,
    options: CommitOptions,
) -> Result<(VecDeque<Bytes>, ByteStream, Vec<u8>, UsageAcc), UpstreamError> {
    let mut buffered: VecDeque<Bytes> = VecDeque::new();
    let mut total: usize = 0;
    let mut carry: Vec<u8> = Vec::new();
    let mut acc = UsageAcc::default();
    while let Some(item) = body.next().await {
        let chunk = match item {
            Ok(c) => c,
            Err(mut e) => {
                e.pre_commit = true;
                return Err(e);
            }
        };
        if total + chunk.len() > PRE_COMMIT_MAX_BYTES {
            return Err(UpstreamError {
                status: None,
                retry_after_s: None,
                class: ErrorClass::Stream,
                message: "pre-commit buffer exceeded 64 KiB before content".into(),
                pre_commit: true,
            });
        }
        if is_keepalive_chunk(&chunk) {
            // FIX 3: pre-commit keepalive (thinking upstream) must not
            // count toward the 64 KiB buffer or be forwarded as body —
            // it is framing for the intermediary, dropped here. The
            // post-commit tap re-emits its own on stall, and
            // buffer_and_commit prepends one immediately after
            // commit so the first client byte lands fast.
            continue;
        }
        total += chunk.len();
        buffered.push_back(chunk.clone());
        let mut scan_buf = std::mem::take(&mut carry);
        scan_buf.extend_from_slice(&chunk);
        let (lines, rest) = split_complete_lines(&scan_buf);
        carry = rest.to_vec();
        if carry.len() > PRE_COMMIT_MAX_BYTES {
            return Err(UpstreamError {
                status: None,
                retry_after_s: None,
                class: ErrorClass::Stream,
                message: "pre-commit line exceeded 64 KiB".into(),
                pre_commit: true,
            });
        }
        for line in lines {
            // SSE `data:` payload, or bare JSON (a 200 stream can deliver
            // one raw error object with no framing).
            let payload = match sse_data_payload(&line) {
                Some(p) => p,
                None => match std::str::from_utf8(&line) {
                    Ok(t) if t.trim_start().starts_with('{') => t.trim().to_string(),
                    _ => continue,
                },
            };
            if payload.trim() == "[DONE]" {
                acc.saw_done = true;
                continue;
            }
            if let Ok(value) = serde_json::from_slice::<Value>(payload.as_bytes()) {
                observe_line(&mut acc, options.dialect, &value, false, &value);
                // Error event before content (e.g. a 200 stream whose
                // first frame is ModelDeprecated): fail the candidate
                // pre-commit with the classified walk class, never commit.
                if value.get("error").filter(|e| !e.is_null()).is_some() || value.get("type").and_then(Value::as_str) == Some("error") {
                    // Scrub BEFORE truncating (same merged redactor as the
                    // non-200 path) so a secret straddling the cut never
                    // reaches the client or the logs.
                    let clean = options.redactor.scrub(&payload);
                    return Err(UpstreamError {
                        status: Some(400),
                        retry_after_s: None,
                        class: classify_pre_token_error(&clean),
                        message: clean.chars().take(300).collect(),
                        pre_commit: true,
                    });
                }
                if qualify_chunk(options.dialect, &value) {
                    // Large pre-commit payloads parse on a blocking thread
                    // in the general path; the common streaming chunks are
                    // small lines scanned inline above.
                    let remaining: ByteStream = body;
                    return Ok((buffered, remaining, carry.to_vec(), acc));
                }
            }
        }
    }
    // EOF with an unterminated final line (bare error JSON, no newline):
    // a retired-model body here must still classify, not collapse to Stream.
    if let Ok(t) = std::str::from_utf8(&carry) {
        let trimmed = t.trim();
        if trimmed.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if value.get("error").filter(|e| !e.is_null()).is_some()
                    || value.get("type").and_then(Value::as_str) == Some("error")
                {
                    let clean = options.redactor.scrub(trimmed);
                    return Err(UpstreamError {
                        status: Some(400),
                        retry_after_s: None,
                        class: classify_pre_token_error(&clean),
                        message: clean.chars().take(300).collect(),
                        pre_commit: true,
                    });
                }
            }
        }
    }
    Err(UpstreamError {
        status: None,
        retry_after_s: None,
        class: ErrorClass::Stream,
        message: "upstream ended before first content chunk".into(),
        pre_commit: true,
    })
}

fn split_complete_lines(buf: &[u8]) -> (Vec<Vec<u8>>, &[u8]) {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (i, b) in buf.iter().enumerate() {
        if *b == b'\n' {
            let mut line_end = i;
            if line_end > start && buf[line_end - 1] == b'\r' {
                line_end -= 1;
            }
            lines.push(buf[start..line_end].to_vec());
            start = i + 1;
        }
    }
    (lines, &buf[start..])
}

fn sse_data_payload(line: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(line).ok()?;
    let stripped = text.strip_prefix("data:")?;
    Some(stripped.trim_start().to_string())
}

fn observe_line(
    acc: &mut UsageAcc,
    dialect: Dialect,
    value: &Value,
    _client_include_usage: bool,
    _raw: &Value,
) {
    if let Some(usage) = value.get("usage").and_then(Value::as_object) {
        merge_usage_into(&mut acc.merged, usage);
        acc.saw_usage = true;
        if is_usage_only_chunk(dialect, value) {
            acc.usage_only_template = Some(value.clone());
        }
    }
    if let Some(choices) = value.get("choices").and_then(Value::as_array) {
        for choice in choices {
            if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
                if !fr.is_empty() {
                    acc.saw_finish = true;
                    acc.finish_reason = Some(fr.to_string());
                }
            }
        }
        if qualify_chunk(dialect, value) {
            acc.content_chunks += 1;
        }
    }
    if let Some(message) = value.get("message") {
        if value.get("type").and_then(Value::as_str) == Some("message_start") {
            if let Some(usage) = message.get("usage").and_then(Value::as_object) {
                merge_usage_into(&mut acc.merged, usage);
                acc.saw_usage = true;
            }
        }
    }
    if let Some(usage) = value.get("usage").and_then(Value::as_object) {
        let _ = usage;
    }
    // Anthropic native terminator: message_stop = clean completion
    // (finish record only; the frame itself forwards verbatim).
    // message_delta stop_reason likewise records the finish reason.
    if matches!(dialect, Dialect::AnthropicMessages) {
        let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "message_stop" {
            acc.saw_finish = true;
            acc.saw_message_stop = true;
            if acc.finish_reason.is_none() {
                acc.finish_reason = Some("end_turn".to_string());
            }
        } else if ty == "message_delta" {
            if let Some(sr) = value
                .pointer("/delta/stop_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                acc.saw_finish = true;
                acc.finish_reason = Some(sr.to_string());
            }
        }
    }
}
struct PostCommitStream {
    pending: VecDeque<Bytes>,
    buffered: VecDeque<Bytes>,
    inner: ByteStream,
    carry: Vec<u8>,
    acc: UsageAcc,
    options: CommitOptions,
    report: ReportCtx,
    upstream_ended: bool,
    finished: bool,
    error_sent: bool,
    done_sent: bool,
    skip_blank: bool,
    next_keepalive: Option<tokio::time::Instant>,
    /// #34: per-tool-call-index identity `(id, name)` pinned at first sight
    /// so forwarded OpenAI Chat tool-call deltas stay stable and valid.
    tool_seen: HashMap<u64, (String, String)>,
    /// F3: buffered tool-call argument fragments per call key
    /// `(template chunk, assembled arguments)`, suppressed until the
    /// call finishes so an alias split across semantic deltas can
    /// restore as one assembled string (per-line restore cannot).
    tool_arg_buffers: HashMap<String, (Value, String, usize)>,
}

enum ToolArgStep {
    /// Fragment ingested; the line emits nothing.
    Suppress,
    /// Buffered deltas flushed to `out`; forward the line (with the
    /// replacement value when the finish chunk carried a fragment).
    Forward(Option<Value>),
}

impl PostCommitStream {
    fn new(
        buffered: VecDeque<Bytes>,
        inner: ByteStream,
        carry: Vec<u8>,
        acc: UsageAcc,
        options: CommitOptions,
        report: ReportCtx,
    ) -> Self {
        // FIX 1 (lead decision): prime `: ping` as the FIRST
        // committed byte — it wins the race against the first data
        // chunk (buffered is drained after pending), so headers +
        // priming event flush immediately inside Cloudflare's
        // 125 s budget (mirrors the /mcp FIX-C discipline). The
        // byte-identity test opts out via keepalive_interval_ms=0;
        // clients that set stream:true already tolerate `: ping`
        // comments (existing fixtures embed one).
        let mut pending: VecDeque<Bytes> = VecDeque::new();
        if options.stream && options.keepalive_interval_ms > 0 {
            pending.push_back(Bytes::from_static(b": ping\n\n"));
        }
        Self {
            pending,
            buffered,
            inner,
            carry,
            acc,
            options,
            report,
            upstream_ended: false,
            finished: false,
            error_sent: false,
            done_sent: false,
            skip_blank: false,
            next_keepalive: None,
            tool_seen: HashMap::new(),
            tool_arg_buffers: HashMap::new(),
        }
    }

    fn emit_event(&self, kind: &str, extra: Value) {
        self.report
            .observer
            .on_event(&event_value(kind, &self.options.ctx, extra));
    }

    fn finish_report(&mut self, interrupted: bool, error_class: Option<ErrorClass>) {
        if self.finished {
            return;
        }
        self.finished = true;
        let usage = if self.acc.saw_usage {
            Some(snapshot_from_merged(&self.acc.merged))
        } else {
            None
        };
        let mut breakdown = match &usage {
            Some(snap) => self.report.pricer.breakdown_for(&self.report.target, snap),
            None => CostBreakdown::default(),
        };
        if self.report.core_baseline_cost_usd.is_some() {
            breakdown.core_baseline_cost_usd = self.report.core_baseline_cost_usd;
        }
        let sid = self.options.ctx.session_id.clone();
        let router = self.options.ctx.router_key.clone();
        let mut settled = json!({
            "type": "turn_settled",
            "now": now_ms(),
            "router": router,
            "outcome": if interrupted { "interrupted" } else { "succeeded" },
            "interrupted": interrupted,
        });
        if let Some(sid) = sid {
            settled["sessionID"] = json!(sid);
        }
        if let Some(fr) = &self.acc.finish_reason {
            settled["finishReason"] = json!(fr);
        }
        // Mid-loop tool finishes are not settles (same gate as the
        // non-stream path + proxy): emitting turn_settled here reset
        // core mechanical counters every serve. Interrupted always settles.
        let fr = self.acc.finish_reason.clone().unwrap_or_default();
        if interrupted || crate::pipeline::should_turn_settle(&fr, fr == "tool_calls") {
            self.report.observer.on_event(&settled);
        }
        let finished = StreamReport {
            target: self.report.target.clone(),
            tier: self.report.tier.clone(),
            cause: self.report.cause.clone(),
            committed: true,
            interrupted,
            error_class,
            finish_reason: self.acc.finish_reason.clone(),
            usage,
            breakdown,
            content_chunks: self.acc.content_chunks,
            overhead_ms: Some(
                self.report
                    .upstream_send_started_ms
                    .saturating_sub(self.report.request_received_ms)
                    .saturating_sub(self.report.jev_ms),
            ),
            ttft_ms: self.report.first_byte_ms.map(|fb| {
                fb.saturating_sub(self.report.upstream_send_started_ms)
            }),
        };
        self.report.observer.on_stream_end(&finished);
    }

    fn emit_error_frame(&mut self, message: &str, class: ErrorClass) {
        if self.done_sent {
            return;
        }
        self.done_sent = true;
        self.error_sent = true;
        self.emit_event(
            "model_error",
            json!({
                "ref": canon_ref(&self.report.target),
                "kind": "failed",
                "errorClass": class_wire_name(class),
            }),
        );
        // Restore aliases before the frame scrub (same ordering as
        // the non-200 path): the scrub erases every ses_ token, so
        // the frame carries neither raw nor aliased ids.
        let restored = restore_text(
            message,
            self.options.aliases.as_deref(),
            &self.options.ctx.aliases,
        );
        // Dialect-true frames: Anthropic clients get `event: error`,
        // never an OpenAI data/[DONE] pair spliced into their stream.
        let frame = if matches!(self.options.dialect, Dialect::AnthropicMessages) {
            anthropic_error_frame_bytes(&restored, &self.report.redactor)
        } else {
            error_frame_bytes(&restored, &self.report.redactor)
        };
        self.pending.push_back(frame);
    }

    fn restore_active(&self) -> bool {
        self.options.aliases.is_some() || has_restore_pairs(&self.options.ctx.aliases)
    }

    /// Emit buffered tool-call deltas with assembled arguments restored
    /// alias → original, one frame per call. `only` flushes one key.
    fn flush_tool_arg_buffers(&mut self, out: &mut BytesMut, only: Option<&str>) {
        let mut keys: Vec<String> = match only {
            Some(k) => {
                if self.tool_arg_buffers.contains_key(k) {
                    vec![k.to_string()]
                } else {
                    Vec::new()
                }
            }
            None => {
                let mut ks: Vec<String> = self.tool_arg_buffers.keys().cloned().collect();
                ks.sort();
                ks
            }
        };
        if only.is_some() {
            keys.sort();
        }
        for key in keys {
            let Some((mut template, assembled, pos)) = self.tool_arg_buffers.remove(&key) else {
                continue;
            };
            let restored = restore_text(
                &assembled,
                self.options.aliases.as_deref(),
                &self.options.ctx.aliases,
            );
            match self.options.dialect {
                Dialect::OpenAiChat => {
                    // R2: template is the whole first chunk; write only
                    // this call's slot (stored array position) and emit
                    // just that call, so parallel calls never collapse
                    // onto slot 0 or duplicate each other's arguments.
                    if let Some(calls) = template
                        .pointer_mut("/choices/0/delta/tool_calls")
                        .and_then(Value::as_array_mut)
                    {
                        if pos < calls.len() {
                            let mut call = calls[pos].clone();
                            if let Some(f) = call.pointer_mut("/function/arguments") {
                                *f = json!(restored);
                            }
                            *calls = vec![call];
                        }
                    }
                }
                Dialect::AnthropicMessages => {
                    if let Some(f) = template.pointer_mut("/delta/partial_json") {
                        *f = json!(restored);
                    }
                }
                Dialect::Responses => {
                    if let Some(d) = template.get_mut("delta") {
                        *d = json!(restored);
                    }
                }
                _ => {}
            }
            // shortcut: data-only flush — emits the data: line without
            // any event:/id: pairing; upgrade when a dialect needs
            // per-frame SSE metadata preserved on flushed deltas.
            out.extend_from_slice(format!("data: {template}\n\n").as_bytes());
        }
    }

    /// F3 ingest for one SSE data payload: buffers tool-call argument
    /// fragments per call index (suppressing the line) and flushes one
    /// restored delta at the call's finish event. `None` = not a
    /// tool-argument line; fall through to normal processing.
    fn ingest_tool_arg_line(
        &mut self,
        payload: &str,
        out: &mut BytesMut,
    ) -> Option<ToolArgStep> {
        if payload.trim() == "[DONE]" {
            if self.tool_arg_buffers.is_empty() {
                return None;
            }
            self.flush_tool_arg_buffers(out, None);
            return Some(ToolArgStep::Forward(None));
        }
        let mut value: Value = serde_json::from_str(payload).ok()?;
        match self.options.dialect {
            Dialect::OpenAiChat => {
                // Any tool_calls delta (id/name and/or arguments)?
                let has_tc = value
                    .pointer("/choices/0/delta/tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|calls| {
                        !calls.is_empty()
                            && calls.iter().all(|c| c.is_object())
                    });
                if !has_tc {
                    // Standalone finish chunk (no tool_calls): flush buffered
                    // args first so they precede finish_reason in `out`.
                    let has_finish = value
                        .get("choices")
                        .and_then(Value::as_array)
                        .is_some_and(|choices| {
                            choices.iter().any(|c| {
                                c.get("finish_reason")
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| !s.is_empty())
                            })
                        });
                    if has_finish && !self.tool_arg_buffers.is_empty() {
                        self.flush_tool_arg_buffers(out, None);
                        return Some(ToolArgStep::Forward(None));
                    }
                    return None;
                }
                self.normalize_tool_calls(&mut value);
                let mut finished = false;
                let mut fragments: Vec<(u64, usize, String)> = Vec::new();
                if let Some(choices) = value.get("choices").and_then(Value::as_array) {
                    for choice in choices.iter() {
                        if choice
                            .get("finish_reason")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        {
                            finished = true;
                        }
                        if let Some(calls) = choice
                            .pointer("/delta/tool_calls")
                            .and_then(Value::as_array)
                        {
                            for (pos, call) in calls.iter().enumerate() {
                                let index = call
                                    .get("index")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(pos as u64);
                                let frag = call
                                    .pointer("/function/arguments")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                fragments.push((index, pos, frag));
                            }
                        }
                    }
                }
                for (index, pos, frag) in fragments {
                    let key = format!("oc:{index}");
                    let entry = self
                        .tool_arg_buffers
                        .entry(key)
                        .or_insert_with(|| (value.clone(), String::new(), pos));
                    entry.1.push_str(&frag);
                }
                if finished {
                    self.flush_tool_arg_buffers(out, None);
                    // Strip arguments from the finish chunk itself: the
                    // restored delta above already carries them.
                    if let Some(choices) =
                        value.get_mut("choices").and_then(Value::as_array_mut)
                    {
                        for choice in choices.iter_mut() {
                            if let Some(calls) = choice
                                .pointer_mut("/delta/tool_calls")
                                .and_then(Value::as_array_mut)
                            {
                                for call in calls.iter_mut() {
                                    if let Some(f) = call
                                        .pointer_mut("/function/arguments")
                                    {
                                        *f = json!("");
                                    }
                                }
                            }
                        }
                    }
                    return Some(ToolArgStep::Forward(Some(value)));
                }
                Some(ToolArgStep::Suppress)
            }
            Dialect::AnthropicMessages => {
                let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
                if ty == "content_block_delta"
                    && value.pointer("/delta/type").and_then(Value::as_str)
                        == Some("input_json_delta")
                {
                    let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                    let frag = value
                        .pointer("/delta/partial_json")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let entry = self
                        .tool_arg_buffers
                        .entry(format!("an:{index}"))
                        .or_insert_with(|| (value.clone(), String::new(), 0));
                    entry.1.push_str(&frag);
                    return Some(ToolArgStep::Suppress);
                }
                if ty == "content_block_stop" {
                    if self.tool_arg_buffers.is_empty() {
                        return None;
                    }
                    let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                    let key = format!("an:{index}");
                    self.flush_tool_arg_buffers(out, Some(&key));
                    return Some(ToolArgStep::Forward(None));
                }
                if ty == "message_stop" {
                    if self.tool_arg_buffers.is_empty() {
                        return None;
                    }
                    self.flush_tool_arg_buffers(out, None);
                    return Some(ToolArgStep::Forward(None));
                }
                None
            }
            Dialect::Responses => {
                let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
                let key = format!(
                    "rs:{}",
                    value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .map(|i| i.to_string())
                        .or_else(|| {
                            value
                                .get("item_id")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .unwrap_or_default()
                );
                if ty == "response.function_call_arguments.delta" {
                    let frag = value
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let entry = self
                        .tool_arg_buffers
                        .entry(key)
                        .or_insert_with(|| (value.clone(), String::new(), 0));
                    entry.1.push_str(&frag);
                    return Some(ToolArgStep::Suppress);
                }
                if ty == "response.function_call_arguments.done" {
                    if self.tool_arg_buffers.is_empty() {
                        return None;
                    }
                    self.flush_tool_arg_buffers(out, Some(&key));
                    return Some(ToolArgStep::Forward(None));
                }
                if ty == "response.completed" || ty == "response.done" {
                    if self.tool_arg_buffers.is_empty() {
                        return None;
                    }
                    self.flush_tool_arg_buffers(out, None);
                    return Some(ToolArgStep::Forward(None));
                }
                None
            }
            _ => None,
        }
    }

    /// Inbound restoration for one complete SSE line: parse the
    /// `data:` payload, restore alias → original in its string
    /// values, and re-emit the frame. Partial lines never reach
    /// here (feed() holds the tail in carry), so a token split
    /// across transport chunks restores whole. `None` = forward
    /// the original bytes untouched.
    fn maybe_restore_line(&self, line: &[u8]) -> Option<Vec<u8>> {
        // shortcut: per-line restore cannot reassemble a token split
        // across content deltas (tool-arg buffering covers tool calls
        // only); upgrade when content deltas get buffering too.
        let store = self.options.aliases.as_deref();
        let pairs = &self.options.ctx.aliases;
        let has_pairs = has_restore_pairs(pairs);
        if store.is_none() && !has_pairs {
            return None;
        }
        let payload = sse_data_payload(line)?;
        if !payload.contains("ses_") && !payload.contains('-') {
            return None;
        }
        let mut value: Value = serde_json::from_str(&payload).ok()?;
        if restore_value_session_ids(&mut value, store, pairs) {
            Some(format!("data: {value}").into_bytes())
        } else {
            None
        }
    }

    fn process_line(&mut self, line: &[u8], out: &mut BytesMut, spliced: &mut bool) {
        if self.skip_blank {
            self.skip_blank = false;
            if line.is_empty() {
                *spliced = true;
                return;
            }
        }
        // Restoration runs on the complete line before any marker
        // handling, so usage/tool rewrites and verbatim forwards
        // below all carry real ids. A restored frame marks the
        // chunk spliced so feed()'s zero-copy path cannot resurrect
        // the aliased bytes.
        let restored_line = self.maybe_restore_line(line);
        if restored_line.is_some() {
            *spliced = true;
        }
        // F3: tool-call argument fragments buffer per call index and
        // emit one restored delta at finish (a fragment-level alias
        // split would otherwise pass verbatim). Runs before the
        // marker gate; suppressed lines mark spliced so feed()'s
        // zero-copy path cannot resurrect the aliased bytes.
        let mut synthetic_line: Option<Vec<u8>> = None;
        if self.restore_active() {
            let cur_payload = sse_data_payload(match &restored_line {
                Some(b) => b.as_slice(),
                None => line,
            });
            if let Some(cur) = cur_payload {
                match self.ingest_tool_arg_line(&cur, out) {
                    Some(ToolArgStep::Suppress) => {
                        *spliced = true;
                        return;
                    }
                    Some(ToolArgStep::Forward(repl)) => {
                        *spliced = true;
                        if let Some(v) = repl {
                            synthetic_line = Some(format!("data: {v}").into_bytes());
                        }
                    }
                    None => {}
                }
            }
        }
        let line: &[u8] = match &synthetic_line {
            Some(b) => b.as_slice(),
            None => match &restored_line {
                Some(b) => b.as_slice(),
                None => line,
            },
        };
        let Some(payload) = sse_data_payload(line) else {
            out.extend_from_slice(line);
            out.extend_from_slice(b"\n");
            return;
        };
        let trimmed = payload.trim();
        // Anthropic native terminator: clean completion like [DONE],
        // but the frame forwards verbatim (no [DONE], no error frame).
        // Detected on the payload so the marker gate below never
        // short-circuits it; observe_line records usage/finish state.
        if matches!(self.options.dialect, Dialect::AnthropicMessages)
            && trimmed.contains("\"message_stop\"")
        {
            if let Ok(value) = serde_json::from_slice::<Value>(payload.as_bytes()) {
                observe_line(&mut self.acc, self.options.dialect, &value, self.options.client_include_usage, &value);
            }
            self.done_sent = true;
            out.extend_from_slice(line);
            out.extend_from_slice(b"\n");
            return;
        }
        if trimmed == "[DONE]" {
            // Anthropic already terminated (message_stop): a stray
            // [DONE] is never forwarded and never splices a usage
            // chunk. `spliced` forces the out path so feed()'s
            // zero-copy verbatim chunk cannot resurrect the line.
            if matches!(self.options.dialect, Dialect::AnthropicMessages)
                && (self.done_sent || self.acc.saw_message_stop)
            {
                *spliced = true;
                return;
            }
            self.acc.saw_done = true;
            let inject = self.pending_usage_chunk();
            if let Some(chunk) = inject {
                let text = format!("data: {}\n\n", serde_json::to_string(&chunk).unwrap_or_default());
                out.extend_from_slice(text.as_bytes());
                out.extend_from_slice(b"data: [DONE]\n\n");
                self.acc.emitted_usage = true;
                *spliced = true;
            } else {
                out.extend_from_slice(line);
                out.extend_from_slice(b"\n");
            }
            self.done_sent = true;
            return;
        }
        let has_usage_marker = line.windows(7).any(|w| w == b"\"usage\"");
        // Anthropic terminators carry neither usage nor finish_reason
        // markers; route them into the JSON branch so observe_line can
        // record the clean-completion/deferred finish state.
        let has_anthropic_marker = matches!(self.options.dialect, Dialect::AnthropicMessages)
            && (line.windows(13).any(|w| w == b"\"message_stop\"")
                || line.windows(14).any(|w| w == b"\"message_delta\""));
        let has_finish_marker = line.windows(15).any(|w| w == b"\"finish_reason\"")
            || has_anthropic_marker
            || (matches!(self.options.dialect, Dialect::Responses)
                && (line.windows(7).any(|w| w == b"\"done\"")
                    || line.windows(9).any(|w| w == b"\"completed\"")));
        // #34: OpenAI Chat tool-call deltas are normalized (stable id/name
        // per index) before forwarding; other chunks keep the raw path.
        let has_tool_marker = matches!(self.options.dialect, Dialect::OpenAiChat)
            && line.windows(12).any(|w| w == b"\"tool_calls\"");
        if !has_usage_marker && !has_finish_marker && !has_tool_marker {
            out.extend_from_slice(line);
            out.extend_from_slice(b"\n");
            return;
        }
        let Ok(mut value) = serde_json::from_slice::<Value>(payload.as_bytes()) else {
            out.extend_from_slice(line);
            out.extend_from_slice(b"\n");
            return;
        };
        let tool_rewritten = has_tool_marker && self.normalize_tool_calls(&mut value);
        let has_usage_obj = value.get("usage").map_or(false, |u| u.is_object());
        // Anthropic: observe EVERY event (usage events carry no `usage`
        // object at top level on message_delta's sibling handling, and
        // message_stop carries none at all) so usage/finish always land.
        let is_anthropic = matches!(self.options.dialect, Dialect::AnthropicMessages);
        if has_usage_obj || is_anthropic {
            observe_line(&mut self.acc, self.options.dialect, &value, self.options.client_include_usage, &value);
        }
        if !has_usage_obj {
            // finish_reason-only chunk: record finish reason, forward raw.
            // Responses events carry usage nested in the completed response.
            if matches!(self.options.dialect, Dialect::Responses) {
                if let Some(usage) =
                    value.pointer("/response/usage").and_then(Value::as_object)
                {
                    merge_usage_into(&mut self.acc.merged, usage);
                    self.acc.saw_usage = true;
                }
                let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
                if ty == "response.completed" || ty == "response.done" {
                    self.acc.saw_finish = true;
                    if self.acc.finish_reason.is_none() {
                        self.acc.finish_reason = Some("completed".to_string());
                    }
                }
            }
            if let Some(choices) = value.get("choices").and_then(Value::as_array) {
                for choice in choices {
                    if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
                        if !fr.is_empty() {
                            self.acc.saw_finish = true;
                            self.acc.finish_reason = Some(fr.to_string());
                        }
                    }
                }
            }
        }
        // #34: rewritten tool-call delta (no usage splice): emit the
        // rewritten JSON line; the following blank line still adds the
        // SSE frame terminator.
        if tool_rewritten && !has_usage_obj && !is_anthropic {
            out.extend_from_slice(format!("data: {value}").as_bytes());
            out.extend_from_slice(b"\n");
            *spliced = true;
            return;
        }
        // Anthropic native terminator: mark clean completion so EOF
        // never synthesizes an error frame; the frame forwards verbatim
        // (event: line + data line, no [DONE], no usage splice).
        if is_anthropic && value.get("type").and_then(Value::as_str) == Some("message_stop") {
            self.done_sent = true;
            out.extend_from_slice(line);
            out.extend_from_slice(b"\n");
            return;
        }
        let usage_only = is_usage_only_chunk(self.options.dialect, &value);
        if usage_only && !self.options.client_include_usage && !self.options.emit_usage_when_omitted {
            self.acc.emitted_usage = true;
            self.skip_blank = true;
            *spliced = true;
            return;
        }
        if has_usage_obj && !is_anthropic {
            self.augment_line(&value, line, out);
            *spliced = true;
        } else {
            out.extend_from_slice(line);
            out.extend_from_slice(b"\n");
        }
    }

    /// #34: pin a stable `(id, name)` per OpenAI Chat `tool_calls[].index`.
    /// First sight fills a missing/empty `id` (`call_{index}`), `type`
    /// (`function`) and `function.name` (`unknown_tool`); later deltas keep
    /// absent fields absent (normal accumulation) but normalize blank or
    /// conflicting id/type/name back to the first-seen identity while
    /// arguments flow through. Returns true when the chunk changed;
    /// well-formed deltas take the byte-identical zero-copy path.
    fn normalize_tool_calls(&mut self, value: &mut Value) -> bool {
        let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) else {
            return false;
        };
        let mut changed = false;
        for choice in choices {
            let Some(delta) = choice.get_mut("delta").and_then(Value::as_object_mut) else {
                continue;
            };
            let Some(calls) = delta.get_mut("tool_calls").and_then(Value::as_array_mut) else {
                continue;
            };
            for (pos, call) in calls.iter_mut().enumerate() {
                let Some(obj) = call.as_object_mut() else {
                    continue;
                };
                let index = obj.get("index").and_then(Value::as_u64).unwrap_or(pos as u64);
                let upstream_id = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let upstream_name = obj
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let seen = self.tool_seen.get(&index).cloned();
                let first = seen.is_none();
                let (id, name) = match seen {
                    Some(pair) => pair,
                    None => {
                        let id = upstream_id
                            .clone()
                            .unwrap_or_else(|| format!("call_{index}"));
                        let name = upstream_name
                            .clone()
                            .unwrap_or_else(|| "unknown_tool".to_string());
                        self.tool_seen.insert(index, (id.clone(), name.clone()));
                        (id, name)
                    }
                };
                if first {
                    if upstream_id.is_none() {
                        obj.insert("id".to_string(), json!(id));
                        changed = true;
                    }
                    if obj.get("type").and_then(Value::as_str) != Some("function") {
                        obj.insert("type".to_string(), json!("function"));
                        changed = true;
                    }
                } else {
                    if let Some(id_now) = obj.get("id").and_then(Value::as_str) {
                        if id_now != id {
                            obj.insert("id".to_string(), json!(id));
                            changed = true;
                        }
                    }
                    if let Some(ty) = obj.get("type").and_then(Value::as_str) {
                        if ty != "function" {
                            obj.insert("type".to_string(), json!("function"));
                            changed = true;
                        }
                    }
                }
                let function = obj.entry("function".to_string()).or_insert_with(|| json!({}));
                if let Some(f) = function.as_object_mut() {
                    let name_now = f.get("name").and_then(Value::as_str);
                    if name_now != Some(name.as_str()) && (first || name_now.is_some()) {
                        f.insert("name".to_string(), json!(name));
                        changed = true;
                    }
                } else {
                    *function = json!({"name": name});
                    changed = true;
                }
            }
        }
        changed
    }

    fn augment_line(&mut self, value: &Value, _line: &[u8], out: &mut BytesMut) -> bool {
        let snap = snapshot_from_merged(&self.acc.merged);
        let breakdown = self.report.pricer.breakdown_for(&self.report.target, &snap);
        let mut obj = value.clone();
        augment_usage_value(&mut obj, &snap, breakdown.cost_usd, self.options.dialect);
        self.acc.emitted_usage = true;
        let text = format!("data: {obj}\n\n");
        out.extend_from_slice(text.as_bytes());
        true
    }

    fn pending_usage_chunk(&self) -> Option<Value> {
        if self.acc.emitted_usage || !self.acc.saw_usage {
            return None;
        }
        let mut template = self.acc.usage_only_template.clone()?;
        let snap = snapshot_from_merged(&self.acc.merged);
        let breakdown = self.report.pricer.breakdown_for(&self.report.target, &snap);
        augment_usage_value(&mut template, &snap, breakdown.cost_usd, self.options.dialect);
        Some(template)
    }

    fn feed(&mut self, chunk: &Bytes) {
        // Keepalive comments from the upstream read path are
        // framing for the intermediary: surface them verbatim on
        // the client stream (never spliced, never counted as
        // content). They must not be merged into data lines.
        if is_keepalive_chunk(chunk) {
            if self.options.keepalive_interval_ms > 0 {
                self.pending.push_back(chunk.clone());
            }
            return;
        }
        let had_carry = !self.carry.is_empty();
        let mut joined: Vec<u8> = Vec::with_capacity(self.carry.len() + chunk.len());
        joined.extend_from_slice(&self.carry);
        joined.extend_from_slice(chunk);
        let (lines, rest) = split_complete_lines(&joined);
        let mut out = BytesMut::new();
        let mut spliced = false;
        for line in &lines {
            self.process_line(line, &mut out, &mut spliced);
        }
        self.carry = rest.to_vec();
        if lines.is_empty() {
            // Whole chunk is a partial line tail — hold it, nothing to emit.
            return;
        }
        if !spliced && !had_carry && self.carry.is_empty() {
            // Zero-copy: emit the original chunk verbatim (only when no
            // carried tail from an earlier chunk is folded into `joined`).
            self.pending.push_back(chunk.clone());
            return;
        }
        if !spliced {
            // Emit everything except the held tail, byte-identical.
            let held = self.carry.len();
            let emit_len = joined.len().saturating_sub(held);
            if emit_len > 0 {
                self.pending.push_back(Bytes::copy_from_slice(&joined[..emit_len]));
            }
            return;
        }
        if !out.is_empty() {
            self.pending.push_back(out.freeze());
        }
    }

    fn flush_carry(&mut self) {
        if self.carry.is_empty() {
            // R1: a stream truncated on complete lines leaves carry
            // empty but tool args still buffered — flush them (the
            // safety net below is unreachable on this path otherwise).
            if !self.tool_arg_buffers.is_empty() {
                let mut out = BytesMut::new();
                self.flush_tool_arg_buffers(&mut out, None);
                if !out.is_empty() {
                    self.pending.push_back(out.freeze());
                }
            }
            return;
        }
        let mut out = BytesMut::new();
        let mut spliced = false;
        let tail = std::mem::take(&mut self.carry);
        self.process_line(&tail, &mut out, &mut spliced);
        // F3 safety net: fragments still buffered at EOF emit restored
        // (assembled) rather than vanishing with the truncated stream.
        if !self.tool_arg_buffers.is_empty() {
            let mut flushed = BytesMut::new();
            self.flush_tool_arg_buffers(&mut flushed, None);
            if !flushed.is_empty() {
                spliced = true;
                out.extend_from_slice(&flushed);
            }
        }
        if !spliced {
            self.pending.push_back(Bytes::copy_from_slice(&tail));
        } else if !out.is_empty() {
            self.pending.push_back(out.freeze());
        }
    }
}

fn is_keepalive_chunk(chunk: &Bytes) -> bool {
    matches!(chunk.as_ref(), b": ping\n\n" | b": ping\r\n\r\n")
}

#[cfg(test)]
mod lane_rs_upstream_tests {
    use super::*;
    use serde_json::json;

    fn new_tap() -> PostCommitStream {
        let opts = CommitOptions {
            dialect: Dialect::OpenAiChat,
            stream: true,
            keepalive_interval_ms: 0,
            client_include_usage: true,
            ..CommitOptions::default()
        };
        let report = ReportCtx {
            target: ModelRef { provider: "prov".into(), model: "m".into(), variant: None, cost_per_1k: None },
            tier: String::new(),
            cause: String::new(),
            pricer: Arc::new(PriceBook::default()),
            observer: Arc::new(NoopObserver),
            redactor: Redactor::default(),
            core_baseline_cost_usd: None,
            request_received_ms: 0,
            upstream_send_started_ms: 0,
            jev_ms: 0,
            first_byte_ms: None,
        };
        PostCommitStream::new(
            VecDeque::new(),
            Box::pin(futures_util::stream::empty()),
            Vec::new(),
            UsageAcc::default(),
            opts,
            report,
        )
    }

    fn drain(tap: &mut PostCommitStream) -> String {
        let mut out = Vec::new();
        while let Some(b) = tap.pending.pop_front() {
            out.extend_from_slice(&b);
        }
        String::from_utf8(out).expect("utf8 sse")
    }

    fn data_chunks(sse: &str) -> Vec<Value> {
        sse.lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter(|p| *p != "[DONE]")
            .map(|p| serde_json::from_str(p).expect("chunk json"))
            .collect()
    }

    fn tool_chunk(tc: Value) -> String {
        format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m",
                "choices": [{"index": 0, "delta": {"tool_calls": [tc]}, "finish_reason": null}]
            })
        )
    }

    #[test]
    fn malformed_tool_call_delta_gets_stable_id_and_name() {
        // #34: first delta for index 0 arrives with arguments only (no id,
        // no name) — the shape that made @opencode/ai throw "tool call delta
        // is missing id or name". Normalizer injects a stable id + name.
        let mut tap = new_tap();
        let first = tool_chunk(json!({"index": 0, "function": {"arguments": "{\"a\":1"}}));
        tap.feed(&Bytes::from(first));
        let out1 = drain(&mut tap);
        let chunks1 = data_chunks(&out1);
        let tc1 = &chunks1[0]["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(tc1["index"], 0);
        assert_eq!(tc1["id"], "call_0", "synthesized stable id: {out1}");
        assert_eq!(tc1["type"], "function");
        assert_eq!(tc1["function"]["name"], "unknown_tool", "synthesized name: {out1}");
        assert_eq!(tc1["function"]["arguments"], "{\"a\":1");
        // Later delta for the same index: conflicting id/type/name are
        // pinned to the first-seen stable values; arguments still flow.
        let second = tool_chunk(json!({"index": 0, "id": "other-id", "type": "custom", "function": {"name": "other", "arguments": "}"}}));
        tap.feed(&Bytes::from(second));
        let out2 = drain(&mut tap);
        let chunks2 = data_chunks(&out2);
        let tc2 = &chunks2[0]["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(tc2["id"], "call_0", "conflicting later id normalized: {out2}");
        assert_eq!(tc2["type"], "function");
        assert_eq!(tc2["function"]["name"], "unknown_tool");
        assert_eq!(tc2["function"]["arguments"], "}");
        // [DONE] passes through intact.
        tap.feed(&Bytes::from_static(b"data: [DONE]\n\n"));
        let out3 = drain(&mut tap);
        assert_eq!(out3, "data: [DONE]\n\n");
    }

    #[test]
    fn parallel_tool_call_indices_each_get_own_id() {
        let mut tap = new_tap();
        let chunk = format!(
            "data: {}\n\n",
            json!({"id": "c1", "choices": [{"index": 0, "delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": "{\"x\":1}"}},
                {"index": 1, "function": {"arguments": "{\"y\":2}"}}
            ]}, "finish_reason": null}]})
        );
        tap.feed(&Bytes::from(chunk));
        let out = drain(&mut tap);
        let chunks = data_chunks(&out);
        let calls = chunks[0]["choices"][0]["delta"]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["id"], "call_0");
        assert_eq!(calls[1]["id"], "call_1");
        assert!(calls.iter().all(|c| c["function"]["name"] == "unknown_tool"));
        assert!(calls.iter().all(|c| c["function"]["arguments"].as_str().is_some()));
    }

    #[test]
    fn first_delta_with_name_only_gets_id_and_keeps_name() {
        // llama.cpp shape: name present, id missing. Name is preserved,
        // id synthesized.
        let mut tap = new_tap();
        let chunk = tool_chunk(json!({"index": 0, "function": {"name": "bash", "arguments": ""}}));
        tap.feed(&Bytes::from(chunk));
        let out = drain(&mut tap);
        let chunks = data_chunks(&out);
        let tc = &chunks[0]["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(tc["id"], "call_0");
        assert_eq!(tc["function"]["name"], "bash");
    }

    #[test]
    fn well_formed_tool_call_stream_passes_byte_identical() {
        // Well-formed: first delta carries id + type + name; later deltas
        // are arguments-only. Nothing is rewritten: exact bytes emitted.
        let mut tap = new_tap();
        let mut sse = String::new();
        sse.push_str(&tool_chunk(json!({"index": 0, "id": "call_abc", "type": "function", "function": {"name": "bash", "arguments": ""}})));
        sse.push_str(&tool_chunk(json!({"index": 0, "function": {"arguments": "{\"cmd\":\"ls\"}"}})));
        sse.push_str("data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n");
        sse.push_str("data: [DONE]\n\n");
        tap.feed(&Bytes::from(sse.clone()));
        let out = drain(&mut tap);
        assert_eq!(out, sse, "well-formed stream must be byte-identical");
        // A chunk split across two feeds (tail held in carry) also arrives
        // rebuilt unchanged.
        let mut tap2 = new_tap();
        let split_at = sse.len() / 2;
        tap2.feed(&Bytes::from(sse[..split_at].to_string()));
        let mid = drain(&mut tap2);
        tap2.feed(&Bytes::from(sse[split_at..].to_string()));
        let rest = drain(&mut tap2);
        assert_eq!(format!("{mid}{rest}"), sse, "split well-formed stream byte-identical");
    }

    #[test]
    fn openai_choice_qualifies_requires_tool_id_or_name() {
        let delta = |tc: Value| json!({"choices": [{"index": 0, "delta": {"tool_calls": [tc]}, "finish_reason": null}]});
        // Arguments-only first delta (neither id nor name) does not qualify.
        assert!(!qualify_chunk(Dialect::OpenAiChat, &delta(json!({"index": 0, "function": {"arguments": "{\"a\":1}"}}))));
        // id-only, name-only, and id+name are legitimate tool deltas.
        assert!(qualify_chunk(Dialect::OpenAiChat, &delta(json!({"index": 0, "id": "call_1", "function": {"arguments": ""}}))));
        assert!(qualify_chunk(Dialect::OpenAiChat, &delta(json!({"index": 0, "function": {"name": "bash", "arguments": ""}}))));
        assert!(qualify_chunk(Dialect::OpenAiChat, &delta(json!({"index": 0, "id": "call_1", "type": "function", "function": {"name": "bash", "arguments": ""}}))));
        // Content still qualifies as before.
        assert!(qualify_chunk(Dialect::OpenAiChat, &json!({"choices": [{"index": 0, "delta": {"content": "hi"}}]})));
    }

    fn test_upstream_stream(chunks: Vec<&'static str>) -> UpstreamStream {
        let items: Vec<Result<Bytes, UpstreamError>> = chunks.into_iter().map(|s| Ok(Bytes::from_static(s.as_bytes()))).collect();
        UpstreamStream {
            status: 200,
            headers: HeaderMap::new(),
            state: CommitState::Buffering,
            keepalive_ms: 0,
            body: Box::pin(futures_util::stream::iter(items)),
            meta: StreamMeta {
                provider: "prov".into(),
                model: "m".into(),
                connection_id: "prov".into(),
                started_ms: 0,
                extra: JsonMap::new(),
                redactor_seeds: Vec::new(),
            },
        }
    }

    #[tokio::test]
    async fn buffer_and_commit_normalizes_name_only_and_refuses_nameless_first_delta() {
        let ok_chunks = vec![
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"bash\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let mut options = CommitOptions {
            dialect: Dialect::OpenAiChat,
            stream: true,
            keepalive_interval_ms: 0,
            client_include_usage: true,
            ..CommitOptions::default()
        };
        options.target = ModelRef { provider: "prov".into(), model: "m".into(), variant: None, cost_per_1k: None };
        let mut committed = buffer_and_commit(
            test_upstream_stream(ok_chunks),
            options.clone(),
            Arc::new(PriceBook::default()),
            Arc::new(NoopObserver),
        )
        .await
        .expect("name-only tool delta commits and normalizes");
        let mut bytes = Vec::new();
        while let Some(item) = committed.body.next().await {
            bytes.extend_from_slice(&item.unwrap());
        }
        let text = String::from_utf8(bytes).unwrap();
        let chunks = data_chunks(&text);
        let tc = &chunks[0]["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(tc["id"], "call_0");
        assert_eq!(tc["function"]["name"], "bash");
        assert!(text.contains("data: [DONE]\n\n"), "terminator intact: {text}");
        assert!(text.contains("{\\\"cmd\\\":\\\"ls\\\"}"), "arguments intact: {text}");
        // Nameless arguments-only stream never commits (pre-commit fails, so
        // the walk can try another candidate instead of serving a phantom
        // tool call).
        let bad_chunks = vec![
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"a\\\":1}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let err = buffer_and_commit(
            test_upstream_stream(bad_chunks),
            options,
            Arc::new(PriceBook::default()),
            Arc::new(NoopObserver),
        )
        .await
        .expect_err("nameless first tool delta must not commit");
        assert!(err.pre_commit, "stays pre-commit: {err:?}");
    }

    #[tokio::test]
    async fn pre_commit_partial_line_tail_not_prepended_to_buffered_stream() {
        // Pre-commit returns while chunk 2 ends mid-line (partial frame 3
        // tail), so the returned carry is already a suffix of buffered[1].
        // It must not be glued onto buffered[0] by PostCommitStream.
        let c1 = "data: {\"created\":1798864371,\"object\":\"chat.completion.chunk\",\"usage\":null,\"id\":\"chatcmpl-od-test\",\"model\":\"hy4-flash\",\"choices\":[]}\n\ndata: {\"created\":1798864371";
        let c2 = ",\"object\":\"chat.completion.chunk\",\"usage\":null,\"id\":\"chatcmpl-od-test\",\"model\":\"hy4-flash\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"En\"},\"finish_reason\":null}]}\n\ndata: {\"created\":1798864371";
        let c3 = ",\"object\":\"chat.completion.chunk\",\"usage\":null,\"id\":\"chatcmpl-od-test\",\"model\":\"hy4-flash\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" world\"},\"finish_reason\":null}]}\n\n";
        let c4 = "data: [DONE]\n\n";
        let mut options = CommitOptions {
            dialect: Dialect::OpenAiChat,
            stream: true,
            keepalive_interval_ms: 0,
            client_include_usage: true,
            ..CommitOptions::default()
        };
        options.target = ModelRef { provider: "prov".into(), model: "m".into(), variant: None, cost_per_1k: None };
        let mut committed = buffer_and_commit(
            test_upstream_stream(vec![c1, c2, c3, c4]),
            options,
            Arc::new(PriceBook::default()),
            Arc::new(NoopObserver),
        )
        .await
        .expect("content delta in chunk 2 commits");
        let mut bytes = Vec::new();
        while let Some(item) = committed.body.next().await {
            bytes.extend_from_slice(&item.unwrap());
        }
        let text = String::from_utf8(bytes).unwrap();
        let expected = format!("{c1}{c2}{c3}{c4}");
        assert_eq!(text, expected, "buffered stream must pass through byte-identically");
        let json_frames = text.lines().filter(|l| l.starts_with("data: ") && *l != "data: [DONE]").count();
        assert_eq!(json_frames, 3, "three JSON data frames: {text}");
        for line in text.lines() {
            if let Some(payload) = line.strip_prefix("data: ") {
                if payload != "[DONE]" {
                    serde_json::from_str::<Value>(payload).expect("data payload must be valid JSON");
                }
            }
        }
    }

    fn alias_store() -> Arc<SessionAliasStore> {
        Arc::new(SessionAliasStore::with_salt("upstream-alias-test"))
    }

    #[test]
    fn post_commit_stream_restores_alias_per_sse_event() {
        let store = alias_store();
        let raw = format!("ses_{}", "parentstream1234");
        let alias = store.alias_for(&raw);
        let mut tap = new_tap();
        tap.options.aliases = Some(store);
        let sse = format!(
            "data: {{\"id\":\"c1\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"parent {alias} said hi\"}},\"finish_reason\":null}}]}}\n\ndata: [DONE]\n\n"
        );
        tap.feed(&Bytes::from(sse));
        let out = drain(&mut tap);
        assert!(out.contains(&raw), "alias restored to original: {out}");
        assert!(!out.contains(&alias), "alias leaked downstream: {out}");
        assert!(out.contains("data: [DONE]"), "terminator intact: {out}");
    }

    #[test]
    fn post_commit_stream_restores_alias_split_across_chunks() {
        let store = alias_store();
        let raw = format!("ses_{}", "splitcarry123456");
        let alias = store.alias_for(&raw);
        let mut tap = new_tap();
        tap.options.aliases = Some(store);
        let sse = format!(
            "data: {{\"id\":\"c1\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"from {alias} ok\"}},\"finish_reason\":null}}]}}\n\n"
        );
        // Split inside the alias token: the partial line must be
        // held in carry, emitting nothing, until it completes.
        let split_at = sse.find(&alias).expect("alias in frame") + 6;
        tap.feed(&Bytes::from(sse[..split_at].to_string()));
        let mid = drain(&mut tap);
        assert!(mid.is_empty(), "partial line held, nothing emitted: {mid:?}");
        tap.feed(&Bytes::from(sse[split_at..].to_string()));
        let out = drain(&mut tap);
        assert!(out.contains(&raw), "split alias restored whole: {out}");
        assert!(!out.contains(&alias), "alias leaked downstream: {out}");
    }

    #[test]
    fn restore_leaves_unknown_session_tokens_untouched() {
        let store = alias_store();
        let unknown = format!("ses_{}", "unknownstream999");
        let pairs = SessionAliases::default();
        let mut v = json!({"a": format!("by {unknown} via a caller"), "b": [format!("{unknown}")]});
        let before = v.clone();
        assert!(!restore_value_session_ids(&mut v, Some(&store), &pairs), "unknown alias must not restore");
        assert_eq!(v, before, "unknown ses_ token byte-identical");
        // A known alias in the same text shape does restore.
        let raw = format!("ses_{}", "knownstream12345");
        let alias = store.alias_for(&raw);
        let mut v2 = json!({"a": format!("by {alias} ok")});
        assert!(restore_value_session_ids(&mut v2, Some(&store), &pairs));
        assert_eq!(v2["a"], json!(format!("by {raw} ok")));
    }

    #[test]
    fn error_frame_restores_alias_then_scrubs() {
        let store = alias_store();
        let raw = format!("ses_{}", "errorframestream");
        let alias = store.alias_for(&raw);
        let mut tap = new_tap();
        tap.options.aliases = Some(store);
        tap.emit_error_frame(&format!("upstream failed for {alias}"), ErrorClass::Server);
        let out = drain(&mut tap);
        assert!(!out.contains(&alias), "alias in error frame: {out}");
        assert!(!out.contains(&raw), "raw id in error frame: {out}");
        assert!(out.contains("[session-id]"), "scrub marker present: {out}");
    }

    #[test]
    fn tool_argument_alias_split_across_deltas_restores_assembled() {
        let store = alias_store();
        let child_raw = format!("ses_{}", "childsplit123456");
        let alias = store.alias_for(&child_raw);
        let (a, b, c) = (&alias[..10], &alias[10..20], &alias[20..]);
        let mut tap = new_tap();
        tap.options.aliases = Some(store);
        let tc = |args: String| {
            tool_chunk(json!({"index": 0, "id": "call_1", "type": "function",
                "function": {"name": "courier_send", "arguments": args}}))
        };
        tap.feed(&Bytes::from(tc(format!("{{\"sessionID\":\"{a}"))));
        tap.feed(&Bytes::from(tc(b.to_string())));
        tap.feed(&Bytes::from(tc(format!("{c}\",\"x\":1}}"))));
        let finish = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
        );
        tap.feed(&Bytes::from(finish));
        let out = drain(&mut tap);
        assert!(!out.contains(&alias), "split alias must not reach client assembled: {out}");
        let chunks = data_chunks(&out);
        let assembled: String = chunks.iter()
            .filter_map(|ch| ch["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str())
            .collect();
        assert_eq!(assembled, format!("{{\"sessionID\":\"{child_raw}\",\"x\":1}}"), "restored assembled arguments: {out}");
    }

    #[test]
    fn standalone_finish_after_buffered_tool_args_emits_tools_before_finish() {
        let store = alias_store();
        let child_raw = format!("ses_{}", "ordertest1234567");
        let alias = store.alias_for(&child_raw);
        let (a, b, c) = (&alias[..10], &alias[10..20], &alias[20..]);
        let mut tap = new_tap();
        tap.options.aliases = Some(store);
        let tc = |args: String| {
            tool_chunk(json!({"index": 0, "id": "call_1", "type": "function",
                "function": {"name": "courier_send", "arguments": args}}))
        };
        tap.feed(&Bytes::from(tc(format!("{{\"sessionID\":\"{a}"))));
        tap.feed(&Bytes::from(tc(b.to_string())));
        tap.feed(&Bytes::from(tc(format!("{c}\",\"x\":1}}"))));
        assert!(!tap.tool_arg_buffers.is_empty(), "tool args buffered before finish");
        // Standalone finish chunk (no tool_calls) + [DONE] in ONE feed.
        let finish = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
        );
        tap.feed(&Bytes::from(finish));
        let out = drain(&mut tap);
        assert!(!out.contains(&alias), "alias leaked downstream: {out}");
        let chunks = data_chunks(&out);
        assert_eq!(chunks.len(), 2, "exactly tool delta + finish frames: {out}");
        // First frame: restored tool_calls delta.
        let args0 = chunks[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap_or_else(|| panic!("first frame must carry tool_calls: {out}"));
        assert_eq!(args0, format!("{{\"sessionID\":\"{child_raw}\",\"x\":1}}"), "first frame restored args: {out}");
        assert!(chunks[0]["choices"][0]["finish_reason"].is_null(), "first frame must not finish: {out}");
        // Second frame: finish.
        assert_eq!(chunks[1]["choices"][0]["finish_reason"], json!("tool_calls"), "second frame finishes: {out}");
        // [DONE] after both JSON payloads, in payload order.
        let payloads: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("data: ")).collect();
        let done_pos = payloads.iter().position(|p| *p == "[DONE]").expect("[DONE] present");
        assert_eq!(done_pos, payloads.len() - 1, "[DONE] last: {out}");
        assert_eq!(payloads.len(), 3, "2 JSON + [DONE]: {out}");
        // No tool_calls/content after any finish_reason frame.
        let finish_idx = chunks.iter().position(|ch| {
            ch["choices"][0]["finish_reason"].as_str().is_some_and(|s| !s.is_empty())
        }).expect("finish frame present");
        for ch in &chunks[finish_idx + 1..] {
            assert!(ch["choices"][0]["delta"].get("tool_calls").is_none(), "tool_calls after finish: {out}");
            assert!(ch["choices"][0]["delta"].get("content").is_none(), "content after finish: {out}");
        }
        assert!(tap.tool_arg_buffers.is_empty(), "buffers flushed at finish");
        tap.flush_carry();
        assert!(drain(&mut tap).is_empty(), "flush_carry must not re-emit buffered tool args");
    }

    #[test]
    fn standalone_finish_with_usage_after_buffered_tool_args_keeps_order_and_splices_usage() {
        let store = alias_store();
        let child_raw = format!("ses_{}", "orderusage123456");
        let alias = store.alias_for(&child_raw);
        let (a, b) = (&alias[..10], &alias[10..]);
        let mut tap = new_tap();
        tap.options.aliases = Some(store);
        let tc = |args: String| {
            tool_chunk(json!({"index": 0, "id": "call_1", "type": "function",
                "function": {"name": "courier_send", "arguments": args}}))
        };
        tap.feed(&Bytes::from(tc(format!("{{\"sessionID\":\"{a}"))));
        tap.feed(&Bytes::from(tc(format!("{b}\",\"x\":1}}"))));
        assert!(!tap.tool_arg_buffers.is_empty(), "tool args buffered before finish");
        let finish = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 7, "total_tokens": 12}})
        );
        tap.feed(&Bytes::from(finish));
        let out = drain(&mut tap);
        assert!(!out.contains(&alias), "alias leaked downstream: {out}");
        let chunks = data_chunks(&out);
        assert_eq!(chunks.len(), 2, "exactly tool delta + finish(frames) with usage spliced: {out}");
        let args0 = chunks[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap_or_else(|| panic!("first frame must carry tool_calls before finish: {out}"));
        assert_eq!(args0, format!("{{\"sessionID\":\"{child_raw}\",\"x\":1}}"), "first frame restored args: {out}");
        assert_eq!(chunks[1]["choices"][0]["finish_reason"], json!("tool_calls"), "second frame finishes: {out}");
        assert_eq!(chunks[1]["usage"]["prompt_tokens"], json!(5), "usage spliced onto finish frame: {out}");
        let payloads: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("data: ")).collect();
        assert_eq!(payloads.last(), Some(&"[DONE]"), "[DONE] last: {out}");
        assert!(tap.tool_arg_buffers.is_empty(), "buffers flushed at finish");
        tap.flush_carry();
        assert!(drain(&mut tap).is_empty(), "flush_carry must not re-emit buffered tool args");
    }

    #[test]
    fn eof_flush_with_empty_carry_emits_buffered_tool_args() {
        // R1: truncated stream ends on complete lines (carry empty) with
        // tool args still buffered — EOF flush must emit them restored.
        let store = alias_store();
        let child_raw = format!("ses_{}", "eofflush12345678");
        let alias = store.alias_for(&child_raw);
        let (a, b) = (&alias[..10], &alias[10..]);
        let mut tap = new_tap();
        tap.options.aliases = Some(store);
        let tc = |args: String| {
            tool_chunk(json!({"index": 0, "id": "call_1", "type": "function",
                "function": {"name": "courier_send", "arguments": args}}))
        };
        tap.feed(&Bytes::from(tc(format!("{{\"sessionID\":\"{a}"))));
        tap.feed(&Bytes::from(tc(format!("{b}\",\"x\":1}}"))));
        assert!(tap.carry.is_empty(), "stream ended on complete lines, carry empty");
        tap.flush_carry();
        let out = drain(&mut tap);
        assert!(!out.contains(&alias), "alias must not reach client: {out}");
        let chunks = data_chunks(&out);
        let assembled: String = chunks.iter()
            .filter_map(|ch| ch["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str())
            .collect();
        assert_eq!(assembled, format!("{{\"sessionID\":\"{child_raw}\",\"x\":1}}"), "EOF-flushed restored arguments: {out}");
    }

    #[test]
    fn flush_restores_each_parallel_call_in_its_own_slot() {
        // R2: two parallel calls in ONE chunk — each entry's template is
        // the whole chunk, so flush must write slot by stored position,
        // not collapse both onto slot 0.
        let store = alias_store();
        let child_raw = format!("ses_{}", "parallelchild123");
        let parent_raw = format!("ses_{}", "parallelparent12");
        let child_alias = store.alias_for(&child_raw);
        let parent_alias = store.alias_for(&parent_raw);
        let mut tap = new_tap();
        tap.options.aliases = Some(store);
        let chunk = |a0: String, a1: String| format!(
            "data: {}\n\n",
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m",
                "choices": [{"index": 0, "delta": {"tool_calls": [
                    {"index": 0, "id": "call_0", "type": "function", "function": {"name": "first", "arguments": a0}},
                    {"index": 1, "id": "call_1", "type": "function", "function": {"name": "second", "arguments": a1}}
                ]}, "finish_reason": null}]})
        );
        tap.feed(&Bytes::from(chunk(
            format!("{{\"sessionID\":\"{}", &child_alias[..10]),
            format!("{{\"sessionID\":\"{}", &parent_alias[..10]),
        )));
        tap.feed(&Bytes::from(chunk(
            format!("{}\"}}", &child_alias[10..]),
            format!("{}\"}}", &parent_alias[10..]),
        )));
        let finish = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
        );
        tap.feed(&Bytes::from(finish));
        let out = drain(&mut tap);
        assert!(!out.contains(&child_alias) && !out.contains(&parent_alias), "aliases restored, not assembled downstream: {out}");
        let mut by_index: std::collections::HashMap<u64, String> = std::collections::HashMap::new();
        for ch in data_chunks(&out) {
            if let Some(calls) = ch.pointer("/choices/0/delta/tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let idx = call["index"].as_u64().expect("call index");
                    by_index.entry(idx).or_default().push_str(call.pointer("/function/arguments").and_then(Value::as_str).unwrap_or(""));
                }
            }
        }
        assert_eq!(by_index.get(&0).map(String::as_str), Some(format!("{{\"sessionID\":\"{child_raw}\"}}").as_str()), "slot 0 restored args: {out}");
        assert_eq!(by_index.get(&1).map(String::as_str), Some(format!("{{\"sessionID\":\"{parent_raw}\"}}").as_str()), "slot 1 restored args: {out}");
    }

    #[test]
    fn anthropic_partial_json_alias_split_restores_assembled() {
        let store = alias_store();
        let child_raw = format!("ses_{}", "childanth1234567");
        let alias = store.alias_for(&child_raw);
        let (a, b, c) = (&alias[..12], &alias[12..22], &alias[22..]);
        let mut tap = new_tap();
        tap.options.dialect = Dialect::AnthropicMessages;
        tap.options.aliases = Some(store);
        let delta = |frag: &str| format!(
            "event: content_block_delta\ndata: {}\n\n",
            json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "input_json_delta", "partial_json": frag}})
        );
        tap.feed(&Bytes::from(delta(&format!("{{\"sessionID\":\"{a}"))));
        tap.feed(&Bytes::from(delta(b)));
        tap.feed(&Bytes::from(delta(&format!("{c}\"}}"))));
        tap.feed(&Bytes::from(format!(
            "event: content_block_stop\ndata: {}\n\n",
            json!({"type": "content_block_stop", "index": 1})
        )));
        let out = drain(&mut tap);
        assert!(!out.contains(&alias), "split alias must not reach client assembled: {out}");
        let mut assembled = String::new();
        for line in out.lines() {
            if let Some(p) = line.strip_prefix("data: ") {
                if let Ok(v) = serde_json::from_str::<Value>(p) {
                    if let Some(f) = v.pointer("/delta/partial_json").and_then(Value::as_str) {
                        assembled.push_str(f);
                    }
                }
            }
        }
        assert_eq!(assembled, format!("{{\"sessionID\":\"{child_raw}\"}}"), "restored assembled partial_json: {out}");
    }
}

impl Stream for PostCommitStream {
    type Item = Result<Bytes, UpstreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        loop {
            if let Some(bytes) = this.pending.pop_front() {
                return Poll::Ready(Some(Ok(bytes)));
            }
            if this.finished {
                return Poll::Ready(None);
            }
            // Priming seed (first byte) must win over buffered data:
            // after `new`, pending[0] is the primed ping and was
            // drained above. If a feed() queued data ahead of it
            // (buffered fed before first poll), pending still holds
            // the ping first — loop top drains it before buffered.
            if let Some(chunk) = this.buffered.pop_front() {
                // Primed ping (seeded in `new`) sits at pending[0];
                // it was already drained at loop top on this same
                // poll iteration before reaching here, so buffered
                // data correctly follows it. Feed queues data after.
                this.feed(&chunk);
                continue;
            }
            // Any chunk queued into `pending` by feed() above is
            // drained at loop top on the next iteration.
            if this.upstream_ended {
                this.flush_carry();
                if !this.done_sent && !this.acc.saw_message_stop {
                    // Anthropic truncated stream: native error shape,
                    // message names the missing terminator. OpenAI
                    // keeps the [DONE] wording.
                    let msg = if matches!(this.options.dialect, Dialect::AnthropicMessages) {
                        "upstream ended before message_stop"
                    } else {
                        "upstream ended before [DONE]"
                    };
                    this.emit_error_frame(msg, ErrorClass::Stream);
                }
                let interrupted = this.error_sent;
                this.finish_report(interrupted, if interrupted { Some(ErrorClass::Stream) } else { None });
                continue;
            }
            match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    this.feed(&chunk);
                    continue;
                }
                Poll::Ready(Some(Err(e))) => {
                    this.upstream_ended = true;
                    this.flush_carry();
                    let class = e.class;
                    this.emit_error_frame(&e.message, class);
                    this.finish_report(true, Some(class));
                    continue;
                }
                Poll::Ready(None) => {
                    this.upstream_ended = true;
                    continue;
                }
                Poll::Pending => {
                    // Keepalive lives on the upstream read path
                    // (KeepaliveStream, installed in buffer_and_commit);
                    // here it surfaces via the normal feed path above.
                    let cadence = this.options.keepalive_interval_ms;
                    if cadence == 0 {
                        return Poll::Pending;
                    }
                    // Prime on the FIRST stall poll: emit now so
                    // headers+first byte flush immediately (inside
                    // Cloudflare's 125 s window) even though upstream
                    // has nothing yet. (Priming is seeded in `new`
                    // as the first pending item; this arm covers a
                    // tap constructed with an empty seed.)
                    if this.next_keepalive.is_none() {
                        this.next_keepalive = Some(tokio::time::Instant::now() + Duration::from_millis(cadence));
                        return Poll::Ready(Some(Ok(Bytes::from_static(b": ping\n\n"))));
                    }
                    let due = this.next_keepalive.unwrap();
                    let now = tokio::time::Instant::now();
                    if now < due {
                        let waker = cx.waker().clone();
                        let delay = due.saturating_duration_since(now);
                        tokio::spawn(async move {
                            tokio::time::sleep(delay).await;
                            waker.wake();
                        });
                        return Poll::Pending;
                    }
                    this.next_keepalive = Some(now + Duration::from_millis(cadence));
                    return Poll::Ready(Some(Ok(Bytes::from_static(b": ping\n\n"))));
                }
            }
        }
    }
}

impl Drop for PostCommitStream {
    fn drop(&mut self) {
        if !self.finished {
            // Client disconnect: synchronous, non-blocking partial record.
            // Anthropic message_stop is a clean terminator even if the
            // client hangs up right after it.
            let interrupted = (!self.done_sent && !self.acc.saw_message_stop) || self.error_sent;
            self.finish_report(interrupted, if interrupted { Some(ErrorClass::Stream) } else { None });
        }
    }
}

pub fn class_wire_name(class: ErrorClass) -> &'static str {
    match class {
        ErrorClass::Connect => "connect",
        ErrorClass::Timeout => "timeout",
        ErrorClass::RateLimited => "rate_limited",
        ErrorClass::Auth => "auth",
        ErrorClass::Quota => "quota",
        ErrorClass::ModelUnavailable => "model_unavailable",
        ErrorClass::BadRequest => "bad_request",
        ErrorClass::Server => "server",
        ErrorClass::Stream => "stream",
    }
}

async fn commit_non_stream(
    stream: UpstreamStream,
    options: CommitOptions,
    pricer: Arc<dyn UsageCostHook>,
    observer: Arc<dyn StreamObserver>,
) -> Result<CommittedStream, UpstreamError> {
    let mut buf = BytesMut::new();
    let mut body = stream.body;
    while let Some(item) = body.next().await {
        let chunk = match item {
            Ok(c) => c,
            Err(mut e) => {
                e.pre_commit = true;
                return Err(e);
            }
        };
        if buf.len() + chunk.len() > MAX_UPSTREAM_BODY_BYTES {
            return Err(UpstreamError {
                status: None,
                retry_after_s: None,
                class: ErrorClass::Stream,
                message: "upstream response exceeded size cap".into(),
                pre_commit: true,
            });
        }
        buf.extend_from_slice(&chunk);
    }
    let mut value: Value = match serde_json::from_slice(&buf) {
        Ok(v) => v,
        Err(e) => {
            return Err(UpstreamError {
                status: Some(200),
                retry_after_s: None,
                class: ErrorClass::Stream,
                message: format!("invalid non-stream upstream JSON: {e}"),
                pre_commit: true,
            });
        }
    };
    // Qualify on parsed message (complete-then-commit).
    let has_message = match options.dialect {
        Dialect::OpenAiChat => value
            .get("choices")
            .and_then(Value::as_array)
            .map_or(false, |a| !a.is_empty()),
        Dialect::AnthropicMessages => {
            value.get("content").and_then(Value::as_array).map_or(false, |a| !a.is_empty())
                || value.get("error").is_none()
        }
        Dialect::Responses => {
            let status = value.get("status").and_then(Value::as_str).unwrap_or("");
            matches!(status, "completed" | "incomplete") || (status.is_empty() && value.pointer("/output").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) && value.get("error").filter(|e| !e.is_null()).is_none())
        }
    };
    let has_real_error = value.get("error").filter(|e| !e.is_null()).is_some();
    if !has_message || has_real_error {
        // 200-with-error (retired model rides here from some providers):
        // classify on the body text so the walk class/cooldown survive.
        let body_text = value.to_string();
        // Restore aliases before the scrub (same ordering as the
        // non-200 path): the scrub erases every ses_ token, so the
        // returned/stored error carries neither raw nor aliased ids.
        let restored = restore_text(
            &body_text,
            options.aliases.as_deref(),
            &options.ctx.aliases,
        );
        // Scrub before truncating/classifying (merged redactor, same as
        // the non-200 path): this body reaches clients and logs.
        let clean = options.redactor.scrub(&restored);
        let class = if has_real_error {
            classify_pre_token_error(&clean)
        } else {
            ErrorClass::Stream
        };
        return Err(UpstreamError {
            status: Some(200),
            retry_after_s: None,
            class,
            message: if has_real_error {
                clean.chars().take(300).collect()
            } else {
                "empty or invalid non-stream upstream response".into()
            },
            pre_commit: true,
        });
    }
    let merged: JsonMap = value
        .get("usage")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let snap = snapshot_from_merged(&merged);
    let has_usage = value.get("usage").map_or(false, |u| !u.is_null());
    let mut breakdown = if has_usage {
        pricer.breakdown_for(&options.target, &snap)
    } else {
        CostBreakdown::default()
    };
    if options.core_baseline_cost_usd.is_some() {
        breakdown.core_baseline_cost_usd = options.core_baseline_cost_usd;
    }
    if has_usage {
        augment_usage_value(&mut value, &snap, breakdown.cost_usd, options.dialect);
    }
    observer.on_event(&event_value(
        "model_selected",
        &options.ctx,
        json!({"origin": "ours", "ref": canon_ref(&options.target)}),
    ));
    let usage_opt = if has_usage { Some(snap.clone()) } else { None };
    let finish_reason = finish_reason_of(&value, options.dialect);
    // Mid-loop finishes ("tool_calls") are not turn settles: emitting
    // turn_settled here cleared core call_counts/mechanical on every
    // serve (via handle_event), making mid-task escalation unreachable.
    // Gate mirrors proxy settle: only non-tool finishes settle; proxy
    // settle_session (with clean) owns the real settle.
    {
        let fr = finish_reason.clone().unwrap_or_default();
        let has_tool_calls = fr == "tool_calls";
        if crate::pipeline::should_turn_settle(&fr, has_tool_calls) {
            observer.on_event(&event_value(
                "turn_settled",
                &options.ctx,
                json!({
                    "outcome": "succeeded",
                    "interrupted": false,
                    "finishReason": fr,
                }),
            ));
        }
    }
    observer.on_stream_end(&StreamReport {
        target: options.target.clone(),
        tier: options.tier.clone(),
        cause: options.cause.clone(),
        committed: true,
        interrupted: false,
        error_class: None,
        finish_reason,
        usage: usage_opt,
        breakdown,
        content_chunks: 1,
        overhead_ms: Some(
            options
                .upstream_send_started_ms
                .saturating_sub(options.request_received_ms)
                .saturating_sub(options.jev_ms),
        ),
        ttft_ms: Some(now_ms().saturating_sub(options.upstream_send_started_ms)),
    });
    // Inbound restoration: aliases the upstream echoed back become
    // the caller's real ids before the body is reserialized.
    restore_value_session_ids(
        &mut value,
        options.aliases.as_deref(),
        &options.ctx.aliases,
    );
    let bytes = Bytes::from(serde_json::to_vec(&value).unwrap_or_default());
    let headers = committed_headers(200, &stream.headers, &options.target, &options.tier, &options.cause, false, &options.ctx.aliases, options.aliases.as_deref());
    let body_stream: ByteStream = Box::pin(futures_util::stream::once(async move { Ok(bytes) }));
    Ok(CommittedStream {
        status: 200,
        headers,
        state: CommitState::Committed,
        body: body_stream,
        meta: stream.meta.clone(),
    })
}

/// Formats epoch ms as e.g. `3:00 PM EST` in America/New_York (§25).
pub fn format_eastern_ms(ms: u64) -> String {
    let tz: chrono_tz::Tz = "America/New_York".parse().unwrap_or(chrono_tz::Tz::UTC);
    let dt = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .unwrap_or_else(chrono::Utc::now)
        .with_timezone(&tz);
    dt.format("%-I:%M %p %Z").to_string()
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{prepare_openai_body, SessionContext as PipeCtx};
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use crate::failover::FailoverWalk;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn candidate() -> Candidate {
        Candidate {
            r: ModelRef {
                provider: "testconn".into(),
                model: "test-model".into(),
                variant: None,
                cost_per_1k: None,
            },
            context_window: 256_000,
            max_output_tokens: 32_768,
            supports_vision: None,
            supports_document: None,
            supports_audio: None,
            supports_video: None,
            supports_reasoning: false,
            supports_effort_param: false,
            dialect: Dialect::OpenAiChat,
            api: None,
            meta: JsonMap::new(),
        }
    }

    #[derive(Default)]
    struct Recorder {
        events: StdMutex<Vec<Value>>,
        reports: StdMutex<Vec<StreamReport>>,
    }

    impl StreamObserver for Recorder {
        fn on_event(&self, event: &Value) {
            self.events.lock().unwrap().push(event.clone());
        }
        fn on_stream_end(&self, report: &StreamReport) {
            self.reports.lock().unwrap().push(report.clone());
        }
    }

    fn price_book() -> PriceBook {
        let mut book = PriceBook::default();
        book.models.insert(
            "testconn/test-model".into(),
            ModelPrice {
                input_per_m: 0.10,
                output_per_m: 0.50,
                cached_input_per_m: Some(0.01),
                cache_write_per_m: Some(0.125),
                price_steps: vec![PriceStep {
                    above_tokens: 100_000,
                    input_per_m: 0.50,
                    output_per_m: 2.50,
                    cached_input_per_m: Some(0.05),
                    cache_write_per_m: Some(0.625),
                }],
            },
        );
        book.models.insert(
            "testconn/complex-a".into(),
            ModelPrice {
                input_per_m: 10.0,
                output_per_m: 50.0,
                cached_input_per_m: Some(5.0),
                cache_write_per_m: None,
                price_steps: vec![],
            },
        );
        book.models.insert(
            "testconn/complex-b".into(),
            ModelPrice {
                input_per_m: 15.0,
                output_per_m: 60.0,
                cached_input_per_m: Some(7.5),
                cache_write_per_m: None,
                price_steps: vec![],
            },
        );
        book.models.insert(
            "testconn/reasoner".into(),
            ModelPrice {
                input_per_m: 100.0,
                output_per_m: 400.0,
                cached_input_per_m: Some(50.0),
                cache_write_per_m: None,
                price_steps: vec![],
            },
        );
        book
    }

    async fn collect(stream: &mut ByteStream) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            let bytes = item.expect("client-facing stream item");
            out.extend_from_slice(&bytes);
        }
        out
    }

    fn upstream_client_with_dns(
        base_url: &str,
        host: &str,
        addrs: Vec<std::net::SocketAddr>,
    ) -> ReqwestUpstreamClient {
        let config = json!({
            "duskrouter": {"connections": {"testconn": {"type": "openai-compat", "baseUrl": base_url}}}
        });
        let cell = Arc::new(config);
        ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::from([(
                "testconn".to_string(),
                "sk-test-upstream".to_string(),
            )]))),
        )
        .with_dns_overrides(vec![(host.to_string(), addrs)])
    }

    fn upstream_client_for(base_url: &str) -> ReqwestUpstreamClient {
        let config = json!({
            "duskrouter": {"connections": {"testconn": {"type": "openai-compat", "baseUrl": base_url}}}
        });
        let cell = Arc::new(config);
        ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::from([(
                "testconn".to_string(),
                "sk-test-upstream".to_string(),
            )]))),
        )
    }

    // --- T22 (wire) ------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_cost_and_cached_tokens_and_baseline() {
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

        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = candidate();
        let mut body = json!({
            "model": "Auto",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
            "stream_options": {"include_usage": true}
        });
        prepare_openai_body(&mut body, &target, &ctx);
        let upstream = client
            .send(&ctx, &target, body.clone(), true)
            .await
            .unwrap();
        assert_eq!(upstream.status, 200);
        assert_eq!(upstream.state, CommitState::Buffering);

        let recorder = Arc::new(Recorder::default());
        let mut options = CommitOptions::default();
        options.dialect = Dialect::OpenAiChat;
        options.tier = "MEDIUM".into();
        options.cause = "hevils".into();
        options.client_include_usage = true;
        options.stream = true;
        options.ctx = ctx.clone();
        options.core_baseline_cost_usd = Some(0.0042);
        options.target = target.r.clone();
        let book = price_book();
        // Baseline pricer closure: served cost from book + COMPLEX priciest.
        let complex_members: Vec<ModelRef> = vec![
            ModelRef {
                provider: "testconn".into(),
                model: "complex-a".into(),
                variant: None,
                cost_per_1k: None,
            },
            ModelRef {
                provider: "testconn".into(),
                model: "complex-b".into(),
                variant: None,
                cost_per_1k: None,
            },
        ];
        let book_arc = Arc::new(book);
        let members = complex_members.clone();
        let pricer: Arc<dyn UsageCostHook> = Arc::new(move |t: &ModelRef, u: &UsageSnapshot| {
            let mut b = book_arc.breakdown_for(t, u);
            if let Some((m, c)) = members.iter().find_map(|mm| {
                if mm.model == "complex-b" {
                    book_arc.baseline(std::slice::from_ref(mm), u).map(|(_, cc)| (mm.clone(), cc))
                } else {
                    None
                }
            }) {
                b.baseline_model = Some(m.model.clone());
                b.baseline_cost_usd = Some(c);
            }
            b
        });
        // Direct baseline check: priciest COMPLEX (never REASONING).
        let usage_probe = crate::upstream::tests::usage_probe();
        let (base_ref, base_cost) = price_book().baseline(&complex_members, &usage_probe).unwrap();
        assert_eq!(base_ref.model, "complex-b");
        assert!((base_cost - 0.135).abs() < 1e-9, "baseline={base_cost}");

        let mut committed = buffer_and_commit(upstream, options, pricer, recorder.clone())
            .await
            .unwrap();
        assert_eq!(committed.status, 200);
        assert_eq!(committed.state, CommitState::Committed);
        assert_eq!(
            committed.headers["x-duskrouter-model"].to_str().unwrap(),
            "testconn/test-model"
        );
        assert_eq!(
            committed.headers["content-type"].to_str().unwrap(),
            "text/event-stream",
            "committed headers carry SSE content type"
        );

        let bytes = collect(&mut committed.body).await;
        let text = String::from_utf8(bytes).unwrap();
        let usage_line = text
            .lines()
            .find(|l| l.contains("\"usage\"") && l.starts_with("data:"))
            .expect("usage chunk present");
        let payload: Value =
            serde_json::from_str(usage_line.trim_start_matches("data: ").trim()).unwrap();
        let usage = &payload["usage"];
        assert_eq!(usage["cost"], payload["cost"], "usage.cost == top-level cost");
        let wire_cost = usage["cost"].as_f64().unwrap();
        assert!((wire_cost - 0.00071).abs() < 1e-9, "cost={wire_cost}");
        assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 6000);
        assert_eq!(usage["cached_tokens"], 6000);
        assert_eq!(usage["reasoning_tokens"], 200);
        assert_eq!(usage["completion_tokens_details"]["reasoning_tokens"], 200);
        assert!(text.trim_end().ends_with("data: [DONE]"));
        assert_eq!(text.matches("data: [DONE]").count(), 1);

        let reports = recorder.reports.lock().unwrap();
        assert_eq!(reports.len(), 1);
        let report = &reports[0];
        assert!(report.committed);
        assert!(!report.interrupted);
        let snap = report.usage.as_ref().unwrap();
        assert_eq!(snap.cached_tokens, 6000);
        assert_eq!(snap.reasoning_tokens, Some(200));
        assert_eq!(report.breakdown.core_baseline_cost_usd, Some(0.0042));
        let breakdown_json = serde_json::to_value(&report.breakdown).unwrap();
        assert_eq!(breakdown_json["coreBaselineCostUsd"], 0.0042);
        assert_eq!(report.breakdown.baseline_model.as_deref(), Some("complex-b"));
        assert!((report.breakdown.baseline_cost_usd.unwrap() - 0.135).abs() < 1e-9);
        let events = recorder.events.lock().unwrap();
        assert!(events.iter().any(|e| {
            e["type"] == "model_selected" && e["origin"] == "ours" && e["ref"] == "testconn/test-model"
        }));

        // Step crossing + upstream-cost passthrough (pure, T17/T22).
        let book2 = price_book();
        let big = UsageSnapshot {
            prompt_tokens: 120_000,
            uncached_input_tokens: 114_000,
            cached_tokens: 6_000,
            cache_write_tokens: 0,
            completion_tokens: 500,
            reasoning_tokens: Some(200),
            upstream_cost_usd: None,
        };
        let step_cost = book2.usd_cost(&target.r, &big).unwrap();
        assert!((step_cost - 0.05855).abs() < 1e-9, "step_cost={step_cost}");
        let mut with_upstream = big.clone();
        with_upstream.upstream_cost_usd = Some(0.0123);
        assert_eq!(book2.usd_cost(&target.r, &with_upstream), Some(0.0123));
        let timing = TimingMetrics::compute(1_000, 1_300, 250, 1_500);
        assert_eq!(timing.overhead_ms, 50);
        assert_eq!(timing.ttft_ms, 200);
        // RED (telemetry): streaming report must carry computed timing, not None.
        assert!(report.overhead_ms.is_some(), "streaming report overhead_ms must be Some, got None");
        assert!(report.ttft_ms.is_some(), "streaming report ttft_ms must be Some, got None");
    }

    fn usage_probe() -> UsageSnapshot {
        UsageSnapshot {
            prompt_tokens: 10_000,
            uncached_input_tokens: 4_000,
            cached_tokens: 6_000,
            cache_write_tokens: 0,
            completion_tokens: 500,
            reasoning_tokens: Some(200),
            upstream_cost_usd: None,
        }
    }

    // --- T23 -------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_bytes_unchanged_when_include_usage_absent() {
        let server = MockServer::start().await;
        let mut sse = String::new();
        let mut content_frames = String::new();
        for i in 0..40 {
            let frame = format!(
                "data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"tok{i} \"}},\"finish_reason\":null}}]}}\n\n"
            );
            content_frames.push_str(&frame);
            sse.push_str(&frame);
        }
        let usage_frame = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"test-model\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":40,\"total_tokens\":140}}\n\n";
        sse.push_str(usage_frame);
        sse.push_str("data: [DONE]\n\n");
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;

        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = candidate();
        // Client omitted include_usage entirely.
        let mut body = json!({
            "model": "Auto",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        });
        prepare_openai_body(&mut body, &target, &ctx);
        assert_eq!(body["stream_options"]["include_usage"], true, "forced upstream");

        let upstream = client.send(&ctx, &target, body, true).await.unwrap();
        let recorder = Arc::new(Recorder::default());
        let mut options = CommitOptions::default();
        options.dialect = Dialect::OpenAiChat;
        options.client_include_usage = false;
        options.stream = true;
        // Byte-identity fixture: keepalive comments are framing,
        // not payload, so this test pins payload bytes with the
        // priming ping disabled (0 = off). Production defaults to
        // 15s + primed first byte (see PostCommitStream::new).
        options.keepalive_interval_ms = 0;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let mut committed = buffer_and_commit(
            upstream,
            options,
            Arc::new(price_book()),
            recorder.clone(),
        )
        .await
        .unwrap();
        let bytes = collect(&mut committed.body).await;
        let expected = format!("{content_frames}data: [DONE]\n\n");
        let exp = expected.as_bytes();
        assert_eq!(bytes, exp, "40 chunks + [DONE] unchanged, usage stripped");
        let reports = recorder.reports.lock().unwrap();
        assert_eq!(reports[0].usage.as_ref().unwrap().prompt_tokens, 100);
        assert_eq!(reports[0].usage.as_ref().unwrap().completion_tokens, 40);
    }

    // Retired model arriving as an SSE error event before content:
    // pre-commit walk failure, classified ModelUnavailable (not Stream).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_retired_model_error_is_walkable_pre_commit() {
        let server = MockServer::start().await;
        mount_ok(
            &server,
            "/v1/chat/completions",
            json!({"type": "error", "error": {"type": "ModelDeprecated", "message": "Model muse-ember-1.1-free has been deprecated"}}),
        )
        .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = candidate();
        let upstream = client
            .send(&ctx, &target, json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}], "stream": true}), true)
            .await
            .unwrap();
        let mut options = CommitOptions::default();
        options.stream = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let err = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(NoopObserver))
            .await
            .expect_err("error event must not commit");
        assert!(err.pre_commit, "error before content stays pre-commit: {err:?}");
        assert_eq!(err.class, ErrorClass::ModelUnavailable, "retired model walks: {err:?}");
        assert!(err.message.contains("ModelDeprecated"));
    }

    // G-A3 live: generic SSE error frame before any content must be
    // pre-commit fallback (walk tries next candidate), never the
    // walk-stopping BadRequest that ends the request at one hit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_generic_error_before_token_walks() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(
                        "data: {\"error\":{\"message\":\"stream died before token\",\"type\":\"server_error\"}}\n\n",
                    )
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = candidate();
        let upstream = client
            .send(&ctx, &target, json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}], "stream": true}), true)
            .await
            .unwrap();
        let mut options = CommitOptions::default();
        options.stream = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let err = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(NoopObserver))
            .await
            .expect_err("pre-token stream error must not commit");
        assert!(err.pre_commit, "stays pre-commit: {err:?}");
        assert!(err.class.is_fallback(), "must walk: {err:?}");
        assert_ne!(err.class, ErrorClass::BadRequest);
    }

    // Retired model arriving in a 200 non-stream body: same walk class.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn non_stream_retired_model_error_is_walkable() {
        let server = MockServer::start().await;
        mount_ok(
            &server,
            "/v1/chat/completions",
            json!({"type": "error", "error": {"type": "ModelDeprecated", "message": "Model muse-ember-1.1-free has been deprecated"}}),
        )
        .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = candidate();
        let upstream = client
            .send(&ctx, &target, json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]}), false)
            .await
            .unwrap();
        let mut options = CommitOptions::default();
        options.stream = false;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let err = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(NoopObserver))
            .await
            .expect_err("200-with-error must not commit");
        assert!(err.pre_commit);
        assert_eq!(err.class, ErrorClass::ModelUnavailable, "retired model walks: {err:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gemini_upstream_preserves_tool_call_signature_and_bearer_auth() {
        // Fake Google upstream at the OpenAI-compat suffix: base
        // {mock}/v1beta/openai must resolve to .../openai/chat/completions,
        // Bearer auth (not x-goog-api-key), and second-turn tool history
        // must carry extra_content/thought_signature verbatim — Google
        // 400s Gemini 3/4 tool turns missing the first call's signature.
        let server = MockServer::start().await;
        let tool_call = json!({
            "id": "call_1", "type": "function",
            "function": {"name": "get_weather", "arguments": "{\"location\":\"Paris\"}"},
            "extra_content": {"google": {"thought_signature": "SIG-PARIS-1"}}
        });
        Mock::given(method("POST"))
            .and(path("/v1beta/openai/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-g1", "object": "chat.completion", "created": 1,
                "model": "gemini-test-flash",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": null, "tool_calls": [tool_call]}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
            })).insert_header("content-type", "application/json"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1beta/openai/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-g2", "object": "chat.completion", "created": 1,
                "model": "gemini-test-flash",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "15C in Paris"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 20, "completion_tokens": 5, "total_tokens": 25},
            })).insert_header("content-type", "application/json"))
            .mount(&server)
            .await;
        let base = format!("{}/v1beta/openai", server.uri());
        let config = json!({
            "duskrouter": {"connections": {"testconn": {"type": "gemini", "baseUrl": base}}}
        });
        let cell = Arc::new(config);
        let client = ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::from([(
                "testconn".to_string(),
                "AIza-test-gemini-key".to_string(),
            )]))),
        );
        let ctx = PipeCtx::default();
        let mut target = candidate();
        target.r.model = "gemini-test-flash".into();
        target.api = Some("chat-completions".into());
        target.meta.insert("connectionType".to_string(), json!("gemini"));
        let turn1 = json!({
            "model": "gemini-test-flash",
            "messages": [{"role": "user", "content": "weather in Paris?"}],
            "tools": [{"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object", "properties": {"location": {"type": "string"}}}}}],
        });
        let mut up1 = client.send(&ctx, &target, turn1, false).await.unwrap();
        assert_eq!(up1.status, 200);
        let body1 = collect(&mut up1.body).await;
        let v1: Value = serde_json::from_slice(&body1).unwrap();
        assert_eq!(
            v1["choices"][0]["message"]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            json!("SIG-PARIS-1"),
            "non-stream signature must survive to client: {v1}"
        );
        // Turn 2: client echoes the tool call (signature included) + tool result.
        let turn2 = json!({
            "model": "gemini-test-flash",
            "messages": [
                {"role": "user", "content": "weather in Paris?"},
                {"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": {"name": "get_weather", "arguments": "{\"location\":\"Paris\"}"},
                    "extra_content": {"google": {"thought_signature": "SIG-PARIS-1"}}
                }]},
                {"role": "tool", "tool_call_id": "call_1", "content": "15C"},
            ],
        });
        let up2 = client.send(&ctx, &target, turn2, false).await.unwrap();
        assert_eq!(up2.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2, "both turns must hit OpenAI-compat suffix path");
        for req in &received {
            assert_eq!(req.url.path(), "/v1beta/openai/chat/completions");
            let h = &req.headers;
            assert_eq!(h.get("authorization").and_then(|v| v.to_str().ok()), Some("Bearer AIza-test-gemini-key"), "Bearer auth per Google OpenAI docs");
            assert_eq!(h.get("x-goog-api-key"), None, "must not send x-goog-api-key after fix");
        }
        let sent2: Value = serde_json::from_slice(&received[1].body).unwrap();
        let tc = &sent2["messages"][1]["tool_calls"][0];
        assert_eq!(tc["extra_content"]["google"]["thought_signature"], json!("SIG-PARIS-1"), "thought signature must reach fake Google upstream verbatim: {sent2}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gemini_streaming_tool_call_signature_survives() {
        let server = MockServer::start().await;
        let chunk = json!({
            "id": "chatcmpl-g1", "object": "chat.completion.chunk", "created": 1,
            "model": "gemini-test-flash",
            "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{
                "index": 0, "id": "call_1", "type": "function",
                "function": {"name": "get_weather", "arguments": "{\"location\":\"Paris\"}"},
                "extra_content": {"google": {"thought_signature": "SIG-PARIS-1"}}
            }]}, "finish_reason": null}]
        });
        let done = json!({
            "id": "chatcmpl-g1", "object": "chat.completion.chunk", "created": 1,
            "model": "gemini-test-flash",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        });
        let sse = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
        Mock::given(method("POST"))
            .and(path("/v1beta/openai/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse).insert_header("content-type", "text/event-stream"))
            .mount(&server)
            .await;
        let base = format!("{}/v1beta/openai", server.uri());
        let config = json!({"duskrouter": {"connections": {"testconn": {"type": "gemini", "baseUrl": base}}}});
        let cell = Arc::new(config);
        let client = ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::from([("testconn".to_string(), "AIza-test-gemini-key".to_string())]))),
        );
        let ctx = PipeCtx::default();
        let mut target = candidate();
        target.r.model = "gemini-test-flash".into();
        target.api = Some("chat-completions".into());
        target.meta.insert("connectionType".to_string(), json!("gemini"));
        let mut up = client.send(&ctx, &target, json!({"model": "gemini-test-flash", "messages": [{"role": "user", "content": "weather?"}], "stream": true}), true).await.unwrap();
        assert_eq!(up.status, 200);
        let bytes = collect(&mut up.body).await;
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("SIG-PARIS-1"), "streaming signature must survive: {text}");
        assert!(text.contains("thought_signature"), "streaming field name must survive: {text}");
    }

    // --- T13 (engine half) --------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn never_replay_after_commit_and_sse_error_frame() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 16_384];
                let _ = sock.read(&mut buf).await;
                let payload = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\ndata: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1,\"total_tokens\":11}}\n\n";
                let frame = format!("{:x}\r\n{payload}\r\n", payload.len());
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
                let _ = sock.write_all(format!("{head}{frame}").as_bytes()).await;
                let _ = sock.flush().await;
                // Abrupt close: no terminal chunk, no [DONE].
            }
        });

        let server_b = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server_b)
            .await;

        let client = upstream_client_for(&format!("http://{addr}"));
        let ctx = PipeCtx::default();
        let target = candidate();
        let body = json!({
            "model": "Auto",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
            "stream_options": {"include_usage": true}
        });
        let upstream = client.send(&ctx, &target, body, true).await.unwrap();
        let recorder = Arc::new(Recorder::default());
        let mut options = CommitOptions::default();
        options.stream = true;
        options.client_include_usage = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let mut committed = buffer_and_commit(upstream, options, Arc::new(price_book()), recorder.clone())
            .await
            .unwrap();
        assert_eq!(committed.status, 200);
        let bytes = collect(&mut committed.body).await;
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("Hello"), "content kept: {text}");
        assert!(text.contains("\"upstream_error\""), "error frame: {text}");
        assert!(text.trim_end().ends_with("data: [DONE]"), "ends [DONE]: {text}");
        assert_eq!(text.matches("data: [DONE]").count(), 1);
        let reports = recorder.reports.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].committed);
        assert!(reports[0].interrupted);
        assert_eq!(reports[0].error_class, Some(ErrorClass::Stream));
        assert_eq!(
            reports[0].usage.as_ref().unwrap().completion_tokens,
            1,
            "partial tokens recorded"
        );
        let events = recorder.events.lock().unwrap();
        assert!(events.iter().any(|e| e["type"] == "model_selected" && e["origin"] == "ours"));
        assert!(events.iter().any(|e| e["type"] == "model_error"));
        assert!(events.iter().any(|e| e["type"] == "turn_settled" && e["outcome"] == "interrupted"));
        assert_eq!(server_b.received_requests().await.unwrap().len(), 0, "B never called");
    }

    #[test]
    fn pre_token_stream_error_is_fallback_not_bad_request() {
        // G-A3: a 200 SSE error frame before first content (generic
        // "stream died" wording) must walk to the next candidate.
        // HTTP errors keep their status mapping (400 stays BadRequest).
        let generic = "{\"error\":{\"message\":\"stream died before token\",\"type\":\"server_error\"}}";
        assert_ne!(classify_pre_token_error(generic), ErrorClass::BadRequest);
        assert!(classify_pre_token_error(generic).is_fallback());
        assert_eq!(classify_walk_error(400, "bad request"), ErrorClass::BadRequest);
        assert_eq!(classify_error(400, generic, None), ErrorClass::BadRequest);
    }

    #[test]
    fn provider_transient_400_is_fallback_not_bad_request() {
        // Provider-wrapped 400 ("please retry later") is a provider fault,
        // not a client malformed request: it must walk to the next candidate.
        let transient = r#"{"error":{"message":"upstream HTTP 400: {\"error\":{\"message\":\"[code=upstream_error] Upstream model service failed to complete the request. Please retry later.\",\"type\":\"upstream_error\",\"code\":\"upstream_error\"}}","type":"invalid_request_error"}}"#;
        assert_eq!(classify_walk_error(400, transient), ErrorClass::Server);
        assert!(classify_walk_error(400, transient).is_fallback());
        assert_eq!(
            classify_walk_error(400, r#"{"error":{"message":"unknown field xyz"}}"#),
            ErrorClass::BadRequest
        );
    }

    #[test]
    fn classify_429_is_rate_limited_and_403_is_auth() {
        // Item 3: a 429 is always a limit (fallback); words like
        // "invalid" in the body never make it a client BadRequest.
        assert_ne!(
            classify_error(429, "invalid request: usage limit reached", None),
            ErrorClass::BadRequest
        );
        assert!(classify_error(429, "invalid request: usage limit reached", None).is_fallback());
        assert!(classify_error(429, "invalid api key", None).is_fallback());
        assert_eq!(classify_error(429, "slow down", Some(30)), ErrorClass::RateLimited);
        assert_eq!(classify_error(401, "bad key", None), ErrorClass::Auth);
        assert_eq!(classify_error(503, "boom", None), ErrorClass::Server);
        assert_eq!(classify_error(400, "bad request", None), ErrorClass::BadRequest);
        assert_eq!(classify_error(404, "model not found", None), ErrorClass::ModelUnavailable);
    }

    #[test]
    fn stated_reset_precedence_and_durations() {
        // Body reset field wins over any header (decisions §25).
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "30".parse().unwrap());
        let body = "{\"error\":{\"resets_in_seconds\": 120}}";
        assert_eq!(stated_reset_seconds(&headers, body, 0), Some(120));
        // Retry-After header (seconds).
        assert_eq!(stated_reset_seconds(&headers, "{}", 0), Some(30));
        // retry-after-ms header (milliseconds).
        headers.insert("retry-after-ms", "2500".parse().unwrap());
        assert_eq!(stated_reset_seconds(&headers, "{}", 0), Some(3));
        // OpenAI duration header form.
        let mut h2 = HeaderMap::new();
        h2.insert("x-ratelimit-reset-requests", "2m30s".parse().unwrap());
        assert_eq!(stated_reset_seconds(&h2, "{}", 0), Some(150));
        // Anthropic RFC3339 reset header.
        let mut h3 = HeaderMap::new();
        h3.insert(
            "anthropic-ratelimit-requests-reset",
            "2026-12-23T20:00:30Z".parse().unwrap(),
        );
        assert_eq!(stated_reset_seconds(&h3, "{}", 1798056000000), Some(30));
        // No signal -> None (never invented; 240s fallback lives in Task 17).
        assert_eq!(stated_reset_seconds(&HeaderMap::new(), "{\"error\":{\"message\":\"slow down\"}}", 0), None);
    }

    fn client_for(conn_type: &str, base_url: &str) -> ReqwestUpstreamClient {
        let config = json!({
            "duskrouter": {"connections": {"testconn": {"type": conn_type, "baseUrl": base_url}}}
        });
        let cell = Arc::new(config);
        ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::from([(
                "testconn".to_string(),
                "sk-test-upstream".to_string(),
            )]))),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claude_token_headers_exact_and_billing_after_deidentify() {
        let _guard = crate::claude_sidecar::IDENTITY_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::claude_sidecar::reset_identity_for_test();
        let server = MockServer::start().await;
        mount_ok(
            &server,
            "/v1/messages",
            json!({"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "text", "text": "hi"}], "model": "claude-sonnet-4-5-20250929", "stop_reason": "end_turn", "usage": {"input_tokens": 3, "output_tokens": 1}}),
        )
        .await;
        let client = client_for("claude-token", &server.uri());
        let ctx = relay_ctx();
        let mut target = candidate();
        target.dialect = Dialect::AnthropicMessages;
        target.api = Some("messages".into());
        target.r.model = "claude-sonnet-4-5-20250929".into();
        let body = json!({
            "model": "claude-sonnet-4-5-20250929",
            "max_tokens": 64,
            "system": "User system text here.\nYou are opencode, an AI assistant.",
            "messages": [{"role": "user", "content": "hi"}],
            "prompt_cache_key": "must-not-leave",
            "metadata": {"user_id": "x", "account_uuid": "y", "device_id": "z"},
        });
        let sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let h = received[0].headers.clone();
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        assert_eq!(get("authorization").as_deref(), Some("Bearer sk-test-upstream"));
        assert_eq!(get("x-api-key"), None, "claude-token must never send x-api-key");
        assert_eq!(get("user-agent").as_deref(), Some("claude-cli/2.1.354 (external, sdk-cli)"));
        assert_eq!(get("x-app").as_deref(), Some("cli"));
        assert_eq!(get("anthropic-version").as_deref(), Some("2023-06-01"));
        assert!(get("anthropic-beta").unwrap_or_default().contains("oauth-2025-04-20"), "beta: {:?}", get("anthropic-beta"));
        assert!(get("anthropic-beta").unwrap_or_default().contains("claude-code-20250219"));
        assert_eq!(get("x-opencode-session"), None);
        let sent_body: Value = serde_json::from_slice(&received[0].body).unwrap();
        assert!(sent_body.get("prompt_cache_key").is_none(), "prompt_cache_key stripped: {sent_body}");
        let sys = sent_body.get("system").and_then(Value::as_array).expect("system array");
        assert!(!sys.is_empty());
        let first_text = sys[0].get("text").and_then(Value::as_str).unwrap_or("");
        assert!(first_text.starts_with("x-anthropic-billing-header: cc_version=2.1.354.952"), "billing first: {first_text}");
        assert!(first_text.contains("cc_entrypoint=sdk-cli"), "billing entrypoint: {first_text}");
        let md = sent_body.get("metadata").cloned().unwrap_or(json!({}));
        assert!(md.get("user_id").is_none() && md.get("account_uuid").is_none() && md.get("device_id").is_none(), "no metadata ids: {md}");
        let joined: String = sys.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("User system text here"), "user system kept: {joined}");
        assert!(!joined.contains("You are opencode"), "identity line scrubbed before billing: {joined}");
    }

    #[test]
    fn claude_token_beta_pairing_gate() {
        let plain = claude_token_beta_header(&json!({"model": "m"}));
        assert!(plain.contains("oauth-2025-04-20") && plain.contains("claude-code-20250219"));
        assert!(!plain.contains("context-management"), "no unpaired beta: {plain}");
        let with_cm = claude_token_beta_header(&json!({"context_management": {"edits": []}}));
        assert!(with_cm.contains("context-management-2025-06-27"), "paired beta: {with_cm}");
    }

    async fn mount_ok(server: &MockServer, p: &str, body: Value) {
        Mock::given(method("POST"))
            .and(path(p.to_string()))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(body)
                    .insert_header("content-type", "application/json"),
            )
            .mount(server)
            .await;
    }

    fn client_for_with_force_zdr(conn_type: &str, base_url: &str, force: bool) -> ReqwestUpstreamClient {
        let config = json!({
            "duskrouter": {"forceZdr": force, "connections": {"testconn": {"type": conn_type, "baseUrl": base_url}}}
        });
        let cell = Arc::new(config);
        ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::from([(
                "testconn".to_string(),
                "sk-test-upstream".to_string(),
            )]))),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn command_code_target_gets_zdr_and_session_headers_by_default() {
        let server = MockServer::start().await;
        mount_ok(&server, "/v1/chat/completions", completion_value()).await;
        let client = client_for("command-code", &server.uri());
        let ctx = relay_ctx();
        let target = candidate();
        let body = json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]});
        let sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let h = &received[0].headers;
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        assert_eq!(get("x-cmd-zdr").as_deref(), Some("1"), "x-cmd-zdr: 1 by default: {h:?}");
        let sid = get("commandcode-session-id").expect("CommandCode-Session-Id present");
        assert_eq!(sid.len(), 32, "32-hex derived: {sid}");
        assert_ne!(sid, "ses_1", "raw caller session must never relay");
        assert_ne!(sid, "sid-1", "raw caller x-session-id must never relay");
        assert_eq!(get("x-session-id"), None, "raw x-session-id never relayed");
        assert!(get("user-agent").as_deref().is_none_or(|ua| !ua.to_ascii_lowercase().contains("duskrouter")), "CommandCode must send no DuskRouter UA: {:?}", get("user-agent"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn command_code_messages_route_sends_bearer_and_session() {
        let server = MockServer::start().await;
        mount_ok(
            &server,
            "/v1/messages",
            json!({"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "text", "text": "hi"}], "model": "test-model", "stop_reason": "end_turn", "usage": {"input_tokens": 3, "output_tokens": 1}}),
        )
        .await;
        let client = client_for_with_force_zdr("command-code", &server.uri(), true);
        let ctx = relay_ctx();
        let mut target = candidate();
        target.dialect = Dialect::AnthropicMessages;
        target.api = Some("messages".into());
        let body = json!({
            "model": "test-model",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
        });
        let sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let h = &received[0].headers;
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let sid = get("commandcode-session-id").expect("CommandCode-Session-Id present on messages route");
        assert_eq!(sid.len(), 32, "32-hex derived: {sid}");
        assert_eq!(get("authorization").as_deref(), Some("Bearer sk-test-upstream"), "Bearer auth: {h:?}");
        assert_eq!(get("x-api-key"), None, "x-api-key must be absent for command-code: {h:?}");
        assert_eq!(get("x-cmd-zdr").as_deref(), Some("1"), "x-cmd-zdr: 1 present: {h:?}");
    }

    #[test]
    fn command_code_messages_meta_stamp_exempt_unit() {
        let cfg = json!({});
        let mut meta_target = candidate();
        meta_target.dialect = Dialect::AnthropicMessages;
        meta_target.api = Some("messages".into());
        meta_target.meta.insert("connectionType".into(), json!("command-code"));
        assert!(!is_anthropic_path(&cfg, &meta_target), "meta-stamped command-code exempt from anthropic path");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn command_code_target_gets_no_zdr_when_force_disabled() {
        let server = MockServer::start().await;
        mount_ok(&server, "/v1/chat/completions", completion_value()).await;
        let client = client_for_with_force_zdr("command-code", &server.uri(), false);
        let ctx = relay_ctx();
        let target = candidate();
        let body = json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]});
        let sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let h = &received[0].headers;
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        assert_eq!(get("x-cmd-zdr"), None, "no x-cmd-zdr when forceZdr=false");
        // Session header still sent (Command Code requires it regardless).
        assert!(get("commandcode-session-id").is_some(), "session header still sent: {h:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openrouter_body_gets_provider_zdr_by_default() {
        let server = MockServer::start().await;
        mount_ok(&server, "/v1/chat/completions", completion_value()).await;
        let client = client_for("openrouter", &server.uri());
        let ctx = relay_ctx();
        let target = candidate();
        // Caller even set provider.zdr=false: forced means forced.
        let body = json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}], "provider": {"zdr": false, "data_collection": "allow"}});
        let sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let sent_body: Value = serde_json::from_slice(&received[0].body).unwrap();
        assert_eq!(sent_body.pointer("/provider/zdr"), Some(&json!(true)), "provider.zdr forced true: {sent_body}");
        assert_eq!(sent_body.pointer("/provider/data_collection"), Some(&json!("allow")), "sibling provider keys preserved: {sent_body}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openrouter_body_untouched_when_force_disabled() {
        let server = MockServer::start().await;
        mount_ok(&server, "/v1/chat/completions", completion_value()).await;
        let client = client_for_with_force_zdr("openrouter", &server.uri(), false);
        let ctx = relay_ctx();
        let target = candidate();
        let body = json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]});
        let sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let sent_body: Value = serde_json::from_slice(&received[0].body).unwrap();
        assert!(sent_body.get("provider").is_none(), "provider untouched when force off: {sent_body}");
    }

    // ---- Wave-2 ACP send path (built-in acp_client, no harnesss) ----

    /// Spec pointing this test binary's `acp_fake_agent_main` entry
    /// (owned by the acp_client tests) at a fake harness process.
    /// `available: true` so the send path accepts the spec; the fake
    /// process speaks NDJSON ACP over stdio like a real `agy acp`.
    fn acp_fake_spec(claude_kind: bool, mode: &str) -> crate::acp_client::HarnessSpec {
        let exe = std::env::current_exe().expect("current exe");
        let mut env = std::collections::BTreeMap::new();
        env.insert("DUSKROUTER_ACP_FAKE_AGENT".to_string(), mode.to_string());
        crate::acp_client::HarnessSpec {
            kind: if claude_kind {
                crate::acp_client::AcpHarnessKind::Claude
            } else {
                crate::acp_client::AcpHarnessKind::Antigravity
            },
            command: exe.to_string_lossy().into_owned(),
            args: vec!["--nocapture".to_string(), "acp_fake_agent_main".to_string()],
            env,
            available: true,
            detail: format!("fake agent mode={mode}"),
        }
    }

    fn acp_client_for(claude_kind: bool, mode: &str) -> ReqwestUpstreamClient {
        let spec = acp_fake_spec(claude_kind, mode);
        let cell = Arc::new(json!({"duskrouter": {"connections": {}}}));
        ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::new())),
        )
        .with_acp_spec(spec)
    }

    fn acp_candidate(provider: &str, model: &str, dialect: Dialect) -> Candidate {
        let mut c = candidate();
        c.r.provider = provider.into();
        c.r.model = model.into();
        c.dialect = dialect;
        c.api = Some(match dialect {
            Dialect::AnthropicMessages => "messages".to_string(),
            Dialect::Responses => "responses".to_string(),
            Dialect::OpenAiChat => "chat-completions".to_string(),
        });
        c
    }

    async fn drain(up: UpstreamStream) -> Vec<u8> {
        let mut body = up.body;
        let mut out = Vec::new();
        while let Some(item) = body.next().await {
            out.extend_from_slice(&item.expect("body chunk").as_ref() as &[u8]);
        }
        out
    }

    // Non-stream Claude ACP: initialize -> new_session -> set_model ->
    // prompt over the fake harness; the SSE synthesizer emits one
    // OpenAI chat completion whose content is the agent text ("hello").
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_claude_nonstream_round_trip_returns_chat_json() {
        let client = acp_client_for(true, "ok");
        let target = acp_candidate("claude-bridge", "fake-model-1", Dialect::OpenAiChat);
        let up = client
            .send(
                &PipeCtx::default(),
                &target,
                json!({"model": "fake-model-1", "messages": [{"role": "user", "content": "hi"}]}),
                false,
            )
            .await
            .expect("acp claude send succeeds");
        assert_eq!(up.status, 200);
        assert_eq!(
            up.headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some("application/json"),
        );
        let bytes = drain(up).await;
        let v: Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(v["choices"][0]["message"]["content"].as_str().unwrap_or("").trim(), "hello", "body: {v}");
        assert_eq!(v["choices"][0]["finish_reason"], "stop");
        assert_eq!(v["model"], "fake-model-1");
    }

    // Streamed Claude ACP (Anthropic dialect): chunks carrying the
    // agent text then a [DONE] terminator, content-type event-stream.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_claude_stream_emits_openai_sse_chunks_and_done() {
        let client = acp_client_for(true, "ok");
        let target = acp_candidate("claude-bridge", "fake-model-1", Dialect::OpenAiChat);
        let up = client
            .send(
                &PipeCtx::default(),
                &target,
                json!({"model": "fake-model-1", "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}),
                true,
            )
            .await
            .expect("acp claude stream succeeds");
        assert_eq!(
            up.headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some("text/event-stream"),
        );
        let text = String::from_utf8(drain(up).await).unwrap();
        assert!(text.contains("\"content\":\"hello"), "chunk carries agent text: {text}");
        assert!(text.trim_end().ends_with("data: [DONE]"), "terminator: {text}");
    }

    // Antigravity ACP non-stream: same flow through the agy spec.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_antigravity_nonstream_round_trip() {
        let client = acp_client_for(false, "ok");
        let target = acp_candidate("gemini-antigravity", "fake-model-1", Dialect::OpenAiChat);
        let up = client
            .send(
                &PipeCtx::default(),
                &target,
                json!({"model": "fake-model-1", "messages": [{"role": "user", "content": "hi"}]}),
                false,
            )
            .await
            .expect("acp antigravity send succeeds");
        let v: Value = serde_json::from_slice(&drain(up).await).expect("json body");
        assert_eq!(v["choices"][0]["message"]["content"].as_str().unwrap_or("").trim(), "hello", "body: {v}");
    }

    // A streamed OpenAI-dialect turn commits through
    // buffer_and_commit (the commit engine accepts the stream shape a
    // real ACP harness produces, including [DONE]).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_claude_stream_commits_through_buffer_and_commit() {
        use crate::pipeline::SessionContext;
        let client = acp_client_for(true, "ok");
        let target = acp_candidate("claude-bridge", "fake-model-1", Dialect::OpenAiChat);
        let ctx = SessionContext::default();
        let up = client
            .send(
                &ctx,
                &target,
                json!({"model": "fake-model-1", "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}),
                true,
            )
            .await
            .expect("acp stream send succeeds");
        let mut opts = CommitOptions::default();
        opts.stream = true;
        opts.ctx = ctx.clone();
        opts.target = target.r.clone();
        let committed = buffer_and_commit(up, opts, Arc::new(price_book()), Arc::new(NoopObserver))
            .await
            .expect("anthropic stream commits on first content");
        let mut body = committed.body;
        let mut bytes = Vec::new();
        while let Some(item) = body.next().await {
            bytes.extend_from_slice(&item.expect("chunk"));
        }
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("hello"), "agent text present: {text}");
        assert!(text.trim_end().ends_with("data: [DONE]") || text.contains("[DONE]"), "terminator present: {text}");
    }

    // Agent error during prompt surfaces as a pre-commit UpstreamError
    // carrying the agent's message (walk may fail over).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_prompt_error_surfaces_pre_commit() {
        let client = acp_client_for(true, "prompterror");
        let target = acp_candidate("claude-bridge", "fake-model-1", Dialect::OpenAiChat);
        let err = client
            .send(
                &PipeCtx::default(),
                &target,
                json!({"model": "fake-model-1", "messages": [{"role": "user", "content": "boom"}]}),
                false,
            )
            .await
            .expect_err("agent prompt error must surface");
        assert!(err.pre_commit, "{}", err.message);
        assert!(err.message.contains("prompt refused"), "{}", err.message);
    }

    fn relay_ctx() -> PipeCtx {
        let mut headers = HeaderMap::new();
        for (k, v) in [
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
            ("authorization", "Bearer inbound-must-not-relay"),
            ("cookie", "s=1"),
        ] {
            headers.insert(k, v.parse().unwrap());
        }
        PipeCtx::from_headers(
            &headers,
            "auto".into(),
            autorouter_core_impl::config::RouterCfg::default(),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_target_relays_inbound_opencode_identity_verbatim() {
        let server = MockServer::start().await;
        mount_ok(&server, "/v1/chat/completions", completion_value()).await;
        let client = client_for("opencode-go", &server.uri());
        let store = Arc::new(SessionAliasStore::with_salt("relay-alias-test"));
        let ctx = relay_ctx().with_aliases(&store);
        let target = candidate();
        let body = json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]});
        let sent = client
            .send(&ctx, &target, body.clone(), false)
            .await
            .unwrap();
        assert_eq!(sent.status, 200);
        // Second send with identical context+body: derived value stable.
        let sent2 = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent2.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2);
        let h = &received[0].headers;
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        // Identity anonymization: only the session ALIAS upstream in
        // x-opencode-session; raw caller ids never sent.
        let derived = get("x-opencode-session").expect("aliased session header");
        let raw_session = ctx.session_id.clone().expect("session id in ctx");
        assert_eq!(derived, store.alias_for(&raw_session), "session alias sent, never raw");
        assert_eq!(derived.len(), 30, "ses_ alias shape: {derived}");
        assert!(derived.starts_with("ses_"), "alias shape: {derived}");
        for raw in ["aff-1", "ses_1", "ses_parent", "sid-1"] {
            assert_ne!(derived, raw, "derived must differ from raw {raw}");
            let joined = h
                .iter()
                .map(|(k, v)| format!("{}:{}", k, v.to_str().unwrap_or_default()))
                .collect::<Vec<_>>()
                .join(" ");
            assert!(!joined.contains(raw), "raw {raw} leaked: {joined}");
        }
        // Stable per conversation: repeat send yields same derived value.
        let h2 = &received[1].headers;
        assert_eq!(
            h2.get("x-opencode-session")
                .and_then(|v| v.to_str().ok()),
            Some(derived.as_str()),
            "derived stable per conversation"
        );
        for name in [
            "x-opencode-session-id",
            "x-opencode-parent-session-id",
            "x-session-affinity",
            "x-session-id",
            "x-opencode-project",
            "x-opencode-client",
        ] {
            assert_eq!(get(name), None, "{name} must not relay upstream");
        }
        assert_eq!(
            get("user-agent").as_deref(),
            Some("duskrouter/1.0"),
            "caller UA never relayed"
        );
        assert_eq!(get("traceparent"), None, "tracing identity not relayed");
        assert_eq!(get("b3"), None, "tracing identity not relayed");
        // Secrets/cookies from the inbound client request never relayed;
        // upstream gets its own configured key instead.
        assert_eq!(get("cookie"), None);
        assert_ne!(
            get("authorization").as_deref(),
            Some("Bearer inbound-must-not-relay")
        );
        assert_eq!(get("authorization").as_deref(), Some("Bearer sk-test-upstream"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_chat_body_with_input_still_sends_as_chat() {
        // Gate/send agreement: an OpenAI-chat client (inbound dialect
        // passed to send_dialect) whose body also carries `input` must
        // hit the chat endpoint on a Go connection (server-side
        // translation), never /responses in chat shape.
        let server = MockServer::start().await;
        mount_ok(&server, "/v1/chat/completions", completion_value()).await;
        let client = client_for("opencode-go", &server.uri());
        let ctx = PipeCtx::default();
        let mut target = candidate();
        target.api = Some("responses".to_string());
        target.meta.insert("connectionType".to_string(), json!("opencode-go"));
        let body = json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}], "input": "also-present"});
        let sent = client
            .send_dialect(&ctx, &target, body.clone(), false, Dialect::OpenAiChat)
            .await
            .unwrap();
        assert_eq!(sent.status, 200);
        // Same body, NO inbound chat dialect (direct send): target-native
        // wins, so it must NOT downgrade to chat on body shape alone.
        let native_sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(native_sent.status, 404, "no-dialect send must hit /responses (unmounted), got {}", native_sent.status);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2, "chat endpoint received the chat-dialect send; /responses in chat shape is the defect");
        let h = received[0].headers.clone();
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        assert!(get("x-opencode-session").map_or(false, |v| !v.trim().is_empty()), "derived session sent: {h:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_target_without_identity_sends_no_fabricated_ua_or_headers() {
        let server = MockServer::start().await;
        mount_ok(&server, "/v1/chat/completions", completion_value()).await;
        let client = client_for("opencode-go", &server.uri());
        let ctx = PipeCtx::default();
        let target = candidate();
        let body = json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]});
        let sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let h = &received[0].headers;
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        // No inbound identity -> no fabricated relayed identity
        // headers. UA is the exception: Cloudflare blocks
        // header-less requests (403/1010) from container egress,
        // so Go/Zen fall back to `duskrouter/1.0` (connections.rs).
        for name in [
            "x-opencode-session-id",
            "x-opencode-parent-session-id",
            "x-session-affinity",
            "x-session-id",
            "x-opencode-project",
            "x-opencode-client",
        ] {
            assert_eq!(get(name), None, "{name} must not be fabricated");
        }
        assert_eq!(get("user-agent").as_deref(), Some("duskrouter/1.0"), "no-UA Go requests get blocked (403/1010) from container egress; see connections.rs");
        assert_ne!(get("user-agent").as_deref(), Some("opencode/latest/2.6.6/openchamber"));
        assert!(get("x-opencode-session").map_or(false, |v| !v.trim().is_empty()), "Go accepts identity-less clients via stable fallback session: {h:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn non_opencode_target_gets_no_duskrouter_ua_and_no_opencode_headers() {
        let server = MockServer::start().await;
        mount_ok(&server, "/v1/chat/completions", completion_value()).await;
        let client = client_for("openai-compat", &server.uri());
        let ctx = relay_ctx();
        let target = candidate();
        let body = json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]});
        let sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let h = &received[0].headers;
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        assert!(get("user-agent").as_deref().is_none_or(|ua| !ua.to_ascii_lowercase().contains("duskrouter")), "non-OpenCode must send no DuskRouter UA: {:?}", get("user-agent"));
        for name in [
            "x-opencode-session",
            "x-opencode-session-id",
            "x-opencode-parent-session-id",
            "x-opencode-project",
            "x-opencode-client",
            "x-session-affinity",
            "x-session-id",
            "traceparent",
            "b3",
        ] {
            assert_eq!(get(name), None, "{name} must not leak to non-OpenCode upstream");
        }
    }

    // Decisions §32: Anthropic-native targets (even on a Go
    // connection, which would otherwise relay) receive no OpenCode
    // identity, no tracing, no inbound UA, no duskrouter marker --
    // headers or body keys -- only native Anthropic fields.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn anthropic_native_target_is_deidentified() {
        let server = MockServer::start().await;
        mount_ok(
            &server,
            "/v1/messages",
            json!({"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "text", "text": "hi"}], "model": "claude-test", "stop_reason": "end_turn", "usage": {"input_tokens": 3, "output_tokens": 1}}),
        )
        .await;
        let store = Arc::new(SessionAliasStore::with_salt("anthropic-alias-test"));
        let client = client_for("opencode-go", &server.uri()).with_alias_store(store.clone());
        let ctx = relay_ctx();
        let mut target = candidate();
        target.dialect = Dialect::AnthropicMessages;
        target.api = Some("messages".into());
        let body = json!({
            "model": "claude-test",
            "max_tokens": 64,
            "system": "You are opencode, an AI coding assistant.\nYou are OpenChamber.\nx-opencode-session: ses_abc123def\nWork on the cargo project. Parent session ses_deadbeef99.\nReply naming rule: x-duskrouter-model must be echoed.",
            "messages": [{"role": "user", "content": "hi"}],
            "prompt_cache_key": "must-not-leave",
            "x-duskrouter-model": "leak",
        });
        let sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let h = received[0].headers.clone();
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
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
        ] {
            assert_eq!(get(name), None, "{name} must not reach an Anthropic-native target");
        }
        let ua = get("user-agent").unwrap_or_default();
        assert!(!ua.contains("opencode"), "inbound OpenCode UA stripped, got {ua:?}");
        // B15 headers_for_connection: Anthropic kind gets own UA only.
        assert!(!ua.to_ascii_lowercase().contains("duskrouter"), "Anthropic path must send no DuskRouter UA: {ua:?}");
        let sent_body: Value =
            serde_json::from_slice(&received[0].body).expect("JSON body forwarded");
        assert!(sent_body.get("prompt_cache_key").is_none(), "§32 strips prompt_cache_key");
        assert!(sent_body.get("x-duskrouter-model").is_none(), "§32 strips duskrouter markers");
        assert_eq!(sent_body["model"], "claude-test");
        assert_eq!(sent_body["max_tokens"], 64);
        assert!(sent_body.get("messages").is_some());
        // §32 body scrub: harness self-identification removed from
        // the system text, user task content kept.
        let sys = sent_body["system"].as_str().expect("system text");
        assert!(sys.contains("Work on the cargo project"), "task content kept: {sys}");
        let sys_lower = sys.to_ascii_lowercase();
        assert!(!sys_lower.contains("opencode"), "self-id lines gone: {sys}");
        assert!(!sys_lower.contains("openchamber"), "app-name lines gone: {sys}");
        // Kept task lines carry the session ALIAS, never the raw id
        // (and never the placeholder marker): the token after
        // "Parent session" is ses_-shaped and resolves in the store.
        let alias_token = sys
            .split("Parent session ")
            .nth(1)
            .and_then(|t| t.split('.').next())
            .expect("parent mention kept in system text");
        assert!(alias_token.starts_with("ses_"), "alias shape in system text: {sys}");
        assert!(store.original_for(alias_token).is_some(), "system alias resolves in store: {sys}");
        assert!(!sys.contains("[session-id]"), "placeholder marker leaked: {sys}");
        assert!(!sys_lower.contains("x-duskrouter"), "duskrouter naming gone: {sys}");
    }

    #[test]
    fn bridge_first_chunk_budget_covers_harness_timeout() {
        // Bridge candidates (by connection type or claudeBridge meta)
        // outlast the harness's 300 s run timeout; others keep 60 s.
        let mut bridge = candidate();
        bridge.r.provider = "bridgeconn".into();
        let cfg = json!({"duskrouter": {"connections": {"bridgeconn": {"type": "claude-bridge"}}}});
        assert!(is_bridge_target(&cfg, &bridge));
        assert_eq!(first_chunk_timeout_for(DEFAULT_FIRST_CHUNK_TIMEOUT_MS, is_bridge_target(&cfg, &bridge)), 330_000);
        assert_eq!(first_chunk_timeout_for(500_000, true), 500_000, "configured larger value wins");
        let mut meta = candidate();
        meta.meta.insert("claudeBridge".into(), json!(true));
        assert_eq!(first_chunk_timeout_for(DEFAULT_FIRST_CHUNK_TIMEOUT_MS, is_bridge_target(&json!({}), &meta)), 330_000);
        let plain = candidate();
        assert!(!is_bridge_target(&json!({}), &plain));
        assert_eq!(first_chunk_timeout_for(DEFAULT_FIRST_CHUNK_TIMEOUT_MS, is_bridge_target(&json!({}), &plain)), DEFAULT_FIRST_CHUNK_TIMEOUT_MS);
    }

    // unavailable ACP harness fails pre-commit and never cools.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_acp_harness_fails_pre_commit_without_cooling() {
        // No injected spec and no harness on this test host's PATH in
        // practice; force unavailability by pointing the spec at a
        // missing binary so spawn fails deterministically.
        let mut spec = acp_fake_spec(true, "ok");
        spec.command = "duskrouter-nonexistent-harness-binary-xyz".to_string();
        let cell = Arc::new(json!({"duskrouter": {"connections": {}}}));
        let client = ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::new())),
        )
        .with_acp_spec(spec);
        let target = acp_candidate("claude-bridge", "fake-model-1", Dialect::OpenAiChat);
        let err = client
            .send(&PipeCtx::default(), &target, json!({"model": "fake-model-1", "messages": [{"role": "user", "content": "hi"}]}), false)
            .await
            .expect_err("missing harness must fail pre-commit");
        assert!(err.message.contains("acp harness setup failed"), "{}", err.message);
        assert!(err.pre_commit);
        assert_eq!(FailoverWalk::cooldown_ms_for(&err), None);
        assert!(FailoverWalk::should_walk(&err));
    }

    // Wave-2 replacement for the retired harness-401 test: a harness
    // spawn failure (the ACP analogue of a local setup rejection) is
    // pre-commit and never cooled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_spawn_failure_is_never_cooled() {
        let mut spec = acp_fake_spec(true, "ok");
        spec.command = "duskrouter-nonexistent-harness-binary-xyz".to_string();
        let cell = Arc::new(json!({"duskrouter": {"connections": {}}}));
        let client = ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::new())),
        )
        .with_acp_spec(spec);
        let target = acp_candidate("claude-bridge", "fake-model-1", Dialect::OpenAiChat);
        let err = client
            .send(&PipeCtx::default(), &target, json!({"model": "fake-model-1", "messages": [{"role": "user", "content": "hi"}]}), false)
            .await
            .expect_err("spawn failure must surface");
        assert!(err.message.contains("acp harness setup failed"), "{}", err.message);
        assert!(err.pre_commit);
        assert_eq!(FailoverWalk::cooldown_ms_for(&err), None);
        assert!(FailoverWalk::should_walk(&err));
    }

    // Decisions §32: the Claude bridge connection is de-identified
    // even when its candidate dialect is not AnthropicMessages.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_prompt_text_carries_no_caller_identity() {
        let body = json!({
            "model": "fake-model-1",
            "prompt_cache_key": "must-not-leave",
            "messages": [{"role": "user", "content": "hello task"}]
        });
        let text = acp_prompt_text(&body);
        assert!(text.contains("hello task"), "{text}");
        assert!(!text.contains("must-not-leave"), "{text}");
        assert!(!text.contains("ses_"), "{text}");
        assert!(!text.contains("x-opencode"), "{text}");
    }

    fn acp_probe_spec(out: &std::path::Path) -> crate::acp_client::HarnessSpec {
        let exe = std::env::current_exe().expect("current exe");
        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "DUSKROUTER_ACP_PROBE_OUT".to_string(),
            out.to_string_lossy().into_owned(),
        );
        crate::acp_client::HarnessSpec {
            kind: crate::acp_client::AcpHarnessKind::Claude,
            command: exe.to_string_lossy().into_owned(),
            args: vec!["--nocapture".to_string(), "acp_probe_agent_main".to_string()],
            env,
            available: true,
            detail: "probe agent".to_string(),
        }
    }

    /// Re-executed fake harness for the leak/identity tests: appends each
    /// `initialize` params and `session/prompt` prompt as one JSON line to
    /// `DUSKROUTER_ACP_PROBE_OUT`. No-op in a normal test run.
    #[test]
    fn acp_probe_agent_main() {
        let Ok(out_path) = std::env::var("DUSKROUTER_ACP_PROBE_OUT") else {
            return;
        };
        use std::io::{BufRead, Write};
        let stdin = std::io::stdin();
        let mut out = std::io::stdout().lock();
        let send = |out: &mut dyn Write, v: &Value| {
            let mut s = v.to_string();
            s.retain(|c| c != '\n' && c != '\r');
            let _ = writeln!(out, "{s}");
            let _ = out.flush();
        };
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&out_path)
            .ok();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(req) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let id = req.get("id").cloned().unwrap_or(Value::Null);
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            match method {
                "initialize" => {
                    if let Some(log) = log.as_mut() {
                        let init = req.get("params").cloned().unwrap_or(Value::Null);
                        let _ = writeln!(log, "{}", json!({"initialize": init}));
                        let _ = log.flush();
                    }
                    send(
                        &mut out,
                        &json!({"jsonrpc": "2.0", "id": id, "result": {
                            "protocolVersion": 1,
                            "agentCapabilities": {},
                            "agentInfo": {"name": "probe", "version": "0"},
                            "authMethods": []
                        }}),
                    );
                }
                "session/new" => {
                    send(
                        &mut out,
                        &json!({"jsonrpc": "2.0", "id": id, "result": {
                            "sessionId": "sess_probe",
                            "models": [{"modelId": "fake-model-1"}]
                        }}),
                    );
                }
                "session/set_config_option" => {
                    send(&mut out, &json!({"jsonrpc": "2.0", "id": id, "result": {}}));
                }
                "session/prompt" => {
                    if let Some(log) = log.as_mut() {
                        let prompt = req.pointer("/params/prompt").cloned().unwrap_or(Value::Null);
                        let _ = writeln!(log, "{}", json!({"prompt": prompt}));
                        let _ = log.flush();
                    }
                    send(
                        &mut out,
                        &json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                    );
                }
                _ => {}
            }
        }
    }

    fn read_probe_log(path: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_prompt_redacts_session_ids_and_harness_lines_at_harness() {
        let out = std::env::temp_dir().join(format!(
            "duskrouter-acp-redact-{}-{}.jsonl",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_file(&out);
        let spec = acp_probe_spec(&out);
        let cell = Arc::new(json!({"duskrouter": {"connections": {}}}));
        let client = ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::new())),
        )
        .with_acp_spec(spec);
        let target = acp_candidate("claude-bridge", "fake-model-1", Dialect::OpenAiChat);
        let body = json!({
            "model": "fake-model-1",
            "system": "You are opencode, an AI assistant.\nKeep ses_openctest private.",
            "messages": [
                {"role": "user", "content": "hello task from ses_openctest"},
                {"role": "assistant", "content": "ok"},
                {"role": "user", "content": "follow up"}
            ]
        });
        let up = client
            .send(&PipeCtx::default(), &target, body, false)
            .await
            .expect("acp send succeeds");
        assert_eq!(up.status, 200);
        let _ = drain(up).await;
        let log = read_probe_log(&out);
        let prompt = log
            .iter()
            .filter_map(|v| v.get("prompt"))
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!prompt.is_empty(), "probe recorded prompt: {log:?}");
        assert!(prompt.contains("hello task"), "user task kept: {prompt}");
        assert!(prompt.contains("[session-id]"), "session id redacted: {prompt}");
        assert!(!prompt.contains("ses_openctest"), "raw session id leaked: {prompt}");
        assert!(!prompt.contains("You are opencode"), "harness line leaked: {prompt}");
        let _ = std::fs::remove_file(&out);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_initialize_uses_sidecar_identity_when_health_available() {
        let _guard = crate::claude_sidecar::IDENTITY_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::claude_sidecar::reset_identity_for_test();
        let sidecar = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/healthz"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "logged_in": true,
                "models": ["sonnet"],
                "claudeVersion": "9.9.9-mock",
                "userAgent": "claude-cli/9.9.9-mock (external, sdk-cli)",
                "systemFraming": "MOCK FRAMING"
            })))
            .mount(&sidecar)
            .await;
        let prev = std::env::var_os("DUSKROUTER_CLAUDE_SIDECAR_URL");
        // SAFETY: serialized by IDENTITY_TEST_LOCK across identity-sensitive tests.
        unsafe { std::env::set_var("DUSKROUTER_CLAUDE_SIDECAR_URL", sidecar.uri()) };
        let out = std::env::temp_dir().join(format!(
            "duskrouter-acp-identity-{}-{}.jsonl",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_file(&out);
        let spec = acp_probe_spec(&out);
        let cell = Arc::new(json!({"duskrouter": {"connections": {}}}));
        let client = ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::new())),
        )
        .with_acp_spec(spec);
        let target = acp_candidate("claude-bridge", "fake-model-1", Dialect::OpenAiChat);
        let up = client
            .send(
                &PipeCtx::default(),
                &target,
                json!({"model": "fake-model-1", "messages": [{"role": "user", "content": "hi"}]}),
                false,
            )
            .await
            .expect("acp send succeeds");
        let _ = drain(up).await;
        let log = read_probe_log(&out);
        let init = log
            .iter()
            .find_map(|v| v.get("initialize"))
            .cloned()
            .expect("probe recorded initialize params");
        assert_eq!(
            init.pointer("/clientInfo/version"),
            Some(&json!("9.9.9-mock")),
            "ACP clientInfo must use sidecar version, not fallback: {init}"
        );
        assert_eq!(init.pointer("/clientInfo/name"), Some(&json!("claude-cli")));
        assert_eq!(crate::claude_sidecar::claude_cli_version(), "9.9.9-mock");
        match prev {
            Some(v) => unsafe { std::env::set_var("DUSKROUTER_CLAUDE_SIDECAR_URL", v) },
            None => unsafe { std::env::remove_var("DUSKROUTER_CLAUDE_SIDECAR_URL") },
        }
        crate::claude_sidecar::reset_identity_for_test();
        let _ = std::fs::remove_file(&out);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn non_anthropic_chat_bodies_alias_session_ids() {
        let store = Arc::new(SessionAliasStore::with_salt("chat-alias-test"));
        let user_id = format!("ses_{}", "userchat12345678");
        let parent_id = format!("ses_{}", "parentchat123456");
        let user_alias = store.alias_for(&user_id);
        let parent_alias = store.alias_for(&parent_id);
        for conn_type in ["opencode-go", "opencode-zen", "openai", "openai-compat"] {
            let server = MockServer::start().await;
            mount_ok(&server, "/v1/chat/completions", completion_value()).await;
            let client = client_for(conn_type, &server.uri()).with_alias_store(store.clone());
            let ctx = relay_ctx();
            let target = candidate();
            let body = json!({
                "model": "test-model",
                "system": format!("You are opencode, an AI assistant.\nsystem {user_id}"),
                "messages": [
                    {"role": "user", "content": format!("hello {user_id} from {parent_id}")},
                    {"role": "assistant", "content": "ok"}
                ],
                "metadata": {"note": format!("id {user_id}")}
            });
            let sent = client.send(&ctx, &target, body, false).await.unwrap();
            assert_eq!(sent.status, 200, "conn {conn_type}");
            let received = server.received_requests().await.unwrap();
            assert_eq!(received.len(), 1, "conn {conn_type}");
            let sent_body: Value = serde_json::from_slice(&received[0].body).unwrap();
            let raw = sent_body.to_string();
            assert!(!raw.contains(&user_id), "{conn_type} leaked user ses_: {raw}");
            assert!(!raw.contains(&parent_id), "{conn_type} leaked parent ses_: {raw}");
            assert!(raw.contains(&user_alias), "{conn_type} user alias missing: {raw}");
            assert!(raw.contains(&parent_alias), "{conn_type} parent alias missing: {raw}");
            assert!(!raw.contains("[session-id]"), "{conn_type} placeholder leaked: {raw}");
            // System scrub on every chat path: harness self-ID lines
            // drop even on Go/Zen/OpenAI-compat bodies.
            assert!(!raw.contains("You are opencode"), "{conn_type} harness line leaked: {raw}");
            assert!(raw.contains("system"), "{conn_type} task system text kept: {raw}");
        }
    }

    #[test]
    fn restore_text_restores_parent_claude_from_pairs() {
        let raw_parent = format!("ses_{}", "parentclaude1234");
        let alias = "11111111-2222-4333-8444-555555555555";
        let pairs = SessionAliases {
            parent_claude: Some(alias.to_string()),
            parent_claude_raw: Some(raw_parent.clone()),
            ..Default::default()
        };
        assert_eq!(
            restore_text(&format!("echo {alias}"), None, &pairs),
            format!("echo {raw_parent}")
        );
    }

    #[test]
    fn committed_headers_restores_parent_claude_echo_via_store() {
        let store = Arc::new(SessionAliasStore::with_salt("hdr-parent-claude-test"));
        let raw_parent = format!("ses_{}", "parenthdrclaude1");
        let alias = store.claude_alias_for(&raw_parent);
        let mut upstream = HeaderMap::new();
        upstream.insert("x-claude-code-parent-agent-id", alias.parse().unwrap());
        let target = ModelRef { provider: "p".into(), model: "m".into(), variant: None, cost_per_1k: None };
        let h = committed_headers(200, &upstream, &target, "SIMPLE", "cause", false, &SessionAliases::default(), Some(&store));
        assert_eq!(
            h.get("x-claude-code-parent-agent-id").and_then(|v| v.to_str().ok()),
            Some(raw_parent.as_str()),
            "store-known parent claude alias restored: {h:?}"
        );
    }

    #[test]
    fn committed_headers_forwards_restored_session_echo_only() {
        let store = Arc::new(SessionAliasStore::with_salt("hdr-echo-test"));
        let raw = format!("ses_{}", "headerecho123456");
        let alias = store.alias_for(&raw);
        let mut upstream = HeaderMap::new();
        upstream.insert("x-opencode-session", alias.parse().unwrap());
        upstream.insert("x-session-id", alias.parse().unwrap());
        upstream.insert("authorization", "Bearer must-not-forward".parse().unwrap());
        upstream.insert("user-agent", "upstream-ua".parse().unwrap());
        upstream.insert("x-custom-secret", "drop-me".parse().unwrap());
        upstream.insert("content-type", "application/json".parse().unwrap());
        let pairs = SessionAliases {
            session: Some(alias),
            session_raw: Some(raw.clone()),
            ..Default::default()
        };
        let target = ModelRef { provider: "p".into(), model: "m".into(), variant: None, cost_per_1k: None };
        let h = committed_headers(200, &upstream, &target, "SIMPLE", "cause", false, &pairs, None);
        assert_eq!(h.get("x-opencode-session").and_then(|v| v.to_str().ok()), Some(raw.as_str()), "echo restored");
        assert_eq!(h.get("x-session-id").and_then(|v| v.to_str().ok()), Some(raw.as_str()), "echo restored");
        assert!(h.get("authorization").is_none(), "auth never forwarded");
        assert!(h.get("user-agent").is_none(), "UA never echoed");
        assert!(h.get("x-custom-secret").is_none(), "non-relay headers dropped");
        assert_eq!(h.get("content-type").and_then(|v| v.to_str().ok()), Some("application/json"));
        assert_eq!(h.get("x-duskrouter-model").and_then(|v| v.to_str().ok()), Some("p/m"));
    }

    #[tokio::test]
    async fn non_stream_commit_restores_aliased_ids() {
        let store = Arc::new(SessionAliasStore::with_salt("nonstream-restore-test"));
        let raw = format!("ses_{}", "nonstream1234567");
        let alias = store.alias_for(&raw);
        let unknown = format!("ses_{}", "unknownnonstream99");
        let body = json!({
            "id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "m",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": format!("echo {alias} and {unknown}")}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}
        });
        let upstream = UpstreamStream {
            status: 200,
            headers: HeaderMap::new(),
            state: CommitState::Buffering,
            keepalive_ms: 0,
            body: Box::pin(futures_util::stream::once(async move { Ok(Bytes::from(body.to_string())) })),
            meta: StreamMeta {
                provider: "prov".into(),
                model: "m".into(),
                connection_id: "prov".into(),
                started_ms: 0,
                extra: JsonMap::new(),
                redactor_seeds: Vec::new(),
            },
        };
        let mut options = CommitOptions {
            dialect: Dialect::OpenAiChat,
            stream: false,
            ..CommitOptions::default()
        };
        options.aliases = Some(store);
        options.target = ModelRef { provider: "prov".into(), model: "m".into(), variant: None, cost_per_1k: None };
        let mut committed = buffer_and_commit(
            upstream,
            options,
            Arc::new(price_book()),
            Arc::new(NoopObserver),
        )
        .await
        .expect("non-stream commits");
        let bytes = collect(&mut committed.body).await;
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains(&raw), "alias restored to original: {text}");
        assert!(!text.contains(&alias), "alias leaked downstream: {text}");
        assert!(text.contains(&unknown), "unknown ses_ untouched: {text}");
    }

    // B15 go_session_header fallback: a Go request carrying only
    // x-opencode-session-id still sends a stable derived opaque
    // x-opencode-session (no MissingSessionID); raw id never relayed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_target_session_fallback_from_session_id_only() {
        let server = MockServer::start().await;
        mount_ok(&server, "/v1/chat/completions", completion_value()).await;
        let client = client_for("opencode-go", &server.uri());
        let mut headers = HeaderMap::new();
        headers.insert("x-opencode-session-id", "ses_only_1".parse().unwrap());
        headers.insert(
            "user-agent",
            "opencode/latest/2.6.6/openchamber".parse().unwrap(),
        );
        let ctx = PipeCtx::from_headers(
            &headers,
            "auto".into(),
            autorouter_core_impl::config::RouterCfg::default(),
        );
        let target = candidate();
        let body = json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]});
        let sent = client
            .send(&ctx, &target, body.clone(), false)
            .await
            .unwrap();
        assert_eq!(sent.status, 200);
        let sent2 = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent2.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2);
        let h = received[0].headers.clone();
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let derived = get("x-opencode-session").expect("derived opaque session header");
        assert_eq!(derived.len(), 32, "32-hex derived id: {derived}");
        assert_ne!(derived, "ses_only_1", "derived differs from raw session id");
        assert_eq!(get("x-opencode-session-id"), None, "raw session-id header dropped");
        assert_eq!(
            get("x-opencode-project"),
            None,
            "no project identity upstream"
        );
        assert_eq!(get("x-opencode-client"), None, "no client identity upstream");
        assert_eq!(
            received[1].headers.get("x-opencode-session").and_then(|v| v.to_str().ok()),
            Some(derived.as_str()),
            "derived stable per conversation"
        );
        assert_eq!(
            get("user-agent").as_deref(),
            Some("duskrouter/1.0"),
            "caller UA never relayed"
        );
    }

    // Router fix (1): a Go sibling candidate built from the catalog carries
    // its connection type in meta, not in merged config. The send path must
    // still send a derived opaque session header (else Go answers
    // MissingSessionID); the raw caller id never goes upstream.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_sibling_from_meta_type_sends_session_header() {
        let server = MockServer::start().await;
        mount_ok(&server, "/v1/chat/completions", completion_value()).await;
        mount_ok(
            &server,
            "/v1/messages",
            json!({"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "text", "text": "hi"}], "model": "claude-haiku-5-5", "stop_reason": "end_turn", "usage": {"input_tokens": 3, "output_tokens": 1}}),
        )
        .await;
        let client = client_for("openai-compat", &server.uri());
        let mut headers = HeaderMap::new();
        headers.insert("x-opencode-session-id", "ses_sib_1".parse().unwrap());
        headers.insert("user-agent", "opencode/latest/2.6.6/openchamber".parse().unwrap());
        let ctx = PipeCtx::from_headers(
            &headers,
            "auto".into(),
            autorouter_core_impl::config::RouterCfg::default(),
        );
        let mut target = candidate();
        target.meta.insert("connectionType".to_string(), json!("opencode-go"));
        // Live sibling shape: Anthropic-native catalog row.
        target.dialect = Dialect::AnthropicMessages;
        target.api = Some("messages".into());
        let body = json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]});
        let sent = client.send(&ctx, &target, body, false).await.unwrap();
        assert_eq!(sent.status, 200);
        let received = server.received_requests().await.unwrap();
        let h = received[0].headers.clone();
        let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let derived = get("x-opencode-session")
            .expect("meta-typed Go sibling must send a derived session header");
        assert_eq!(derived.len(), 32, "32-hex derived id: {derived}");
        assert_ne!(derived, "ses_sib_1", "derived differs from raw caller id");
        assert_eq!(get("x-opencode-session-id"), None, "raw session-id header dropped");
        assert_eq!(
            get("user-agent").as_deref(),
            Some("duskrouter/1.0"),
            "caller UA never relayed"
        );
    }

    // B15 classify_connection_error adoption: MissingSessionID and
    // EntitlementError are Auth-class walk failures; plain names map
    // through the status/text classifier unchanged.
    #[test]
    fn classify_walk_error_connection_causes_win() {
        assert_eq!(
            classify_walk_error(400, "MissingSessionID: x-opencode-session required"),
            ErrorClass::Auth
        );
        assert_eq!(
            classify_walk_error(403, "EntitlementError: wrong key type"),
            ErrorClass::Auth
        );
        assert_eq!(
            classify_walk_error(400, "unknown field xyz"),
            ErrorClass::BadRequest
        );
        // Retired/unknown model on a 400 is a candidate failure, not a
        // request failure: every provider shape walks to the next ref.
        for body in [
            r#"{"type":"error","error":{"type":"ModelDeprecated","message":"Model muse-ember-1.1-free has been deprecated"}}"#,
            r#"{"type":"error","error":{"type":"ModelError","code":"model_not_found","message":"model not found"}}"#,
            r#"{"type":"error","error":{"type":"model_not_found","message":"The model does not exist"}}"#,
            r#"{"error":{"code":"MODEl_DEPRECATED","message":"retired"}}"#,
            r#"{"error":{"message":"Model muse-ember-1.1-free has been deprecated. Please migrate."}}"#,
        ] {
            assert_eq!(
                classify_walk_error(400, body),
                ErrorClass::ModelUnavailable,
                "retired-model 400 must classify ModelUnavailable: {body}"
            );
            assert!(
                ErrorClass::ModelUnavailable.is_fallback(),
                "retired model must walk to next candidate"
            );
        }
        // Ordinary request-shape 400s stay walk-stopping, even when the
        // word "model" appears incidentally.
        for body in [
            "unknown field xyz",
            r#"{"error":{"message":"invalid model field: expected string"}}"#,
            r#"{"error":{"type":"invalid_request_error","message":"messages[0] model mismatch"}}"#,
        ] {
            assert_eq!(
                classify_walk_error(400, body),
                ErrorClass::BadRequest,
                "ordinary 400 must stay BadRequest: {body}"
            );
        }
        assert_eq!(
            classify_walk_error(404, "no such model"),
            ErrorClass::ModelUnavailable
        );
        assert_eq!(
            classify_walk_error(422, "model_not_found"),
            ErrorClass::ModelUnavailable
        );
        // Verbatim live Go answer for a model not on the plan.
        assert_eq!(
            classify_walk_error(400, r#"{"error":{"type":"server_error","message":"Model deepseek-v4.1-flash-free isn't included in OpenCode Go. See the models it includes at https://opencode.ai/console/go."}}"#),
            ErrorClass::ModelUnavailable
        );
        // Verbatim live Go answer for a retired free model.
        assert_eq!(
            classify_walk_error(410, r#"{"type":"error","error":{"type":"ModelDeprecated","message":"Model muse-ember-1.1-free has been deprecated. Use muse-ember-1.1 instead."},"metadata":{"model":"muse-ember-1.1-free","replacement":"muse-ember-1.1"}}"#),
            ErrorClass::ModelUnavailable
        );
        assert_eq!(
            classify_walk_error(429, "quota exceeded"),
            ErrorClass::Quota
        );
        assert_eq!(classify_walk_error(503, "boom"), ErrorClass::Server);
    }

    // Live-verbatim account console gate: one Go account refuses free
    // models until its owner enables paid endpoints that train on
    // request data. Account-level, not a bad key and not a malformed
    // request — the walk must fail over to the sibling account
    // serving the same model instead of stopping terminally.
    #[test]
    fn training_data_gate_400_fails_over_not_terminal() {
        let body = r#"{"error":{"message":"Every provider serving this model trains on request data. Turn on \"Allow paid endpoints that train on request data\" at https://opencode.ai/console/settings to use this model."}}"#;
        let class = classify_walk_error(400, body);
        assert_eq!(
            class,
            ErrorClass::Auth,
            "training-data gate must classify as fallback Auth, got {class:?}"
        );
        assert!(class.is_fallback(), "training-data gate must walk");
        let err = UpstreamError::at(400, class, body);
        assert!(
            FailoverWalk::should_walk(&err),
            "training-data gate must fail over to the sibling account"
        );
        assert!(
            crate::failover::is_session_entitlement_failure(&err),
            "training-data gate is an account gate: never-cool like MissingSessionID"
        );
        assert_eq!(
            FailoverWalk::cooldown_ms_for(&err),
            None,
            "training-data gate must not cool the ref as a bad-key failure"
        );
    }

    // Incidental "model" wording must not cool a healthy ref: a retired
    // verdict needs a structured error type/code naming the model, or a
    // message naming the requested upstream model id beside the wording.
    #[test]
    fn classify_error_rejects_incidental_model_wording() {
        for body in [
            r#"{"error":{"type":"ModelError","message":"model parameter X is deprecated"}}"#,
            r#"{"error":{"type":"ModelError","message":"model field invalid"}}"#,
            r#"{"error":{"type":"ModelError","code":"model_error","message":"bad input"}}"#,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"tool model_not_available was deprecated"}}"#,
            r#"{"error":{"type":"content_policy_violation","message":"refused: this model request is not available"}}"#,
            r#"{"error":{"message":"model not available in this region"}}"#,
            r#"{"error":{"message":"the model parameter must not be deprecated"}}"#,
        ] {
            assert_eq!(
                classify_walk_error(400, body),
                ErrorClass::BadRequest,
                "incidental model wording must stay BadRequest: {body}"
            );
            assert!(
                !is_retired_model_message(body),
                "incidental model wording must not read retired: {body}"
            );
        }
        // Structured/not-found shapes still classify retired (kept here
        // so the narrowing cannot silently strand a dead ladder head).
        for body in [
            r#"{"type":"error","error":{"type":"ModelDeprecated","message":"Model muse-ember-1.1-free has been deprecated"}}"#,
            r#"{"type":"error","error":{"type":"ModelError","code":"model_not_found","message":"model not found"}}"#,
            r#"{"error":{"code":"model_not_found","message":"The model does not exist"}}"#,
        ] {
            assert_eq!(
                classify_walk_error(400, body),
                ErrorClass::ModelUnavailable,
                "structured retired 400 must classify ModelUnavailable: {body}"
            );
        }
    }

    fn completion_value() -> Value {
        json!({
            "id": "chatcmpl-1", "object": "chat.completion", "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hello"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn responses_stream_usage_yields_cost_and_reasoning_tokens() {
        let server = MockServer::start().await;
        let usage_stream = json!({
            "input_tokens": 10000, "output_tokens": 500, "total_tokens": 10500,
            "input_tokens_details": {"cached_tokens": 6000},
            "output_tokens_details": {"reasoning_tokens": 200}
        });
        let text_chunk = json!({
            "type": "response.output_text.delta", "delta": "Hi"
        });
        let done_chunk = json!({
            "type": "response.completed",
            "response": {"id": "resp_1", "object": "response", "model": "test-model", "usage": usage_stream}
        });
        let sse = format!(
            "data: {text_chunk}\n\ndata: {done_chunk}\n\ndata: [DONE]\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let mut target = candidate();
        target.api = Some("responses".to_string());
        target.dialect = Dialect::Responses;
        let body = json!({
            "model": "test-model",
            "input": "hi",
            "stream": true
        });
        let upstream = client.send(&ctx, &target, body, true).await.unwrap();
        assert_eq!(upstream.status, 200);
        let recorder = Arc::new(Recorder::default());
        let mut options = CommitOptions::default();
        options.dialect = Dialect::Responses;
        options.tier = "MEDIUM".into();
        options.cause = "route".into();
        options.client_include_usage = true;
        options.stream = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let mut committed = match buffer_and_commit(upstream, options, Arc::new(price_book()), recorder.clone()).await {
            Ok(c) => c,
            Err(e) => panic!("responses stream must commit: {} ({:?})", e.message, e.class),
        };
        let bytes = collect(&mut committed.body).await;
        let text = String::from_utf8(bytes).unwrap();
        let reports = recorder.reports.lock().unwrap();
        assert_eq!(reports.len(), 1);
        let snap = reports[0].usage.as_ref().expect("usage snapshot recorded");
        assert_eq!(snap.prompt_tokens, 10000);
        assert_eq!(snap.completion_tokens, 500);
        assert_eq!(snap.cached_tokens, 6000);
        assert_eq!(snap.reasoning_tokens, Some(200));
        assert!(reports[0].breakdown.cost_usd.unwrap_or(0.0) > 0.0, "cost priced from responses usage");
        drop(reports);
        // Non-stream Responses shape qualifies and settles on parsed output.
        let server2 = MockServer::start().await;
        let resp_json = json!({
            "id": "resp_1", "object": "response", "model": "test-model",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "Hello"}]}],
            "usage": usage_stream
        });
        mount_ok(&server2, "/v1/responses", resp_json).await;
        let client2 = upstream_client_for(&server2.uri());
        let up2 = client2
            .send(&ctx, &target, json!({"model": "test-model", "input": "hi"}), false)
            .await
            .unwrap();
        let mut opts2 = CommitOptions::default();
        opts2.dialect = Dialect::Responses;
        opts2.stream = false;
        opts2.ctx = ctx.clone();
        opts2.target = target.r.clone();
        let committed2 = match buffer_and_commit(up2, opts2, Arc::new(price_book()), Arc::new(Recorder::default())).await {
            Ok(c) => c,
            Err(e) => panic!("non-stream responses must commit: {} ({:?})", e.message, e.class),
        };
        assert_eq!(committed2.status, 200);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn responses_candidate_posts_to_responses_endpoint_only() {
        let server = MockServer::start().await;
        // Only /v1/responses mounted: a chat-endpoint send would 404 pre-commit.
        let resp_json = json!({
            "id": "resp_1", "object": "response", "model": "test-model",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "Hello"}]}],
            "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}
        });
        mount_ok(&server, "/v1/responses", resp_json).await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let mut target = candidate();
        target.api = Some("responses".to_string());
        target.dialect = Dialect::Responses;
        let up = client
            .send(&ctx, &target, json!({"model": "test-model", "input": "hi"}), false)
            .await
            .unwrap();
        assert_eq!(up.status, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].url.path(), "/v1/responses");
    }

    // FIX 3: a thinking upstream stalls mid-stream; the read-path
    // keepalive must emit SSE `: ping` comments (covering the 125 s
    // intermediary timeout) without corrupting committed body bytes.
    // The stall is placed AFTER first content (post-commit): pings
    // before first content cannot reach the client (headers not yet
    // flushed) and are dropped by the pre-commit buffer instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn post_commit_keepalive_pings_stalled_stream_without_corrupting_body() {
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
        let target = candidate();
        let ctx = PipeCtx::default();
        // Manual body: first content chunk immediately (qualifies +
        // commits), then a 3 s stall, then usage + [DONE]. Finite:
        // once(first).chain(once(delayed rest)).
        let first = Bytes::from(format!("data: {chunk}\n\n"));
        let rest = Bytes::from(format!("data: {usage_chunk}\n\ndata: [DONE]\n\n"));
        let body: ByteStream = Box::pin(
            futures_util::stream::once(async move { Ok::<Bytes, UpstreamError>(first) })
                .chain(futures_util::stream::once(async move {
                    tokio::time::sleep(Duration::from_millis(3000)).await;
                    Ok::<Bytes, UpstreamError>(rest)
                })),
        );
        let upstream = UpstreamStream {
            status: 200,
            headers: HeaderMap::new(),
            state: CommitState::Buffering,
            keepalive_ms: 400,
            body,
            meta: StreamMeta {
                provider: target.r.provider.clone(),
                model: target.r.model.clone(),
                connection_id: target.r.provider.clone(),
                started_ms: 0,
                extra: JsonMap::new(),
                redactor_seeds: Vec::new(),
            },
        };

        let recorder = Arc::new(Recorder::default());
        let mut options = CommitOptions::default();
        options.dialect = Dialect::OpenAiChat;
        options.tier = "SIMPLE".into();
        options.cause = "test".into();
        options.client_include_usage = true;
        options.stream = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        options.keepalive_interval_ms = 400;
        let mut committed = buffer_and_commit(upstream, options, Arc::new(price_book()), recorder.clone())
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&collect(&mut committed.body).await).into_owned();
        assert!(text.contains(": ping"), "keepalive comments during stall: {text}");
        assert!(text.contains("Hello"), "committed body intact: {text}");
        assert!(text.contains("data: [DONE]"), "terminator intact: {text}");
        let stripped: String = text.replace(": ping\n\n", "");
        assert!(stripped.contains("chatcmpl-1"), "non-keepalive bytes preserved: {stripped}");
    }

    // Fix 1 (Cloudflare 125 s), upstream-level: the priming `: ping`
    // is the FIRST committed byte (ahead of the immediate first data
    // chunk), and stall pings follow at cadence. Asserts ordering +
    // bounded count (no spin) rather than wall-clock deadlines.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn primed_ping_is_first_committed_byte_and_stall_pings_follow() {
        let chunk = json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "test-model",
            "choices": [{"index": 0, "delta": {"content": "Hello"}, "finish_reason": "stop"}]
        });
        let usage_chunk = json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "test-model", "choices": [],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        });
        let target = candidate();
        let ctx = PipeCtx::default();
        let first = Bytes::from(format!("data: {chunk}\n\n"));
        let rest = Bytes::from(format!("data: {usage_chunk}\n\ndata: [DONE]\n\n"));
        let body: ByteStream = Box::pin(
            futures_util::stream::once(async move { Ok::<Bytes, UpstreamError>(first) })
                .chain(futures_util::stream::once(async move {
                    tokio::time::sleep(Duration::from_millis(900)).await;
                    Ok::<Bytes, UpstreamError>(rest)
                })),
        );
        let upstream = UpstreamStream {
            status: 200,
            headers: HeaderMap::new(),
            state: CommitState::Buffering,
            keepalive_ms: 300,
            body,
            meta: StreamMeta {
                provider: target.r.provider.clone(),
                model: target.r.model.clone(),
                connection_id: target.r.provider.clone(),
                started_ms: 0,
                extra: JsonMap::new(),
                redactor_seeds: Vec::new(),
            },
        };
        let recorder = Arc::new(Recorder::default());
        let mut options = CommitOptions::default();
        options.dialect = Dialect::OpenAiChat;
        options.tier = "SIMPLE".into();
        options.cause = "test".into();
        options.client_include_usage = true;
        options.stream = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        options.keepalive_interval_ms = 300;
        let t0 = std::time::Instant::now();
        let mut committed = buffer_and_commit(upstream, options, Arc::new(price_book()), recorder.clone())
            .await
            .unwrap();
        let commit_ms = t0.elapsed();
        let mut first_chunk: Option<Bytes> = None;
        let mut all = String::new();
        let mut pings = 0usize;
        while let Some(item) = committed.body.next().await {
            let bytes = item.expect("committed body item");
            if first_chunk.is_none() {
                let elapsed = t0.elapsed();
                // Ordering proof (no wall-clock deadline): the
                // primed ping is the first item drained, before
                // any buffered content or stall wait.
                assert_eq!(bytes.as_ref(), b": ping\n\n", "first byte primes an SSE comment");
                assert!(
                    elapsed < Duration::from_millis(900),
                    "primed ping must precede the 900ms stall rest chunk, commit {commit_ms:?} first {elapsed:?}"
                );
                first_chunk = Some(bytes.clone());
            }
            if bytes.as_ref() == b": ping\n\n" {
                pings += 1;
                // Reset the stall clock so each subsequent ping must
                // wait a full cadence (no spin-emitting). Keep any
                // primed-ping placeholder so only the first ping is
                // ordering-checked; later data never re-triggers it.
                if pings == 1 {
                    first_chunk = Some(bytes.clone());
                } else {
                    first_chunk = first_chunk.filter(|_| pings > 1);
                }
            }
            all.push_str(&String::from_utf8_lossy(&bytes));
        }
        assert!(pings >= 2, "primed ping + at least one stall ping (cadence 300ms over 900ms stall): {pings}");
        // No spin-emitting: stall pings are cadence-spaced, so a
        // 900ms stall at 300ms cadence yields O(1) pings, not a flood.
        assert!(pings <= 6, "stall pings must be cadence-spaced, not spin-emitted: {pings}");
        assert!(all.contains("Hello"), "committed body intact: {all}");
        assert!(all.trim_end().ends_with("data: [DONE]"), "terminator intact: {all}");
        assert_eq!(all.matches("data: [DONE]").count(), 1);
    }

    // Live-defect guard (09:20 lead-router 503): an Auth 403 must be
    // a fallback class so the walk advances to the next ref instead
    // of stopping, and `classify_walk_error` must keep 401/403 as
    // Auth (never BadRequest, which would stop the walk).
    #[test]
    fn auth_403_is_fallback_and_walks_to_next_ref() {
        assert_eq!(classify_walk_error(403, "Forbidden"), ErrorClass::Auth);
        assert_eq!(classify_walk_error(403, "EntitlementError: wrong plan"), ErrorClass::Auth);
        assert_eq!(classify_walk_error(401, "bad key"), ErrorClass::Auth);
        assert!(ErrorClass::Auth.is_fallback(), "Auth must walk to the next candidate");
        assert!(!ErrorClass::BadRequest.is_fallback(), "BadRequest is the walk-stopper");
    }

    // Issue 4: Go accounts are distinct; resolver returns ONLY own key.
    // Sibling failover is a separate candidate in proxy, never a key swap.
    #[test]
    fn chat_send_key_resolution_falls_back_to_sibling_go_key() {
        let keys = StaticUpstreamKeys(std::collections::BTreeMap::from([
            ("opencode".to_string(), "sk-expired-duplicate".to_string()),
            ("opencode-go".to_string(), "sk-working-canonical".to_string()),
            ("opencode-go-a1".to_string(), "sk-sibling-a1".to_string()),
        ]));
        let config = json!({
            "duskrouter": {
                "connections": {
                    "opencode": {"type": "opencode-go", "baseUrl": "https://example.invalid"},
                    "opencode-go": {"type": "opencode-go", "baseUrl": "https://example.invalid"},
                    "opencode-go-a1": {"type": "opencode-go", "baseUrl": "https://example.invalid"},
                    "custom-gw": {"type": "custom", "baseUrl": "http://127.0.0.1:9000/v1"}
                }
            }
        });
        let mut dup = candidate();
        dup.r.provider = "opencode".into();
        let cands = go_sibling_key_candidates(&config, &keys, &dup);
        assert_eq!(
            cands.first().map(String::as_str),
            Some("sk-expired-duplicate"),
            "own key first: {cands:?}"
        );
        assert!(
            !cands.contains(&"sk-working-canonical".to_string()),
            "sibling Go key must never be a candidate for another account: {cands:?}"
        );
        assert_eq!(cands.len(), 1, "Go target resolves only its own key: {cands:?}");
        // Non-Go providers never gain sibling candidates.
        let mut lit = candidate();
        lit.r.provider = "custom-gw".into();
        assert!(go_sibling_key_candidates(&config, &keys, &lit).is_empty());
    }

    // Issue 4: never send one Go account's key for another. A Go
    // target resolves ONLY its own key; sibling failover is a
    // separate candidate in proxy, not a silent key swap here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn go_target_never_sends_sibling_key_on_401() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_string("{\"error\":{\"message\":\"bad key\"}}")
                    .insert_header("content-type", "application/json"),
            )
            .expect(1..)
            .mount(&server)
            .await;
        let config = json!({
            "duskrouter": {"connections": {
                "opencode": {"type": "opencode-go", "baseUrl": server.uri()},
                "opencode-go": {"type": "opencode-go", "baseUrl": server.uri()}
            }}
        });
        let cell = Arc::new(config.clone());
        let client = ReqwestUpstreamClient::new(
            Arc::new(move || cell.clone()),
            Arc::new(StaticUpstreamKeys(std::collections::BTreeMap::from([
                ("opencode".to_string(), "sk-own-expired".to_string()),
                ("opencode-go".to_string(), "sk-sibling-working".to_string()),
            ]))),
        );
        let mut target = candidate();
        target.r.provider = "opencode".into();
        target.r.model = "test-model".into();
        let ctx = PipeCtx::default();
        let body = json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": false
        });
        let sent = client.send(&ctx, &target, body, false).await;
        let reqs = server.received_requests().await.unwrap();
        assert!(
            sent.is_err() || reqs.len() == 1,
            "401 with no second key must surface once, not retry sibling: sent_ok={} reqs={}",
            sent.is_ok(),
            reqs.len()
        );
        assert_eq!(reqs.len(), 1, "exactly one POST with own key");
        let auth = reqs[0]
            .headers
            .iter()
            .find(|(k, _)| k.as_str().eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.to_str().unwrap_or("").to_string())
            .unwrap_or_default();
        assert!(auth.contains("sk-own-expired"), "own key sent: {auth}");
        assert!(!auth.contains("sk-sibling-working"), "sibling key must never be sent for opencode target: {auth}");
    }

    // FIX-D2: a non-pattern-shaped provider key echoed by the
    // upstream in an error body must be scrubbed via the fetch-time
    // literal seeds (pattern-only redaction missed it before).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seeded_provider_key_scrubbed_from_error_body() {
        const SEEDED: &str = "opaque-test-key-9f27-DO-NOT-ECHO"; // not sk-/Bearer-shaped
        let target = candidate();
        let ctx = PipeCtx::default();
        let body: ByteStream = Box::pin(futures_util::stream::once(async move {
            Ok::<Bytes, UpstreamError>(Bytes::from(format!(
                "{{\"error\":{{\"message\":\"invalid key {SEEDED} provided\"}}}}"
            )))
        }));
        let upstream = UpstreamStream {
            status: 401,
            headers: HeaderMap::new(),
            state: CommitState::Buffering,
            keepalive_ms: 0,
            body,
            meta: StreamMeta {
                provider: target.r.provider.clone(),
                model: target.r.model.clone(),
                connection_id: target.r.provider.clone(),
                started_ms: 0,
                extra: JsonMap::new(),
                redactor_seeds: vec![SEEDED.to_string()],
            },
        };
        let mut options = CommitOptions::default();
        options.dialect = Dialect::OpenAiChat;
        options.stream = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let err = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(Recorder::default()))
            .await
            .expect_err("401 must not commit");
        assert_eq!(err.status, Some(401));
        assert!(!err.message.contains(SEEDED), "seeded key scrubbed: {}", err.message);
        assert!(err.message.contains("[REDACTED]"), "redaction marker present: {}", err.message);
    }

    // Re-review: the merged literal-seed redactor must reach every
    // 200-with-error path, not just non-200/post-commit. The key is
    // NON-pattern-shaped and arrives ONLY via stream.meta.redactor_seeds
    // (production seed path); options.redactor stays pattern-only.
    const OPAQUE_KEY: &str = "opaque-test-key-9f27-DO-NOT-ECHO";

    fn opaque_seeded_stream(body: String, target: &Candidate) -> UpstreamStream {
        let body_stream: ByteStream = Box::pin(futures_util::stream::once(async move {
            Ok::<Bytes, UpstreamError>(Bytes::from(body))
        }));
        UpstreamStream {
            status: 200,
            headers: HeaderMap::new(),
            state: CommitState::Buffering,
            keepalive_ms: 0,
            body: body_stream,
            meta: StreamMeta {
                provider: target.r.provider.clone(),
                model: target.r.model.clone(),
                connection_id: target.r.provider.clone(),
                started_ms: 0,
                extra: JsonMap::new(),
                redactor_seeds: vec![OPAQUE_KEY.to_string()],
            },
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seeded_key_scrubbed_from_precommit_stream_error() {
        let target = candidate();
        let ctx = PipeCtx::default();
        let body = format!(
            "data: {{\"type\":\"error\",\"error\":{{\"message\":\"invalid key {OPAQUE_KEY} provided\"}}}}\n\n"
        );
        let upstream = opaque_seeded_stream(body, &target);
        let mut options = CommitOptions::default(); // pattern-only redactor
        options.dialect = Dialect::OpenAiChat;
        options.stream = true;
        options.keepalive_interval_ms = 0;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let err = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(Recorder::default()))
            .await
            .expect_err("200 stream error event must not commit");
        assert!(!err.message.contains(OPAQUE_KEY), "seeded key scrubbed pre-commit: {}", err.message);
        assert!(err.message.contains("[REDACTED]"), "redaction marker present: {}", err.message);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seeded_key_scrubbed_from_eof_error() {
        let target = candidate();
        let ctx = PipeCtx::default();
        // Bare error JSON, unterminated (no trailing newline): EOF path.
        let body = format!("{{\"error\":{{\"message\":\"eof {OPAQUE_KEY} tail\"}}}}");
        let upstream = opaque_seeded_stream(body, &target);
        let mut options = CommitOptions::default(); // pattern-only redactor
        options.dialect = Dialect::OpenAiChat;
        options.stream = true;
        options.keepalive_interval_ms = 0;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let err = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(Recorder::default()))
            .await
            .expect_err("unterminated EOF error must fail pre-commit");
        assert!(!err.message.contains(OPAQUE_KEY), "seeded key scrubbed at EOF: {}", err.message);
        assert!(err.message.contains("[REDACTED]"), "redaction marker present: {}", err.message);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seeded_key_scrubbed_from_non_stream_200_error() {
        let target = candidate();
        let ctx = PipeCtx::default();
        let body = format!(
            "{{\"error\":{{\"message\":\"boom {OPAQUE_KEY} tail\",\"type\":\"server_error\"}}}}"
        );
        let upstream = opaque_seeded_stream(body, &target);
        let mut options = CommitOptions::default(); // pattern-only redactor
        options.dialect = Dialect::OpenAiChat;
        options.stream = false;
        options.keepalive_interval_ms = 0;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let err = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(Recorder::default()))
            .await
            .expect_err("non-stream 200-with-error must fail pre-commit");
        assert!(!err.message.contains(OPAQUE_KEY), "seeded key scrubbed non-stream: {}", err.message);
        assert!(err.message.contains("[REDACTED]"), "redaction marker present: {}", err.message);
    }

    // FIX-D3: hostname URL kept (SNI/cert path) while connect-time
    // pin sends the connection to the vetted loopback address.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pinned_hostname_reaches_mock_with_original_host() {
        let server = MockServer::start().await;
        let addr = *server.address();
        let sse = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .expect(1)
            .mount(&server)
            .await;
        let port = addr.port();
        let client = upstream_client_with_dns(
            &format!("http://pinned.example:{port}"),
            "pinned.example",
            vec![addr],
        );
        let ctx = PipeCtx::default();
        let target = candidate();
        let body = json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        });
        let upstream = client.send(&ctx, &target, body, true).await.unwrap();
        assert_eq!(upstream.status, 200);
        assert_eq!(upstream.state, CommitState::Buffering);
        let received = server.received_requests().await.expect("requests recorded");
        assert_eq!(received.len(), 1);
        let host_header = received[0]
            .headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            host_header.starts_with("pinned.example"),
            "Host keeps hostname: {host_header}"
        );
        assert_eq!(received[0].url.path(), "/v1/chat/completions");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hostname_resolving_to_metadata_ip_rejected() {
        let client = upstream_client_with_dns(
            "http://169.254.169.254",
            "169.254.169.254",
            vec![std::net::SocketAddr::from(([169, 254, 169, 254], 80))],
        );
        let ctx = PipeCtx::default();
        let target = candidate();
        let body = json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": false
        });
        let err = client.send(&ctx, &target, body, false).await.expect_err("metadata IP must be rejected");
        assert!(format!("{err:?}").contains("ssrf"), "ssrf rejection: {err:?}");
    }

    // B59-3: redirect policy requires same host AND same scheme.
    #[test]
    fn redirect_policy_blocks_cross_scheme_and_cross_host() {
        let https = reqwest::Url::parse("https://api.example.com/v1/chat").unwrap();
        let http_same = reqwest::Url::parse("http://api.example.com/v1/chat").unwrap();
        let https_same = reqwest::Url::parse("https://api.example.com/v2/chat").unwrap();
        let https_other = reqwest::Url::parse("https://other.example.com/v1/chat").unwrap();
        assert!(redirect_allows(&https, &https_same), "same host+scheme must follow");
        assert!(!redirect_allows(&https, &http_same), "https->http downgrade must block");
        assert!(!redirect_allows(&https, &https_other), "cross-host must block");
    }

    // Finding 5: a pooled idle connection died silently (server closed
    // it while pooled). The first POST then fails at connect/send with
    // a transport error. Evict the cached client and retry once on a
    // fresh client before surfacing the failure (which would otherwise
    // 240 s-cooldown a healthy ref via record_failure).
    #[tokio::test]
    async fn stale_pooled_connection_retries_once_on_fresh_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let n = hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut req = Vec::new();
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(nr) => {
                                req.extend_from_slice(&buf[..nr]);
                                if req.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    if n == 1 {
                        // Abrupt close: pooled conn goes stale.
                        let _ = sock.shutdown().await;
                        return;
                    }
                    let body = r#"{"id":"chatcmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });

        let client = upstream_client_for(&format!("http://{addr}"));
        let ctx = PipeCtx::default();
        let target = candidate();
        let body = json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": false
        });
        let first = client.send(&ctx, &target, body.clone(), false).await;
        let second = client.send(&ctx, &target, body, false).await;
        let ok_second = second.is_ok();
        let _ = first;
        assert!(ok_second, "stale pooled conn must retry once on a fresh client: {:?}", second.err());
        server.abort();
    }

    // --- fixes2: Anthropic native stream terminator + scrubbing ----------

    fn anthropic_candidate() -> Candidate {
        let mut c = candidate();
        c.dialect = Dialect::AnthropicMessages;
        c.api = Some("messages".into());
        c
    }

    const SECRET_TOKEN: &str = "sk-live-supersecret-987654321";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn anthropic_stream_message_stop_is_clean_completion() {
        let server = MockServer::start().await;
        let sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"test-model\",\"content\":[],\"usage\":{\"input_tokens\":11,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":3}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = anthropic_candidate();
        let upstream = client
            .send(
                &ctx,
                &target,
                json!({"model": "test-model", "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}], "stream": true}),
                true,
            )
            .await
            .unwrap();
        let recorder = Arc::new(Recorder::default());
        let mut options = CommitOptions::default();
        options.dialect = Dialect::AnthropicMessages;
        options.stream = true;
        options.keepalive_interval_ms = 0;
        options.client_include_usage = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let mut committed = buffer_and_commit(upstream, options, Arc::new(price_book()), recorder.clone())
            .await
            .unwrap();
        let out = String::from_utf8(collect(&mut committed.body).await).unwrap();
        assert!(out.contains("\"Hello\""), "text delta forwarded: {out}");
        assert!(out.contains("message_stop"), "message_stop forwarded: {out}");
        assert!(!out.contains("[DONE]"), "no OpenAI [DONE] in Anthropic stream: {out}");
        assert!(!out.contains("upstream ended before"), "no synthetic error frame: {out}");
        assert!(!out.contains("prompt_tokens"), "no OpenAI usage fields injected: {out}");
        let reports = recorder.reports.lock().unwrap();
        assert_eq!(reports.len(), 1, "one stream-end report: {reports:?}");
        assert!(!reports[0].interrupted, "message_stop settles succeeded: {reports:?}");
        assert_eq!(reports[0].error_class, None, "no error class: {reports:?}");
        let usage = reports[0].usage.as_ref().expect("usage recorded from Anthropic events");
        assert_eq!(usage.prompt_tokens, 11, "input tokens from message_start");
        assert_eq!(usage.completion_tokens, 3, "output tokens from message_delta");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn anthropic_stream_stray_done_after_message_stop_is_dropped() {
        // A stray OpenAI `data: [DONE]` after message_stop must never be
        // forwarded nor trigger a spliced usage chunk in the Anthropic
        // stream (message_delta leaves a pending usage template armed).
        let server = MockServer::start().await;
        let sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"test-model\",\"content\":[],\"usage\":{\"input_tokens\":11,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":3}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            "data: [DONE]\n\n",
        );
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = anthropic_candidate();
        let upstream = client
            .send(
                &ctx,
                &target,
                json!({"model": "test-model", "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}], "stream": true}),
                true,
            )
            .await
            .unwrap();
        let recorder = Arc::new(Recorder::default());
        let mut options = CommitOptions::default();
        options.dialect = Dialect::AnthropicMessages;
        options.stream = true;
        options.keepalive_interval_ms = 0;
        options.client_include_usage = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let mut committed = buffer_and_commit(upstream, options, Arc::new(price_book()), recorder.clone())
            .await
            .unwrap();
        let out = String::from_utf8(collect(&mut committed.body).await).unwrap();
        assert!(out.contains("message_stop"), "message_stop forwarded: {out}");
        assert!(!out.contains("[DONE]"), "stray [DONE] after message_stop dropped: {out}");
        assert!(!out.contains("prompt_tokens"), "no spliced OpenAI usage chunk: {out}");
        let reports = recorder.reports.lock().unwrap();
        assert_eq!(reports.len(), 1, "one stream-end report: {reports:?}");
        assert!(!reports[0].interrupted, "message_stop settles succeeded: {reports:?}");
        assert_eq!(reports[0].error_class, None, "no error class: {reports:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn anthropic_stream_preserves_usage_surviving_events() {
        let server = MockServer::start().await;
        let sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"test-model\",\"content\":[],\"usage\":{\"input_tokens\":7,\"output_tokens\":0,\"cache_read_input_tokens\":5}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Yo\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = anthropic_candidate();
        let upstream = client
            .send(
                &ctx,
                &target,
                json!({"model": "test-model", "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}], "stream": true}),
                true,
            )
            .await
            .unwrap();
        let mut options = CommitOptions::default();
        options.dialect = Dialect::AnthropicMessages;
        options.stream = true;
        options.keepalive_interval_ms = 0;
        options.client_include_usage = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let recorder = Arc::new(Recorder::default());
        let mut committed = buffer_and_commit(upstream, options, Arc::new(price_book()), recorder.clone())
            .await
            .unwrap();
        let out = String::from_utf8(collect(&mut committed.body).await).unwrap();
        assert!(out.contains("Yo"), "delta forwarded: {out}");
        assert!(!out.contains("[DONE]"), "clean end, no [DONE]: {out}");
        let reports = recorder.reports.lock().unwrap();
        let usage = reports[0].usage.as_ref().expect("usage recorded");
        assert_eq!(usage.prompt_tokens, 12, "input + cache_read merged");
        assert_eq!(usage.cached_tokens, 5, "cache read tokens survive");
        assert!(!reports[0].interrupted, "succeeded: {reports:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn anthropic_non_stream_does_not_inject_openai_usage_fields() {
        let server = MockServer::start().await;
        mount_ok(
            &server,
            "/v1/messages",
            json!({
                "id": "msg_1", "type": "message", "role": "assistant", "model": "test-model",
                "content": [{"type": "text", "text": "Hello"}],
                "stop_reason": "end_turn", "usage": {"input_tokens": 11, "output_tokens": 3}
            }),
        )
        .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = anthropic_candidate();
        let upstream = client
            .send(
                &ctx,
                &target,
                json!({"model": "test-model", "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}),
                false,
            )
            .await
            .unwrap();
        let mut options = CommitOptions::default();
        options.dialect = Dialect::AnthropicMessages;
        options.stream = false;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let mut committed = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(NoopObserver))
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&collect(&mut committed.body).await).unwrap();
        assert_eq!(v["content"][0]["text"], "Hello");
        let usage = v["usage"].as_object().expect("usage object");
        assert!(!usage.contains_key("prompt_tokens"), "no prompt_tokens injected: {v}");
        assert!(!usage.contains_key("completion_tokens"), "no completion_tokens injected: {v}");
        assert_eq!(usage["input_tokens"], 11, "native field kept");
        assert_eq!(usage["output_tokens"], 3, "native field kept");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn anthropic_stream_truncated_without_message_stop_errors_in_anthropic_shape() {
        let server = MockServer::start().await;
        let sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"test-model\",\"content\":[],\"usage\":{\"input_tokens\":11,\"output_tokens\":0}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
        );
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = anthropic_candidate();
        let upstream = client
            .send(
                &ctx,
                &target,
                json!({"model": "test-model", "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}], "stream": true}),
                true,
            )
            .await
            .unwrap();
        let recorder = Arc::new(Recorder::default());
        let mut options = CommitOptions::default();
        options.dialect = Dialect::AnthropicMessages;
        options.stream = true;
        options.keepalive_interval_ms = 0;
        options.client_include_usage = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        let mut committed = buffer_and_commit(upstream, options, Arc::new(price_book()), recorder.clone())
            .await
            .unwrap();
        let out = String::from_utf8(collect(&mut committed.body).await).unwrap();
        assert!(out.contains("\"Hello\""), "content forwarded before truncation: {out}");
        assert!(!out.contains("[DONE]"), "no OpenAI terminator in Anthropic stream: {out}");
        let err_at = out.find("event: error").expect("Anthropic error event frame");
        let err_body = &out[err_at..];
        assert!(err_body.contains("\"type\":\"error\""), "Anthropic error shape: {err_body}");
        assert!(
            err_body.contains("upstream ended before message_stop"),
            "clear message: {err_body}"
        );
        let reports = recorder.reports.lock().unwrap();
        assert!(reports[0].interrupted, "truncated stream is interrupted: {reports:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scrubbed_200_stream_error_event_never_leaks_secret() {
        let server = MockServer::start().await;
        let frame = format!(
            "{{\"type\":\"error\",\"error\":{{\"type\":\"overloaded_error\",\"message\":\"failed key {SECRET_TOKEN} end\"}}}}"
        );
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!("data: {frame}\n\n"))
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = candidate();
        let upstream = client
            .send(&ctx, &target, json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}], "stream": true}), true)
            .await
            .unwrap();
        let mut options = CommitOptions::default();
        options.stream = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        options.redactor = Redactor::new(vec![SECRET_TOKEN.to_string()]);
        let err = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(NoopObserver))
            .await
            .expect_err("200-with-error must not commit");
        assert!(!err.message.contains(SECRET_TOKEN), "secret scrubbed: {}", err.message);
        assert!(err.message.contains("[REDACTED]"), "redacted marker present: {}", err.message);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scrubbed_non_stream_200_with_error_never_leaks_secret() {
        let server = MockServer::start().await;
        mount_ok(
            &server,
            "/v1/chat/completions",
            json!({"error": {"message": format!("boom {SECRET_TOKEN} tail"), "type": "server_error"}}),
        )
        .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = candidate();
        let upstream = client
            .send(&ctx, &target, json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]}), false)
            .await
            .unwrap();
        let mut options = CommitOptions::default();
        options.stream = false;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        options.redactor = Redactor::new(vec![SECRET_TOKEN.to_string()]);
        let err = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(NoopObserver))
            .await
            .expect_err("200-with-error body must fail pre-commit");
        assert!(!err.message.contains(SECRET_TOKEN), "secret scrubbed: {}", err.message);
        assert!(err.message.contains("[REDACTED]"), "redacted marker present: {}", err.message);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scrubbed_unterminated_eof_error_never_leaks_secret() {
        let server = MockServer::start().await;
        let body = format!(
            "{{\"error\":{{\"message\":\"eof {SECRET_TOKEN} tail\",\"type\":\"server_error\"}}}}"
        );
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = candidate();
        let upstream = client
            .send(&ctx, &target, json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}], "stream": true}), true)
            .await
            .unwrap();
        let mut options = CommitOptions::default();
        options.stream = true;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        options.redactor = Redactor::new(vec![SECRET_TOKEN.to_string()]);
        let err = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(NoopObserver))
            .await
            .expect_err("unterminated error body must fail pre-commit");
        assert!(!err.message.contains(SECRET_TOKEN), "secret scrubbed: {}", err.message);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scrub_before_truncate_secret_beyond_cut_never_shows() {
        // Secret straddles the 300-char cut: scrub-then-truncate keeps the
        // marker; truncate-then-scrub would leak the head of the token.
        let pad = "x".repeat(290);
        let body = format!(
            "{{\"error\":{{\"message\":\"{pad} {SECRET_TOKEN} tail\",\"type\":\"server_error\"}}}}"
        );
        let server = MockServer::start().await;
        mount_ok(&server, "/v1/chat/completions", serde_json::from_str(&body).unwrap()).await;
        let client = upstream_client_for(&server.uri());
        let ctx = PipeCtx::default();
        let target = candidate();
        let upstream = client
            .send(&ctx, &target, json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]}), false)
            .await
            .unwrap();
        let mut options = CommitOptions::default();
        options.stream = false;
        options.ctx = ctx.clone();
        options.target = target.r.clone();
        options.redactor = Redactor::new(vec![SECRET_TOKEN.to_string()]);
        let err = buffer_and_commit(upstream, options, Arc::new(price_book()), Arc::new(NoopObserver))
            .await
            .expect_err("must fail");
        assert!(!err.message.contains(SECRET_TOKEN), "no secret head leaks: {}", err.message);
        assert!(err.message.chars().count() <= 300, "still capped: {}", err.message.chars().count());
    }
}
