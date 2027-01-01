//! `POST /v1/systemone`: System One judge (Jev/decision) access
//! through DuskRouter for every other tool.
//!
//! Wire shape (unchanged from the judge servers): request
//! `{model?, state, questions}` where `questions` is the typed map
//! the caller sends (`{"<key>": {"type": "choice"|"boolean"|…, …}}`);
//! the chosen provider's answer is passed through unchanged
//! (`{"answers": {"<key>": {"choice": …, "probabilities": …, "noul": …}}}`).
//! An absent model (or the documented aliases `systemone` /
//! `duskrouter-judge` / `judge`) means the active judge from
//! `duskrouter.jev*` settings. A model served by several providers
//! follows the same balanced allowance rule as chat
//! (`duskrouter.loadBalanceProfile` over the stored allowance
//! windows plus configured sibling weights; `failover` picks the
//! chosen account). `"openrouter/perplexity/…"`-style
//! `provider/model` prefixes pin one provider explicitly.
//!
//! Judge discovery never guesses by name: a model counts as a judge
//! model only where its provider's own listing marks it — OpenRouter
//! `architecture.output_modalities` contains `"decisions"`, Zen
//! `type == "decision"` with `api.systemone`, and the local judge
//! server's `/v1/models` rows (see `decision_models`). OpenCode Go is
//! not a decision source (its plan lists chat models only), so Go
//! decision entries are never routed. Catalog rows are consulted
//! first; the public listings are fetched live (15 s-class GETs,
//! 60 s cache) only when the catalog carries no judge row for the
//! model, so a cold catalog still routes.
//! Judge models are listed in `/v1/models` marked
//! `"api": "systemone"` and the chat walk never serves them (the
//! catalog stamps chat eligibility off for them — `catalog.rs`).
//!
//! Auth, body caps and rate limits are the shared `/v1/*` layers
//! (bearer grant + budget check like `audio.rs`); request and cost
//! records land in the decisions table like other requests, and
//! `state`, `questions` and answers are never stored — only model,
//! provider, attempt classes, latency and cost scalars.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde_json::{json, Map, Value};

use crate::proxy::{error_response, BufferedBody};
use crate::upstream::{self, Candidate, ErrorClass, UpstreamError, MAX_UPSTREAM_BODY_BYTES};

/// Per-attempt ceiling for a judge call (shortcuts the inherited
/// 2 s judge timeout: external clients wait for a real answer, but
/// a hung provider must still fail in bounded time).
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);
/// Live-listing discovery TTL (provider model lists move slowly;
/// a stale snapshot only risks a clear "unknown model" answer).
const LISTING_CACHE_TTL: Duration = Duration::from_secs(60);
/// Negative-cache TTL: a failed/empty listing fetch is not retried on
/// every request for this long (I2), so a dead provider stalls at most
/// one request per window instead of every request.
const LISTING_FAILURE_TTL: Duration = Duration::from_secs(10);
/// Cap on one fetched listing body (same bound the decision tab uses).
const MAX_LISTING_BYTES: usize = 4 * 1024 * 1024;
/// Cap on one judge answer body (answers are tiny; 1 MiB matches the
/// internal judge client's cap).
const MAX_ANSWER_BYTES: usize = 1024 * 1024;
/// Rows recorded per request-id monotonic suffix (rows are
/// idempotent on `request_id`, so same-millisecond requests must
/// not collide).
static ROW_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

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

/// Documented aliases for the active judge.
const ACTIVE_JUDGE_ALIASES: &[&str] = &["systemone", "duskrouter-judge", "judge"];

pub(crate) fn is_active_judge_alias(model: &str) -> bool {
    let m = trim(model);
    m.is_empty() || ACTIVE_JUDGE_ALIASES.iter().any(|a| m.eq_ignore_ascii_case(a))
}

fn provider_error(status: StatusCode) -> Response {
    error_response(
        status,
        "server_error",
        "systemone_unavailable",
        "upstream systemone request failed",
    )
}

/// One judge target: a provider connection (or the local judge
/// server) plus the exact endpoint to POST.
#[derive(Debug, Clone)]
pub(crate) struct JudgeTarget {
    /// Serving label: connection id, kind token (`openrouter`,
    /// `opencode-zen`, `opencode-go`), or `"local-judge"`.
    pub conn: String,
    /// Connection type string (`openrouter`, `opencode-go`, …).
    pub conn_type: String,
    /// Exact model id posted upstream.
    pub model: String,
    /// POST endpoint URL (already resolved).
    pub url: String,
    /// Whether this target needs the stored connection key.
    pub needs_key: bool,
    /// Catalog `usd_per_1000_decisions`-style per-call cost when the
    /// listing carried one (recorded spend basis); `None` otherwise.
    pub cost_per_call: Option<f64>,
    /// Per-target locality gate: when false, every resolved address
    /// must be a local judge IP (loopback/RFC1918/ULA/CGNAT) before
    /// any send; when true the generic blocked-address pin alone
    /// applies (remote judges such as the OpenRouter Decisions API).
    pub allow_remote: bool,
}

impl JudgeTarget {
    fn display(&self) -> String {
        format!("{}/{}", self.conn, self.model)
    }
}

fn grant_key_id(req: &Request<Body>) -> Option<String> {
    req.extensions()
        .get::<crate::pipeline::KeyGrant>()
        .and_then(|g| g.key_id.clone())
}

fn grant_of(req: &Request<Body>) -> Option<crate::pipeline::KeyGrant> {
    req.extensions().get::<crate::pipeline::KeyGrant>().cloned()
}

/// Per-key model gate for systemone (12-28): a restricted key may use
/// a judge target only when the requested model name, the resolved
/// `conn/model`, or the bare model is ticked. Targets outside the
/// list are dropped; when nothing survives the key is refused 403.
fn filter_judge_targets(
    req: &Request<Body>,
    requested_raw: &str,
    effective_model: &str,
    targets: Vec<JudgeTarget>,
) -> Result<Vec<JudgeTarget>, Response> {
    let Some(grant) = grant_of(req) else {
        return Err(error_response(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "missing or invalid API key",
        ));
    };
    if grant.is_unrestricted() {
        return Ok(targets);
    }
    let allowed: Vec<String> = grant.allowed_models.iter().map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect();
    let kept: Vec<JudgeTarget> = targets
        .into_iter()
        .filter(|t| {
            let disp = t.display();
            allowed.iter().any(|a| {
                a.eq_ignore_ascii_case(&disp)
                    || a.eq_ignore_ascii_case(&t.model)
                    || a.eq_ignore_ascii_case(requested_raw)
                    || a.eq_ignore_ascii_case(effective_model)
                    || crate::config_store::normalized_model_key(a)
                        == crate::config_store::normalized_model_key(&t.model)
            })
        })
        .collect();
    if kept.is_empty() {
        return Err(error_response(
            StatusCode::FORBIDDEN,
            "invalid_request_error",
            crate::pipeline::MODEL_NOT_ALLOWED_CODE,
            &crate::pipeline::model_not_allowed_message(requested_raw),
        ));
    }
    Ok(kept)
}

/// Same budget gate as the other `/v1/*` routes (audio parity):
/// a missing grant fails closed, an exhausted key budget is 402.
fn check_budget(req: &Request<Body>, runtime: &crate::proxy::ProxyRuntime) -> Result<(), Response> {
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

/// Is this key capped (has a budget amount)? Master (`key_id: None`),
/// unknown/static, and uncapped keys return `false`.
fn key_is_capped(runtime: &crate::proxy::ProxyRuntime, key_id: &Option<String>) -> bool {
    let Some(id) = key_id.as_ref() else { return false };
    let Some(ks) = runtime.key_store.as_ref() else { return false };
    ks.get_key(id)
        .ok()
        .flatten()
        .and_then(|rec| rec.budget_amount)
        .map(|cap| cap.is_finite() && cap > 0.0)
        .unwrap_or(false)
}

/// Fail-closed price gate (C1): an unpriced paid target (needs a stored
/// key, no per-decision cost) under a capped key blocks with 402 before
/// any send. Uncapped keys, zero-priced targets (free), and keyless
/// local targets pass.
fn unpriced_paid_allowed(capped: bool, needs_key: bool, priced: bool) -> bool {
    if priced || !capped {
        return true;
    }
    !needs_key
}

/// Batch view of the gate: blocked iff a capped key faces any unpriced
/// paid target. Used by the handler and unit-tested directly.
fn batch_unpriced_paid_blocked(targets: &[JudgeTarget], capped: bool) -> bool {
    capped && targets.iter().any(|t| t.needs_key && t.cost_per_call.is_none())
}

fn budget_exceeded(reset_s: u64) -> Response {
    let mut resp = error_response(
        StatusCode::PAYMENT_REQUIRED,
        "insufficient_quota",
        "budget_exceeded",
        &format!(
            "API key budget exceeded; resets in {}s (US Eastern period boundary)",
            reset_s.max(1)
        ),
    );
    resp.headers_mut().remove("x-should-retry");
    if let Ok(v) = HeaderValue::from_str(&reset_s.max(1).to_string()) {
        resp.headers_mut().insert("retry-after", v);
    }
    resp
}

fn buffered_body(req: &Request<Body>) -> bytes::Bytes {
    req.extensions()
        .get::<BufferedBody>()
        .map(|b| b.0.clone())
        .unwrap_or_default()
}

/// Connection rows of the merged config (`duskrouter.connections`).
fn connections_of(config: &Value) -> Map<String, Value> {
    config
        .get("duskrouter")
        .and_then(|d| d.get("connections"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn conn_type_of(entry: &Value) -> String {
    entry.get("type").and_then(Value::as_str).unwrap_or("").to_string()
}

/// #26: paid OpenCode Zen decision rows need a fresh positive
/// `zen_balance` entitlement; free variants and other providers pass.
fn row_zen_entitled(
    r: &crate::decision_models::DecisionRow,
    doc: &Value,
    store: Option<&crate::store::Store>,
    now_ms: i64,
) -> bool {
    if r.provider != "opencode-zen" {
        return true;
    }
    if crate::catalog::zen_model_is_free(
        &r.model_id,
        r.prompt_price_per_mtok,
        r.completion_price_per_mtok,
    ) {
        return true;
    }
    let conns = connections_of(doc);
    let ids: Vec<String> = match r.connection_id.as_deref() {
        Some(cid) => vec![cid.to_string()],
        None => conns
            .iter()
            .filter(|(_, e)| {
                crate::connections::ConnectionKind::parse(&conn_type_of(e))
                    == crate::connections::ConnectionKind::OpenCodeZen
            })
            .map(|(id, _)| id.clone())
            .collect(),
    };
    ids.iter().any(|cid| {
        crate::zen_balance::manual_funded_conn(doc, cid)
            || store
                .and_then(|s| crate::catalog::zen_entitlement_from_store(s, cid, now_ms))
                == Some(true)
    })
}

fn conn_base(configured: Option<&str>, kind: crate::connections::ConnectionKind) -> String {
    if let Some(b) = configured.map(trim).filter(|s| !s.is_empty()) {
        return b.trim_end_matches('/').to_string();
    }
    let mut cfg = crate::connections::connection_defaults("", &kind);
    cfg = crate::connections::with_base_url(cfg, "");
    cfg.base_url.trim_end_matches('/').to_string()
}

fn join(base: &str, suffix: &str) -> String {
    format!("{}{}", trim(base).trim_end_matches('/'), suffix)
}

/// Active-judge target from `duskrouter.jev*` settings: shim/custom
/// posts the configured URL verbatim; OpenRouter posts
/// `{jevUrl}/decisions`. The endpoint is re-validated through the
/// same SSRF gate the internal judge uses (`api::validate_judge_url`)
/// before any send.
fn active_target(settings: &crate::config_store::DuskRouterSettings, config: &Value) -> Option<JudgeTarget> {
    let model = trim(&settings.jev_model).to_string();
    if model.is_empty() {
        return None;
    }
    let url = trim(&settings.jev_url).to_string();
    if url.is_empty() {
        return None;
    }
    if crate::api::validate_judge_url(settings, settings.allow_remote_jev).is_err() {
        return None;
    }
    let kind = settings.jev_provider_kind();
    match kind {
        crate::jev::JevProvider::OpenRouter => {
            // C2: endpoint is `{jev_url}/decisions` (canonical helper),
            // and the credential resolves by connection id: first
            // openrouter-type connection (sorted), else kind token.
            let conns = connections_of(config);
            let mut ids: Vec<&String> = conns.keys().collect();
            ids.sort();
            let mut conn = "openrouter".to_string();
            for id in ids {
                let ty = conns[id].get("type").and_then(Value::as_str).unwrap_or("");
                if crate::connections::ConnectionKind::parse(ty)
                    == crate::connections::ConnectionKind::OpenRouter
                {
                    conn = id.clone();
                    break;
                }
            }
            Some(JudgeTarget {
                conn,
                conn_type: "openrouter".to_string(),
                model: model.clone(),
                url: settings.jev_endpoint_url(),
                needs_key: true,
                cost_per_call: decision_cost_for(&model, &model),
                allow_remote: true,
            })
        }
        _ => Some(JudgeTarget {
            conn: "local-judge".to_string(),
            conn_type: kind.as_str().to_string(),
            model: model.clone(),
            url,
            needs_key: false,
            cost_per_call: decision_cost_for(&model, &model),
            allow_remote: settings.allow_remote_jev,
        }),
    }
}

/// Benchmark per-decision cost (usd_per_1000_decisions / 1000), if the
/// model is in the bundled JevBench snapshot. `Some(0.0)` is a real
/// free price, distinct from `None` (unpriced).
fn benchmark_decision_cost(model: &str) -> Option<f64> {
    crate::decision_models::benchmark_for(model)
        .and_then(|b| b.usd_per_1000_decisions)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v / 1000.0)
}

/// Per-decision cost for a judge model: benchmark figure when present,
/// else `None` (unpriced). Never a token price.
fn decision_cost_for(model: &str, _row_model: &str) -> Option<f64> {
    benchmark_decision_cost(model)
}

/// Per-decision cost from a listing row: benchmark first, else the
/// token-price sum per 1k decisions (prompt+completion mtok / 1000).
/// A free row (0/0) prices at `Some(0.0)`.
fn decision_cost_for_row(
    row: &crate::decision_models::DecisionRow,
    model: &str,
) -> Option<f64> {
    // Explicit free listing (0/0) is a real zero price and must beat
    // a modeled benchmark figure.
    let prompt = row.prompt_price_per_mtok.filter(|v| v.is_finite() && *v >= 0.0);
    let completion = row.completion_price_per_mtok.filter(|v| v.is_finite() && *v >= 0.0);
    if prompt == Some(0.0) && completion == Some(0.0) {
        return Some(0.0);
    }
    // One-sided zero with the other side absent is also free only when
    // the present side is zero and bench says nothing; covered above.
    if let Some(c) = benchmark_decision_cost(model) {
        return Some(c);
    }
    match (prompt, completion) {
        (Some(p), Some(c)) => Some((p + c) / 1000.0),
        (Some(p), None) => Some(p / 1000.0),
        (None, Some(c)) => Some(c / 1000.0),
        _ => None,
    }
}

/// Per-decision cost from catalog caps: `usd_per_1000_decisions` in
/// caps wins (incl. explicit zero); else benchmark; else token prices.
fn catalog_decision_cost(caps: &Value, model: &str) -> Option<f64> {
    if let Some(v) = caps.get("usd_per_1000_decisions").and_then(Value::as_f64) {
        if v.is_finite() && v >= 0.0 {
            return Some(v / 1000.0);
        }
    }
    benchmark_decision_cost(model)
}

/// Endpoint for a judge connection: OpenRouter Decisions API,
/// Zen/Go systemone inference paths, verbatim custom URLs.
fn judge_url_for(conn_type: &str, base: &str) -> String {
    crate::jev::judge_url_for(conn_type, base)
}

/// Stored credential for one connection (never logged, never echoed).
fn upstream_key(runtime: &crate::proxy::ProxyRuntime, target: &JudgeTarget) -> Option<String> {
    if !target.needs_key {
        // Local judge: explicit `jevApiKey` only, like the internal judge.
        return runtime
            .upstream_keys
            .as_ref()
            .and_then(|k| {
                let cand = Candidate {
                    r: autorouter_core_impl::ModelRef {
                        provider: target.conn.clone(),
                        model: target.model.clone(),
                        variant: None,
                        cost_per_1k: None,
                    },
                    ..Default::default()
                };
                k.upstream_key("jevApiKey", &cand)
            })
            .filter(|s| !trim(s).is_empty());
    }
    runtime
        .upstream_keys
        .as_ref()
        .and_then(|k| {
            let cand = Candidate {
                r: autorouter_core_impl::ModelRef {
                    provider: target.conn.clone(),
                    model: target.model.clone(),
                    variant: None,
                    cost_per_1k: None,
                },
                ..Default::default()
            };
            k.upstream_key(&target.conn, &cand)
        })
        .filter(|s| !trim(s).is_empty())
}

/// Active-judge credential (C2): explicit `jevApiKey` wins, else the
/// target connection's own key (the internal judge's scan). Used only
/// for the active OpenRouter target; other targets use `upstream_key`.
fn active_credential(
    runtime: &crate::proxy::ProxyRuntime,
    target: &JudgeTarget,
    _settings: &crate::config_store::DuskRouterSettings,
) -> Option<String> {
    let explicit = runtime.upstream_keys.as_ref().and_then(|k| {
        let cand = Candidate {
            r: autorouter_core_impl::ModelRef {
                provider: target.conn.clone(),
                model: target.model.clone(),
                variant: None,
                cost_per_1k: None,
            },
            ..Default::default()
        };
        k.upstream_key("jevApiKey", &cand)
    });
    if let Some(k) = explicit.filter(|s| !trim(s).is_empty()) {
        return Some(k);
    }
    upstream_key(runtime, target)
}

/// Explicit `jevApiKey` only (no connection-key fallback), mirroring the
/// internal judge client's fallback resolution (`api.rs`).
fn explicit_jev_key(runtime: &crate::proxy::ProxyRuntime, cand: &Candidate) -> Option<String> {
    runtime
        .upstream_keys
        .as_ref()
        .and_then(|k| k.upstream_key("jevApiKey", cand))
        .filter(|s| !trim(s).is_empty())
}

/// Stored connection key for `id` under a candidate built from the active
/// judge's provider/model — the same lookup `upstream_key` performs for a
/// keyed target (`upstream_keys.upstream_key(id, &cand)`).
fn stored_conn_key(runtime: &crate::proxy::ProxyRuntime, id: &str, cand: &Candidate) -> Option<String> {
    runtime
        .upstream_keys
        .as_ref()
        .and_then(|k| k.upstream_key(id, cand))
        .filter(|s| !trim(s).is_empty())
}

/// One resolved ordered target for the active-alias walk: the display/
/// cost target plus its own resolved credential (never logged). The
/// active primary resolves its key at send time (`key_override: None`),
/// exactly as today; fallbacks carry the shared resolver's key.
struct AliasCandidate {
    target: JudgeTarget,
    /// `None` for the active primary (existing resolution at send time);
    /// `Some(key)` for fallbacks, where `key: None` means send no auth.
    key_override: Option<Option<String>>,
}

fn judge_target_from_fallback(t: &crate::jev::JevModelTarget) -> JudgeTarget {
    let kind = crate::connections::ConnectionKind::parse(&t.conn_type);
    let needs_key = matches!(
        kind,
        crate::connections::ConnectionKind::OpenRouter
            | crate::connections::ConnectionKind::OpenCodeZen
            | crate::connections::ConnectionKind::OpenCodeGo
    ) && t.conn != "local-judge";
    JudgeTarget {
        conn: t.conn.clone(),
        conn_type: t.conn_type.clone(),
        model: t.model.clone(),
        url: t.url.clone(),
        needs_key,
        cost_per_call: t.api_key.as_ref().map(|_| decision_cost_for(&t.model, &t.model)).unwrap_or(None),
        allow_remote: t.allow_remote,
    }
}

/// Ordered active-alias candidates: active judge first, then the saved
/// `duskrouter.jevFallbacks` resolved through the one shared resolver
/// (`jev::resolve_fallback_targets`), de-duplicated by resolved endpoint
/// + model (first wins, mirroring the resolver's own dedupe).
/// One named decision router from `duskrouter.routers.<key>` (Slice
/// N3): its `judge` block shapes a settings snapshot whose primary
/// target + `fallbacks` resolve through the same paths the active
/// judge uses. Sibling N1 validates the stored shape; runtime stays
/// forgiving (unknown fields ignored, bad entries skipped).
struct NamedDecisionRouter {
    /// Slug key as stored (the callable `/v1/systemone` model name).
    key: String,
    /// Settings snapshot carrying the router judge block.
    settings: crate::config_store::DuskRouterSettings,
}

/// All decision routers in `duskrouter.routers`, lowest key first
/// (BTreeMap order over the raw object) for a deterministic listing.
fn named_decision_routers(config: &Value) -> Vec<NamedDecisionRouter> {
    let Some(routers) = config
        .pointer("/duskrouter/routers")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut keys: Vec<&String> = routers.keys().collect();
    keys.sort();
    let mut out: Vec<NamedDecisionRouter> = Vec::new();
    for key in keys {
        let entry = &routers[key];
        if entry.get("kind").and_then(Value::as_str) != Some("decision") {
            continue;
        }
        let Some(judge) = entry.get("judge").and_then(Value::as_object) else {
            continue;
        };
        let field = |name: &str| judge.get(name).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let model = field("model");
        if model.is_empty() {
            continue;
        }
        let mut settings = crate::config_store::DuskRouterSettings::default();
        settings.jev_provider = {
            let p = field("provider");
            if p.is_empty() { "shim".to_string() } else { p }
        };
        settings.jev_name = field("name");
        settings.jev_url = field("url");
        settings.jev_model = model;
        settings.allow_remote_jev = config
            .pointer("/duskrouter/allowRemoteJev")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        settings.local_judge_url = config
            .pointer("/duskrouter/localJudgeUrl")
            .and_then(Value::as_str)
            .unwrap_or(crate::jev::DEFAULT_JEV_URL)
            .to_string();
        if let Some(raw) = judge.get("fallbacks") {
            settings.jev_fallbacks = crate::config_store::parse_jev_fallbacks(Some(raw)).unwrap_or_default();
        }
        out.push(NamedDecisionRouter { key: key.clone(), settings });
    }
    out
}

/// Ordered candidates for one named decision router: its judge
/// primary first, then its own `judge.fallbacks` under the shared
/// resolver — the exact walk `alias_candidates` runs for aliases.
/// No primary (missing URL / failed SSRF gate) → fallbacks only.
fn named_router_candidates(
    runtime: &crate::proxy::ProxyRuntime,
    router: &NamedDecisionRouter,
    config: &Value,
) -> Vec<AliasCandidate> {
    let settings = &router.settings;
    let mut out: Vec<AliasCandidate> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let router_provider = settings.jev_provider_kind();
    if let Some(primary) = active_target(settings, config) {
        seen.insert(crate::rest::target_rest_key(&primary.url, &primary.model));
        out.push(AliasCandidate { target: primary, key_override: None });
    }
    let alias_cand = Candidate {
        r: autorouter_core_impl::ModelRef {
            provider: settings.jev_provider.clone(),
            model: settings.jev_model.clone(),
            variant: None,
            cost_per_1k: None,
        },
        ..Default::default()
    };
    let explicit = explicit_jev_key(runtime, &alias_cand);
    let conns = crate::rest::fallback_conns_from_doc(config, &|id: &str| stored_conn_key(runtime, id, &alias_cand));
    let fallbacks = crate::jev::resolve_fallback_targets(settings, router_provider, explicit.as_deref(), &conns);
    for t in &fallbacks {
        let key = crate::rest::target_rest_key(&t.url, &t.model);
        if !seen.insert(key) {
            continue;
        }
        out.push(AliasCandidate {
            target: judge_target_from_fallback(t),
            key_override: Some(t.api_key.clone()),
        });
    }
    out
}

fn alias_candidates(runtime: &crate::proxy::ProxyRuntime, settings: &crate::config_store::DuskRouterSettings, config: &Value) -> Vec<AliasCandidate> {
    let mut out: Vec<AliasCandidate> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let active_provider = settings.jev_provider_kind();
    if let Some(primary) = active_target(settings, config) {
        seen.insert(crate::rest::target_rest_key(&primary.url, &primary.model));
        out.push(AliasCandidate { target: primary, key_override: None });
    }
    let alias_cand = Candidate {
        r: autorouter_core_impl::ModelRef {
            provider: settings.jev_provider.clone(),
            model: settings.jev_model.clone(),
            variant: None,
            cost_per_1k: None,
        },
        ..Default::default()
    };
    let explicit = explicit_jev_key(runtime, &alias_cand);
    let conns = crate::rest::fallback_conns_from_doc(config, &|id: &str| stored_conn_key(runtime, id, &alias_cand));
    let fallbacks = crate::jev::resolve_fallback_targets(settings, active_provider, explicit.as_deref(), &conns);
    for t in &fallbacks {
        let key = crate::rest::target_rest_key(&t.url, &t.model);
        if !seen.insert(key) {
            continue;
        }
        out.push(AliasCandidate {
            target: judge_target_from_fallback(t),
            key_override: Some(t.api_key.clone()),
        });
    }
    out
}

/// Balanced pick among identical-model targets (chat parity):
/// weights come from the stored allowance windows
/// (`store::allowance_entry` → tightest remaining) scaled by the
/// configured sibling weights; `failover` profile pins the chosen
/// account. Unknown/stale windows weigh 1.0; exhausted/rejected
/// weigh 0 and are skipped. Deterministic tie-break by conn id.
fn ordered_targets(
    runtime: &crate::proxy::ProxyRuntime,
    config: &Value,
    mut targets: Vec<JudgeTarget>,
) -> Vec<JudgeTarget> {
    if targets.len() <= 1 {
        return targets;
    }
    let profile = crate::connections::normalize_load_balance_profile(
        config
            .pointer("/duskrouter/loadBalanceProfile")
            .and_then(Value::as_str)
            .unwrap_or("balanced"),
    );
    let model = targets[0].model.clone();
    let weights = crate::connections::sibling_share_weights(config);
    let now_ms = crate::upstream::now_ms() as i64;
    let go_weights = {
        let store = runtime.store.as_ref();
        let mut doc = json!({
            "loadBalanceProfile": profile,
            "providers": {},
            "usage": {},
        });
        let mut any = false;
        if let Some(store) = store {
            let mut providers = serde_json::Map::new();
            let mut usage = serde_json::Map::new();
            for t in &targets {
                if crate::connections::ConnectionKind::parse(&t.conn_type).is_go() {
                    providers.insert(t.conn.clone(), json!({"plan": "go", "planScale": 1.0}));
                    if let Ok(entry) = store.allowance_entry(&t.conn) {
                        if entry.get("remaining").and_then(Value::as_object).is_some_and(|m| !m.is_empty()) {
                            usage.insert(t.conn.clone(), entry);
                            any = true;
                        }
                    }
                }
            }
            doc["providers"] = Value::Object(providers);
            doc["usage"] = Value::Object(usage);
        }
        if any {
            crate::connections::go_share_weights(&doc, &model, None, now_ms)
        } else {
            std::collections::BTreeMap::new()
        }
    };
    let weight_of = |t: &JudgeTarget| -> f64 {
        if crate::connections::ConnectionKind::parse(&t.conn_type).is_go() {
            if let Some(w) = go_weights.get(&t.conn).copied().filter(|w| w.is_finite()) {
                return w;
            }
            // Go account with no fresh window: unknown, weigh 1× sibling.
        }
        weights.get(&t.conn).copied().filter(|w| w.is_finite() && *w > 0.0).unwrap_or(1.0)
    };
    if profile == "failover" {
        let go_ids: Vec<String> = targets
            .iter()
            .filter(|t| crate::connections::ConnectionKind::parse(&t.conn_type).is_go())
            .map(|t| t.conn.clone())
            .collect();
        let chosen = crate::connections::failing_over_account(
            config,
            go_ids.iter().map(String::as_str).collect(),
        );
        if let Some(chosen) = chosen {
            if let Some(pos) = targets.iter().position(|t| t.conn == chosen) {
                let first = targets.remove(pos);
                targets.insert(0, first);
            }
        }
        return targets;
    }
    // Balanced: highest weight first (stable, conn-id tie-break).
    let mut weighted: Vec<(f64, JudgeTarget)> =
        targets.into_iter().map(|t| (weight_of(&t), t)).collect();
    weighted.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.conn.cmp(&b.1.conn))
    });
    weighted.retain(|(w, _)| *w > 0.0);
    weighted.into_iter().map(|(_, t)| t).collect()
}

