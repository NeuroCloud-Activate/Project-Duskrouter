//! Plan Task 20: Catalog refresh + background pollers.
//!
//! Per-connection `/models` refresh into `catalog_models` (wiremock in
//! tests via the connection's base URL), server-side `catalog_page`
//! (limit <= 50), manual
//! overrides surviving refresh, and the Go native-API rule (§28/§30):
//! per-model `api`/`recommended_api` comes from the provider catalog at
//! refresh; unknown stays unknown and ineligible — never defaulted.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::sync::OnceLock;

/// models.dev catalog endpoint (Task 3): blank-field fill source.
pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";

/// One models.dev model entry, prices USD per 1M tokens. Only fields
/// present in the payload are `Some`; absent fields stay `None`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelsDevEntry {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub context: Option<u64>,
    pub max_output: Option<u64>,
    pub vision: Option<bool>,
    pub document: Option<bool>,
    pub audio: Option<bool>,
    pub video: Option<bool>,
    pub reasoning: Option<bool>,
    pub tools: Option<bool>,
    /// models.dev `reasoning_options` `type:"effort"` values, deduped in order.
    pub effort_variants: Vec<String>,
    /// models.dev `type` ("chat" / "embedding" / …).
    pub model_type: Option<String>,
    /// models.dev `/modalities/output` list.
    pub output_modalities: Option<Vec<String>>,
}

/// Test-only models.dev URL override (wiremock stand-in; mirrors
/// `cf_access_certs_url_override` in lib.rs).
#[cfg(test)]
static MODELS_DEV_URL_OVERRIDE: OnceLock<Mutex<Option<String>>> = OnceLock::new();

#[cfg(test)]
pub fn set_models_dev_url_override(url: Option<String>) {
    let slot = MODELS_DEV_URL_OVERRIDE.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap_or_else(|p| p.into_inner()) = url;
}

#[cfg(test)]
pub fn models_dev_url_override() -> Option<String> {
    MODELS_DEV_URL_OVERRIDE
        .get()
        .and_then(|slot| slot.lock().unwrap_or_else(|p| p.into_inner()).clone())
}

use serde_json::Value;

use crate::connections::{
    claude_oauth_usage_windows, elevenlabs_subscription_windows, go_usage_windows,
    openrouter_credits_windows, openrouter_key_windows, usage_key_id, ConnectionConfig,
    ConnectionKind,
};

/// OpenRouter per-key balance snapshot (from the stored `credits`
/// allowance row's raw JSON — see `openrouter_key_windows`). All USD
/// figures are `None` when the meter has not been read yet or the key
/// is unlimited (`limit`/`limit_remaining` null upstream). Exposed for
/// the GUI/api layer (`provider_json`); this module owns the parse.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenRouterBalance {
    pub limit_remaining_usd: Option<f64>,
    pub limit_usd: Option<f64>,
    pub usage_usd: Option<f64>,
    pub limit_reset: Option<String>,
    pub remaining_pct: Option<f64>,
    pub fetched_ms: Option<i64>,
}
use crate::pricing::PriceBook;
use crate::store::{CatalogRow, Store};

/// Cap for pinned catalog/price fetch bodies: a fast or compromised
/// provider must not stream gigabytes into memory inside the
/// 10-15 s request timeout (R5 MEDIUM-1). Same 32 MiB bound as
/// `crate::upstream::MAX_UPSTREAM_BODY_BYTES`.
const MAX_CATALOG_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Chunked capped body read (audio.rs pattern): errors instead of
/// buffering past `MAX_CATALOG_BODY_BYTES`; `err` maps failures.
async fn read_capped_text<E>(
    resp: reqwest::Response,
    err: impl Fn(String) -> E,
) -> std::result::Result<String, E> {
    use futures_util::StreamExt as _;
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| err(e.to_string()))?;
        if buf.len() + chunk.len() > MAX_CATALOG_BODY_BYTES {
            return Err(err(format!(
                "catalog body exceeded {MAX_CATALOG_BODY_BYTES} byte cap"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).map_err(|e| err(e.to_string()))
}

pub use crate::store::CatalogRow as CatalogRowExport;

#[derive(Debug)]
pub enum CatalogError {
    UnknownConnection(String),
    Fetch(String),
    /// HTTP status + parsed `Retry-After` seconds (I1: poller delay floor).
    Http(u16, Option<u64>),
    Parse(String),
    Store(crate::store::StoreError),
}

impl std::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownConnection(id) => write!(f, "unknown connection `{id}`"),
            Self::Fetch(e) => write!(f, "catalog fetch failed: {e}"),
            Self::Http(s, ra) => match ra {
                Some(secs) => write!(f, "catalog fetch HTTP {s} (retry after {secs}s)"),
                None => write!(f, "catalog fetch HTTP {s}"),
            },
            Self::Parse(e) => write!(f, "catalog parse failed: {e}"),
            Self::Store(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for CatalogError {}
impl From<crate::store::StoreError> for CatalogError {
    fn from(e: crate::store::StoreError) -> Self {
        Self::Store(e)
    }
}

pub type Result<T> = std::result::Result<T, CatalogError>;

/// Built-in `claude-bridge` model rows (deploy blocker 2): the harness
/// serves no `/v1/models`, so without seeded rows Claude vanishes from
/// Models, the picker (`/v1/models`) and Savings. Values are the live
/// catalog rows of the removed `claude-headless` connection observed
/// in the store (the router's own price source at removal): fallback
/// only — the models.dev fill supersedes marked-fallback fields when
/// it has data. No cached price was stored there, so the cached price
/// stays `None` until fill. `(model, input_per_m, output_per_m,
/// context, max_output, effort variants)`.
pub const CLAUDE_HARNESS_DEFAULT_MODELS: &[(&str, f64, f64, u64, u64, &[&str])] = &[
    (
        "claude-haiku-5-5",
        0.10,
        0.50,
        1_000_000,
        128_000,
        &["low", "medium", "high", "xhigh", "max"],
    ),
    (
        "claude-sonnet-5-6",
        2.0,
        10.0,
        1_000_000,
        128_000,
        &["low", "medium", "high", "xhigh", "max"],
    ),
    (
        "claude-opus-5-6",
        4.0,
        20.0,
        1_000_000,
        128_000,
        &["low", "medium", "high", "xhigh", "max"],
    ),
];

/// shortcut: prices/context below are UNVERIFIED fallbacks kept only
/// for tier-cost ordering; no alias->Google-model mapping is
/// documented (harness passes these ids verbatim to `agy --model`;
/// public Antigravity docs list versioned models, not these aliases)
/// and models.dev carries none of these ids, so the fill cannot
/// match them. They stay price/limit-fallback marked and context
/// flagged assumed. Upgrade when a documented mapping exists.
/// Built-in `gemini-antigravity` model rows: the harness serves no
/// `/v1/models` (its model list mirrors the harness `MODELS`
/// const), so without seeded rows Gemini can never be routed.
/// `(model, input_per_m, output_per_m, context, max_output, efforts)`.
pub const GEMINI_ANTIGRAVITY_DEFAULT_MODELS: &[(&str, f64, f64, u64, u64, &[&str])] = &[
    (
        "gemini-antigravity-pro",
        1.25,
        10.0,
        1_000_000,
        65_536,
        &["low", "medium", "high"],
    ),
    (
        "gemini-antigravity-flash",
        0.30,
        2.50,
        1_000_000,
        65_536,
        &["low", "medium", "high"],
    ),
    (
        "gemini-antigravity-flash-lite",
        0.10,
        0.40,
        1_000_000,
        65_536,
        &["low", "medium", "high"],
    ),
    (
        "gemini-antigravity-pro-low",
        1.25,
        10.0,
        1_000_000,
        65_536,
        &["low"],
    ),
];

/// Markers on seeded bridge rows: price/limit fields are
/// fallback-seeded, so the models.dev fill may supersede them with
/// fetched data instead of them being treated as authoritative set
/// values. Absent marker = fetched or manual, never overwritten.
const PRICE_FALLBACK_MARKER: &str = "priceFallback";
const LIMIT_FALLBACK_MARKER: &str = "limitFallback";

/// Parse stored `caps_extra_json` into a map (`{}` when absent).
fn caps_map(row: &CatalogRow) -> serde_json::Map<String, Value> {
    row.caps_extra_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// True when `row` still carries the seeded-fallback marker `key`.
fn fallback_marked(row: &CatalogRow, key: &str) -> bool {
    caps_map(row).get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Config-declared modality support for one model (merged-config
/// `duskrouter.models["<conn>/<model>"]` capability keys), or `None`
/// when the config says nothing. Used by config-built candidates
/// when no catalog row is consulted. `kind` is one of
/// `vision|document|audio|video`.
pub fn config_supports(conn: &str, model: &str, config: &Value, kind: &str) -> Option<bool> {
    let dr = config.get("duskrouter")?;
    let canon = format!("{conn}/{model}");
    let entry = dr
        .get("models")
        .and_then(|m| m.get(&canon))
        .or_else(|| {
            dr.get("connections")
                .and_then(|c| c.get(conn))
                .and_then(|c| c.get("models"))
                .and_then(|m| m.get(model))
        })?;
    let names: &[&str] = match kind {
        "vision" => &["supports_vision", "supportsVision", "vision", "image"],
        "document" => &["supports_document", "supportsDocument", "supports_pdf", "supportsPdf", "document", "pdf"],
        "audio" => &["supports_audio", "supportsAudio", "audio"],
        "video" => &["supports_video", "supportsVideo", "video"],
        _ => return None,
    };
    names.iter().find_map(|n| entry.get(*n)).and_then(Value::as_bool)
}

/// Catalog service: connections + store + price book + manual overrides.
/// `manual_overrides` is `{"conn/model": {field: value}}` (B16 feeds it
/// from GUI/config); applied over every refresh so manual values survive.
pub struct CatalogService {
    store: Arc<Store>,
    connections: Mutex<HashMap<String, ConnectionConfig>>,
    price_book: Arc<Mutex<PriceBook>>,
    manual_overrides: HashMap<String, Value>,
    key_for: Option<Arc<dyn Fn(&str) -> Option<String> + Send + Sync>>,
    // SAFETY: no key-writer seam and no renewal state exist here. The
    // router never spends the harness's refresh token (it is not
    // even stored); the CLI owns refresh and pushes access tokens.
    // PERF: 2s candidate memo mirroring adapter's eligibility memo
    // (adapter.rs `catalog_eligible_cached`): `candidate()` does a
    // `catalog_page` read + an `allowance_entry` read on the store's
    // single read-conn mutex, and the proxy hot path asks up to 3x
    // per request — 6 serialized SQLite reads per already-busy
    // request is what the 1.5ms routing budget cannot absorb.
    // Memo lock is never held across a store read. Cleared on
    // catalog/price rewrites; entries newer than the TTL expire.
    // shortcut: 2s staleness ceiling, upgrade when a generation
    // counter exists (eligibility memo keeps its TTL-only pattern).
    candidate_memo: Arc<Mutex<HashMap<(String, String), (Option<crate::upstream::Candidate>, std::time::Instant)>>>,
    /// Live second-pass handles so refresh can return before
    /// models.dev lands; tests join the latest handle instead of
    /// polling the store for the fill.
    models_dev_handles: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Connections whose own meter key was rejected (401/403) on the
    /// last refresh, for the GUI card. In-memory only: cleared on a
    /// successful refresh. Never key material, only the fact.
    key_rejected: Arc<Mutex<HashSet<String>>>,
    /// Live sharing profile + failover chosen account, stamped by the
    /// proxy each request (the merged config is not visible here).
    share_profile: Arc<Mutex<(String, Option<String>)>>,
    /// Claude meter last-attempt times: gates direct
    /// `refresh_allowance` calls to at most one per minute (a token
    /// push may read immediately, repeats within the minute are
    /// skipped). The background poller uses its own per-connection
    /// schedule and does not go through this gate.
    claude_meter_last_attempt: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    /// Post-refresh hook (Task B background seeding): stamped by
    /// `lib.rs` at poller spawn with a closure capturing the serving
    /// `AppState`; fired once per background models pass (never on
    /// the request path) so share groups extend union-only as the
    /// catalog learns new siblings. `None` in tests/legacy mode.
    post_refresh_hook: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
    /// Slice A: user-declared served models per custom connection id
    /// (`duskrouter.connections.<id>.models`), pushed by the live
    /// engine rebuild / providers save. Seeded into the catalog on
    /// every refresh (`apiSource:"config"` rows) so a `/models` 404
    /// never wipes them. Empty/absent = nothing declared.
    declared_models: Arc<Mutex<HashMap<String, Vec<String>>>>,
    /// Manual `funded: true` Zen connection ids (plan Task 5): paid Zen
    /// rows are included by default for these connections regardless of
    /// the live balance signal.
    zen_manual_funded: Arc<Mutex<HashSet<String>>>,
    /// E2: pinned fetch clients cached per (host, resolved addrs)
    /// pin — the SSRF pin is per-URL-resolution, so a client built
    /// for one host/addrs set must never serve another. Repeated
    /// polls of the same connection reuse one client (connection
    /// pooling) instead of building a fresh `reqwest::Client` per
    /// call. `pinned_client_builds` counts builds (test seam).
    pinned_clients: Arc<Mutex<HashMap<(String, Vec<std::net::SocketAddr>), reqwest::Client>>>,
    pinned_client_builds: Arc<std::sync::atomic::AtomicUsize>,
}

impl CatalogService {
    pub fn new(store: Arc<Store>, connections: Vec<ConnectionConfig>) -> Self {
        Self {
            store,
            connections: Mutex::new(
                connections.into_iter().map(|c| (c.id.clone(), c)).collect(),
            ),
            price_book: Arc::new(Mutex::new(PriceBook::new())),
            manual_overrides: HashMap::new(),
            key_for: None,
            candidate_memo: Arc::new(Mutex::new(HashMap::new())),
            models_dev_handles: Mutex::new(Vec::new()),
            key_rejected: Arc::new(Mutex::new(HashSet::new())),
            share_profile: Arc::new(Mutex::new(("balanced".to_string(), None))),
            claude_meter_last_attempt: Arc::new(Mutex::new(HashMap::new())),
            post_refresh_hook: Arc::new(Mutex::new(None)),
            declared_models: Arc::new(Mutex::new(HashMap::new())),
            zen_manual_funded: Arc::new(Mutex::new(HashSet::new())),
            pinned_clients: Arc::new(Mutex::new(HashMap::new())),
            pinned_client_builds: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    /// Slice A: push the declared served-models list for one custom
    /// connection (parsed from `duskrouter.connections.<id>.models`
    /// by [`parse_declared_models_value`]). Trimmed, empty-dropped,
    /// order-preserving deduped here so callers may pass raw lists.
    /// Takes effect on the next refresh (seed + stale prune).
    pub fn set_declared_models(&self, conn_id: &str, models: Vec<String>) {
        let mut out: Vec<String> = Vec::new();
        for m in models {
            let m = m.trim();
            if !m.is_empty() && m != "#" && !m.contains('#') && !out.iter().any(|x| x == m) {
                out.push(m.to_string());
            }
        }
        let mut slot = self
            .declared_models
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if out.is_empty() {
            slot.remove(conn_id);
        } else {
            slot.insert(conn_id.to_string(), out);
        }
    }

    /// Push the manual `funded: true` Zen connection ids (plan Task 5).
    /// Stored catalog rows for those connections are stamped entitled
    /// immediately and carry a static manual override so they do not
    /// decay past the 240 s balance freshness window; rows for removed
    /// ids are reset to non-entitled immediately.
    pub fn set_zen_manual_funded(&self, ids: HashSet<String>) {
        let now = Self::now_ms();
        let previous: HashSet<String> = self
            .zen_manual_funded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        for id in &ids {
            if let Ok(mut rows) = self.store.catalog_rows_for_conn(id) {
                apply_zen_entitlement(&mut rows, true, true, now);
                let _ = self.store.upsert_catalog(rows);
            }
        }
        // Clear rows for any Zen connection no longer in the funded set
        // (including persisted manual stamps from an earlier run).
        let mut clear_ids: HashSet<String> = previous.difference(&ids).cloned().collect();
        for id in self.connection_ids() {
            if !ids.contains(&id) && self.connection_kind(&id) == Some(ConnectionKind::OpenCodeZen) {
                clear_ids.insert(id);
            }
        }
        for id in clear_ids {
            if let Ok(mut rows) = self.store.catalog_rows_for_conn(&id) {
                let any_manual = rows.iter().any(|r| {
                    r.caps_extra_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .and_then(|c| c.get("zenManualFunded").and_then(Value::as_bool))
                        == Some(true)
                });
                if any_manual {
                    apply_zen_entitlement(&mut rows, false, false, now);
                    let _ = self.store.upsert_catalog(rows);
                }
            }
        }
        *self
            .zen_manual_funded
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = ids;
        self.candidate_memo
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    pub(crate) fn store_ref(&self) -> &Store {
        self.store.as_ref()
    }

    fn zen_manual_funded(&self, conn_id: &str) -> bool {
        self.zen_manual_funded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(conn_id)
    }

    /// Slice A: declared served models currently pushed for `conn_id`
    /// (empty when none).
    pub fn declared_models(&self, conn_id: &str) -> Vec<String> {
        self.declared_models
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(conn_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Slice A: seed rows for `conn`'s declared models. One
    /// `CatalogRow` per declared model with
    /// `caps_extra_json = {"api": api, "apiSource": "config",
    /// "eligible": true}` (plus `contextAssumed: false` so
    /// `direct_row_ok` accepts them); `api` is `"embeddings"` when
    /// the model id contains `"embedding"` (case-insensitive),
    /// else `"chat-completions"`. Context/prices stay unknown —
    /// never fabricated.
    fn declared_seed_rows(&self, conn: &ConnectionConfig, fetched_ms: i64) -> Vec<CatalogRow> {
        declared_seed_rows_for(conn, &self.declared_models(conn.id.as_str()), fetched_ms)
    }

    /// Install the background post-refresh hook (Task B): fired once
    /// per background models pass after all connections refreshed.
    /// Registration lives in `lib.rs` (`restart_pollers_for`), mirroring
    /// the api.rs `persist_doc_value` path (clone serving doc → seed →
    /// persist when changed). Idempotent by construction (seed merge
    /// is union-only).
    pub fn set_post_refresh_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self
            .post_refresh_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    /// Fire the post-refresh hook, if installed. Best-effort: a
    /// panicking hook is swallowed on the poller task.
    fn fire_post_refresh_hook(&self) {
        let hook = self
            .post_refresh_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = hook {
            // Fixwave Minor: payload loss ok, silence not — log.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook())).is_err() {
                tracing::warn!("post-refresh hook panicked; payload dropped");
            }
        }
    }

    /// Connection kind for `conn_id` from the live map (type-first
    /// classification seam for adapter cost-first partitioning).
    pub fn connection_kind(&self, conn_id: &str) -> Option<ConnectionKind> {
        self.connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(conn_id)
            .map(|c| c.kind)
    }

    /// `BTreeMap conn -> direct models` for share-group seeding
    /// (same read pattern as api.rs `seed_after_catalog_refresh`):
    /// every live connection's direct-row-ok models, deduped + sorted.
    pub fn models_by_conn(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        let mut out: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
        for conn in self.connection_ids() {
            // FIX2-1: whole connection catalog, not the 50-row page the
            // store clamps a 200 request to - group membership must see
            // members past row 50 on large catalogs.
            let mut models: Vec<String> = self
                .store
                .catalog_rows_for_conn(&conn)
                .unwrap_or_default()
                .iter()
                .filter(|r| !r.model.is_empty() && direct_row_ok(r))
                .map(|r| r.model.clone())
                .collect();
            models.sort();
            models.dedup();
            if !models.is_empty() {
                out.insert(conn, models);
            }
        }
        out
    }

    /// Stamp the live sharing profile (proxy serve-time seam).
    pub fn set_share_profile(&self, profile: String, failover_account: Option<String>) {
        *self
            .share_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = (profile, failover_account);
    }

    /// Current stamped sharing profile + chosen account.
    /// Stored OpenRouter balance for `conn_id` (the `credits` allowance
    /// row refreshed from `/key` or `/credits`), or `None` until the
    /// meter has been read. For the GUI/api layer — callers must NOT
    /// read `allowance_rows` raw JSON themselves.
    pub fn openrouter_balance(&self, conn_id: &str) -> Option<OpenRouterBalance> {
        let rows = self.store.allowance_rows(conn_id).ok()?;
        let row = rows.iter().find(|r| r.window == "credits")?;
        let raw: Value = serde_json::from_str(row.raw_json.as_deref()?).ok()?;
        let num = |k: &str| raw.get(k).and_then(Value::as_f64).filter(|x| x.is_finite());
        // `/credits` rows carry `remaining_usd` + `total_*`; `/key`
        // rows carry `limit_remaining` + `limit` + `usage`.
        let limit_remaining_usd = num("limit_remaining").or_else(|| num("remaining_usd"));
        let limit_usd = num("limit").or_else(|| num("total_credits"));
        let usage_usd = num("usage").or_else(|| num("total_usage"));
        Some(OpenRouterBalance {
            limit_remaining_usd,
            limit_usd,
            usage_usd,
            limit_reset: raw
                .get("limit_reset")
                .and_then(Value::as_str)
                .map(str::to_string),
            remaining_pct: row.remaining_pct,
            fetched_ms: row.fetched_ms,
        })
    }

    pub fn share_profile(&self) -> (String, Option<String>) {
        self.share_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// True when this connection's own meter key was rejected
    /// (HTTP 401/403) on its last refresh. In-memory fact only.
    pub fn key_rejected(&self, conn_id: &str) -> bool {
        self.key_rejected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(conn_id)
    }

    /// Record one provider Test outcome so the Providers row readiness
    /// can go Ready on a successful /models test (and name the failure
    /// after a failed one) instead of falling back to Not ready.
    /// Clears any in-memory meter rejection for the same connection on
    /// success. Returns the stored evidence JSON value.
    #[allow(clippy::too_many_arguments)]
    pub fn record_provider_test(
        &self,
        conn_id: &str,
        ok: bool,
        status: Option<i64>,
        cause: Option<&str>,
        checked_ms: i64,
        key_hint: Option<&str>,
    ) -> serde_json::Value {
        if ok {
            self.key_rejected
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(conn_id);
        }
        let _ = self.store.record_provider_test(conn_id, ok, status, cause, checked_ms, key_hint);
        serde_json::json!({
            "conn": conn_id,
            "ok": ok,
            "status": status,
            "cause": cause.unwrap_or_default(),
            "checked_ms": checked_ms,
            "key_hint": key_hint.unwrap_or_default(),
        })
    }

    /// Latest recorded Test outcome for one connection, if any.
    pub fn provider_test(&self, conn_id: &str) -> Option<serde_json::Value> {
        self.store
            .provider_tests()
            .ok()
            .and_then(|m| m.get(conn_id).cloned())
    }

    pub fn with_manual_overrides(mut self, overrides: HashMap<String, Value>) -> Self {
        self.manual_overrides = overrides;
        self
    }

    pub fn with_key_resolver(
        mut self,
        key_for: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    ) -> Self {
        self.key_for = Some(key_for);
        self
    }

    pub fn price_book(&self) -> Arc<Mutex<PriceBook>> {
        Arc::clone(&self.price_book)
    }

    pub fn connection_ids(&self) -> Vec<String> {
        self.connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// True when at least one connection is live. Startup prune
    /// keys off this: a corrupt/empty config build must never
    /// read as "every connection was removed".
    pub fn has_connections(&self) -> bool {
        !self
            .connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    }

    /// Replace the live connection set (GUI wizard adds/removes
    /// without restart). Running pollers re-read membership each
    /// tick, so a new id starts polling and a removed id stops.
    /// An empty replacement never deletes catalog rows: it is the
    /// shape of a failed/partial config build, not a user removing
    /// every connection.
    pub fn set_connections(&self, conns: Vec<ConnectionConfig>) {
        let replacement_empty = conns.is_empty();
        let removed: Vec<String> = {
            let mut map = self
                .connections
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let keep: std::collections::HashSet<String> =
                conns.iter().map(|c| c.id.clone()).collect();
            let removed: Vec<String> = map
                .keys()
                .filter(|id| !keep.contains(*id))
                .cloned()
                .collect();
            *map = conns.into_iter().map(|c| (c.id.clone(), c)).collect();
            removed
        };
        if !removed.is_empty() && !replacement_empty {
            if let Err(e) = self.store.clear_catalog_for_removed(&removed) {
                tracing::warn!("catalog cleanup for removed connections failed: {e}");
            }
            self.candidate_memo
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
        }
        // Item 5: a newly added claude-bridge connection has no polled
        // catalog (its models_url is /healthz); seed its rows now so a
        // direct pick on a config whose engine was rebuilt after startup
        // never lands on an empty catalog.
        self.seed_harness_catalog();
    }

    /// Startup reconciliation: delete catalog rows for connections
    /// absent from the live set (e.g. a connection removed while down).
    /// Never prunes on an empty live set: a failed/empty config
    /// build at restart would otherwise delete every connection's
    /// catalog and allowance rows.
    pub fn prune_removed_catalog(&self) {
        let live: std::collections::HashSet<String> = self.connection_ids().into_iter().collect();
        if live.is_empty() {
            tracing::warn!(
                "startup catalog prune skipped: no live connections (config build may have failed)"
            );
            return;
        }
        if let Ok(all) = self.store.catalog_rows_all() {
            let removed: Vec<String> = all
                .iter()
                .map(|r| r.conn.clone())
                .filter(|c| !live.contains(c))
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .collect();
            if !removed.is_empty() {
                let _ = self.store.clear_catalog_for_removed(&removed);
                self.candidate_memo
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear();
            }
        }
    }

    /// Seed built-in rows for every live `claude-bridge` connection
    /// (none polled: `models_url` is `/healthz`). Idempotent: existing
    /// rows are kept (manual overrides / models.dev fill survive).
    /// Returns the number of rows newly inserted or re-seeded. A row
    /// still carrying an earlier build's invented fallback marking
    /// (with a stored cached price, which the observed rows never had)
    /// is re-seeded to the observed fallback values; manual overrides
    /// keep their row untouched.
    pub fn seed_harness_catalog(&self) -> usize {
        // `gemini-antigravity`: harness serves no `/models` or
        // `/model/info`; seed its static rows the Claude way.
        let gemini_ids: Vec<String> = self
            .connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|c| c.kind == ConnectionKind::GeminiAntigravity)
            .map(|c| c.id.clone())
            .collect();
        let ids: Vec<String> = self
            .connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|c| c.kind == ConnectionKind::ClaudeBridge)
            .map(|c| c.id.clone())
            .collect();
        let mut seeded = 0usize;
        for conn_id in &gemini_ids {
            seeded += self.seed_static_catalog(conn_id, GEMINI_ANTIGRAVITY_DEFAULT_MODELS, "chat-completions", "gemini");
        }
        if seeded > 0 {
            self.candidate_memo
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
        }
        let mut inserted = 0usize;
        for conn_id in ids {
            let existing = self
                .store
                .catalog_rows_for_conn(&conn_id)
                .unwrap_or_default();
            // Legacy migration, per connection: a row from an earlier
            // build carries the fallback markers AND a stored cached
            // price (observed headless rows never had one). The COALESCE
            // upsert cannot null that cached price away, so clear those
            // rows first; they then re-enter as missing below.
            let mut legacy: Vec<String> = Vec::new();
            for r in &existing {
                if fallback_marked(r, PRICE_FALLBACK_MARKER)
                    && r.cached_input_per_m.is_some()
                    && CLAUDE_HARNESS_DEFAULT_MODELS.iter().any(|(m, ..)| r.model == *m)
                    // Manual rows keep their row untouched: a
                    // hand-set override must survive the legacy
                    // re-seed exactly as it survives refresh.
                    && !self
                        .manual_overrides
                        .contains_key(&format!("{conn_id}/{}", r.model))
                {
                    legacy.push(r.model.clone());
                }
            }
            for model in &legacy {
                let _ = self.store.clear_catalog_row(&conn_id, model);
            }
            let present: Vec<String> = existing
                .iter()
                .filter(|r| !legacy.contains(&r.model))
                .map(|r| r.model.clone())
                .collect();
            let mut fresh = Vec::new();
            for &(model, input, output, context, max_output, efforts) in
                CLAUDE_HARNESS_DEFAULT_MODELS
            {
                if present.iter().any(|m| m == model)
                    || self
                        .manual_overrides
                        .contains_key(&format!("{conn_id}/{model}"))
                {
                    continue;
                }
                let mut caps: serde_json::Map<String, Value> = serde_json::Map::new();
                caps.insert("api".into(), Value::String("messages".into()));
                caps.insert("apiSource".into(), Value::String("connection".into()));
                caps.insert("apiUnknown".into(), Value::Bool(false));
                caps.insert("eligible".into(), Value::Bool(true));
                caps.insert(
                    "contextAssumed".into(),
                    Value::Bool(false),
                );
                caps.insert(PRICE_FALLBACK_MARKER.into(), Value::Bool(true));
                caps.insert(LIMIT_FALLBACK_MARKER.into(), Value::Bool(true));
                caps.insert(
                    "effortVariants".into(),
                    Value::Array(efforts.iter().map(|e| Value::String((*e).into())).collect()),
                );
                fresh.push(CatalogRow {
                    conn: conn_id.clone(),
                    model: model.to_string(),
                    context_window: Some(context as i64),
                    max_output_tokens: Some(max_output as i64),
                    supports_vision: Some(true),
                    supports_document: Some(true),
                    supports_audio: Some(false),
                    supports_video: Some(false),
                    supports_tools: Some(true),
                    supports_reasoning: Some(true),
                    supports_prompt_caching: Some(true),
                    supports_effort_param: Some(true),
                    dialect: Some("anthropic".into()),
                    opencode_only: false,
                    input_per_m: Some(input),
                    output_per_m: Some(output),
                    cached_input_per_m: None,
                    cache_write_per_m: None,
                    price_steps_json: None,
                    step_inherited: false,
                    tags_json: Some(
                        Value::Array(vec![
                            Value::String("claude".into()),
                            Value::String(model.to_string()),
                        ])
                        .to_string(),
                    ),
                    caps_extra_json: Some(Value::Object(caps).to_string()),
                    updated_ms: Some(Self::now_ms()),
                });
            }
            if !fresh.is_empty() {
                let _ = self.store.upsert_catalog(fresh.clone());
                inserted += fresh.len();
            }
        }
        if inserted > 0 {
            self.candidate_memo
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
        }
        inserted + seeded
    }

    /// Seed static rows for one no-`/models` connection kind
    /// (`gemini-antigravity`): same shape as `claude-bridge`
    /// fallbacks — idempotent, manual overrides kept, marked
    /// fallbacks so models.dev fill may supersede.
    fn seed_static_catalog(
        &self,
        conn_id: &str,
        models: &[(&str, f64, f64, u64, u64, &[&str])],
        api: &str,
        tag: &str,
    ) -> usize {
        let existing = match self.store.catalog_rows_for_conn(conn_id) {
            Ok(r) => r,
            Err(_) => Vec::new(),
        };
        let present: Vec<String> = existing.iter().map(|r| r.model.clone()).collect();
        let mut fresh = Vec::new();
        for &(model, input, output, context, max_output, efforts) in models {
            if present.iter().any(|m| m == model)
                || self
                    .manual_overrides
                    .contains_key(&format!("{conn_id}/{model}"))
            {
                continue;
            }
            let mut caps: serde_json::Map<String, Value> = serde_json::Map::new();
            caps.insert("api".into(), Value::String(api.to_string()));
            caps.insert("apiSource".into(), Value::String("connection".into()));
            caps.insert("apiUnknown".into(), Value::Bool(false));
            caps.insert("eligible".into(), Value::Bool(true));
            // shortcut: seeded context/limits are unverified fallbacks
            // (no documented alias->Google-model mapping); flag them
            // assumed so listings never present them as real. Upgrade
            // when a documented mapping enables a verified fill.
            caps.insert("contextAssumed".into(), Value::Bool(true));
            caps.insert(PRICE_FALLBACK_MARKER.into(), Value::Bool(true));
            caps.insert(LIMIT_FALLBACK_MARKER.into(), Value::Bool(true));
            caps.insert(
                "effortVariants".into(),
                Value::Array(efforts.iter().map(|e| Value::String((*e).into())).collect()),
            );
            fresh.push(CatalogRow {
                conn: conn_id.to_string(),
                model: model.to_string(),
                context_window: Some(context as i64),
                max_output_tokens: Some(max_output as i64),
                supports_vision: Some(true),
                supports_document: Some(true),
                supports_audio: Some(false),
                supports_video: Some(false),
                supports_tools: Some(true),
                supports_reasoning: Some(true),
                supports_prompt_caching: Some(true),
                supports_effort_param: Some(!efforts.is_empty()),
                dialect: Some("openai".into()),
                opencode_only: false,
                input_per_m: Some(input),
                output_per_m: Some(output),
                cached_input_per_m: None,
                cache_write_per_m: None,
                price_steps_json: None,
                step_inherited: false,
                tags_json: Some(
                    Value::Array(vec![Value::String(tag.into()), Value::String(model.to_string())])
                        .to_string(),
                ),
                caps_extra_json: Some(Value::Object(caps).to_string()),
                updated_ms: Some(Self::now_ms()),
            });
        }
        let n = fresh.len();
        if n > 0 {
            let _ = self.store.upsert_catalog(fresh);
        }
        n
    }

    /// Live `claude-bridge` connections (never in `poll_connection_ids`:
    /// no `/models` endpoint). Snapshot so the price poller can run
    /// the models.dev fill for them directly.
    fn bridge_connection_ids(&self) -> Vec<ConnectionConfig> {
        self.connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|c| c.kind == ConnectionKind::ClaudeBridge)
            .cloned()
            .collect()
    }

    fn conn_snapshot(&self, conn_id: &str) -> Option<ConnectionConfig> {
        self.connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(conn_id)
            .cloned()
    }

    fn allowance_connection_ids(&self) -> Vec<String> {
        self.connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|c| {
                c.kind.is_go()
                    || c.kind == ConnectionKind::OpenCodeZen
                    || c.kind == ConnectionKind::ClaudeToken
                    || c.kind == ConnectionKind::ClaudeBridge
                    || c.kind == ConnectionKind::OpenRouter
                    || c.kind == ConnectionKind::ElevenLabs
            })
            .map(|c| c.id.clone())
            .collect()
    }

    fn go_connection_ids(&self) -> Vec<String> {
        self.connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|c| c.kind.is_go())
            .map(|c| c.id.clone())
            .collect()
    }

    fn poll_connection_ids(&self) -> Vec<String> {
        self.connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            // Connections with no model-list endpoint (claude-bridge and
            // claudeSidecar: their `models_url` is `/healthz`) are never
            // polled: a 404/429 there would warn every cycle forever.
            // `claude-token` and `elevenlabs` HAVE `/v1/models` endpoints.
            .filter(|c| {
                !matches!(c.kind, ConnectionKind::ClaudeBridge | ConnectionKind::GeminiAntigravity)
                    && !c.models_url.ends_with("/healthz")
            })
            .map(|c| c.id.clone())
            .collect()
    }

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    /// Credential candidates for `conn`, most specific first: the
    /// connection's own key, then — for OpenCode Go connections sharing
    /// one account (`opencode`, `opencode-go`, `opencode-go-a1`, ...) —
    /// sibling Go keys (canonical `opencode-go` preferred). A legacy
    /// duplicate connection whose own key expired (live 401s on
    /// `opencode` while `opencode-go` worked) is then retried with the
    /// working sibling key instead of 401-looping forever.
    fn key_candidates(&self, conn: &ConnectionConfig) -> Vec<String> {
        let Some(key_for) = self.key_for.as_ref() else {
            return Vec::new();
        };
        let mut out: Vec<String> = Vec::new();
        let mut push = |key: Option<String>| {
            if let Some(key) = key.filter(|k| !k.is_empty()) {
                if !out.contains(&key) {
                    out.push(key);
                }
            }
        };
        push(key_for(&conn.id));
        if conn.kind.is_go() {
            for cand in self.go_key_fallback_ids() {
                if cand != conn.id {
                    push(key_for(&cand));
                }
            }
        }
        out
    }

    fn go_key_fallback_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|c| c.kind.is_go())
            .map(|c| c.id.clone())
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
        ids
    }

    /// Meter GETs are strictly per-connection own-key: `opencode` and
    /// `opencode-go` are different accounts, so a Go meter must never
    /// borrow a sibling Go key (identical numbers under both names
    /// would be wrong). Chat/model/price own-key isolation lives in
    /// `catalog_key_candidates` (added below). A Claude-token meter uses its
    /// paired usage token (`<connId>__usage`) when one is saved; every
    /// other non-Go connection keeps plain `key_candidates` order, so
    /// the usage token never reaches chat or catalog paths.
    /// No beta header is ever added here.
    /// Catalog/price fetch keys: a Go account uses ONLY its own key —
    /// never a sibling Go account's — exactly like the meter below.
    /// `opencode` and `opencode-go` are different accounts: borrowing
    /// the sibling key could succeed (200) while reading the wrong
    /// account's catalogue/prices. Non-Go kinds keep
    /// `key_candidates` order unchanged.
    fn catalog_key_candidates(&self, conn: &ConnectionConfig) -> Vec<String> {
        if conn.kind.is_go() {
            return match self.key_for.as_ref() {
                Some(key_for) => key_for(&conn.id).filter(|k| !k.is_empty()).into_iter().collect(),
                None => Vec::new(),
            };
        }
        self.key_candidates(conn)
    }

    fn meter_key_candidates(&self, conn: &ConnectionConfig) -> Vec<String> {
        if conn.kind == ConnectionKind::ClaudeToken
            || conn.kind == ConnectionKind::ClaudeBridge
        {
            if let Some(key_for) = self.key_for.as_ref() {
                let usage_key = key_for(&usage_key_id(&conn.id)).filter(|k| !k.is_empty());
                if let Some(usage_key) = usage_key {
                    return vec![usage_key];
                }
            }
        }
        if conn.kind.is_go() {
            return match self.key_for.as_ref() {
                Some(key_for) => key_for(&conn.id).filter(|k| !k.is_empty()).into_iter().collect(),
                None => Vec::new(),
            };
        }
        self.key_candidates(conn)
    }

    /// E2: cached pinned client for `(host, addrs)` — one build per
    /// distinct pin (SSRF policy unchanged: the pin is resolved and
    /// validated on every call before this lookup; only the client
    /// construction + connection pool is reused).
    fn pinned_client(&self, host: &str, addrs: &[std::net::SocketAddr]) -> std::result::Result<reqwest::Client, CatalogError> {
        let key = (host.to_string(), addrs.to_vec());
        let cache = self.pinned_clients.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(client) = cache.get(&key) {
            return Ok(client.clone());
        }
        drop(cache);
        let client = reqwest::Client::builder()
            .no_proxy()
            .user_agent("node-fetch/2.6.9")
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(15))
            .resolve_to_addrs(host, addrs)
            .build()
            .map_err(|e| CatalogError::Fetch(e.to_string()))?;
        self.pinned_client_builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut cache = self.pinned_clients.lock().unwrap_or_else(|p| p.into_inner());
        Ok(cache.entry(key).or_insert(client).clone())
    }

    /// Test seam: number of pinned clients built so far.
    #[cfg(test)]
    fn pinned_client_build_count(&self) -> usize {
        self.pinned_client_builds.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn get_text(&self, conn: &ConnectionConfig, url: &str) -> Result<String> {
        self.get_text_as(conn, url, self.catalog_key_candidates(conn)).await
    }

    async fn get_text_as(
        &self,
        conn: &ConnectionConfig,
        url: &str,
        mut candidates: Vec<String>,
    ) -> Result<String> {
        crate::ssrf::validate_connection_url(url).map_err(CatalogError::Fetch)?;
        // Fetch-time pin (chat parity): a hostname flipped to a
        // metadata/internal address after the write-time literal
        // check is rejected here; no_proxy client carries the pin.
        let (host, addrs) = crate::ssrf::resolve_and_pin(url, true)
            .await
            .map_err(CatalogError::Fetch)?;
        let client = self.pinned_client(&host, &addrs)?;
        // Sidecar /healthz is unauthenticated: never send saved
        // credentials (or anthropic-version) to it — a manual refresh
        // against a sidecar models_url must not leak the provider key.
        // R6: normalize query/fragment and trailing slash before the
        // guard — "/healthz?x=1" and "/healthz/" are still the probe.
        let is_healthz = {
            let path = url.split(['?', '#']).next().unwrap_or(url);
            path.trim_end_matches('/').ends_with("/healthz")
        };
        if is_healthz {
            candidates.clear();
        }
        if candidates.is_empty() {
            candidates.push(String::new());
        }
        let mut last_status: Option<u16> = None;
        let mut last_retry_after: Option<u64> = None;
        for (idx, key) in candidates.iter().enumerate() {
            let mut req = client.get(url);
            if !key.is_empty() {
                req = match conn.auth_header {
                    "x-api-key" => req.header("x-api-key", key.as_str()),
                    "xi-api-key" => req.header("xi-api-key", key.as_str()),
                    "authorization" => req.bearer_auth(key.as_str()),
                    _ => req.bearer_auth(key.as_str()),
                };
            }
            if !is_healthz && matches!(conn.kind, ConnectionKind::ClaudeToken | ConnectionKind::Anthropic) {
req = req.header("anthropic-version", "2023-06-01");
}
let resp = req.send().await.map_err(|e| CatalogError::Fetch(e.to_string()))?;
            let status = resp.status();
            if status.is_success() {
                return read_capped_text(resp, |e| CatalogError::Fetch(e)).await;
            }
            last_status = Some(status.as_u16());
            // I1: surface Retry-After (seconds form; HTTP-date ignored —
            // reqwest header to_str + parse, clamped to a day).
            last_retry_after = resp.headers().get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|s| s.min(86_400));
            // Auth rejection on a Go connection: try the next sibling key
            // (legacy duplicate with an expired own key). Other statuses
            // and non-Go kinds keep the original single-attempt behavior.
            let retryable = conn.kind.is_go() && matches!(status.as_u16(), 401 | 403);
            if !retryable || idx + 1 >= candidates.len() {
                break;
            }
        }
        Err(CatalogError::Http(last_status.unwrap_or(0), last_retry_after))
    }

    /// Sync wrapper over `finish_refresh_with` (fixture path).
    fn finish_refresh(
        &self,
        conn: &ConnectionConfig,
        payload_text: &str,
        rows: Vec<CatalogRow>,
    ) -> Result<usize> {
        let declared = self.declared_models(&conn.id);
        let zen_manual = self.zen_manual_funded(&conn.id);
        Self::finish_refresh_with(
            &self.store,
            &self.price_book,
            &self.manual_overrides,
            &self.key_rejected,
            &self.candidate_memo,
            &declared,
            zen_manual,
            conn,
            payload_text,
            rows,
        )
    }

    /// E2: `finish_refresh_with` on a blocking thread — the sync
    /// SQLite upsert waits on the single-writer ack (up to 5 s);
    /// running it inline stalls a Tokio worker for that window
    /// (mirrors proxy.rs settlement offload).
    async fn finish_refresh_offloaded(
        &self,
        conn: &ConnectionConfig,
        payload_text: String,
        rows: Vec<CatalogRow>,
    ) -> Result<usize> {
        let declared = self.declared_models(&conn.id);
        let zen_manual = self.zen_manual_funded(&conn.id);
        let store = self.store.clone();
        let price_book = self.price_book.clone();
        let manual_overrides = self.manual_overrides.clone();
        let key_rejected = self.key_rejected.clone();
        let candidate_memo = self.candidate_memo.clone();
        let conn = conn.clone();
        tokio::task::spawn_blocking(move || {
            Self::finish_refresh_with(
                &store,
                &price_book,
                &manual_overrides,
                &key_rejected,
                &candidate_memo,
                &declared,
                zen_manual,
                &conn,
                &payload_text,
                rows,
            )
        })
        .await
        .map_err(|e| CatalogError::Fetch(format!("catalog finish offload failed: {e}")))?
    }

    /// Apply manual overrides + price-book enrichment, feed the book
    /// (Go payload), upsert, and return the stored count. Free of
    /// `&self` so the async refresh path can run it on
    /// `spawn_blocking` (E2: sync SQLite must not stall a Tokio
    /// worker on the writer ack).
    fn finish_refresh_with(
        store: &Arc<Store>,
        price_book: &Arc<Mutex<PriceBook>>,
        manual_overrides: &HashMap<String, Value>,
        key_rejected: &Arc<Mutex<HashSet<String>>>,
        candidate_memo: &Arc<Mutex<HashMap<(String, String), (Option<crate::upstream::Candidate>, std::time::Instant)>>>,
        declared: &[String],
        zen_manual_funded: bool,
        conn: &ConnectionConfig,
        payload_text: &str,
        rows: Vec<CatalogRow>,
    ) -> Result<usize> {
        let mut rows = rows;
        // Slice A: merge config-declared custom models so a `/models`
        // 404/empty listing never wipes them. Discovered rows win for
        // the same model (richer parse); seeds fill only models the
        // payload lacks — except a bare discovered row's inferred
        // `api`/`apiSource`, which the declared seed overrides below.
        // `baseUrl`/key stay untouched — seeds never rebase the
        // connection.
        if conn.kind == ConnectionKind::Custom {
            let fetched_ms = Self::now_ms();
            let discovered = std::collections::HashSet::<String>::from_iter(
                rows.iter().map(|r| r.model.clone()),
            );
            for seed in declared_seed_rows_for(conn, declared, fetched_ms) {
                if !discovered.contains(&seed.model) {
                    rows.push(seed);
                    continue;
                }
                // Declared seed wins `api`/`apiSource` over a bare
                // discovered row: upstream listed the model with no
                // api/supported_endpoints metadata, so parse stamped
                // the kind-default `chat-completions`
                // (`apiSource:"connection"`) and would otherwise hide
                // a declared embeddings model from `/v1/embeddings`.
                // Explicit upstream metadata (`apiSource:"catalog"`)
                // and manual overrides (applied below) still win;
                // non-declared rows are untouched.
                let seed_caps: Value = seed
                    .caps_extra_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or(Value::Null);
                if let Some(row) = rows.iter_mut().find(|r| r.model == seed.model) {
                    let mut caps: Value = row
                        .caps_extra_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or_else(|| serde_json::json!({}));
                    if caps.get("apiSource").and_then(Value::as_str) == Some("connection") {
                        if let Some(api) = seed_caps.get("api") {
                            caps["api"] = api.clone();
                        }
                        if let Some(src) = seed_caps.get("apiSource") {
                            caps["apiSource"] = src.clone();
                        }
                        row.caps_extra_json = Some(caps.to_string());
                    }
                }
            }
        }
        for row in &mut rows {
            if let Some(patch) = manual_overrides.get(&format!("{}/{}", row.conn, row.model)) {
                apply_manual_override(row, patch);
            }
        }
        {
            let mut book = price_book.lock().unwrap_or_else(|p| p.into_inner());
            if conn.kind.is_go() {
                // Finding 3: load under the actual conn id so sibling
                // Go refs (opencode-go-a1/a2) price at Go rates.
                let _ = book.load_go_with_conn(&conn.id, payload_text);
            } else if let Ok(payload) = serde_json::from_str::<Value>(payload_text) {
                book.load_from_models_payload(&conn.id, &payload);
            }
            for row in &mut rows {
                if row.input_per_m.is_none() {
                    row.input_per_m = book.usd_cost_opt(1_000_000, 0, 0, &row.conn, &row.model);
                }
                if row.output_per_m.is_none() {
                    row.output_per_m = book.usd_cost_opt(0, 0, 1_000_000, &row.conn, &row.model);
                }
            }
        }
        // Assumed-context regression: parse synthesizes 128k +
        // contextAssumed=true when the payload lacks a context, and
        // the upsert's COALESCE only defers to a stored value on
        // NULL — so a real context filled earlier (models.dev) would
        // be downgraded to 128k and made direct-ineligible. When the
        // incoming context is assumed, keep the stored context (and
        // its contextAssumed=false) whenever one exists. Same
        // present-wins trap for supports_reasoning: parse always
        // re-derives Some(false/true) (payload flag else id-family
        // heuristic), so a stored true raised by models.dev must not
        // be overwritten by a re-derived false.
        let stored_rows = store.catalog_rows_for_conn(&conn.id).unwrap_or_default();
        if !stored_rows.is_empty() {
            for row in &mut rows {
                let Some(existing) = stored_rows.iter().find(|s| s.model == row.model) else {
                    continue;
                };
                let incoming_assumed = row
                    .caps_extra_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| v.get("contextAssumed").and_then(Value::as_bool))
                    .unwrap_or(false);
                let stored_assumed = existing
                    .caps_extra_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| v.get("contextAssumed").and_then(Value::as_bool))
                    .unwrap_or(false);
                if incoming_assumed && !stored_assumed {
                    if let Some(ctx) = existing.context_window {
                        row.context_window = Some(ctx);
                        if let Some(mut caps) = row
                            .caps_extra_json
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        {
                            caps["contextAssumed"] = Value::Bool(false);
                            row.caps_extra_json = Some(caps.to_string());
                        }
                    }
                }
                if row.supports_reasoning == Some(false)
                    && existing.supports_reasoning == Some(true)
                {
                    row.supports_reasoning = Some(true);
                }
                // Modality survival: a refresh whose listing omits a
                // capability (None) never wipes a known value; a real
                // Some (incl. probe/manual verdicts stored in caps)
                // always wins.
                if row.supports_vision.is_none() {
                    row.supports_vision = existing.supports_vision;
                }
                if row.supports_document.is_none() {
                    row.supports_document = existing.supports_document;
                }
                if row.supports_audio.is_none() {
                    row.supports_audio = existing.supports_audio;
                }
                if row.supports_video.is_none() {
                    row.supports_video = existing.supports_video;
                }
                // Caps keys the fresh fetch does not provide survive:
                // a poller refresh must never wipe `shareWeight` (or any
                // other stored caps: price steps, effort maps, manual
                // enrichments) just because the new payload omits it.
                // Keys present in the fresh caps always win.
                {
                    let fresh: Value = row
                        .caps_extra_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or_else(|| serde_json::json!({}));
                    let stored_caps: Value = existing
                        .caps_extra_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or_else(|| serde_json::json!({}));
                    if let (Some(f_obj), Some(s_obj)) = (fresh.as_object(), stored_caps.as_object()) {
                        let mut merged = s_obj.clone();
                        for (k, v) in f_obj {
                            merged.insert(k.clone(), v.clone());
                        }
                        row.caps_extra_json = Some(Value::Object(merged).to_string());
                    } else if let Some(s_obj) = stored_caps.as_object() {
                        if !s_obj.is_empty() {
                            row.caps_extra_json = Some(stored_caps.to_string());
                        }
                    }
                }
            }
        }
        if conn.kind == ConnectionKind::OpenCodeZen {
            let now = Self::now_ms();
            let entitled = crate::zen_balance::effective_funded(
                zen_manual_funded,
                zen_entitlement_from_store(store, &conn.id, now),
            );
            apply_zen_entitlement(&mut rows, entitled, zen_manual_funded, now);
        }
        let count = rows.len();
        let fresh_models: std::collections::HashSet<String> =
            rows.iter().map(|r| r.model.clone()).collect();
        store.upsert_catalog(rows)?;
        // Mirror stored priced rows into the PriceBook (the payload
        // loaders above never see fill/manual/retained prices, e.g.
        // OpenDesign models priced only by the models.dev fill in an
        // earlier run), then backfill this conn's stored unpriced
        // decisions now that rates may exist.
        if let Ok(stored) = store.catalog_rows_for_conn(&conn.id) {
            let mut book = price_book.lock().unwrap_or_else(|p| p.into_inner());
            seed_price_book_from_rows(&mut book, &stored);
        }
        backfill_unpriced_conn_decisions(store, price_book, conn);
        // Prune stale rows (Go only): its listing is authoritative for
        // the plan, so dropped non-plan entries (decision/embedding)
        // must disappear instead of lingering under upsert-only refresh.
        // Only on a non-empty, apparently-complete listing: an empty
        // or paginated (`has_more` / next-page token) payload may be a
        // partial view, so its absence of a model proves nothing.
        // Other providers may return capped/partial listings, so their
        // valid rows are never pruned here.
        let paginated = serde_json::from_str::<Value>(payload_text).is_ok_and(|p| {
            p.get("has_more").and_then(Value::as_bool).unwrap_or(false)
                || p.get("hasMore").and_then(Value::as_bool).unwrap_or(false)
                || ["next_page_token", "nextPageToken", "next_page", "nextPage"]
                    .iter()
                    .any(|k| p.get(*k).is_some_and(|v| {
                        !(v.is_null()
                            || (v.as_str().is_some_and(|s| s.trim().is_empty()))
                            || v.as_bool() == Some(false))
                    }))
        });
        if conn.kind.is_go() && !fresh_models.is_empty() && !paginated {
            let mut pruned: Vec<String> = Vec::new();
            for stale in &stored_rows {
                if !fresh_models.contains(&stale.model) {
                    // Manual override rows survive the prune even when
                    // absent from the upstream listing (same exemption
                    // seed_harness_catalog applies).
                    let key = format!("{}/{}", conn.id, stale.model);
                    if manual_overrides.contains_key(&key) {
                        continue;
                    }
                    let _ = store.clear_catalog_row(&conn.id, &stale.model);
                    pruned.push(stale.model.clone());
                }
            }
            if !pruned.is_empty() {
                tracing::info!(conn = %conn.id, models = ?pruned, "catalog pruned stale models");
            }
        }
        // Slice A: editing a custom connection's declared list replaces
        // stale declared rows (only rows whose stored caps say
        // `apiSource:"config"` — discovered rows are never pruned
        // here). Runs on every refresh for custom connections, even
        // when the declared list is now empty (user cleared it).
        if conn.kind == ConnectionKind::Custom {
            let declared_set: std::collections::HashSet<String> =
                declared.iter().cloned().collect();
            for stale in &stored_rows {
                if declared_set.contains(&stale.model) {
                    continue;
                }
                let caps: Value = stale
                    .caps_extra_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or(Value::Null);
                if caps.get("apiSource").and_then(Value::as_str) == Some("config") {
                    let _ = store.clear_catalog_row(&conn.id, &stale.model);
                }
            }
        }
        // A successful model-list fetch is readiness evidence too
        // (poller + manual Refresh models both land here), so the
        // Providers row goes Ready without waiting for meter/traffic.
        let _ = store.record_provider_test(
            &conn.id,
            true,
            Some(200),
            Some("ok"),
            Self::now_ms(),
            None,
        );
        key_rejected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&conn.id);
        // Catalog rewrite: candidate memo must not serve stale rows.
        candidate_memo.lock().unwrap_or_else(|p| p.into_inner()).clear();
        Ok(count)
    }

}

/// Seed the in-memory PriceBook from priced catalog rows. Rows are
/// the post-upsert stored values (payload prices, retained prices,
/// or fill/manual prices the payload loaders never saw), so this
/// covers providers whose `/models` payload carries no token prices
/// (OpenDesign) but whose rows the models.dev fill priced. Rows with
/// a non-token pricing basis (request/image/audio/dynamic) are
/// skipped: they have no per-token rates to seed. Payload-loaded
/// book rates are never clobbered (see `PriceBook::seed_catalog_rates`).
fn seed_price_book_from_rows(book: &mut PriceBook, rows: &[CatalogRow]) {
    for row in rows {
        let caps: Value = row
            .caps_extra_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or(Value::Null);
        if matches!(
            pricing_basis_for_caps(&caps).as_str(),
            "request" | "image" | "audio" | "dynamic"
        ) {
            continue;
        }
        book.seed_catalog_rates(
            &row.conn,
            &row.model,
            row.input_per_m,
            row.output_per_m,
            row.cached_input_per_m,
            row.cache_write_per_m,
            row.price_steps_json.as_deref(),
            row.step_inherited,
        );
    }
}

/// Backfill stored decisions for `conn` that settled with
/// `est_cost` NULL (their model was unpriced in the book at settle
/// time) now that catalog seeding may have priced them. Cost math
/// is the book's own (`usd_cost_at_w` at the row's timestamp, same
/// selection/multiplier rules as settlement; uncached input =
/// prompt - cached - cache-write, mirroring `build_decision_row`).
/// Rows still unpriced stay NULL - never $0. Actual-at-list
/// (`api` basis) is mirrored from settlement for pay-as-you-go
/// kinds only: Go-plan rows keep their actual untouched (the plan
/// factor lives in merged config, not here - never fabricated),
/// Claude subscription rows keep `actual` NULL, and rows that
/// already carry an actual (e.g. upstream-reported) keep it.
fn backfill_unpriced_conn_decisions(
    store: &Store,
    price_book: &Arc<Mutex<PriceBook>>,
    conn: &ConnectionConfig,
) {
    let rows = match store.unpriced_decisions_for_conn(&conn.id) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("unpriced-decision backfill read for {} failed: {e}", conn.id);
            return;
        }
    };
    if rows.is_empty() {
        return;
    }
    let set_actual_at_list = !conn.kind.is_go()
        && !matches!(
            conn.kind,
            ConnectionKind::ClaudeBridge | ConnectionKind::ClaudeToken
        );
    let book = price_book.lock().unwrap_or_else(|p| p.into_inner());
    let mut updates: Vec<crate::store::CostBackfill> = Vec::new();
    for row in &rows {
        let Some(model) = row.model.as_deref().filter(|m| !m.is_empty()) else {
            continue;
        };
        let cached = row.cached_tokens.max(0) as u64;
        let write = row.cache_write_tokens.max(0) as u64;
        let uncached = (row.prompt_tokens.max(0) as u64)
            .saturating_sub(cached)
            .saturating_sub(write);
        let Some(est) = book.usd_cost_at_w(
            uncached,
            cached,
            write,
            row.completion_tokens.max(0) as u64,
            &conn.id,
            model,
            row.ts_ms,
        ) else {
            continue;
        };
        let (actual_cost, actual_basis) = if set_actual_at_list
            && row.actual_cost.is_none()
            && matches!(row.actual_basis.as_deref(), None | Some("unpriced"))
        {
            (Some(est), Some("api".to_string()))
        } else {
            (None, None)
        };
        updates.push(crate::store::CostBackfill {
            id: row.id,
            est_cost: est,
            actual_cost,
            actual_basis,
        });
    }
    drop(book);
    if updates.is_empty() {
        return;
    }
    match store.apply_cost_backfill(&updates) {
        Ok(()) => {
            tracing::info!(
                conn = %conn.id,
                rows = updates.len(),
                "backfilled unpriced decisions from catalog prices"
            );
        }
        Err(e) => {
            tracing::warn!("unpriced-decision backfill write for {} failed: {e}", conn.id);
        }
    }
}

/// Second pass (Task 3 regression fix): after `finish_refresh`
/// has stored the rows, fetch models.dev and fill ONLY
/// None/assumed fields on the stored rows, then upsert again.
/// Provider prices stay authoritative; models.dev never
/// overwrites a set value; Go rows untouched. Fetch failure
/// keeps last-good data and never errors the refresh.
/// models.dev provider keys that may describe this connection: the kind's
/// canonical provider first, then the connection id (custom gateways named
/// after a models.dev provider, e.g. "deepseek").
fn models_dev_provider_candidates(conn: &ConnectionConfig) -> Vec<&str> {
    let kind_key = match conn.kind {
        ConnectionKind::OpenCodeGo => Some("opencode-go"),
        ConnectionKind::OpenCodeZen => Some("opencode"),
        ConnectionKind::OpenRouter => Some("openrouter"),
        ConnectionKind::DeepSeek => Some("deepseek"),
        _ => None,
    };
    let mut out = Vec::new();
    if let Some(k) = kind_key {
        out.push(k);
    }
    let id = conn.id.as_str();
    if !id.is_empty() && !out.contains(&id) {
        out.push(id);
    }
    out
}

async fn models_dev_second_pass(
    store: &Arc<Store>,
    candidate_memo: &Arc<Mutex<HashMap<(String, String), (Option<crate::upstream::Candidate>, std::time::Instant)>>>,
    price_book: &Arc<Mutex<PriceBook>>,
    conn: &ConnectionConfig,
) {
    if matches!(conn.kind, ConnectionKind::ElevenLabs) {
        return;
    }
    let Ok(map) = fetch_models_dev().await else {
        return; // last-good rows stay as stored
    };
    let mut rows = match store.catalog_rows_for_conn(&conn.id) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("models.dev fill read for {} failed: {e}", conn.id);
                return;
            }
        };
        if rows.is_empty() {
            return;
        }
        for row in &mut rows {
            let key = row
                .model
                .split_once('/')
                .map(|(_, tail)| tail)
                .unwrap_or(&row.model);
            // Prefer the connection provider's own models.dev entry; the bare
            // key is last-provider-wins (HashMap collision) and is used only
            // when the connection's provider has no models.dev entry.
            let provider_entry = models_dev_provider_candidates(conn).into_iter().find_map(|pk| {
                map.get(&format!("{pk}/{}", row.model)).or_else(|| map.get(&format!("{pk}/{key}")))
            });
            let Some(entry) = provider_entry.or_else(|| map.get(&row.model)).or_else(|| map.get(key)) else {
                continue;
            };
            // Seeded bridge rows carry observed-headless fallback values
            // marked in caps: fetched models.dev data supersedes marked
            // fields. Non-bridge stored rows keep fill-blanks-only.
            let price_fb = fallback_marked(row, PRICE_FALLBACK_MARKER);
            let limit_fb = fallback_marked(row, LIMIT_FALLBACK_MARKER);
            let mut caps = caps_map(row);
            let mut caps_dirty = false;
            if row.input_per_m.is_none() || price_fb {
                if entry.input.is_some() {
                    row.input_per_m = entry.input;
                }
            }
            if row.output_per_m.is_none() || price_fb {
                if entry.output.is_some() {
                    row.output_per_m = entry.output;
                }
            }
            if row.cached_input_per_m.is_none() {
                row.cached_input_per_m = entry.cache_read;
            }
            if price_fb && entry.cache_read.is_some() {
                // Fetched value replaces the stored seeded (or absent) one.
                row.cached_input_per_m = entry.cache_read;
            }
            if row.max_output_tokens.is_none() || limit_fb {
                if let Some(n) = entry.max_output {
                    row.max_output_tokens = Some(n as i64);
                }
            }
            // Clear a fallback marker only when its values were
            // actually replaced by fetched data. A partial entry
            // (no cost / no limits) keeps the marker so a later
            // full fill can still supersede the seeded fallbacks.
            let price_filled = entry.input.is_some() || entry.output.is_some() || entry.cache_read.is_some();
            if price_fb && price_filled {
                caps.remove(PRICE_FALLBACK_MARKER);
                caps_dirty = true;
            }
            if limit_fb && (entry.max_output.is_some() || entry.context.is_some()) {
                caps.remove(LIMIT_FALLBACK_MARKER);
                caps_dirty = true;
            }
            // context_window is never None after parse (assumed
            // 128k): replace only when that assumed value is in
            // place, so a real limit can reach the catalog.
            let caps_v: Value = row
                .caps_extra_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or(Value::Null);
            let assumed_context = caps_v.get("contextAssumed").and_then(Value::as_bool).unwrap_or(false)
                || caps_v.get("contextEstimate").and_then(Value::as_bool).unwrap_or(false);
            if assumed_context || (limit_fb && entry.context.is_some()) {
                if let Some(ctx) = entry.context {
                    row.context_window = Some(ctx as i64);
                    caps["contextAssumed"] = Value::Bool(false);
                    caps.remove("contextEstimate");
                    caps_dirty = true;
                }
            }
            // Per-model effort variants from models.dev replace only an
            // empty list or the generic low/medium/high capability fallback.
            // `entry` is the connection provider's own models.dev entry
            // (computed above); an empty provider list means "no fill".
            {
                if !entry.effort_variants.is_empty() {
                    let current: Vec<&str> = caps
                        .get("effortVariants")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let fresh: Vec<&str> = entry.effort_variants.iter().map(String::as_str).collect();
                    if current != fresh {
                        caps.insert(
                            "effortVariants".to_string(),
                            serde_json::json!(entry.effort_variants),
                        );
                        row.supports_effort_param = Some(true);
                        caps_dirty = true;
                    }
                    if matches!(row.supports_reasoning, None | Some(false)) {
                        row.supports_reasoning = Some(true);
                    }
                }
                // Fill missing modalities/types from this provider's own
                // models.dev entry so upstream embedding rows are not
                // mislabelled as chat-completions.
                if caps.get("outputModalities").is_none() {
                    if let Some(list) = &entry.output_modalities {
                        caps.insert("outputModalities".to_string(), serde_json::json!(list));
                        caps_dirty = true;
                    }
                }
                let dev_embedding = entry.model_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("embedding"))
                    || entry.output_modalities.as_ref().is_some_and(|l| {
                        l.iter().any(|m| m.to_ascii_lowercase().contains("embedding"))
                    });
                let api_source = caps.get("apiSource").and_then(Value::as_str);
                if dev_embedding
                    && api_source.is_none_or(|s| s == "catalog")
                    && !caps
                        .get("api")
                        .and_then(Value::as_str)
                        .is_some_and(|a| a.to_ascii_lowercase().contains("embedding"))
                {
                    caps.insert("api".to_string(), serde_json::json!("embeddings"));
                    caps.insert("apiSource".to_string(), serde_json::json!("catalog"));
                    caps_dirty = true;
                }
            }
            if caps_dirty {
                row.caps_extra_json = Some(Value::Object(caps.clone()).to_string());
            }
            if row.supports_vision.is_none() {
                row.supports_vision = entry.vision;
            }
            if row.supports_document.is_none() {
                row.supports_document = entry.document;
            }
            if row.supports_audio.is_none() {
                row.supports_audio = entry.audio;
            }
            if row.supports_video.is_none() {
                row.supports_video = entry.video;
            }
            if row.supports_tools.is_none() {
                row.supports_tools = entry.tools;
            }
            // supports_reasoning is always Some after parse (id-
            // derived default false): only raise false -> models.dev.
            if row.supports_reasoning == Some(false) {
                if let Some(r) = entry.reasoning {
                    row.supports_reasoning = Some(r);
                }
            }
        }
        // Guard against a concurrent refresh pruning a row while this
        // slow fill ran: re-read current rows and upsert only models
        // still stored, so a pruned row is not resurrected.
        let current_models: std::collections::HashSet<String> =
            match store.catalog_rows_for_conn(&conn.id) {
                Ok(current) => current.into_iter().map(|r| r.model).collect(),
                Err(e) => {
                    tracing::warn!("models.dev fill re-read for {} failed: {e}", conn.id);
                    return;
                }
            };
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|r| current_models.contains(&r.model))
            .collect();
        if rows.is_empty() {
            return;
        }
        // The fill priced catalog rows only; mirror those prices into
        // the PriceBook so settled decisions price instead of
        // landing unpriced (OpenDesign has no priced payload loader).
        {
            let mut book = price_book.lock().unwrap_or_else(|p| p.into_inner());
            seed_price_book_from_rows(&mut book, &rows);
        }
        if let Err(e) = store.upsert_catalog(rows) {
            tracing::warn!("models.dev fill upsert for {} failed: {e}", conn.id);
            return;
        }
        candidate_memo.lock().unwrap_or_else(|p| p.into_inner()).clear();
        backfill_unpriced_conn_decisions(store, price_book, conn);
}

impl CatalogService {
    /// Spawn the models.dev second pass off the refresh path so a
    /// slow/unreachable models.dev can never delay serving. The
    /// fill needs only the store + memo (both `Arc`), so it runs
    /// without holding a `CatalogService`. Returns the handle, or
    /// `None` when no runtime is current (sync fixture path).
    fn spawn_models_dev_second_pass(
        &self,
        conn: ConnectionConfig,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if matches!(conn.kind, ConnectionKind::ElevenLabs) {
            return None;
        }
        let store = Arc::clone(&self.store);
        let memo = Arc::clone(&self.candidate_memo);
        let price_book = Arc::clone(&self.price_book);
        tokio::runtime::Handle::try_current().ok().map(|rt| {
            rt.spawn(async move {
                models_dev_second_pass(&store, &memo, &price_book, &conn).await;
            })
        })
    }

    /// Wait for the latest background models.dev fill (bounded).
    /// Test seam: lets fill assertions observe the completed fill
    /// without changing production `refresh_connection_models`.
    #[cfg(test)]
    async fn await_models_dev_fill(&self) {
        let handle = {
            let mut slot = self
                .models_dev_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            slot.pop()
        };
        if let Some(h) = handle {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), h).await;
        }
    }

    /// Prices-only refresh for one connection (never writes catalog
    /// rows, so `catalog_ref_eligible` routing cannot change): Go
    /// connections load from their `/models` payload (`load_go`);
    /// every other kind prices from its `/models` refresh and the
    /// models.dev fill, so prices-only passes no-op. Failures keep
    /// the last-good book (the book is only touched after a
    /// successful parse).
    pub async fn refresh_connection_prices(&self, conn_id: &str) -> Result<usize> {
        let conn = self.conn_snapshot(conn_id)
            .ok_or_else(|| CatalogError::UnknownConnection(conn_id.to_string()))?;
        if conn.kind.is_go() {
            let text = self.get_text(&conn, &conn.models_url).await?;
            let before = self.price_book.lock().unwrap_or_else(|p| p.into_inner()).models_len();
            {
                let mut book = self.price_book.lock().unwrap_or_else(|p| p.into_inner());
                book.load_go_with_conn(conn_id, &text).map_err(|e| CatalogError::Parse(e.to_string()))?;
            }
            let after = self.price_book.lock().unwrap_or_else(|p| p.into_inner()).models_len();
            return Ok(after.saturating_sub(before));
        }
        // Non-Go kinds price from their `/models` refresh (parsed by
        // `parse_models_payload`) and models.dev fill, so
        // prices-only passes no-op.
        Ok(0)
    }

    /// E2: one models pass over every live connection, fans out
    /// with cap 4 so one slow connection cannot delay the rest.
    /// Per-connection failure isolation matches the sequential
    /// poller (warn + keep last-good rows); the post-refresh hook
    /// fires once after the pass completes.
    async fn run_models_pass_once(self: &Arc<Self>) {
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let mut set = tokio::task::JoinSet::new();
        for conn_id in self.poll_connection_ids() {
            let svc = self.clone();
            let sem = sem.clone();
            set.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else { return };
                if let Err(e) = svc.refresh_connection_models(&conn_id).await {
                    tracing::warn!("catalog models refresh for {conn_id} failed: {e}");
                }
            });
        }
        while let Some(joined) = set.join_next().await {
            if let Err(e) = joined {
                tracing::warn!("catalog models refresh task failed to join: {e}");
            }
        }
        // Task B: background seeding — extend share groups
        // union-only from the refreshed catalog (idempotent;
        // no-op when nothing new is laddered).
        self.fire_post_refresh_hook();
    }

    /// E2: one prices pass over every live connection, bounded
    /// fan-out cap 4; per-connection failure isolation (warn,
    /// keep last-good book).
    async fn run_prices_pass_once(self: &Arc<Self>) {
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let mut set = tokio::task::JoinSet::new();
        for conn_id in self.poll_connection_ids() {
            let svc = self.clone();
            let sem = sem.clone();
            set.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else { return };
                if let Err(e) = svc.refresh_connection_prices(&conn_id).await {
                    tracing::warn!("price refresh for {conn_id} failed: {e}");
                }
            });
        }
        while let Some(joined) = set.join_next().await {
            if let Err(e) = joined {
                tracing::warn!("price refresh task failed to join: {e}");
            }
        }
    }

    /// One immediate background prices-only pass (config-save
    /// rebuilds, whose catalog starts with an empty book). Rebuilds
    /// spawn this instead of a new periodic poller so superseded
    /// catalogs never accumulate pollers.
    pub fn spawn_price_refresh_now(self: Arc<Self>, conn_ids: Vec<String>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            // E2: bounded fan-out (cap 4), per-connection isolation.
            let sem = Arc::new(tokio::sync::Semaphore::new(4));
            let mut set = tokio::task::JoinSet::new();
            for conn_id in conn_ids {
                let svc = self.clone();
                let sem = sem.clone();
                set.spawn(async move {
                    let Ok(_permit) = sem.acquire_owned().await else { return };
                    if let Err(e) = svc.refresh_connection_prices(&conn_id).await {
                        tracing::warn!("price refresh for {conn_id} failed: {e}");
                    }
                });
            }
            while let Some(joined) = set.join_next().await {
                if let Err(e) = joined {
                    tracing::warn!("price refresh task failed to join: {e}");
                }
            }
        })
    }

    /// Background models refresh (startup): one immediate
    /// full pass over every live connection (`refresh_connection_models`
    /// — the same write path as the manual GUI/API refresh), then
    /// every 6 h (a failing connection never shortens the cycle). Live
    /// membership re-read each pass (`poll_connection_ids`), so a
    /// connection added after spawn (e.g. a second Go account saved
    /// later) gets catalog rows without a manual refresh or restart.
    /// Failures keep last-good rows and never block startup.
    pub fn spawn_models_poller(self: Arc<Self>, _conn_ids: Vec<String>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            const INTERVAL_SECS: u64 = 6 * 60 * 60;
            loop {
                // E2: bounded fan-out (cap 4) so one slow
                // connection cannot delay the rest of the pass;
                // per-connection failure isolation + post-pass
                // hook preserved inside `run_models_pass_once`.
                self.run_models_pass_once().await;
                tokio::time::sleep(std::time::Duration::from_secs(INTERVAL_SECS)).await;
            }
        })
    }

    /// Background price refresh (startup): one immediate
    /// prices-only pass over `conn_ids`, then every 6 h (a failing
    /// connection never shortens the cycle). Live
    /// retry after any failure. Never blocks startup; a failed pass
    /// keeps the last-good book.
    pub fn spawn_price_poller(self: Arc<Self>, _conn_ids: Vec<String>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            const INTERVAL_SECS: u64 = 6 * 60 * 60;
            loop {
                // Bridge rows are never model-refreshed (no /models):
                // the models.dev fill IS their price path, driven off
                // this cadence so fetched prices stay current while
                // the seeded fallbacks only cover an empty fill.
                for conn in self.bridge_connection_ids() {
                    if let Some(handle) = self.spawn_models_dev_second_pass(conn) {
                        let mut slot = self
                            .models_dev_handles
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        slot.retain(|h| !h.is_finished());
                        slot.push(handle);
                    }
                }
                // E2: bounded fan-out (cap 4); same per-connection
                // failure isolation as the models poller.
                self.run_prices_pass_once().await;
                tokio::time::sleep(std::time::Duration::from_secs(INTERVAL_SECS)).await;
            }
        })
    }

    /// Refresh one connection's models from its `/models` endpoint
    /// (plain `/models` fallback when configured), parse,
    /// apply manual overrides, upsert, and return the stored count.
    pub async fn refresh_connection_models(&self, conn_id: &str) -> Result<usize> {
        let conn = self.conn_snapshot(conn_id)
            .ok_or_else(|| CatalogError::UnknownConnection(conn_id.to_string()))?;
        // No `/models` endpoint on the gemini harness: seeded
        // rows are the catalog; a manual refresh re-seeds them.
        if conn.kind == ConnectionKind::GeminiAntigravity {
            self.seed_harness_catalog();
            return Ok(self
                .store
                .catalog_rows_for_conn(conn_id)
                .map(|r| r.len())
                .unwrap_or(0));
        }
        let mut urls = vec![conn.models_url.clone()];
        if let Some(fallback) = &conn.models_fallback_url {
            urls.push(fallback.clone());
        }
        let mut last_err: Option<CatalogError> = None;
        for url in &urls {
            match self.get_text(&conn, url).await {
                Ok(text) => {
                    let mut payload: Value = serde_json::from_str(&text)
                        .map_err(|e| CatalogError::Parse(e.to_string()))?;
                    let mut payload_text = text.clone();
                    if conn.kind == ConnectionKind::OpenRouter {
                        // OpenRouter hides speech/transcription models from the
                        // default /models listing; merge that family by id.
                        let sep = if conn.models_url.contains('?') { '&' } else { '?' };
                        let audio_url = format!(
                            "{}{}output_modalities=speech,transcription",
                            conn.models_url, sep
                        );
                        if let Ok(audio_text) = self.get_text(&conn, &audio_url).await {
                            if let Ok(audio_payload) = serde_json::from_str::<Value>(&audio_text) {
                                if let Some(audio_data) = audio_payload.get("data").and_then(Value::as_array) {
                                    let mut merged = payload
                                        .get("data")
                                        .and_then(Value::as_array)
                                        .cloned()
                                        .unwrap_or_default();
                                    let mut seen: std::collections::HashSet<String> = merged
                                        .iter()
                                        .filter_map(|e| e.get("id").and_then(Value::as_str).map(str::to_string))
                                        .collect();
                                    for e in audio_data {
                                        if let Some(id) = e.get("id").and_then(Value::as_str) {
                                            if seen.insert(id.to_string()) {
                                                merged.push(e.clone());
                                            }
                                        }
                                    }
                                    if let Some(obj) = payload.as_object_mut() {
                                        obj.insert("data".to_string(), Value::Array(merged));
                                    } else {
                                        payload = serde_json::json!({"data": Value::Array(merged)});
                                    }
                                    payload_text = payload.to_string();
                                }
                            }
                        }
                    }
                    let rows = parse_models_payload(&conn, &payload, Self::now_ms());
                    // Regression fix: store IMMEDIATELY after parse.
                    // models.dev fill runs afterwards (second pass,
                    // awaited only briefly) and must never delay
                    // serving behind a slow download.
                    let count = self.finish_refresh_offloaded(&conn, payload_text, rows).await?;
                    if let Some(handle) = self.spawn_models_dev_second_pass(conn.clone()) {
                        {
                            let mut slot = self
                                .models_dev_handles
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            slot.retain(|h| !h.is_finished());
                            slot.push(handle);
                        }
                        // Fast path (healthy models.dev): briefly
                        // wait so the fill lands with this refresh.
                        // Slow/unreachable: return on time; the
                        // spawned fill still lands later.
                        let latest = {
                            let mut slot = self
                                .models_dev_handles
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            slot.pop()
                        };
                        if let Some(h) = latest {
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_millis(200),
                                h,
                            )
                            .await;
                        }
                    }
                    return Ok(count);
                }
                Err(e) => {
                    // Record the failed fetch as readiness evidence so
                    // the row names the cause instead of vague Not ready.
                    let (status, cause) = match &e {
                        CatalogError::Http(s, _) => (*s, format!("http_{s}")),
                        _ => (0, "network".to_string()),
                    };
                    // E2: sync store write off the async worker.
                    let store = self.store.clone();
                    let conn_id_owned = conn_id.to_string();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = store.record_provider_test(
                            &conn_id_owned,
                            status >= 200 && status < 300,
                            Some(i64::from(status)),
                            Some(&cause),
                            Self::now_ms(),
                            None,
                        );
                    })
                    .await;
                    last_err = Some(e);
                }
            }
        }
        // Slice A: every `/models` URL failed (e.g. 404 on a custom
        // endpoint) — config-declared models still seed (finish_refresh
        // merges them on the success path), pruned stale declared
        // rows, count returned as stored. Non-custom kinds keep the
        // existing hard error.
        if conn.kind == ConnectionKind::Custom {
            let seeds = self.declared_seed_rows(&conn, Self::now_ms());
            if !seeds.is_empty() {
                // E2: sync store reads/writes off the async worker.
                let store = self.store.clone();
                let candidate_memo = self.candidate_memo.clone();
                let conn_id_owned = conn.id.clone();
                return match tokio::task::spawn_blocking(move || -> Result<usize> {
                    let declared: std::collections::HashSet<String> =
                        seeds.iter().map(|r| r.model.clone()).collect();
                    let stored = store.catalog_rows_for_conn(&conn_id_owned).unwrap_or_default();
                    for stale in &stored {
                        if declared.contains(&stale.model) {
                            continue;
                        }
                        let caps: Value = stale
                            .caps_extra_json
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .unwrap_or(Value::Null);
                        if caps.get("apiSource").and_then(Value::as_str) == Some("config") {
                            let _ = store.clear_catalog_row(&conn_id_owned, &stale.model);
                        }
                    }
                    store.upsert_catalog(seeds)?;
                    candidate_memo.lock().unwrap_or_else(|p| p.into_inner()).clear();
                    Ok(store.catalog_rows_for_conn(&conn_id_owned).map(|r| r.len()).unwrap_or(0))
                })
                .await
                {
                    Ok(r) => r,
                    Err(e) => Err(CatalogError::Fetch(format!("catalog fallback seed offload failed: {e}"))),
                };
            }
        }
        Err(last_err.unwrap_or_else(|| CatalogError::Fetch("no models url".into())))
    }


/// Refresh a connection's usage meter into `allowance_windows`
    /// (Go: primary `/v1/usage`, legacy `/zen/go/v1/usage` fallback;
    /// Claude-token: the absolute OAuth usage URL, read with the
    /// paired usage token when saved. No `anthropic-beta` header.)
    /// Delay after a failed allowance poll: `max(120, Retry-After)`
    /// normally; a Claude meter 429 with a zero or absent Retry-After
    /// waits at least 5 min. On success Claude waits 120 s: comfortably
    /// under the 240 s allowance-freshness window (`FRESH_WINDOW_MS`),
    /// so a reading never expires before the next poll, while still
    /// honouring the 1-read/min direct-call gate in
    /// `refresh_allowance_inner` (the poller bypasses that gate; this
    /// schedule is its throttle). Go keeps the caller interval.
    fn poll_delay(
        kind: ConnectionKind,
        interval_secs: u64,
        err: Option<&CatalogError>,
    ) -> std::time::Duration {
        let is_claude = matches!(
            kind,
            ConnectionKind::ClaudeToken | ConnectionKind::ClaudeBridge
        );
        match err {
            None => std::time::Duration::from_secs(if is_claude {
                120.max(interval_secs)
            } else {
                interval_secs
            }),
            Some(e) => {
                let ra = match e {
                    CatalogError::Http(_, Some(secs)) => *secs,
                    _ => 0,
                };
                let floor = if is_claude
                    && matches!(e, CatalogError::Http(429, _))
                    && ra == 0
                {
                    300
                } else {
                    120
                };
                std::time::Duration::from_secs(floor.max(ra).max(interval_secs))
            }
        }
    }

    pub async fn refresh_allowance(&self, conn_id: &str) -> Result<usize> {
        self.refresh_allowance_inner(conn_id, false).await
    }

    async fn refresh_allowance_inner(
        &self,
        conn_id: &str,
        bypass_gate: bool,
    ) -> Result<usize> {
        let conn = self.conn_snapshot(conn_id)
            .ok_or_else(|| CatalogError::UnknownConnection(conn_id.to_string()))?;
        // Zen entitlement must come from an authenticated listing: a keyless
        // request returns the whole public catalogue and proves nothing.
        if conn.kind == ConnectionKind::OpenCodeZen {
            let has_key = self
                .key_for
                .as_ref()
                .and_then(|kf| kf(&conn.id))
                .is_some_and(|k| !k.trim().is_empty());
            if !has_key {
                let store = self.store.clone();
                let cid = conn_id.to_string();
                let now = Self::now_ms();
                let manual = self.zen_manual_funded(conn_id);
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = store.clear_allowance(&cid);
                    if let Ok(mut rows) = store.catalog_rows_for_conn(&cid) {
                        apply_zen_entitlement(
                            &mut rows,
                            crate::zen_balance::effective_funded(manual, Some(false)),
                            manual,
                            now,
                        );
                        let _ = store.upsert_catalog(rows);
                    }
                })
                .await;
                return Ok(0);
            }
        }
        // Claude direct-call gate: at most one meter read per minute.
        // A token push may still trigger one immediate read; repeats
        // within the minute return the stored count without fetching.
        // The poller passes bypass_gate (its schedule is the throttle).
        let is_claude = matches!(
            conn.kind,
            ConnectionKind::ClaudeToken | ConnectionKind::ClaudeBridge
        );
        if is_claude && !bypass_gate {
            let now = std::time::Instant::now();
            // Final-review MEDIUM: decide the gate inside a
            // scope so the !Send MutexGuard never lives
            // across the awaited offload below.
            let within_gate = {
                let mut gate = self
                    .claude_meter_last_attempt
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let within = matches!(
                    gate.get(conn_id),
                    Some(last) if now.duration_since(*last) < std::time::Duration::from_secs(60)
                );
                if !within {
                    gate.insert(conn_id.to_string(), now);
                }
                within
            };
            if within_gate {
                let store = self.store.clone();
                let conn_id_owned = conn_id.to_string();
                let count = tokio::task::spawn_blocking(move || {
                    store
                        .allowance_entry(&conn_id_owned)
                        .map(|e| e.pointer("/remaining").and_then(Value::as_object).map(|o| o.len()).unwrap_or(0))
                        .unwrap_or(0)
                })
                .await
                .map_err(|e| CatalogError::Fetch(format!("catalog allowance read offload failed: {e}")))?;
                return Ok(count);
            }
        }
        // SAFETY: the router must never spend the harness CLI's
        // refresh token. Renewal was removed: the CLI owns refresh,
        // and the pushed access token is used read-only for the meter
        // until the next push replaces it.
        let mut urls: Vec<String> = Vec::new();
        if let Some(u) = &conn.meter_url {
            urls.push(u.clone());
        }
        if let Some(u) = &conn.meter_fallback_url {
            urls.push(u.clone());
        }
        let mut last_err: Option<CatalogError> = None;
        for url in &urls {
            match self.get_text_as(&conn, url, self.meter_key_candidates(&conn)).await {
                Ok(text) => {
                    let payload: Value = serde_json::from_str(&text)
                        .map_err(|e| CatalogError::Parse(e.to_string()))?;
                    let rows = if conn.kind == ConnectionKind::ClaudeToken
                        || conn.kind == ConnectionKind::ClaudeBridge
                    {
                        claude_oauth_usage_windows(conn_id, &payload, Self::now_ms())
                    } else if conn.kind == ConnectionKind::OpenRouter {
                        // `/credits` payloads carry `total_credits`; the
                        // standard-key `/key` payload carries `limit`.
                        if payload.pointer("/data/total_credits").is_some() {
                            openrouter_credits_windows(conn_id, &payload, Self::now_ms())
                        } else {
                            openrouter_key_windows(conn_id, &payload, Self::now_ms())
                        }
                    } else if conn.kind == ConnectionKind::OpenCodeZen {
                        match crate::connections::zen_balance_windows(conn_id, &payload, Self::now_ms()) {
                            Ok(rows) => rows,
                            Err(e) => {
                                last_err = Some(CatalogError::Parse(e));
                                continue;
                            }
                        }
                    } else if conn.kind == ConnectionKind::ElevenLabs {
                        elevenlabs_subscription_windows(conn_id, &payload, Self::now_ms())
                    } else {
                        go_usage_windows(conn_id, &payload, Self::now_ms())
                    };
                    let count = rows.len();
                    let zen_manual = conn.kind == ConnectionKind::OpenCodeZen
                        && self.zen_manual_funded(conn_id);
                    let zen_entitled = if conn.kind == ConnectionKind::OpenCodeZen {
                        let balance =
                            Some(rows.first().and_then(|r| r.remaining_pct).unwrap_or(0.0) >= 1.0);
                        crate::zen_balance::effective_funded(zen_manual, balance)
                    } else {
                        false
                    };
                    // Final-review MEDIUM: acked single-writer
                    // upsert (up to 5 s ack) must not stall a
                    // Tokio worker inline.
                    let store = self.store.clone();
                    tokio::task::spawn_blocking(move || store.record_allowance(rows))
                        .await
                        .map_err(|e| CatalogError::Fetch(format!("catalog allowance write offload failed: {e}")))??;
                    self.key_rejected
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(conn_id);
                    if conn.kind == ConnectionKind::OpenCodeZen {
                        let store = self.store.clone();
                        let cid = conn_id.to_string();
                        let now = Self::now_ms();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(mut rows) = store.catalog_rows_for_conn(&cid) {
                                apply_zen_entitlement(&mut rows, zen_entitled, zen_manual, now);
                                let _ = store.upsert_catalog(rows);
                            }
                        })
                        .await;
                    }
                    return Ok(count);
                }
                Err(e) => last_err = Some(e),
            }
        }
        // Per-account isolation: an auth failure (401/403) or no own key
        // means this connection's stored numbers are not its own — clear
        // them so a borrowed/stale number cannot keep displaying.
        // Transient failures (5xx/network/429/parse) keep last rows;
        // staleness (>240s) already drops them from weighting.
        let auth_failed = matches!(&last_err, Some(CatalogError::Http(401 | 403, _)))
            || (conn.kind.is_go()
                && self.key_for.as_ref().is_none_or(|kf| {
                    kf(&conn.id).filter(|k| !k.is_empty()).is_none()
                }));
        if auth_failed {
            // Final-review MEDIUM: acked clear off the async
            // worker; JoinError warns like a clear failure.
            let store = self.store.clone();
            let conn_id_owned = conn_id.to_string();
            let cleared = tokio::task::spawn_blocking(move || store.clear_allowance(&conn_id_owned))
                .await
                .map_err(|e| format!("allowance clear offload failed: {e}"))
                .and_then(|r| r.map_err(|e| e.to_string()));
            if cleared.is_err() {
                tracing::warn!("allowance clear for {conn_id} failed");
            }
            if conn.kind == ConnectionKind::OpenCodeZen {
                let store = self.store.clone();
                let cid = conn_id.to_string();
                let now = Self::now_ms();
                let manual = self.zen_manual_funded(conn_id);
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(mut rows) = store.catalog_rows_for_conn(&cid) {
                        apply_zen_entitlement(
                            &mut rows,
                            crate::zen_balance::effective_funded(manual, Some(false)),
                            manual,
                            now,
                        );
                        let _ = store.upsert_catalog(rows);
                    }
                })
                .await;
            }
        }
        if matches!(&last_err, Some(CatalogError::Http(401 | 403, _))) {
            self.key_rejected
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(conn_id.to_string());
        }
        match last_err {
            Some(e) => Err(e),
            None => Ok(0), // no meter on this connection type
        }
    }

    /// Background Go meter poller (Task 20): every 60 s per connection,
    /// backing off to 120 s after a failed poll so one failure stays inside
    /// the 240 s forecast-freshness window. B16/main
    /// spawns this once at startup; keys resolve via `with_key_resolver`.
    pub fn spawn_allowance_poller(self: Arc<Self>, conn_ids: Vec<String>) -> tokio::task::JoinHandle<()> {
        self.spawn_allowance_poller_with_interval(conn_ids, 60)
    }

    /// E2: one allowance tick over every due connection, bounded
    /// fan-out cap 4 so one slow meter cannot delay the rest of
    /// the tick. Per-connection `Retry-After` scheduling is
    /// preserved: results (conn, delay) are collected and written
    /// into `next_due` after the join, exactly as the sequential
    /// loop wrote them inline.
    async fn run_allowance_pass_once(
        self: &Arc<Self>,
        next_due: &mut HashMap<String, tokio::time::Instant>,
        interval_secs: u64,
    ) {
        let conn_ids = self.allowance_connection_ids();
        let now = tokio::time::Instant::now();
        let due_ids: Vec<String> = conn_ids
            .into_iter()
            .filter(|id| !next_due.get(id).is_some_and(|d| *d > now))
            .collect();
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let mut set: tokio::task::JoinSet<(String, std::time::Duration)> = tokio::task::JoinSet::new();
        for conn_id in due_ids {
            let svc = self.clone();
            let sem = sem.clone();
            set.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return (conn_id, std::time::Duration::from_secs(interval_secs));
                };
                // Kind for the delay rule; an unknown/removed
                // connection falls back to OpenAi (non-Claude).
                let kind = svc
                    .conn_snapshot(&conn_id)
                    .map(|c| c.kind)
                    .unwrap_or(ConnectionKind::OpenAi);
                let next = match svc.refresh_allowance_inner(&conn_id, true).await {
                    Ok(_) => CatalogService::poll_delay(kind, interval_secs, None),
                    Err(e) => {
                        tracing::warn!("allowance poll for {conn_id} failed: {e}");
                        // I1: honor provider Retry-After as the floor,
                        // per connection only. A failed poll keeps
                        // the last stored reading (the gate and the
                        // error path never clear it on 429).
                        CatalogService::poll_delay(kind, interval_secs, Some(&e))
                    }
                };
                (conn_id, next)
            });
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((conn_id, next)) => {
                    next_due.insert(conn_id, tokio::time::Instant::now() + next);
                }
                Err(e) => {
                    tracing::warn!("allowance poll task failed to join: {e}");
                }
            }
        }
    }

    fn spawn_allowance_poller_with_interval(
        self: Arc<Self>,
        _conn_ids: Vec<String>,
        interval_secs: u64,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            // D2: per-connection next-due times — one connection's
            // Retry-After must not stall the others.
            let mut next_due: HashMap<String, tokio::time::Instant> = HashMap::new();
            loop {
                // Live membership: re-read each tick so connections
                // added/removed after spawn start/stop polling.
                let conn_ids = self.allowance_connection_ids();
                next_due.retain(|id, _| conn_ids.iter().any(|c| c == id));
                self.run_allowance_pass_once(&mut next_due, interval_secs).await;
                let wake = next_due
                    .values()
                    .min()
                    .map(|d| d.saturating_duration_since(tokio::time::Instant::now()))
                    .unwrap_or_else(|| {
                        std::time::Duration::from_secs(interval_secs.min(1).max(1))
                    });
                tokio::time::sleep(wake.max(std::time::Duration::from_millis(50))).await;
            }
        })
    }

    /// Parse + store one already-fetched models payload (tests/fixtures).
    pub fn refresh_from_payload(&self, conn_id: &str, payload: &str) -> Result<usize> {
        let conn = self
            .conn_snapshot(conn_id)
            .ok_or_else(|| CatalogError::UnknownConnection(conn_id.to_string()))?;
        let value: Value = serde_json::from_str(payload).map_err(|e| CatalogError::Parse(e.to_string()))?;
        let rows = parse_models_payload(&conn, &value, Self::now_ms());
        // Sync fixture path: no network, no models.dev fill.
        self.finish_refresh(&conn, payload, rows)
    }

    /// Server-side catalog page (limit <= 50, default 50).
    pub fn catalog_page(&self, q: &str, conn: Option<&str>, limit: usize) -> Vec<CatalogRow> {
        match self.store.catalog_page(q, conn, limit) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("catalog_page failed: {e}");
                Vec::new()
            }
        }
    }

    /// Candidate for the B12 translator / walk, from a stored row plus
    /// this connection's base URL in `meta` (`baseUrl`, `effortMap`,
    /// `supports_output_config_effort`, `api`, `apiSource`).
    /// Upsert one catalog row (probe verdict persistence).
    pub fn store_upsert_row(&self, row: CatalogRow) -> std::result::Result<(), crate::store::StoreError> {
        let r = self.store.upsert_catalog_row(row)?;
        self.candidate_memo
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        Ok(r)
    }

    /// Record a runtime modality rejection for one model: same
    /// verdict record probes write, persisted in the row caps so
    /// later requests skip the model up front. Fire-and-forget on
    /// the request path (store write is acked off-path).
    pub fn record_modality_rejection(
        &self,
        conn: &str,
        model: &str,
        kind: crate::context_fit::Modality,
    ) {
        let Some(mut row) = self
            .catalog_page(model, Some(conn), 50)
            .into_iter()
            .find(|r| r.model == model)
        else {
            return;
        };
        crate::probes::record_verdict_in_row(
            &mut row,
            kind,
            &crate::probes::ProbeVerdict {
                capable: false,
                at_ms: Self::now_ms(),
                version: crate::probes::PROBE_VERSION,
                source: "rejection",
            },
        );
        let _ = self.store_upsert_row(row);
    }

    pub fn candidate(&self, conn_id: &str, model: &str) -> Option<crate::upstream::Candidate> {
        // PERF: memo hit within the 2s TTL skips both store reads
        // (same discipline as adapter's eligibility memo: lock
        // released before any catalog_page/allowance_entry read).
        let key = (conn_id.to_string(), model.to_string());
        {
            let memo = self.candidate_memo.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((cand, at)) = memo.get(&key) {
                if at.elapsed() < std::time::Duration::from_secs(2) {
                    return cand.clone();
                }
            }
        }
        let computed = self.compute_candidate(conn_id, model);
        let mut memo = self.candidate_memo.lock().unwrap_or_else(|p| p.into_inner());
        memo.retain(|_, (_, at)| at.elapsed() < std::time::Duration::from_secs(2));
        memo.insert(key, (computed.clone(), std::time::Instant::now()));
        computed
    }

    fn compute_candidate(&self, conn_id: &str, model: &str) -> Option<crate::upstream::Candidate> {
        // Removed connections never become candidates: stale rows must
        // not resurrect them (direct picks share-group siblings).
        if self.conn_snapshot(conn_id).is_none() {
            return None;
        }
        let rows = self.catalog_page(model, Some(conn_id), 50);
        let row = rows.iter().find(|r| r.model == model)?;
        let mut cand = candidate_for_row(row);
        // Issue 5: decide from CURRENT usage, never a stale caps stamp.
        // Auth-failed (in-memory key_rejected) or live weight missing /
        // stale / zero => drop shareWeight so proxy w>0 gate leaves
        // this sibling out. Live weight stamps over any caps value.
        let live_w: Option<f64> = if self.key_rejected(conn_id) {
            None
        } else if let Ok(entry) = self.store.allowance_entry(conn_id) {
            let has_windows = entry
                .get("remaining")
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty());
            if has_windows {
                let (profile, chosen) = self.share_profile();
                let mut doc = serde_json::json!({
                    "loadBalanceProfile": profile,
                    "usage": { conn_id: entry.clone() },
                });
                if let Some(c) = chosen {
                    doc["failoverAccount"] = serde_json::json!(c);
                }
                match share_weight_from_doc(&doc, conn_id, model, &entry, &profile, None, Self::now_ms()) {
                    Some(w) if w.is_finite() && w > 0.0 => Some(w),
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };
        match live_w {
            Some(w) => {
                cand.meta.insert("shareWeight".to_string(), serde_json::json!(w));
            }
            None => {
                cand.meta.remove("shareWeight");
            }
        }
        if let Some(conn) = self.conn_snapshot(conn_id) {
            cand.meta
                .insert("baseUrl".to_string(), Value::String(conn.base_url.clone()));
            cand.meta.insert(
                "connectionType".to_string(),
                Value::String(conn.kind.as_str().to_string()),
            );
        } else if conn_id.starts_with("opencode-go") {
            cand.meta.insert(
                "connectionType".to_string(),
                Value::String("opencode-go".to_string()),
            );
        }
        Some(cand)
    }
}

/// Parse one models.dev payload into per-model entries keyed by model
/// id. Only fields present in the payload become `Some`; every other
/// field stays `None` (the fill layer only writes `None` row fields).
/// True when a modality list (any shape/value casing) names `want`.
fn modality_list_contains(list: Option<&Value>, want: &str) -> Option<bool> {
    list.and_then(Value::as_array).map(|items| {
        items.iter().any(|x| x.as_str().is_some_and(|s| s.eq_ignore_ascii_case(want)))
    })
}

fn parse_models_dev(payload: &Value) -> HashMap<String, ModelsDevEntry> {
    let mut out: HashMap<String, ModelsDevEntry> = HashMap::new();
    let Some(providers) = payload.as_object() else {
        return out;
    };
    for (provider_id, provider) in providers {
        let Some(models) = provider.get("models").and_then(Value::as_object) else {
            continue;
        };
        for (model_id, entry) in models {
            let cost = entry.pointer("/cost");
            let modalities = entry.pointer("/modalities/input")
                .or_else(|| entry.pointer("/capabilities/input"))
                .or_else(|| entry.get("input_modalities"));
            let vision = modality_list_contains(modalities, "image")
                .or_else(|| entry.get("vision").and_then(Value::as_bool));
            let document = modality_list_contains(modalities, "pdf")
                .or_else(|| modality_list_contains(modalities, "document"))
                .or_else(|| modality_list_contains(modalities, "file"));
            let audio = modality_list_contains(modalities, "audio");
            let video = modality_list_contains(modalities, "video");
            let reasoning = entry
                .get("reasoning")
                .and_then(Value::as_bool)
                .or_else(|| entry.pointer("/capabilities/reasoning").and_then(Value::as_bool));
            let effort_variants: Vec<String> = entry
                .get("reasoning_options")
                .and_then(Value::as_array)
                .map(|opts| {
                    let mut seen = HashSet::new();
                    opts.iter()
                        .filter(|o| o.get("type").and_then(Value::as_str) == Some("effort"))
                        .filter_map(|o| o.get("values").and_then(Value::as_array))
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .filter(|s| seen.insert(s.to_string()))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let output_modalities = entry
                .pointer("/modalities/output")
                .or_else(|| entry.get("output_modalities"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect());
            let entry_val = ModelsDevEntry {
                input: cost.and_then(|c| c.get("input")).and_then(Value::as_f64),
                output: cost.and_then(|c| c.get("output")).and_then(Value::as_f64),
                cache_read: cost.and_then(|c| c.get("cache_read")).and_then(Value::as_f64),
                context: entry
                    .pointer("/limit/context")
                    .and_then(Value::as_u64)
                    .or_else(|| entry.pointer("/limit/context").and_then(Value::as_i64).and_then(|n| u64::try_from(n).ok())),
                max_output: entry
                    .pointer("/limit/output")
                    .and_then(Value::as_u64)
                    .or_else(|| entry.pointer("/limit/output").and_then(Value::as_i64).and_then(|n| u64::try_from(n).ok())),
                vision,
                document,
                audio,
                video,
                reasoning,
                tools: entry
                    .get("tool_call")
                    .and_then(Value::as_bool)
                    .or_else(|| entry.pointer("/capabilities/tool_call").and_then(Value::as_bool)),
                effort_variants,
                model_type: entry.get("type").and_then(Value::as_str).map(str::to_string),
                output_modalities,
            };
            // Bare key keeps alphabetical last-provider-wins behavior for
            // existing callers; provider-scoped key lets the fill pick the
            // connection's own provider instead of a collision.
            out.insert(model_id.clone(), entry_val.clone());
            out.insert(format!("{provider_id}/{model_id}"), entry_val);
        }
    }
    out
}

/// Fetch the models.dev catalog and key it by model id. Short timeout;
/// any failure (network, non-2xx, bad JSON) returns `Err` so callers
/// keep last-good row data instead of blanking fields.
pub async fn fetch_models_dev_from(url: &str) -> std::result::Result<HashMap<String, ModelsDevEntry>, String> {
    let (host, addrs) = crate::ssrf::resolve_and_pin(url, true).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .user_agent("node-fetch/2.6.9")
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .resolve_to_addrs(&host, &addrs)
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("models.dev HTTP {}", resp.status().as_u16()));
    }
    let text = read_capped_text(resp, |e: String| e).await?;
    let payload: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(parse_models_dev(&payload))
}

/// Fetch models.dev from [`MODELS_DEV_URL`] (test override seam).
pub async fn fetch_models_dev() -> std::result::Result<HashMap<String, ModelsDevEntry>, String> {
    #[cfg(test)]
    let url = models_dev_url_override().unwrap_or_else(|| MODELS_DEV_URL.to_string());
    #[cfg(not(test))]
    let url = MODELS_DEV_URL.to_string();
    fetch_models_dev_from(&url).await
}

/// Pure parse of one `/models` payload into rows (no manual overrides,
/// no price-book enrichment). `fetched_ms` stamps `updated_ms`.
fn field<'a>(entry: &'a Value, names: &[&str]) -> Option<&'a Value> {
    for name in names {
        if let Some(v) = entry.get(name) {
            return Some(v);
        }
    }
    // Per-token payloads may nest fields under `model_info`.
    if let Some(info) = entry.get("model_info") {
        for name in names {
            if let Some(v) = info.get(name) {
                return Some(v);
            }
        }
    }
    None
}

fn fnum(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|x| x.is_finite())
}

fn bflag(v: Option<&Value>) -> Option<bool> {
    v.and_then(Value::as_bool)
}

fn inum(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        _ => None,
    }
}

/// Conservative effort-parameter families (spec §8.1): o-series,
/// gpt-5, DeepSeek reasoner, and the Muse reasoning family. Payload
/// flags always win when present.
fn reasoning_family(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    let o_series = (m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4"))
        && m[2..].chars().next().is_none_or(|c| c == '-' || c.is_ascii_digit());
    o_series
        || m.starts_with("gpt-5")
        || m.contains("reasoner")
        || m.starts_with("muse-")
        || m == "muse"
}

fn known_api(api: &str) -> bool {
    let lower = api.to_ascii_lowercase();
    crate::upstream::is_responses_api(api)
        || crate::upstream::is_messages_api(api)
        || crate::upstream::is_chat_api(api)
        || lower.contains("generatecontent")
        || lower.contains("gemini")
        || lower.contains("embedding")
}

/// Slice A: comma/newline declared-models text → trimmed, empty-
/// dropped, order-preserving deduped names. Sibling GUI slice calls
/// this for the providers form field; [`parse_declared_models_value`]
/// is the config-object form of the same rule.
pub fn parse_declared_models(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in text.split([',', '\n', '\r']) {
        let part = part.trim();
        if !part.is_empty() && part != "#" && !part.contains('#') && !out.iter().any(|x| x == part) {
            out.push(part.to_string());
        }
    }
    out
}

/// Slice A: declared served models from one connection object
/// (`duskrouter.connections.<id>`). Accepts the contract array form
/// (`["m1", "m2"]`, non-empty strings) and the comma/newline string
/// form (`"m1, m2\nm3"`). Trimmed, empty-dropped, order-preserving
/// deduped. Object form (legacy/confused per-model capability maps
/// read by `config_supports`/`pipeline::catalog_api_for`) and all
/// other shapes yield nothing — this never shadows those readers.
pub fn parse_declared_models_value(entry: &Value) -> Vec<String> {
    let raw = match entry.get("models") {
        Some(v) => v,
        None => return Vec::new(),
    };
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: &str, out: &mut Vec<String>| {
        let s = s.trim();
        if !s.is_empty() && s != "#" && !s.contains('#') && !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
    };
    match raw {
        Value::Array(list) => {
            for item in list {
                if let Some(s) = item.as_str() {
                    // Each element may itself be pasted comma/newline text.
                    for part in s.split([',', '\n', '\r']) {
                        push(part, &mut out);
                    }
                }
            }
        }
        Value::String(s) => {
            for part in s.split([',', '\n', '\r']) {
                push(part, &mut out);
            }
        }
        _ => {}
    }
    out
}

/// Slice A: audio capability kind for one catalog entry. Precedence:
/// `transcription` when `supported_endpoints` includes
/// `/v1/audio/transcriptions` or the model id matches
/// `transcribe|whisper|scribe`; else `speech` when it includes
/// `/v1/audio/speech`, or the id contains `tts`, or the row is a
/// non-transcription ElevenLabs audio row (`api=="audio"`). Chat
/// models with a `supportsAudio` input modality get no kind.
pub(crate) fn audio_kind_for(entry: &Value, model: &str, api: Option<&str>) -> Option<&'static str> {
    // OpenRouter architecture output modalities are authoritative; "audio"
    // output is chat audio-out / music generation, never speech TTS.
    if let Some(out) = entry.pointer("/architecture/output_modalities").and_then(Value::as_array) {
        if out.iter().any(|v| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("transcription"))) {
            return Some("transcription");
        }
        if out.iter().any(|v| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("speech"))) {
            return Some("speech");
        }
    }
    let endpoints: Vec<&str> = entry
        .get("supported_endpoints")
        .or_else(|| entry.get("endpoints"))
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if endpoints.iter().any(|e| e.contains("/audio/transcriptions")) {
        return Some("transcription");
    }
    if endpoints.iter().any(|e| e.contains("/audio/speech")) {
        return Some("speech");
    }
    let m = model.to_ascii_lowercase();
    if m.contains("transcribe") || m.contains("whisper") || m.contains("scribe") {
        return Some("transcription");
    }
    if m.contains("tts") || api == Some("audio") {
        return Some("speech");
    }
    None
}

/// Slice A: seed rows for declared custom models (see
/// `CatalogService::declared_seed_rows`). Free function so the
/// 404-fallback path and tests share one derivation.
fn declared_seed_rows_for(
    conn: &ConnectionConfig,
    declared: &[String],
    fetched_ms: i64,
) -> Vec<CatalogRow> {
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for model in declared {
        let model = model.trim();
        if model.is_empty() || model.contains('#') || seen.iter().any(|x| x == model) {
            continue;
        }
        seen.push(model.to_string());
        let api = if model.to_ascii_lowercase().contains("embedding") {
            "embeddings"
        } else {
            "chat-completions"
        };
        let mut caps: serde_json::Map<String, Value> = serde_json::Map::new();
        caps.insert("api".into(), Value::String(api.to_string()));
        caps.insert("apiSource".into(), Value::String("config".to_string()));
        caps.insert("eligible".into(), Value::Bool(true));
        caps.insert("contextAssumed".into(), Value::Bool(false));
        out.push(CatalogRow {
            conn: conn.id.clone(),
            model: model.to_string(),
            context_window: Some(128_000),
            dialect: Some("openai".to_string()),
            tags_json: Some(Value::Array(vec![Value::String(model.to_string())]).to_string()),
            caps_extra_json: Some(Value::Object(caps).to_string()),
            updated_ms: Some(fetched_ms),
            ..Default::default()
        });
    }
    out
}

/// Catalog `api` for one entry: `recommended_api` (string) first inside
/// an `api` object map, else the map's first key; a plain string `api`
/// wins over `recommended_api`.
/// Command Code `supported_endpoints`: first route (entry order)
/// a known-api predicate recognises, canonicalised to the stored
/// api id ("chat-completions" / "responses" / "messages").
/// Underscores/spaces normalize via the `is_*_api` predicates.
pub(crate) fn supported_endpoint_api(entry: &Value) -> Option<String> {
    let routes = entry.get("supported_endpoints")?.as_array()?;
    for route in routes.iter().filter_map(Value::as_str) {
        let api = if crate::upstream::is_chat_api(route) {
            Some("chat-completions")
        } else if crate::upstream::is_responses_api(route) {
            Some("responses")
        } else if crate::upstream::is_messages_api(route) {
            Some("messages")
        } else if route.contains("embedding") {
            Some("embeddings")
        } else {
            None
        };
        if let Some(api) = api {
            return Some(api.to_string());
        }
    }
    None
}

fn entry_api(entry: &Value) -> Option<String> {
    let rec = entry
        .get("recommended_api")
        .or_else(|| entry.get("recommendedApi"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match entry.get("api") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Object(map)) => {
            if let Some(r) = rec.filter(|r| map.contains_key(*r)) {
                return Some(r.to_string());
            }
            map.keys()
                .find(|k| !k.trim().is_empty())
                .map(|k| k.trim().to_string())
        }
        _ => rec.map(str::to_string),
    }
}

fn go_side(text: Option<&Value>, side: &str) -> (Option<f64>, Option<f64>, Option<f64>) {
    let node = text.and_then(|t| t.get(side));
    let price = fnum(node.and_then(|n| n.get("price")));
    let cached = fnum(node.and_then(|n| n.pointer("/cache/read")));
    let write = match node.and_then(|n| n.pointer("/cache/write")) {
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()),
        Some(Value::Object(map)) => map.values().filter_map(Value::as_f64).find(|x| x.is_finite()),
        _ => None,
    };
    (price, cached, write)
}

fn price_steps(entry: &Value) -> Vec<Value> {
    let mut steps: Vec<Value> = Vec::new();
    let Some(obj) = entry.as_object() else { return steps };
    for (name, value) in obj {
        let (side, rest) = if let Some(r) = name.strip_prefix("input_cost_per_token_above_") {
            ("inputPerM", r)
        } else if let Some(r) = name.strip_prefix("output_cost_per_token_above_") {
            ("outputPerM", r)
        } else if let Some(r) = name.strip_prefix("cache_read_input_token_cost_above_") {
            ("cachedInputPerM", r)
        } else {
            continue;
        };
        let Some(kilo) = rest.strip_suffix("_tokens") else { continue };
        let Ok(k) = kilo.strip_suffix('k').unwrap_or(kilo).parse::<u64>() else { continue };
        let above = k.saturating_mul(1_000);
        let rate = value.as_f64().unwrap_or(0.0) * 1_000_000.0;
        if let Some(existing) = steps.iter_mut().find(|s| s["aboveTokens"] == above) {
            existing[side] = serde_json::json!(rate);
        } else {
            steps.push(serde_json::json!({"aboveTokens": above, side: rate}));
        }
    }
    steps.sort_by_key(|s| s["aboveTokens"].as_u64().unwrap_or(0));
    steps
}

fn go_steps(text: Option<&Value>) -> Vec<Value> {
    let mut steps: Vec<Value> = Vec::new();
    let Some(text) = text else { return steps };
    for side in ["input", "output"] {
        let node = text.get(side);
        let Some(overrides) = node.and_then(|n| n.get("overrides")).and_then(Value::as_array) else {
            continue;
        };
        for ov in overrides {
            let Some(gt) = fnum(ov.pointer("/when/context/gt")) else { continue };
            let above = gt as u64;
            let price = fnum(ov.get("price")).unwrap_or(0.0);
            let cached = fnum(ov.pointer("/cache/read"));
            if !steps.iter().any(|s| s["aboveTokens"] == Value::from(above)) {
                steps.push(serde_json::json!({"aboveTokens": above}));
            }
            let step = steps.iter_mut().find(|s| s["aboveTokens"] == Value::from(above)).unwrap();
            step[if side == "input" { "inputPerM" } else { "outputPerM" }] = serde_json::json!(price);
            if side == "input" {
                if let Some(cached) = cached {
                    step["cachedInputPerM"] = serde_json::json!(cached);
                }
            }
        }
    }
    steps.sort_by_key(|s| s["aboveTokens"].as_u64().unwrap_or(0));
    steps
}

/// ZDR/private derivation (I6), fail-closed. True when ANY of:
/// OpenCode Go connection (Go models are ZDR per its privacy policy),
/// explicit upstream marker (`zdr` bool, `privacy.supports_zdr`,
/// `data_retention=="none"`, tag `zdr`/`private`), CommandCode
/// effective forceZdr, OpenRouter forced ZDR (privacy floor,
/// default true; explicit global false turns it off), or a
/// local/private base URL. Anthropic/OpenAI direct never private.
pub fn zdr_private_for_entry(conn: &ConnectionConfig, entry: &Value, tags: &[String]) -> bool {
    if matches!(conn.kind, ConnectionKind::Anthropic | ConnectionKind::OpenAi) {
        return false;
    }
    // OpenCode Go's privacy policy makes Go-hosted models ZDR, so every
    // model served by an `opencode-go` connection is private.
    if conn.kind == ConnectionKind::OpenCodeGo {
        return true;
    }
    if entry.get("zdr").and_then(Value::as_bool) == Some(true)
        || entry.pointer("/privacy/supports_zdr").and_then(Value::as_bool) == Some(true)
        || entry.get("data_retention").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("none"))
    {
        return true;
    }
    if tags.iter().any(|t| t.eq_ignore_ascii_case("zdr") || t.eq_ignore_ascii_case("private")) {
        return true;
    }
    if crate::proxy::is_local_or_private_base_url(&conn.base_url) {
        return true;
    }
    // No config in parse context: global forceZdr defaults true
    // (`force_zdr_enabled` on empty doc), per-connection overrides
    // live in the merged doc which parse cannot see — so CommandCode
    // and OpenRouter (the two forced-ZDR kinds) are private by the
    // floor unless the caller stamps otherwise. shortcut: per-conn
    // forceZdr=false is not visible here, upgrade when parse gains
    // the config value.
    if matches!(conn.kind, ConnectionKind::CommandCode | ConnectionKind::OpenRouter) {
        return true;
    }
    false
}

/// Effective ZDR for a connection from the merged doc (used by
/// grouping/API where the doc is available): per-connection
/// `forceZdr` override wins over global (default true), and only
/// CommandCode/OpenRouter forced kinds count.
pub fn zdr_private_for_conn_doc(doc: &Value, conn_id: &str) -> bool {
    let Some(entry) = doc.pointer("/duskrouter/connections").and_then(|c| c.get(conn_id)) else {
        return false;
    };
    let kind = ConnectionKind::parse(entry.get("type").and_then(Value::as_str).unwrap_or(""));
    if matches!(kind, ConnectionKind::Anthropic | ConnectionKind::OpenAi) {
        return false;
    }
    // OpenCode Go models are ZDR per the Go privacy policy (shared Go
    // classifier covers type, plan, and `opencode-go*` id prefixes).
    if crate::connections::connection_entry_is_go(conn_id, entry) {
        return true;
    }
    if entry.get("baseUrl").and_then(Value::as_str).is_some_and(crate::proxy::is_local_or_private_base_url) {
        return true;
    }
    let global = crate::connections::force_zdr_enabled(doc);
    let forced = crate::connections::connection_force_zdr(entry, global);
    forced && matches!(kind, ConnectionKind::CommandCode | ConnectionKind::OpenRouter)
}

/// String-array caps key as a JSON array (empty when absent/invalid).
pub fn caps_string_array(caps: &Value, key: &str) -> Vec<String> {
    caps.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

pub fn caps_effort_variants(caps: &Value) -> Vec<String> {
    caps_string_array(caps, "effortVariants")
}

fn fmt_usd_clean(x: f64) -> String {
    let s = format!("{:.4}", x.max(0.0));
    let s = s.trim_end_matches('0').trim_end_matches('.');
    match s.split_once('.') {
        None => format!("{s}.00"),
        Some((_, frac)) if frac.len() == 1 => format!("{s}0"),
        _ => s.to_string(),
    }
}

/// Stable pricing basis from `caps["pricing"]["basis"]` (`""` when unknown).
pub fn pricing_basis_for_caps(caps: &Value) -> String {
    caps.pointer("/pricing/basis")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Display label for non-token pricing; empty when normal token/free price applies.
pub fn pricing_label_for_caps(caps: &Value) -> String {
    match pricing_basis_for_caps(caps).as_str() {
        "dynamic" => "dynamic".to_string(),
        "request" => match caps.pointer("/pricing/requestUsd").and_then(Value::as_f64) {
            Some(v) if v.is_finite() && v >= 0.0 => format!("${} / request", fmt_usd_clean(v)),
            _ => "per-request pricing".to_string(),
        },
        "image" => match caps.pointer("/pricing/imageUsd").and_then(Value::as_f64) {
            Some(v) if v.is_finite() && v >= 0.0 => format!("${} / image", fmt_usd_clean(v)),
            _ => "image-priced".to_string(),
        },
        "audio" => match caps.pointer("/pricing/audioUsd").and_then(Value::as_f64) {
            Some(v) if v.is_finite() && v >= 0.0 => format!("${} / audio", fmt_usd_clean(v)),
            _ => "audio-priced".to_string(),
        },
        _ => String::new(),
    }
}

/// Free Zen variants: `-free` / `:free` / contains "free", or price 0/0.
pub fn zen_model_is_free(model: &str, input_per_m: Option<f64>, output_per_m: Option<f64>) -> bool {
    model.to_ascii_lowercase().contains("free")
        || (input_per_m == Some(0.0) && output_per_m == Some(0.0))
}

fn free_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// True when a non-free Zen catalog row lacks entitlement. A manual
/// `funded: true` override (`zenManualFunded`) is static and never
/// decays; the balance-derived entitlement requires a fresh stamp.
pub fn zen_row_restricted(caps: &Value) -> bool {
    if caps.get("zenRequiresBalance").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    if caps.get("zenManualFunded").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let entitled = caps.get("zenEntitled").and_then(Value::as_bool) == Some(true);
    let fresh = caps
        .get("zenEntitledAt")
        .and_then(Value::as_i64)
        .is_some_and(|at| free_now_ms().saturating_sub(at) <= autorouter_core_impl::allowance::FRESH_WINDOW_MS as i64);
    !(entitled && fresh)
}

/// Fresh positive/negative Zen entitlement from the stored `zen_balance`
/// allowance row (`None` when absent, older than the freshness window,
/// or derived from the model listing rather than a balance endpoint).
pub(crate) fn zen_entitlement_from_store(store: &crate::store::Store, conn_id: &str, now_ms: i64) -> Option<bool> {
    let rows = store.allowance_rows(conn_id).ok()?;
    let row = rows.iter().find(|r| r.window == "zen_balance")?;
    let fetched = row.fetched_ms?;
    if now_ms.saturating_sub(fetched) > autorouter_core_impl::allowance::FRESH_WINDOW_MS as i64 {
        return None;
    }
    let raw: Value = serde_json::from_str(row.raw_json.as_deref()?).ok()?;
    // Listing-derived rows (`paid_model_count`) prove the account has
    // keys, not funds (Critical 3): never a funding signal.
    if raw.get("paid_model_count").is_some() {
        return None;
    }
    raw.get("payg_entitled").and_then(Value::as_bool)
}

/// Stamp `zenEntitled`/`zenEntitledAt` (and the static manual override
/// flag) into non-free Zen row caps.
pub(crate) fn apply_zen_entitlement(
    rows: &mut [CatalogRow],
    entitled: bool,
    manual: bool,
    now_ms: i64,
) {
    for row in rows.iter_mut() {
        let Some(caps_str) = row.caps_extra_json.as_deref() else { continue };
        let Ok(mut caps) = serde_json::from_str::<Value>(caps_str) else { continue };
        if caps.get("zenRequiresBalance").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let effective = manual || entitled;
        caps["zenManualFunded"] = Value::Bool(manual);
        caps["zenEntitled"] = Value::Bool(effective);
        caps["zenEntitledAt"] = serde_json::json!(now_ms);
        row.caps_extra_json = Some(caps.to_string());
    }
}

pub fn parse_models_payload(
    conn: &ConnectionConfig,
    payload: &Value,
    fetched_ms: i64,
) -> Vec<CatalogRow> {
    let mut data: Vec<Value> = payload
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| payload.get("models").and_then(Value::as_array).cloned())
        .or_else(|| payload.as_array().cloned())
        .unwrap_or_default();
    // ElevenLabs (audio-only) still gets its unlisted transcription
    // model, so every caller (runtime refresh, api.rs no-service
    // fallback) resolves the same rows.
    if conn.kind == ConnectionKind::ElevenLabs
        && !data.iter().any(|e| {
            field(e, &["model_id", "id", "model", "model_name", "name"])
                .and_then(Value::as_str)
                .map(str::trim)
                == Some(crate::connections::ELEVENLABS_TRANSCRIPTION_MODEL)
        })
    {
        data.push(serde_json::json!({
            "model_id": crate::connections::ELEVENLABS_TRANSCRIPTION_MODEL,
            "name": crate::connections::ELEVENLABS_TRANSCRIPTION_MODEL,
        }));
    }
    parse_models_payload_entries(conn, &data, fetched_ms)
}

fn parse_models_payload_entries(
    conn: &ConnectionConfig,
    data: &[Value],
    fetched_ms: i64,
) -> Vec<CatalogRow> {
    let mut out = Vec::new();
    for entry in data {
        // ElevenLabs array entries carry `model_id` (OpenAPI
        // ModelResponseModel); listed first so `name` never shadows it.
        // Flat string entries (claudeSidecar /healthz `models`) are the
        // model id itself.
        let Some(model) = entry
            .as_str()
            .or_else(|| {
                field(entry, &["model_id", "id", "model", "model_name", "name"])
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if model.contains('#') {
            continue; // R11: raw # in a model id never reaches parse_ref
        }
        if crate::gui::is_batch_model(model) {
            continue; // :batch variants cannot serve chat; refresh prunes them
        }
        // Go plan filter: the Go plan offers chat models only (see
        // `decision_models::go_plan_includes`); its listing also returns
        // decision/embedding entries that must never enter the catalog.
        if conn.kind.is_go() && !crate::decision_models::go_plan_includes(entry) {
            continue;
        }
        // Native Gemini ids are "models/gemini-..."; OpenAI-compat ids are bare.
        let model = model.strip_prefix("models/").unwrap_or(model).to_string();

        // Context window: /models first, unknown -> 128k assumed (§8.1).
        let context_from_limit = entry
            .pointer("/limit/context")
            .or_else(|| entry.pointer("/limit/max_input_tokens"));
        let context_window = inum(field(entry, &[
            "context_window", "contextWindow", "max_model_len", "max_input_tokens",
            "max_context_length", "context_length",
        ]))
        .or_else(|| inum(context_from_limit));
        let (context_window, context_assumed) = match context_window {
            Some(n) if n > 0 => (Some(n), false),
            _ => (Some(128_000), true),
        };
        // C1: Gemini kind rows are direct-eligible at refresh time
        // with this conservative 128k estimate, never dependent on
        // models.dev. `contextEstimate` still marks the value a
        // placeholder models.dev can replace; prices stay None.
        let gemini_no_context = conn.kind == ConnectionKind::Gemini && context_assumed;
        let gemini_non_chat = conn.kind == ConnectionKind::Gemini && {
            let m = model.to_ascii_lowercase();
            m.contains("embedding")
                || m.contains("tts")
                || m.contains("-image")
                || m.contains("imagen")
                || m.contains("veo")
                || m.contains("-audio")
                || m.contains("aqa")
                || m.contains("palm")
        };
        let max_output = inum(field(entry, &[
            "max_output_tokens", "max_completion_tokens", "max_tokens",
        ]))
        .or_else(|| inum(entry.pointer("/limit/output")))
        .filter(|n| *n > 0);
        // Modality lists: OpenRouter nests them under `architecture`; other
        // providers use capabilities/modalities/top-level/model_info.
        let input_modalities: Option<Vec<String>> = [
            entry.pointer("/architecture/input_modalities"),
            entry.pointer("/capabilities/input"),
            entry.pointer("/modalities/input"),
            field(entry, &["input_modalities"]),
            entry.pointer("/model_info/input_modalities"),
        ]
        .into_iter()
        .flatten()
        .find_map(|v| {
            v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
        });
        let output_modalities: Option<Vec<String>> = [
            entry.pointer("/architecture/output_modalities"),
            entry.pointer("/modalities/output"),
            field(entry, &["output_modalities"]),
            entry.pointer("/model_info/output_modalities"),
        ]
        .into_iter()
        .flatten()
        .find_map(|v| {
            v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
        });
        let input_has = |want: &str| -> Option<bool> {
            input_modalities
                .as_ref()
                .map(|list| list.iter().any(|s| s.eq_ignore_ascii_case(want)))
        };
        let supports_vision = bflag(field(entry, &["supports_vision", "supportsVision", "vision"]))
            .or_else(|| input_has("image"));
        let modality_list = |want: &str| -> Option<bool> {
            modality_list_contains(entry.pointer("/capabilities/input"), want)
                .or_else(|| modality_list_contains(entry.pointer("/modalities/input"), want))
                .or_else(|| modality_list_contains(field(entry, &["input_modalities"]), want))
        };
        let supports_document = bflag(field(entry, &[
            "supports_document", "supportsDocument", "document", "supports_pdf", "supportsPdf", "pdf",
        ]))
        .or_else(|| modality_list("pdf"))
        .or_else(|| modality_list("document"))
        .or_else(|| modality_list("file"))
        .or_else(|| input_has("file"))
        .or_else(|| input_has("pdf"))
        .or_else(|| input_has("document"));
        let supports_audio = bflag(field(entry, &[
            "supports_audio", "supportsAudio", "audio",
        ]))
        .or_else(|| modality_list("audio"))
        .or_else(|| input_has("audio"));
        let supports_video = bflag(field(entry, &[
            "supports_video", "supportsVideo", "video",
        ]))
        .or_else(|| modality_list("video"))
        .or_else(|| input_has("video"));
        let supports_tools = bflag(field(entry, &[
            "supports_tools", "supportsTools", "supports_function_calling", "function_calling", "tools",
        ]))
        .or_else(|| bflag(entry.pointer("/capabilities/tools")));
        let go_effort_cap = entry
            .pointer("/capabilities/reasoning/effort")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty());
        let supports_reasoning = bflag(field(entry, &["supports_reasoning", "supportsReasoning", "reasoning"]))
            .or_else(|| bflag(entry.pointer("/capabilities/reasoning/supported")))
            .or_else(|| bflag(entry.pointer("/capabilities/reasoning")))
            .or(go_effort_cap)
            .unwrap_or_else(|| reasoning_family(&model));
        let supports_prompt_caching = bflag(field(entry, &[
            "supports_prompt_caching", "supportsPromptCaching", "prompt_caching",
        ]));
        let supports_effort_param = bflag(field(entry, &["supports_effort_param", "supportsEffortParam"]))
            .or(go_effort_cap)
            .unwrap_or_else(|| reasoning_family(&model));
        let supports_output_config_effort = bflag(field(entry, &[
            "supports_output_config_effort", "supportsOutputConfigEffort",
        ]))
        .unwrap_or(false);

        // Prices: Go cost.text (per-1M direct) else per-token else generic.
        let text = entry.pointer("/cost/text");
        let (mut input_per_m, mut output_per_m, mut cached_per_m, mut write_per_m) =
            if text.is_some() {
                let (input, _, write) = go_side(text, "input");
                let (output, _, _) = go_side(text, "output");
                let (_, cached, _) = go_side(text, "input");
                (input, output, cached, write)
            } else {
                let tok = |name: &str| fnum(field(entry, &[name])).map(|v| v * 1_000_000.0);
                let generic = |names: &[&str]| fnum(field(entry, names));
                (
                    tok("input_cost_per_token").or_else(|| generic(&["inputPerM", "input_per_m"])),
                    tok("output_cost_per_token").or_else(|| generic(&["outputPerM", "output_per_m"])),
                    tok("cache_read_input_token_cost").or_else(|| generic(&["cachedInputPerM", "cached_input_per_m"])),
                    tok("cache_creation_input_token_cost").or_else(|| generic(&["cacheWritePerM", "cache_write_per_m"])),
                )
            };
        // Generic per-token shape names the token costs without the field() helper.
        if input_per_m.is_none() {
            input_per_m = fnum(entry.get("input_cost_per_token")).map(|v| v * 1_000_000.0);
            output_per_m = fnum(entry.get("output_cost_per_token")).map(|v| v * 1_000_000.0);
            cached_per_m = fnum(entry.get("cache_read_input_token_cost")).map(|v| v * 1_000_000.0);
            write_per_m = fnum(entry.get("cache_creation_input_token_cost")).map(|v| v * 1_000_000.0);
        }
        // OpenRouter `/models` shape: per-token USD strings under `pricing`;
        // shared helper with PriceBook loader (pricing.rs) so units cannot drift.
        let or_pricing = if text.is_none() {
            crate::pricing::parse_openrouter_pricing(entry)
        } else {
            None
        };
        if let Some(op) = &or_pricing {
            if matches!(op.basis, "token" | "free") {
                if input_per_m.is_none() {
                    input_per_m = op.input_per_m;
                }
                if output_per_m.is_none() {
                    output_per_m = op.output_per_m;
                }
                if cached_per_m.is_none() {
                    cached_per_m = op.cached_input_per_m;
                }
                if write_per_m.is_none() {
                    write_per_m = op.cache_write_per_m;
                }
            } else {
                input_per_m = None;
                output_per_m = None;
                cached_per_m = None;
                write_per_m = None;
            }
        }
        let steps = if text.is_some() {
            go_steps(text)
        } else {
            let mut s = price_steps(entry);
            if let Some(op) = &or_pricing {
                for &(above, i, o, c, w) in &op.steps {
                    if !s.iter().any(|x| x["aboveTokens"] == Value::from(above)) {
                        s.push(serde_json::json!({"aboveTokens": above}));
                    }
                    if let Some(step) = s.iter_mut().find(|x| x["aboveTokens"] == Value::from(above)) {
                        step["inputPerM"] = serde_json::json!(i);
                        step["outputPerM"] = serde_json::json!(o);
                        if c > 0.0 {
                            step["cachedInputPerM"] = serde_json::json!(c);
                        }
                        if w > 0.0 {
                            step["cacheWritePerM"] = serde_json::json!(w);
                        }
                    }
                }
                s.sort_by_key(|x| x["aboveTokens"].as_u64().unwrap_or(0));
            }
            s
        };

        // Embedding models announce themselves via output modalities,
        // not an `api` field (OpenRouter / custom listings).
        let embedding_from_modalities = output_modalities
            .as_ref()
            .is_some_and(|list| list.iter().any(|s| s.to_ascii_lowercase().contains("embedding")))
            || entry
                .pointer("/architecture/modality")
                .and_then(Value::as_str)
                .is_some_and(|s| s.trim().to_ascii_lowercase().ends_with("->embedding"));
        // Native API (§28/§30): Go entries must publish a known api;
        // anything else unknown stays unknown/ineligible. Non-Go kinds
        // fall back to the connection dialect (§5) as apiSource=connection.
        let (api, api_source, api_unknown, eligible) = match entry_api(entry) {
            Some(a) if known_api(&a) => (Some(a), "catalog", false, true),
            // Command Code per-model supported_endpoints: first
            // recognised route wins (entry order), stored canonical.
            _ if conn.kind == ConnectionKind::CommandCode => {
                match supported_endpoint_api(entry) {
                    Some(api) => (Some(api), "catalog", false, true),
                    None => (Some(conn.kind.default_api().to_string()), "connection", false, true),
                }
            }
            _ if embedding_from_modalities => (Some("embeddings".to_string()), "catalog", false, true),
            _ if conn.kind.is_go() => (None, "unknown", true, false),
            // ElevenLabs is audio-only: rows stay known-api but
            // ineligible, so chat candidates/direct picks skip them
            // while the audio endpoints can still resolve them.
            _ if conn.kind == ConnectionKind::ElevenLabs => {
                (Some("audio".to_string()), "connection", false, false)
            }
            _ => (Some(conn.kind.default_api().to_string()), "connection", false, true),
        };

        // Zen `-free` rows reach routing via autoIncludeFree (paid Zen stays
        // gated by `zenRequiresBalance`); only an explicit flag hides a row.
        let opencode_only = bflag(field(entry, &["opencode_only", "opencodeOnly"])).unwrap_or(false);
        let dialect = if conn.kind == crate::connections::ConnectionKind::Anthropic
            || api.as_deref().is_some_and(crate::upstream::is_messages_api)
        {
            "anthropic".to_string()
        } else {
            "openai".to_string()
        };
        // Id-derived tags (spec §8.1) unless the payload carries its own.
        let tags: Vec<String> = entry
            .get("tags")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_else(|| {
                let m = model.to_ascii_lowercase();
                let mut tags = Vec::new();
                if m.contains("claude") {
                    tags.push("claude".to_string());
                }
                if m.contains("haiku") {
                    tags.push("haiku".to_string());
                }
                if m.contains("free") {
                    tags.push("free".to_string());
                }
                tags
            });

        // Judge (decision) rows: provider-marked only (OpenRouter
        // `output_modalities` ∋ decisions; Zen/Go `type=="decision"`
        // + `api.systemone`). Stamped `"api": "systemone"` and
        // chat-ineligible so `/v1/models` marks them for
        // `/v1/systemone` and the chat walk never serves them.
        let is_judge = crate::decision_models::parse_listing(
            match conn.kind {
                crate::connections::ConnectionKind::OpenRouter => "openrouter",
                crate::connections::ConnectionKind::OpenCodeZen => "opencode-zen",
                crate::connections::ConnectionKind::OpenCodeGo => "opencode-go",
                _ => "",
            },
            &serde_json::json!({"data": [entry.clone()]}),
            true,
            "",
            "",
        )
        .iter()
        .any(|r| r.model_id == model);
        let (api, eligible) = if is_judge {
            (Some("systemone".to_string()), false)
        } else {
            (api, eligible)
        };
        let audio_kind = if is_judge {
            None
        } else {
            audio_kind_for(entry, &model, api.as_deref())
        };
        let audio_non_elevenlabs = audio_kind.is_some() && conn.kind != ConnectionKind::ElevenLabs;
        let eligible = eligible && !gemini_non_chat && !audio_non_elevenlabs;
        let zdr_private = zdr_private_for_entry(conn, entry, &tags);
        let effort_variants: Vec<String> = {
            let explicit = entry
                .get("effortVariants")
                .or_else(|| entry.get("efforts"))
                .or_else(|| entry.get("supported_efforts"))
                .or_else(|| entry.pointer("/capabilities/reasoning/effort"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>());
            match explicit {
                Some(v) if !v.is_empty() => v,
                _ => {
                    let has_effort_param = entry
                        .get("supported_parameters")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| {
                            arr.iter().any(|v| matches!(v.as_str(), Some("reasoning_effort") | Some("reasoning")))
                        });
                    if supports_reasoning && (supports_effort_param || has_effort_param) {
                        vec!["low".to_string(), "medium".to_string(), "high".to_string()]
                    } else {
                        Vec::new()
                    }
                }
            }
        };
        let mut caps = serde_json::json!({
            "api": api.clone().map(Value::String).unwrap_or(Value::Null),
            "apiSource": api_source,
            "apiUnknown": api_unknown,
            "eligible": eligible,
            "supportsOutputConfigEffort": supports_output_config_effort,
            "supportsResponses": api.as_deref().is_some_and(crate::upstream::is_responses_api),
            "contextAssumed": context_assumed && !gemini_no_context,
            "contextEstimate": gemini_no_context,
            "zdrPrivate": zdr_private,
        });
        if let Some(list) = &input_modalities {
            caps["inputModalities"] = serde_json::json!(list);
        }
        if let Some(list) = &output_modalities {
            caps["outputModalities"] = serde_json::json!(list);
        }
        if !effort_variants.is_empty() {
            caps["effortVariants"] = serde_json::json!(effort_variants);
        }
        if let Some(default_effort) = entry
            .pointer("/capabilities/reasoning/default/value")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            caps["defaultEffort"] = Value::String(default_effort.to_string());
        }
        if let Some(op) = &or_pricing {
            let mut pj = serde_json::Map::new();
            pj.insert("basis".to_string(), serde_json::json!(op.basis));
            pj.insert("dynamic".to_string(), serde_json::json!(op.dynamic));
            let mut put_num = |key: &str, v: Option<f64>| {
                if let Some(v) = v {
                    pj.insert(key.to_string(), serde_json::json!(v));
                }
            };
            put_num("requestUsd", op.request_usd);
            put_num("imageUsd", op.image_usd);
            put_num("imageOutputUsd", op.image_output_usd);
            put_num("imageTokenUsd", op.image_token_usd);
            put_num("audioUsd", op.audio_usd);
            put_num("audioOutputUsd", op.audio_output_usd);
            put_num("inputAudioCacheUsd", op.input_audio_cache_usd);
            put_num("webSearchUsd", op.web_search_usd);
            put_num("internalReasoningUsd", op.internal_reasoning_usd);
            if op.audio_basis {
                pj.insert("audioBasis".to_string(), serde_json::json!(true));
            }
            if let Some(s) = &op.raw_prompt {
                pj.insert("prompt".to_string(), serde_json::json!(s));
            }
            if let Some(s) = &op.raw_completion {
                pj.insert("completion".to_string(), serde_json::json!(s));
            }
            caps["pricing"] = Value::Object(pj);
        }
        if conn.kind == ConnectionKind::OpenCodeZen
            && !zen_model_is_free(&model, input_per_m, output_per_m)
        {
            caps["zenRequiresBalance"] = serde_json::json!(true);
        }
        if is_judge {
            caps["systemone"] = serde_json::json!(true);
        }
        if let Some(effort_map) = field(entry, &["effortMap", "effort_map"]) {
            caps["effortMap"] = effort_map.clone();
        }
        if let Some(monthly) = entry.pointer("/go/monthly_usage").and_then(Value::as_object) {
            let mut usage = serde_json::Map::new();
            for (plan, value) in monthly {
                if let Some(cap) = value.as_f64().filter(|c| c.is_finite()) {
                    usage.insert(plan.clone(), serde_json::json!(cap));
                }
            }
            if !usage.is_empty() {
                caps["monthlyUsage"] = Value::Object(usage);
            }
        }
        if let Some(multipliers) = entry.pointer("/cost/multipliers") {
            caps["multipliers"] = multipliers.clone();
        }
        // Slice A: audio capability kind (transcription/speech/absent).
        // Judged decision rows keep no audio kind.
        if let Some(kind) = audio_kind {
            caps["audioKind"] = Value::String(kind.to_string());
        }

        out.push(CatalogRow {
            conn: conn.id.clone(),
            model,
            context_window,
            max_output_tokens: max_output,
            supports_vision,
            supports_document,
            supports_audio: if audio_kind.is_some() { Some(true) } else { supports_audio },
            supports_video,
            supports_tools: Some(supports_tools.unwrap_or(false)),
            supports_reasoning: Some(supports_reasoning),
            supports_prompt_caching,
            supports_effort_param: Some(supports_effort_param),
            dialect: Some(dialect),
            opencode_only,
            input_per_m,
            output_per_m,
            cached_input_per_m: cached_per_m,
            cache_write_per_m: write_per_m,
            price_steps_json: (!steps.is_empty()).then(|| Value::Array(steps).to_string()),
            step_inherited: false,
            tags_json: Some(Value::Array(tags.into_iter().map(Value::String).collect()).to_string()),
            caps_extra_json: Some(caps.to_string()),
            updated_ms: Some(fetched_ms),
        });
    }
    out
}

/// Manual override patch (`{"conn/model": {...}}`): recognized row
/// fields win over refreshed values and survive every later refresh
/// because refresh re-applies this map. Unknown keys are ignored.
fn apply_manual_override(row: &mut CatalogRow, patch: &Value) {
    let get = |names: &[&str]| names.iter().find_map(|n| patch.get(n));
    if let Some(v) = inum(get(&["context_window", "contextWindow"])) {
        row.context_window = Some(v);
    }
    if let Some(v) = inum(get(&["max_output_tokens", "maxOutputTokens"])) {
        row.max_output_tokens = Some(v);
    }
    for (slot, names) in [
        (&mut row.supports_vision, &["supports_vision", "supportsVision"][..]),
        (&mut row.supports_document, &["supports_document", "supportsDocument", "supports_pdf", "supportsPdf"][..]),
        (&mut row.supports_audio, &["supports_audio", "supportsAudio"][..]),
        (&mut row.supports_video, &["supports_video", "supportsVideo"][..]),
        (&mut row.supports_tools, &["supports_tools", "supportsTools"][..]),
        (&mut row.supports_reasoning, &["supports_reasoning", "supportsReasoning"][..]),
        (&mut row.supports_prompt_caching, &["supports_prompt_caching", "supportsPromptCaching"][..]),
        (&mut row.supports_effort_param, &["supports_effort_param", "supportsEffortParam"][..]),
    ] {
        if let Some(v) = bflag(get(names)) {
            *slot = Some(v);
        }
    }
    if let Some(v) = get(&["dialect"]).and_then(Value::as_str) {
        row.dialect = Some(v.to_string());
    }
    if let Some(v) = bflag(get(&["opencode_only", "opencodeOnly"])) {
        row.opencode_only = v;
    }
    if let Some(v) = fnum(get(&["input_per_m", "inputPerM"])) {
        row.input_per_m = Some(v);
    }
    if let Some(v) = fnum(get(&["output_per_m", "outputPerM"])) {
        row.output_per_m = Some(v);
    }
    if let Some(v) = fnum(get(&["cached_input_per_m", "cachedInputPerM"])) {
        row.cached_input_per_m = Some(v);
    }
    if let Some(v) = fnum(get(&["cache_write_per_m", "cacheWritePerM"])) {
        row.cache_write_per_m = Some(v);
    }
    let mut caps: Value = row
        .caps_extra_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let mut caps_touched = false;
    if let Some(api) = get(&["api", "recommended_api"]).and_then(Value::as_str) {
        if known_api(api) {
            caps["api"] = serde_json::json!(api);
            caps["apiSource"] = serde_json::json!("manual");
            caps["apiUnknown"] = serde_json::json!(false);
            caps["eligible"] = serde_json::json!(true);
        } else {
            caps["api"] = serde_json::json!(api);
            caps["apiSource"] = serde_json::json!("manual");
            caps["apiUnknown"] = serde_json::json!(true);
            caps["eligible"] = serde_json::json!(false);
        }
        caps_touched = true;
    }
    if let Some(v) = bflag(get(&["supports_output_config_effort", "supportsOutputConfigEffort"])) {
        caps["supportsOutputConfigEffort"] = serde_json::json!(v);
        caps_touched = true;
    }
    if let Some(v) = get(&["effortMap", "effort_map"]) {
        caps["effortMap"] = v.clone();
        caps_touched = true;
    }
    if caps_touched {
        row.caps_extra_json = Some(caps.to_string());
    }
}

/// Vision gate for one request body against upstream candidates
/// (Task 20 / T16): `Some(code)` when images are present but no fitting
/// candidate supports vision. B14/B13 wire this before any upstream call.
/// Map upstream candidates to the flat fit shape (four modalities).
pub fn map_fit_candidates(
    candidates: &[crate::upstream::Candidate],
) -> (Vec<crate::context_fit::Candidate>, Vec<crate::context_fit::Candidate>) {
    let mapped: Vec<crate::context_fit::Candidate> = candidates
        .iter()
        .map(|c| crate::context_fit::Candidate {
            context_window: c.context_window,
            max_output_tokens: c.max_output_tokens,
            supports_vision: c.supports_vision,
            supports_document: c.supports_document,
            supports_audio: c.supports_audio,
            supports_video: c.supports_video,
        })
        .collect();
    (mapped.clone(), mapped)
}

pub fn vision_rejection(
    candidates: &[crate::upstream::Candidate],
    body: &Value,
    est_tokens: u64,
) -> Option<&'static str> {
    let (_, mapped) = map_fit_candidates(candidates);
    crate::context_fit::rejection_code(&mapped, est_tokens, crate::context_fit::has_images(body))
}

/// §34 live share weight for one connection from an allowance doc carrying
/// `usage[conn_id]`: Go connections via `go_share_weights` lookup; non-Go
/// connections with polled windows via the same core tightest-remaining →
/// `plan_scale_for` rule shaped by `load_balance_factor`. Fresh-exhausted is 0;
/// stale/unknown is `None` (omitted, never guessed).
fn share_weight_from_doc(
    doc: &Value,
    conn_id: &str,
    model: &str,
    entry: &Value,
    profile: &str,
    limits: Option<&Value>,
    now_ms: i64,
) -> Option<f64> {
    use autorouter_core_impl::allowance;
    if let Some(w) = crate::connections::go_share_weights(doc, model, limits, now_ms)
        .get(conn_id)
        .copied()
        .filter(|w| w.is_finite())
    {
        return Some(w);
    }
    let has_windows = entry
        .get("remaining")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty());
    if !has_windows || !allowance::is_fresh(entry, now_ms) {
        return None;
    }
    if allowance::is_exhausted(entry, now_ms) {
        return Some(0.0);
    }
    let scale = allowance::plan_scale_for(doc, conn_id);
    let profile_norm = crate::connections::normalize_load_balance_profile(profile);
    // Failover (non-Go fallback path): this conn holds only when it is the
    // doc's chosen account or no chosen account is set.
    let is_chosen = profile_norm != "failover"
        || crate::connections::failover_account_for_doc(doc).map_or(true, |c| c == conn_id);
    allowance::tightest_remaining(entry)
        .map(|t| crate::connections::load_balance_factor(profile_norm, t, scale, is_chosen))
        .filter(|w| w.is_finite())
}

fn row_share_weight(row: &CatalogRow, caps: &Value) -> Option<f64> {
    if let Some(w) = caps
        .get("shareWeight")
        .and_then(Value::as_f64)
        .filter(|w| w.is_finite())
    {
        return Some(w);
    }
    let entry = caps.get("allowance").filter(|v| v.is_object())?;
    let profile = caps
        .get("loadBalanceProfile")
        .and_then(Value::as_str)
        .unwrap_or("balanced");
    let now_ms = caps
        .get("nowMs")
        .and_then(Value::as_i64)
        .unwrap_or_else(CatalogService::now_ms);
    let mut prov = serde_json::Map::new();
    if let Some(p) = caps.get("plan") {
        prov.insert("plan".to_string(), p.clone());
    }
    if let Some(ps) = caps.get("planScale") {
        prov.insert("planScale".to_string(), ps.clone());
    }
    let mut doc = serde_json::json!({
        "loadBalanceProfile": profile,
        "usage": { row.conn.clone(): entry.clone() },
    });
    if !prov.is_empty() {
        doc["providers"] = serde_json::json!({ row.conn.clone(): Value::Object(prov) });
    }
    share_weight_from_doc(&doc, &row.conn, &row.model, entry, profile, caps.get("limits"), now_ms)
}

/// §34 observed per-connection served counts from decision rows (pure, no SQL).
/// Shadow rows are skipped (`pipeline::build_decision_row` puts the hypothetical
/// ref in `conn` on shadow rows, so they never served `conn`); `conn: None`/empty
/// rows carry no served connection. GUI load views aggregate real serves here.
pub fn served_counts(rows: &[crate::store::DecisionRow]) -> HashMap<String, u64> {
    let mut counts = HashMap::new();
    for row in rows {
        if row.is_shadow {
            continue;
        }
        if let Some(conn) = row.conn.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            *counts.entry(conn.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

/// Direct-pick listing/serving predicates (spec §1.2/§1.4): row
/// eligible with a known native api, not opencode-only, not hidden/
/// deprecated, and not context-assumed (128k rows never advertised).
pub fn direct_row_ok(row: &CatalogRow) -> bool {
    if row.opencode_only {
        return false;
    }
    let empty = Value::Object(serde_json::Map::new());
    let parsed: Value = row
        .caps_extra_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| empty.clone());
    let caps: &Value = &parsed;
    if zen_row_restricted(caps) {
        return false;
    }
    // Connection-declared Anthropic-dialect models (apiSource="connection",
    // api="messages", e.g. the Claude sidecar aliases) are explicitly listed
    // on the connection and really served; an assumed context window must not
    // disqualify them from a direct pick. Other declared rows (chat-completions
    // gateways) and catalog-ingested assumed rows stay rejected.
    let api_source = caps.get("apiSource").and_then(Value::as_str).unwrap_or("");
    let api = caps.get("api").and_then(Value::as_str).unwrap_or("");
    if caps.get("contextAssumed").and_then(Value::as_bool).unwrap_or(false)
        && !(api_source == "connection" && api.eq_ignore_ascii_case("messages"))
    {
        return false;
    }
    if caps.get("eligible").and_then(Value::as_bool) == Some(false)
        || caps.get("apiUnknown").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    if caps.get("api").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).is_none() {
        return false;
    }
    crate::gui::catalog_hidden_reason(caps).is_none()
}

/// `("<conn>/<model>", display name?)` per connection serving `model`,
/// requested connection first, then share-weight order (spec §1.4
/// step 4). Order mirrors the router walk: with the effective Go
/// split on, heavier `shareWeight` first; otherwise config order.
pub fn direct_ordered_refs(
    catalog: &CatalogService,
    config: &Value,
    conn: &str,
    model: &str,
) -> Vec<(String, String)> {
    let live: std::collections::HashSet<String> = catalog.connection_ids().into_iter().collect();
    let mut rows: Vec<CatalogRow> = catalog
        .catalog_page(model, None, 50)
        .into_iter()
        .filter(|r| r.model == model && live.contains(&r.conn) && direct_row_ok(r))
        .collect();
    rows.sort_by(|a, b| a.conn.cmp(&b.conn));
    let configured = config
        .get("duskrouter")
        .and_then(|d| d.get("shareGoAccounts"))
        .and_then(Value::as_bool);
    let go_ids = crate::connections::go_connection_ids(config);
    let serves_same = rows.iter().filter(|r| crate::connections::config_connection_is_go(config, &r.conn)).count() >= 2;
    let split = crate::connections::effective_share_go_accounts(configured, go_ids.len(), serves_same);
    let weight = |r: &CatalogRow| -> f64 {
        let caps: Value = r
            .caps_extra_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        caps.get("shareWeight").and_then(Value::as_f64).unwrap_or(0.0)
    };
    if split {
        // Requested account always leads; siblings follow by weight.
        rows.sort_by(|a, b| {
            match (a.conn == conn, b.conn == conn) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => {
                    let (wa, wb) = (weight(a), weight(b));
                    wb.partial_cmp(&wa).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.conn.cmp(&b.conn))
                }
            }
        });
    }
    // Share-load OFF (`shareGoAccounts: false` explicitly) on a Go
    // account: the pick must stay on its own account — never append
    // the sibling Go account serving the same model. With sharing ON
    // the requested account leads; siblings follow by weight as
    // fallback when it is exhausted/rejected/cooled.
    if configured == Some(false) && crate::connections::config_connection_is_go(config, conn) {
        rows.retain(|r| r.conn == conn);
    }
    // Dynamic Weighting unchecked providers never serve as a
    // same-model sibling on a direct pick (paid backup is opt-in):
    // drop unchecked rows other than the explicitly requested
    // connection itself, so an unticked OpenRouter copy cannot be
    // appended behind a ticked provider's model. Exempt (a) a
    // sibling an explicit share group names (the user's deliberate
    // grouping, same exception as the cross-provider rule below)
    // and (b) same-family Go siblings: Go sharing is governed by
    // `shareGoAccounts` (the `split` rule above), not by the
    // Auto-group tick.
    {
        let unchecked = crate::connections::unchecked_providers_in_doc(config);
        if !unchecked.is_empty() {
            let grouped_refs: std::collections::HashSet<String> = config
                .pointer("/auto/shareGroups")
                .and_then(Value::as_object)
                .map(|tiers| {
                    tiers
                        .values()
                        .filter_map(Value::as_array)
                        .flat_map(|groups| groups.iter())
                        .filter_map(Value::as_array)
                        .flat_map(|g| g.iter())
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            rows.retain(|r| {
                r.conn == conn
                    || !unchecked.iter().any(|u| u == &r.conn)
                    || grouped_refs.contains(&format!("{}/{model}", r.conn))
                    || (crate::connections::config_connection_is_go(config, &r.conn)
                        && crate::connections::config_connection_is_go(config, conn))
            });
        }
    }
    // Cross-provider direct picks: an explicit pick of one connection
    // (e.g. claude-bridge) must never be answered by a paid sibling on
    // another provider (e.g. opencode-go) unless the user's sharing
    // settings put it there — an explicit share group naming both refs.
    // Same-provider Go siblings keep the share semantics above.
    if !crate::connections::config_connection_is_go(config, conn) {
        let grouped: std::collections::HashSet<String> = config
            .pointer("/auto/shareGroups")
            .and_then(Value::as_object)
            .map(|tiers| {
                tiers
                    .values()
                    .filter_map(Value::as_array)
                    .flat_map(|groups| groups.iter())
                    .filter_map(Value::as_array)
                    .flat_map(|g| g.iter())
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let here = format!("{conn}/{model}");
        rows.retain(|r| {
            r.conn == conn
                || (grouped.contains(&format!("{}/{model}", r.conn)) && grouped.contains(&here))
        });
    }
    let mut ordered: Vec<CatalogRow> = Vec::new();
    if let Some(pos) = rows.iter().position(|r| r.conn == conn) {
        ordered.push(rows.remove(pos));
    }
    ordered.extend(rows);
    ordered
        .into_iter()
        .map(|r| {
            let caps: Value = r
                .caps_extra_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            let name = caps
                .get("displayName")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);
            (r.conn.clone(), name.unwrap_or_else(|| r.model.clone()))
        })
        .collect()
}

/// Clamp a candidate's context window to the router budget and the
/// optional global cap (0 budget / `None` cap = unbounded on that
/// axis) — same rule as `context_fit::effective_window`.
pub fn clamp_catalog_window(
    cand: &mut crate::upstream::Candidate,
    budget: u64,
    cap: Option<u64>,
) {
    cand.context_window =
        crate::context_fit::effective_window(cand.context_window, budget, cap);
}

/// Pick the serve candidate for a ref: the catalog candidate when the
/// catalog knows the ref (its live window/limits win), else the
/// config-built candidate. `override_ref` (`None` in the common path)
/// names the ref to resolve instead of `cfg_cand`. `index` is kept
/// for the ordered-walk call sites (0 = head pick).
pub fn catalog_pick_candidate(
    catalog: &Option<Arc<CatalogService>>,
    cfg_cand: &crate::upstream::Candidate,
    r: &autorouter_core_impl::ModelRef,
    _index: usize,
    override_ref: Option<&autorouter_core_impl::ModelRef>,
) -> Option<crate::upstream::Candidate> {
    let want = override_ref.unwrap_or(r);
    if let Some(cat) = catalog {
        if let Some(mut picked) = cat.candidate(&want.provider, &want.model) {
            picked.r = cfg_cand.r.clone();
            return Some(picked);
        }
    }
    Some(cfg_cand.clone())
}

/// Candidate from a stored catalog row (meta keys per B12 translator).
pub fn candidate_for_row(row: &CatalogRow) -> crate::upstream::Candidate {
    use crate::upstream::Dialect;
    let caps: Value = row
        .caps_extra_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let api = caps.get("api").and_then(Value::as_str).map(str::to_string);
    let mut meta = serde_json::Map::new();
    if let Some(effort_map) = caps.get("effortMap").filter(|v| !v.is_null()) {
        meta.insert("effortMap".to_string(), effort_map.clone());
    }
    // B12's anthropic translator reads snake or camel (meta_flag).
    let oc_effort = caps
        .get("supportsOutputConfigEffort")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    meta.insert("supports_output_config_effort".to_string(), serde_json::json!(oc_effort));
    meta.insert("supportsOutputConfigEffort".to_string(), serde_json::json!(oc_effort));
    if let Some(api) = &api {
        meta.insert("api".to_string(), serde_json::json!(api));
    }
    // §30/§34 uniform meta for failover::candidate_eligible and GUI: always
    // stamp eligible, apiUnknown, apiSource; shareWeight when known.
    let api_unknown = caps
        .get("apiUnknown")
        .and_then(Value::as_bool)
        .unwrap_or(api.is_none());
    let eligible = caps
        .get("eligible")
        .and_then(Value::as_bool)
        .unwrap_or(!api_unknown);
    // Stored :batch rows must be ineligible for routing/picking
    // before the next refresh prunes them (Task 11).
    let eligible = if crate::gui::is_batch_model(&row.model) {
        false
    } else {
        eligible
    };
    // Critical 2: a paid Zen row without current funds must not become
    // a router/share/aux candidate even when the catalog row itself is
    // otherwise eligible.
    let eligible = eligible && !zen_row_restricted(&caps);
    meta.insert("eligible".to_string(), serde_json::json!(eligible));
    meta.insert("apiUnknown".to_string(), serde_json::json!(api_unknown));
    let api_source = caps
        .get("apiSource")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    meta.insert("apiSource".to_string(), serde_json::json!(api_source));
    if let Some(w) = row_share_weight(row, &caps) {
        meta.insert("shareWeight".to_string(), serde_json::json!(w));
    }
    crate::upstream::Candidate {
        r: autorouter_core_impl::ModelRef {
            provider: row.conn.clone(),
            model: row.model.clone(),
            variant: None,
            cost_per_1k: row.input_per_m.map(crate::pricing::core_cost_per_1k),
        },
        context_window: row.context_window.filter(|w| *w > 0).map(|w| w as u64).unwrap_or(128_000),
        max_output_tokens: row.max_output_tokens.filter(|w| *w > 0).map(|w| w as u64).unwrap_or(32_768),
        supports_vision: crate::probes::effective_support(row, crate::context_fit::Modality::Image, crate::upstream::now_ms() as i64),
        supports_document: crate::probes::effective_support(row, crate::context_fit::Modality::Document, crate::upstream::now_ms() as i64),
        supports_audio: crate::probes::effective_support(row, crate::context_fit::Modality::Audio, crate::upstream::now_ms() as i64),
        supports_video: crate::probes::effective_support(row, crate::context_fit::Modality::Video, crate::upstream::now_ms() as i64),
        supports_reasoning: row.supports_reasoning.unwrap_or(false),
        supports_effort_param: row.supports_effort_param.unwrap_or(false),
        dialect: if row.dialect.as_deref() == Some("anthropic") {
            Dialect::AnthropicMessages
        } else {
            Dialect::OpenAiChat
        },
        api,
        meta,
    }
}

/// Critical 2: true when `cand` names a paid (non-free) model on an
/// `opencode-zen` connection that is not currently funded. Catalog rows
/// are authoritative when present; config-built router/trial candidates
/// without a row fall back to the config `funded` flag / balance gate.
pub fn candidate_zen_restricted(
    catalog: Option<&CatalogService>,
    config: &Value,
    cand: &crate::upstream::Candidate,
) -> bool {
    let provider = cand.r.provider.as_str();
    let conn_entry = config
        .get("duskrouter")
        .and_then(|d| d.get("connections"))
        .and_then(|c| c.get(provider));
    let kind = conn_entry
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .map(ConnectionKind::parse)
        .or_else(|| catalog.and_then(|c| c.connection_kind(provider)));
    if kind != Some(ConnectionKind::OpenCodeZen) {
        return false;
    }
    let manual = catalog.is_some_and(|c| c.zen_manual_funded(provider))
        || crate::zen_balance::manual_funded_conn(config, provider);
    if manual {
        return false;
    }
    let funded = catalog.is_some_and(|c| {
        crate::zen_balance::paid_zen_included(
            config,
            provider,
            Some(c.store_ref()),
            free_now_ms(),
        )
    });
    if funded {
        return false;
    }
    if let Some(c) = catalog {
        if let Some(row) = c
            .catalog_page(&cand.r.model, Some(provider), 50)
            .into_iter()
            .find(|r| r.model == cand.r.model)
        {
            let caps: Value = row
                .caps_extra_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            return zen_row_restricted(&caps);
        }
    }
    !zen_model_is_free(&cand.r.model, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::{connection_defaults, ConnectionKind};
    use crate::store::Store;
    use serde_json::json;
    use tempfile::TempDir;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn direct_row_ok_connection_declared_assumed_context_eligible() {
        // A connection-declared Anthropic-dialect model (apiSource="connection",
        // api="messages", e.g. a Claude sidecar alias) with an assumed context
        // window is explicitly listed on the connection and really served, so it
        // stays direct-pick eligible; other declared rows and catalog-ingested
        // assumed-context rows remain rejected.
        let row = |caps: Value| CatalogRow {
            conn: "claude-sidecar".to_string(),
            model: "sonnet".to_string(),
            caps_extra_json: Some(caps.to_string()),
            context_window: Some(200_000),
            ..Default::default()
        };
        let declared = row(json!({
            "api": "messages", "apiSource": "connection",
            "apiUnknown": false, "eligible": true, "contextAssumed": true
        }));
        let declared_chat = row(json!({
            "api": "chat-completions", "apiSource": "connection",
            "apiUnknown": false, "eligible": true, "contextAssumed": true
        }));
        let ingested = row(json!({
            "api": "chat-completions", "apiSource": "catalog",
            "apiUnknown": false, "eligible": true, "contextAssumed": true
        }));
        assert!(direct_row_ok(&declared), "connection-declared messages assumed-context row must be direct-pick eligible");
        assert!(!direct_row_ok(&declared_chat), "declared chat-completions assumed-context row stays rejected");
        assert!(!direct_row_ok(&ingested), "catalog-ingested assumed-context row stays rejected");
    }

    #[test]
    fn pricing_label_for_caps_shows_numeric_image_and_audio_unit_rates() {
        assert_eq!(
            pricing_label_for_caps(&json!({"pricing": {"basis": "image", "imageUsd": 0.04}})),
            "$0.04 / image"
        );
        assert_eq!(
            pricing_label_for_caps(&json!({"pricing": {"basis": "audio", "audioUsd": 0.006}})),
            "$0.006 / audio"
        );
        assert_eq!(
            pricing_label_for_caps(&json!({"pricing": {"basis": "image"}})),
            "image-priced"
        );
        assert_eq!(
            pricing_label_for_caps(&json!({"pricing": {"basis": "audio", "audioUsd": -1}})),
            "audio-priced"
        );
    }

    fn service_with(store: Arc<Store>, conns: Vec<ConnectionConfig>) -> CatalogService {
        CatalogService::new(store, conns)
    }

    /// E2 deterministic fan-out harness: a minimal HTTP/1.1
    /// server whose request handlers rendezvous on a shared
    /// `Barrier(2)` (both requests must be in flight before
    /// either is answered). Sequential clients can never trip
    /// the barrier within its bound — their handler's wait
    /// times out and records `timeouts += 1` — so overlap is
    /// proven by synchronization, not wall-clock thresholds,
    /// and is insensitive to parallel-test load.
    struct RendezvousState {
        barrier: Arc<tokio::sync::Barrier>,
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
        peak: Arc<std::sync::atomic::AtomicUsize>,
        timeouts: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl RendezvousState {
        fn new() -> Self {
            Self {
                barrier: Arc::new(tokio::sync::Barrier::new(2)),
                in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                peak: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }
    }

    /// Spawn one rendezvous HTTP server (one connection) serving
    /// `body` for every GET. Returns the base URI.
    async fn start_rendezvous_server(state: Arc<RendezvousState>, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let state = state.clone();
                tokio::spawn(async move {
                    // Read request headers (GET: no body to drain).
                    let mut buf = vec![0u8; 8192];
                    let mut filled = 0usize;
                    while filled < buf.len() {
                        match sock.read(&mut buf[filled..]).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                filled += n;
                                if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let now = state.in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    state.peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                    let tripped = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        state.barrier.wait(),
                    )
                    .await;
                    if tripped.is_err() {
                        state.timeouts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    state.in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        uri
    }

    // ---- Slice A: custom declared models, audioKind, embeddings api ----

    fn caps_of(row: &CatalogRow) -> Value {
        serde_json::from_str(row.caps_extra_json.as_deref().unwrap_or("{}")).unwrap()
    }

    #[test]
    fn zdr_private_caps_fail_closed_and_entries() {
        let mk = |kind: crate::connections::ConnectionKind, base: &str| {
            let mut c = crate::connections::connection_defaults("t", &kind);
            c.base_url = base.to_string();
            c
        };
        let one = |conn: &ConnectionConfig, entry: Value| {
            let rows = parse_models_payload(conn, &json!({"data": [entry]}), 42);
            assert_eq!(rows.len(), 1, "rows: {rows:?}");
            caps_of(&rows[0])["zdrPrivate"].as_bool().expect("zdrPrivate bool")
        };
        // Public custom: fail closed.
        assert!(!one(&mk(ConnectionKind::Custom, "https://api.example.com/v1"), json!({"id": "m"})));
        // Local/private custom base URL: private.
        assert!(one(&mk(ConnectionKind::Custom, "http://192.168.1.50:8000/v1"), json!({"id": "m"})));
        assert!(one(&mk(ConnectionKind::Custom, "http://localhost:11434/v1"), json!({"id": "m"})));
        // Explicit upstream fields.
        assert!(one(&mk(ConnectionKind::Custom, "https://x.example/v1"), json!({"id": "m", "zdr": true})));
        assert!(one(&mk(ConnectionKind::Custom, "https://x.example/v1"), json!({"id": "m", "privacy": {"supports_zdr": true}})));
        assert!(one(&mk(ConnectionKind::Custom, "https://x.example/v1"), json!({"id": "m", "data_retention": "none"})));
        assert!(one(&mk(ConnectionKind::Custom, "https://x.example/v1"), json!({"id": "m", "tags": ["zdr"]})));
        assert!(!one(&mk(ConnectionKind::Custom, "https://x.example/v1"), json!({"id": "m", "zdr": false})));
        // CommandCode default forceZdr=true -> private; explicit no-force off.
        assert!(one(&mk(ConnectionKind::CommandCode, "https://api.commandcode.ai/v1"), json!({"id": "m"})));
        // OpenRouter forced ZDR by default (privacy floor).
        assert!(one(&mk(ConnectionKind::OpenRouter, "https://openrouter.ai/api/v1"), json!({"id": "m"})));
        // OpenCode Go models are ZDR per the Go privacy policy, even on a
        // public HTTPS base URL and without any upstream marker.
        assert!(one(&mk(ConnectionKind::OpenCodeGo, "https://opencode.ai/inference/go"), json!({"id": "m"})));
        // Anthropic/OpenAI direct: never private.
        assert!(!one(&mk(ConnectionKind::Anthropic, "https://api.anthropic.com"), json!({"id": "m"})));
        assert!(!one(&mk(ConnectionKind::OpenAi, "https://api.openai.com/v1"), json!({"id": "m"})));
    }

    #[test]
    fn zdr_private_conn_doc_marks_opencode_go_only() {
        let doc = json!({
            "duskrouter": {
                "connections": {
                    "opencode-go": {"type": "opencode-go"},
                    "opencode-go-a1": {"type": "opencode-go"},
                    "go-plan": {"plan": "go"},
                    "public": {"type": "custom", "baseUrl": "https://api.example.com/v1"},
                }
            }
        });
        assert!(zdr_private_for_conn_doc(&doc, "opencode-go"));
        assert!(zdr_private_for_conn_doc(&doc, "opencode-go-a1"));
        assert!(zdr_private_for_conn_doc(&doc, "go-plan"));
        assert!(!zdr_private_for_conn_doc(&doc, "public"), "non-Go remote stays fail-closed");
        assert!(!zdr_private_for_conn_doc(&doc, "missing"));
    }

    #[test]
    fn declared_models_parse_array_and_string_forms() {
        let arr = json!({"models": ["swift-qwen4-35b", " embeddinggemma-2 ", "", "swift-qwen4-35b"]});
        assert_eq!(
            parse_declared_models_value(&arr),
            vec!["swift-qwen4-35b".to_string(), "embeddinggemma-2".to_string()],
            "array form: trimmed, empty dropped, deduped in order"
        );
        let s = json!({"models": "swift-qwen4-35b, embeddinggemma-2\nllama-3"});
        assert_eq!(
            parse_declared_models_value(&s),
            vec!["swift-qwen4-35b".to_string(), "embeddinggemma-2".to_string(), "llama-3".to_string()]
        );
        // Object (capability map) and scalar forms yield nothing.
        assert!(parse_declared_models_value(&json!({"models": {"swift-qwen4-35b": {"api": "responses"}}})).is_empty());
        assert!(parse_declared_models_value(&json!({"models": 42})).is_empty());
        assert!(parse_declared_models_value(&json!({"type": "custom"})).is_empty());
    }

    #[test]
    fn declared_seed_rows_eligible_and_embedding_api() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut conn = connection_defaults("local", &ConnectionKind::Custom);
        conn = crate::connections::with_base_url(conn, "http://192.168.1.10:8005/v1");
        let svc = service_with(store.clone(), vec![conn]);
        svc.set_declared_models("local", vec!["swift-qwen4-35b".into(), "embeddinggemma-2".into()]);
        // Live-style merge: discovered /models payload is empty (404 shape).
        svc.refresh_from_payload("local", r#"{"data": []}"#).unwrap();
        let rows = store.catalog_rows("local").unwrap();
        assert_eq!(rows.len(), 2, "both declared models seeded: {rows:?}");
        let chat = rows.iter().find(|r| r.model == "swift-qwen4-35b").unwrap();
        assert_eq!(caps_of(chat)["api"], json!("chat-completions"));
        assert_eq!(caps_of(chat)["apiSource"], json!("config"));
        assert_eq!(caps_of(chat)["eligible"], json!(true));
        assert!(direct_row_ok(chat), "seeded chat row must direct-eligible: {chat:?}");
        let emb = rows.iter().find(|r| r.model == "embeddinggemma-2").unwrap();
        assert_eq!(caps_of(emb)["api"], json!("embeddings"), "id containing embedding seeds embeddings api");
        assert_eq!(caps_of(emb)["apiSource"], json!("config"));
        assert!(direct_row_ok(emb), "seeded embedding row must direct-eligible: {emb:?}");
        // Editing the list replaces stale declared rows.
        svc.set_declared_models("local", vec!["swift-qwen4-35b".into()]);
        svc.refresh_from_payload("local", r#"{"data": []}"#).unwrap();
        let rows = store.catalog_rows("local").unwrap();
        assert_eq!(rows.len(), 1, "stale declared row removed: {rows:?}");
        assert_eq!(rows[0].model, "swift-qwen4-35b");
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn declared_models_survive_models_404_refresh() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        let mut conn = connection_defaults("local", &ConnectionKind::Custom);
        conn = crate::connections::with_base_url(conn, &mock.uri());
        let svc = service_with(store.clone(), vec![conn]);
        svc.set_declared_models("local", vec!["swift-qwen4-35b".into()]);
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&mock)
            .await;
        let n = svc.refresh_connection_models("local").await.unwrap();
        assert_eq!(n, 1, "declared row seeded despite 404");
        let rows = store.catalog_rows("local").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].model, "swift-qwen4-35b");
        assert!(direct_row_ok(&rows[0]), "seeded row direct-eligible: {:?}", rows[0]);
        store.shutdown().unwrap();
    }

    #[test]
    fn declared_embedding_model_keeps_embeddings_api_on_bare_discovery() {
        // Live repro (release-20261230a): custom `local-embeddings`
        // declares `embeddinggemma-2`; upstream `/v1/models` lists it
        // bare (no api/supported_endpoints). Discovered parse must not
        // override the declared `api="embeddings"` seed, on repeat
        // refreshes, while a declared chat model stays chat and a
        // non-declared embedding-id row behaves unchanged.
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("local-embeddings", &ConnectionKind::Custom);
        let svc = service_with(store.clone(), vec![conn]);
        svc.set_declared_models(
            "local-embeddings",
            vec!["embeddinggemma-2".into(), "swift-qwen4-35b".into()],
        );
        let payload = r#"{"data":[
            {"id":"embeddinggemma-2"},
            {"id":"swift-qwen4-35b"},
            {"id":"text-embedding-3-small"}
        ]}"#;
        for _ in 0..2 {
            svc.refresh_from_payload("local-embeddings", payload).unwrap();
        }
        let rows = store.catalog_rows("local-embeddings").unwrap();
        assert_eq!(rows.len(), 3, "rows: {:?}", rows.iter().map(|r| &r.model).collect::<Vec<_>>());
        let emb = rows.iter().find(|r| r.model == "embeddinggemma-2").expect("declared embedding row");
        assert_eq!(caps_of(emb)["api"], json!("embeddings"),
            "declared embedding model must keep api=embeddings, caps: {}", emb.caps_extra_json.as_deref().unwrap_or(""));
        assert_eq!(caps_of(emb)["apiSource"], json!("config"),
            "declared seed apiSource must win over bare inferred connection row");
        let chat = rows.iter().find(|r| r.model == "swift-qwen4-35b").expect("declared chat row");
        assert_eq!(caps_of(chat)["api"], json!("chat-completions"),
            "declared chat model stays chat-completions");
        let bare = rows.iter().find(|r| r.model == "text-embedding-3-small").expect("non-declared row");
        assert_eq!(caps_of(bare)["api"], json!("chat-completions"),
            "non-declared discovered rows behave unchanged");
        assert_eq!(caps_of(bare)["apiSource"], json!("connection"));
        store.shutdown().unwrap();
    }

    #[test]
    fn embeddings_api_recognized_in_known_and_endpoints() {
        assert!(known_api("embeddings"), "embeddings is a known api");
        let entry = json!({"supported_endpoints": ["/v1/embeddings"]});
        assert_eq!(supported_endpoint_api(&entry), Some("embeddings".to_string()));
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let cmd = connection_defaults("command-code", &ConnectionKind::CommandCode);
        let svc = service_with(store.clone(), vec![cmd]);
        svc.refresh_from_payload(
            "command-code",
            r#"{"data":[{"id":"text-embedding-3","supported_endpoints":["/v1/embeddings"]}]}"#,
        )
        .unwrap();
        let rows = store.catalog_rows("command-code").unwrap();
        let row = rows.iter().find(|r| r.model == "text-embedding-3").expect("embedding row");
        assert_eq!(caps_of(row)["api"], json!("embeddings"));
        store.shutdown().unwrap();
    }

    #[test]
    fn audio_kind_derived_from_endpoints_and_id() {
        let conn = connection_defaults("openai-ish", &ConnectionKind::OpenAiCompat);
        let rows = parse_models_payload(
            &conn,
            &json!({"data": [
                {"id": "gpt-4o-transcribe", "supported_endpoints": ["/v1/audio/transcriptions"]},
                {"id": "whisper-1"},
                {"id": "acme-tts-voice", "supported_endpoints": ["/v1/audio/speech"]},
                {"id": "eleven-tts", "capabilities": {"input": ["text", "audio"]}},
                {"id": "plain-chat", "capabilities": {"input": ["text", "audio"]}},
                {"id": "scribe_v2"},
            ]}),
            1_700_000_000_000,
        );
        let kind = |m: &str| {
            rows.iter()
                .find(|r| r.model == m)
                .and_then(|r| caps_of(r).get("audioKind").and_then(Value::as_str).map(str::to_string))
        };
        assert_eq!(kind("gpt-4o-transcribe").as_deref(), Some("transcription"), "endpoint wins");
        assert_eq!(kind("whisper-1").as_deref(), Some("transcription"), "id whisper");
        assert_eq!(kind("acme-tts-voice").as_deref(), Some("speech"), "endpoint speech");
        assert_eq!(kind("eleven-tts").as_deref(), Some("speech"), "id tts");
        assert_eq!(kind("plain-chat"), None, "chat audio-input modality never audioKind");
        assert_eq!(kind("scribe_v2").as_deref(), Some("transcription"), "id scribe");
    }

    #[test]
    fn elevenlabs_non_scribe_rows_are_speech() {
        let conn = connection_defaults("elevenlabs", &ConnectionKind::ElevenLabs);
        let rows = parse_models_payload(
            &conn,
            &json!({"data": [{"model_id": "eleven_monolingual_v2"}, {"model_id": "scribe_v3"}]}),
            1_700_000_000_000,
        );
        let kind = |m: &str| {
            rows.iter()
                .find(|r| r.model == m)
                .and_then(|r| caps_of(r).get("audioKind").and_then(Value::as_str).map(str::to_string))
        };
        assert_eq!(kind("eleven_monolingual_v2").as_deref(), Some("speech"));
        assert_eq!(kind("scribe_v3").as_deref(), Some("transcription"));
    }

    const GO_MODELS: &str = r#"{
      "object": "list",
      "data": [
        {
          "id": "muse-ember-1.1",
          "api": {"responses": {"url": "https://opencode.ai/inference/go/v1/responses"}},
          "recommended_api": "responses",
          "limit": {"context": 400000, "output": 128000},
          "capabilities": {"tools": true, "reasoning": true, "input": ["text", "image"]},
          "go": {"monthly_usage": {"go": 100, "go-plus": 200, "go-teams": 105}},
          "cost": {
            "text": {
              "input": {"price": 1.5, "cache": {"read": 0.15, "write": {"30m": 1.875}}},
              "output": {"price": 6.0}
            },
            "multipliers": [
              {"factor": 2, "when": {"utc_days": {"in": ["mon", "tue"]},
                "any": [{"all": [{"utc_hours": {"gte": "01:00"}}, {"utc_hours": {"lt": "04:00"}}]}]}}
            ]
          }
        },
        {
          "id": "mystery-model",
          "limit": {"context": 128000},
          "cost": {"text": {"input": {"price": 0.5}, "output": {"price": 2.0}}}
        }
      ]
    }"#;

    #[tokio::test]
    async fn catalog_refresh_stores_capabilities() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(GO_MODELS, "application/json"))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        conn.base_url = format!("{}/v1", mock.uri().trim_end_matches('/'));
        conn.models_url = format!("{}/v1/models", mock.uri());
        let svc = service_with(store.clone(), vec![conn]);
        let n = svc.refresh_connection_models("opencode-go").await.unwrap();
        assert_eq!(n, 2);
        let rows = store.catalog_rows("opencode-go").unwrap();
        assert_eq!(rows.len(), 2);
        let muse = rows.iter().find(|r| r.model == "muse-ember-1.1").unwrap();
        assert_eq!(muse.context_window, Some(400_000));
        assert_eq!(muse.supports_vision, Some(true));
        assert_eq!(muse.supports_effort_param, Some(true), "gpt-family/muse effort default");
        assert_eq!(muse.input_per_m, Some(1.5));
        assert_eq!(muse.output_per_m, Some(6.0));
        assert_eq!(muse.cached_input_per_m, Some(0.15));
        assert_eq!(muse.cache_write_per_m, Some(1.875), "cache.write object first value");
        let caps: Value = serde_json::from_str(muse.caps_extra_json.as_deref().unwrap()).unwrap();
        assert_eq!(caps["api"], json!("responses"), "native api from catalog: {caps}");
        assert_eq!(caps["apiSource"], json!("catalog"));
        assert_eq!(caps["eligible"], json!(true));
        assert_eq!(caps["monthlyUsage"]["go-plus"], json!(200.0));
        assert_eq!(caps["zdrPrivate"], json!(true), "Go rows classify as ZDR");
        assert!(caps["multipliers"].is_array(), "multipliers kept: {caps}");
        // Candidate meta for B12's translator.
        let cand = svc.candidate("opencode-go", "muse-ember-1.1").unwrap();
        assert_eq!(cand.api.as_deref(), Some("responses"));
        assert!(cand.meta.get("baseUrl").and_then(Value::as_str).is_some_and(|s| s.ends_with("/v1")), "baseUrl meta: {:?}", cand.meta);
        // Server-side page respects conn + query + limit<=50.
        assert_eq!(svc.catalog_page("muse", Some("opencode-go"), 500).len(), 1);
        assert_eq!(svc.catalog_page("", None, 0).len(), 2);
        store.shutdown().unwrap();
    }

    /// PERF: second `candidate()` call within the 2s TTL is a memo
    /// hit (identical result, no store read), and a manual memo clear
    /// recomputes from stored rows.
    #[test]
    fn candidate_memoized_within_ttl_and_cleared_on_price_reload() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        conn.base_url = "http://127.0.0.1:9/v1".to_string();
        conn.models_url = "http://127.0.0.1:9/v1/models".to_string();
        let svc = service_with(store.clone(), vec![conn]);
        svc.refresh_from_payload("opencode-go", GO_MODELS).unwrap();
        let first = svc.candidate("opencode-go", "muse-ember-1.1").unwrap();
        assert_eq!(first.api.as_deref(), Some("responses"));
        let second = svc.candidate("opencode-go", "muse-ember-1.1").unwrap();
        assert_eq!(first, second, "memo hit must return the identical candidate");
        {
            let memo = svc.candidate_memo.lock().unwrap();
            assert!(
                memo.contains_key(&("opencode-go".to_string(), "muse-ember-1.1".to_string())),
                "second call must be served from the memo"
            );
        }
        svc.candidate_memo.lock().unwrap().clear();
        assert!(
            svc.candidate_memo.lock().unwrap().is_empty(),
            "manual clear must empty the candidate memo"
        );
        let third = svc.candidate("opencode-go", "muse-ember-1.1").unwrap();
        assert_eq!(third.api.as_deref(), Some("responses"));
        store.shutdown().unwrap();
    }

    #[test]
    fn vision_capability_gate() {
        use autorouter_core_impl::ModelRef;
        let text_only = crate::upstream::Candidate {
            r: ModelRef { provider: "p".into(), model: "text-only".into(), variant: None, cost_per_1k: None },
            context_window: 200_000,
            max_output_tokens: 16_384,
            supports_vision: Some(false),
            ..Default::default()
        };
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}]});
        assert_eq!(
            vision_rejection(&[text_only.clone()], &body, 1_000),
            Some(crate::context_fit::NO_VISION_MODEL_CODE)
        );
        // Unknown capability is allowed (backstop covers it), never a
        // pre-send vision rejection.
        let mut unknown = text_only.clone();
        unknown.supports_vision = None;
        assert_eq!(vision_rejection(&[unknown], &body, 1_000), None);
        let mut vision = text_only.clone();
        vision.supports_vision = Some(true);
        assert_eq!(vision_rejection(&[vision], &body, 1_000), None);
        // No images -> no rejection even for text-only candidates.
        let text_body = json!({"messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(vision_rejection(&[text_only], &text_body, 1_000), None);
    }

    #[test]
    fn gemini_models_payload_yields_chat_completions_rows() {
        // /v1beta/openai/models ids are bare ("gemini-..."); native generateContent
        // payloads carry "models/gemini-..." — the latter must strip prefix.
        let conn = connection_defaults("gemini", &ConnectionKind::Gemini);
        let payload = json!({"data": [
            {"id": "gemini-test-flash"},
            {"id": "models/gemini-test-pro", "name": "models/gemini-test-pro"},
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        let models: Vec<&str> = rows.iter().map(|r| r.model.as_str()).collect();
        assert!(models.contains(&"gemini-test-flash"), "bare id kept: {models:?}");
        assert!(models.contains(&"gemini-test-pro"), "models/ prefix stripped: {models:?}");
        assert!(!models.contains(&"models/gemini-test-pro"), "raw prefix must not reach candidate: {models:?}");
        // C1: Google's real /models shape (bare ids, no context fields)
        // must leave every row direct-eligible WITHOUT models.dev, so the
        // picker/chat never depend on that second pass.
        for r in &rows {
            assert!(direct_row_ok(r), "no-context Gemini row must be direct-eligible immediately: {r:?}");
            assert_eq!(r.context_window, Some(128_000), "conservative assumed context: {r:?}");
            assert_eq!(r.input_per_m, None, "no invented price: {r:?}");
            assert_eq!(r.output_per_m, None, "no invented price: {r:?}");
        }
        for r in &rows {
            let caps: Value = serde_json::from_str(r.caps_extra_json.as_deref().unwrap()).unwrap();
            assert_eq!(caps["api"], json!("chat-completions"), "gemini row api: {caps}");
            assert_eq!(caps["eligible"], json!(true), "gemini row eligible: {caps}");
        }
    }

    #[test]
    fn gemini_non_chat_ids_are_not_direct_chat_rows() {
        // M1: Google's bare /models list also carries embedding,
        // image, TTS/video and other non-chat ids. They must never
        // become direct-chat eligible (kept only ineligible rows).
        let conn = connection_defaults("gemini", &ConnectionKind::Gemini);
        let payload = json!({"data": [
            {"id": "gemini-2.5-flash"},
            {"id": "gemini-embedding-001"},
            {"id": "gemini-embedding-2"},
            {"id": "gemini-2.5-flash-image"},
            {"id": "veo-3.1-generate-preview"},
            {"id": "gemini-2.5-tts"},
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        let chat = rows.iter().find(|r| r.model == "gemini-2.5-flash").expect("chat row kept");
        assert!(direct_row_ok(chat), "normal chat id must stay direct-eligible: {chat:?}");
        for id in ["gemini-embedding-001", "gemini-embedding-2", "gemini-2.5-flash-image", "veo-3.1-generate-preview", "gemini-2.5-tts"] {
            let row = rows.iter().find(|r| r.model == id).unwrap_or_else(|| panic!("{id} row kept (ineligible)"));
            assert!(!direct_row_ok(row), "{id} must not be offered for chat: {row:?}");
            let caps: Value = serde_json::from_str(row.caps_extra_json.as_deref().unwrap()).unwrap();
            assert_eq!(caps["eligible"], json!(false), "{id} caps eligible: {caps}");
        }
    }

    #[test]
    fn parse_models_payload_skips_batch_variants() {
        let conn = connection_defaults("openrouter", &ConnectionKind::OpenRouter);
        let payload = json!({"data": [
            {"id": "anthropic/claude-opus-5.6"},
            {"id": "anthropic/claude-opus-5.6:batch"},
            {"id": "anthropic/claude-opus-5.6:BATCH"},
            {"id": "anthropic/claude-opus-5.6:tee"},
            {"id": "anthropic/claude-opus-5.6:free"},
            {"id": "models/anthropic/claude-opus-5.6:batch"},
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        let models: Vec<&str> = rows.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(models, vec![
            "anthropic/claude-opus-5.6",
            "anthropic/claude-opus-5.6:tee",
            "anthropic/claude-opus-5.6:free",
        ], ":batch entries skipped at ingestion, :tee/:free kept: {models:?}");
    }

    #[test]
    fn unknown_api_model_is_ineligible_and_flagged() {
        // §30: a Go model with absent api stays unknown/ineligible —
        // never defaulted to chat-completions.
        let conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        let payload: Value = serde_json::from_str(GO_MODELS).unwrap();
        let rows = parse_models_payload(&conn, &payload, 42);
        let mystery = rows.iter().find(|r| r.model == "mystery-model").unwrap();
        let caps: Value = serde_json::from_str(mystery.caps_extra_json.as_deref().unwrap()).unwrap();
        assert!(caps["api"].is_null(), "api stays unknown: {caps}");
        assert_eq!(caps["apiSource"], json!("unknown"));
        assert_eq!(caps["apiUnknown"], json!(true));
        assert_eq!(caps["eligible"], json!(false));
        let cand = candidate_for_row(mystery);
        assert_eq!(cand.api, None, "never defaulted");
        // Unrecognized api values are unknown too, not guessed.
        let payload2 = json!({"data": [{"id": "odd", "api": "carrier-pigeon"}]});
        let rows2 = parse_models_payload(&conn, &payload2, 42);
        let caps2: Value = serde_json::from_str(rows2[0].caps_extra_json.as_deref().unwrap()).unwrap();
        assert_eq!(caps2["eligible"], json!(false), "unrecognized api ineligible: {caps2}");
    }

    #[tokio::test]
    async fn go_meter_poll_stores_windows() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"usage":{"rolling":{"percent":80,"resetsAt":"2026-12-23T20:00:00Z"},"weekly":{"percent":30,"resetsAt":"2026-12-29T00:00:00Z"}}}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        conn.meter_url = Some(format!("{}/v1/usage", mock.uri()));
        let svc = service_with(store.clone(), vec![conn]);
        assert_eq!(svc.refresh_allowance("opencode-go").await.unwrap(), 2);
        let entry = store.allowance_entry("opencode-go").unwrap();
        assert_eq!(entry["remaining"]["5h"], json!(0.2));
        assert_eq!(entry["tightestRemaining"], json!(0.2));
        assert_eq!(entry["status"], json!("ok"));
        store.shutdown().unwrap();
    }

    // Final-review MEDIUM: the acked single-writer allowance
    // upsert must run off the async worker (`spawn_blocking`),
    // never inline on `refresh_allowance_inner`. An exclusive
    // raw lock stalls the writer so the upsert cannot ack
    // until released; on a 1-worker runtime the ticker can
    // only advance during that stall if the write is
    // offloaded. The hand-rolled meter server parks its
    // handler on a channel, so the watchdog snapshots ticks
    // with the worker frozen in the GET phase — a
    // deterministic phase gate. The watchdog commits the raw
    // lock at the stall deadline (bounded by the store ack /
    // busy timeouts), so a regression fails cleanly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn refresh_allowance_write_runs_off_async_worker() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());

        // Hand-rolled meter endpoint: signals `arrived`, parks
        // until released, then serves the usage payload.
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let arrived_tx = arrived_tx.clone();
                let release_rx = release_rx.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 8192];
                    let mut filled = 0usize;
                    while filled < buf.len() {
                        match sock.read(&mut buf[filled..]).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                filled += n;
                                if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let _ = arrived_tx.send(());
                    // Park this worker until the watchdog
                    // releases the response (bounded escape).
                    let _ = release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(10));
                    let body = r#"{"usage":{"rolling":{"percent":80,"resetsAt":"2026-12-23T20:00:00Z"},"weekly":{"percent":30,"resetsAt":"2026-12-29T00:00:00Z"}}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let mut conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        conn.meter_url = Some(format!("{uri}/v1/usage"));
        conn.meter_fallback_url = None;
        let svc = Arc::new(service_with(store.clone(), vec![conn]));

        // Stall the single writer behind an exclusive raw lock
        // so the allowance upsert cannot ack until released.
        let raw = rusqlite::Connection::open(dir.path().join(crate::store::DB_FILE)).unwrap();
        raw.execute_batch("BEGIN EXCLUSIVE;").unwrap();

        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let ticks_w = ticks.clone();
        let done_w = done.clone();
        let watchdog = std::thread::spawn(move || {
            // Wait until the meter handler is parked (worker
            // frozen in GET phase), snapshot ticks, release.
            let _ = arrived_rx.recv_timeout(std::time::Duration::from_secs(10));
            let snapshot = ticks_w.load(Ordering::SeqCst);
            let _ = release_tx.send(());
            // Stall window is bounded by the store ack/busy
            // timeouts (5 s); require clear tick progress —
            // response processing alone is only a few ticks.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
            let mut advanced = false;
            while std::time::Instant::now() < deadline {
                if ticks_w.load(Ordering::SeqCst) >= snapshot + 50 {
                    advanced = true;
                    break;
                }
                if done_w.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let _ = raw.execute_batch("COMMIT;");
            advanced
        });

        let ticks2 = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                ticks2.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        });

        let svc2 = svc.clone();
        let done2 = done.clone();
        let refresh = tokio::spawn(async move {
            let r = svc2.refresh_allowance("opencode-go").await;
            done2.store(true, Ordering::SeqCst);
            r
        });

        let count = tokio::time::timeout(std::time::Duration::from_secs(15), refresh)
            .await
            .expect("refresh must finish once writer released")
            .expect("refresh task panicked")
            .expect("refresh_allowance failed after writer release");
        assert_eq!(count, 2);
        let advanced = watchdog.join().expect("watchdog thread panicked");
        assert!(
            advanced,
            "ticker did not advance while the allowance write was stalled: \
             the acked upsert is blocking the async worker inline"
        );
        let entry = store.allowance_entry("opencode-go").unwrap();
        assert_eq!(entry["remaining"]["5h"], json!(0.2));
        ticker.abort();
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn meter_429_surfaces_retry_after() {
        // I1: Retry-After on a failed meter poll must reach the poller.
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/usage"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "600"))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        conn.meter_url = Some(format!("{}/v1/usage", mock.uri()));
        conn.meter_fallback_url = None;
        let svc = service_with(store.clone(), vec![conn]);
        let err = svc.refresh_allowance("opencode-go").await.unwrap_err();
        match err {
            CatalogError::Http(s, ra) => {
                assert_eq!(s, 429);
                assert_eq!(ra, Some(600), "poll delay must be max(120, 600)");
            }
            other => panic!("expected Http(429, Some(600)), got {other:?}"),
        }
        store.shutdown().unwrap();
    }

    #[test]
    fn claude_poll_delay_floors() {
        use std::time::Duration;
        let claude = ConnectionKind::ClaudeToken;
        let go = ConnectionKind::OpenCodeGo;
        // Success: Claude waits 120 s (under the 240 s freshness
        // window, above the 60 s gate), Go keeps interval.
        assert_eq!(
            CatalogService::poll_delay(claude, 60, None),
            Duration::from_secs(120)
        );
        assert_eq!(
            CatalogService::poll_delay(go, 60, None),
            Duration::from_secs(60)
        );
        // Claude 429 with zero/absent Retry-After waits at least 5 min.
        assert_eq!(
            CatalogService::poll_delay(claude, 60, Some(&CatalogError::Http(429, Some(0)))),
            Duration::from_secs(300)
        );
        assert_eq!(
            CatalogService::poll_delay(claude, 60, Some(&CatalogError::Http(429, None))),
            Duration::from_secs(300)
        );
        // Larger Retry-After still wins; Go path unchanged.
        assert_eq!(
            CatalogService::poll_delay(claude, 60, Some(&CatalogError::Http(429, Some(600)))),
            Duration::from_secs(600)
        );
        assert_eq!(
            CatalogService::poll_delay(go, 60, Some(&CatalogError::Http(429, Some(0)))),
            Duration::from_secs(120)
        );
    }

    /// Regression: the Claude success delay must stay comfortably inside
    /// the 240 s allowance-freshness window (`FRESH_WINDOW_MS` in
    /// `core::allowance`), or every successful Claude reading expires
    /// before the next poll and drops out of weighting. A 120 s success
    /// delay still honours the 1-read/min direct-call gate in
    /// `refresh_allowance_inner` (the poller bypasses that gate; its own
    /// schedule is the throttle).
    #[test]
    fn claude_success_poll_delay_stays_inside_freshness_window() {
        use std::time::Duration;
        let fresh_ms = autorouter_core_impl::allowance::FRESH_WINDOW_MS as u64;
        let claude = ConnectionKind::ClaudeToken;
        let claude_harness = ConnectionKind::ClaudeBridge;
        let delay = CatalogService::poll_delay(claude, 60, None);
        let bridge_delay = CatalogService::poll_delay(claude_harness, 60, None);
        assert!(
            delay < Duration::from_millis(fresh_ms),
            "Claude success delay {delay:?} must be < freshness window {fresh_ms} ms"
        );
        assert!(
            bridge_delay < Duration::from_millis(fresh_ms),
            "ClaudeBridge success delay {bridge_delay:?} must be < freshness window {fresh_ms} ms"
        );
        assert!(
            delay > Duration::from_secs(60),
            "Claude success delay {delay:?} must stay above the 60 s direct-call gate"
        );
        assert!(
            delay <= Duration::from_secs(180),
            "Claude success delay {delay:?} must be <= 180 s (comfortably under FRESH_WINDOW_MS)"
        );
    }

    #[tokio::test]
    async fn claude_meter_direct_calls_throttled_and_keep_last_reading() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(CLAUDE_USAGE_BODY, "application/json"),
            )
            .mount(&mock)
            .await;
        let keys: HashMap<String, String> = HashMap::from([(
            "claude-max__usage".to_string(),
            "usage-secret-key".to_string(),
        )]);
        let svc = service_with(store.clone(), vec![claude_usage_conn(&mock.uri())])
            .with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
        // First direct read (token push) fetches immediately.
        assert_eq!(svc.refresh_allowance("claude-max").await.unwrap(), 3);
        // Immediate repeat is throttled: no second fetch, last reading kept.
        assert_eq!(svc.refresh_allowance("claude-max").await.unwrap(), 3);
        let reqs = mock.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1, "second direct read within a minute must not fetch: {reqs:?}");
        let entry = store.allowance_entry("claude-max").unwrap();
        assert_eq!(entry["remaining"]["5h"], json!(0.9));
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn allowance_poller_rate_limited_conn_does_not_stall_others() {
        // D2: go-slow returns Retry-After 3600; go-fast must keep polling.
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock_slow = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/usage"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "3600"))
            .mount(&mock_slow).await;
        let mock_fast = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"usage":{"rolling":{"percent":10,"resetsAt":"2026-12-23T20:00:00Z"}}}"#,
                "application/json"))
            .mount(&mock_fast).await;
        let mut slow = connection_defaults("opencode-go-a1", &ConnectionKind::OpenCodeGo);
        slow.meter_url = Some(format!("{}/v1/usage", mock_slow.uri()));
        slow.meter_fallback_url = None;
        let mut fast = connection_defaults("opencode-go-a2", &ConnectionKind::OpenCodeGo);
        fast.meter_url = Some(format!("{}/v1/usage", mock_fast.uri()));
        fast.meter_fallback_url = None;
        let svc = Arc::new(service_with(store.clone(), vec![slow, fast]));
        let handle = svc.clone().spawn_allowance_poller_with_interval(
            vec!["opencode-go-a1".to_string(), "opencode-go-a2".to_string()], 1);
        let fast_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let n = mock_fast.received_requests().await.unwrap_or_default().len();
            if n >= 2 { break; }
            assert!(tokio::time::Instant::now() < fast_deadline,
                "fast conn stalled by slow conn Retry-After (got {n} polls)");
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        handle.abort();
        store.shutdown().unwrap();
    }

    /// Per-account isolation (user decision): `opencode` and
    /// `opencode-go` are different accounts, so NO fetch for one may
    /// borrow the other's key — model-list, price, or meter. With
    /// `opencode`'s own key expired, price/model/allowance refreshes
    /// must all FAIL (401), store nothing under `opencode`, and leave
    /// a sibling's own rows untouched. Own-good-key still stores rows.
    #[tokio::test]
    async fn legacy_go_connection_falls_back_to_canonical_go_key() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        // Only the working key is accepted; anything else -> 401 (expired).
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(wiremock::matchers::header("authorization", "Bearer good-key"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(GO_MODELS, "application/json"))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/usage"))
            .and(wiremock::matchers::header("authorization", "Bearer good-key"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"usage":{"rolling":{"percent":50,"resetsAt":"2026-12-23T20:00:00Z"}}}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/usage"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&mock)
            .await;
        let mut legacy = connection_defaults("opencode", &ConnectionKind::OpenCodeGo);
        legacy.base_url = mock.uri();
        legacy.models_url = format!("{}/v1/models", mock.uri());
        legacy.meter_url = Some(format!("{}/v1/usage", mock.uri()));
        let mut good = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        good.base_url = mock.uri();
        good.models_url = format!("{}/v1/models", mock.uri());
        good.meter_url = Some(format!("{}/v1/usage", mock.uri()));
        let keys: HashMap<String, String> = HashMap::from([
            ("opencode".to_string(), "expired-key".to_string()),
            ("opencode-go".to_string(), "good-key".to_string()),
        ]);
        let svc = service_with(store.clone(), vec![legacy, good])
            .with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
        // Price refresh (models fetch), model-list poll, and allowance
        // poll must all FAIL for the legacy id on its expired own key —
        // never borrow the sibling account's key. Failed fetches keep
        // existing rows (here: none stored under `opencode` yet).
        let perr = svc.refresh_connection_prices("opencode").await.unwrap_err();
        assert!(
            matches!(&perr, CatalogError::Http(401, _)),
            "opencode price fetch must fail on own expired key, got {perr:?}"
        );
        let merr = svc.refresh_connection_models("opencode").await.unwrap_err();
        assert!(
            matches!(&merr, CatalogError::Http(401, _)),
            "opencode model-list fetch must fail on own expired key, got {merr:?}"
        );
        assert!(
            store.catalog_rows("opencode").unwrap().is_empty(),
            "no borrowed-key rows may be stored under opencode"
        );
        let err = svc.refresh_allowance("opencode").await.unwrap_err();
        assert!(
            matches!(&err, CatalogError::Http(401, _)),
            "opencode meter must fail on its own expired key, got {err:?}"
        );
        assert!(
            store.allowance_rows("opencode").unwrap().is_empty(),
            "no borrowed rows may be stored under opencode"
        );
        // Sibling's own meter still works and is untouched by the clear.
        assert_eq!(svc.refresh_allowance("opencode-go").await.unwrap(), 1);
        assert_eq!(store.allowance_rows("opencode-go").unwrap().len(), 1);
        assert!(
            store.allowance_rows("opencode").unwrap().is_empty(),
            "opencode-go rows must not appear under opencode"
        );
        assert!(svc.key_rejected("opencode"), "own-key 401 must mark the connection key-rejected for the card");
        assert!(!svc.key_rejected("opencode-go"), "healthy sibling must not be marked");
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn allowance_poller_picks_up_connection_added_after_spawn() {
        // Red-first: poller spawned with an empty list must notice a
        // connection added later (live membership re-read per tick),
        // not wait for a restart.
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"usage":{"rolling":{"percent":10,"resetsAt":"2026-12-23T20:00:00Z"}}}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("opencode-go-late", &ConnectionKind::OpenCodeGo);
        conn.base_url = mock.uri();
        conn.meter_url = Some(format!("{}/v1/usage", mock.uri()));
        conn.meter_fallback_url = None;
        let svc = Arc::new(service_with(store.clone(), vec![]));
        let handle = svc.clone().spawn_allowance_poller_with_interval(vec![], 1);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        svc.set_connections(vec![conn]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let n = mock.received_requests().await.unwrap_or_default().len();
            if n >= 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "newly added connection was never polled by running poller"
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        handle.abort();
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn models_poller_populates_legacy_opencode_go_connection() {
        // Live finding (2026-12-25): second Go account saved as
        // connection id `opencode` (type opencode-go) polls usage
        // fine but has ZERO catalog rows, so direct picks
        // (`opencode/<model>`) fall through to the `opencode-go`
        // sibling and ladder refs serve only via config fallback.
        // Catalog rows are written ONLY by the manual GUI/API
        // refresh (`refresh_connection_models`); the background
        // pollers never call it. The models poller must populate
        // every live connection — including the legacy `opencode`
        // id — without any manual refresh.
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(GO_MODELS, "application/json"))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("opencode", &ConnectionKind::OpenCodeGo);
        conn.base_url = format!("{}/v1", mock.uri().trim_end_matches('/'));
        conn.models_url = format!("{}/v1/models", mock.uri());
        let keys: HashMap<String, String> = HashMap::from([
            ("opencode".to_string(), "second-account-key".to_string()),
            ("opencode-go".to_string(), "first-account-key".to_string()),
        ]);
        let svc = Arc::new(
            service_with(store.clone(), vec![conn])
                .with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned())),
        );
        // Background pass exactly as spawned at startup:
        let handle = svc.clone().spawn_models_poller(vec!["opencode".to_string()]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let n = store.catalog_rows("opencode").map(|r| r.len()).unwrap_or(0);
            if n >= 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "legacy opencode connection never received catalog rows from background poller (rows={n})"
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let rows = store.catalog_rows("opencode").unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(svc.candidate("opencode", "muse-ember-1.1").is_some());
        handle.abort();
    }

    /// Task B: the background models pass fires the post-refresh hook
    /// (share-group seeding seam), and the seed it drives is
    /// idempotent — re-running changes nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn models_poller_fires_post_refresh_hook_and_seed_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(GO_MODELS, "application/json"))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("opencode", &ConnectionKind::OpenCodeGo);
        conn.base_url = format!("{}/v1", mock.uri().trim_end_matches('/'));
        conn.models_url = format!("{}/v1/models", mock.uri());
        let svc = Arc::new(service_with(store.clone(), vec![conn]));
        let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fired2 = fired.clone();
        svc.set_post_refresh_hook(Arc::new(move || {
            fired2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let handle = svc.clone().spawn_models_poller(vec!["opencode".to_string()]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if fired.load(std::sync::atomic::Ordering::SeqCst) >= 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "post-refresh hook never fired after background pass"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        handle.abort();
        // Seed driven from the refreshed catalog is idempotent.
        let by_conn = svc.models_by_conn();
        assert!(
            by_conn.get("opencode").is_some_and(|m| !m.is_empty()),
            "models_by_conn carries refreshed rows: {by_conn:?}"
        );
        let mut doc = serde_json::json!({
            "auto": {"tiers": {"SIMPLE": ["opencode/muse-ember-1.1"]}}
        });
        crate::config_store::seed_auto_tiers_from_connections(&mut doc, &by_conn);
        let once = doc.to_string();
        crate::config_store::seed_auto_tiers_from_connections(&mut doc, &by_conn);
        assert_eq!(doc.to_string(), once, "second background seed must be byte-identical");
        store.shutdown().unwrap();
    }

    #[test]
    fn models_payload_model_info_prices_book_and_rows() {
        // Live shape: {data:[{model_name,
        // model_info:{input_cost_per_token,...}}]}. finish_refresh must
        // seed the PriceBook under this conn so usd_cost_w resolves.
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("custom-gw", &ConnectionKind::Custom);
        let svc = service_with(store.clone(), vec![conn]);
        let payload = r#"{"data":[{"model_name":"deepseek-v4.1-flash","model_info":{"input_cost_per_token":1.5e-7,"output_cost_per_token":6e-7,"cache_read_input_token_cost":3e-9}}]}"#;
        svc.refresh_from_payload("custom-gw", payload).unwrap();
        let rows = store.catalog_rows("custom-gw").unwrap();
        let row = rows.iter().find(|r| r.model == "deepseek-v4.1-flash").expect("row stored");
        assert_eq!(row.input_per_m, Some(0.15));
        assert_eq!(row.output_per_m, Some(0.60));
        let book = svc.price_book();
        let cost = book
            .lock()
            .unwrap()
            .usd_cost_w(1_000_000, 0, 0, 1_000_000, "custom-gw", "deepseek-v4.1-flash");
        assert!(cost.is_some_and(|c| (c - 0.75).abs() < 1e-9), "book cost {cost:?}");
        store.shutdown().unwrap();
    }

    #[test]
    fn manual_overrides_survive_refresh() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        let mut overrides = HashMap::new();
        overrides.insert(
            "opencode-go/mystery-model".to_string(),
            json!({"contextWindow": 999_000, "supportsVision": true, "inputPerM": 9.0}),
        );
        let svc = service_with(store.clone(), vec![conn])
            .with_manual_overrides(overrides);
        svc.refresh_from_payload("opencode-go", GO_MODELS).unwrap();
        let rows = store.catalog_rows("opencode-go").unwrap();
        let mystery = rows.iter().find(|r| r.model == "mystery-model").unwrap();
        assert_eq!(mystery.context_window, Some(999_000));
        assert_eq!(mystery.supports_vision, Some(true));
        assert_eq!(mystery.input_per_m, Some(9.0));
        store.shutdown().unwrap();
    }

    #[test]
    fn go_payload_keeps_chat_and_real_embedding_models() {
        // Go /v1/models includes real embedding entries (embeddings api)
        // alongside chat models, plus decision entries outside the plan.
        // No-type fixture entries remain accepted (legacy shape).
        let conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        let payload = json!({"data": [
            {"id": "go-chat-1", "type": "chat"},
            {"id": "go-chat-2"},
            {"id": "jev-1.16", "type": "decision", "api": {"systemone": {"base_url": "https://x"}}},
            {"id": "text-embedding-3-small", "type": "embedding", "recommended_api": "embeddings"},
            {"id": "qwen3-embedding-8b", "type": "embedding", "recommended_api": "embeddings"},
            {"id": "gemini-embedding-2", "type": "embedding", "recommended_api": "embeddings"},
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        let models: Vec<&str> = rows.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(models, vec![
            "go-chat-1", "go-chat-2", "text-embedding-3-small", "qwen3-embedding-8b", "gemini-embedding-2"
        ], "chat and real embedding rows: {models:?}");
        for row in rows.iter().skip(2) {
            let caps: Value = serde_json::from_str(row.caps_extra_json.as_deref().unwrap()).unwrap();
            assert_eq!(caps["api"], json!("embeddings"), "{} api", row.model);
            assert_eq!(caps["apiSource"], json!("catalog"), "{} apiSource", row.model);
            assert!(!direct_row_ok(row), "{} must stay out of chat", row.model);
        }
    }

    #[test]
    fn go_capabilities_reasoning_effort_and_default_land_at_refresh() {
        let conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        let payload = json!({"data": [
            {"id": "kimi-k3.2-flash", "type": "chat", "capabilities": {
                "reasoning": {"effort": ["low", "high", "max"], "default": {"value": "high"}}
            }}
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        let row = &rows[0];
        let caps: Value = serde_json::from_str(row.caps_extra_json.as_deref().unwrap()).unwrap();
        assert_eq!(row.supports_effort_param, Some(true), "Go reasoning effort implies effort param");
        assert_eq!(row.supports_reasoning, Some(true), "Go reasoning effort implies reasoning");
        assert_eq!(caps["effortVariants"], json!(["low", "high", "max"]));
        assert_eq!(caps["defaultEffort"], json!("high"));
    }

    #[test]
    fn openrouter_embedding_entries_classified_from_modalities() {
        let conn = connection_defaults("openrouter", &ConnectionKind::OpenRouter);
        let payload = json!({"data": [
            {"id": "openai/text-embedding-3-small", "architecture": {
                "modality": "text->embedding", "output_modalities": ["embedding"]
            }},
            {"id": "org/e5-large", "output_modalities": ["embeddings"]},
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        assert_eq!(rows.len(), 2);
        for row in &rows {
            let caps: Value = serde_json::from_str(row.caps_extra_json.as_deref().unwrap()).unwrap();
            assert_eq!(caps["api"], json!("embeddings"), "{} api: {caps}", row.model);
            assert_eq!(caps["apiSource"], json!("catalog"), "{} apiSource", row.model);
        }
    }

    #[test]
    fn refresh_prunes_stale_rows_and_honors_empty_and_paginated() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        let svc = service_with(store.clone(), vec![conn]);
        svc.refresh_from_payload("opencode-go", r#"{"data":[{"id":"m1"},{"id":"m2"}]}"#).unwrap();
        assert_eq!(store.catalog_rows_for_conn("opencode-go").unwrap().len(), 2);
        // Non-empty complete listing prunes the removed row.
        svc.refresh_from_payload("opencode-go", r#"{"data":[{"id":"m1"}]}"#).unwrap();
        let rows = store.catalog_rows_for_conn("opencode-go").unwrap();
        assert_eq!(rows.len(), 1, "stale m2 pruned: {rows:?}");
        assert_eq!(rows[0].model, "m1");
        // Empty listing never prunes.
        svc.refresh_from_payload("opencode-go", r#"{"data":[]}"#).unwrap();
        assert_eq!(store.catalog_rows_for_conn("opencode-go").unwrap().len(), 1, "empty listing must not prune");
        // Paginated listing never prunes.
        svc.refresh_from_payload("opencode-go", r#"{"data":[{"id":"m3"}],"has_more":true}"#).unwrap();
        let models: Vec<String> = store.catalog_rows_for_conn("opencode-go").unwrap().iter().map(|r| r.model.clone()).collect();
        assert!(models.contains(&"m1".to_string()), "paginated listing must not prune m1: {models:?}");
        assert!(models.contains(&"m3".to_string()), "paginated row m3 stored: {models:?}");
        store.shutdown().unwrap();
    }

    #[test]
    fn refresh_prune_preserves_manual_override_rows() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        let mut overrides = HashMap::new();
        overrides.insert(
            "opencode-go/mystery-model".to_string(),
            json!({"contextWindow": 999_000, "supportsVision": true, "inputPerM": 9.0}),
        );
        let svc = service_with(store.clone(), vec![conn])
            .with_manual_overrides(overrides);
        svc.refresh_from_payload("opencode-go", r#"{"data":[{"id":"m1"},{"id":"m2"},{"id":"mystery-model"}]}"#).unwrap();
        assert_eq!(store.catalog_rows_for_conn("opencode-go").unwrap().len(), 3);
        // Fresh Go listing keeps only m1; the manual-overridden row must
        // survive the prune while the non-manual stale row is pruned.
        svc.refresh_from_payload("opencode-go", r#"{"data":[{"id":"m1"}]}"#).unwrap();
        let models: Vec<String> = store.catalog_rows_for_conn("opencode-go").unwrap().iter().map(|r| r.model.clone()).collect();
        assert!(models.contains(&"m1".to_string()), "fresh row kept: {models:?}");
        assert!(models.contains(&"mystery-model".to_string()), "manual override row must survive prune: {models:?}");
        assert!(!models.contains(&"m2".to_string()), "non-manual stale row pruned: {models:?}");
        store.shutdown().unwrap();
    }

    #[test]
    fn refresh_does_not_prune_for_non_go_connections() {
        // Pruning is Go-only: another provider's capped/partial listing
        // must not delete valid stored rows.
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("opencode-zen", &ConnectionKind::OpenCodeZen);
        let svc = service_with(store.clone(), vec![conn]);
        svc.refresh_from_payload("opencode-zen", r#"{"data":[{"id":"m1"},{"id":"m2"}]}"#).unwrap();
        assert_eq!(store.catalog_rows_for_conn("opencode-zen").unwrap().len(), 2);
        svc.refresh_from_payload("opencode-zen", r#"{"data":[{"id":"m1"}]}"#).unwrap();
        let models: Vec<String> = store.catalog_rows_for_conn("opencode-zen").unwrap().iter().map(|r| r.model.clone()).collect();
        assert!(models.contains(&"m2".to_string()), "non-Go refresh must not prune m2: {models:?}");
        store.shutdown().unwrap();
    }

    #[test]
    fn elevenlabs_array_payload_parses_model_id_and_excludes_chat() {
        // GET /v1/models on ElevenLabs returns a bare JSON ARRAY of
        // {model_id, ...} (openapi.json ModelResponseModel), TTS only.
        // Discovery must parse that shape, add unlisted scribe_v3
        // (transcription), and mark every row audio/ineligible so the
        // models never surface as chat candidates or direct picks.
        let conn = connection_defaults("elevenlabs", &ConnectionKind::ElevenLabs);
        let payload = json!([
            {"model_id": "eleven_multilingual_v2", "name": "Eleven Multilingual v2"},
            {"model_id": "eleven_monolingual_v1", "name": "Eleven Monolingual v1"}
        ]);
        let rows = parse_models_payload(&conn, &payload, 42);
        let models: Vec<&str> = rows.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(models, vec!["eleven_multilingual_v2", "eleven_monolingual_v1", "scribe_v3"]);
        for row in &rows {
            let caps: Value = serde_json::from_str(row.caps_extra_json.as_deref().unwrap()).unwrap();
            assert_eq!(caps["api"], json!("audio"), "audio-only api: {caps}");
            assert_eq!(caps["eligible"], json!(false), "never a chat candidate: {caps}");
            assert!(!direct_row_ok(row), "never a direct/chat listing row: {row:?}");
        }
    }

    #[test]
    fn supported_endpoint_api_picks_first_known_route() {
        // Entry order wins; unknown/non-string routes skipped;
        // underscore spellings canonicalise via is_*_api predicates.
        assert_eq!(
            supported_endpoint_api(&json!({"supported_endpoints": ["/v1/chat/completions", "/v1/messages"]})),
            Some("chat-completions".to_string())
        );
        assert_eq!(
            supported_endpoint_api(&json!({"supported_endpoints": ["/v1/messages", "/v1/chat/completions"]})),
            Some("messages".to_string())
        );
        assert_eq!(
            supported_endpoint_api(&json!({"supported_endpoints": ["chat_completions"]})),
            Some("chat-completions".to_string())
        );
        assert_eq!(
            supported_endpoint_api(&json!({"supported_endpoints": ["/v1/responses"]})),
            Some("responses".to_string())
        );
        // Slice A: /v1/embeddings is now a recognised route (embeddings
        // support); non-string entries still skipped.
        assert_eq!(
            supported_endpoint_api(&json!({"supported_endpoints": ["/v1/embeddings", 7]})),
            Some("embeddings".to_string())
        );
        assert_eq!(supported_endpoint_api(&json!({"supported_endpoints": ["/v1/unknown-route", 7]})), None);
        assert_eq!(supported_endpoint_api(&json!({"supported_endpoints": "/v1/chat/completions"})), None);
        assert_eq!(supported_endpoint_api(&json!({})), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn command_code_refresh_sends_bearer_and_maps_supported_endpoints() {
        // Command Code GET /models: OpenAI-shaped {data:[...]} with
        // per-model supported_endpoints. First known route becomes
        // the stored catalog api (catalog source, eligible); a model
        // without the field falls back to the connection default.
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [
                    {"id": "cc-chat", "supported_endpoints": ["/v1/embeddings", "/v1/chat/completions"]},
                    {"id": "cc-messages", "supported_endpoints": ["/v1/messages"]},
                    {"id": "cc-plain"}
                ]
            })))
            .mount(&mock)
            .await;
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let key_for: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> = Arc::new(|id: &str| {
            if id == "command-code" {
                Some("cc-test-key-1234".to_string())
            } else {
                None
            }
        });
        let mut conn = connection_defaults("command-code", &ConnectionKind::CommandCode);
        conn.base_url = mock.uri();
        conn.models_url = format!("{}/v1/models", mock.uri());
        let svc = CatalogService::new(store.clone(), vec![conn]).with_key_resolver(key_for);
        let n = svc.refresh_connection_models("command-code").await.unwrap();
        assert_eq!(n, 3, "all three models stored");
        let rows = store.catalog_rows_for_conn("command-code").unwrap();
        let caps_of = |model: &str| {
            let row = rows.iter().find(|r| r.model == model).unwrap_or_else(|| panic!("row for {model}"));
            serde_json::from_str::<Value>(row.caps_extra_json.as_deref().unwrap()).unwrap()
        };
        let chat = caps_of("cc-chat");
        // Slice A: entry order wins — /v1/embeddings is now recognised,
        // so cc-chat's first route maps to embeddings (was skipped →
        // chat-completions).
        assert_eq!(chat["api"], json!("embeddings"), "cc-chat: {chat}");
        assert_eq!(chat["apiSource"], json!("catalog"), "cc-chat: {chat}");
        assert_eq!(chat["eligible"], json!(true), "cc-chat: {chat}");
        let messages = caps_of("cc-messages");
        assert_eq!(messages["api"], json!("messages"), "cc-messages: {messages}");
        assert_eq!(messages["apiSource"], json!("catalog"), "cc-messages: {messages}");
        assert_eq!(messages["eligible"], json!(true), "cc-messages: {messages}");
        let plain = caps_of("cc-plain");
        assert_eq!(plain["api"], json!("chat-completions"), "cc-plain default: {plain}");
        assert_eq!(plain["apiSource"], json!("connection"), "cc-plain: {plain}");
        assert_eq!(plain["eligible"], json!(true), "cc-plain: {plain}");
        let reqs = mock.received_requests().await.unwrap();
        let req = reqs
            .iter()
            .find(|r| r.url.path() == "/v1/models")
            .expect("models request hit mock");
        assert_eq!(
            req.headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer cc-test-key-1234"),
            "must send Bearer auth"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn elevenlabs_refresh_sends_xi_api_key_and_parses_array() {
        // Discovery fetch: `xi-api-key` header (never Bearer), bare
        // array body accepted, scribe_v3 row stored alongside TTS rows.
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"[{"model_id":"eleven_multilingual_v2","name":"Eleven Multilingual v2"}]"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let key_for: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> = Arc::new(|id: &str| {
            if id == "elevenlabs" {
                Some("el-test-key-1234".to_string())
            } else {
                None
            }
        });
        let mut conn = connection_defaults("elevenlabs", &ConnectionKind::ElevenLabs);
        conn.base_url = mock.uri();
        conn.models_url = format!("{}/v1/models", mock.uri());
        let svc = CatalogService::new(store.clone(), vec![conn]).with_key_resolver(key_for);
        let n = svc.refresh_connection_models("elevenlabs").await.unwrap();
        assert_eq!(n, 2, "TTS row + scribe_v3");
        let rows = store.catalog_rows_for_conn("elevenlabs").unwrap();
        let models: Vec<&str> = rows.iter().map(|r| r.model.as_str()).collect();
        assert!(models.contains(&"eleven_multilingual_v2"), "{models:?}");
        assert!(models.contains(&"scribe_v3"), "{models:?}");
        let reqs = mock.received_requests().await.unwrap();
        let req = reqs
            .iter()
            .find(|r| r.url.path() == "/v1/models")
            .expect("models request sent");
        assert_eq!(
            req.headers.get("xi-api-key").and_then(|v| v.to_str().ok()),
            Some("el-test-key-1234"),
            "elevenlabs discovery must send xi-api-key"
        );
        assert!(
            req.headers.get("authorization").is_none(),
            "elevenlabs must never send Bearer"
        );
    }

    #[test]
    fn candidate_for_row_stamps_eligible_apiunknown_shareweight() {
        let now = 1_800_000_000_000i64;
        let fresh = now - 10_000;
        // Known native API + live allowance entry in caps -> uniform meta.
        let row = CatalogRow {
            conn: "opencode-go-a1".into(),
            model: "muse-ember-1.1".into(),
            dialect: Some("openai".into()),
            caps_extra_json: Some(json!({
                "api": "responses",
                "apiSource": "catalog",
                "apiUnknown": false,
                "eligible": true,
                "supportsOutputConfigEffort": true,
                "effortMap": {"max": "xhigh"},
                "plan": "go",
                "nowMs": now,
                "allowance": {
                    "fetchedAt": fresh,
                    "status": "ok",
                    "tightestRemaining": 0.4,
                    "remaining": {"5h": 0.9, "weekly": 0.4, "monthly": 0.85}
                }
            }).to_string()),
            ..Default::default()
        };
        let cand = candidate_for_row(&row);
        assert_eq!(cand.meta.get("eligible"), Some(&json!(true)), "{:?}", cand.meta);
        assert_eq!(cand.meta.get("apiUnknown"), Some(&json!(false)), "{:?}", cand.meta);
        assert_eq!(cand.meta.get("apiSource"), Some(&json!("catalog")), "{:?}", cand.meta);
        let sw = cand.meta.get("shareWeight").and_then(Value::as_f64).expect("shareWeight stamped");
        // Cross-check against go_share_weights lookup itself.
        let doc = json!({
            "loadBalanceProfile": "balanced",
            "providers": {"opencode-go-a1": {"plan": "go"}},
            "usage": {"opencode-go-a1": row.caps_extra_json.as_ref().and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap()["allowance"]}
        });
        let expected = crate::connections::go_share_weights(&doc, &row.model, None, now)["opencode-go-a1"];
        assert!((sw - expected).abs() < 1e-9 && (sw - 0.4).abs() < 1e-9, "sw={sw} expected={expected}");
        // Every pre-existing meta key preserved.
        assert_eq!(cand.meta.get("api"), Some(&json!("responses")));
        assert_eq!(cand.meta.get("supports_output_config_effort"), Some(&json!(true)));
        assert_eq!(cand.meta.get("supportsOutputConfigEffort"), Some(&json!(true)));
        assert_eq!(cand.meta.get("effortMap"), Some(&json!({"max": "xhigh"})));
        assert_eq!(cand.api.as_deref(), Some("responses"));
        assert!(crate::failover::candidate_eligible(&cand));

        // Explicit precomputed cross-provider shareWeight is passed through.
        let mut explicit_row = row.clone();
        explicit_row.caps_extra_json = Some(json!({
            "api": "chat-completions", "apiSource": "connection", "shareWeight": 0.37
        }).to_string());
        let ec = candidate_for_row(&explicit_row);
        assert_eq!(ec.meta.get("shareWeight").and_then(Value::as_f64), Some(0.37));
        assert_eq!(ec.meta.get("apiSource"), Some(&json!("connection")));
        assert_eq!(ec.meta.get("eligible"), Some(&json!(true)));
        assert_eq!(ec.meta.get("apiUnknown"), Some(&json!(false)));

        // Unknown native API row: meta flags make it ineligible to the walk.
        let unk = CatalogRow {
            conn: "opencode-go".into(),
            model: "mystery-model".into(),
            caps_extra_json: Some(json!({
                "api": Value::Null, "apiSource": "unknown", "apiUnknown": true, "eligible": false
            }).to_string()),
            ..Default::default()
        };
        let uc = candidate_for_row(&unk);
        assert_eq!(uc.meta.get("eligible"), Some(&json!(false)));
        assert_eq!(uc.meta.get("apiUnknown"), Some(&json!(true)));
        assert_eq!(uc.meta.get("apiSource"), Some(&json!("unknown")));
        assert!(!crate::failover::candidate_eligible(&uc));

        // Bare caps default safely: missing api -> apiUnknown=true, eligible=false, apiSource="unknown".
        let bare = candidate_for_row(&CatalogRow {
            conn: "custom-gw".into(), model: "m".into(), caps_extra_json: None, ..Default::default()
        });
        assert_eq!(bare.meta.get("eligible"), Some(&json!(false)));
        assert_eq!(bare.meta.get("apiUnknown"), Some(&json!(true)));
        assert_eq!(bare.meta.get("apiSource"), Some(&json!("unknown")));
    }

    #[test]
    fn served_counts_aggregates_by_connection() {
        use crate::store::DecisionRow;
        let row = |conn: Option<&str>, shadow: bool| DecisionRow {
            conn: conn.map(str::to_string),
            is_shadow: shadow,
            status: "ok".to_string(),
            ..Default::default()
        };
        let rows = vec![
            row(Some("opencode-go-a1"), false),
            row(Some("opencode-go-a1"), false),
            row(Some("opencode-go-a1"), false),
            row(Some("opencode-go-a2"), false),
            // Shadow hypothetical rows must NOT be counted as served on conn.
            row(Some("opencode-go-a2"), true),
            row(Some("opencode-go-a2"), true),
            row(None, false),
            row(Some(""), false),
        ];
        let counts = served_counts(&rows);
        assert_eq!(counts.get("opencode-go-a1").copied(), Some(3), "{counts:?}");
        assert_eq!(counts.get("opencode-go-a2").copied(), Some(1), "{counts:?}");
        assert_eq!(counts.len(), 2, "{counts:?}");
        assert!(served_counts(&[]).is_empty());
    }

    #[test]
    fn direct_ordered_refs_includes_share_group_only_sibling() {
        // Direct-pick verdict: a model that appears ONLY in a share group
        // (and no tier ladder) is still listed/served direct — the listing
        // collects tiers + shareGroups refs, and direct_ordered_refs
        // resolves every catalog connection serving the model under the
        // same direct_row_ok gates. The group-only sibling connection
        // must appear; a context-assumed sibling must not.
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false}).to_string();
        let mk = |conn: &str, model: &str, caps: &str| CatalogRow {
            conn: conn.to_string(),
            model: model.to_string(),
            caps_extra_json: Some(caps.to_string()),
            context_window: Some(200_000),
            ..Default::default()
        };
        store
            .upsert_catalog(vec![
                mk("con-a", "shared-m", &ok_caps),
                mk("con-b", "shared-m", &ok_caps),
                mk(
                    "con-c",
                    "shared-m",
                    &json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": true}).to_string(),
                ),
            ])
            .unwrap();
        let svc = service_with(
            store.clone(),
            ["con-a", "con-b", "con-c"]
                .into_iter()
                .map(|id| connection_defaults(id, &ConnectionKind::OpenAiCompat))
                .collect(),
        );
        // Config where con-b/shared-m occurs ONLY inside a share group.
        let config = json!({
            "duskrouter": {"connections": {
                "con-a": {"type": "openai-compat"},
                "con-b": {"type": "openai-compat"},
                "con-c": {"type": "openai-compat"}
            }},
            "auto": {
                "tiers": {"SIMPLE": ["con-a/shared-m"]},
                "shareGroups": {"SIMPLE": [["con-a/shared-m", "con-b/shared-m"]]}
            }
        });
        let refs = direct_ordered_refs(&svc, &config, "con-a", "shared-m");
        let conns: Vec<&str> = refs.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(conns.first(), Some(&"con-a"), "requested conn first: {refs:?}");
        assert!(conns.contains(&"con-b"), "share-group-only sibling con-b must be listed: {refs:?}");
        assert!(!conns.contains(&"con-c"), "context-assumed sibling con-c must stay excluded: {refs:?}");
        store.shutdown().unwrap();
    }

    /// Router fix (4): explicit direct pick of a non-Go connection
    /// (claude-bridge) must never be answered by a paid sibling on
    /// another provider unless the user's sharing settings put it
    /// there (explicit share group naming both refs).
    #[test]
    fn direct_ordered_refs_cross_provider_sibling_only_with_share_group() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let ok_caps = json!({"api": "messages", "apiUnknown": false, "eligible": true, "contextAssumed": false}).to_string();
        let mk = |conn: &str| CatalogRow {
            conn: conn.to_string(),
            model: "claude-haiku-5-5".to_string(),
            caps_extra_json: Some(ok_caps.clone()),
            context_window: Some(200_000),
            ..Default::default()
        };
        store.upsert_catalog(vec![mk("claude-bridge"), mk("opencode-go")]).unwrap();
        let svc = service_with(
            store.clone(),
            vec![
                connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge),
                connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo),
            ],
        );
        // No share group: the paid Go sibling must not appear.
        let plain = json!({
            "duskrouter": {"connections": {
                "claude-bridge": {"type": "claude-bridge"},
                "opencode-go": {"type": "opencode-go"}
            }},
            "auto": {"tiers": {"SIMPLE": ["claude-bridge/claude-haiku-5-5"]}}
        });
        let refs = direct_ordered_refs(&svc, &plain, "claude-bridge", "claude-haiku-5-5");
        let conns: Vec<&str> = refs.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(conns, vec!["claude-bridge"], "no share group: paid sibling must not answer a direct bridge pick: {conns:?}");
        // Explicit share group opts the sibling in.
        let grouped = json!({
            "duskrouter": {"connections": {
                "claude-bridge": {"type": "claude-bridge"},
                "opencode-go": {"type": "opencode-go"}
            }},
            "auto": {"tiers": {"SIMPLE": ["claude-bridge/claude-haiku-5-5"]},
                     "shareGroups": {"SIMPLE": [["claude-bridge/claude-haiku-5-5", "opencode-go/claude-haiku-5-5"]]}}
        });
        let refs = direct_ordered_refs(&svc, &grouped, "claude-bridge", "claude-haiku-5-5");
        let conns: Vec<&str> = refs.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(conns, vec!["claude-bridge", "opencode-go"], "share group opts the sibling in: {conns:?}");
        store.shutdown().unwrap();
    }

    /// Finding 2 (catalog layer): a poller refresh whose fetched caps
    /// lack `shareWeight` (and other keys only the second pass / GUI /
    /// manual overrides wrote) must not wipe them from the stored row.
    /// New fetch values win where present; stored keys the fetch does
    /// not provide survive.
    #[test]
    fn refresh_preserves_stored_caps_keys_not_provided_by_fetch() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = CatalogService::new(
            store.clone(),
            vec![connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo)],
        );
        // Seed a stored row carrying caps the next fetch won't provide.
        let mut seeded = CatalogRow {
            conn: "opencode-go".into(),
            model: "muse-ember-1.1".into(),
            caps_extra_json: Some(
                json!({
                    "api": "responses",
                    "apiSource": "catalog",
                    "apiUnknown": false,
                    "eligible": true,
                    "contextAssumed": false,
                    "shareWeight": 0.42,
                    "loadshed": true
                })
                .to_string(),
            ),
            ..Default::default()
        };
        seeded.context_window = Some(400_000);
        seeded.supports_reasoning = Some(true);
        store.upsert_catalog(vec![seeded]).unwrap();

        // Refresh from a payload whose parsed caps carry NO shareWeight.
        svc.refresh_from_payload("opencode-go", GO_MODELS).unwrap();

        let rows = store.catalog_rows("opencode-go").unwrap();
        let row = rows
            .iter()
            .find(|r| r.model == "muse-ember-1.1")
            .expect("refreshed row present");
        let caps: Value =
            serde_json::from_str(row.caps_extra_json.as_deref().unwrap_or("{}")).unwrap();
        assert_eq!(
            caps.get("shareWeight").and_then(Value::as_f64),
            Some(0.42),
            "stored shareWeight must survive a poller refresh that does not provide it: {caps}"
        );
        assert_eq!(
            caps.get("loadshed").and_then(Value::as_bool),
            Some(true),
            "stored caps keys beyond shareWeight must also survive: {caps}"
        );
        store.shutdown().unwrap();
    }

    /// Finding 1/2 (poller membership): connections with no model-list
    /// endpoint (`claude-bridge` -> `/healthz`) and non-chat discovery
    /// connections (`elevenlabs`) must never be polled — their 404/429
    /// would otherwise warn every cycle forever. `claude-token`
    /// HAS a `/v1/models` endpoint and stays polled.
    #[test]
    fn poll_connection_ids_exclude_no_models_endpoint_kinds() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = service_with(
            store.clone(),
            vec![
                connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge),
                connection_defaults("elevenlabs", &ConnectionKind::ElevenLabs),
                connection_defaults("claude-token-conn", &ConnectionKind::ClaudeToken),
                connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo),
                connection_defaults("custom-gw", &ConnectionKind::Custom),
            ],
        );
        let ids = svc.poll_connection_ids();
        assert!(!ids.contains(&"claude-bridge".to_string()), "no /models endpoint: {ids:?}");
        assert!(ids.contains(&"elevenlabs".to_string()), "elevenlabs audio catalogue is polled: {ids:?}");
        assert!(ids.contains(&"claude-token-conn".to_string()), "claude-token has /v1/models: {ids:?}");
        assert!(ids.contains(&"opencode-go".to_string()), "{ids:?}");
        assert!(ids.contains(&"custom-gw".to_string()),
        "custom stays polled: {ids:?}");
    store.shutdown().unwrap();
}

    #[test]
    fn poll_connection_ids_exclude_sidecar_healthz_models_url() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut sidecar = connection_defaults("claude-sidecar", &ConnectionKind::Anthropic);
        sidecar.base_url = "http://127.0.0.1:4319".to_string();
        sidecar.models_url = "http://127.0.0.1:4319/healthz".to_string();
        let svc = service_with(
            store.clone(),
            vec![sidecar, connection_defaults("anthropic", &ConnectionKind::Anthropic)],
        );
        let ids = svc.poll_connection_ids();
        assert!(!ids.contains(&"claude-sidecar".to_string()), "sidecar /healthz is not /models: {ids:?}");
        assert!(ids.contains(&"anthropic".to_string()), "regular anthropic /v1/models is polled: {ids:?}");
        store.shutdown().unwrap();
    }

/// Bridge catalog seeding (deploy blocker 2): the harness has no
/// `/v1/models` route, so `claude-bridge/*` rows must be seeded
/// locally or Claude vanishes from Models/picker/Savings.
#[test]
fn bridge_catalog_rows_seeded_with_prices_context_and_efforts() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let svc = service_with(
        store.clone(),
        vec![connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge)],
    );
    let seeded = svc.seed_harness_catalog();
    assert_eq!(seeded, 3, "seeded bridge rows: {seeded}");
    let rows = store.catalog_rows_for_conn("claude-bridge").unwrap();
    let by_model: std::collections::BTreeMap<&str, &CatalogRow> =
        rows.iter().map(|r| (r.model.as_str(), r)).collect();
    for model in ["claude-haiku-5-5", "claude-sonnet-5-6", "claude-opus-5-6"] {
        let row = by_model.get(model).unwrap_or_else(|| panic!("seeded row missing: {model}"));
        assert_eq!(row.context_window, Some(1_000_000), "{model} context");
        assert_eq!(row.max_output_tokens, Some(128_000), "{model} max output");
        assert_eq!(row.dialect.as_deref(), Some("anthropic"), "{model} dialect");
        assert_eq!(row.supports_tools, Some(true), "{model} tools");
        assert_eq!(row.supports_effort_param, Some(true), "{model} effort param");
        assert_eq!(row.cached_input_per_m, None, "{model} cached price (none stored; fill supplies)");
        assert!(row.input_per_m.is_some_and(|v| v > 0.0), "{model} input price: {:?}", row.input_per_m);
        assert!(row.output_per_m.is_some_and(|v| v > 0.0), "{model} output price: {:?}", row.output_per_m);
        let caps: Value = serde_json::from_str(row.caps_extra_json.as_deref().unwrap_or("{}")).unwrap();
        assert_eq!(caps.get("api").and_then(Value::as_str), Some("messages"), "{model} api: {caps}");
        let efforts: Vec<&str> = caps
            .get("effortVariants")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        assert!(!efforts.is_empty(), "{model} effort variants: {caps}");
    }
    let haiku = by_model["claude-haiku-5-5"];
    assert_eq!(haiku.input_per_m, Some(0.10), "haiku input price");
    assert_eq!(haiku.output_per_m, Some(0.50), "haiku output price");
    let sonnet = by_model["claude-sonnet-5-6"];
    assert_eq!(sonnet.input_per_m, Some(2.0), "sonnet input price");
    assert_eq!(sonnet.output_per_m, Some(10.0), "sonnet output price");
    let opus = by_model["claude-opus-5-6"];
    assert_eq!(opus.input_per_m, Some(4.0), "opus input price");
    assert_eq!(opus.output_per_m, Some(20.0), "opus output price");
    assert_eq!(opus.cached_input_per_m, None, "opus cached price (none stored; fill supplies)");
    let opus_caps: Value =
        serde_json::from_str(opus.caps_extra_json.as_deref().unwrap_or("{}")).unwrap();
    let efforts: Vec<String> = opus_caps["effortVariants"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    for v in ["low", "medium", "high", "xhigh", "max"] {
        assert!(efforts.iter().any(|e| e == v), "opus effort {v}: {efforts:?}");
    }
    // Idempotent: a second seed keeps exactly the same three rows.
    assert_eq!(svc.seed_harness_catalog(), 0, "second seed must be a no-op");
    assert_eq!(store.catalog_rows_for_conn("claude-bridge").unwrap().len(), 3);

    // Re-seed: an earlier build's invented row (marked fallback with a
    // cached price stored — observed rows had none) is re-seeded to
    // the observed fallbacks.
    let legacy_caps = json!({
        "api": "messages", "apiSource": "connection", "apiUnknown": false,
        "eligible": true, "contextAssumed": false,
        "priceFallback": true, "limitFallback": true,
        "effortVariants": ["low", "medium", "high", "xhigh", "max"]
    })
    .to_string();
    store
        .upsert_catalog_row(CatalogRow {
            conn: "claude-bridge".to_string(),
            model: "claude-opus-5-6".to_string(),
            context_window: Some(200_000),
            input_per_m: Some(15.0),
            output_per_m: Some(75.0),
            cached_input_per_m: Some(1.5),
            dialect: Some("messages".to_string()),
            caps_extra_json: Some(legacy_caps),
            ..Default::default()
        })
        .unwrap();
    let re = svc.seed_harness_catalog();
    assert_eq!(re, 1, "legacy row must be re-seeded: {re}");
    let row2 = store
        .catalog_rows_for_conn("claude-bridge")
        .unwrap()
        .into_iter()
        .find(|r| r.model == "claude-opus-5-6")
        .expect("re-seeded opus row");
    assert_eq!(row2.input_per_m, Some(4.0), "re-seeded opus input price");
    assert_eq!(row2.output_per_m, Some(20.0), "re-seeded opus output price");
    store.shutdown().unwrap();
}

/// Fill supersession (bridge path, same second pass the headless rows
/// used): fetched models.dev prices/limits replace the marked
/// fallbacks; markers are cleared so later fills never overwrite
/// fetched data. Unfetched seeded rows keep their fallbacks.
#[tokio::test]
async fn bridge_fill_supersedes_marked_fallbacks() {
    let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = TempDir::new().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let svc = service_with(
        store.clone(),
        vec![connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge)],
    );
    assert_eq!(svc.seed_harness_catalog(), 3);
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api.json"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"anthropic":{"models":{
                "claude-opus-5-6":{"cost":{"input":9.0,"output":45.0,"cache_read":0.5},"limit":{"context":700000,"output":64000},"tool_call":true,"reasoning":true,"modalities":{"input":["text","image"]}}
            }}}"#,
            "application/json",
        ))
        .mount(&mock)
        .await;
    set_models_dev_url_override(Some(format!("{}/api.json", mock.uri())));
    let conn = connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge);
    if let Some(h) = svc.spawn_models_dev_second_pass(conn) {
        let _ = h.await;
    }
    set_models_dev_url_override(None);
    let rows = store.catalog_rows_for_conn("claude-bridge").unwrap();
    let opus = rows.iter().find(|r| r.model == "claude-opus-5-6").expect("opus row");
    assert_eq!(opus.input_per_m, Some(9.0), "fetched input supersedes fallback");
    assert_eq!(opus.output_per_m, Some(45.0), "fetched output supersedes fallback");
    assert_eq!(opus.cached_input_per_m, Some(0.5), "fetched cached fills the blank");
    assert_eq!(opus.context_window, Some(700_000), "fetched context supersedes limit fallback");
    assert_eq!(opus.max_output_tokens, Some(64_000), "fetched max output supersedes");
    assert!(!fallback_marked(opus, PRICE_FALLBACK_MARKER), "price marker cleared");
    assert!(!fallback_marked(opus, LIMIT_FALLBACK_MARKER), "limit marker cleared");
    // The other seeded rows have no fetched entry: fallbacks stay.
    let haiku = rows.iter().find(|r| r.model == "claude-haiku-5-5").expect("haiku row");
    assert_eq!(haiku.input_per_m, Some(0.10), "unfetched fallback stays: {:?}", haiku.input_per_m);
    store.shutdown().unwrap();
    }

    /// Partial fill: an entry with no cost/limit must keep both
    /// fallback markers so a later full entry can still supersede.
    #[tokio::test]
    async fn bridge_partial_fill_keeps_fallback_markers() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = service_with(
            store.clone(),
            vec![connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge)],
        );
        assert_eq!(svc.seed_harness_catalog(), 3);
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"anthropic":{"models":{"claude-opus-5-6":{"tool_call":true,"reasoning":true}}}}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        set_models_dev_url_override(Some(format!("{}/api.json", mock.uri())));
        let conn = connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge);
        let Some(h) = svc.spawn_models_dev_second_pass(conn) else { panic!("fill spawned") };
        h.await;
        set_models_dev_url_override(None);
        let rows = store.catalog_rows_for_conn("claude-bridge").unwrap();
        let opus = rows.iter().find(|r| r.model == "claude-opus-5-6").expect("opus row");
        let caps: Value = serde_json::from_str(opus.caps_extra_json.as_deref().unwrap_or("{}")).unwrap();
        assert_eq!(opus.input_per_m, Some(4.0), "partial fill keeps fallback price: {:?}", opus.input_per_m);
        assert_eq!(opus.output_per_m, Some(20.0), "partial fill keeps fallback price: {:?}", opus.output_per_m);
        assert_eq!(opus.max_output_tokens, Some(128_000), "partial fill keeps fallback limit: {:?}", opus.max_output_tokens);
        assert_eq!(caps.get(PRICE_FALLBACK_MARKER).and_then(Value::as_bool), Some(true), "price marker survives partial fill: {caps}");
        assert_eq!(caps.get(LIMIT_FALLBACK_MARKER).and_then(Value::as_bool), Some(true), "limit marker survives partial fill: {caps}");
        store.shutdown().unwrap();
    }

    /// Later full fill: after a partial entry kept the markers, a
    /// full entry supersedes prices, limits and context.
    #[tokio::test]
    async fn bridge_later_full_fill_supersedes_after_partial() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = service_with(
            store.clone(),
            vec![connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge)],
        );
        assert_eq!(svc.seed_harness_catalog(), 3);
        let partial = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"anthropic":{"models":{"claude-opus-5-6":{"tool_call":true}}}}"#,
                "application/json",
            ))
            .mount(&partial)
            .await;
        set_models_dev_url_override(Some(format!("{}/api.json", partial.uri())));
        let conn = connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge);
        svc.spawn_models_dev_second_pass(conn.clone()).expect("partial fill spawned").await;
        let full = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"anthropic":{"models":{"claude-opus-5-6":{"cost":{"input":9.0,"output":45.0,"cache_read":0.5},"limit":{"context":700000,"output":64000},"tool_call":true,"reasoning":true}}}}"#,
                "application/json",
            ))
            .mount(&full)
            .await;
        set_models_dev_url_override(Some(format!("{}/api.json", full.uri())));
        svc.spawn_models_dev_second_pass(conn).expect("full fill spawned").await;
        set_models_dev_url_override(None);
        let rows = store.catalog_rows_for_conn("claude-bridge").unwrap();
        let opus = rows.iter().find(|r| r.model == "claude-opus-5-6").expect("opus row");
        let caps: Value = serde_json::from_str(opus.caps_extra_json.as_deref().unwrap_or("{}")).unwrap();
        assert_eq!(opus.input_per_m, Some(9.0), "later full fill supersedes input: {:?}", opus.input_per_m);
        assert_eq!(opus.output_per_m, Some(45.0), "later full fill supersedes output: {:?}", opus.output_per_m);
        assert_eq!(opus.cached_input_per_m, Some(0.5), "later full fill supersedes cache: {:?}", opus.cached_input_per_m);
        assert_eq!(opus.context_window, Some(700_000), "later full fill supersedes context: {:?}", opus.context_window);
        assert_eq!(opus.max_output_tokens, Some(64_000), "later full fill supersedes max output: {:?}", opus.max_output_tokens);
        assert_eq!(caps.get(PRICE_FALLBACK_MARKER).and_then(Value::as_bool), None, "full fill clears price marker: {caps}");
        assert_eq!(caps.get(LIMIT_FALLBACK_MARKER).and_then(Value::as_bool), None, "full fill clears limit marker: {caps}");
        store.shutdown().unwrap();
    }

    /// Manual override kept: a hand-set legacy-shaped row with a
    /// `manual_overrides` entry must not be cleared by re-seed.
    #[test]
    fn bridge_manual_override_row_survives_legacy_reseed() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut overrides = HashMap::new();
        overrides.insert(
            "claude-bridge/claude-opus-5-6".to_string(),
            json!({"inputPerM": 7.0, "outputPerM": 35.0}),
        );
        let svc = service_with(
            store.clone(),
            vec![connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge)],
        )
        .with_manual_overrides(overrides);
        let legacy_caps = json!({
            "api": "messages", "apiSource": "connection", "apiUnknown": false,
            "eligible": true, "contextAssumed": false,
            "priceFallback": true, "limitFallback": true,
            "effortVariants": ["low", "medium", "high", "xhigh", "max"]
        })
        .to_string();
        store
            .upsert_catalog_row(CatalogRow {
                conn: "claude-bridge".to_string(),
                model: "claude-opus-5-6".to_string(),
                context_window: Some(200_000),
                input_per_m: Some(7.0),
                output_per_m: Some(35.0),
                cached_input_per_m: Some(0.7),
                dialect: Some("messages".to_string()),
                caps_extra_json: Some(legacy_caps),
                ..Default::default()
            })
            .unwrap();
        let seeded = svc.seed_harness_catalog();
        assert_eq!(seeded, 2, "manual row kept, other two seeded: {seeded}");
        let row = store
            .catalog_rows_for_conn("claude-bridge")
            .unwrap()
            .into_iter()
            .find(|r| r.model == "claude-opus-5-6")
            .expect("manual opus row kept");
        assert_eq!(row.input_per_m, Some(7.0), "manual input kept: {:?}", row.input_per_m);
        assert_eq!(row.output_per_m, Some(35.0), "manual output kept: {:?}", row.output_per_m);
        assert_eq!(row.cached_input_per_m, Some(0.7), "manual cached price kept: {:?}", row.cached_input_per_m);
        assert_eq!(row.context_window, Some(200_000), "manual context kept: {:?}", row.context_window);
        store.shutdown().unwrap();
    }

    /// Finding 4 (direct picks, share OFF): with `shareGoAccounts:
    /// false` a direct pick must stay on its own account — the sibling
    /// Go account serving the same model must NOT be appended.
    #[test]
    fn direct_ordered_refs_share_off_stays_on_own_account() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false}).to_string();
        let mk = |conn: &str| CatalogRow {
            conn: conn.to_string(),
            model: "shared-m".to_string(),
            caps_extra_json: Some(ok_caps.clone()),
            context_window: Some(200_000),
            ..Default::default()
        };
        store.upsert_catalog(vec![mk("opencode-go"), mk("opencode")]).unwrap();
        let svc = service_with(
            store.clone(),
            vec![
                connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo),
                connection_defaults("opencode", &ConnectionKind::OpenCodeGo),
            ],
        );
        let config = json!({
            "duskrouter": {
                "shareGoAccounts": false,
                "connections": {
                    "opencode-go": {"type": "opencode-go"},
                    "opencode": {"type": "opencode-go"}
                }
            }
        });
        let refs = direct_ordered_refs(&svc, &config, "opencode", "shared-m");
        let conns: Vec<&str> = refs.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(
            conns,
            vec!["opencode"],
            "share OFF: direct pick must stay on its own account: {refs:?}"
        );
        store.shutdown().unwrap();
    }

    /// Finding 4 (direct picks, share ON): with `shareGoAccounts:
    /// true` the requested account leads; the heavier-`shareWeight`
    /// sibling follows as fallback.
    #[test]
    fn direct_ordered_refs_share_on_requested_leads_weighted_sibling_follows() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mk = |conn: &str, weight: f64| CatalogRow {
            conn: conn.to_string(),
            model: "shared-m".to_string(),
            caps_extra_json: Some(
                json!({
                    "api": "chat-completions",
                    "apiUnknown": false,
                    "eligible": true,
                    "contextAssumed": false,
                    "shareWeight": weight
                })
                .to_string(),
            ),
            context_window: Some(200_000),
            ..Default::default()
        };
        store.upsert_catalog(vec![mk("opencode", 0.1), mk("opencode-go", 0.9)]).unwrap();
        let svc = service_with(
            store.clone(),
            vec![
                connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo),
                connection_defaults("opencode", &ConnectionKind::OpenCodeGo),
            ],
        );
        let config = json!({
            "duskrouter": {
                "shareGoAccounts": true,
                "connections": {
                    "opencode-go": {"type": "opencode-go"},
                    "opencode": {"type": "opencode-go"}
                }
            }
        });
        let refs = direct_ordered_refs(&svc, &config, "opencode", "shared-m");
        let conns: Vec<&str> = refs.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(
            conns,
            vec!["opencode", "opencode-go"],
            "share ON: requested conn must lead, weighted sibling follows: {refs:?}"
        );
        store.shutdown().unwrap();
    }

    #[test]
    fn direct_row_predicates_exclude_assumed_unknown_and_opencode_only() {
        let base = CatalogRow {
            conn: "con".into(),
            model: "m".into(),
            context_window: Some(200_000),
            max_output_tokens: Some(8192),
            caps_extra_json: Some(
                json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false})
                    .to_string(),
            ),
            ..Default::default()
        };
        assert!(direct_row_ok(&base));
        let mut assumed = base.clone();
        assumed.caps_extra_json = Some(
            json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": true}).to_string(),
        );
        assert!(!direct_row_ok(&assumed), "assumed-context row must be excluded");
        let mut unknown = base.clone();
        unknown.caps_extra_json = Some(
            json!({"api": null, "apiUnknown": true, "eligible": false, "contextAssumed": false}).to_string(),
        );
        assert!(!direct_row_ok(&unknown), "apiUnknown row must be excluded");
        let mut oc_only = base.clone();
        oc_only.opencode_only = true;
        assert!(!direct_row_ok(&oc_only), "opencode_only row must be excluded");
    }

    fn claude_usage_conn(mock_uri: &str) -> ConnectionConfig {
        let mut conn = connection_defaults("claude-max", &ConnectionKind::ClaudeToken);
        conn.base_url = mock_uri.trim_end_matches('/').to_string();
        conn.models_url = format!("{}/v1/models", conn.base_url);
        conn.meter_url = Some(format!("{}/api/oauth/usage", conn.base_url));
        conn.meter_fallback_url = None;
        conn
    }

    fn auth_of(req: &wiremock::Request) -> String {
        req.headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn removed_connection_rows_never_become_candidates_and_are_pruned() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false}).to_string();
        let mk = |conn: &str| CatalogRow {
            conn: conn.to_string(),
            model: "shared-m".to_string(),
            caps_extra_json: Some(ok_caps.clone()),
            context_window: Some(200_000),
            ..Default::default()
        };
        store.upsert_catalog(vec![mk("live-conn"), mk("dead-conn")]).unwrap();
        let svc = service_with(store.clone(), vec![connection_defaults("live-conn", &ConnectionKind::OpenAiCompat)]);
        assert!(svc.candidate("live-conn", "shared-m").is_some());
        assert!(svc.candidate("dead-conn", "shared-m").is_none(), "removed conn must not resurrect");
        let config = json!({"duskrouter": {"connections": {"live-conn": {"type": "openai-compat"}}}});
        let refs = direct_ordered_refs(&svc, &config, "live-conn", "shared-m");
        assert_eq!(refs.iter().map(|(c, _)| c.as_str()).collect::<Vec<_>>(), vec!["live-conn"], "direct refs exclude removed: {refs:?}");
        svc.prune_removed_catalog();
        assert!(store.catalog_rows("dead-conn").unwrap().is_empty(), "stale rows deleted");
        assert_eq!(store.catalog_rows("live-conn").unwrap().len(), 1);
        store.shutdown().unwrap();
    }

    #[test]
    fn prune_and_set_connections_never_wipe_catalog_on_empty_live_set() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let ok_caps = json!({"api": "chat-completions", "apiUnknown": false, "eligible": true, "contextAssumed": false}).to_string();
        let mk = |conn: &str| CatalogRow {
            conn: conn.to_string(),
            model: "shared-m".to_string(),
            caps_extra_json: Some(ok_caps.clone()),
            context_window: Some(200_000),
            ..Default::default()
        };
        store.upsert_catalog(vec![mk("live-conn"), mk("dead-conn")]).unwrap();

        // Empty live set (corrupt config / build failure at restart):
        // startup prune must delete nothing.
        let empty_svc = service_with(store.clone(), vec![]);
        assert!(!empty_svc.has_connections(), "precondition: empty live set");
        empty_svc.prune_removed_catalog();
        assert_eq!(
            store.catalog_rows("live-conn").unwrap().len(),
            1,
            "empty live set must not wipe live-conn catalog"
        );
        assert_eq!(
            store.catalog_rows("dead-conn").unwrap().len(),
            1,
            "empty live set must not wipe dead-conn catalog"
        );

        // Replacing the whole set with empty (partial rebuild) must
        // likewise keep stored rows until a later confirmed change.
        let svc = service_with(
            store.clone(),
            vec![connection_defaults("live-conn", &ConnectionKind::OpenAiCompat)],
        );
        svc.set_connections(vec![]);
        assert!(
            !svc.has_connections(),
            "live set is empty after empty replacement"
        );
        assert_eq!(
            store.catalog_rows("live-conn").unwrap().len(),
            1,
            "empty replacement must not delete catalog rows"
        );
        store.shutdown().unwrap();
    }

    #[test]
    fn set_connections_to_bridge_seeds_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let svc = service_with(store.clone(), vec![]);
        svc.set_connections(vec![connection_defaults(
            "claude-bridge",
            &ConnectionKind::ClaudeBridge,
        )]);
        assert!(
            svc.candidate("claude-bridge", "claude-haiku-5-5").is_some(),
            "adding a bridge connection must seed its catalog rows"
        );
        store.shutdown().unwrap();
    }

    /// Gemini-antigravity harness serves no `/models` and no
    /// `/model/info`: its catalog rows must come from seeding
    /// (mirroring `claude-bridge`), and a prices refresh must
    /// resolve without any `/model/info` request.
    #[tokio::test]
    async fn gemini_antigravity_catalog_rows_seeded_without_model_info() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut gemini =
            connection_defaults("gemini-antigravity", &ConnectionKind::GeminiAntigravity);
        // Unmounted mock: any stray HTTP hit (e.g. `/model/info`)
        // is recorded and 404s — proves refresh needs no upstream.
        let mock = MockServer::start().await;
        gemini.base_url = mock.uri();
        let svc = service_with(store.clone(), vec![]);
        svc.set_connections(vec![gemini]);
        let rows = store.catalog_rows_for_conn("gemini-antigravity").unwrap();
        let models: Vec<&str> = rows.iter().map(|r| r.model.as_str()).collect();
        for m in [
            "gemini-antigravity-pro",
            "gemini-antigravity-flash",
            "gemini-antigravity-flash-lite",
            "gemini-antigravity-pro-low",
        ] {
            assert!(models.contains(&m), "missing seeded row {m}: {models:?}");
        }
        assert_eq!(rows.len(), 4, "exactly the four harness models: {models:?}");
        for r in &rows {
            let caps: Value =
                serde_json::from_str(r.caps_extra_json.as_deref().unwrap_or("{}")).unwrap();
            assert_eq!(
                caps.get("apiSource").and_then(Value::as_str),
                Some("connection"),
                "{} must be routable like bridge rows",
                r.model
            );
            assert_eq!(
                caps.get("eligible").and_then(Value::as_bool),
                Some(true),
                "{} must be eligible",
                r.model
            );
            assert_eq!(
                caps.get("api").and_then(Value::as_str),
                Some("chat-completions"),
                "{} must be the chat-completions dialect the harness speaks",
                r.model
            );
            assert_eq!(
                caps.get(PRICE_FALLBACK_MARKER).and_then(Value::as_bool),
                Some(true),
                "{} price is an unverified fallback (no alias->Google-model mapping is documented, so models.dev cannot match these ids)",
                r.model
            );
            assert_eq!(
                caps.get(LIMIT_FALLBACK_MARKER).and_then(Value::as_bool),
                Some(true),
                "{} limits are an unverified fallback",
                r.model
            );
            assert_eq!(
                caps.get("contextAssumed").and_then(Value::as_bool),
                Some(true),
                "{} context is a seeded fallback and must stay flagged assumed",
                r.model
            );
            let cand = svc
                .candidate("gemini-antigravity", &r.model)
                .unwrap_or_else(|| panic!("{} must produce a candidate", r.model));
            assert_eq!(
                cand.native_dialect(),
                crate::upstream::Dialect::OpenAiChat,
                "{} candidate must be OpenAiChat",
                r.model
            );
            assert_eq!(
                cand.api.as_deref(),
                Some("chat-completions"),
                "{} candidate api must be chat-completions",
                r.model
            );
        }
        // Idempotent re-seed (existing rows kept).
        assert_eq!(svc.seed_harness_catalog(), 0, "second seed must be a no-op");
        // Never polled: models_url is /healthz, no /models endpoint.
        assert!(
            !svc.poll_connection_ids().contains(&"gemini-antigravity".to_string()),
            "gemini-antigravity has no /models endpoint and must not be polled"
        );
        // Prices refresh: seeded fallbacks stand; no /model/info hit.
        assert_eq!(
            svc.refresh_connection_prices("gemini-antigravity").await.unwrap(),
            0,
            "gemini-antigravity prices must not fetch /model/info"
        );
        let hits = mock.received_requests().await.unwrap_or_default();
        assert!(
            hits.iter().all(|r| !r.url.path().contains("model/info")),
            "no /model/info request may be made: {:?}",
            hits.iter().map(|r| r.url.path().to_string()).collect::<Vec<_>>()
        );
        store.shutdown().unwrap();
    }

    const CLAUDE_USAGE_BODY: &str = r#"{"five_hour":{"utilization":10.0,"resets_at":"2099-12-24T10:00:00Z"},"seven_day":{"utilization":46.0,"resets_at":"2099-12-29T00:00:00Z"},"seven_day_sonnet":{"utilization":70.0,"resets_at":"2099-12-29T00:00:00Z"}}"#;

    #[tokio::test]
    async fn claude_token_meter_uses_usage_key_never_chat_key() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(CLAUDE_USAGE_BODY, "application/json"),
            )
            .mount(&mock)
            .await;
        let keys: HashMap<String, String> = HashMap::from([
            ("claude-max".to_string(), "chat-secret-key".to_string()),
            ("claude-max__usage".to_string(), "usage-secret-key".to_string()),
        ]);
        let svc = service_with(store.clone(), vec![claude_usage_conn(&mock.uri())])
            .with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
        assert_eq!(svc.refresh_allowance("claude-max").await.unwrap(), 3);
        let reqs = mock.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            auth_of(&reqs[0]),
            "Bearer usage-secret-key",
            "meter must carry the usage token, never the chat key: {reqs:?}"
        );
        assert!(
            reqs[0].headers.get("anthropic-beta").is_none(),
            "meter fetch must send no anthropic-beta header"
        );
        // sonnet 70% used (0.30 left) is the tightest window.
        let entry = store.allowance_entry("claude-max").unwrap();
        assert_eq!(entry["remaining"]["5h"], json!(0.9));
        assert_eq!(entry["remaining"]["weekly"], json!(0.54));
        assert_eq!(entry["tightestRemaining"], json!(0.3));
        assert_eq!(entry["tightestWindow"], json!("weekly-sonnet"));
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn claude_token_models_fetch_never_uses_usage_key() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"data":[{"id":"claude-opus-4-5-20251101","type":"model","display_name":"Claude Opus 4.5"}]}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let keys: HashMap<String, String> = HashMap::from([
            ("claude-max".to_string(), "chat-secret-key".to_string()),
            ("claude-max__usage".to_string(), "usage-secret-key".to_string()),
        ]);
        let svc = service_with(store.clone(), vec![claude_usage_conn(&mock.uri())])
            .with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
        assert_eq!(svc.refresh_connection_models("claude-max").await.unwrap(), 1);
        let reqs = mock.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            auth_of(&reqs[0]),
            "Bearer chat-secret-key",
            "catalog fetch must carry the chat key, never the usage token"
        );
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn claude_token_models_fetch_sends_anthropic_version_header() {
let dir = TempDir::new().unwrap();
let store = Arc::new(Store::open(dir.path()).unwrap());
let mock = MockServer::start().await;
Mock::given(method("GET"))
.and(path("/v1/models"))

.respond_with(ResponseTemplate::new(200).set_body_raw(
r#"{"data":[{"id":"claude-opus-4-5-20251101","type":"model","display_name":"Claude Opus 4.5"}]}"#,
"application/json",
))
.mount(&mock)
.await;
let keys: HashMap<String, String> = HashMap::from([
("claude-max".to_string(), "chat-secret-key".to_string()),
("claude-max__usage".to_string(), "usage-secret-key".to_string()),
]);
let svc = service_with(store.clone(), vec![claude_usage_conn(&mock.uri())])
.with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
assert_eq!(svc.refresh_connection_models("claude-max").await.unwrap(), 1);
let reqs = mock.received_requests().await.unwrap();
assert_eq!(reqs.len(), 1);
assert_eq!(
reqs[0].headers.get("anthropic-version").and_then(|v| v.to_str().ok()),
Some("2023-06-01"),
"claude-token catalog fetch must send anthropic-version (live Anthropic 400s without it)"
);
assert!(
reqs[0].headers.get("anthropic-beta").is_none(),
"catalog fetch must never send anthropic-beta"
);
store.shutdown().unwrap();
}

#[tokio::test]
async fn anthropic_models_fetch_sends_anthropic_version_header() {
let dir = TempDir::new().unwrap();
let store = Arc::new(Store::open(dir.path()).unwrap());
let mock = MockServer::start().await;
Mock::given(method("GET"))
.and(path("/v1/models"))
.respond_with(ResponseTemplate::new(200).set_body_raw(
r#"{"data":[{"id":"claude-sonnet-4-5-20250929","type":"model","display_name":"Claude Sonnet 4.5"}]}"#,
"application/json",
))
.mount(&mock)
.await;
let mut conn = connection_defaults("anthropic-direct", &ConnectionKind::Anthropic);
conn.base_url = mock.uri();
conn.models_url = format!("{}/v1/models", mock.uri());
let keys: HashMap<String, String> =
HashMap::from([("anthropic-direct".to_string(), "api-secret-key".to_string())]);
let svc = service_with(store.clone(), vec![conn])
.with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
assert_eq!(svc.refresh_connection_models("anthropic-direct").await.unwrap(), 1);
let reqs = mock.received_requests().await.unwrap();
assert_eq!(reqs.len(), 1);
assert_eq!(
reqs[0].headers.get("anthropic-version").and_then(|v| v.to_str().ok()),
Some("2023-06-01"),
"anthropic catalog fetch must send anthropic-version"
);
assert_eq!(
reqs[0].headers.get("x-api-key").and_then(|v| v.to_str().ok()),
Some("api-secret-key"),
"anthropic catalog fetch carries x-api-key"
);
store.shutdown().unwrap();
}

#[tokio::test]
async fn non_anthropic_models_fetch_omits_anthropic_version_header() {
let dir = TempDir::new().unwrap();
let store = Arc::new(Store::open(dir.path()).unwrap());
let mock = MockServer::start().await;
Mock::given(method("GET"))
.and(path("/v1/models"))
.respond_with(ResponseTemplate::new(200).set_body_raw(GO_MODELS, "application/json"))
.mount(&mock)
.await;
let mut conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
conn.base_url = format!("{}/v1", mock.uri().trim_end_matches('/'));
conn.models_url = format!("{}/v1/models", mock.uri());
let keys: HashMap<String, String> =
HashMap::from([("opencode-go".to_string(), "go-secret-key".to_string())]);
let svc = service_with(store.clone(), vec![conn])
.with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
assert_eq!(svc.refresh_connection_models("opencode-go").await.unwrap(), 2);
let reqs = mock.received_requests().await.unwrap();
assert_eq!(reqs.len(), 1);
assert!(
reqs[0].headers.get("anthropic-version").is_none(),
"non-Anthropic catalog fetch must not send anthropic-version"
);
assert!(
reqs[0].headers.get("anthropic-beta").is_none(),
"non-Anthropic catalog fetch must not send anthropic-beta"
);
store.shutdown().unwrap();
}

#[tokio::test]
async fn healthz_refresh_sends_no_auth_or_anthropic_version() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/healthz"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"models":[{"id":"sidecar-model"}]}"#,
            "application/json",
        ))
        .mount(&mock)
        .await;
    let mut conn = connection_defaults("anthropic-direct", &ConnectionKind::Anthropic);
    conn.base_url = mock.uri();
    conn.models_url = format!("{}/healthz", mock.uri());
    let keys: HashMap<String, String> =
        HashMap::from([("anthropic-direct".to_string(), "api-secret-key".to_string())]);
    let svc = service_with(store.clone(), vec![conn])
        .with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
    let _ = svc.refresh_connection_models("anthropic-direct").await;
    let reqs = mock.received_requests().await.unwrap();
    assert!(!reqs.is_empty(), "sidecar refresh must probe /healthz");
    for r in &reqs {
        assert!(r.headers.get("authorization").is_none(), "no Authorization to /healthz: {:?}", r.headers);
        assert!(r.headers.get("x-api-key").is_none(), "no x-api-key to /healthz: {:?}", r.headers);
        assert!(r.headers.get("anthropic-version").is_none(), "no anthropic-version to /healthz: {:?}", r.headers);
    }
    store.shutdown().unwrap();
}

#[tokio::test]
async fn healthz_query_and_trailing_slash_send_no_auth() {
    // R6: /healthz?x=1 and /healthz/ are still the unauthenticated
    // sidecar probe — saved credentials must never ride either variant.
    let dir = TempDir::new().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let mock = MockServer::start().await;
    for p in ["/healthz", "/healthz/"] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"models":[{"id":"sidecar-model"}]}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
    }
    let mut conn_q = connection_defaults("anthropic-direct", &ConnectionKind::Anthropic);
    conn_q.base_url = mock.uri();
    conn_q.models_url = format!("{}/healthz?x=1", mock.uri());
    let mut conn_slash = connection_defaults("anthropic-slash", &ConnectionKind::Anthropic);
    conn_slash.base_url = mock.uri();
    conn_slash.models_url = format!("{}/healthz/", mock.uri());
    let keys: HashMap<String, String> = HashMap::from([
        ("anthropic-direct".to_string(), "api-secret-key".to_string()),
        ("anthropic-slash".to_string(), "api-secret-key".to_string()),
    ]);
    let svc = service_with(store.clone(), vec![conn_q, conn_slash])
        .with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
    let _ = svc.refresh_connection_models("anthropic-direct").await;
    let _ = svc.refresh_connection_models("anthropic-slash").await;
    let reqs = mock.received_requests().await.unwrap();
    assert!(!reqs.is_empty(), "sidecar refresh must probe /healthz variants");
    for r in &reqs {
        assert!(r.headers.get("authorization").is_none(), "no Authorization to /healthz variant: {:?}", r.headers);
        assert!(r.headers.get("x-api-key").is_none(), "no x-api-key to /healthz variant: {:?}", r.headers);
        assert!(r.headers.get("anthropic-version").is_none(), "no anthropic-version to /healthz variant: {:?}", r.headers);
    }
    store.shutdown().unwrap();
}

#[tokio::test]
async fn claude_token_no_usage_token_falls_back_and_tolerates_403() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&mock)
            .await;
        let keys: HashMap<String, String> =
            HashMap::from([("claude-max".to_string(), "chat-secret-key".to_string())]);
        let svc = service_with(store.clone(), vec![claude_usage_conn(&mock.uri())])
            .with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
        // No usage token: fall back to the chat key; its 403 (missing
        // user:profile scope) surfaces as a handled error the poller
        // backs off on — never a panic, never stored rows.
        match svc.refresh_allowance("claude-max").await {
            Err(CatalogError::Http(403, _)) => {}
            other => panic!("expected handled Http(403), got {other:?}"),
        }
        let reqs = mock.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1, "no silent retry storm: {reqs:?}");
        assert_eq!(auth_of(&reqs[0]), "Bearer chat-secret-key", "fallback uses chat key");
        let entry = store.allowance_entry("claude-max").unwrap();
        assert!(entry.get("tightestRemaining").is_none(), "403 stores nothing: {entry}");
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn bridge_meter_never_spends_refresh_token() {
        // SAFETY (regression): even with a stored refresh token and a
        // grant endpoint mounted, a meter refresh must make ZERO
        // token-endpoint calls and use only the pushed access token.
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(CLAUDE_USAGE_BODY, "application/json"),
            )
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"access_token":"must-never-be-minted"}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let keys: HashMap<String, String> = HashMap::from([
            ("claude-bridge__usage".to_string(), "pushed-access-token".to_string()),
            ("claude-bridge__usage_refresh".to_string(), "harness-refresh-token".to_string()),
            ("claude-bridge__usage_exp".to_string(), "0".to_string()),
        ]);
        let mut conn = connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge);
        conn.base_url = mock.uri();
        conn.meter_url = Some(format!("{}/api/oauth/usage", mock.uri()));
        let svc = service_with(store.clone(), vec![conn])
            .with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
        assert_eq!(svc.refresh_allowance("claude-bridge").await.unwrap(), 3);
        let reqs = mock.received_requests().await.unwrap();
        assert!(
            reqs.iter().all(|r| r.method != wiremock::http::Method::POST),
            "router must never spend the harness refresh token: {reqs:?}"
        );
        assert_eq!(auth_of(&reqs[0]), "Bearer pushed-access-token");
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn claude_token_usage_windows_feed_share_weight() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(CLAUDE_USAGE_BODY, "application/json"),
            )
            .mount(&mock)
            .await;
        let svc = service_with(store.clone(), vec![claude_usage_conn(&mock.uri())])
            .with_key_resolver(Arc::new(|id: &str| {
                (id == "claude-max__usage").then(|| "usage-secret-key".to_string())
            }));
        assert_eq!(svc.refresh_allowance("claude-max").await.unwrap(), 3);
        svc.refresh_from_payload(
            "claude-max",
            r#"{"data":[{"id":"claude-opus-4-5-20251101","type":"model","display_name":"Claude Opus 4.5"}]}"#,
        )
        .unwrap();
        // Tightest remaining 0.30 (weekly-sonnet 70% used) shapes weight.
        let cand = svc.candidate("claude-max", "claude-opus-4-5-20251101").unwrap();
        let w = cand.meta.get("shareWeight").and_then(Value::as_f64).unwrap_or(f64::NAN);
        assert!((w - 0.3).abs() < 1e-9, "shareWeight from tightest 0.30, got {w} meta {:?}", cand.meta);
        store.shutdown().unwrap();
    }

    /// Task 3: models.dev fixture with one priced model and one bare model.
    const MODELS_DEV_FIXTURE: &str = r#"{
      "prov-a": {"models": {
        "gpt-priced": {
          "cost": {"input": 1.25, "output": 5.0, "cache_read": 0.125},
          "limit": {"context": 400000, "output": 128000},
          "tool_call": true,
          "reasoning": true,
          "modalities": {"input": ["text", "image"]}
        },
        "bare-model": {}
      }}
    }"#;

    /// Serializes tests that drive the global models.dev URL override.
    static MODELS_DEV_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Review finding 2: a refresh whose payload lacks context must
    /// not downgrade a real stored context (400k, contextAssumed=false)
    /// to the assumed 128k, and must keep the row direct-eligible.
    /// Same present-wins hazard for supports_reasoning re-derived as
    /// Some(false): a stored true must survive.
    #[test]
    fn finish_refresh_assumed_context_and_reasoning_keep_stored() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("custom-gw", &ConnectionKind::Custom);
        let svc = service_with(store.clone(), vec![conn.clone()]);
        // Stored row as models.dev fill left it: real 400k context,
        // reasoning raised true by models.dev.
        let stored_caps = json!({
            "api": "chat-completions", "apiUnknown": false,
            "eligible": true, "contextAssumed": false
        })
        .to_string();
        store
            .upsert_catalog_row(CatalogRow {
                conn: "custom-gw".to_string(),
                model: "bare-model".to_string(),
                context_window: Some(400_000),
                supports_reasoning: Some(true),
                caps_extra_json: Some(stored_caps),
                ..Default::default()
            })
            .unwrap();
        // Refresh payload lacking context and lacking any reasoning
        // flag: parse synthesizes 128k assumed + Some(false).
        let n = svc
            .refresh_from_payload("custom-gw", r#"{"data":[{"model_name":"bare-model"}]}"#)
            .unwrap();
        assert_eq!(n, 1);
        let rows = store.catalog_rows("custom-gw").unwrap();
        let row = rows.iter().find(|r| r.model == "bare-model").expect("row stored");
        assert_eq!(
            row.context_window,
            Some(400_000),
            "assumed 128k must not downgrade a stored real context"
        );
        assert_eq!(
            row.supports_reasoning,
            Some(true),
            "re-derived Some(false) must not overwrite a stored true"
        );
        assert!(
            direct_row_ok(row),
            "row must stay direct-eligible after assumed refresh: {:?}",
            row.caps_extra_json
        );
        store.shutdown().unwrap();
    }

    /// Review finding 1: the models.dev second pass must fill every
    /// row for the connection, not just the first 50. 55 rows stored;
    /// the 55th (last alphabetically) must get its models.dev price.
    #[tokio::test]
    async fn models_dev_fill_covers_rows_beyond_page_cap() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut batch = Vec::new();
        // m-000..m-053 have no models.dev entry; m-054 (55th, sorts
        // last) is the priced fixture model.
        for i in 0..54 {
            batch.push(CatalogRow {
                conn: "custom-gw".to_string(),
                model: format!("m-{i:03}"),
                ..Default::default()
            });
        }
        batch.push(CatalogRow {
            conn: "custom-gw".to_string(),
            model: "prov-a/gpt-priced".to_string(),
            ..Default::default()
        });
        store.upsert_catalog(batch).unwrap();
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(MODELS_DEV_FIXTURE, "application/json"))
            .mount(&mock)
            .await;
        let conn = connection_defaults("custom-gw", &ConnectionKind::Custom);
        let memo = Arc::new(Mutex::new(HashMap::new()));
        set_models_dev_url_override(Some(format!("{}/api.json", mock.uri())));
        models_dev_second_pass(&store, &memo, &Arc::new(Mutex::new(PriceBook::new())), &conn).await;
        set_models_dev_url_override(None);
        // catalog_rows itself page-caps at 50, so re-read for the target
        // with a model-scoped page instead.
        let rows = store.catalog_page("gpt-priced", Some("custom-gw"), 50).unwrap();
        let priced = rows.iter().find(|r| r.model == "prov-a/gpt-priced").expect("row stored");
        assert_eq!(
            priced.input_per_m,
            Some(1.25),
            "models.dev fill must reach rows beyond the first 50"
        );
        store.shutdown().unwrap();
    }

    /// OD regression: a model priced ONLY by the models.dev fill (the
    /// OD `/models` payload carries no token prices) must land in the
    /// in-memory PriceBook, and an already-stored unpriced decision
    /// for it must be backfilled (est + actual at list, basis `api`).
    /// A genuinely unpriced model stays NULL/unpriced, never $0.
    #[tokio::test]
    async fn od_models_dev_fill_seeds_book_and_backfills_decisions() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("opendesign", &ConnectionKind::OpenDesign);
        let svc = service_with(store.clone(), vec![conn.clone()]);
        store
            .upsert_catalog(vec![
                CatalogRow {
                    conn: "opendesign".to_string(),
                    model: "od-model-1".to_string(),
                    ..Default::default()
                },
                CatalogRow {
                    conn: "opendesign".to_string(),
                    model: "od-unpriced".to_string(),
                    ..Default::default()
                },
            ])
            .unwrap();
        let decision = |request_id: &str, model: &str| crate::store::DecisionRow {
            ts_ms: 1_700_000_000_000,
            request_id: request_id.to_string(),
            conn: Some("opendesign".to_string()),
            model: Some(model.to_string()),
            prompt_tokens: Some(100_000),
            cached_tokens: Some(10_000),
            cache_write_tokens: Some(0),
            completion_tokens: Some(20_000),
            est_cost: None,
            actual_cost: None,
            actual_basis: Some("unpriced".to_string()),
            status: "ok".to_string(),
            attempts_json: "{}".to_string(),
            ..Default::default()
        };
        store.record_decision(decision("od-req-priced", "od-model-1")).unwrap();
        store.record_decision(decision("od-req-unpriced", "od-unpriced")).unwrap();
        store.flush().unwrap();
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"opendesign":{"models":{
                    "od-model-1":{"cost":{"input":2.0,"output":8.0,"cache_read":0.5},"limit":{"context":200000,"output":64000},"tool_call":true}
                }}}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        set_models_dev_url_override(Some(format!("{}/api.json", mock.uri())));
        let handle = svc
            .spawn_models_dev_second_pass(conn)
            .expect("models.dev fill spawned");
        handle.await;
        set_models_dev_url_override(None);
        // PriceBook now prices the fill-only model at its catalog rates:
        // 90k uncached @2 + 10k cached @0.5 + 20k out @8 (per 1M) = 0.345.
        let book = svc.price_book();
        let locked = book.lock().unwrap_or_else(|p| p.into_inner());
        let cost = locked.usd_cost_w(90_000, 10_000, 0, 20_000, "opendesign", "od-model-1");
        match cost {
            Some(c) => assert!((c - 0.345).abs() < 1e-9, "fill-seeded book cost {c}"),
            None => panic!("models.dev fill must seed PriceBook for opendesign/od-model-1"),
        }
        drop(locked);
        // Stored decisions backfilled; the unpriced one stays NULL.
        let rows = store
            .decisions_query(&crate::store::DecisionFilter { limit: 10, ..Default::default() })
            .unwrap();
        let priced = rows
            .iter()
            .find(|r| r.row.request_id == "od-req-priced")
            .expect("priced decision stored");
        let est = priced.row.est_cost.expect("backfilled est_cost");
        assert!((est - 0.345).abs() < 1e-9, "backfilled est {est}");
        let actual = priced.row.actual_cost.expect("backfilled actual_cost");
        assert!((actual - 0.345).abs() < 1e-9, "OD actual at list {actual}");
        assert_eq!(priced.row.actual_basis.as_deref(), Some("api"));
        let unpriced = rows
            .iter()
            .find(|r| r.row.request_id == "od-req-unpriced")
            .expect("unpriced decision stored");
        assert_eq!(unpriced.row.est_cost, None, "genuinely unpriced stays NULL, never $0");
        assert_eq!(unpriced.row.actual_cost, None);
        assert_eq!(unpriced.row.actual_basis.as_deref(), Some("unpriced"));
        store.shutdown().unwrap();
    }

    /// Same price-book seeding on the plain refresh path: a catalog
    /// row priced before this process started (fill landed in an
    /// earlier run) must seed the book on refresh and backfill the
    /// stored unpriced OD decision.
    #[test]
    fn od_catalog_refresh_seeds_book_and_backfills_existing_decision() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("opendesign", &ConnectionKind::OpenDesign);
        let svc = service_with(store.clone(), vec![conn.clone()]);
        store
            .upsert_catalog_row(CatalogRow {
                conn: "opendesign".to_string(),
                model: "od-model-1".to_string(),
                input_per_m: Some(2.0),
                output_per_m: Some(8.0),
                cached_input_per_m: Some(0.5),
                ..Default::default()
            })
            .unwrap();
        store
            .record_decision(crate::store::DecisionRow {
                ts_ms: 1_700_000_000_000,
                request_id: "od-req-refresh".to_string(),
                conn: Some("opendesign".to_string()),
                model: Some("od-model-1".to_string()),
                prompt_tokens: Some(100_000),
                cached_tokens: Some(10_000),
                cache_write_tokens: Some(0),
                completion_tokens: Some(20_000),
                est_cost: None,
                actual_cost: None,
                actual_basis: Some("unpriced".to_string()),
                status: "ok".to_string(),
                attempts_json: "{}".to_string(),
                ..Default::default()
            })
            .unwrap();
        store.flush().unwrap();
        // Refresh payload lists the model with no token prices (OD shape).
        let n = svc
            .refresh_from_payload("opendesign", r#"{"data":[{"id":"od-model-1"}]}"#)
            .unwrap();
        assert_eq!(n, 1);
        let book = svc.price_book();
        let locked = book.lock().unwrap_or_else(|p| p.into_inner());
        let cost = locked.usd_cost_w(90_000, 10_000, 0, 20_000, "opendesign", "od-model-1");
        match cost {
            Some(c) => assert!((c - 0.345).abs() < 1e-9, "refresh-seeded book cost {c}"),
            None => panic!("catalog refresh must seed PriceBook from priced catalog rows"),
        }
        drop(locked);
        let rows = store
            .decisions_query(&crate::store::DecisionFilter { limit: 10, ..Default::default() })
            .unwrap();
        let row = rows.first().expect("decision stored");
        let est = row.row.est_cost.expect("backfilled est_cost");
        assert!((est - 0.345).abs() < 1e-9, "backfilled est {est}");
        let actual = row.row.actual_cost.expect("backfilled actual_cost");
        assert!((actual - 0.345).abs() < 1e-9, "OD actual at list {actual}");
        assert_eq!(row.row.actual_basis.as_deref(), Some("api"));
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn fetch_models_dev_parses_priced_and_bare_models() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(MODELS_DEV_FIXTURE, "application/json"))
            .mount(&mock)
            .await;
        let url = format!("{}/api.json", mock.uri());
        let map = fetch_models_dev_from(&url).await.unwrap();
        let priced = map.get("gpt-priced").expect("priced model parsed");
        assert_eq!(priced.input, Some(1.25));
        assert_eq!(priced.output, Some(5.0));
        assert_eq!(priced.cache_read, Some(0.125));
        assert_eq!(priced.context, Some(400_000));
        assert_eq!(priced.max_output, Some(128_000));
        assert_eq!(priced.vision, Some(true));
        assert_eq!(priced.reasoning, Some(true));
        let bare = map.get("bare-model").expect("bare model parsed");
        assert_eq!(bare.input, None);
        assert_eq!(bare.output, None);
        assert_eq!(bare.cache_read, None);
        assert_eq!(bare.context, None);
        assert_eq!(bare.max_output, None);
        assert_eq!(bare.vision, None);
        assert_eq!(bare.reasoning, None);
    }

    /// Slice 2: models.dev `reasoning_options` effort values parse into
    /// ordered, deduped effort variants; toggle/other options are ignored.
    #[test]
    fn parse_models_dev_reads_effort_reasoning_options() {
        let payload = json!({
            "prov-a": {"models": {
                "deepseek": {"reasoning_options": [
                    {"type": "effort", "values": ["low", "high", "max"]},
                    {"type": "toggle"}
                ]},
                "dedup": {"reasoning_options": [
                    {"type": "toggle"},
                    {"type": "effort", "values": [" low ", "high", "", "low", "max"]}
                ]},
                "toggle-only": {"reasoning_options": [{"type": "toggle"}]},
                "absent": {}
            }}
        });
        let map = parse_models_dev(&payload);
        assert_eq!(map["deepseek"].effort_variants, vec!["low", "high", "max"]);
        assert_eq!(
            map["prov-a/deepseek"].effort_variants,
            vec!["low", "high", "max"],
            "provider-scoped key keeps this provider's effort list"
        );
        assert_eq!(map["dedup"].effort_variants, vec!["low", "high", "max"]);
        assert!(map["toggle-only"].effort_variants.is_empty(), "toggle is not an effort list");
        assert!(map["absent"].effort_variants.is_empty(), "absent reasoning_options is empty");
    }

    /// Slice 2: the connection provider's models.dev effort variants replace
    /// any differing stored list; `none`/`max` pass through verbatim.
    #[tokio::test]
    async fn models_dev_fill_replaces_generic_effort_variants_only() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let row = |model: &str, caps: Value, reasoning: Option<bool>| CatalogRow {
            conn: "prov-a".to_string(),
            model: model.to_string(),
            supports_effort_param: Some(true),
            supports_reasoning: reasoning,
            caps_extra_json: Some(caps.to_string()),
            ..Default::default()
        };
        store
            .upsert_catalog(vec![
                row(
                    "prov-a/gpt-priced",
                    json!({"api": "chat-completions", "effortVariants": ["low", "medium", "high"]}),
                    Some(false),
                ),
                row(
                    "prov-a/explicit-model",
                    json!({"api": "chat-completions", "effortVariants": ["low", "medium", "high", "xhigh"]}),
                    Some(true),
                ),
                row("prov-a/hy4", json!({"api": "chat-completions"}), None),
                row("prov-a/toggle-only", json!({"api": "chat-completions"}), Some(false)),
            ])
            .unwrap();
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"prov-a":{"models":{
                    "gpt-priced":{"reasoning_options":[{"type":"effort","values":["low","high","max"]},{"type":"toggle"}]},
                    "explicit-model":{"reasoning_options":[{"type":"effort","values":["low","high","max","xhigh"]}]},
                    "hy4":{"reasoning_options":[{"type":"toggle"},{"type":"effort","values":["none","high"]}]},
                    "toggle-only":{"reasoning_options":[{"type":"toggle"}]}
                }}}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let conn = connection_defaults("prov-a", &ConnectionKind::Custom);
        let memo = Arc::new(Mutex::new(HashMap::new()));
        set_models_dev_url_override(Some(format!("{}/api.json", mock.uri())));
        models_dev_second_pass(&store, &memo, &Arc::new(Mutex::new(PriceBook::new())), &conn).await;
        set_models_dev_url_override(None);
        let rows: HashMap<String, CatalogRow> = store
            .catalog_rows_for_conn("prov-a")
            .unwrap()
            .into_iter()
            .map(|r| (r.model.clone(), r))
            .collect();
        let variants = |row: &CatalogRow| -> Value {
            let caps: Value =
                serde_json::from_str(row.caps_extra_json.as_deref().unwrap_or("{}")).unwrap();
            caps.get("effortVariants").cloned().unwrap_or(Value::Null)
        };
        let priced = &rows["prov-a/gpt-priced"];
        assert_eq!(variants(priced), json!(["low", "high", "max"]), "generic fallback replaced");
        assert_eq!(priced.supports_effort_param, Some(true), "effort param kept true");
        assert_eq!(priced.supports_reasoning, Some(true), "effort options raise reasoning");
        let explicit = &rows["prov-a/explicit-model"];
        assert_eq!(
            variants(explicit),
            json!(["low", "high", "max", "xhigh"]),
            "connection provider corrects a differing stored list"
        );
        let hy4 = &rows["prov-a/hy4"];
        assert_eq!(variants(hy4), json!(["none", "high"]), "empty list filled verbatim");
        assert_eq!(hy4.supports_effort_param, Some(true));
        assert_eq!(hy4.supports_reasoning, Some(true), "None reasoning raised true");
        let toggle_only = &rows["prov-a/toggle-only"];
        assert_eq!(variants(toggle_only), Value::Null, "toggle-only leaves no effort variants");
        assert_eq!(toggle_only.supports_reasoning, Some(false), "toggle-only does not raise reasoning");
        store.shutdown().unwrap();
    }

    /// Slice 2b: effort fill uses the connection's own models.dev provider
    /// entry, not the bare model id overwritten by a colliding provider.
    #[tokio::test]
    async fn models_dev_fill_prefers_connection_provider_effort_over_collisions() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let row = |model: &str| CatalogRow {
            conn: "opencode-go".to_string(),
            model: model.to_string(),
            supports_effort_param: Some(true),
            supports_reasoning: Some(false),
            caps_extra_json: Some(
                json!({"api": "chat-completions", "effortVariants": ["low", "medium", "high"]})
                    .to_string(),
            ),
            ..Default::default()
        };
        store
            .upsert_catalog(vec![
                row("kimi-k3.2-flash"),
                row("toggle-only-go"),
            ])
            .unwrap();
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"opencode-go":{"models":{
                    "kimi-k3.2-flash":{"reasoning_options":[{"type":"effort","values":["low","high","max"]}]},
                    "toggle-only-go":{"reasoning_options":[{"type":"toggle"}]}
                }},
                "zro":{"models":{
                    "kimi-k3.2-flash":{"reasoning_options":[{"type":"effort","values":["low","medium","high","xhigh","max"]}]},
                    "toggle-only-go":{"reasoning_options":[{"type":"effort","values":["low","high"]}]}
                }}}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        let memo = Arc::new(Mutex::new(HashMap::new()));
        set_models_dev_url_override(Some(format!("{}/api.json", mock.uri())));
        models_dev_second_pass(&store, &memo, &Arc::new(Mutex::new(PriceBook::new())), &conn).await;
        set_models_dev_url_override(None);
        let rows: HashMap<String, CatalogRow> = store
            .catalog_rows_for_conn("opencode-go")
            .unwrap()
            .into_iter()
            .map(|r| (r.model.clone(), r))
            .collect();
        let variants = |row: &CatalogRow| -> Value {
            let caps: Value =
                serde_json::from_str(row.caps_extra_json.as_deref().unwrap_or("{}")).unwrap();
            caps.get("effortVariants").cloned().unwrap_or(Value::Null)
        };
        assert_eq!(
            variants(&rows["kimi-k3.2-flash"]),
            json!(["low", "high", "max"]),
            "opencode-go effort list wins over colliding zro list"
        );
        assert_eq!(
            variants(&rows["toggle-only-go"]),
            json!(["low", "medium", "high"]),
            "provider entry with no effort list must not borrow zro's list"
        );
        store.shutdown().unwrap();
    }

    /// Bare-key collision from another provider must never overwrite a
    /// connection-derived chat `api` with `embeddings`, and the
    /// connection's own models.dev effort list corrects a stale stored list.
    #[tokio::test]
    async fn models_dev_fill_never_borrows_colliding_api_and_replaces_stale_efforts() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        store
            .upsert_catalog(vec![
                CatalogRow {
                    conn: "opencode-go".to_string(),
                    model: "chat-ok".to_string(),
                    caps_extra_json: Some(
                        json!({"api": "chat-completions", "apiSource": "connection"}).to_string(),
                    ),
                    ..Default::default()
                },
                CatalogRow {
                    conn: "opencode-go".to_string(),
                    model: "kimi-k3.2-flash".to_string(),
                    supports_effort_param: Some(true),
                    caps_extra_json: Some(
                        json!({
                            "api": "chat-completions", "apiSource": "connection",
                            "effortVariants": ["low", "medium", "high", "xhigh", "max"]
                        })
                        .to_string(),
                    ),
                    ..Default::default()
                },
            ])
            .unwrap();
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"opencode-go":{"models":{
                    "kimi-k3.2-flash":{"reasoning_options":[{"type":"effort","values":["low","high","max"]}]}
                }},
                "zro":{"models":{
                    "chat-ok":{"type":"embedding","output_modalities":["embedding"]},
                    "kimi-k3.2-flash":{"type":"embedding","output_modalities":["embedding"],
                        "reasoning_options":[{"type":"effort","values":["low","medium","high","xhigh","max"]}]}
                }}}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        let memo = Arc::new(Mutex::new(HashMap::new()));
        set_models_dev_url_override(Some(format!("{}/api.json", mock.uri())));
        models_dev_second_pass(&store, &memo, &Arc::new(Mutex::new(PriceBook::new())), &conn).await;
        set_models_dev_url_override(None);
        let rows: HashMap<String, CatalogRow> = store
            .catalog_rows_for_conn("opencode-go")
            .unwrap()
            .into_iter()
            .map(|r| (r.model.clone(), r))
            .collect();
        let caps = |row: &CatalogRow| -> Value {
            serde_json::from_str(row.caps_extra_json.as_deref().unwrap_or("{}")).unwrap()
        };
        assert_eq!(
            caps(&rows["chat-ok"])["api"],
            json!("chat-completions"),
            "unrelated provider's embedding entry must not overwrite chat api"
        );
        assert_eq!(
            caps(&rows["kimi-k3.2-flash"])["effortVariants"],
            json!(["low", "high", "max"]),
            "connection provider corrects a stale stored effort list"
        );
        store.shutdown().unwrap();
    }

    /// models.dev `type` and `/modalities/output` fill missing output
    /// modalities and api on stored rows (embeddings must not stay chat).
    #[tokio::test]
    async fn models_dev_fill_sets_output_modalities_and_embeddings_api() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        store
            .upsert_catalog(vec![CatalogRow {
                conn: "prov-a".to_string(),
                model: "prov-a/emb-1".to_string(),
                caps_extra_json: Some(json!({"api": "chat-completions"}).to_string()),
                ..Default::default()
            }])
            .unwrap();
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"prov-a":{"models":{
                    "emb-1":{"type":"embedding","modalities":{"output":["embedding"]}}
                }}}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let parsed = parse_models_dev(&json!({"prov-a": {"models": {
            "emb-1": {"type": "embedding", "modalities": {"output": ["embedding"]}}
        }}}));
        assert_eq!(parsed["prov-a/emb-1"].output_modalities, Some(vec!["embedding".into()]));
        assert_eq!(parsed["prov-a/emb-1"].model_type.as_deref(), Some("embedding"));
        let conn = connection_defaults("prov-a", &ConnectionKind::Custom);
        let memo = Arc::new(Mutex::new(HashMap::new()));
        set_models_dev_url_override(Some(format!("{}/api.json", mock.uri())));
        models_dev_second_pass(&store, &memo, &Arc::new(Mutex::new(PriceBook::new())), &conn).await;
        set_models_dev_url_override(None);
        let row = &store.catalog_rows_for_conn("prov-a").unwrap()[0];
        let caps: Value = serde_json::from_str(row.caps_extra_json.as_deref().unwrap()).unwrap();
        assert_eq!(caps["outputModalities"], json!(["embedding"]));
        assert_eq!(caps["api"], json!("embeddings"), "models.dev embedding type upgrades api");
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn fetch_models_dev_errors_on_oversized_body() {
        let mock = MockServer::start().await;
        let oversized = "x".repeat(MAX_CATALOG_BODY_BYTES + 1);
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(oversized, "application/json"),
            )
            .mount(&mock)
            .await;
        let url = format!("{}/api.json", mock.uri());
        let err = fetch_models_dev_from(&url).await.unwrap_err();
        assert!(err.contains("exceeded"), "cap error, got: {err}");
    }

    #[tokio::test]
    async fn fetch_models_dev_errors_on_http_failure() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock)
            .await;
        let url = format!("{}/api.json", mock.uri());
        assert!(fetch_models_dev_from(&url).await.is_err());
    }

    /// Fetch-time pin on the poller path: `get_text` (used by
    /// `refresh_connection_models` / price / allowance refreshes)
    /// rejects a URL whose host resolves to a metadata/internal
    /// address before sending the provider key.
    #[tokio::test]
    async fn catalog_fetch_rejects_metadata_resolving_host() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut conn = connection_defaults("meta-flip", &ConnectionKind::OpenCodeGo);
        conn.base_url = "http://169.254.169.254".to_string();
        conn.models_url = "http://169.254.169.254/latest/meta-data".to_string();
        let svc = service_with(store.clone(), vec![conn.clone()]);
        let err = svc
            .refresh_connection_models("meta-flip")
            .await
            .expect_err("metadata-resolving host must be rejected at fetch");
        assert!(
            err.to_string().contains("169.254.169.254"),
            "err names host: {err}"
        );
        store.shutdown().unwrap();
    }

    /// models.dev fetch rejects a metadata-resolving URL at fetch
    /// time (same pin as the per-connection poller fetch).
    #[tokio::test]
    async fn fetch_models_dev_rejects_metadata_resolving_host() {
        let err = fetch_models_dev_from("http://169.254.169.254/latest/meta-data")
            .await
            .expect_err("metadata-resolving host must be rejected at fetch");
        assert!(err.contains("169.254.169.254"), "err names host: {err}");
    }

    #[tokio::test]
    async fn fetch_models_dev_uses_url_override() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(MODELS_DEV_FIXTURE, "application/json"))
            .mount(&mock)
            .await;
        set_models_dev_url_override(Some(format!("{}/api.json", mock.uri())));
        let map = fetch_models_dev().await.unwrap();
        set_models_dev_url_override(None);
        assert!(map.contains_key("gpt-priced"));
    }

    /// Task 3: a custom-endpoint row (provider/model id) takes models.dev filled
    /// fields for blanks only; provider prices already set stay untouched.
    #[tokio::test]
    async fn finish_refresh_models_dev_fill_never_overwrites() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"data":[
                  {"model_name":"prov-a/gpt-priced","model_info":{"input_cost_per_token":0.0000001,"output_cost_per_token":0.0000004}},
                  {"model_name":"bare-model"}
                ]}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(MODELS_DEV_FIXTURE, "application/json"))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("custom-gw", &ConnectionKind::Custom);
        conn.base_url = format!("{}/v1", mock.uri());
        conn.models_url = format!("{}/v1/models", mock.uri());
        let svc = service_with(store.clone(), vec![conn]);
        set_models_dev_url_override(Some(format!("{}/api.json", mock.uri())));
        let n = svc.refresh_connection_models("custom-gw").await;
        svc.await_models_dev_fill().await;
        set_models_dev_url_override(None);
        assert_eq!(n.unwrap(), 2);

        let rows = store.catalog_rows("custom-gw").unwrap();
        let priced = rows.iter().find(|r| r.model == "prov-a/gpt-priced").expect("priced row");
        // Provider prices win on the SAME field: fixture input is 1.25,
        // provider input is 0.1 -> row keeps 0.1. Blanks fill (cached).
        assert!(priced.input_per_m.is_some_and(|v| (v - 0.1).abs() < 1e-9),
            "provider input 0.1 must win over models.dev 1.25 on same field, got {:?}", priced.input_per_m);
        assert!(priced.output_per_m.is_some_and(|v| (v - 0.4).abs() < 1e-9),
            "provider output 0.4 must win over models.dev 5.0 on same field, got {:?}", priced.output_per_m);
        assert_eq!(priced.cached_input_per_m, Some(0.125));
        assert_eq!(priced.context_window, Some(400_000));
        assert_eq!(priced.max_output_tokens, Some(128_000));
        assert_eq!(priced.supports_vision, Some(true));

        let bare = rows.iter().find(|r| r.model == "bare-model").expect("bare row");
        assert_eq!(bare.input_per_m, None);
        assert_eq!(bare.context_window, Some(128_000), "assumed context stays when models.dev has none");
        store.shutdown().unwrap();
    }

    /// Task 3: models.dev unreachable -> refresh still succeeds with kept data.
    #[tokio::test]
    async fn finish_refresh_models_dev_failure_keeps_last_good() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"data":[{"model_name":"prov-a/gpt-priced","model_info":{"input_cost_per_token":0.0000001,"output_cost_per_token":0.0000004}}]}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("custom-gw", &ConnectionKind::Custom);
        conn.base_url = format!("{}/v1", mock.uri());
        conn.models_url = format!("{}/v1/models", mock.uri());
        let svc = service_with(store.clone(), vec![conn]);
        // 127.0.0.1:9 refuses immediately; refresh must not fail on it.
        set_models_dev_url_override(Some("http://127.0.0.1:9/api.json".to_string()));
        let n = svc.refresh_connection_models("custom-gw").await;
        set_models_dev_url_override(None);
        assert_eq!(n.unwrap(), 1);

        let rows = store.catalog_rows("custom-gw").unwrap();
        let row = rows.iter().find(|r| r.model == "prov-a/gpt-priced").expect("row kept");
        assert!(row.input_per_m.is_some_and(|v| (v - 0.1).abs() < 1e-9),
            "provider input kept, got {:?}", row.input_per_m);
        assert_eq!(row.cached_input_per_m, None);
        store.shutdown().unwrap();
    }

    /// Regression (Task 3): rows must be stored even when the
    /// models.dev fetch is SLOW — first-pass upsert must not wait
    /// for it. Slow mock (3s delay) must not hold the refresh.
    #[tokio::test]
    async fn refresh_stores_rows_before_slow_models_dev_fetch() {
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"data":[{"model_name":"prov-a/gpt-priced","model_info":{"input_cost_per_token":0.0000001,"output_cost_per_token":0.0000004}}]}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let slow = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(MODELS_DEV_FIXTURE, "application/json")
                    .set_delay(std::time::Duration::from_secs(3)),
            )
            .mount(&slow)
            .await;
        let mut conn = connection_defaults("custom-gw", &ConnectionKind::Custom);
        conn.base_url = format!("{}/v1", mock.uri());
        conn.models_url = format!("{}/v1/models", mock.uri());
        let svc = service_with(store.clone(), vec![conn]);
        set_models_dev_url_override(Some(format!("{}/api.json", slow.uri())));
        let started = std::time::Instant::now();
        let n = svc.refresh_connection_models("custom-gw").await;
        let elapsed = started.elapsed();
        let rows_before_fill = store.catalog_rows("custom-gw").unwrap();
        set_models_dev_url_override(None);
        assert_eq!(n.unwrap(), 1);
        let row = rows_before_fill
            .iter()
            .find(|r| r.model == "prov-a/gpt-priced")
            .expect("row stored despite slow models.dev fetch");
        assert!(row.input_per_m.is_some_and(|v| (v - 0.1).abs() < 1e-9),
            "provider input kept, got {:?}", row.input_per_m);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "refresh must not wait for slow models.dev fetch, took {elapsed:?}"
        );
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn claude_token_paste_mode_never_sends_refresh_or_exp_keys() {
        // Paste-mode (Step-1 dead end): a stored refresh token + exp row
        // must never reach the wire — meter uses only __usage, catalog
        // uses only the chat key, and no renewal POST is attempted.
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(CLAUDE_USAGE_BODY, "application/json"))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"data":[{"id":"claude-opus-4-5-20251101","type":"model","display_name":"Claude Opus 4.5"}]}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let keys: HashMap<String, String> = HashMap::from([
            ("claude-max".to_string(), "chat-secret-key".to_string()),
            ("claude-max__usage".to_string(), "usage-secret-key".to_string()),
            ("claude-max__usage_refresh".to_string(), "refresh-secret-key".to_string()),
            ("claude-max__usage_exp".to_string(), "1".to_string()),
        ]);
        let svc = service_with(store.clone(), vec![claude_usage_conn(&mock.uri())])
            .with_key_resolver(Arc::new(move |id: &str| keys.get(id).cloned()));
        assert_eq!(svc.refresh_allowance("claude-max").await.unwrap(), 3);
        assert_eq!(svc.refresh_connection_models("claude-max").await.unwrap(), 1);
        let reqs = mock.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 2, "meter + models only; no renewal POST: {reqs:?}");
        for r in &reqs {
            assert_eq!(r.method, "GET", "paste-mode must not POST a renewal: {r:?}");
            let auth = auth_of(r);
            assert!(!auth.contains("refresh-secret-key"), "refresh value must never be sent: {auth}");
            assert!(r.url.path() != "/v1/oauth/token", "no token-endpoint call in paste-mode");
        }
        assert_eq!(auth_of(&reqs[0]), "Bearer usage-secret-key");
        assert_eq!(auth_of(&reqs[1]), "Bearer chat-secret-key");
        store.shutdown().unwrap();
    }

    // Issue 5: stale caps shareWeight must not survive when current
    // usage is unread/stale. compute_candidate drops the caps stamp
    // unless live weight exists (fresh windows), so proxy w>0 gate
    // leaves the sibling out.
    #[test]
    fn stale_caps_share_weight_dropped_when_usage_unread() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut conn = crate::connections::connection_defaults(
            "opencode",
            &crate::connections::ConnectionKind::OpenCodeGo,
        );
        conn.base_url = "https://example.invalid".into();
        let svc = service_with(store.clone(), vec![conn]);
        // Row carries a stale caps shareWeight 0.9 (from an earlier poll).
        store
            .upsert_catalog(vec![CatalogRow {
                conn: "opencode".into(),
                model: "muse-ember-1.1".into(),
                dialect: Some("openai".into()),
                caps_extra_json: Some(
                    json!({
                        "api": "chat-completions",
                        "apiUnknown": false,
                        "eligible": true,
                        "shareWeight": 0.9
                    })
                    .to_string(),
                ),
                ..Default::default()
            }])
            .unwrap();
        // No allowance rows recorded: usage unread.
        let cand = svc.candidate("opencode", "muse-ember-1.1").unwrap();
        let w = cand.meta.get("shareWeight").and_then(Value::as_f64);
        assert!(
            w.is_none() || w == Some(0.0),
            "stale caps weight must be dropped when usage unread, got {w:?} meta {:?}",
            cand.meta
        );
        store.shutdown().unwrap();
    }

    #[test]
    fn openrouter_pricing_strings_parse_per_million() {
        // Documented OpenRouter /models shape (live-verified 2026-12-26):
        // pricing values are per-token USD STRINGS.
        let conn = connection_defaults("openrouter", &ConnectionKind::OpenRouter);
        let payload: Value = serde_json::from_str(
            r#"{"object":"list","data":[
              {"id":"anthropic/claude-opus-4.5","context_length":200000,
               "architecture":{"modality":"text+image->text","input_modalities":["text","image"]},
               "pricing":{"prompt":"0.000005","completion":"0.000025",
                          "input_cache_read":"0.0000005","input_cache_write":"0.00000625"},
               "top_provider":{"max_completion_tokens":64000},
               "supported_parameters":["tools","temperature"]},
              {"id":"openai/gpt-5","context_length":400000,
               "pricing":{"prompt":"0.00000125","completion":"0.00001"},
               "supported_parameters":[]},
              {"id":"some/free-model:free","context_length":128000,
               "pricing":{"prompt":"0","completion":"0"}}
            ]}"#,
        )
        .unwrap();
        let rows = parse_models_payload(&conn, &payload, 42);
        assert_eq!(rows.len(), 3, "rows: {rows:?}");
        let opus = rows.iter().find(|r| r.model == "anthropic/claude-opus-4.5").unwrap();
        let close = |a: Option<f64>, want: f64| {
            a.is_some_and(|v| (v - want).abs() < 1e-9)
        };
        assert!(close(opus.input_per_m, 5.0), "input_per_m {:?} != 5.0", opus.input_per_m);
        assert!(close(opus.output_per_m, 25.0), "output_per_m {:?} != 25.0", opus.output_per_m);
        assert!(close(opus.cached_input_per_m, 0.5), "cached {:?} != 0.5", opus.cached_input_per_m);
        assert!(close(opus.cache_write_per_m, 6.25), "write {:?} != 6.25", opus.cache_write_per_m);
        let gpt = rows.iter().find(|r| r.model == "openai/gpt-5").unwrap();
        assert!(close(gpt.input_per_m, 1.25), "gpt input {:?}", gpt.input_per_m);
        assert!(close(gpt.output_per_m, 10.0), "gpt output {:?}", gpt.output_per_m);
        assert_eq!(gpt.cached_input_per_m, None, "absent cache read stays None, never fabricated");
        assert_eq!(gpt.cache_write_per_m, None, "absent cache write stays None");
        let free = rows.iter().find(|r| r.model.contains("free-model")).unwrap();
        assert_eq!(free.input_per_m, Some(0.0), "free model price is real 0.0: {:?}", free.input_per_m);
        assert_eq!(free.output_per_m, Some(0.0));
    }

    #[tokio::test]
    async fn openrouter_key_payload_polls_into_balance_row() {
        // Documented GET /key shape: {"data":{limit, limit_remaining, usage, ...}}
        // (standard key; /credits needs a management key and 403s otherwise).
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/key"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"data":{"label":"sk-or-...x","limit":500.0,"limit_reset":"weekly",
                    "limit_remaining":406.5,"usage":420.0,"usage_daily":93.45,
                    "usage_weekly":93.45,"usage_monthly":420.0,"is_free_tier":false,
                    "effective_budget":{"scope":"key_limit","limit_usd":500.0,
                    "spend_usd":93.5,"remaining_usd":406.5,"reset_interval":"weekly",
                    "resets_at":"2026-11-23T00:00:00.000Z"}}}"#,
                "application/json",
            ))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("openrouter", &ConnectionKind::OpenRouter);
        conn.meter_url = Some(format!("{}/key", mock.uri()));
        conn.meter_fallback_url = None;
        let svc = service_with(store.clone(), vec![conn]);
        assert_eq!(svc.refresh_allowance("openrouter").await.unwrap(), 1);
        let rows = store.allowance_rows("openrouter").unwrap();
        assert_eq!(rows.len(), 1, "rows: {rows:?}");
        assert_eq!(rows[0].window, "credits");
        let bal = svc.openrouter_balance("openrouter").expect("balance");
        assert_eq!(bal.limit_remaining_usd, Some(406.5));
        assert_eq!(bal.limit_usd, Some(500.0));
        assert_eq!(bal.usage_usd, Some(420.0));
        assert_eq!(bal.limit_reset.as_deref(), Some("weekly"));
        assert_eq!(bal.remaining_pct, Some(0.813));
        store.shutdown().unwrap();
    }

    // E2 fan-out proofs (deterministic, load-insensitive): both
    // mocks rendezvous on a shared `Barrier(2)` — neither
    // responds until BOTH requests are in flight. Sequential
    // fetching could never trip the barrier (bounded generous
    // wait fails the test); concurrent fetching passes
    // regardless of machine load. No wall-clock thresholds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn e2_models_poll_pass_overlaps_slow_connections() {
        // Hold the models.dev override lock and point the second
        // pass at a fast local mock so the proof is the /models
        // fan-out only (not the 200 ms fill wait).
        let _guard = MODELS_DEV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dev = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json"))
            .mount(&dev)
            .await;
        set_models_dev_url_override(Some(format!("{}/api.json", dev.uri())));

        let rz = Arc::new(RendezvousState::new());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut conns = Vec::new();
        for id in ["slow-a", "slow-b"] {
            let uri = start_rendezvous_server(rz.clone(), r#"{"data":[{"id":"m1"}]}"#).await;
            let mut conn = connection_defaults(id, &ConnectionKind::Custom);
            conn.base_url = format!("{uri}/v1");
            conn.models_url = format!("{uri}/v1/models");
            conns.push(conn);
        }
        let svc = Arc::new(service_with(store.clone(), conns));
        let pass = svc.clone();
        let joined = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            tokio::spawn(async move { pass.run_models_pass_once().await }),
        )
        .await;
        set_models_dev_url_override(None);
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(e)) => panic!("models pass task panicked: {e}"),
            Err(_) => panic!(
                "models pass never completed: connections did not overlap \
                 (rendezvous timeouts={})",
                rz.timeouts.load(std::sync::atomic::Ordering::SeqCst)
            ),
        }
        assert_eq!(
            rz.timeouts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no rendezvous may time out: both fetches must be in flight together"
        );
        assert_eq!(
            rz.peak.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both connection fetches must be in flight simultaneously"
        );
        for id in ["slow-a", "slow-b"] {
            assert_eq!(
                store.catalog_rows(id).unwrap_or_default().len(),
                1,
                "conn {id} rows must land"
            );
        }
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn e2_prices_poll_pass_overlaps_slow_connections() {
        let rz = Arc::new(RendezvousState::new());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut conns = Vec::new();
        for id in ["opencode-go-a1", "opencode-go-a2"] {
            let uri = start_rendezvous_server(rz.clone(), GO_MODELS).await;
            let mut conn = connection_defaults(id, &ConnectionKind::OpenCodeGo);
            conn.base_url = format!("{uri}/v1");
            conn.models_url = format!("{uri}/v1/models");
            conns.push(conn);
        }
        let svc = Arc::new(service_with(store.clone(), conns));
        let pass = svc.clone();
        let joined = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            tokio::spawn(async move { pass.run_prices_pass_once().await }),
        )
        .await;
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(e)) => panic!("prices pass task panicked: {e}"),
            Err(_) => panic!(
                "prices pass never completed: connections did not overlap \
                 (rendezvous timeouts={})",
                rz.timeouts.load(std::sync::atomic::Ordering::SeqCst)
            ),
        }
        assert_eq!(
            rz.timeouts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no rendezvous may time out: both fetches must be in flight together"
        );
        assert_eq!(
            rz.peak.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both connection fetches must be in flight simultaneously"
        );
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn e2_allowance_tick_overlaps_slow_connections_and_keeps_schedule() {
        const USAGE_BODY: &str = r#"{"usage":{"rolling":{"percent":10,"resetsAt":"2099-12-23T20:00:00Z"}}}"#;
        let rz = Arc::new(RendezvousState::new());
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut conns = Vec::new();
        for id in ["opencode-go-a1", "opencode-go-a2"] {
            let uri = start_rendezvous_server(rz.clone(), USAGE_BODY).await;
            let mut conn = connection_defaults(id, &ConnectionKind::OpenCodeGo);
            conn.meter_url = Some(format!("{uri}/v1/usage"));
            conn.meter_fallback_url = None;
            conns.push(conn);
        }
        let svc = Arc::new(service_with(store.clone(), conns));
        let pass = svc.clone();
        let joined = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            tokio::spawn(async move {
                let mut due: HashMap<String, tokio::time::Instant> = HashMap::new();
                pass.run_allowance_pass_once(&mut due, 60).await;
                due
            }),
        )
        .await;
        let due = match joined {
            Ok(Ok(d)) => d,
            Ok(Err(e)) => panic!("allowance pass task panicked: {e}"),
            Err(_) => panic!(
                "allowance pass never completed: connections did not overlap \
                 (rendezvous timeouts={})",
                rz.timeouts.load(std::sync::atomic::Ordering::SeqCst)
            ),
        };
        assert_eq!(
            rz.timeouts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no rendezvous may time out: both polls must be in flight together"
        );
        assert_eq!(
            rz.peak.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both connection polls must be in flight simultaneously"
        );
        assert_eq!(due.len(), 2, "both conns scheduled: {due:?}");
        for id in ["opencode-go-a1", "opencode-go-a2"] {
            assert!(due[id] > tokio::time::Instant::now(), "conn {id} due in future");
        }
        store.shutdown().unwrap();
    }

    // E2 client reuse: repeated pinned fetches to the same host must
    // build exactly one reqwest::Client (SSRF pin keyed per host).
    #[tokio::test]
    async fn e2_get_text_reuses_one_pinned_client_per_host() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(r#"{"data":[]}"#, "application/json"),
            )
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("local", &ConnectionKind::Custom);
        conn.base_url = format!("{}/v1", mock.uri());
        conn.models_url = format!("{}/v1/models", mock.uri());
        let svc = service_with(store.clone(), vec![conn.clone()]);
        svc.get_text(&conn, &conn.models_url).await.unwrap();
        svc.get_text(&conn, &conn.models_url).await.unwrap();
        assert_eq!(
            svc.pinned_client_build_count(),
            1,
            "second pinned fetch to same host must reuse cached client"
        );
        store.shutdown().unwrap();
    }

    #[test]
    fn openrouter_in_allowance_poll_set() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = service_with(
            store.clone(),
            vec![
                connection_defaults("openrouter", &ConnectionKind::OpenRouter),
                connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo),
            ],
        );
        let ids = svc.allowance_connection_ids();
        assert!(ids.contains(&"openrouter".to_string()), "poller set: {ids:?}");
        assert!(ids.contains(&"opencode-go".to_string()), "poller set: {ids:?}");
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn elevenlabs_subscription_meter_refreshes_credits_row() {
        use wiremock::matchers::header;
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/subscription"))
            .and(header("xi-api-key", "el-test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tier": "free", "character_count": 2500, "character_limit": 10000,
                "next_character_count_reset_unix": 1800000000,
                "next_invoice": {"amount_due_cents": 0}
            })))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("el", &ConnectionKind::ElevenLabs);
        conn.meter_url = Some(format!("{}/user/subscription", mock.uri()));
        let key: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> = Arc::new(|id: &str| {
            (id == "el").then(|| "el-test-key".to_string())
        });
        let svc = service_with(store.clone(), vec![conn]).with_key_resolver(key);
        assert!(svc.allowance_connection_ids().contains(&"el".to_string()));
        assert_eq!(svc.refresh_allowance("el").await.unwrap(), 1);
        let rows = store.allowance_rows("el").unwrap();
        assert_eq!(rows.len(), 1, "one credits row: {rows:?}");
        assert_eq!(rows[0].window, "credits");
        assert_eq!(rows[0].remaining_pct, Some(0.75));
        assert_eq!(rows[0].reset_ms, Some(1_800_000_000_000));
        store.shutdown().unwrap();
    }

    #[test]
    fn openrouter_models_do_not_auto_inject_into_existing_tiers() {
        // seed_auto_tiers_from_connections is a no-op once tiers carry
        // refs, so adding/refreshing an OpenRouter connection must not
        // rewrite router tiers (config_store.rs is not owned here; this
        // pins the behavior the GUI/API refresh path relies on).
        let mut doc = json!({
            "auto": {
                "mode": "enforce",
                "tiers": {
                    "SIMPLE": ["opencode-go/deepseek-v4.1-flash"],
                    "MEDIUM": ["opencode-go/kimi-k2.5"],
                    "COMPLEX": ["opencode-go/kimi-k2.5"],
                    "REASONING": ["opencode-go/deepseek-reasoner"]
                }
            }
        });
        let mut by_conn = std::collections::BTreeMap::new();
        by_conn.insert(
            "openrouter".to_string(),
            vec!["anthropic/claude-opus-4.5".to_string()],
        );
        by_conn.insert(
            "opencode-go".to_string(),
            vec!["deepseek-v4.1-flash".to_string()],
        );
        crate::config_store::seed_auto_tiers_from_connections(&mut doc, &by_conn);
        let tiers = doc["auto"]["tiers"].to_string();
        assert!(
            !tiers.contains("openrouter"),
            "existing tiers must not gain openrouter refs: {tiers}"
        );
        assert_eq!(
            doc["auto"]["tiers"]["SIMPLE"],
            json!(["opencode-go/deepseek-v4.1-flash"])
        );
    }

    fn row_caps(row: &CatalogRow) -> Value {
        serde_json::from_str(row.caps_extra_json.as_deref().unwrap_or("{}")).unwrap()
    }

    #[test]
    fn openrouter_audio_entries_get_audio_kind_and_are_chat_ineligible() {
        let conn = connection_defaults("openrouter", &ConnectionKind::OpenRouter);
        let payload = json!({"data": [
            {"id":"elevenlabs/eleven-v4","architecture":{"input_modalities":["text"],"output_modalities":["speech"]},
             "endpoints":["/api/v1/audio/speech"],"pricing":{"prompt":"0.00004","completion":"0"}},
            {"id":"openai/whisper-1","architecture":{"input_modalities":["audio"],"output_modalities":["transcription"]},
             "endpoints":["/api/v1/audio/transcriptions"],"pricing":{"prompt":"0.000006","completion":"0"}},
            {"id":"openai/gpt-audio","architecture":{"input_modalities":["text","audio"],"output_modalities":["text","audio"]},
             "endpoints":["/api/v1/chat/completions"],"pricing":{"prompt":"0.0000025","completion":"0.00001"}},
            {"id":"openai/plain","architecture":{"input_modalities":["text"],"output_modalities":["text"]},
             "pricing":{"prompt":"0.000001","completion":"0.000002"}},
            {"id":"cohere/transcribe-2:batch","architecture":{"input_modalities":["audio"],"output_modalities":["transcription"]},
             "endpoints":["/api/v1/batches"],"pricing":{"prompt":"0.00001","completion":"0"}}
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        let by = |m: &str| rows.iter().find(|r| r.model == m).unwrap_or_else(|| panic!("missing {m}"));
        let speech = by("elevenlabs/eleven-v4");
        let scaps = row_caps(speech);
        assert_eq!(scaps["audioKind"], json!("speech"), "speech kind: {scaps}");
        assert_eq!(scaps["eligible"], json!(false), "audio row never chat eligible: {scaps}");
        assert_eq!(speech.supports_audio, Some(true), "audio row supports_audio true");
        assert!(!direct_row_ok(speech), "speech row not direct chat pick");
        let stt = by("openai/whisper-1");
        assert_eq!(row_caps(stt)["audioKind"], json!("transcription"), "stt kind");
        assert_eq!(row_caps(stt)["eligible"], json!(false), "stt ineligible chat");
        let gpt = by("openai/gpt-audio");
        assert!(row_caps(gpt).get("audioKind").is_none(), "gpt-audio is chat audio out, not speech: {}", row_caps(gpt));
        assert_eq!(row_caps(gpt)["eligible"], json!(true), "gpt-audio stays chat eligible");
        assert_eq!(gpt.supports_audio, Some(true), "gpt-audio input audio");
        let plain = by("openai/plain");
        assert!(row_caps(plain).get("audioKind").is_none());
        assert_eq!(row_caps(plain)["eligible"], json!(true));
        assert!(!rows.iter().any(|r| r.model.contains(":batch")), ":batch skipped");
    }

    #[test]
    fn openrouter_nested_architecture_modalities_and_output_modalities() {
        let conn = connection_defaults("openrouter", &ConnectionKind::OpenRouter);
        let payload = json!({"data": [
            {"id":"google/gemini-helium","architecture":{"modality":"text+image+audio+file+video->text",
              "input_modalities":["audio","file","image","text","video"],"output_modalities":["text"]},
             "pricing":{"prompt":"0.000001","completion":"0.000002"}},
            {"id":"google/lyria-4","architecture":{"input_modalities":["text"],"output_modalities":["audio"]},
             "pricing":{"prompt":"0","completion":"0","request":"0.1"}}
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        let gem = rows.iter().find(|r| r.model == "google/gemini-helium").unwrap();
        assert_eq!(gem.supports_vision, Some(true), "image from architecture");
        assert_eq!(gem.supports_document, Some(true), "file -> document");
        assert_eq!(gem.supports_audio, Some(true), "audio from architecture");
        assert_eq!(gem.supports_video, Some(true), "video from architecture");
        let caps = row_caps(gem);
        assert_eq!(caps["inputModalities"], json!(["audio","file","image","text","video"]), "caps input modalities: {caps}");
        assert_eq!(caps["outputModalities"], json!(["text"]), "caps output modalities: {caps}");
        let lyria = rows.iter().find(|r| r.model == "google/lyria-4").unwrap();
        assert_eq!(lyria.supports_vision, Some(false), "explicit false from architecture list");
        assert_eq!(lyria.supports_audio, Some(false), "audio output not input audio");
        assert_eq!(lyria.input_per_m, None, "request-priced has no token input price");
        assert_eq!(lyria.output_per_m, None, "request-priced has no token output price");
        let lc = row_caps(lyria);
        assert_eq!(lc.pointer("/pricing/basis"), Some(&json!("request")), "pricing basis request: {lc}");
        assert_eq!(lc.pointer("/pricing/requestUsd"), Some(&json!(0.1)), "requestUsd: {lc}");
        assert_eq!(lc["outputModalities"], json!(["audio"]));
    }

    #[test]
    fn openrouter_pricing_dynamic_request_free_audio_and_overrides() {
        let conn = connection_defaults("openrouter", &ConnectionKind::OpenRouter);
        let payload = json!({"data": [
            {"id":"openrouter/auto","pricing":{"prompt":"-1","completion":"-1"}},
            {"id":"some/free-model:free","pricing":{"prompt":"0","completion":"0"}},
            {"id":"openai/gpt-audio","architecture":{"output_modalities":["text","audio"]},
             "pricing":{"prompt":"0.0000025","completion":"0.00001","audio":"0.000032","audio_output":"0.000064"}},
            {"id":"img/model","pricing":{"prompt":"0","completion":"0","image_output":"0.02"}},
            {"id":"openai/gpt-6.2-cyber","pricing":{"prompt":"0.00004","completion":"0.0002",
             "overrides":[{"min_prompt_tokens":272000,"prompt":"0.00008","completion":"0.0003"}]}}
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        let by = |m: &str| rows.iter().find(|r| r.model == m).unwrap_or_else(|| panic!("missing {m}"));
        let dynm = by("openrouter/auto");
        assert_eq!(dynm.input_per_m, None, "dynamic negative sentinel rejected");
        assert_eq!(dynm.output_per_m, None);
        assert_eq!(row_caps(dynm).pointer("/pricing/basis"), Some(&json!("dynamic")));
        let free = by("some/free-model:free");
        assert_eq!(free.input_per_m, Some(0.0), "free is real 0.0");
        assert_eq!(free.output_per_m, Some(0.0));
        assert_eq!(row_caps(free).pointer("/pricing/basis"), Some(&json!("free")));
        let gpt = by("openai/gpt-audio");
        assert_eq!(gpt.input_per_m, Some(2.5));
        assert_eq!(gpt.output_per_m, Some(10.0));
        let gc = row_caps(gpt);
        assert_eq!(gc.pointer("/pricing/audioUsd"), Some(&json!(0.000032)), "{gc}");
        assert_eq!(gc.pointer("/pricing/audioOutputUsd"), Some(&json!(0.000064)), "{gc}");
        let img = by("img/model");
        assert_eq!(img.input_per_m, None, "image-priced has no token price");
        assert_eq!(img.output_per_m, None);
        assert_eq!(row_caps(img).pointer("/pricing/basis"), Some(&json!("image")));
        let ov = by("openai/gpt-6.2-cyber");
        assert_eq!(ov.input_per_m, Some(40.0));
        assert_eq!(ov.output_per_m, Some(200.0));
        let steps: Value = serde_json::from_str(ov.price_steps_json.as_deref().unwrap_or("null")).unwrap();
        let step = steps.as_array().and_then(|a| a.iter().find(|s| s["aboveTokens"] == 272000)).expect("override step");
        assert_eq!(step["inputPerM"], json!(80.0), "override input per M: {step}");
        assert_eq!(step["outputPerM"], json!(300.0), "override output per M: {step}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openrouter_refresh_fetches_audio_family_and_merges() {
        // axum mock splits responses by query string.
        let router = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(|uri: axum::http::Uri| async move {
                if uri.query().unwrap_or("").contains("output_modalities=") {
                    axum::Json(json!({"data": [
                        {"id":"elevenlabs/eleven-v4","architecture":{"input_modalities":["text"],"output_modalities":["speech"]},
                         "endpoints":["/api/v1/audio/speech"],"pricing":{"prompt":"0.00004","completion":"0"}},
                        {"id":"openai/plain","architecture":{"input_modalities":["text"],"output_modalities":["text"]},
                         "pricing":{"prompt":"0.000009","completion":"0.000009"}}
                    ]}))
                } else {
                    axum::Json(json!({"data": [
                        {"id":"openai/plain","architecture":{"input_modalities":["text"],"output_modalities":["text"]},
                         "pricing":{"prompt":"0.000001","completion":"0.000002"}}
                    ]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(listener, router).await; });
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut conn = connection_defaults("openrouter", &ConnectionKind::OpenRouter);
        conn.base_url = format!("http://{addr}/v1");
        conn.models_url = format!("http://{addr}/v1/models");
        let svc = service_with(store.clone(), vec![conn]);
        let n = svc.refresh_connection_models("openrouter").await.unwrap();
        assert_eq!(n, 2, "union of default + audio family rows");
        let rows = store.catalog_rows_for_conn("openrouter").unwrap();
        let models: Vec<&str> = rows.iter().map(|r| r.model.as_str()).collect();
        assert!(models.contains(&"openai/plain"), "{models:?}");
        assert!(models.contains(&"elevenlabs/eleven-v4"), "{models:?}");
        let plain = rows.iter().find(|r| r.model == "openai/plain").unwrap();
        assert_eq!(plain.input_per_m, Some(1.0), "duplicate keeps first/default entry price");
        let speech = rows.iter().find(|r| r.model == "elevenlabs/eleven-v4").unwrap();
        assert_eq!(row_caps(speech)["audioKind"], json!("speech"));
        store.shutdown().unwrap();
    }

    #[test]
    fn opencode_zen_in_allowance_poll_set() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let svc = service_with(
            store.clone(),
            vec![
                connection_defaults("opencode-zen", &ConnectionKind::OpenCodeZen),
                connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo),
            ],
        );
        let ids = svc.allowance_connection_ids();
        assert!(ids.contains(&"opencode-zen".to_string()), "zen polled: {ids:?}");
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zen_allowance_parses_payg_entitlement_and_clears_unauthorized() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {"id":"paid-chat","cost":{"text":{"input":{"price":0.042},"output":{"price":0.0}}}},
                    {"id":"deepseek-v4.1-flash-free","cost":{"text":{"input":{"price":0},"output":{"price":0}}}}
                ]
            })))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("opencode-zen", &ConnectionKind::OpenCodeZen);
        conn.meter_url = Some(format!("{}/v1/models", mock.uri()));
        conn.meter_fallback_url = None;
        let zen_key: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> = Arc::new(|id: &str| {
            if id == "opencode-zen" || id == "zen2" {
                Some("sk-zen-test-key".to_string())
            } else {
                None
            }
        });
        let svc = service_with(store.clone(), vec![conn]).with_key_resolver(zen_key.clone());
        assert_eq!(svc.refresh_allowance("opencode-zen").await.unwrap(), 1);
        let rows = store.allowance_rows("opencode-zen").unwrap();
        assert_eq!(rows.len(), 1, "one zen_balance row: {rows:?}");
        assert_eq!(rows[0].window, "zen_balance");
        assert_eq!(rows[0].remaining_pct, Some(0.0), "paid model listing is not funding evidence");
        let raw: Value = serde_json::from_str(rows[0].raw_json.as_deref().unwrap()).unwrap();
        assert_eq!(raw["payg_entitled"], json!(false));
        assert_eq!(raw["paid_model_count"], json!(1));

        // Only free models => not entitled.
        let mock2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id":"deepseek-v4.1-flash-free","cost":{"text":{"input":{"price":0},"output":{"price":0}}}}]
            })))
            .mount(&mock2)
            .await;
        let mut conn2 = connection_defaults("zen2", &ConnectionKind::OpenCodeZen);
        conn2.meter_url = Some(format!("{}/v1/models", mock2.uri()));
        conn2.meter_fallback_url = None;
        let svc2 = service_with(store.clone(), vec![conn2]).with_key_resolver(zen_key);
        assert_eq!(svc2.refresh_allowance("zen2").await.unwrap(), 1);
        let r2 = store.allowance_rows("zen2").unwrap();
        assert_eq!(r2[0].remaining_pct, Some(0.0), "free-only => not entitled");
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zen_keyless_refresh_never_marks_entitled() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id":"paid-chat","cost":{"text":{"input":{"price":0.042},"output":{"price":0.084}}}}]
            })))
            .mount(&mock)
            .await;
        let mut conn = connection_defaults("opencode-zen", &ConnectionKind::OpenCodeZen);
        conn.meter_url = Some(format!("{}/v1/models", mock.uri()));
        conn.meter_fallback_url = None;
        let svc = service_with(store.clone(), vec![conn]);
        assert_eq!(svc.refresh_allowance("opencode-zen").await.unwrap(), 0);
        assert!(store.allowance_rows("opencode-zen").unwrap().is_empty(), "keyless public listing never proves entitlement");
        let reqs = mock.received_requests().await.unwrap_or_default();
        assert!(reqs.is_empty(), "no keyless meter request sent: {reqs:?}");
        store.shutdown().unwrap();
    }

    #[test]
    fn zen_nonfree_rows_gated_and_free_variants_allowed() {
        let conn = connection_defaults("opencode-zen", &ConnectionKind::OpenCodeZen);
        let payload = json!({"data": [
            {"id":"deepseek-v4.1-flash","type":"chat","cost":{"text":{"input":{"price":0.042},"output":{"price":0.084}}}},
            {"id":"deepseek-v4.1-flash-free","type":"chat","cost":{"text":{"input":{"price":0},"output":{"price":0}}}},
            {"id":"jev-1.13-free","type":"decision","api":{"systemone":{"base_url":"https://x"}},
             "cost":{"text":{"input":{"price":0},"output":{"price":0}}}}
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        let paid = rows.iter().find(|r| r.model == "deepseek-v4.1-flash").unwrap();
        let pc = row_caps(paid);
        assert_eq!(pc["zenRequiresBalance"], json!(true), "paid zen flagged: {pc}");
        assert!(!direct_row_ok(paid), "unentitled paid zen row excluded from direct listing");
        let free = rows.iter().find(|r| r.model == "deepseek-v4.1-flash-free").unwrap();
        assert!(row_caps(free).get("zenRequiresBalance").is_none(), "free zen not gated: {}", row_caps(free));
        let decision = rows.iter().find(|r| r.model == "jev-1.13-free").unwrap();
        assert!(row_caps(decision).get("zenRequiresBalance").is_none(), "free decision not gated");
        // Go connection rows are never gated by Zen balance.
        let go = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        let gp = json!({"data":[{"id":"go-chat","type":"chat","cost":{"text":{"input":{"price":0.07},"output":{"price":0.14}}}}]});
        let grows = parse_models_payload(&go, &gp, 42);
        assert!(row_caps(&grows[0]).get("zenRequiresBalance").is_none(), "Go never gated");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zen_allowance_stamps_entitlement_into_catalog_rows() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("opencode-zen", &ConnectionKind::OpenCodeZen);
        let payload = json!({"data": [
            {"id":"paid-chat","type":"chat","context_length":64000,"cost":{"text":{"input":{"price":0.042},"output":{"price":0.084}}}},
            {"id":"free-chat-free","type":"chat","context_length":64000,"cost":{"text":{"input":{"price":0},"output":{"price":0}}}}
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        store.upsert_catalog(rows).unwrap();
        let stored = store.catalog_rows_for_conn("opencode-zen").unwrap();
        let paid_before = stored.iter().find(|r| r.model == "paid-chat").unwrap();
        assert!(crate::catalog::zen_row_restricted(&row_caps(paid_before)), "restricted before entitlement");
        assert!(!direct_row_ok(paid_before), "restricted row excluded before entitlement");
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id":"paid-chat","cost":{"text":{"input":{"price":0.042},"output":{"price":0.084}}}}]
            })))
            .mount(&mock)
            .await;
        let mut conn2 = conn.clone();
        conn2.meter_url = Some(format!("{}/v1/models", mock.uri()));
        conn2.meter_fallback_url = None;
        let key_for: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> =
            Arc::new(|id: &str| (id == "opencode-zen").then(|| "sk-zen-test-key".to_string()));
        let svc = service_with(store.clone(), vec![conn2]).with_key_resolver(key_for);
        svc.set_zen_manual_funded(
            crate::zen_balance::funded_zen_conn_ids(&json!({
                "duskrouter": {"connections": {"opencode-zen": {"type": "opencode-zen", "funded": true}}}
            })),
        );
        assert_eq!(svc.refresh_allowance("opencode-zen").await.unwrap(), 1);
        let stored = store.catalog_rows_for_conn("opencode-zen").unwrap();
        let paid = stored.iter().find(|r| r.model == "paid-chat").unwrap();
        assert!(direct_row_ok(paid), "manual funded unlocks paid row: {}", row_caps(paid));
        let free = stored.iter().find(|r| r.model == "free-chat-free").unwrap();
        assert!(!crate::catalog::zen_row_restricted(&row_caps(free)), "free row never balance-restricted");
        store.shutdown().unwrap();
    }

    #[test]
    fn zen_free_rows_direct_eligible_and_reachable_while_paid_gated() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("opencode-zen", &ConnectionKind::OpenCodeZen);
        let payload = json!({"data": [
            {"id":"deepseek-v4.1-flash", "type":"chat", "context_length":200000,
             "cost":{"text":{"input":{"price":0.042},"output":{"price":0.084}}}},
            {"id":"deepseek-v4.1-flash-free", "type":"chat", "context_length":200000,
             "cost":{"text":{"input":{"price":0},"output":{"price":0}}}},
            {"id":"muse-ember-1.1-free", "type":"chat", "context_length":200000,
             "cost":{"text":{"input":{"price":0},"output":{"price":0}}}}
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        let free_ds = rows.iter().find(|r| r.model == "deepseek-v4.1-flash-free").unwrap();
        let free_muse = rows.iter().find(|r| r.model == "muse-ember-1.1-free").unwrap();
        let paid = rows.iter().find(|r| r.model == "deepseek-v4.1-flash").unwrap();
        assert!(!free_ds.opencode_only, "Zen -free model must not be forced opencode_only");
        assert!(!free_muse.opencode_only, "Zen -free model must not be forced opencode_only");
        assert!(direct_row_ok(free_ds), "Zen -free row direct-eligible: {}", row_caps(free_ds));
        assert!(direct_row_ok(free_muse), "Zen -free row direct-eligible: {}", row_caps(free_muse));
        assert!(!direct_row_ok(paid), "unfunded paid Zen stays gated: {}", row_caps(paid));
        store.upsert_catalog(rows).unwrap();
        let svc = CatalogService::new(store.clone(), vec![conn]);
        let zen_models = svc.models_by_conn().remove("opencode-zen").unwrap_or_default();
        assert!(
            zen_models.contains(&"deepseek-v4.1-flash-free".to_string()),
            "models_by_conn must include Zen deepseek -free: {zen_models:?}"
        );
        assert!(
            zen_models.contains(&"muse-ember-1.1-free".to_string()),
            "models_by_conn must include Zen muse -free: {zen_models:?}"
        );
        assert!(
            !zen_models.contains(&"deepseek-v4.1-flash".to_string()),
            "unfunded paid Zen stays out of models_by_conn: {zen_models:?}"
        );
        let mut ids = std::collections::HashSet::new();
        ids.insert("opencode-zen".to_string());
        svc.set_zen_manual_funded(ids);
        let funded = svc.models_by_conn().remove("opencode-zen").unwrap_or_default();
        assert!(
            funded.contains(&"deepseek-v4.1-flash".to_string()),
            "funded Zen includes paid row: {funded:?}"
        );
        store.shutdown().unwrap();
    }

    #[test]
    fn zen_manual_funded_flag_unlocks_paid_rows_by_default() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("opencode-zen", &ConnectionKind::OpenCodeZen);
        let payload = json!({"data": [
            {"id":"paid-chat","type":"chat","context_length":64000,"cost":{"text":{"input":{"price":0.042},"output":{"price":0.084}}}},
            {"id":"free-chat-free","type":"chat","context_length":64000,"cost":{"text":{"input":{"price":0},"output":{"price":0}}}}
        ]});
        let rows = parse_models_payload(&conn, &payload, 42);
        store.upsert_catalog(rows).unwrap();
        let paid_before = store
            .catalog_rows_for_conn("opencode-zen")
            .unwrap()
            .into_iter()
            .find(|r| r.model == "paid-chat")
            .unwrap();
        assert!(!direct_row_ok(&paid_before), "unfunded paid zen excluded");
        let svc = CatalogService::new(store.clone(), vec![conn]);
        let mut ids = std::collections::HashSet::new();
        ids.insert("opencode-zen".to_string());
        svc.set_zen_manual_funded(ids);
        let paid_after = store
            .catalog_rows_for_conn("opencode-zen")
            .unwrap()
            .into_iter()
            .find(|r| r.model == "paid-chat")
            .unwrap();
        assert!(
            direct_row_ok(&paid_after),
            "manual funded flag includes paid zen by default: {}",
            row_caps(&paid_after)
        );
        let free_after = store
            .catalog_rows_for_conn("opencode-zen")
            .unwrap()
            .into_iter()
            .find(|r| r.model == "free-chat-free")
            .unwrap();
        assert!(
            !crate::catalog::zen_row_restricted(&row_caps(&free_after)),
            "free row is never balance-restricted"
        );
        store.shutdown().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zen_paid_listing_does_not_fund_without_manual_flag() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn0 = connection_defaults("opencode-zen", &ConnectionKind::OpenCodeZen);
        let payload = json!({"data": [
            {"id":"paid-chat","type":"chat","context_length":64000,"cost":{"text":{"input":{"price":0.042},"output":{"price":0.084}}}},
            {"id":"free-chat-free","type":"chat","context_length":64000,"cost":{"text":{"input":{"price":0},"output":{"price":0}}}}
        ]});
        store
            .upsert_catalog(parse_models_payload(&conn0, &payload, 42))
            .unwrap();
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id":"paid-chat","cost":{"text":{"input":{"price":0.042},"output":{"price":0.084}}}}]
            })))
            .mount(&mock)
            .await;
        let mut conn = conn0.clone();
        conn.meter_url = Some(format!("{}/v1/models", mock.uri()));
        conn.meter_fallback_url = None;
        let key_for: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> =
            Arc::new(|id: &str| (id == "opencode-zen").then(|| "sk-zen-test-key".to_string()));
        let svc = service_with(store.clone(), vec![conn]).with_key_resolver(key_for);
        assert_eq!(svc.refresh_allowance("opencode-zen").await.unwrap(), 1);
        let paid_raw = store
            .catalog_rows_for_conn("opencode-zen")
            .unwrap()
            .into_iter()
            .find(|r| r.model == "paid-chat")
            .unwrap();
        assert!(
            zen_row_restricted(&row_caps(&paid_raw)),
            "keyed paid listing must not fund paid Zen without funded:true: {}",
            row_caps(&paid_raw)
        );
        assert!(!direct_row_ok(&paid_raw), "unfunded paid Zen stays excluded");
        let doc = json!({"duskrouter":{"connections":{"opencode-zen":{"type":"opencode-zen","funded":true}}}});
        svc.set_zen_manual_funded(crate::zen_balance::funded_zen_conn_ids(&doc));
        let paid = store
            .catalog_rows_for_conn("opencode-zen")
            .unwrap()
            .into_iter()
            .find(|r| r.model == "paid-chat")
            .unwrap();
        assert!(direct_row_ok(&paid), "funded:true includes paid Zen: {}", row_caps(&paid));
        store.shutdown().unwrap();
    }

    #[test]
    fn zen_manual_funded_override_is_static_and_resets_on_unfund() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let conn = connection_defaults("opencode-zen", &ConnectionKind::OpenCodeZen);
        let payload = json!({"data": [
            {"id":"paid-chat","type":"chat","context_length":64000,"cost":{"text":{"input":{"price":0.042},"output":{"price":0.084}}}},
            {"id":"free-chat-free","type":"chat","context_length":64000,"cost":{"text":{"input":{"price":0},"output":{"price":0}}}}
        ]});
        store.upsert_catalog(parse_models_payload(&conn, &payload, 42)).unwrap();
        let svc = CatalogService::new(store.clone(), vec![conn]);
        let mut ids = std::collections::HashSet::new();
        ids.insert("opencode-zen".to_string());
        svc.set_zen_manual_funded(ids);
        // Age the entitlement stamp past the 240s freshness window.
        let mut aged = store.catalog_rows_for_conn("opencode-zen").unwrap();
        for r in aged.iter_mut().filter(|r| r.model == "paid-chat") {
            let mut caps = row_caps(r);
            caps["zenEntitledAt"] = json!(free_now_ms() - 300_000);
            r.caps_extra_json = Some(caps.to_string());
        }
        store.upsert_catalog(aged).unwrap();
        let paid = store
            .catalog_rows_for_conn("opencode-zen")
            .unwrap()
            .into_iter()
            .find(|r| r.model == "paid-chat")
            .unwrap();
        assert!(
            direct_row_ok(&paid),
            "manual funded override must not decay past 240s: {}",
            row_caps(&paid)
        );
        // funded true -> false: previously stamped rows become non-entitled immediately.
        svc.set_zen_manual_funded(std::collections::HashSet::new());
        let paid = store
            .catalog_rows_for_conn("opencode-zen")
            .unwrap()
            .into_iter()
            .find(|r| r.model == "paid-chat")
            .unwrap();
        assert!(
            zen_row_restricted(&row_caps(&paid)),
            "unfunding must restrict previously stamped rows: {}",
            row_caps(&paid)
        );
        assert!(!direct_row_ok(&paid));
        store.shutdown().unwrap();
    }

    #[test]
    fn candidate_for_row_marks_unfunded_paid_zen_ineligible() {
        let caps = json!({
            "api": "chat-completions",
            "apiSource": "provider",
            "apiUnknown": false,
            "eligible": true,
            "zenRequiresBalance": true
        });
        let row = CatalogRow {
            conn: "opencode-zen".into(),
            model: "paid-chat".into(),
            context_window: Some(64_000),
            max_output_tokens: Some(8192),
            dialect: Some("openai".into()),
            caps_extra_json: Some(caps.to_string()),
            ..Default::default()
        };
        let cand = candidate_for_row(&row);
        assert!(
            !crate::failover::candidate_eligible(&cand),
            "unfunded paid Zen catalog candidate must be ineligible: {:?}",
            cand.meta
        );
        let mut entitled = row.clone();
        let mut ecaps = caps;
        ecaps["zenEntitled"] = json!(true);
        ecaps["zenEntitledAt"] = json!(free_now_ms());
        entitled.caps_extra_json = Some(ecaps.to_string());
        let cand2 = candidate_for_row(&entitled);
        assert!(
            crate::failover::candidate_eligible(&cand2),
            "freshly entitled paid Zen catalog candidate stays eligible: {:?}",
            cand2.meta
        );
    }

    #[test]
    fn gui_catalog_row_view_contract_fields() {
        let mut row = crate::store::CatalogRow::default();
        row.conn = "zen".to_string();
        row.model = "paid-chat".to_string();
        row.caps_extra_json = Some(json!({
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
        let v = crate::gui::catalog_row_view(&row);
        assert_eq!(v["audioKind"], "speech");
        assert_eq!(v["inputModalities"], json!(["text", "audio"]));
        assert_eq!(v["outputModalities"], json!(["speech"]));
        assert_eq!(v["effortVariants"], json!(["low", "medium", "high"]));
        assert_eq!(v["priceBasis"], "request");
        assert_eq!(v["pricingLabel"], "$0.10 / request");
        assert_eq!(v["zenRestricted"], true, "unentitled non-free zen row flagged");
        let mut free = crate::store::CatalogRow::default();
        free.conn = "zen".to_string();
        free.model = "free-chat-free".to_string();
        free.caps_extra_json = Some(json!({
            "eligible": true, "api": "chat-completions",
            "pricing": {"basis": "free"}
        }).to_string());
        let fv = crate::gui::catalog_row_view(&free);
        assert_eq!(fv["zenRestricted"], false);
        assert_eq!(fv["priceBasis"], "free");
        assert_eq!(fv["pricingLabel"], "");
    }
}