/// Catalog judge rows for `model` (exact id match on live
/// connections). Returns targets in conn order; ordering by the
/// balanced rule happens in `ordered_targets`.
fn catalog_targets(
    runtime: &crate::proxy::ProxyRuntime,
    config: &Value,
    model: &str,
) -> Vec<JudgeTarget> {
    let Some(catalog) = runtime.catalog.clone() else {
        return Vec::new();
    };
    let conns = connections_of(config);
    let mut out: Vec<JudgeTarget> = Vec::new();
    for row in catalog.catalog_page(model, None, 50) {
        if row.model != model {
            continue;
        }
        let Some(entry) = conns.get(&row.conn) else { continue };
        let ty = conn_type_of(entry);
        let kind = crate::connections::ConnectionKind::parse(&ty);
        if !matches!(
            kind,
            crate::connections::ConnectionKind::OpenRouter
                | crate::connections::ConnectionKind::OpenCodeZen
        ) {
            continue;
        }
        let base = conn_base(
            entry.get("baseUrl").and_then(Value::as_str),
            kind,
        );
        if base.is_empty() {
            continue;
        }
        let caps: Value = row
            .caps_extra_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or(Value::Null);
        out.push(JudgeTarget {
            conn: row.conn.clone(),
            conn_type: ty.clone(),
            model: model.to_string(),
            url: judge_url_for(&ty, &base),
            needs_key: true,
            cost_per_call: catalog_decision_cost(&caps, model),
            allow_remote: true,
        });
    }
    out.sort_by(|a, b| a.conn.cmp(&b.conn));
    out
}

/// Live-listing cache: provider → judge model ids (from the copied
/// decision-models parser, provider-marked rows only).
struct ListingCache {
    key: String,
    fetched_at: std::time::Instant,
    rows: Vec<JudgeTarget>,
}

static LISTING_CACHE: OnceLock<Mutex<Option<ListingCache>>> = OnceLock::new();

/// Test-only namespace generation: bumping it on `clear_listing_cache_for_test`
/// isolates each test's cached rows from in-flight fetches aborted by a prior
/// test (wiremock recycles loopback ports).
#[cfg(test)]
static LISTING_CACHE_TEST_SALT: AtomicU64 = AtomicU64::new(0);

fn listing_cache() -> &'static Mutex<Option<ListingCache>> {
    LISTING_CACHE.get_or_init(|| Mutex::new(None))
}

/// Single-flight for listing discovery (I2): one fetch per cache miss;
/// concurrent cold requests wait for the leader's rows instead of
/// re-fetching serially. Guard drops the lock on return.
static LISTING_FETCH_GUARD: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn listing_fetch_guard() -> &'static tokio::sync::Mutex<()> {
    LISTING_FETCH_GUARD.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Fetch one listing payload SSRF-pinned (same posture as the
/// decision tab): connection URL validation, pinned resolution,
/// no redirects, no proxy env, capped body.
async fn fetch_listing_json(url: &str, api_key: Option<&str>) -> Result<Value, String> {
    crate::ssrf::validate_connection_url(url)?;
    let (host, addrs) = crate::ssrf::resolve_and_pin(url, true).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .user_agent("node-fetch/2.6.9")
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(crate::decision_models::LISTING_TIMEOUT)
        .resolve_to_addrs(&host, &addrs)
        .build()
        .map_err(|_| "listing client build failed".to_string())?;
    let mut req = client.get(url);
    if let Some(k) = api_key.map(trim).filter(|s| !s.is_empty()) {
        req = req.bearer_auth(k);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("listing fetch failed ({})", if e.is_timeout() { "timeout" } else { "transport" }))?;
    if !resp.status().is_success() {
        return Err(format!("listing HTTP {}", resp.status().as_u16()));
    }
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "listing body read failed".to_string())?;
        if buf.len() + chunk.len() > MAX_LISTING_BYTES {
            return Err("listing body too large".to_string());
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|_| "listing body not JSON".to_string())
}

/// Cache key for discovered rows: configured connection ids +
/// bases + active judge + local judge URL, so two configs (and
/// parallel tests with different mocks) never share another
/// config's listings.
fn listing_cache_key(config: &Value, settings: &crate::config_store::DuskRouterSettings) -> String {
    let conns = connections_of(config);
    let mut parts: Vec<String> = conns
        .iter()
        .map(|(id, e)| {
            format!(
                "{id}={}|{}",
                e.get("type").and_then(Value::as_str).unwrap_or(""),
                e.get("baseUrl").and_then(Value::as_str).unwrap_or("")
            )
        })
        .collect();
    parts.sort();
    #[cfg(test)]
    let salt = format!("|t{}", LISTING_CACHE_TEST_SALT.load(Ordering::Relaxed));
    #[cfg(not(test))]
    let salt = "";
    format!(
        "{}|{}|{}|{}|{}{}",
        parts.join(","),
        settings.jev_url,
        settings.jev_model,
        settings.jev_provider,
        settings.local_judge_url,
        salt
    )
}

/// Judge targets from live listings (OpenRouter decisions filter,
/// Zen/Go models, local judge `/v1/models`), mapped onto
/// configured connections. Cached per config key for
/// `LISTING_CACHE_TTL`.
async fn discovered_targets(
    runtime: &crate::proxy::ProxyRuntime,
    config: &Value,
    settings: &crate::config_store::DuskRouterSettings,
) -> Vec<JudgeTarget> {
    let cache_key = listing_cache_key(config, settings);
    {
        let guard = listing_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = guard.as_ref() {
            if c.key == cache_key && c.fetched_at.elapsed() < LISTING_CACHE_TTL {
                return c.rows.clone();
            }
        }
    }
    // Single-flight (I2): one in-flight fetch per process; concurrent
    // cold requests wait, then re-check the cache.
    let _fetch_guard = listing_fetch_guard().lock().await;
    {
        let guard = listing_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = guard.as_ref() {
            if c.key == cache_key && c.fetched_at.elapsed() < LISTING_CACHE_TTL {
                return c.rows.clone();
            }
            // Negative cache: a recent failed/empty fetch serves stale
            // rows (if any) without re-stalling this request.
            if c.key == cache_key && c.fetched_at.elapsed() < LISTING_FAILURE_TTL {
                return Vec::new();
            }
        }
    }
    let conns = connections_of(config);
    let key_for = |id: &str| -> Option<String> {
        upstream_key(runtime, &JudgeTarget {
            conn: id.to_string(),
            conn_type: String::new(),
            model: String::new(),
            url: String::new(),
            needs_key: true,
            cost_per_call: None,
            allow_remote: true,
        })
    };
    let connected: std::collections::BTreeMap<String, bool> = conns
        .iter()
        .map(|(_id, entry)| {
            let kind = crate::connections::ConnectionKind::parse(&conn_type_of(entry));
            (kind.as_str().to_string(), true)
        })
        .collect();
    let input = crate::decision_models::DecisionModelsInput {
        settings: settings.clone(),
        connected_providers: connected.clone(),
        clock: None, listing_budget: None,
    };
    // I3: per-connection sources keyed by connection id (never kind token).
    let sources = crate::decision_models::default_listing_sources_for_conns(
        settings,
        &conns,
        &|id: &str| key_for(id),
    );
    // Zen/Go listings need their connection bases, not the canned
    // public URLs, when a mock/custom base is configured. Each source
    // rewrites against its OWN connection's base (never another's).
    let mut sources = sources;
    for src in &mut sources {
        let want_kind = match src.provider.as_str() {
            "openrouter" => Some(crate::connections::ConnectionKind::OpenRouter),
            "opencode-zen" => Some(crate::connections::ConnectionKind::OpenCodeZen),
            "opencode-go" => Some(crate::connections::ConnectionKind::OpenCodeGo),
            _ => None,
        };
        if let Some(kind) = want_kind {
            let (entry_for_base, is_own) = match src.connection_id.as_deref() {
                Some(cid) => (conns.get(cid), true),
                None => (conns
                    .iter()
                    .find(|(_, e)| crate::connections::ConnectionKind::parse(&conn_type_of(e)) == kind)
                    .map(|(_, e)| e), false),
            };
            let _ = is_own;
            if let Some(entry) = entry_for_base {
                let base = conn_base(entry.get("baseUrl").and_then(Value::as_str), kind);
                if !base.is_empty() && !base.contains("opencode.ai") {
                    let mut cfg = crate::connections::connection_defaults("", &kind);
                    cfg = crate::connections::with_base_url(cfg, &base);
                    src.listing_url = match kind {
                        crate::connections::ConnectionKind::OpenRouter => {
                            format!("{}/models?output_modalities=decisions", base.trim_end_matches('/'))
                        }
                        _ => cfg.models_url.clone(),
                    };
                }
            }
        }
    }
    // decision_models::build_decision_models has its own process-global
    // listing cache keyed by URL; salt every fetch URL after all rewrites
    // so an aborted prior test on a recycled port cannot poison this one.
    #[cfg(test)]
    for src in &mut sources {
        let sep = if src.listing_url.contains('?') { '&' } else { '?' };
        src.listing_url.push_str(&format!(
            "{sep}__dusk_test_gen={}",
            LISTING_CACHE_TEST_SALT.load(Ordering::Relaxed)
        ));
    }
    let mut data = crate::decision_models::build_decision_models(&input, &sources).await;
    let now_ms = crate::upstream::now_ms() as i64;
    data.rows.retain(|r| row_zen_entitled(r, config, runtime.store.as_deref(), now_ms));
    // Per-connection forceZdr overrides and local/private bases are
    // visible only in the merged doc; stamp before deriving targets.
    for r in &mut data.rows {
        if let Some(cid) = r.connection_id.as_deref() {
            r.zdr_private = crate::catalog::zdr_private_for_conn_doc(config, cid);
        }
    }
    let mut out: Vec<JudgeTarget> = Vec::new();
    for row in &data.rows {
        let (conn_id, conn_type, needs_key) = match row.provider.as_str() {
            "openrouter" => {
                // Per-connection rows carry their connection id; legacy
                // kind rows map to the first openrouter connection.
                if let Some(cid) = row.connection_id.as_deref() {
                    match conns.get(cid) {
                        Some(entry) => (cid.to_string(), conn_type_of(entry), true),
                        None => continue,
                    }
                } else {
                    let id = conns
                        .iter()
                        .find(|(_, e)| crate::connections::ConnectionKind::parse(&conn_type_of(e)) == crate::connections::ConnectionKind::OpenRouter)
                        .map(|(id, _)| id.clone());
                    match id {
                        Some(id) => (id, "openrouter".to_string(), true),
                        None => continue,
                    }
                }
            }
            "opencode-zen" | "opencode-go" => {
                if let Some(cid) = row.connection_id.as_deref() {
                    match conns.get(cid) {
                        Some(entry) => (cid.to_string(), conn_type_of(entry), true),
                        None => continue,
                    }
                } else {
                    let kind = if row.provider == "opencode-zen" {
                        crate::connections::ConnectionKind::OpenCodeZen
                    } else {
                        crate::connections::ConnectionKind::OpenCodeGo
                    };
                    let found = conns
                        .iter()
                        .find(|(_, e)| crate::connections::ConnectionKind::parse(&conn_type_of(e)) == kind)
                        .map(|(id, e)| (id.clone(), conn_type_of(e)));
                    match found {
                        Some((id, ty)) => (id, ty, true),
                        None => continue,
                    }
                }
            }
            "local-judge" => ("local-judge".to_string(), "shim".to_string(), false),
            other => {
                // Configured connection id rows (custom base URLs).
                match conns.get(other) {
                    Some(entry) => (other.to_string(), conn_type_of(entry), true),
                    None => continue,
                }
            }
        };
        let entry = conns.get(&conn_id);
        let base = match (&conn_id[..], row.provider.as_str()) {
            ("local-judge", _) => {
                // Configured local-judge endpoint (localJudgeUrl under an
                // OpenRouter primary; otherwise jevUrl).
                crate::decision_models::local_judge_endpoint_url(settings).unwrap_or_default()
            }
            _ => {
                let kind = crate::connections::ConnectionKind::parse(&conn_type);
                conn_base(entry.and_then(|e| e.get("baseUrl")).and_then(Value::as_str), kind)
            }
        };
        if base.is_empty() {
            continue;
        }
        let url = if conn_id == "local-judge" {
            base.clone()
        } else {
            judge_url_for(&conn_type, &base)
        };
        out.push(JudgeTarget {
            conn: conn_id.clone(),
            conn_type,
            model: row.model_id.clone(),
            url,
            needs_key,
            cost_per_call: decision_cost_for_row(row, &row.model_id),
            allow_remote: conn_id != "local-judge" || settings.allow_remote_jev,
        });
    }
    if let Ok(mut slot) = listing_cache().lock() {
        *slot = Some(ListingCache {
            key: cache_key.clone(),
            fetched_at: std::time::Instant::now(),
            rows: out.clone(),
        });
    }
    out
}

/// Parse `provider/model` pin: returns `(Some(prefix), model)` when
/// the head names a configured connection id or a judge kind token.
fn split_provider_pin<'a>(requested: &'a str, config: &Value) -> (Option<String>, &'a str) {
    let Some((head, tail)) = trim(requested).split_once('/') else {
        return (None, requested);
    };
    if tail.is_empty() {
        return (None, requested);
    }
    let conns = connections_of(config);
    if conns.contains_key(head) {
        return (Some(head.to_string()), tail);
    }
    let kind = crate::connections::ConnectionKind::parse(head);
    let is_kind_token = matches!(
        kind,
        crate::connections::ConnectionKind::OpenRouter
            | crate::connections::ConnectionKind::OpenCodeZen
            | crate::connections::ConnectionKind::OpenCodeGo
    ) && (head.eq_ignore_ascii_case(kind.as_str())
        || head.eq_ignore_ascii_case("go")
        || head.eq_ignore_ascii_case("zen"));
    if is_kind_token {
        return (Some(head.to_string()), tail);
    }
    if head.eq_ignore_ascii_case("local-judge") || head.eq_ignore_ascii_case("shim") || head.eq_ignore_ascii_case("custom") {
        return (Some(head.to_string()), tail);
    }
    (None, requested)
}

fn pin_matches(target: &JudgeTarget, pin: &str) -> bool {
    if target.conn.eq_ignore_ascii_case(pin) {
        return true;
    }
    let kind = crate::connections::ConnectionKind::parse(&target.conn_type);
    kind.as_str().eq_ignore_ascii_case(pin)
        || (kind == crate::connections::ConnectionKind::OpenCodeGo && pin.eq_ignore_ascii_case("go"))
        || (kind == crate::connections::ConnectionKind::OpenCodeZen && pin.eq_ignore_ascii_case("zen"))
        || target.conn_type.eq_ignore_ascii_case(pin)
}

/// Resolve the ordered judge targets for one request. `requested`
/// is the raw `model` field (missing/alias already normalized by
/// the caller into `requested_model` + `pin`).
async fn resolve_targets(
    runtime: &crate::proxy::ProxyRuntime,
    config: &Value,
    settings: &crate::config_store::DuskRouterSettings,
    requested_model: &str,
    pin: Option<String>,
) -> Vec<JudgeTarget> {
    if is_active_judge_alias(requested_model) && pin.is_none() {
        if let Some(t) = active_target(settings, config) {
            return vec![t];
        }
        return Vec::new();
    }
    let model = requested_model;
    let mut targets = catalog_targets(runtime, config, model);
    if targets.is_empty() {
        let discovered = discovered_targets(runtime, config, settings).await;
        targets = discovered
            .into_iter()
            .filter(|t| t.model == model)
            .collect();
    }
    if let Some(pin) = &pin {
        targets.retain(|t| pin_matches(t, pin));
    }
    if targets.is_empty() {
        return targets;
    }
    // De-duplicate identical (conn, model, url) rows.
    let mut seen: Vec<String> = Vec::new();
    targets.retain(|t| {
        let key = format!("{}|{}|{}", t.conn, t.model, t.url);
        if seen.contains(&key) {
            false
        } else {
            seen.push(key);
            true
        }
    });
    ordered_targets(runtime, config, targets)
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

/// Chat-parity error classification from a bounded upstream body
/// (I1): retired-model 400s and Go session/entitlement map to
/// fallback classes instead of stopping the walk as BadRequest.
fn class_for_body(status: u16, body: &[u8]) -> ErrorClass {
    if (413..=499).contains(&status) && status != 401 && status != 403 && status != 404 && status != 408 && status != 429 {
        // Keep the status-only BadRequest for ordinary 4xx shapes,
        // but let walk classification win on retired/no-route wording.
        let text = String::from_utf8_lossy(body);
        let class = upstream::classify_walk_error(status, &text);
        if class != ErrorClass::BadRequest {
            return class;
        }
        return ErrorClass::BadRequest;
    }
    let text = String::from_utf8_lossy(body);
    upstream::classify_walk_error(status, &text)
}

/// Generic (no-bleed) error message for an upstream failure: fixed
/// string, never the upstream body text.
fn error_body_message(status: u16, _body: &[u8]) -> String {
    format!("upstream request failed with status {status}")
}

/// Read one judge response body under a single total deadline (C3):
/// send + body share `ATTEMPT_TIMEOUT`, so a slowly dripping answer
/// fails bounded instead of holding the handler indefinitely.
///
/// `key_override`: outer `None` = existing key resolution (explicit-model
/// walk and the active primary); `Some(Some(k))` = send exactly that key
/// (fallback targets use only their own connection key); `Some(None)` =
/// send no Authorization header (a local fallback under an OpenRouter
/// active judge, where the explicit `jevApiKey` must never apply).
async fn post_judge_once_with_deadline(
    runtime: &crate::proxy::ProxyRuntime,
    target: &JudgeTarget,
    body: &Value,
    deadline: tokio::time::Instant,
    key_override: Option<Option<String>>,
) -> Result<Vec<u8>, UpstreamError> {
    let inner = async {
        // SSRF/LAN gates and pinned client (connection-time checks,
        // no deadline breach possible before send).
        crate::ssrf::validate_connection_url(&target.url)
            .map_err(|_| UpstreamError::new(ErrorClass::Connect, "upstream blocked: ssrf policy"))?;
        let client = if target.allow_remote {
            upstream::pinned_http_client_for_url(&target.url).await?
        } else {
            upstream::pinned_http_client_for_url_local(&target.url).await?
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            "user-agent",
            HeaderValue::from_static("node-fetch/2.6.9"),
        );
        let kind = crate::connections::ConnectionKind::parse(&target.conn_type);
        if kind.is_opencode() {
            // `relay_headers` intentionally empty: caller identity
            // headers never reach the judge (M2). Free Zen/Go models
            // would relay verbatim if threaded — never thread them here.
            let ctx = crate::pipeline::SessionContext {
                router_key: "systemone".to_string(),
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
        // Active OpenRouter judge tries explicit jevApiKey first.
        // A `Some(..)` override (alias fallbacks) never resolves here, so a
        // local/custom key can never leak to OpenRouter/Zen or cross-wise.
        let key = match &key_override {
            Some(inner) => inner.clone(),
            None if target.needs_key
                && crate::connections::ConnectionKind::parse(&target.conn_type)
                    == crate::connections::ConnectionKind::OpenRouter
                && target.model == target.model =>
            {
                // Only the active target carries the kind token conn check is
                // unnecessary: `active_credential` is cheap and safe here.
                active_credential(runtime, target, &crate::config_store::DuskRouterSettings::default())
                    .or_else(|| upstream_key(runtime, target))
            }
            None => upstream_key(runtime, target),
        };
        if let Some(key) = key {
            if let Ok(v) = HeaderValue::from_str(&format!("Bearer {key}")) {
                headers.insert("authorization", v);
            }
        }
        let resp = client
            .post(&target.url)
            .headers(headers)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                let class = if e.is_timeout() { ErrorClass::Timeout } else { ErrorClass::Connect };
                UpstreamError::new(class, "upstream systemone request failed")
            })?;
        let status = resp.status().as_u16();
        let retry_after_s = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|s| s.min(crate::limits::MAX_STATED_RESET_SECS));
        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| UpstreamError::new(ErrorClass::Stream, "upstream body failed"))?;
            if buf.len() + chunk.len() > MAX_ANSWER_BYTES {
                return Err(UpstreamError::new(ErrorClass::Stream, "upstream response exceeded size cap"));
            }
            buf.extend_from_slice(&chunk);
        }
        if !(200..300).contains(&status) {
            let class = class_for_body(status, &buf);
            let mut err = UpstreamError::at(status, class, error_body_message(status, &buf));
            err.retry_after_s = retry_after_s;
            return Err(err);
        }
        Ok(buf)
    };
    match tokio::time::timeout_at(deadline, inner).await {
        Ok(r) => r,
        Err(_) => Err(UpstreamError::new(ErrorClass::Timeout, "upstream systemone request timed out")),
    }
}

/// One decision row per systemone request when a store exists.
/// Only model/provider/attempt classes/latency/cost scalars are
/// recorded — never state, questions or answers (rows carry no
/// free-text content columns by construction here).
fn record_systemone_row(
    runtime: &crate::proxy::ProxyRuntime,
    requested: &str,
    served: Option<&JudgeTarget>,
    key_id: Option<String>,
    errors: &[UpstreamError],
    sends: usize,
    latency_ms: u64,
    cost_usd: Option<f64>,
    attempts: &[Value],
    rule: Option<&'static str>,
) {
    let Some(store) = runtime.store.as_ref() else { return };
    let last_class = errors.last().map(|e| e.class);
    let attempts = json!({
        "systemone": true,
        "attempts": attempts,
        "sends": sends,
        "latencyMs": latency_ms,
    });
    let input = crate::pipeline::SettlementInput {
        now_ms: crate::upstream::now_ms(),
        request_id: format!(
            "systemone-{}-{}",
            crate::upstream::now_ms(),
            ROW_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ),
        session_id: None,
        router_key: "systemone".to_string(),
        model_requested: Some(requested.to_string()),
        served: served.map(|t| autorouter_core_impl::ModelRef {
            provider: t.conn.clone(),
            model: t.model.clone(),
            variant: None,
            cost_per_1k: None,
        }),
        hypothetical: None,
        baseline_ref: None,
        tier: Some("systemone".to_string()),
        cause: Some("systemone".to_string()),
        rule: rule.map(|r| r.to_string()),
        jev_ms: Some(latency_ms as i64),
        overhead_ms: None,
        ttft_ms: Some(latency_ms as i64),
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
        key_id: key_id.clone(),
        claude_usage: None,
        parent_session_id: None,
        is_child: None,
        purpose: Some("systemone".to_string()),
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
        upstream_cost_usd: cost_usd,
        go_plan: None,
        is_claude: false,
        is_trial: None,
        trial_propensity: None,
        jev_capture: None,
        ..Default::default()
    };
    let _ = crate::pipeline::settle_decision(
        store,
        crate::pipeline::build_decision_row(&input, &Default::default()),
    );
    // Key-spend parity with chat settles (records both bases).
    // Served calls accrue their priced cost; unpriced served calls
    // record nothing (never a fabricated zero that would trip caps).
    // Failed calls (served None) never record spend.
    if served.is_some() {
        if let (Some(key_id), Some(ks)) = (key_id, runtime.key_store.as_ref()) {
            if let Some(cost) = cost_usd.filter(|c| c.is_finite() && *c >= 0.0) {
                let _ = ks.record_spend(&key_id, cost, cost);
            }
        }
    }
}

/// Typed judge failure: OpenAI-style error, no secrets, no upstream
/// body text. Maps like the chat walk's exhaustion response.
fn judge_failure(errors: &[UpstreamError]) -> Response {
    if errors.is_empty() {
        return provider_error(StatusCode::SERVICE_UNAVAILABLE);
    }
    // All-limited with a stated reset mirrors the chat exhaustion rule.
    let stated: Vec<u64> = errors.iter().filter_map(|e| e.retry_after_s).collect();
    let all_limited = errors.iter().all(|e| {
        e.retry_after_s.is_some()
            && matches!(e.class, ErrorClass::RateLimited | ErrorClass::Quota)
    });
    if all_limited && !stated.is_empty() {
        let earliest = stated.iter().min().copied().unwrap_or(1).max(1);
        let reset_ms = crate::upstream::now_ms().saturating_add(earliest.saturating_mul(1000));
        let mut resp = error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "all_models_unavailable",
            &format!(
                "all systemone providers are rate-limited; earliest reset at {} (US Eastern)",
                crate::upstream::format_eastern_ms(reset_ms)
            ),
        );
        if let Ok(v) = HeaderValue::from_str(&earliest.to_string()) {
            resp.headers_mut().insert("retry-after", v);
        }
        return resp;
    }
    if errors.iter().any(|e| e.class == ErrorClass::BadRequest) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "upstream_bad_request",
            "upstream systemone provider rejected the request",
        );
    }
    if errors.iter().all(|e| e.class == ErrorClass::ModelUnavailable) {
        return error_response(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "model_unavailable",
            "model unavailable at upstream systemone provider",
        );
    }
    if errors.iter().all(|e| e.class == ErrorClass::Auth) {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "systemone_unavailable",
            "upstream systemone provider authentication failed",
        );
    }
    provider_error(StatusCode::SERVICE_UNAVAILABLE)
}

fn unknown_model_response(model: &str) -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        "model_not_found",
        &format!("unknown systemone model `{model}`"),
    )
}

fn unconnected_response(requested: &str) -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        "model_not_found",
        &format!(
            "no connected systemone provider serves `{requested}`; connect the provider in DuskRouter or omit the provider prefix"
        ),
    )
}

/// One judge POST under the total attempt deadline (C3). Kept as the
/// single entry point the handler calls.
async fn post_judge_once(
    runtime: &crate::proxy::ProxyRuntime,
    target: &JudgeTarget,
    body: &Value,
) -> Result<Vec<u8>, UpstreamError> {
    post_judge_once_with_deadline(runtime, target, body, tokio::time::Instant::now() + ATTEMPT_TIMEOUT, None).await
}

/// Judge model objects for `GET /v1/models`: catalog judge rows
/// (stamped `"api": "systemone"` by the catalog parser) plus the
/// active judge, marked so clients route them to `/v1/systemone`
/// instead of chat. Pure over the catalog snapshot (no live fetch
/// on the models hot path — discovery happens on POST).
pub(crate) fn judge_model_objects(
    runtime: &crate::proxy::ProxyRuntime,
    config: &Value,
    settings: &crate::config_store::DuskRouterSettings,
) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let push = |out: &mut Vec<Value>, seen: &mut std::collections::HashSet<String>, id: &str, conn: Option<&str>| {
        if !seen.insert(id.to_string()) {
            return;
        }
        let mut obj = json!({
            "id": id,
            "object": "model",
            "created": crate::upstream::now_ms() / 1000,
            "owned_by": "openai",
            "api": "systemone",
            "systemone": true,
        });
        if let Some(c) = conn {
            obj["provider"] = json!(c);
        }
        out.push(obj);
    };
    if let Some(catalog) = runtime.catalog.clone() {
        let conns = connections_of(config);
        // catalog_page caps at 50 rows (I4): page per connection so a
        // judge-only listing past 50 rows is not silently truncated.
        let mut all_rows: Vec<crate::store::CatalogRow> = Vec::new();
        for (cid, _) in &conns {
            all_rows.extend(catalog.catalog_page("", Some(cid), 500));
        }
        if all_rows.is_empty() {
            all_rows = catalog.catalog_page("", None, 50);
        }
        for row in &all_rows {
            let caps: Value = row
                .caps_extra_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or(Value::Null);
            if caps.get("api").and_then(Value::as_str) != Some("systemone") {
                continue;
            }
            let Some(entry) = conns.get(&row.conn) else { continue };
            let kind = crate::connections::ConnectionKind::parse(&conn_type_of(entry));
            if !matches!(
                kind,
                crate::connections::ConnectionKind::OpenRouter
                    | crate::connections::ConnectionKind::OpenCodeZen
            ) {
                continue;
            }
            push(&mut out, &mut seen, &row.model, Some(&row.conn));
        }
    }
    // Cached live-listing rows (populated by POST discovery),
    // only when they belong to THIS config's cache key.
    {
        let key = listing_cache_key(config, settings);
        let guard = listing_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = guard.as_ref() {
            if c.key == key {
                for t in &c.rows {
                    push(&mut out, &mut seen, &t.model, Some(&t.conn));
                }
            }
        }
    }
    // The active judge is always listed (it may have no catalog row).
    if let Some(t) = active_target(settings, config) {
        push(&mut out, &mut seen, &t.model, Some(&t.conn));
    }
    // Named decision routers list beside the active judge under their
    // slug key (Slice N3), same canonical grouped shape.
    for router in named_decision_routers(config) {
        push(&mut out, &mut seen, &router.key, None);
    }
    out
}

/// `POST /v1/systemone` handler. Bearer/budget/body-cap layers run
/// before this (shared `/v1/*` middleware); the body arrives as
/// `BufferedBody` like the audio routes.
pub async fn handle_systemone(
    state: axum::extract::State<crate::AppState>,
    req: Request<Body>,
) -> Response {
    let config = state.config_value();
    let runtime = state.proxy_runtime();
    let key_id = grant_key_id(&req);
    let started = std::time::Instant::now();
    let settings = match crate::config_store::build_runtime(&config.to_string()) {
        Ok(rt) => rt.duskrouter,
        Err(_) => crate::config_store::DuskRouterSettings::default(),
    };

    if let Err(resp) = check_budget(&req, &runtime) {
        record_systemone_row(
            &runtime,
            "",
            None,
            key_id,
            &[UpstreamError::new(ErrorClass::Quota, "budget exceeded")],
            0,
            started.elapsed().as_millis() as u64,
            None,
            &[],
            None,
        );
        return resp;
    }

    let body_bytes = buffered_body(&req);
    let body: Value = match serde_json::from_slice::<Value>(&body_bytes) {
        Ok(v) if v.is_object() => v,
        _ => {
            record_systemone_row(
                &runtime,
                "",
                None,
                key_id,
                &[UpstreamError::new(ErrorClass::BadRequest, "request body must be a JSON object")],
                0,
                started.elapsed().as_millis() as u64,
                None,
                &[],
                None,
            );
            return bad_request("request body must be a JSON object");
        }
    };
    let Some(state_value) = body.get("state").cloned() else {
        record_systemone_row(
            &runtime,
            "",
            None,
            key_id,
            &[UpstreamError::new(ErrorClass::BadRequest, "`state` required")],
            0,
            started.elapsed().as_millis() as u64,
            None,
            &[],
            None,
        );
        return bad_request("`state` required");
    };
    let Some(questions) = body.get("questions").cloned() else {
        record_systemone_row(
            &runtime,
            "",
            None,
            key_id,
            &[UpstreamError::new(ErrorClass::BadRequest, "`questions` required")],
            0,
            started.elapsed().as_millis() as u64,
            None,
            &[],
            None,
        );
        return bad_request("`questions` required");
    };
    if !questions.is_object() {
        record_systemone_row(
            &runtime,
            "",
            None,
            key_id,
            &[UpstreamError::new(ErrorClass::BadRequest, "`questions` must be an object")],
            0,
            started.elapsed().as_millis() as u64,
            None,
            &[],
            None,
        );
        return bad_request("`questions` must be an object");
    }
    let requested_raw = body
        .get("model")
        .and_then(Value::as_str)
        .map(trim)
        .unwrap_or("")
        .to_string();
    let (pin, model_part) = split_provider_pin(&requested_raw, &config);
    let effective_model = if is_active_judge_alias(model_part) {
        trim(&settings.jev_model).to_string()
    } else {
        model_part.to_string()
    };

    // Alias requests resolve through the active target directly
    // (C2 masking): catalog/discovery would hide a broken active
    // endpoint/credential. Concrete models use catalog/discovery.
    // Alias path additionally walks the saved judge fallbacks under the
    // shared rest tracker and one 30 s budget (Task 4).
    let is_alias = is_active_judge_alias(model_part) && pin.is_none();
    // Named decision router (Slice N3): a bare slug naming a
    // `duskrouter.routers.<key>` decision router resolves through that
    // router's own judge block + fallbacks, exactly like the alias walk.
    // A `provider/model` pin never names a router.
    let named_router: Option<NamedDecisionRouter> = if pin.is_none() && !is_alias {
        named_decision_routers(&config)
            .into_iter()
            .find(|r| r.key.eq_ignore_ascii_case(model_part))
    } else {
        None
    };
    let is_named = named_router.is_some();
    // Targets paired with their key override (alias fallbacks). The
    // explicit-model path keeps the existing plain catalog/discovery walk
    // with outer-`None` (existing key resolution) for every target.
    let mut candidates: Vec<(JudgeTarget, Option<Option<String>>)> = if is_alias {
        alias_candidates(&runtime, &settings, &config)
            .into_iter()
            .map(|c| (c.target, c.key_override))
            .collect()
    } else if let Some(router) = &named_router {
        named_router_candidates(&runtime, router, &config)
            .into_iter()
            .map(|c| (c.target, c.key_override))
            .collect()
    } else {
        resolve_targets(&runtime, &config, &settings, &effective_model, pin.clone())
            .await
            .into_iter()
            .map(|t| (t, None))
            .collect()
    };
    // Per-key model gate (12-28): unticked judge targets never serve.
    // Applies to alias + fallback targets exactly as to explicit targets:
    // run the existing gate over the paired targets, then keep each key
    // override aligned with its surviving target (gate preserves order).
    {
        let plain: Vec<JudgeTarget> = candidates.iter().map(|(t, _)| t.clone()).collect();
        match filter_judge_targets(&req, &requested_raw, &effective_model, plain) {
            Ok(kept) => {
                // Survivors are a subsequence in order; recover their
                // original indices by (conn, model, url) identity, greedy.
                let mut idxs: Vec<usize> = Vec::with_capacity(kept.len());
                let mut from = 0usize;
                for k in &kept {
                    let mut found = from;
                    while found < candidates.len()
                        && !(candidates[found].0.conn == k.conn
                            && candidates[found].0.model == k.model
                            && candidates[found].0.url == k.url)
                    {
                        found += 1;
                    }
                    idxs.push(found.min(candidates.len().saturating_sub(1)));
                    from = found + 1;
                }
                let mut next: Vec<(JudgeTarget, Option<Option<String>>)> = Vec::with_capacity(kept.len());
                for (i, t) in kept.into_iter().enumerate() {
                    let ov = idxs.get(i).and_then(|&j| candidates.get(j)).map(|c| c.1.clone());
                    next.push((t, ov.unwrap_or(None)));
                }
                candidates = next;
            }
            Err(resp) => {
                record_systemone_row(
                    &runtime,
                    &requested_raw,
                    None,
                    key_id.clone(),
                    &[UpstreamError::new(ErrorClass::BadRequest, "model not allowed for this key")],
                    0,
                    started.elapsed().as_millis() as u64,
                    None,
                    &[],
                    None,
                );
                return resp;
            }
        }
    }
    let targets: Vec<JudgeTarget> = candidates.iter().map(|(t, _)| t.clone()).collect();
    // C1 fail-closed price gate: a capped key must not spend on an
    // unpriced paid judge. Uncapped keys and free/local targets pass.
    if !targets.is_empty() && key_is_capped(&runtime, &key_id) && batch_unpriced_paid_blocked(&targets, true) {
        let _ = runtime
            .budget
            .check_budget(&crate::pipeline::KeyGrant::unrestricted(key_id.clone(), true));
        record_systemone_row(
            &runtime,
            &requested_raw,
            None,
            key_id.clone(),
            &[UpstreamError::new(ErrorClass::Quota, "budget exceeded")],
            0,
            started.elapsed().as_millis() as u64,
            None,
            &[],
            None,
        );
        return budget_exceeded(1);
    }
    if targets.is_empty() {
        let err = if is_active_judge_alias(&requested_raw) {
            UpstreamError::new(ErrorClass::Connect, "active judge unavailable")
        } else if pin.is_some() {
            UpstreamError::new(ErrorClass::ModelUnavailable, "provider does not serve model")
        } else {
            UpstreamError::new(ErrorClass::ModelUnavailable, "unknown model")
        };
        record_systemone_row(
            &runtime,
            &requested_raw,
            None,
            key_id.clone(),
            &[err],
            0,
            started.elapsed().as_millis() as u64,
            None,
            &[],
            None,
        );
        if is_active_judge_alias(&requested_raw) && pin.is_none() {
            return provider_error(StatusCode::SERVICE_UNAVAILABLE);
        }
        if pin.is_some() {
            return unconnected_response(&requested_raw);
        }
        return unknown_model_response(&effective_model);
    }

    // Shared deadline: alias path = alias start + 30 s across all attempts;
    // explicit path keeps per-attempt deadlines (existing walk unchanged).
    let alias_deadline = tokio::time::Instant::now() + ATTEMPT_TIMEOUT;
    let mut errors: Vec<UpstreamError> = Vec::new();
    let mut attempt_entries: Vec<Value> = Vec::new();
    let mut sends = 0usize;
    // Named-router walks share the alias walk's rest/deadline discipline
    // (same resolver); only the row rule label differs (below).
    let walk_alias_style = is_alias || is_named;
    for (target, key_override) in &candidates {
        let rest_key = crate::rest::target_rest_key(&target.url, &target.model);
        if walk_alias_style && crate::rest::JEV_REST.is_resting(&rest_key) {
            attempt_entries.push(json!({
                "conn": target.conn,
                "model": target.model,
                "error": "resting after recent failure",
            }));
            continue;
        }
        // Upstream body: exactly {model, state, questions} — state
        // and questions pass through verbatim (raw caller ses_* tokens
        // redacted), never logged.
        let mut wire = json!({
            "model": target.model,
            "state": state_value,
            "questions": questions,
        });
        crate::connections::redact_body_session_ids(&mut wire);
        sends += 1;
        let deadline = if walk_alias_style {
            alias_deadline
        } else {
            tokio::time::Instant::now() + ATTEMPT_TIMEOUT
        };
        match post_judge_once_with_deadline(&runtime, target, &wire, deadline, key_override.clone()).await {
            Ok(bytes) => {
                // Pass the answer through unchanged (bytes verbatim).
                attempt_entries.push(json!({
                    "conn": target.conn,
                    "model": target.model,
                }));
                if walk_alias_style {
                    crate::rest::JEV_REST.clear(&rest_key);
                }
                let latency = started.elapsed().as_millis() as u64;
                let rule: Option<&'static str> = if attempt_entries.len() > 1 {
                    Some("systemone-fallback")
                } else if is_alias {
                    Some("systemone-active")
                } else {
                    Some("systemone-model")
                };
                record_systemone_row(
                    &runtime,
                    &requested_raw,
                    Some(target),
                    key_id.clone(),
                    &errors,
                    sends,
                    latency,
                    target.cost_per_call,
                    &attempt_entries,
                    rule,
                );
                let mut resp = bytes::Bytes::from(bytes).into_response();
                resp.headers_mut()
                    .insert("content-type", HeaderValue::from_static("application/json"));
                if let Ok(v) = HeaderValue::from_str(&target.display()) {
                    resp.headers_mut().insert("x-duskrouter-model", v);
                }
                return resp;
            }
            Err(e) => {
                let fallbackable = e.class.is_fallback();
                attempt_entries.push(json!({
                    "conn": target.conn,
                    "model": target.model,
                    "error": crate::upstream::class_wire_name(e.class),
                }));
                if walk_alias_style {
                    crate::rest::JEV_REST.mark_reason(&rest_key, crate::upstream::class_wire_name(e.class));
                }
                errors.push(e);
                if !fallbackable {
                    break;
                }
            }
        }
    }
    let latency = started.elapsed().as_millis() as u64;
    record_systemone_row(
        &runtime,
        &requested_raw,
        None,
        key_id,
        &errors,
        sends,
        latency,
        None,
        &attempt_entries,
        None,
    );
    judge_failure(&errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::{KeyEntry, ProxyRuntime};
    use crate::upstream::StaticUpstreamKeys;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const VALID_KEY: &str = "sk-dkr-test-valid-key-0123456789";

    fn cfg_with(base: &str, model: &str) -> Value {
        json!({
            "duskrouter": {
                "jevProvider": "custom",
                "jevUrl": format!("{base}/v1/systemone"),
                "jevModel": model,
            }
        })
    }

    fn state_for(config: Value, mut runtime: ProxyRuntime) -> crate::AppState {
        // `with_api_keys` replaces the whole runtime snapshot, so
        // set the verifier on our runtime directly and install once.
        runtime.verifier = std::sync::Arc::new(crate::proxy::StaticKeysVerifier(vec![KeyEntry {
            key: VALID_KEY.into(),
            grant: crate::pipeline::KeyGrant::unrestricted(Some("k1".into()), true),
        }]));
        runtime.csrf_tokens.push("csrf-test-token".to_string());
        let state = crate::AppState::new().with_config_value(config);
        state.set_proxy_runtime(runtime);
        state
    }

    async fn spawn(state: crate::AppState) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = crate::build_router(state);
        let handle = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap()
    }

    /// Test-only: drop any cached listing rows. `LISTING_CACHE` is a
    /// process-static keyed by connection base URLs (mock ports), and
    /// wiremock recycles `127.0.0.1:port` across tests, so a reused port
    /// inherits a prior test's rows within the 60 s TTL. Call right after
    /// `MockServer::start()` (exclusive port checkout) in tests that rely
    /// on live listing discovery.
    #[cfg(test)]
    fn clear_listing_cache_for_test() {
        LISTING_CACHE_TEST_SALT.fetch_add(1, Ordering::Relaxed);
        *listing_cache().lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Test-only: seed the listing cache with empty rows under `config`'s
    /// exact key, simulating the pooled-port inheritance above.
    #[test]
    fn zen_decision_entitlement_gates_paid_rows_and_allows_free() {
        let doc = json!({
            "duskrouter": {
                "connections": {
                    "zen1": {"type": "opencode-zen", "baseUrl": "https://zen.example"},
                    "or1": {"type": "openrouter", "baseUrl": "https://openrouter.ai"}
                }
            }
        });
        let mk_row = |provider: &str, model: &str, cid: Option<&str>, p: Option<f64>, o: Option<f64>| {
            crate::decision_models::DecisionRow {
                model_id: model.to_string(),
                display_name: model.to_string(),
                provider: provider.to_string(),
                connected: true,
                prompt_price_per_mtok: p,
                completion_price_per_mtok: o,
                context_length: None,
                benchmark: None,
                is_active: false,
                connection_id: cid.map(str::to_string),
                zdr_private: false,
            }
        };
        let paid = mk_row("opencode-zen", "jev-1.14", Some("zen1"), Some(0.04), Some(0.02));
        let free = mk_row("opencode-zen", "jev-1.14-free", Some("zen1"), Some(0.0), Some(0.0));
        let or = mk_row("openrouter", "org/judge", Some("or1"), Some(0.1), Some(0.2));
        let now = crate::upstream::now_ms() as i64;
        assert!(!row_zen_entitled(&paid, &doc, None, now), "no store: paid zen hidden");
        assert!(row_zen_entitled(&free, &doc, None, now), "free zen always allowed");
        assert!(row_zen_entitled(&or, &doc, None, now), "non-zen untouched");

        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(dir.path()).unwrap();
        store.record_allowance(vec![crate::store::AllowanceRow {
            conn: "zen1".into(),
            window: "zen_balance".into(),
            used_pct: None,
            remaining_pct: None,
            reset_ms: None,
            fetched_ms: Some(now),
            raw_json: Some(r#"{"payg_entitled":true}"#.to_string()),
        }]).unwrap();
        assert!(row_zen_entitled(&paid, &doc, Some(&store), now), "positive balance entitles paid zen");
        assert!(!row_zen_entitled(&paid, &doc, Some(&store), now + 300_000), "stale balance hides paid zen");
    }

    #[cfg(test)]
    fn poison_listing_cache_for_test(
        config: &Value,
        settings: &crate::config_store::DuskRouterSettings,
    ) {
        *listing_cache().lock().unwrap_or_else(|p| p.into_inner()) = Some(ListingCache {
            key: listing_cache_key(config, settings),
            fetched_at: std::time::Instant::now(),
            rows: Vec::new(),
        });
    }

    fn judge_body(model: &str, secret_state: &str) -> Value {
        json!({
            "model": model,
            "state": secret_state,
            "questions": {
                "tier": {
                    "type": "choice",
                    "instructions": "pick a tier",
                    "criteria": {"SIMPLE": "short", "COMPLEX": "why"},
                },
            },
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_local_shape_auth_and_no_content_logging() {
        let mock = MockServer::start().await;
        crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&format!("{}/v1/systemone", mock.uri()), "torchcast-decision-4b-v1.3"));
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .and(body_partial_json(json!({"model": "torchcast-decision-4b-v1.3"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "SIMPLE", "probabilities": {"SIMPLE": 0.9, "COMPLEX": 0.1}}},
            })))
            .mount(&mock)
            .await;
        let dir = tempfile::TempDir::new().unwrap();
        let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let mut rt = ProxyRuntime::default();
        rt.store = Some(store.clone());
        let cfg = cfg_with(&mock.uri(), "torchcast-decision-4b-v1.3");
        let state = state_for(cfg, rt);
        let (base, handle) = spawn(state).await;
        let cli = client();

        // No key -> 401 (shared /v1 bearer layer).
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .json(&judge_body("torchcast-decision-4b-v1.3", "SECRET-STATE-xyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // Omitted model -> active judge.
        let mut body = judge_body("torchcast-decision-4b-v1.3", "SECRET-STATE-xyz");
        body.as_object_mut().unwrap().remove("model");
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap_or_default());
        let v: Value = resp.json().await.unwrap();
        assert_eq!(v["answers"]["tier"]["choice"], "SIMPLE");

        // Alias -> active judge.
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "SECRET-STATE-xyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        // Decision row exists and stores no content.
        // FIX2-timing: the row is written fire-and-forget off-path;
        // flush (30s ack) so read-back never races the writer under
        // load, instead of asserting on an empty pre-write read.
        store.flush().expect("flush before decision read-back");
        let rows = store
            .decisions_query(&crate::store::DecisionFilter { limit: 10, ..Default::default() })
            .unwrap_or_default();
        assert!(!rows.is_empty(), "systemone request must record a row");
        let raw = format!("{:?}", rows);
        assert!(!raw.contains("SECRET-STATE-xyz"), "state must never be stored: {raw}");
        assert!(!raw.contains("pick a tier"), "questions must never be stored: {raw}");
        assert!(!raw.contains("SIMPLE"), "answers must never be stored: {raw}");
        assert!(
            rows.iter().any(|r| r.row.purpose.as_deref() == Some("systemone")),
            "purpose stamped systemone"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_judge_body_redacts_session_ids() {
        let mock = MockServer::start().await;
        let rest_key = crate::rest::target_rest_key(
            &format!("{}/v1/systemone", mock.uri()),
            "torchcast-decision-4b-v1.3",
        );
        crate::rest::JEV_REST.clear(&rest_key);
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "SIMPLE"}},
            })))
            .mount(&mock)
            .await;
        let cfg = cfg_with(&mock.uri(), "torchcast-decision-4b-v1.3");
        let state = state_for(cfg, ProxyRuntime::default());
        let (base, handle) = spawn(state).await;
        let mut body = judge_body("judge", "state from ses_openctest");
        body.as_object_mut().unwrap().remove("model");
        let resp = client()
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap_or_default());
        let reqs = mock.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1, "one judge POST");
        let sent: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        let state_sent = sent.get("state").and_then(Value::as_str).unwrap_or("");
        assert!(state_sent.contains("[session-id]"), "state redacted: {sent}");
        assert!(!sent.to_string().contains("ses_openctest"), "raw session id leaked: {sent}");
        handle.abort();
        crate::rest::JEV_REST.clear(&rest_key);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_rest_poisoned_pooled_port_recovers() {
        // Regression: wiremock pools ports; a prior test's JEV_REST mark on
        // the same 127.0.0.1:port must not make this alias request 503.
        let mock = MockServer::start().await;
        let rest_key = crate::rest::target_rest_key(
            &format!("{}/v1/systemone", mock.uri()),
            "torchcast-decision-4b-v1.3",
        );
        crate::rest::JEV_REST.mark_reason(&rest_key, "server");
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .and(body_partial_json(json!({"model": "torchcast-decision-4b-v1.3"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "SIMPLE", "probabilities": {"SIMPLE": 0.9, "COMPLEX": 0.1}}},
            })))
            .mount(&mock)
            .await;
        let dir = tempfile::TempDir::new().unwrap();
        let store = std::sync::Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let mut rt = ProxyRuntime::default();
        rt.store = Some(store.clone());
        // Victim-side clear: a freshly checked-out pooled port must not
        // inherit a prior test's rest mark (see the fix in
        // systemone_local_shape_auth_and_no_content_logging).
        crate::rest::JEV_REST.clear(&rest_key);
        let cfg = cfg_with(&mock.uri(), "torchcast-decision-4b-v1.3");
        let state = state_for(cfg, rt);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "SECRET-STATE-xyz"))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        handle.abort();
        crate::rest::JEV_REST.clear(&rest_key);
        assert_eq!(status, 200, "poisoned pooled port must recover: {text}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_openrouter_shape_and_unknown_model() {
        let mock = MockServer::start().await;
        clear_listing_cache_for_test();
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .and(header("authorization", "Bearer sk-or-test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"q1": {"choice": "A", "probabilities": {"A": 0.7, "B": 0.3}, "noul": 0.0}},
            })))
            .mount(&mock)
            .await;
        // Listing for discovery is not needed: catalog-free state
        // falls back to listing fetch; give the mock the listing.
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "perplexity/pplx-decider-v1.3:free",
                    "architecture": {"output_modalities": ["decisions"]},
                }],
            })))
            .mount(&mock)
            .await;
        let mut rt = ProxyRuntime::default();
        rt.upstream_keys = Some(std::sync::Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "orconn".to_string(),
            "sk-or-test".to_string(),
        )]))));
        let cfg = json!({
            "duskrouter": {
                // Explicit loopback judge URL: the mock answers this
                // listing fetch instantly (404), so discovery never
                // waits on the default local-judge endpoint (which is
                // connection-refused here and would stall the shared
                // 900 ms listing budget, discarding every row).
                "jevUrl": format!("{}/v1/systemone", mock.uri()),
                "connections": {
                    "orconn": {"type": "openrouter", "baseUrl": format!("{}/api/v1", mock.uri())},
                },
            },
        });
        // Listing path the crawler uses is `<base>/models`; the mock
        // serves that via /api/v1/models — alias it.
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "perplexity/pplx-decider-v1.3:free",
                    "architecture": {"output_modalities": ["decisions"]},
                }],
            })))
            .mount(&mock)
            .await;
        let state = state_for(cfg, rt);
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("perplexity/pplx-decider-v1.3:free", "state-x"))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        assert_eq!(status, 200, "openrouter decisions shape: {text}");
        assert!(text.contains("\"choice\": \"A\"") || text.contains("\"choice\":\"A\""), "answer passthrough: {text}");

        // Unknown model -> clear 404, no secret.
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("nope/not-a-judge", "state-x"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        let text = resp.text().await.unwrap_or_default();
        assert!(!text.contains("sk-or-test"), "error must not leak key: {text}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_listing_cache_poisoned_pooled_port_recovers() {
        // Regression: wiremock pools ports; a prior test's cached listing
        // rows under this exact cache key (same reused port) must not make
        // the live-discovery request 404. Poison the cache like a pooled
        // reuse would, then clear it (the fix: clear right after exclusive
        // port checkout) and assert the request recovers.
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .and(header("authorization", "Bearer sk-or-test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"q1": {"choice": "A", "probabilities": {"A": 0.7, "B": 0.3}, "noul": 0.0}},
            })))
            .mount(&mock)
            .await;
        // Listing discovery fetches `<base>/models`; mock serves that via
        // both spellings (same aliasing as the OpenRouter shape test).
        for p in ["/api/v1/models", "/models"] {
            Mock::given(method("GET"))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": [{
                        "id": "perplexity/pplx-decider-v1.3:free",
                        "architecture": {"output_modalities": ["decisions"]},
                    }],
                })))
                .mount(&mock)
                .await;
        }
        let mut rt = ProxyRuntime::default();
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "orconn".to_string(),
            "sk-or-test".to_string(),
        )]))));
        let cfg = json!({
            "duskrouter": {
                // Explicit loopback judge URL (mock answers instantly):
                // keeps the local listing fetch off the default endpoint,
                // whose refused connect would stall the shared listing
                // budget and discard the recovered rows.
                "jevUrl": format!("{}/v1/systemone", mock.uri()),
                "connections": {
                    "orconn": {"type": "openrouter", "baseUrl": format!("{}/api/v1", mock.uri())},
                },
            },
        });
        // Poison: empty rows cached under this config's exact key, as a
        // pooled-port reuse from a prior test would leave behind.
        poison_listing_cache_for_test(
            &cfg,
            &crate::config_store::DuskRouterSettings::default(),
        );
        // Fix under test: clear right after exclusive port checkout.
        clear_listing_cache_for_test();
        let (base, handle) = spawn(state_for(cfg, rt)).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("perplexity/pplx-decider-v1.3:free", "state-x"))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        // Exit hygiene: never leave the poisoned slot for siblings.
        clear_listing_cache_for_test();
        handle.abort();
        assert_eq!(status, 200, "poisoned listing cache must recover: {text}");
        assert!(text.contains("\"choice\""), "answer expected: {text}");
        assert!(!text.contains("sk-or-test"), "must not leak key: {text}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_zen_and_go_shapes() {
        // Zen: base <mock>/inference -> POST /inference/systemone/v1/systemone.
        let mock = MockServer::start().await;
        clear_listing_cache_for_test();
        Mock::given(method("POST"))
            .and(path("/inference/systemone/v1/systemone"))
            .and(header("authorization", "Bearer sk-zen-test"))
            .and(wiremock::matchers::header_regex("x-opencode-session", ".+"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "COMPLEX"}},
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/inference/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "jev-1.14",
                    "type": "decision",
                    "modalities": {"output": ["decision"]},
                    "api": {"systemone": {"base_url": "https://opencode.ai/inference/systemone/v1"}},
                }],
            })))
            .mount(&mock)
            .await;
        // The rebase for a mock Zen base derives `<base>/v1/models`
        // (`…/inference/v1/models`) — same listing mounted above.
        let mut rt = ProxyRuntime::default();
        // #26: paid Zen judge targets require fresh Zen balance entitlement.
        let _tdir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(_tdir.path()).unwrap();
        store.record_allowance(vec![crate::store::AllowanceRow {
            conn: "zenconn".into(),
            window: "zen_balance".into(),
            used_pct: None,
            remaining_pct: None,
            reset_ms: None,
            fetched_ms: Some(crate::upstream::now_ms() as i64),
            raw_json: Some(r#"{"payg_entitled":true}"#.to_string()),
        }]).unwrap();
        rt.store = Some(std::sync::Arc::new(store));
        rt.upstream_keys = Some(std::sync::Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "zenconn".to_string(),
            "sk-zen-test".to_string(),
        )]))));
        let cfg = json!({
            "duskrouter": {
                // Explicit loopback judge URL (the mock): keeps the local
                // listing fetch answering instantly instead of stalling
                // the shared listing budget on the default endpoint.
                "jevUrl": format!("{}/v1/systemone", mock.uri()),
                "connections": {
                    "zenconn": {"type": "opencode-zen", "baseUrl": format!("{}/inference", mock.uri())},
                },
            },
        });
        let state = state_for(cfg, rt);
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("jev-1.14", "state-z"))
            .send()
            .await
            .unwrap();
        // Zen listing (mock base) resolves the judge row; the call
        // must land on the Zen systemone shape with its key and a
        // derived session header, and the answer passes through.
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        assert!(!text.contains("sk-zen-test"), "no key leak: {text}");
        assert_eq!(status, 200, "zen systemone shape served: {text}");
        assert!(text.contains("COMPLEX"), "zen answer passthrough: {text}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_go_shape() {
        let mock = MockServer::start().await;
        clear_listing_cache_for_test();
        Mock::given(method("POST"))
            .and(path("/inference/go/systemone/v1/systemone"))
            .and(header("authorization", "Bearer sk-go-test"))
            .and(wiremock::matchers::header_regex("x-opencode-session", ".+"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "MEDIUM"}},
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/inference/go/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "jev-1.16",
                    "type": "decision",
                    "modalities": {"output": ["decision"]},
                    "api": {"systemone": {"base_url": "https://opencode.ai/inference/go/systemone/v1"}},
                }],
            })))
            .mount(&mock)
            .await;
        let mut rt = ProxyRuntime::default();
        rt.upstream_keys = Some(std::sync::Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "goconn".to_string(),
            "sk-go-test".to_string(),
        )]))));
        let cfg = json!({
            "duskrouter": {
                "connections": {
                    "goconn": {"type": "opencode-go", "baseUrl": format!("{}/inference/go", mock.uri())},
                },
            },
        });
        let state = state_for(cfg, rt);
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("opencode-go/jev-1.16", "state-g"))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        // OpenCode Go is not a decision source (its plan lists chat
        // models only): a Go decision entry must not route, even when
        // explicitly pinned. The unknown-model path answers 404.
        assert!(!text.contains("sk-go-test"), "no key leak: {text}");
        assert_eq!(status, 404, "pinned Go decision entry must not be served: {text}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_stale_go_catalog_row_not_served_or_listed() {
        // A stale pre-fix Go decision row still in catalog_models must
        // not route via POST /v1/systemone nor list in judge models,
        // even though live discovery also serves the Go decision entry.
        let mock = MockServer::start().await;
        clear_listing_cache_for_test();
        Mock::given(method("POST"))
        .and(path("/inference/go/systemone/v1/systemone"))
        .and(header("authorization", "Bearer sk-go-test"))
        .and(wiremock::matchers::header_regex("x-opencode-session", ".+"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "answers": {"tier": {"choice": "MEDIUM"}},
        })))
        .mount(&mock)
        .await;
        Mock::given(method("GET"))
        .and(path("/inference/go/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "jev-1.14",
                "type": "decision",
                "modalities": {"output": ["decision"]},
                "api": {"systemone": {"base_url": "https://opencode.ai/inference/go/systemone/v1"}},
            }],
        })))
        .mount(&mock)
        .await;
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        store
            .upsert_catalog(vec![crate::store::CatalogRow {
                conn: "goconn".to_string(),
                model: "jev-1.14".to_string(),
                caps_extra_json: Some(json!({"api": "systemone"}).to_string()),
                ..Default::default()
            }])
            .unwrap();
        let mut rt = ProxyRuntime::default();
        rt.store = Some(store.clone());
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "goconn".to_string(),
            "sk-go-test".to_string(),
        )]))));
        let go_conn = crate::connections::connection_defaults("goconn", &crate::connections::ConnectionKind::OpenCodeGo);
        rt.catalog = Some(Arc::new(crate::catalog::CatalogService::new(store.clone(), vec![go_conn])));
        let cfg = json!({
            "duskrouter": {
                "connections": {
                    "goconn": {"type": "opencode-go", "baseUrl": format!("{}/inference/go", mock.uri())},
                }
            }
        });
        let state = state_for(cfg, rt);
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("jev-1.14", "state-stale"))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        assert_eq!(status, 404, "stale Go catalog row must not route: {text}");
        assert!(text.contains("model_not_found"), "404 code: {text}");
        assert!(!text.contains("sk-go-test"), "no key leak: {text}");
        // And it is not listed as a judge model.
        let resp = cli
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let listed: Vec<&str> = body["data"]
            .as_array()
            .map(|a| a.iter().filter_map(|o| o["id"].as_str()).collect())
            .unwrap_or_default();
        assert!(!listed.contains(&"jev-1.14"), "stale Go row must not list: {listed:?}");
        handle.abort();
    }

    #[test]
    fn systemone_alias_and_pin_parse() {
        assert!(is_active_judge_alias(""));
        assert!(is_active_judge_alias("systemone"));
        assert!(is_active_judge_alias("Judge"));
        assert!(!is_active_judge_alias("jev-1.14"));
        let cfg = json!({"duskrouter": {"connections": {"orconn": {"type": "openrouter"}}}});
        let (pin, model) = split_provider_pin("orconn/perplexity/pplx-decider-v1.3:free", &cfg);
        assert_eq!(pin.as_deref(), Some("orconn"));
        assert_eq!(model, "perplexity/pplx-decider-v1.3:free");
        let (pin, model) = split_provider_pin("openrouter/perplexity/pplx-decider-v1.3:free", &cfg);
        assert_eq!(pin.as_deref(), Some("openrouter"));
        assert_eq!(model, "perplexity/pplx-decider-v1.3:free");
        let (pin, model) = split_provider_pin("perplexity/pplx-decider-v1.3:free", &cfg);
        assert_eq!(pin, None);
        assert_eq!(model, "perplexity/pplx-decider-v1.3:free");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_models_listed_marked_and_by_id() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "SIMPLE"}},
            })))
            .mount(&mock)
            .await;
        let rt = ProxyRuntime::default();
        let cfg = cfg_with(&mock.uri(), "torchcast-decision-4b-v1.3");
        let state = state_for(cfg, rt);
        let (base, handle) = spawn(state).await;
        let cli = client();
        let resp = cli
            .get(format!("{base}/v1/models"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let rows: Vec<&Value> = body["data"].as_array().unwrap().iter().collect();
        let judge = rows
            .iter()
            .find(|o| o["id"] == "torchcast-decision-4b-v1.3")
            .expect("active judge listed in /v1/models");
        assert_eq!(judge["api"], "systemone", "judge marked for systemone: {judge}");
        assert_eq!(judge["systemone"], true);
        // By-id lookup answers the judge object too.
        let resp = cli
            .get(format!("{base}/v1/models/torchcast-decision-4b-v1.3"))
            .bearer_auth(VALID_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let one: Value = resp.json().await.unwrap();
        assert_eq!(one["api"], "systemone");
        handle.abort();
    }

    #[test]
    fn systemone_judge_urls_per_provider() {
        assert_eq!(
            judge_url_for("openrouter", "https://openrouter.ai/api/v1"),
            "https://openrouter.ai/api/v1/decisions"
        );
        assert_eq!(
            judge_url_for("opencode-zen", "https://opencode.ai/inference"),
            "https://opencode.ai/inference/systemone/v1/systemone"
        );
        assert_eq!(
            judge_url_for("opencode-go", "https://opencode.ai/inference/go"),
            "https://opencode.ai/inference/go/systemone/v1/systemone"
        );
        assert_eq!(
            judge_url_for("custom", "http://192.168.1.10:8013/v1/systemone"),
            "http://192.168.1.10:8013/v1/systemone"
        );
    }

    #[test]
    fn fix_active_openrouter_target_url_and_cred() {
        let mut s = crate::config_store::DuskRouterSettings::default();
        s.jev_provider = "openrouter".into();
        s.jev_url = "https://openrouter.ai/api/v1".into();
        s.jev_model = "perplexity/pplx-decider-v1.3:free".into();
        let cfg_no_conns = json!({"duskrouter": {}});
        let t = active_target(&s, &cfg_no_conns).expect("active target");
        assert_eq!(t.url, "https://openrouter.ai/api/v1/decisions", "C2 URL");
        assert_eq!(t.conn, "openrouter");
        assert!(t.needs_key);
        // Custom-named openrouter connection: cred resolves via that id.
        let cfg = json!({"duskrouter": {"connections": {"orconn": {"type": "openrouter", "baseUrl": "https://openrouter.ai/api/v1"}}}});
        let t2 = active_target(&s, &cfg).expect("active target with conn");
        assert_eq!(t2.conn, "orconn", "C2 custom-id conn identity");
        assert_eq!(t2.conn_type, "openrouter");
        assert!(t2.needs_key);
        // Explicit jevApiKey: lookup tries jevApiKey before connection id.
        let mut rt = ProxyRuntime::default();
        rt.upstream_keys = Some(std::sync::Arc::new(StaticUpstreamKeys(BTreeMap::from([
            ("jevApiKey".to_string(), "sk-explicit".to_string()),
            ("orconn".to_string(), "sk-conn".to_string()),
        ]))));
        assert_eq!(active_credential(&rt, &t2, &s), Some("sk-explicit".into()));
        assert_eq!(upstream_key(&rt, &t2), Some("sk-conn".into()));
    }

    #[test]
    fn fix_judge_cost_pricing_rules() {
        let cfg = json!({"duskrouter": {"connections": {
            "orconn": {"type": "openrouter", "baseUrl": "https://openrouter.ai/api/v1"},
            "mygo": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"},
            "myor": {"type": "openrouter", "baseUrl": "https://openrouter.ai/api/v1"},
            "myzen": {"type": "opencode-zen", "baseUrl": "https://opencode.ai/inference"},
        }}});
        let _ = cfg;
        // Benchmark usd/1000 -> per-decision.
        let bench = decision_cost_for("perplexity/pplx-decider-v1.3:free", "perplexity/pplx-decider-v1.3:free");
        assert!(bench.is_some_and(|c| c > 0.0 && c < 0.001), "bench per-decision: {bench:?}");
        // Token pricing is NOT a per-decision price.
        assert_eq!(decision_cost_for("typesafe/jev-1.16", "typesafe/jev-1.16"), crate::decision_models::benchmark_for("typesafe/jev-1.16").and_then(|b| b.usd_per_1000_decisions).map(|v| v / 1000.0));
        // Catalog usd_per_1000_decisions wins over bench; bench fallback.
        let caps = json!({"usd_per_1000_decisions": 2.0});
        assert_eq!(catalog_decision_cost(&caps, "perplexity/pplx-decider-v1.3:free"), Some(0.002));
        let caps2 = json!({});
        assert_eq!(catalog_decision_cost(&caps2, "perplexity/pplx-decider-v1.3:free"), bench);
        let caps0 = json!({"usd_per_1000_decisions": 0.0});
        assert_eq!(catalog_decision_cost(&caps0, "perplexity/pplx-decider-v1.3:free"), Some(0.0));
        assert_eq!(catalog_decision_cost(&caps0, "typesafe/jev-1.16"), Some(0.0));
        // OpenRouter free shape: prompt 0 -> prompt+completion cost/1000? free = 0/0.
        let mut free_row = crate::decision_models::parse_listing("openrouter", &json!({"data": [{"id": "perplexity/pplx-decider-v1.3:free", "architecture": {"output_modalities": ["decisions"]}, "pricing": {"prompt": "0", "completion": "0"}}]}), true, "", "").into_iter().next().unwrap();
        assert_eq!(free_row.prompt_price_per_mtok, Some(0.0));
        assert_eq!(free_row.completion_price_per_mtok, Some(0.0));
        assert_eq!(decision_cost_for_row(&free_row, "perplexity/pplx-decider-v1.3:free"), Some(0.0));
        // Priced OR row without bench => token sum/1000 (not prompt/1000).
        let priced = crate::decision_models::parse_listing("openrouter", &json!({"data": [{"id": "typesafe/jev-1.16", "architecture": {"output_modalities": ["decisions"]}, "pricing": {"prompt": "0.000000021", "completion": "0.000000021"}}]}), true, "", "").into_iter().next().unwrap();
        assert_eq!(decision_cost_for_row(&priced, "typesafe/jev-1.16"), crate::decision_models::benchmark_for("typesafe/jev-1.16").and_then(|b| b.usd_per_1000_decisions).map(|v| v / 1000.0));
        // Unknown priced model without bench: still token sum/1000.
        let unknown_priced = crate::decision_models::parse_listing("openrouter", &json!({"data": [{"id": "unknown/judge-x", "architecture": {"output_modalities": ["decisions"]}, "pricing": {"prompt": "0.000002", "completion": "0.000003"}}]}), true, "", "").into_iter().next().unwrap();
        assert_eq!(unknown_priced.prompt_price_per_mtok, Some(2.0));
        assert_eq!(decision_cost_for_row(&unknown_priced, "unknown/judge-x"), Some(0.005));
        let _ = &mut free_row;
    }

    #[test]
    fn named_router_honors_allow_remote_jev() {
        // Same router behaves the same before/after designation: the
        // dedicated named-router path propagates config
        // `allowRemoteJev` into its settings instead of forcing false
        // (mirror of `parse_duskrouter_settings`). Public custom URLs
        // resolve only with allowRemoteJev=true; LAN URLs always do.
        let public_cfg = json!({
            "duskrouter": {
                "allowRemoteJev": true,
                "routers": {"pub-judge": {"kind": "decision",
                    "judge": {"provider": "custom", "model": "pub-model",
                              "url": "https://jev.example.com/v1/systemone"}}}
            }
        });
        let routers = named_decision_routers(&public_cfg);
        assert_eq!(routers.len(), 1, "one named decision router");
        assert!(routers[0].settings.allow_remote_jev, "allowRemoteJev=true propagates");
        let t = active_target(&routers[0].settings, &public_cfg)
            .expect("public custom URL resolves with allowRemoteJev=true");
        assert_eq!(t.url, "https://jev.example.com/v1/systemone");
        let mut denied_cfg = public_cfg.clone();
        denied_cfg["duskrouter"]["allowRemoteJev"] = json!(false);
        let denied = named_decision_routers(&denied_cfg);
        assert_eq!(denied.len(), 1);
        assert!(!denied[0].settings.allow_remote_jev);
        assert!(
            active_target(&denied[0].settings, &denied_cfg).is_none(),
            "public custom URL blocked by SSRF gate without allowRemoteJev"
        );
        // LAN URL resolves either way (private/local gate preserved).
        let lan_cfg = json!({
            "duskrouter": {
                "allowRemoteJev": false,
                "routers": {"lan-judge": {"kind": "decision",
                    "judge": {"provider": "custom", "model": "lan-model",
                              "url": "http://192.168.1.10:8013/v1/systemone"}}}
            }
        });
        let lan = named_decision_routers(&lan_cfg);
        assert_eq!(lan.len(), 1);
        assert!(active_target(&lan[0].settings, &lan_cfg).is_some(), "LAN URL resolves without allowRemoteJev");
    }

    #[test]
    fn fix_budget_gate_unpriced_paid() {
        // Uncapped: always allowed. Priced (incl. zero): always allowed.
        assert!(unpriced_paid_allowed(false, true, false));
        assert!(unpriced_paid_allowed(true, true, true));
        assert!(unpriced_paid_allowed(true, false, false));
        // Capped + paid (needs_key) + unpriced -> blocked.
        assert!(!unpriced_paid_allowed(true, true, false));
        // Batch helper: block iff capped and any unpriced paid target.
        let priced_zero = JudgeTarget { conn: "myor".into(), conn_type: "openrouter".into(), model: "m".into(), url: "https://example.invalid".into(), needs_key: true, cost_per_call: Some(0.0), allow_remote: true };
        let unpriced = JudgeTarget { conn: "myor".into(), conn_type: "openrouter".into(), model: "m".into(), url: "https://example.invalid".into(), needs_key: true, cost_per_call: None, allow_remote: true };
        let local_unpriced = JudgeTarget { conn: "local-judge".into(), conn_type: "shim".into(), model: "m".into(), url: "http://127.0.0.1:9/v1/systemone".into(), needs_key: false, cost_per_call: None, allow_remote: false };
        assert!(!batch_unpriced_paid_blocked(std::slice::from_ref(&priced_zero), true));
        assert!(batch_unpriced_paid_blocked(std::slice::from_ref(&unpriced), true));
        assert!(!batch_unpriced_paid_blocked(std::slice::from_ref(&local_unpriced), true));
        assert!(!batch_unpriced_paid_blocked(&[], true));
        assert!(!batch_unpriced_paid_blocked(std::slice::from_ref(&unpriced), false));
    }

    #[test]
    fn fix_class_for_error_body() {
        assert_eq!(class_for_body(413, b"too large"), ErrorClass::BadRequest);
        assert_eq!(class_for_body(499, b"client closed"), ErrorClass::BadRequest);
        // Chat-parity evidence: structured code or message naming a model id.
        assert_eq!(class_for_body(400, br#"{"error":{"code":"model_not_found","message":"model not found"}}"#), ErrorClass::ModelUnavailable);
        assert_eq!(class_for_body(400, br#"{"message":"Model muse-ember-1.1-free has been deprecated"}"#), ErrorClass::ModelUnavailable);
        assert_eq!(class_for_body(403, b"EntitlementError"), ErrorClass::Auth);
        assert_eq!(class_for_body(400, b"MissingSessionID"), ErrorClass::Auth);
        assert_eq!(class_for_body(401, b"bad key"), ErrorClass::Auth);
        assert_eq!(class_for_body(404, b"nope"), ErrorClass::ModelUnavailable);
        assert_eq!(class_for_body(408, b"slow"), ErrorClass::Timeout);
        assert_eq!(class_for_body(429, b"quota exceeded"), ErrorClass::Quota);
        assert_eq!(class_for_body(500, b"boom"), ErrorClass::Server);
        assert_eq!(class_for_body(400, b"invalid field xyz"), ErrorClass::BadRequest);
    }

    #[test]
    fn fix_error_body_message_truncated_and_no_bleed() {
        let body = vec![b'x'; 100_000];
        let class = class_for_body(500, &body);
        assert_eq!(class, ErrorClass::Server);
        let msg = error_body_message(500, &body);
        assert!(msg.len() <= 300, "msg len {}", msg.len());
        assert!(!msg.contains("xxxxxxxxxx"), "body must not bleed into message: {msg}");
        assert_eq!(msg, "upstream request failed with status 500");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fix_post_judge_timeout_total_uses_deadline() {
        // Clean 200 fast must succeed under the same deadline wrapper.
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"answers": {}})))
            .mount(&mock)
            .await;
        let rt = ProxyRuntime::default();
        let target = JudgeTarget {
            conn: "local-judge".into(),
            conn_type: "shim".into(),
            model: "m".into(),
            url: format!("{}/v1/systemone", mock.uri()),
            needs_key: false,
            cost_per_call: None,
            allow_remote: false,
        };
        let out = post_judge_once(&rt, &target, &json!({"model": "m", "state": "x"})).await;
        assert!(out.is_ok(), "fast clean 200 must pass: {out:?}");
        // Deadline itself exists and is the attempt timeout.
        assert_eq!(ATTEMPT_TIMEOUT, Duration::from_secs(30));
    }

    #[tokio::test]
    async fn local_judge_target_blocks_public_host_before_send() {
        // Regression: a local-judge target with allow_remote=false
        // must be rejected pre-connect even though the generic pin
        // (allow_private=true) permits public addresses.
        let rt = ProxyRuntime::default();
        let target = JudgeTarget {
            conn: "local-judge".into(),
            conn_type: "shim".into(),
            model: "m".into(),
            url: "http://8.8.8.8:8013/v1/systemone".into(),
            needs_key: false,
            cost_per_call: None,
            allow_remote: false,
        };
        let err = post_judge_once(&rt, &target, &json!({"model": "m", "state": "x"}))
            .await
            .expect_err("local target must block public host");
        assert_eq!(err.class, ErrorClass::Connect, "err: {err:?}");
        assert!(err.message.contains("ssrf policy"), "err: {}", err.message);
        // Generic pin still builds for the same host; local pin rejects.
        assert!(upstream::pinned_http_client_for_url("http://8.8.8.8:8013/v1/systemone")
            .await
            .is_ok());
        assert!(upstream::pinned_http_client_for_url_local("http://8.8.8.8:8013/v1/systemone")
            .await
            .is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fix_retired_400_fails_over_live() {
        let m1 = MockServer::start().await;
        clear_listing_cache_for_test();
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(400).insert_header("content-type", "application/json").set_body_json(json!({"error": {"code": "model_not_found", "message": "The model perplexity/pplx-decider-v1.3:free does not exist - retired"}})))
            .mount(&m1)
            .await;
        let m2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"answers": {"q1": {"choice": "A"}}})))
            .mount(&m2)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "perplexity/pplx-decider-v1.3:free", "architecture": {"output_modalities": ["decisions"]}}]})))
            .mount(&m1)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "perplexity/pplx-decider-v1.3:free", "architecture": {"output_modalities": ["decisions"]}}]})))
            .mount(&m2)
            .await;
        let mut rt = ProxyRuntime::default();
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([
            ("a1".to_string(), "sk-a1".to_string()),
            ("a2".to_string(), "sk-a2".to_string()),
        ]))));
        let cfg = json!({"duskrouter": {
            // Explicit loopback judge URL (m1 answers instantly): keeps
            // the local listing fetch off the default endpoint.
            "jevUrl": format!("{}/v1/systemone", m1.uri()),
            "connections": {
            "a1": {"type": "openrouter", "baseUrl": format!("{}/api/v1", m1.uri())},
            "a2": {"type": "openrouter", "baseUrl": format!("{}/api/v1", m2.uri())},
        }}});
        let state = state_for(cfg, rt);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("perplexity/pplx-decider-v1.3:free", "state-x"))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        assert_eq!(status, 200, "retired 400 must fail over: {text}");
        assert!(text.contains("\"choice\""), "healthy answer expected: {text}");
        assert!(!text.contains("sk-a1") && !text.contains("sk-a2"), "no key leak: {text}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fix_listing_per_connection_id_key() {
        let mock = MockServer::start().await;
        clear_listing_cache_for_test();
        Mock::given(method("GET"))
            .and(path("/myor/models"))
            .and(header("authorization", "Bearer sk-myor-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "perplexity/pplx-decider-v1.3:free", "architecture": {"output_modalities": ["decisions"]}}]})))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/myor/decisions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"answers": {"q1": {"choice": "A"}}})))
            .mount(&mock)
            .await;
        let mut rt = ProxyRuntime::default();
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([
            ("myor".to_string(), "sk-myor-secret".to_string()),
        ]))));
        let cfg = json!({"duskrouter": {
            // Explicit loopback judge URL (the mock): keeps the local
            // listing fetch answering instantly.
            "jevUrl": format!("{}/v1/systemone", mock.uri()),
            "connections": {
            "myor": {"type": "openrouter", "baseUrl": format!("{}/myor", mock.uri())},
        }}});
        let state = state_for(cfg, rt);
        let (base, handle) = spawn(state).await;
        let resp = client()
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("perplexity/pplx-decider-v1.3:free", "state-x"))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        assert_eq!(status, 200, "custom-id listing key discovery: {text}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fix_listing_two_accounts_same_kind_no_mix() {
        // Two openrouter connections, each with its own key+pricing.
        // Catalog rows pin targets per conn; discovery must not mix keys.
        let m1 = MockServer::start().await;
        clear_listing_cache_for_test();
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("authorization", "Bearer sk-one"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "perplexity/pplx-decider-v1.3:free", "architecture": {"output_modalities": ["decisions"]}}]})))
            .mount(&m1)
            .await;
        Mock::given(method("POST"))
            .and(path("/decisions"))
            .and(header("authorization", "Bearer sk-one"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"answers": {"q1": {"choice": "ONE"}}})))
            .mount(&m1)
            .await;
        let m2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("authorization", "Bearer sk-two"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "perplexity/pplx-decider-v1.3:free", "architecture": {"output_modalities": ["decisions"]}}]})))
            .mount(&m2)
            .await;
        Mock::given(method("POST"))
            .and(path("/decisions"))
            .and(header("authorization", "Bearer sk-two"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"answers": {"q1": {"choice": "TWO"}}})))
            .mount(&m2)
            .await;
        let mut rt = ProxyRuntime::default();
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([
            ("acct1".to_string(), "sk-one".to_string()),
            ("acct2".to_string(), "sk-two".to_string()),
        ]))));
        let cfg = json!({"duskrouter": {
            // Explicit loopback judge URL (m1 answers instantly): keeps
            // the local listing fetch off the default endpoint.
            "jevUrl": format!("{}/v1/systemone", m1.uri()),
            "connections": {
            "acct1": {"type": "openrouter", "baseUrl": m1.uri()},
            "acct2": {"type": "openrouter", "baseUrl": m2.uri()},
        }}});
        let state = state_for(cfg, rt);
        let (base, handle) = spawn(state).await;
        // Pin to acct2: must use its key/base only.
        let resp = client()
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("acct2/perplexity/pplx-decider-v1.3:free", "state-x"))
            .send()
            .await
            .unwrap();
        let status2 = resp.status();
        let text2 = resp.text().await.unwrap_or_default();
        assert_eq!(status2, 200, "acct2 pinned: {text2}");
        assert!(text2.contains("TWO"), "acct2 answer, never acct1: {text2}");
        assert!(!text2.contains("sk-one") && !text2.contains("sk-two"), "no key leak: {text2}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fix_spend_cap_trips_for_priced_local() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let ks = Arc::new(crate::keys::KeyStore::open(store.clone()).unwrap());
        let (rec, plain) = ks.create_key("tot2", "Chat", None, Some(0.001), "daily", "api").unwrap();
        let mock = MockServer::start().await;
        clear_listing_cache_for_test();
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"answers": {}})))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "typesafe/jev-1.16", "architecture": {"output_modalities": ["decisions"]}, "pricing": {"prompt": "0.000000021", "completion": "0"}}]})))
            .mount(&mock)
            .await;
        let mut rt = ProxyRuntime::default();
        rt.store = Some(store.clone());
        rt.key_store = Some(ks.clone());
        rt.budget = Arc::new(crate::keys::StoreBudgetChecker { keys: ks.clone() });
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([
            ("orconn".to_string(), "sk-or".to_string()),
        ]))));
        rt.verifier = Arc::new(crate::proxy::StaticKeysVerifier(vec![crate::proxy::KeyEntry {
            key: plain.clone(),
            grant: crate::pipeline::KeyGrant::unrestricted(Some(rec.id.clone()), true),
        }]));
        rt.csrf_tokens.push("csrf-test-token".to_string());
        // Benchmark-priced OpenRouter judge (typesafe/jev-1.16 has a
        // snapshot figure); listing carries token prices but the spend
        // basis is the per-decision benchmark, never prompt/1000.
        // Explicit loopback judge URL (the mock): keeps the local listing
        // fetch answering instantly instead of stalling on the default.
        let cfg = json!({"duskrouter": {"jevUrl": format!("{}/v1/systemone", mock.uri()), "connections": {"orconn": {"type": "openrouter", "baseUrl": format!("{}/api/v1", mock.uri())}}}});
        let state = crate::AppState::new().with_config_value(cfg);
        state.set_proxy_runtime(rt);
        let (base, handle) = spawn(state).await;
        let cli = client();
        let mut saw_402 = false;
        for _ in 0..30 {
            let resp = cli.post(format!("{base}/v1/systemone")).bearer_auth(&plain).json(&judge_body("typesafe/jev-1.16", "s")).send().await.unwrap();
            let st = resp.status();
            let _ = resp.text().await;
            if st.as_u16() == 402 { saw_402 = true; break; }
            assert_eq!(st, 200, "expected 200 until cap trips");
        }
        assert!(saw_402, "spend must accrue and trip the $0.001 cap");
        let (api, _actual) = ks.period_spend(&rec.id, &rec.budget_period, crate::keys::now_ms());
        assert!(api >= 0.001, "period spend recorded (>= cap): {api}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fix_unpriced_paid_capped_blocked_zero_allowed() {
        // Capped key + unpriced paid target -> 402 before send.
        // Zero-priced (free OR) target under same capped key -> 200.
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let ks = Arc::new(crate::keys::KeyStore::open(store.clone()).unwrap());
        let (rec, plain) = ks.create_key("tot3", "Chat", None, Some(10.0), "daily", "api").unwrap();
        let mock = MockServer::start().await;
        clear_listing_cache_for_test();
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"answers": {}})))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": "perplexity/pplx-decider-v1.3:free", "architecture": {"output_modalities": ["decisions"]}, "pricing": {"prompt": "0", "completion": "0"}},
                {"id": "unknown/judge-x", "architecture": {"output_modalities": ["decisions"]}},
            ]})))
            .mount(&mock)
            .await;
        let mut rt = ProxyRuntime::default();
        rt.store = Some(store.clone());
        rt.key_store = Some(ks.clone());
        rt.budget = Arc::new(crate::keys::StoreBudgetChecker { keys: ks.clone() });
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([("orconn".to_string(), "sk-or".to_string())]))));
        rt.verifier = Arc::new(crate::proxy::StaticKeysVerifier(vec![crate::proxy::KeyEntry {
            key: plain.clone(),
            grant: crate::pipeline::KeyGrant::unrestricted(Some(rec.id.clone()), true),
        }]));
        rt.csrf_tokens.push("csrf-test-token".to_string());
        // Explicit loopback judge URL (the mock): keeps the local listing
        // fetch answering instantly instead of stalling on the default.
        let cfg = json!({"duskrouter": {"jevUrl": format!("{}/v1/systemone", mock.uri()), "connections": {"orconn": {"type": "openrouter", "baseUrl": format!("{}/api/v1", mock.uri())}}}});
        let state = crate::AppState::new().with_config_value(cfg);
        state.set_proxy_runtime(rt);
        let (base, handle) = spawn(state).await;
        let cli = client();
        // Free (zero-priced) judge under cap -> 200.
        let resp = cli.post(format!("{base}/v1/systemone")).bearer_auth(&plain).json(&judge_body("perplexity/pplx-decider-v1.3:free", "s")).send().await.unwrap();
        assert_eq!(resp.status(), 200, "zero-priced free target allowed under cap");
        let _ = resp.text().await;
        // Unpriced paid judge under same capped key -> 402, no upstream send.
        let before = mock.received_requests().await.unwrap().iter().filter(|r| r.method == wiremock::http::Method::POST).count();
        let resp = cli.post(format!("{base}/v1/systemone")).bearer_auth(&plain).json(&judge_body("unknown/judge-x", "s")).send().await.unwrap();
        let st = resp.status();
        let text = resp.text().await.unwrap_or_default();
        assert_eq!(st.as_u16(), 402, "unpriced paid under cap must fail closed: {text}");
        assert!(!text.contains("sk-or"), "no key leak: {text}");
        let after = mock.received_requests().await.unwrap().iter().filter(|r| r.method == wiremock::http::Method::POST).count();
        assert_eq!(after, before, "no upstream POST for blocked unpriced call");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fix_spend_not_recorded_for_failed_call() {
        // Failed upstream (500) must record NO spend.
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let ks = Arc::new(crate::keys::KeyStore::open(store.clone()).unwrap());
        let (rec, plain) = ks.create_key("tot4", "Chat", None, Some(10.0), "daily", "api").unwrap();
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&mock)
            .await;
        let mut rt = ProxyRuntime::default();
        rt.store = Some(store.clone());
        rt.key_store = Some(ks.clone());
        rt.budget = Arc::new(crate::keys::StoreBudgetChecker { keys: ks.clone() });
        rt.verifier = Arc::new(crate::proxy::StaticKeysVerifier(vec![crate::proxy::KeyEntry {
            key: plain.clone(),
            grant: crate::pipeline::KeyGrant::unrestricted(Some(rec.id.clone()), true),
        }]));
        rt.csrf_tokens.push("csrf-test-token".to_string());
        let cfg = cfg_with(&mock.uri(), "torchcast-decision-4b-v1.3");
        let state = crate::AppState::new().with_config_value(cfg);
        state.set_proxy_runtime(rt);
        let (base, handle) = spawn(state).await;
        let resp = client().post(format!("{base}/v1/systemone")).bearer_auth(&plain).json(&judge_body("judge", "s")).send().await.unwrap();
        assert_eq!(resp.status(), 503);
        let _ = resp.text().await;
        let (api, _a) = ks.period_spend(&rec.id, &rec.budget_period, crate::keys::now_ms());
        assert_eq!(api, 0.0, "failed call records no spend: {api}");
        handle.abort();
        // Defense-in-depth: clear the rest the 500 marked on this (pooled)
        // port so a later test reusing it is not poisoned.
        crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&format!("{}/v1/systemone", mock.uri()), "torchcast-decision-4b-v1.3"));
    }

    // ---- Task 4: active-alias failover walk, shared rest, key isolation, rows ----

    async fn post_hits(mock: &MockServer) -> usize {
        mock.received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .count()
    }

    fn auth_header(req: &wiremock::Request) -> Option<String> {
        req.headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    }

    /// Active local/shim judge config with one OpenRouter fallback entry.
    fn alias_cfg(primary_endpoint: &str, primary_model: &str, or_base: &str, fb_model: &str) -> Value {
        json!({
            "duskrouter": {
                "jevProvider": "custom",
                "jevUrl": primary_endpoint,
                "jevModel": primary_model,
                "connections": {
                    "orconn": {"type": "openrouter", "baseUrl": or_base},
                },
                "jevFallbacks": [
                    {"provider": "openrouter", "model": fb_model},
                ],
            }
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_active_alias_walks_fallbacks_with_rest() {
        let primary = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(500).set_body_string("SECRET-UPSTREAM-500"))
            .mount(&primary)
            .await;
        let orfb = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "FALLBACK", "probabilities": {"FALLBACK": 1.0}}}
            })))
            .mount(&orfb)
            .await;
        let primary_url = format!("{}/v1/systemone", primary.uri());
        let rest_key = crate::rest::target_rest_key(&primary_url, "primary-model");
        crate::rest::JEV_REST.clear(&rest_key);
        let mut rt = ProxyRuntime::default();
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "orconn".to_string(),
            "sk-or-fb".to_string(),
        )]))));
        let cfg = alias_cfg(&primary_url, "primary-model", &format!("{}/api/v1", orfb.uri()), "fallback-model");
        let state = state_for(cfg, rt);
        let (base, handle) = spawn(state).await;
        let cli = client();

        // Alias request: dead primary fails over to the OpenRouter fallback.
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "SECRET-STATE-xyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "alias must fail over");
        let served = resp.headers().get("x-duskrouter-model").and_then(|v| v.to_str().ok()).unwrap_or("");
        assert_eq!(served, "orconn/fallback-model", "fallback identity header on first request");
        assert_eq!(post_hits(&primary).await, 1, "primary tried exactly once");
        assert_eq!(post_hits(&orfb).await, 1, "fallback served first request");
        assert!(crate::rest::JEV_REST.is_resting(&rest_key), "failed primary must rest");

        // Second alias request skips the resting primary entirely.
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "SECRET-STATE-xyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "resting primary skipped, fallback serves");
        let served = resp.headers().get("x-duskrouter-model").and_then(|v| v.to_str().ok()).unwrap_or("");
        assert_eq!(served, "orconn/fallback-model", "fallback identity header");
        assert_eq!(post_hits(&primary).await, 1, "resting primary must not be hit again");
        assert_eq!(post_hits(&orfb).await, 2, "fallback served second request too");

        // Clearing the rest lets the primary be tried first again (resume).
        crate::rest::JEV_REST.clear(&rest_key);
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "SECRET-STATE-xyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(post_hits(&primary).await, 2, "primary retried first after rest cleared");
        handle.abort();
        crate::rest::JEV_REST.clear(&rest_key);

        // All targets failing -> 503 provider error, no key/body leak.
        let p2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(500).set_body_string("SECRET-UPSTREAM-500"))
            .mount(&p2)
            .await;
        let o2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("SECRET-UPSTREAM-500"))
            .mount(&o2)
            .await;
        let p2_url = format!("{}/v1/systemone", p2.uri());
        let mut rt2 = ProxyRuntime::default();
        rt2.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "orconn".to_string(),
            "sk-or-fb".to_string(),
        )]))));
        let cfg2 = alias_cfg(&p2_url, "primary-model", &format!("{}/api/v1", o2.uri()), "fallback-model");
        let (base2, handle2) = spawn(state_for(cfg2, rt2)).await;
        let resp = client()
            .post(format!("{base2}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "SECRET-STATE-xyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 503, "all targets failing must be 503");
        let text = resp.text().await.unwrap_or_default();
        assert!(!text.contains("SECRET-STATE"), "no state leak: {text}");
        assert!(!text.contains("SECRET-UPSTREAM"), "no upstream body leak: {text}");
        assert!(!text.contains("sk-or-fb"), "no key leak: {text}");
        assert!(
            crate::rest::JEV_REST.is_resting(&crate::rest::target_rest_key(&p2_url, "primary-model")),
            "all-fail primary rests"
        );
        handle2.abort();
        crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&p2_url, "primary-model"));
        // Defense-in-depth: also clear the fallback rest this all-fail
        // phase marked, like the clear-both at ~:3107.
        crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&format!("{}/api/v1/decisions", o2.uri()), "fallback-model"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_explicit_model_keeps_existing_walk() {
        clear_listing_cache_for_test();
        // Two OpenRouter connections serve the same explicit model. The first
        // returns a plain 400 (BadRequest): the walk must STOP (no failover),
        // exactly as before Task 4.
        let m1 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {"message": "invalid field xyz"}
            })))
            .mount(&m1)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{
                "id": "perplexity/pplx-decider-v1.3:free",
                "architecture": {"output_modalities": ["decisions"]},
            }]})))
            .mount(&m1)
            .await;
        let m2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "TWO"}}
            })))
            .mount(&m2)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{
                "id": "perplexity/pplx-decider-v1.3:free",
                "architecture": {"output_modalities": ["decisions"]},
            }]})))
            .mount(&m2)
            .await;
        let mut rt = ProxyRuntime::default();
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([
            ("acct1".to_string(), "sk-a1".to_string()),
            ("acct2".to_string(), "sk-a2".to_string()),
        ]))));
        let cfg = json!({"duskrouter": {
            // Explicit loopback judge URL (m1 answers instantly): keeps
            // the local listing fetch off the default endpoint.
            "jevUrl": format!("{}/v1/systemone", m1.uri()),
            "connections": {
            "acct1": {"type": "openrouter", "baseUrl": format!("{}/api/v1", m1.uri())},
            "acct2": {"type": "openrouter", "baseUrl": format!("{}/api/v1", m2.uri())},
        }}});
        let (base, handle) = spawn(state_for(cfg, rt)).await;
        let cli = client();

        // Unknown explicit model -> 404 (unchanged).
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("nope/not-a-judge", "state-x"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "unknown explicit model stays 404");

        // Explicit model, first catalog target 400 BadRequest -> walk stops.
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("perplexity/pplx-decider-v1.3:free", "state-x"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "BadRequest still stops the walk: {}", resp.text().await.unwrap_or_default());
        assert_eq!(post_hits(&m1).await, 1, "first target tried once");
        assert_eq!(post_hits(&m2).await, 0, "BadRequest must not fail over to second target");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_alias_fallback_uses_shared_rest_and_budget() {
        // Phase A: an entry already resting in the SHARED tracker (as the
        // internal judge client would mark it) skips the same active target
        // for the alias path.
        let primary = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "PRIMARY"}}
            })))
            .mount(&primary)
            .await;
        let orfb = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "FALLBACK"}}
            })))
            .mount(&orfb)
            .await;
        let primary_url = format!("{}/v1/systemone", primary.uri());
        let primary_key = crate::rest::target_rest_key(&primary_url, "primary-model");
        crate::rest::JEV_REST.mark_reason(&primary_key, "server");
        let mut rt = ProxyRuntime::default();
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "orconn".to_string(),
            "sk-or-fb".to_string(),
        )]))));
        let cfg = alias_cfg(&primary_url, "primary-model", &format!("{}/api/v1", orfb.uri()), "fallback-model");
        let (base, handle) = spawn(state_for(cfg, rt)).await;
        let resp = client()
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "state-x"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "shared rest skip must reach fallback");
        assert_eq!(post_hits(&primary).await, 0, "shared-resting primary never hit");
        assert_eq!(post_hits(&orfb).await, 1);
        handle.abort();
        crate::rest::JEV_REST.clear(&primary_key);

        // Phase B: alias failure marks the FALLBACK target's shared rest key
        // (the same key the internal judge client checks before sending).
        let p2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&p2)
            .await;
        let o2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&o2)
            .await;
        let p2_url = format!("{}/v1/systemone", p2.uri());
        let fb_key = crate::rest::target_rest_key(
            &crate::jev::judge_url_for("openrouter", &format!("{}/api/v1", o2.uri())),
            "fallback-model",
        );
        crate::rest::JEV_REST.clear(&fb_key);
        let mut rt2 = ProxyRuntime::default();
        rt2.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "orconn".to_string(),
            "sk-or-fb".to_string(),
        )]))));
        let cfg2 = alias_cfg(&p2_url, "primary-model", &format!("{}/api/v1", o2.uri()), "fallback-model");
        let (base2, handle2) = spawn(state_for(cfg2, rt2)).await;
        let resp = client()
            .post(format!("{base2}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "state-x"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 503, "both targets fail");
        assert!(
            crate::rest::JEV_REST.is_resting(&fb_key),
            "alias failure must mark the fallback's shared rest key"
        );
        handle2.abort();
        crate::rest::JEV_REST.clear(&fb_key);
        crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&p2_url, "primary-model"));

        // Shared deadline: one deadline instance bounds every attempt. First
        // call consumes part of the budget; a second call with the SAME
        // deadline times out on the remainder instead of a fresh budget.
        let fast = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(200))
                    .set_body_json(json!({"answers": {}})),
            )
            .mount(&fast)
            .await;
        let slow = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(2))
                    .set_body_json(json!({"answers": {}})),
            )
            .mount(&slow)
            .await;
        let rt3 = ProxyRuntime::default();
        let mk_target = |url: String| JudgeTarget {
            conn: "local-judge".into(),
            conn_type: "shim".into(),
            model: "m".into(),
            url,
            needs_key: false,
            cost_per_call: None,
            allow_remote: false,
        };
        let t_fast = mk_target(format!("{}/v1/systemone", fast.uri()));
        let t_slow = mk_target(format!("{}/v1/systemone", slow.uri()));
        let body = json!({"model": "m", "state": "x", "questions": {}});
        let t0 = tokio::time::Instant::now();
        let shared_deadline = t0 + Duration::from_millis(500);
        let first = post_judge_once_with_deadline(&rt3, &t_fast, &body, shared_deadline, None).await;
        assert!(first.is_ok(), "first attempt within shared budget: {first:?}");
        let second = post_judge_once_with_deadline(&rt3, &t_slow, &body, shared_deadline, None).await;
        let err = second.expect_err("second attempt must die on the shared deadline remainder");
        assert_eq!(err.class, ErrorClass::Timeout, "shared deadline expiry class");
        assert!(
            t0.elapsed() < Duration::from_millis(1500),
            "shared deadline must cap total walk time, took {:?}",
            t0.elapsed()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_alias_fallback_key_isolation() {
        // Active local judge with an explicit jevApiKey saved; OpenRouter
        // fallback has its OWN connection key. The fallback must receive
        // only the OpenRouter key, never the local jevApiKey.
        let primary = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&primary)
            .await;
        let orfb = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "FALLBACK"}}
            })))
            .mount(&orfb)
            .await;
        let primary_url = format!("{}/v1/systemone", primary.uri());
        crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&primary_url, "primary-model"));
        let mut rt = ProxyRuntime::default();
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([
            ("jevApiKey".to_string(), "sk-local-explicit".to_string()),
            ("orconn".to_string(), "sk-or-fb".to_string()),
        ]))));
        let cfg = alias_cfg(&primary_url, "primary-model", &format!("{}/api/v1", orfb.uri()), "fallback-model");
        let (base, handle) = spawn(state_for(cfg, rt)).await;
        let resp = client()
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "state-x"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "fallback serves");
        let or_reqs = orfb.received_requests().await.unwrap_or_default();
        assert_eq!(or_reqs.len(), 1, "fallback hit once");
        assert_eq!(
            auth_header(&or_reqs[0]).as_deref(),
            Some("Bearer sk-or-fb"),
            "OpenRouter fallback must use only its own connection key"
        );
        let p_reqs = primary.received_requests().await.unwrap_or_default();
        assert_eq!(p_reqs.len(), 1, "primary hit once");
        assert_eq!(
            auth_header(&p_reqs[0]).as_deref(),
            Some("Bearer sk-local-explicit"),
            "local active judge keeps its explicit jevApiKey"
        );
        handle.abort();
        crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&primary_url, "primary-model"));

        // OpenRouter fallback with NO connection key is unavailable/skipped:
        // it must never fall back to the local jevApiKey.
        let p2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&p2)
            .await;
        let o2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "FALLBACK"}}
            })))
            .mount(&o2)
            .await;
        let p2_url = format!("{}/v1/systemone", p2.uri());
        let mut rt2 = ProxyRuntime::default();
        rt2.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "jevApiKey".to_string(),
            "sk-local-explicit".to_string(),
        )]))));
        let cfg2 = alias_cfg(&p2_url, "primary-model", &format!("{}/api/v1", o2.uri()), "fallback-model");
        let (base2, handle2) = spawn(state_for(cfg2, rt2)).await;
        let resp = client()
            .post(format!("{base2}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "state-x"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 503, "keyless OpenRouter fallback is unavailable, primary dead => 503");
        let text = resp.text().await.unwrap_or_default();
        assert!(!text.contains("sk-local-explicit"), "no local key leak: {text}");
        assert_eq!(post_hits(&o2).await, 0, "keyless fallback never called (no borrowed local key)");
        handle2.abort();
        crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&p2_url, "primary-model"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn systemone_row_records_attempts_latency_rule() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());

        fn rows_of(store: &crate::store::Store) -> Vec<crate::store::DecisionRow> {
            store.flush().expect("flush before decision read-back");
            store
                .decisions_query(&crate::store::DecisionFilter { limit: 50, ..Default::default() })
                .unwrap_or_default()
                .into_iter()
                .map(|r| r.row)
                .filter(|r| r.purpose.as_deref() == Some("systemone"))
                .collect()
        }
        fn parse_attempts(row: &crate::store::DecisionRow) -> Value {
            serde_json::from_str(&row.attempts_json).unwrap_or(Value::Null)
        }

        // Phase A: alias fails over primary(500) -> OpenRouter fallback(200).
        let primary = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&primary)
            .await;
        let orfb = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .and(header("authorization", "Bearer sk-or-fb"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "FALLBACK"}}
            })))
            .mount(&orfb)
            .await;
        let primary_url = format!("{}/v1/systemone", primary.uri());
        let primary_key = crate::rest::target_rest_key(&primary_url, "primary-model");
        crate::rest::JEV_REST.clear(&primary_key);
        // Victim-side clear of the pooled fallback key (see
        // systemone_local_shape_auth_and_no_content_logging): a prior
        // test's rest mark on this port must not skip the fallback.
        crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&format!("{}/api/v1/decisions", orfb.uri()), "fallback-model"));
        let mut rt = ProxyRuntime::default();
        rt.store = Some(store.clone());
        rt.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "orconn".to_string(),
            "sk-or-fb".to_string(),
        )]))));
        let cfg = alias_cfg(&primary_url, "primary-model", &format!("{}/api/v1", orfb.uri()), "fallback-model");
        let (base, handle) = spawn(state_for(cfg, rt)).await;
        let cli = client();
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "SECRET-STATE-xyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "alias fallback serves");

        // Phase D (same server): primary now resting -> skip recorded.
        let primary_hits_before = post_hits(&primary).await;
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "SECRET-STATE-xyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "resting primary skipped, fallback serves");
        assert_eq!(post_hits(&primary).await, primary_hits_before, "resting primary not hit");
        handle.abort();

        let rows = rows_of(&store);
        let fb_row = rows
            .iter()
            .find(|r| {
                r.rule.as_deref() == Some("systemone-fallback")
                    && parse_attempts(r)["sends"] == json!(2)
            })
            .expect("fallback success row (2 sends) with systemone-fallback rule");
        let aj = parse_attempts(fb_row);
        assert_eq!(aj["systemone"], json!(true), "attempts object marker: {aj}");
        assert_eq!(aj["sends"], json!(2), "two upstream sends: {aj}");
        let lat = aj["latencyMs"].as_u64().expect("latencyMs recorded");
        assert!(fb_row.ttft_ms.is_some_and(|t| t >= 0), "ttft recorded");
        assert_eq!(fb_row.ttft_ms, Some(lat as i64), "ttft_ms mirrors latencyMs");
        let first_attempts = aj["attempts"].as_array().expect("attempts array").clone();
        assert_eq!(first_attempts.len(), 2, "two candidates considered: {aj}");
        assert_eq!(first_attempts[0]["conn"], json!("local-judge"));
        assert_eq!(first_attempts[0]["model"], json!("primary-model"));
        assert_eq!(first_attempts[0]["error"], json!("server"), "failed primary carries its error class");
        assert_eq!(first_attempts[1]["conn"], json!("orconn"));
        assert_eq!(first_attempts[1]["model"], json!("fallback-model"));
        assert!(first_attempts[1].get("error").is_none(), "successful candidate has no error: {aj}");
        assert!(!fb_row.attempts_json.contains("SECRET-STATE"), "no state in row");
        assert!(!fb_row.attempts_json.contains("sk-or-fb"), "no key in row");

        // Resting-skip row: primary resting entry recorded, one send.
        let rest_row = rows
            .iter()
            .filter(|r| r.rule.as_deref() == Some("systemone-fallback"))
            .find(|r| {
                parse_attempts(r)["attempts"]
                    .as_array()
                    .is_some_and(|a| {
                        !a.is_empty()
                            && a[0]["error"] == json!("resting after recent failure")
                    })
            })
            .expect("resting-skip fallback row");
        let raj = parse_attempts(rest_row);
        assert_eq!(raj["sends"], json!(1), "resting skip is not a send: {raj}");
        assert_eq!(raj["attempts"][0]["conn"], json!("local-judge"));
        crate::rest::JEV_REST.clear(&primary_key);

        // Phase B: single direct explicit model success -> systemone-model.
        let direct = MockServer::start().await;
        clear_listing_cache_for_test();
        Mock::given(method("POST"))
            .and(path("/api/v1/decisions"))
            .and(header("authorization", "Bearer sk-or-direct"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "DIRECT"}}
            })))
            .mount(&direct)
            .await;
        for p in ["/api/v1/models", "/models"] {
            Mock::given(method("GET"))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{
                    "id": "perplexity/pplx-decider-v1.3:free",
                    "architecture": {"output_modalities": ["decisions"]},
                    "pricing": {"prompt": "0", "completion": "0"},
                }]})))
                .mount(&direct)
                .await;
        }
        let mut rt_b = ProxyRuntime::default();
        rt_b.store = Some(store.clone());
        rt_b.upstream_keys = Some(Arc::new(StaticUpstreamKeys(BTreeMap::from([(
            "myor".to_string(),
            "sk-or-direct".to_string(),
        )]))));
        let cfg_b = json!({"duskrouter": {
            "jevProvider": "openrouter",
            "jevUrl": format!("{}/api/v1", direct.uri()),
            "jevModel": "perplexity/pplx-decider-v1.3:free",
            "connections": {
                "myor": {"type": "openrouter", "baseUrl": format!("{}/api/v1", direct.uri())},
            },
        }});
        let (base_b, handle_b) = spawn(state_for(cfg_b, rt_b)).await;
        let resp = client()
            .post(format!("{base_b}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("perplexity/pplx-decider-v1.3:free", "SECRET-STATE-xyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "direct model serves: {}", resp.text().await.unwrap_or_default());
        handle_b.abort();
        let rows_b = rows_of(&store);
        let model_row = rows_b
            .iter()
            .find(|r| r.rule.as_deref() == Some("systemone-model"))
            .expect("direct model row with systemone-model rule");
        let maj = parse_attempts(model_row);
        assert_eq!(maj["sends"], json!(1), "single direct send: {maj}");
        assert_eq!(maj["attempts"].as_array().map(|a| a.len()), Some(1), "one candidate: {maj}");
        assert!(model_row.ttft_ms.is_some_and(|t| t >= 0), "direct row ttft recorded");

        // Phase C: active alias answered by the primary on first candidate.
        let healthy = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "answers": {"tier": {"choice": "PRIMARY"}}
            })))
            .mount(&healthy)
            .await;
        let healthy_url = format!("{}/v1/systemone", healthy.uri());
        crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&healthy_url, "primary-model"));
        let mut rt_c = ProxyRuntime::default();
        rt_c.store = Some(store.clone());
        let cfg_c = cfg_with(&healthy.uri(), "primary-model");
        let (base_c, handle_c) = spawn(state_for(cfg_c, rt_c)).await;
        let resp = client()
            .post(format!("{base_c}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&judge_body("judge", "SECRET-STATE-xyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "primary serves alias");
        handle_c.abort();
        let rows_c = rows_of(&store);
        let active_row = rows_c
            .iter()
            .find(|r| r.rule.as_deref() == Some("systemone-active"))
            .expect("active alias first-try row with systemone-active rule");
        let caj = parse_attempts(active_row);
        assert_eq!(caj["sends"], json!(1), "one send for active first-try: {caj}");
        assert_eq!(caj["attempts"].as_array().map(|a| a.len()), Some(1), "one candidate: {caj}");
        assert!(!active_row.attempts_json.contains("SECRET-STATE"), "no state in active row");
        crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&healthy_url, "primary-model"));
    }

// ---- Slice N3: named decision routers (duskrouter.routers) ----

/// Config with an active local judge plus one named decision router
/// whose judge block targets `named_url` (a local judge endpoint).
fn named_router_cfg(active_url: &str, named_url: &str) -> Value {
    json!({
        "duskrouter": {
            "jevProvider": "custom",
            "jevUrl": active_url,
            "jevModel": "active-model",
            "routers": {
                "lab-decider": {
                    "kind": "decision",
                    "chain": [],
                    "judge": {
                        "provider": "custom",
                        "url": named_url,
                        "model": "named-model",
                    },
                },
            },
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn systemone_named_decision_router_key_and_aliases() {
    let active = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .and(body_partial_json(json!({"model": "active-model"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "answers": {"tier": {"choice": "ACTIVE"}}
        })))
        .mount(&active)
        .await;
    let named = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .and(body_partial_json(json!({"model": "named-model"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "answers": {"tier": {"choice": "NAMED"}}
        })))
        .mount(&named)
        .await;
    clear_listing_cache_for_test();
    let active_url = format!("{}/v1/systemone", active.uri());
    let named_url = format!("{}/v1/systemone", named.uri());
    crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&active_url, "active-model"));
    crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&named_url, "named-model"));
    let cfg = named_router_cfg(&active_url, &named_url);
    let state = state_for(cfg, ProxyRuntime::default());
    let (base, handle) = spawn(state).await;
    let cli = client();

    // Named decision router key resolves to its own judge target.
    let resp = cli
        .post(format!("{base}/v1/systemone"))
        .bearer_auth(VALID_KEY)
        .json(&judge_body("lab-decider", "SECRET-STATE-n3"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "named router key must serve");
    assert_eq!(post_hits(&named).await, 1, "named target must be hit once");
    assert_eq!(post_hits(&active).await, 0, "active target must not be hit for named key");

    // Aliases still resolve to the active judge.
    for alias in ["systemone", "duskrouter-judge", "judge", ""] {
        let mut body = judge_body(alias, "SECRET-STATE-n3");
        if alias.is_empty() {
            body.as_object_mut().unwrap().remove("model");
        }
        let before_named = post_hits(&named).await;
        let resp = cli
            .post(format!("{base}/v1/systemone"))
            .bearer_auth(VALID_KEY)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "alias {alias:?} must serve the active judge");
        assert_eq!(post_hits(&named).await, before_named, "alias {alias:?} must not hit the named target");
    }
    handle.abort();
    crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&active_url, "active-model"));
    crate::rest::JEV_REST.clear(&crate::rest::target_rest_key(&named_url, "named-model"));
}

#[test]
fn judge_model_objects_lists_named_decision_router() {
    let cfg = named_router_cfg("http://127.0.0.1:9/v1/systemone", "http://127.0.0.1:10/v1/systemone");
    let settings = crate::config_store::DuskRouterSettings {
        jev_provider: "custom".to_string(),
        jev_url: "http://127.0.0.1:9/v1/systemone".to_string(),
        jev_model: "active-model".to_string(),
        ..Default::default()
    };
    let objs = judge_model_objects(&ProxyRuntime::default(), &cfg, &settings);
    let named = objs.iter().find(|o| o["id"] == json!("lab-decider"));
    let named = named.expect("named decision router must be listed");
    assert_eq!(named["api"], json!("systemone"));
    assert_eq!(named["systemone"], json!(true));
    assert!(objs.iter().any(|o| o["id"] == json!("active-model") && o["api"] == json!("systemone")),
        "active judge listing must be preserved alongside the named router");
}

#[test]
fn named_decision_routers_inherit_local_judge_url() {
    let cfg = json!({
        "duskrouter": {
            "jevProvider": "openrouter",
            "jevUrl": "https://openrouter.ai/api/v1",
            "localJudgeUrl": "http://192.168.1.30:8013/v1/systemone",
            "routers": {
                "lab-decider": {
                    "kind": "decision",
                    "chain": [],
                    "judge": {
                        "provider": "openrouter",
                        "url": "https://openrouter.ai/api/v1",
                        "model": "some-model",
                    },
                },
            },
        }
    });
    let routers = named_decision_routers(&cfg);
    assert_eq!(routers.len(), 1);
    let r = &routers[0];
    assert_eq!(r.settings.local_judge_url, "http://192.168.1.30:8013/v1/systemone");
    assert_eq!(
        crate::decision_models::local_judge_endpoint_url(&r.settings),
        Some("http://192.168.1.30:8013/v1/systemone".to_string())
    );

    let mut no_local = cfg.clone();
    no_local["duskrouter"]
        .as_object_mut()
        .unwrap()
        .remove("localJudgeUrl");
    let routers = named_decision_routers(&no_local);
    assert_eq!(routers[0].settings.local_judge_url, crate::jev::DEFAULT_JEV_URL);

    // listing cache key must distinguish configs that differ only in local_judge_url.
    let empty_cfg = json!({});
    let s1 = crate::config_store::DuskRouterSettings::default();
    let s2 = crate::config_store::DuskRouterSettings {
        local_judge_url: "http://192.168.1.30:8013/v1/systemone".to_string(),
        ..Default::default()
    };
    assert_ne!(listing_cache_key(&empty_cfg, &s1), listing_cache_key(&empty_cfg, &s2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openrouter_local_judge_target_uses_local_judge_url() {
    // OpenRouter primary: discovered local-judge target must post to the
    // configured localJudgeUrl, never to the OpenRouter jevUrl base.
    let mock = MockServer::start().await;
    clear_listing_cache_for_test();
    let local_listing = format!("{}/v1/models", mock.uri());
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "torchcast-decision-4b-v1.3"}],
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "perplexity/pplx-decider-v1.3:free",
                "architecture": {"output_modalities": ["decisions"]},
            }],
        })))
        .mount(&mock)
        .await;
    let local_endpoint = format!("{}/v1/systemone", mock.uri());
    let cfg = json!({
        "duskrouter": {
            "jevProvider": "openrouter",
            "jevUrl": format!("{}/api/v1", mock.uri()),
            "jevModel": "perplexity/pplx-decider-v1.3:free",
            "localJudgeUrl": local_endpoint,
            "connections": {
                "orconn": {"type": "openrouter", "baseUrl": format!("{}/api/v1", mock.uri())},
            },
        }
    });
    let settings = crate::config_store::build_runtime(&cfg.to_string()).unwrap().duskrouter;
    assert_eq!(
        crate::decision_models::local_judge_listing_url(&settings).as_deref(),
        Some(local_listing.as_str()),
        "listing derives from localJudgeUrl"
    );
    let rt = ProxyRuntime::default();
    let targets = discovered_targets(&rt, &cfg, &settings).await;
    let local = targets
        .iter()
        .find(|t| t.conn == "local-judge")
        .expect("local-judge target discovered from local listing");
    assert_eq!(local.url, local_endpoint, "local-judge posts to localJudgeUrl");
    assert_eq!(local.model, "torchcast-decision-4b-v1.3");
}
}
