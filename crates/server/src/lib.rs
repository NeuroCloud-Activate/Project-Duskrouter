#![recursion_limit = "256"]

//! DuskRouter server library.
//!
//! Task 2 provides the provider-agnostic HTTP skeleton only: a plain
//! `/healthz` endpoint, a readiness endpoint, and the `healthcheck` URL
//! mapping. Tasks 9/10 wire the proxy surface here (security headers,
//! 32 MiB body cap before auth, Host guard, bearer/CSRF auth,
//! `POST /v1/chat/completions`, `GET /v1/models` + `/models` alias,
//! `GET /v1/models/{id}`) without touching the health contract.

use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

pub mod adapter;
pub mod acp_client;
pub mod anthropic;
pub mod audio;
pub mod analytics;
pub mod api;
pub mod auth;
pub mod benchmarks;
pub mod calibration;
pub mod catalog;
pub mod claude_sidecar;
pub mod config_store;
pub mod connections;
pub mod context_fit;
pub mod decision_models;
pub mod embeddings;
pub mod failover;
pub mod gui;
pub mod grouping;
pub mod jev;
pub mod keys;
pub mod limits;
pub mod mcp;
pub mod pipeline;
pub mod pricing;
pub mod probes;
pub mod proxy;
pub mod quality;
pub mod repair;
pub mod redact;
pub mod rest;
pub mod sessions;
pub mod session_alias;
pub mod ssrf;
pub mod store;
pub mod systemone;
pub mod upstream;
pub mod weight_view;
pub mod zen_balance;

struct StateInner {
    ready: AtomicBool,
    config: arc_swap::ArcSwap<serde_json::Value>,
    runtime: proxy::ProxyRuntimeSwap,
    /// Task 22 auth service (absent = legacy/dev mode: static
    /// verifier, no `/api` identity enforcement).
    auth: std::sync::Mutex<Option<std::sync::Arc<auth::AuthService>>>,
    /// B39 reload fingerprint: the (JEV settings + connections)
    /// sub-document the live `rt.jev` / `rt.catalog` were built from.
    /// `set_config_value` compares it per save and rebuilds only on
    /// change, so unrelated saves keep the JEV client cache. Behind a
    /// mutex because saves serialize on the auth lock anyway; the
    /// read/compare path stays off the request hot path.
    engine_fp: std::sync::Mutex<Option<serde_json::Value>>,
    /// B46: per-router `PurposePatterns` cache (compiled regexes are
    /// ~5ms to rebuild; they were rebuilt on EVERY chat request).
    /// Keyed by router_key; cleared wholesale by `set_config_value`
    /// so GUI/API saves still apply live on the next request.
    patterns: std::sync::Mutex<std::collections::HashMap<String, Arc<pipeline::PurposePatterns>>>,
    /// I5: bound on concurrently BUFFERED request bodies (the 32 MiB
    /// cap middleware runs before auth, so unauthenticated floods
    /// could otherwise pin unbounded memory under mem_limit).
    body_permits: Arc<tokio::sync::Semaphore>,
    /// Held frozen bodies across the handler future, capped in bytes
    /// (4 x 32 MiB): the buffering permits above are released at the
    /// freeze point so streaming does not queue (B55), and this is
    /// what still bounds total memory held after freeze.
    held_bytes_permits: Arc<tokio::sync::Semaphore>,
    /// Live poller handles spawned for the current catalog
    /// (allowance + price). A config-save rebuild aborts the
    /// superseded catalog's pollers and respawns for the new one,
    /// so removed connections stop and added ones start polling
    /// without a restart.
    poller_handles: std::sync::Mutex<Vec<tokio::task::AbortHandle>>,
    /// Quality scoring (background): sender + store + handle. Built once
    /// in `with_live_engine`; absent in legacy/test mode (no-op enqueue).
    quality_sender: std::sync::Mutex<Option<Arc<quality::QualitySender>>>,
    quality_store: std::sync::Mutex<Option<Arc<quality::QualityStore>>>,
    quality_judge: std::sync::Mutex<Option<Arc<quality::LocalQualityJudge>>>,
    /// Cloudflare Access RS256 key cache (kid -> n/e) + fetch instant.
    cf_access_keys: std::sync::Mutex<Option<(std::time::Instant, Vec<auth::CfAccessKey>)>>,
    /// Outbound session-id alias store (deterministic, persisted, reversible).
    /// Ephemeral by default; replaced with the DB-backed store in
    /// `try_with_data_dir`. Behind a mutex because `StateInner` is shared
    /// through one `Arc` (same convention as `auth` above).
    aliases: std::sync::Mutex<Arc<session_alias::SessionAliasStore>>,
    /// Test-only override for the Access certs URL (wiremock stand-in).
    #[cfg(test)]
    cf_access_certs_url_override: std::sync::Mutex<Option<String>>,
}



impl std::fmt::Debug for StateInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StateInner(..)")
    }
}

/// Shared application state.
#[derive(Clone, Debug)]
pub struct AppState {
    inner: Arc<StateInner>,
}

/// Post-refresh migration sequence: grouped-key tier migration FIRST
/// (clears `shareGroups`), then share-group seeding (cannot re-add
/// conn-ref groups after the clear; bare ladders yield none).
pub(crate) fn apply_catalog_post_refresh_migrations(
    doc: &serde_json::Value,
    by_conn: &std::collections::BTreeMap<String, Vec<String>>,
) -> (serde_json::Value, bool) {
    let (mut migrated, changed) = crate::config_store::migrate_router_tiers_to_grouped_keys(doc, by_conn);
    crate::config_store::seed_share_groups_from_connections(&mut migrated, by_conn);
    let any_changed = changed || migrated != *doc;
    (migrated, any_changed)
}

impl AppState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(StateInner {
                ready: AtomicBool::new(false),
                config: arc_swap::ArcSwap::from_pointee(serde_json::json!({})),
                runtime: arc_swap::ArcSwap::from_pointee(proxy::ProxyRuntime::default()),
                auth: std::sync::Mutex::new(None),
                engine_fp: std::sync::Mutex::new(None),
                patterns: std::sync::Mutex::new(std::collections::HashMap::new()),
                body_permits: Arc::new(tokio::sync::Semaphore::new(
                    proxy::BODY_BUFFERING_PERMITS,
                )),
                held_bytes_permits: Arc::new(tokio::sync::Semaphore::new(
                    proxy::HELD_BYTES_CAP,
                )),
                poller_handles: std::sync::Mutex::new(Vec::new()),
                quality_sender: std::sync::Mutex::new(None),
                quality_store: std::sync::Mutex::new(None),
                quality_judge: std::sync::Mutex::new(None),
                cf_access_keys: std::sync::Mutex::new(None),
                aliases: std::sync::Mutex::new(Arc::new(
                    session_alias::SessionAliasStore::ephemeral(),
                )),
                #[cfg(test)]
                cf_access_certs_url_override: std::sync::Mutex::new(None),
            }),
        }
    }

    pub fn mark_ready(&self) {
        self.inner.ready.store(true, Ordering::Release);
    }

    pub fn is_ready(&self) -> bool {
        if self.inner.ready.load(Ordering::Acquire) {
            return true;
        }
        let Some(svc) = self.auth_service() else {
            return false;
        };
        !svc.needs_setup() && !self.config_value().is_null()
    }

    /// Current merged-config snapshot (lock-free).
    pub fn config_value(&self) -> Arc<serde_json::Value> {
        self.inner.config.load_full()
    }

    pub fn set_config_value(&self, value: serde_json::Value) {
        // B39 choke point: every save path (api.rs PUT/reset/restore,
        // gui.rs persist) funnels here. Store first so readers see the
        // new doc immediately, then rebuild the live engine pieces
        // (JEV client + catalog) only when the fields they were built
        // from changed — unrelated saves keep the JEV cache.
        self.inner.config.store(Arc::new(value.clone()));
        // B46: config save invalidates the per-router pattern cache
        // (titlePatterns etc. must apply live on the next request).
        self.inner
            .patterns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.reload_engine_if_needed(&value);
    }

    /// Fingerprint of the sub-document the live engine pieces are
    /// built from: JEV settings block + connections map. Two saves
    /// with equal fingerprints share one engine build.
    fn engine_fingerprint(doc: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "duskrouter": {
                "jevUrl": doc.pointer("/duskrouter/jevUrl").cloned().unwrap_or(serde_json::Value::Null),
                "jevProvider": doc.pointer("/duskrouter/jevProvider").cloned().unwrap_or(serde_json::Value::Null),
                "jevName": doc.pointer("/duskrouter/jevName").cloned().unwrap_or(serde_json::Value::Null),
                "jevEnabled": doc.pointer("/duskrouter/jevEnabled").cloned().unwrap_or(serde_json::Value::Null),
                "jevModel": doc.pointer("/duskrouter/jevModel").cloned().unwrap_or(serde_json::Value::Null),
                "jevTimeoutMs": doc.pointer("/duskrouter/jevTimeoutMs").cloned().unwrap_or(serde_json::Value::Null),
                "jevMaxInFlight": doc.pointer("/duskrouter/jevMaxInFlight").cloned().unwrap_or(serde_json::Value::Null),
                "allowRemoteJev": doc.pointer("/duskrouter/allowRemoteJev").cloned().unwrap_or(serde_json::Value::Null),
                "jevStruggle": doc.pointer("/duskrouter/jevStruggle").cloned().unwrap_or(serde_json::Value::Null),
                "jevQuality": doc.pointer("/duskrouter/jevQuality").cloned().unwrap_or(serde_json::Value::Null),
                "jevFallbacks": doc.pointer("/duskrouter/jevFallbacks").cloned().unwrap_or(serde_json::Value::Null),
            "routers": doc.pointer("/duskrouter/routers").cloned().unwrap_or(serde_json::Value::Null),
                "quality": doc.pointer("/duskrouter/quality").cloned().unwrap_or(serde_json::Value::Null),
                "connections": doc.pointer("/duskrouter/connections").cloned().unwrap_or(serde_json::Value::Null),
            },
        })
    }

    /// Force one live-engine rebuild from the current snapshot even when
    /// the config fingerprint is unchanged. A judge-key-only save changes
    /// no config field, so nothing else would rebuild `rt.jev`.
    pub fn force_reload_engine(&self) {
        let doc = self.config_value();
        let Some(svc) = self.auth_service() else {
            return;
        };
        let Some(built) = build_live_engine(&doc, &svc) else {
            return;
        };
        let catalog = built.catalog.clone();
        self.with_runtime_updates(move |rt| {
            rt.jev = built.jev;
            rt.catalog = Some(catalog.clone());
        });
        self.proxy_runtime().adapter.set_catalog(built.catalog.clone());
        self.restart_pollers_for(&built.catalog);
        let fp = Self::engine_fingerprint(&doc);
        let mut slot = self.inner.engine_fp.lock().unwrap_or_else(|p| p.into_inner());
        *slot = Some(fp);
    }

    /// Abort pollers bound to the superseded catalog and spawn fresh
    /// ones for `catalog` (which re-read membership each tick, so
    /// later adds/removes take effect without another restart).
    /// No-op outside a tokio runtime (sync tests keep manual refresh).
    fn restart_pollers_for(&self, catalog: &Arc<catalog::CatalogService>) {
        let mut slot = self
            .inner
            .poller_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for h in slot.drain(..) {
            h.abort();
        }
        // Unit tests: never install live-network pollers or the
        // post-refresh migration hook (cfg(test) keeps manual
        // refresh) — a background live-catalog fetch would rewrite
        // the test's own stored config mid-run.
        #[cfg(not(test))]
        if tokio::runtime::Handle::try_current().is_ok() {
            let ids = catalog.connection_ids();
            // Task B background seeding: after each background models
            // pass, extend share groups union-only from the refreshed
            // catalog (mirrors api.rs `seed_after_catalog_refresh` +
            // `persist_doc_value`: clone serving doc, seed, persist
            // only when changed; idempotent on re-run).
            {
                let state = self.clone();
                let cat = catalog.clone();
                catalog.set_post_refresh_hook(std::sync::Arc::new(move || {
                    let mut doc = state.config_value().as_ref().clone();
                    let before = doc.clone();
                    // Background hook: groups-only. Filling empty tiers is manual
                    // refresh/create semantics (api.rs) only; a background tick must
                    // never silently invent a user ladder.
                    let by_conn = cat.models_by_conn();
                    let (migrated_doc, _) = apply_catalog_post_refresh_migrations(&doc, &by_conn);
                    doc = migrated_doc;
                    if doc != before {
                        // Race re-check (fixwave Important #1a): a
                        // concurrent user save since the clone must
                        // not be clobbered — bail, no write, no serve.
                        if state.config_value().as_ref() != &before {
                            return;
                        }
                        if let Some(svc) = state.auth_service() {
                            let text = serde_json::to_string_pretty(&doc).unwrap_or_default();
                            let dir = svc.data_dir().to_path_buf();
                            if let Err(e) = crate::config_store::save_atomic(&dir, &text) {
                                tracing::warn!(error = %e, "background share-group seeding: config save failed");
                                return;
                            }
                            // Validation only (fixwave Important #1c) +
                            // SEC2 B1/B2: serve the SEEDED *gated* doc
                            // actually on disk so disk == memory and a
                            // secret-named field stripped by the write
                            // gate never re-enters the live snapshot.
                            let disk_text = std::fs::read_to_string(
                                dir.join("config.json"),
                            )
                            .unwrap_or(text);
                            if let Err(e) = crate::config_store::build_runtime(&disk_text) {
                                tracing::warn!(error = %e, "background share-group seeding: seeded doc failed validation; not persisting/serving");
                                return;
                            }
                            let served = serde_json::from_str::<serde_json::Value>(
                                &disk_text,
                            )
                            .unwrap_or(doc);
                            state.set_config_value(served);
                        } else {
                            state.set_config_value(doc);
                        }
                    }
                }));
            }
            let allow = catalog.clone().spawn_allowance_poller(ids.clone());
            slot.push(allow.abort_handle());
            let models = catalog.clone().spawn_models_poller(ids.clone());
            slot.push(models.abort_handle());
            let price = catalog.clone().spawn_price_poller(ids);
            slot.push(price.abort_handle());
            let probes = probes::spawn_probe_poller(
                catalog.clone(),
                std::sync::Arc::new(probes::ProbeScheduler::new()),
                self.clone(),
            );
            slot.push(probes.abort_handle());
            let repair_ttft = repair::spawn_repair_ttft_poller(self.clone());
            slot.push(repair_ttft.abort_handle());
        }
    }

    /// Rebuild `rt.jev` / `rt.catalog` from `doc` when the engine was
    /// never built or its fingerprint changed. No-op without an auth
    /// service (legacy/test mode keeps its injected seams untouched).
    /// A failed parse leaves the previous engine in place — the save
    /// itself already validated the doc at its own layer.
    fn reload_engine_if_needed(&self, doc: &serde_json::Value) {
        let Some(svc) = self.auth_service() else {
            return;
        };
        let fp = Self::engine_fingerprint(doc);
        {
            let cur = self
                .inner
                .engine_fp
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(prev) = cur.as_ref() {
                let needs = *prev != fp;
                if !needs {
                    return;
                }
            }
        }
        let Some(built) = build_live_engine(doc, &svc) else {
            return;
        };
        let catalog = built.catalog.clone();
        if let Some(settings) = config_store::build_runtime(&doc.to_string()).ok().map(|r| r.duskrouter) {
            let w = settings.jev_quality.clone().unwrap_or_default();
            if let Some(j) = self.inner.quality_judge.lock().unwrap_or_else(|p| p.into_inner()).clone() {
                j.update_wording(w);
            }
        }
        self.with_runtime_updates(move |rt| {
            rt.jev = built.jev;
            rt.catalog = Some(catalog.clone());
        });
        self.proxy_runtime().adapter.set_catalog(built.catalog.clone());
        // Abort the superseded catalog's pollers and respawn for the
        // rebuilt one (its book starts empty; the new price poller's
        // first/immediate pass re-prices post-save decisions).
        self.restart_pollers_for(&built.catalog);
        let mut slot = self
            .inner
            .engine_fp
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *slot = Some(fp);
    }

    /// Cached `PurposePatterns` for `router_key` (B46): compiled once
    /// per config generation; `set_config_value` clears the cache on
    /// every save. Lock is held only for the map touch (build happens
    /// outside via double-check), never across an await.
    pub fn patterns_for(&self, router_key: &str) -> Arc<pipeline::PurposePatterns> {
        {
            let cache = self
                .inner
                .patterns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(hit) = cache.get(router_key) {
                return hit.clone();
            }
        }
        let built = Arc::new(pipeline::PurposePatterns::from_config(
            &self.config_value(),
            router_key,
        ));
        let mut cache = self
            .inner
            .patterns
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        cache.entry(router_key.to_string()).or_insert_with(|| built.clone()).clone()
    }

    /// Semaphore for concurrently buffered bodies (I5). 4 x 32 MiB =
    /// 128 MiB worst-case buffering, inside the 256m mem_limit; the
    /// 5th concurrent body waits instead of allocating. Released at
    /// the freeze point (B55) so streaming handlers do not queue
    /// behind it.
    pub fn body_permits(&self) -> Arc<tokio::sync::Semaphore> {
        self.inner.body_permits.clone()
    }

    /// Byte-capped semaphore for frozen bodies held across the
    /// handler future. Total held is capped at 4 x 32 MiB = 128 MiB
    /// regardless of how many handlers run past the freeze point;
    /// small bodies share it without queuing.
    pub fn held_bytes_permits(&self) -> Arc<tokio::sync::Semaphore> {
        self.inner.held_bytes_permits.clone()
    }

    /// Current proxy hook snapshot (lock-free).
    pub fn proxy_runtime(&self) -> Arc<proxy::ProxyRuntime> {
        self.inner.runtime.load_full()
    }

    pub fn set_proxy_runtime(&self, runtime: proxy::ProxyRuntime) {
        self.inner.runtime.store(Arc::new(runtime));
    }

    fn with_runtime_updates(&self, mutator: impl FnOnce(&mut proxy::ProxyRuntime)) -> Self {
        let current = self.proxy_runtime();
        let mut next = (*current).clone();
        mutator(&mut next);
        self.set_proxy_runtime(next);
        self.clone()
    }

    /// Cached Cloudflare Access keys, if fresh (within TTL). `None`
    /// forces a refetch by the middleware (cold cache or key rotation).
    pub fn cf_access_keys_cached(&self) -> Option<Vec<auth::CfAccessKey>> {
        let guard = self
            .inner
            .cf_access_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some((at, keys)) if at.elapsed() < auth::CF_ACCESS_KEYS_TTL => Some(keys.clone()),
            _ => None,
        }
    }

    /// Store freshly fetched Access keys with the fetch instant.
    pub fn store_cf_access_keys(&self, keys: Vec<auth::CfAccessKey>) {
        let mut guard = self
            .inner
            .cf_access_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *guard = Some((std::time::Instant::now(), keys));
    }

    /// Test-only: point the Access certs fetch at a local stand-in.
    #[cfg(test)]
    pub fn set_cf_access_certs_url_override(&self, url: Option<String>) {
        let mut guard = self
            .inner
            .cf_access_certs_url_override
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *guard = url;
    }

    #[cfg(test)]
    pub fn cf_access_certs_url_override(&self) -> Option<String> {
        self.inner
            .cf_access_certs_url_override
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn with_config_value(self, value: serde_json::Value) -> Self {
        self.set_config_value(value);
        self
    }

    pub fn with_config_for_pricing(self, _config: serde_json::Value) -> Self {
        self
    }

    pub fn with_api_keys(self, keys: Vec<proxy::KeyEntry>) -> Self {
        self.with_runtime_updates(move |rt| {
            rt.verifier = Arc::new(proxy::StaticKeysVerifier(keys));
        })
    }

    pub fn with_csrf_token(self, token: impl Into<String>) -> Self {
        let token = token.into();
        self.with_runtime_updates(move |rt| {
            rt.csrf_tokens.push(token);
        })
    }

    pub fn with_upstream_dyn(
        self,
        upstream: Arc<dyn upstream::DynUpstreamClient>,
    ) -> Self {
        self.with_runtime_updates(move |rt| {
            rt.upstream = Some(upstream);
        })
    }

    pub fn with_pricer(self, pricer: Arc<dyn upstream::UsageCostHook>) -> Self {
        self.with_runtime_updates(move |rt| {
            rt.pricer = pricer;
        })
    }

    pub fn with_budget_checker(
        self,
        budget: Arc<dyn pipeline::BudgetChecker>,
    ) -> Self {
        self.with_runtime_updates(move |rt| {
            rt.budget = budget;
        })
    }

    pub fn with_observer(self, observer: Arc<dyn upstream::StreamObserver>) -> Self {
        self.with_runtime_updates(move |rt| {
            rt.observer = observer;
        })
    }

    /// Configured Task 22 auth service, if any.
    /// Quality queue sender (background scoring); `None` in legacy/test mode.
    pub fn quality_sender(&self) -> Option<Arc<quality::QualitySender>> {
        self.inner.quality_sender.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn quality_store(&self) -> Option<Arc<quality::QualityStore>> {
        self.inner.quality_store.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn auth_service(&self) -> Option<Arc<auth::AuthService>> {
        self.inner
            .auth
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Outbound session-id alias store (deterministic, reversible).
    pub fn aliases(&self) -> Arc<session_alias::SessionAliasStore> {
        Arc::clone(
            &self
                .inner
                .aliases
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        )
    }

    /// Wire a store-backed alias store (called once at data-dir open).
    pub fn with_alias_store(self, aliases: Arc<session_alias::SessionAliasStore>) -> Self {
        {
            let mut slot = self.inner.aliases.lock().unwrap_or_else(|p| p.into_inner());
            *slot = aliases;
        }
        self
    }

    /// Wire a real auth service (Task 22): replaces the test seams
    /// (`StaticKeysVerifier` / `NoopBudgetChecker`) with the
    /// store-backed verifier + budget checker, and registers the
    /// service's inner CSRF token for the legacy `/api` gate.
    pub fn with_auth_service(self, svc: Arc<auth::AuthService>) -> Self {
        let keys = Arc::clone(svc.keys());
        let inner_csrf = svc.inner_csrf.clone();
        let verifier_svc = Arc::clone(&svc);
        let next = self.with_runtime_updates(move |rt| {
            rt.verifier = Arc::new(auth::MasterAwareVerifier { svc: verifier_svc });
            rt.budget = Arc::new(keys::StoreBudgetChecker { keys });
            if !rt.csrf_tokens.iter().any(|t| t == &inner_csrf) {
                rt.csrf_tokens.push(inner_csrf);
            }
        });
        {
            let mut slot = next.inner.auth.lock().unwrap_or_else(|p| p.into_inner());
            *slot = Some(svc);
        }
        next
    }

    /// Wire the live B20 engine (sessions/JEV/adapter/store/catalog)
    /// over an already-open auth service. `with_data_dir` calls this;
    /// tests without a data dir keep the legacy ladder walk.
    /// Hourly retention sweep: same newest-100k prune as boot, on a
    /// plain thread (store writer ack is blocking; never on async hot path).
    pub(crate) fn spawn_periodic_retention_prune(store: Arc<store::Store>) {
        let _ = std::thread::Builder::new()
            .name("duskrouter-retention-prune".to_owned())
            .spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
                let cutoff = (crate::upstream::now_ms() as i64) - 365 * 86_400_000;
                let _ = store.retention_prune(100_000);
                let _ = store.rollup_retention_prune(cutoff);
            });
    }

    /// Records review C2: idle-close tick (60s) over sessions
    /// idle past `IDLE_CLOSE_THRESHOLD_MS`. Plain thread like
    /// retention: the store writer ack is blocking and must never
    /// run on the async hot path. The thread lives for the
    /// process (same posture as retention prune).
    pub(crate) fn spawn_periodic_idle_close(sessions: Arc<sessions::SessionStore>) {
        let _ = std::thread::Builder::new()
            .name("duskrouter-idle-close".to_owned())
            .spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
                let now = crate::upstream::now_ms();
                let _ = sessions.close_idle(sessions::IDLE_CLOSE_THRESHOLD_MS, now);
                let _ = sessions.sweep(now);
            });
    }

    pub fn with_live_engine(self, dir: &std::path::Path, svc: Arc<auth::AuthService>) -> Self {
        let store = svc.store().clone();
        let persister = Arc::new(sessions::SqliteSessionPersister::new(
            dir.join(store::DB_FILE),
        ));
        let sessions = Arc::new(sessions::SessionStore::with_persister(Some(persister)));
        // Slice 2 (FR3-G1a): eviction-close hook — sweep closes any
        // non-empty pending turn through the store writer before the
        // entry drops (TTL and 10k-cap both). Idempotent close.
        {
            let hook_store = store.clone();
            sessions.set_close_hook(Some(Arc::new(move |row: store::TaskRollupRow| {
                let _ = hook_store.record_task_rollup(row);
            })));
            // Slice 2 retention: decisions newest 100k (config
            // `retentionRows`, default 100_000); rollups 365 days by
            // closed_ts. Batched writer pruning, off hot path. Actual
            // sweep cadence is slice-3 maintenance; defaults wired now
            // so the cap is enforced from first boot. (`settings` is
            // built below from the seeded doc; retention below uses
            // the default constant — config value applies next boot
            // once settings exists. No —: settings is in scope here
            // only after build; keep default 100_000.)
            let _ = store.retention_prune(100_000);
            let cutoff = (crate::upstream::now_ms() as i64) - 365 * 86_400_000;
            let _ = store.rollup_retention_prune(cutoff);
            // Boot prune alone lets a never-restarted container grow past
            // the cap unbounded: re-run hourly (writer-thread job, off hot path).
            Self::spawn_periodic_retention_prune(store.clone());
            // Records review C2: abandoned/interrupted tasks must
            // close in live use, not only at the next JEV boundary
            // or 24h eviction. A plain thread ticks `close_idle`
            // (same close hook as eviction, no eviction itself)
            // so a session idle past the threshold lands its
            // rollup while its pin survives a later resume.
            // Shutdown closes everything still pending.
            Self::spawn_periodic_idle_close(sessions.clone());
        }
        // §33/§26 seeded routers: engine config reads the seeded path
        // (`load_dir` inserts `auto.routers` on first run) so
        // `auto.routers.lead-agent-router` resolves even when
        // `config.json` never declared routers. `config.json` itself is
        // never rewritten here; the seeded doc lives in the snapshot.
        let seeded = config_store::load_dir(dir)
            .map(|r| r.merged)
            .unwrap_or_else(|_| (*self.config_value()).clone());
        self.set_config_value(seeded.clone());
        let merged = seeded;
        let built = config_store::build_runtime(&merged.to_string());
        if let Err(e) = &built {
            tracing::warn!(
                "startup config build failed, catalog prune skipped: {e}"
            );
        }
        let settings = built.map(|r| r.duskrouter).unwrap_or_default();
        let connections: Vec<connections::ConnectionConfig> = settings
            .connections
            .iter()
            .filter(|(_, v)| config_store::connection_enabled(v))
            .map(|(id, v)| {
                let typ = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
                let kind = connections::ConnectionKind::parse(typ);
                let mut cfg = connections::connection_defaults(id, &kind);
                if let Some(b) = v.get("baseUrl").and_then(|b| b.as_str()) {
                    if !b.is_empty() {
                        // Same rebase as the apply path (build_live_engine):
                        // derive models/meter URLs from the configured base
                        // so startup serves a complete catalog right away.
                        cfg = connections::with_base_url(cfg, b);
                    }
                }
                cfg
            })
            .collect();
        let key_for: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> = {
            let s = svc.clone();
            Arc::new(move |id: &str| s.provider_key(id))
        };
        // SAFETY: no key-writer is wired into the catalog: the router
        // never renews (spends) the harness's refresh token. The CLI
        // owns refresh and pushes fresh access tokens.
        let catalog = Arc::new(
            catalog::CatalogService::new(store.clone(), connections).with_key_resolver(key_for),
        );
        wire_declared_models(&catalog, &merged);
    wire_zen_funds(&catalog, &merged);
        // Deploy blocker 1: purge legacy headless secrets + stored
        // Claude refresh tokens before serving (never exported again).
        let purged = svc.purge_legacy_claude_secrets();
        if purged > 0 {
            tracing::warn!("startup: purged {purged} legacy Claude secret(s)");
        }
        // Deploy blocker 2: seed bridge catalog rows (harness has no
        // /v1/models, so pollers never create them).
        let seeded = catalog.seed_harness_catalog();
        if seeded > 0 {
            tracing::info!("startup: seeded {seeded} claude-bridge catalog row(s)");
        }
        // Guard: prune is destructive (deletes catalog + allowance
        // rows). Skip it when the config build failed or no
        // connection survived parsing: an empty live set then means
        // "config unusable", not "user removed every connection".
        if catalog.has_connections() {
            catalog.prune_removed_catalog();
        } else {
            tracing::warn!(
                "startup catalog prune skipped: empty live connection set"
            );
        }
        // §20/§34 startup: spawn the Go usage + price pollers.
        // They re-read membership each tick (added connections
        // start, removed stop) and are aborted/respawned on engine
        // rebuilds via `restart_pollers_for`. Only inside a tokio
        // runtime; sync tests keep the manual refresh paths.
        self.restart_pollers_for(&catalog);
        let adapter = Arc::new(adapter::CoreAdapter::default());
        adapter.set_catalog(catalog.clone());
        adapter.set_ranking_store(store.clone());
        let jev_enabled = merged
            .pointer("/duskrouter/jevEnabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let jev_ok = api::validate_judge_url(&settings, settings.allow_remote_jev).is_ok();
        let jev = if jev_enabled && jev_ok {
            Some(Arc::new(jev::HttpJevClient::new(api::jev_client_config(
                &self.clone(), &settings,
            ))))
        } else {
            None
        };
        // Real upstream (B30 finding): the shipped binary previously
        // left `rt.upstream = None`, so live chat 503'd. Config source
        // returns the live merged snapshot (ArcSwap), keys resolve via
        // the auth service's `provider_key` — same `key_for` seam the
        // catalog uses. Never override an upstream a test injected.
        let upstream: Arc<dyn upstream::DynUpstreamClient> = Arc::new(
            upstream::ReqwestUpstreamClient::new(
                {
                    let state = self.clone();
                    Arc::new(move || state.config_value())
                },
                {
                    let s = svc.clone();
                    Arc::new(move |id: &str, _: &upstream::Candidate| s.provider_key(id))
                },
            )
            // ponytail: shim until the upstream.rs owner lands
            // `ReqwestUpstreamClient::with_alias_store` (inherent) — then
            // delete this trait and the inherent method takes over. The
            // alias store is already applied on every request through the
            // pipelined `SessionContext.aliases`; the client-side store is
            // what lets upstream body tokens become aliases instead of the
            // placeholder redaction.
            .with_alias_store(self.aliases())
            // FIX-D2 wiring: live provider keys seed chat error-frame
            // redaction (`provider_keys()` yields `Map<String, Value>`;
            // filter to string values). Closure so key rotation is
            // picked up without a rebuild.
            .with_secret_source({
                let s = svc.clone();
                Arc::new(move || {
                    s.provider_keys()
                        .into_values()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect::<Vec<String>>()
                })
            }),
        );
        let audio_keys: Arc<dyn upstream::UpstreamKeySource> = {
            let s = svc.clone();
            Arc::new(move |id: &str, _: &upstream::Candidate| s.provider_key(id))
        };
        // Quality scoring worker: bounded background queue, local shim only.
        // Cloud judge URLs are refused at construction (content stays local);
        // enqueue is try_send, so a busy/full queue never adds request latency.
        {
            let qcfg = quality::QualityConfig::from_settings(&settings, &merged);
            if qcfg.enabled {
                if let Ok(qstore) = quality::init_quality_store(dir) {
                    let judge = if settings.jev_provider_kind() == jev::JevProvider::Shim { jev.as_ref().and_then(|j| {
                        let cfg = j.config();
                        let wording = settings.jev_quality.clone().unwrap_or_default();
                        quality::LocalQualityJudge::with_wording(&cfg.url, &cfg.model, wording)
                            .ok()
                            .map(Arc::new)
                    }) } else { None };
                    if let Some(j) = &judge {
                        *self.inner.quality_judge.lock().unwrap_or_else(|p| p.into_inner()) = Some(j.clone());
                    }
                    let (sender, rx) = quality::QualitySender::new(quality::DEFAULT_QUEUE_CAPACITY);
                    let rollups = store.clone();
                    // Records review C1: a judge landing BEFORE its
                    // rollup exists must stamp the session's pending
                    // episode (`note_pending_judge`), not vanish.
                    let judge_sessions = sessions.clone();
                    let _handle = quality::spawn_quality_worker_with_rollup(
                        rx,
                        judge,
                        qstore.clone(),
                        Arc::new(quality::LogisticFit::default()),
                        jev.clone(),
                        quality::QUALITY_ROUTING_IDLE_MS,
                        Some(Arc::new(move |session, turn, score, verdict| {
                            match rollups.apply_rollup_judge(session, turn, score, verdict.clone()) {
                                Ok(0) => {
                                    // No rollup yet: judge beat the
                                    // close. Stamp pending episode so
                                    // the close carries it.
                                    let _ = judge_sessions.note_pending_judge_for(
                                        session,
                                        score,
                                        verdict,
                                    );
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    tracing::warn!("quality: rollup judge stamp failed: {e}");
                                }
                            }
                        })),
                    );
                    *self.inner.quality_sender.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some(Arc::new(sender));
                    *self.inner.quality_store.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some(qstore);
                }
            }
        }
        let quality_rt = self.quality_sender();
        self.with_runtime_updates(move |rt| {
            if rt.upstream_keys.is_none() {
                let clone = audio_keys.clone();
                rt.upstream_keys = Some(clone);
            }
            rt.sessions = Some(sessions.clone());
            rt.jev = jev;
            rt.adapter = adapter.clone();
            rt.store = Some(store.clone());
            rt.quality = quality_rt;
            rt.catalog = Some(catalog.clone());
            rt.key_store = Some(svc.keys().clone());
            if rt.upstream.is_none() {
                rt.upstream = Some(upstream.clone());
            }
        });
        // B39: `set_config_value(seeded)` above ran `reload_engine_if_needed`
        // before this auth-less state had a catalog; now that the live
        // engine is wired, stamp the fingerprint the startup build used
        // so later saves rebuild only on real JEV/connections changes.
        {
            let fp = Self::engine_fingerprint(&merged);
            let mut slot = self
                .inner
                .engine_fp
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            *slot = Some(fp);
        }
        self
    }

    /// Open the SQLite store + auth service inside `dir`
    /// (`secrets.json`, `config.json` live there).
    /// On failure the state is returned unchanged in legacy/test
    /// mode — EXCEPT the production binary path: see
    /// [`with_data_dir_required`], which refuses to serve unauthenticated.
    pub fn with_data_dir(self, dir: std::path::PathBuf) -> Self {
        match Self::try_with_data_dir(self.clone(), &dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("duskrouter: data dir open failed, continuing without auth (legacy): {e}");
                self
            }
        }
    }

    /// Fail-closed variant for the shipped binary: when a data dir
    /// was explicitly configured (`DUSKROUTER_DATA_DIR` / serve
    /// default `/data`), store/auth open failure must refuse to
    /// serve instead of silently dropping to legacy/no-auth mode
    /// (C1 fail-open). Returns `Err` with the underlying message.
    pub fn with_data_dir_required(self, dir: std::path::PathBuf) -> Result<Self, String> {
        Self::try_with_data_dir(self, &dir)
    }

    fn try_with_data_dir(self, dir: &std::path::Path) -> Result<Self, String> {
        let store = store::Store::open(dir).map_err(|e| format!("store open failed: {e}"))?;
        let store = Arc::new(store);
        let svc = auth::AuthService::open(dir.to_path_buf(), store.clone())
            .map_err(|e| format!("auth service open failed: {e}"))?;
        let aliases = Arc::new(session_alias::SessionAliasStore::new(store));
        Ok(self
            .with_alias_store(aliases)
            .with_auth_service(svc.clone())
            .with_live_engine(dir, svc))
    }

    /// Env-configured data dir for the binary: `DUSKROUTER_DATA_DIR`
    /// when set/non-empty, else the `/data` default (compose). `None`
    /// only when the var is set-but-empty is NOT treated as unset by
    /// the binary path — see `main.rs`.
    pub fn env_data_dir() -> Option<std::path::PathBuf> {
        match std::env::var("DUSKROUTER_DATA_DIR") {
            Ok(v) if !v.trim().is_empty() => Some(std::path::PathBuf::from(v.trim())),
            _ => None,
        }
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// Builds the axum router.
///
/// `/healthz` always returns `200 {"status":"ok","version":"0.1.0"}`.
/// `/readyz` returns `200` once ready, otherwise `503`. Proxy routes
/// carry security headers everywhere, the 32 MiB cap before auth, the
/// Host guard, and bearer/CSRF auth (see `proxy` module).
pub fn build_router(state: AppState) -> Router {
    let state = maybe_configure_auth(state);
    // Path-aware global middleware (runs before route matching, so
    // `/api/*` CSRF/Origin/Host checks apply even to future routes):
    // execution order: api auth (Task 22) → security headers → body
    // cap → host guard → bearer/CSRF auth → handlers.
    // `gui_router` returns `Router<()>` (state already applied), so the
    // GUI merge happens after `.with_state(state)` below; global layers
    // added after still wrap every route (axum layers are order-free
    // relative to `with_state`).
    let gui = crate::gui::gui_router(state.clone());
    // `/mcp` needs its own bearer layer: global `api_auth_middleware`
    // is `/api/*`-only and `proxy::auth_middleware` only handles
    // `/v1|/models|api-write`, so neither inserts `AuthIdentity`
    // (which `mcp.rs` reads from request Parts; absent → fail-closed
    // deny). Layer here inserts it; no auth service = fail-closed 401.
    // route_layer (not layer): `layer` would also wrap the mcp
    // sub-router fallback, gating every unmatched path in the
    // merged app behind the bearer (401 instead of 404, B2).
    let mcp = crate::mcp::mcp_router(state.clone()).route_layer(
        middleware::from_fn_with_state(state.clone(), mcp_bearer_middleware),
    );
    Router::new()
        .route("/v1/audio/transcriptions", post(audio::handle_transcriptions))
        .route("/v1/audio/speech", post(audio::handle_speech))
        .route("/v1/embeddings", post(embeddings::handle_embeddings))
        .route("/v1/systemone", post(systemone::handle_systemone))
.route("/v1/chat/completions", post(proxy::handle_chat))
        .route("/v1/responses", post(proxy::handle_responses))
        .route("/v1/messages", post(proxy::handle_messages))
        .route("/v1/models", get(proxy::get_models))
        .route("/models", get(proxy::get_models))
        .route("/v1/models/{id}", get(proxy::get_model_by_id))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .merge(api::routes())
        .with_state(state.clone())
        .merge(gui)
        .merge(mcp)
        .merge(crate::claude_sidecar::routes(state.clone()))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            proxy::auth_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            cf_access_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            proxy::host_guard_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            proxy::body_cap_middleware,
        ))
        .layer(middleware::from_fn(proxy::security_middleware))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::api_auth_middleware,
        ))
}

/// Cloudflare Access JWT gate (runs after the host guard, before auth).
/// Active only when `duskrouter.publicHost` is set AND an Access team +
/// AUD are configured (`accessTeamDomain` + `accessAud`): every request
/// must then carry a valid `Cf-Access-Jwt-Assertion` (RS256 signature
/// against the cached certs JWKS + `iss`/`aud`/`exp`), else 401. This
/// stops host-local processes (or a misconfigured port publish) from
/// bypassing Cloudflare Access on the loopback-only origin. When no
/// team is configured (LAN mode) validation is skipped entirely.
async fn cf_access_middleware(
    state: axum::extract::State<AppState>,
    req: axum::http::Request<axum::body::Body>,
    next: middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let config = state.0.config_value();
    let public_host_set = config
        .pointer("/duskrouter/publicHost")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let team = config
        .pointer("/duskrouter/accessTeamDomain")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let aud = config
        .pointer("/duskrouter/accessAud")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if !public_host_set || !auth::cf_access_required(team.as_deref(), aud.as_deref()) {
        return next.run(req).await;
    }
    let team = team.unwrap();
    let aud = aud.unwrap();
    // Bearer-only surfaces are exempt: /v1/*, /models, /mcp carry
    // their own credential (master/virtual key) and must not require
    // a Cf-Access-Jwt-Assertion. The gate stays for GUI//api paths.
    let path = req.uri().path();
    if path == "/models" || path == "/mcp" || path.starts_with("/v1/") || path == "/v1" {
        return next.run(req).await;
    }
    let token = req
        .headers()
        .get("cf-access-jwt-assertion")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(token) = token else {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": {"message": "missing or invalid Cloudflare Access assertion", "type": "invalid_request_error", "code": "cf_access_required"}})),
        )
            .into_response();
    };
    let expected_iss = auth::cf_access_expected_iss(&team);
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let keys = match state.0.cf_access_keys_cached() {
        Some(k) => k,
        None => {
            #[cfg(test)]
            let certs_url = state.0.cf_access_certs_url_override().unwrap_or_else(|| {
                format!("https://{team}.cloudflareaccess.com/cdn-cgi/access/certs")
            });
            #[cfg(not(test))]
            let certs_url =
                format!("https://{team}.cloudflareaccess.com/cdn-cgi/access/certs");
            match auth::fetch_cf_access_keys(&certs_url).await {
                Ok(fetched) => {
                    state.0.store_cf_access_keys(fetched.clone());
                    fetched
                }
                Err(e) => {
                    tracing::warn!("cf access keys fetch failed: {e}");
                    return (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(json!({"error": {"message": "Cloudflare Access validation unavailable", "type": "invalid_request_error", "code": "cf_access_unavailable"}})),
                    )
                        .into_response();
                }
            }
        }
    };
    if let Err(reason) =
        auth::verify_cf_access_jwt(token, &keys, &expected_iss, &aud, now_unix)
    {
        tracing::warn!("cf access jwt rejected: {reason}");
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": {"message": "missing or invalid Cloudflare Access assertion", "type": "invalid_request_error", "code": "cf_access_required"}})),
        )
            .into_response();
    }
    next.run(req).await
}

/// Bearer auth for `/mcp` only (attached to the MCP sub-router in
/// `build_router`). Mirrors `api_auth_middleware`'s identity
/// resolution (master token, else virtual key by token) but without
/// route permissions or CSRF: MCP permission filtering happens
/// per-tool in `mcp.rs`. Inserts `AuthIdentity` extension that the
/// Streamable HTTP transport carries into `RequestContext` Parts.
/// No auth service → fail-closed 401 (never pass through: an
/// unauthenticated HTTP caller must not reach MCP tools).
/// Invalid/missing bearer → 401.
async fn mcp_bearer_middleware(
    state: axum::extract::State<AppState>,
    mut req: axum::http::Request<axum::body::Body>,
    next: middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    // Origin check (DNS-rebinding / browser-drive-by): when an
    // Origin header is present it must name an allowed host (same
    // config list /v1 uses). Absent Origin (curl/native clients)
    // passes — bearer auth below is still enforced.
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
        let allowed = proxy::allowed_hosts(&state.0.config_value());
        if !allowed
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&proxy::host_of(&origin_host)))
        {
            return (
                axum::http::StatusCode::FORBIDDEN,
                axum::Json(json!({"error": {"message": "Origin is not an allowed DuskRouter origin", "type": "invalid_request_error", "code": "bad_host"}})),
            )
                .into_response();
        }
    }
    let Some(svc) = state.0.auth_service() else {
        // Fail closed: without an auth service there is no way to
        // verify a bearer token, so `/mcp` must not pass through.
        let mut resp = (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": {"message": "missing or invalid API key", "type": "invalid_request_error", "code": "invalid_api_key"}})),
        )
            .into_response();
        resp.headers_mut().insert(
            "x-should-retry",
            axum::http::HeaderValue::from_static("false"),
        );
        return resp;
    };
    // Per-client throttle: bucket bearer failures by the same 3-arg
    // client-id rule the login guards use (XFF trusted only behind a
    // Cloudflare edge / publicHost). Checked BEFORE verifying, so a hot
    // client gets 429 even with a then-valid key (mirrors login guard).
    // Both master-token miss and virtual-key miss record into this
    // same per-client bucket.
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0);
    let public_host = state
        .0
        .config_value()
        .pointer("/duskrouter/publicHost")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let bearer_client =
        auth::client_id_for_peer(peer.as_ref(), req.headers(), public_host.as_deref());
    // /mcp throttles at the login cap (5/60s) via the surface cap,
    // matching /api: same bucket, login-scale window.
    let retry_after =
        svc.bearer_retry_after_s_capped(&bearer_client, auth::BEARER_SURFACE_MAX_FAILURES);
    if retry_after > 0 {
        let mut resp = (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            axum::Json(json!({"error": {"message": "too many invalid authentication attempts; try again later", "type": "invalid_request_error", "code": "rate_limited"}})),
        )
            .into_response();
        resp.headers_mut().insert(
            "retry-after",
            axum::http::HeaderValue::from_str(&retry_after.to_string())
                .unwrap_or_else(|_| axum::http::HeaderValue::from_static("60")),
        );
        resp.headers_mut().insert(
            "x-should-retry",
            axum::http::HeaderValue::from_static("false"),
        );
        return resp;
    }
    let token = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let identity = token.and_then(|token| {
        if svc.verify_master_token(token) {
            Some(auth::AuthIdentity::Master)
        } else {
            svc.keys().find_by_token(token).map(|rec| {
                svc.keys().touch_key(&rec.id);
                let profile = svc.keys().profile_of(&rec);
                auth::AuthIdentity::Virtual {
                    key_id: rec.id,
                    profile: profile.name,
                    permissions: profile.permissions,
                    allowed_models: rec.allowed_models.clone().unwrap_or_default(),
                }
            })
        }
    });
    let Some(identity) = identity else {
        // Record the failure; the cap is enforced at the top of the
        // NEXT request (check-before-verify), so the 6th bad bearer
        // from one client is the one that gets 429.
        svc.record_bearer_failure(&bearer_client);
        let mut resp = (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": {"message": "missing or invalid API key", "type": "invalid_request_error", "code": "invalid_api_key"}})),
        )
            .into_response();
        resp.headers_mut().insert(
            "x-should-retry",
            axum::http::HeaderValue::from_static("false"),
        );
        return resp;
    };
    svc.clear_bearer_failures(&bearer_client);
    req.extensions_mut().insert(identity);
    next.run(req).await
}

/// Production default (Task 22): when `DUSKROUTER_DATA_DIR` is set
/// (compose sets `/data`) and no auth service exists yet, open one
/// over that directory. Unset in tests/dev shells → legacy mode.
///
/// Fail-closed (DEFECT 1): `DUSKROUTER_DATA_DIR` set means the caller
/// expects the authenticated deployment, so a store/auth open failure
/// must NOT silently fall back to legacy mode (which serves `/api`
/// unauthenticated/absent and 404s). Panic with the underlying error
/// instead: the process exits nonzero and compose surfaces the real
/// cause (e.g. an unwritable data dir) rather than a mystery 404.
fn maybe_configure_auth(state: AppState) -> AppState {
    if state.auth_service().is_some() {
        return state;
    }
    match std::env::var("DUSKROUTER_DATA_DIR") {
        Ok(dir) if !dir.trim().is_empty() => {
            let dir = dir.trim();
            match state.clone().with_data_dir_required(std::path::PathBuf::from(dir)) {
                Ok(s) => s,
                Err(e) => panic!(
                    "duskrouter: refusing to serve without auth: data dir {dir} failed to open: {e}"
                ),
            }
        }
        _ => state,
    }
}

async fn healthz() -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    (axum::http::StatusCode::OK, axum::Json(status_body("ok")))
}

async fn readyz(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    if state.is_ready() {
        (axum::http::StatusCode::OK, axum::Json(status_body("ok")))
    } else {
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(status_body("not_ready")),
        )
    }
}

fn status_body(status: &str) -> serde_json::Value {
    json!({
        "status": status,
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// Maps a configured listen address to the loopback health-check URL.
pub fn healthcheck_url(listen: &str) -> String {
    let listen = listen.trim();
    let (host, port) = if let Some(stripped) = listen.strip_prefix('[') {
        match stripped.split_once(']') {
            Some((_, rest)) => {
                let port = rest.strip_prefix(':').unwrap_or("4141");
                ("127.0.0.1", port)
            }
            None => ("127.0.0.1", "4141"),
        }
    } else if let Some((host, port)) = listen.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            ("127.0.0.1", port)
        } else {
            (host, port)
        }
    } else {
        (listen, "4141")
    };

    let host = if host.is_empty() || host == "0.0.0.0" {
        "127.0.0.1"
    } else {
        host
    };
    format!("http://{host}:{port}/healthz")
}

/// Parses a listen address from an optional CLI value or environment.
/// Default bind is loopback (tunnel-only): cloudflared connects from the
/// host loopback, so only the tunnel reaches the origin. Set
/// DUSKROUTER_LISTEN=0.0.0.0:4141 (or pass it on the CLI) to opt into LAN
/// mode. Containers override via compose/Dockerfile DUSKROUTER_LISTEN
/// (must stay 0.0.0.0 inside the container so Docker's published port
/// reaches the server; the host publish decides LAN vs loopback).
pub fn listen_addr(cli_value: Option<&str>) -> SocketAddr {
    let value = cli_value
        .map(str::to_owned)
        .or_else(|| std::env::var("DUSKROUTER_LISTEN").ok())
        .unwrap_or_else(|| "127.0.0.1:4141".to_owned());
    value
        .parse::<SocketAddr>()
        .unwrap_or_else(|_| "127.0.0.1:4141".parse().unwrap())
}

// Auto-generated CF Access JWT test vectors (throwaway 2048-bit RSA key,
// kid=test-key-1, iss=https://team.example.cloudflareaccess.com, aud=test-app-aud).
// Regenerate: python gen_jwt.py; do not hand-edit.
const CF_TEST_N: &str = "uSR-5f_bTRV8HVNW7uJ59iIPB68a182ZtxuiNFMVG1kfvJFMyB8lvvz5mahZBvFETpVByivcDTVZKwgQTlGL3SLRXNfu3VGUBjVM5h6RXEdIVMEnyaFCl5g_g6FipY8fWN8jG8zJcQ1j5szhiKoKS-JpqITwfNn5wfb7cJGmeA29qUXar24cx0bQk5sj9uu-X8CzIlDAJByQjj38CdWXJ-jOXXTyU9Nlxq_wlygeSOSS9SAvOHBHmrqFvnld_7zahGU9PMwVlSfcOmPK2JWtzyu95ERYd6NK2jVWN9biNaU60HYXI1FdGRxUkJVn7oCVPt9o_j79Hrqkk2-o0kzR-w";
const CF_TEST_E: &str = "AQAB";
const CF_TEST_VALID: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJpc3MiOiJodHRwczovL3RlYW0uZXhhbXBsZS5jbG91ZGZsYXJlYWNjZXNzLmNvbSIsImF1ZCI6InRlc3QtYXBwLWF1ZCIsInN1YiI6InVzZXJAZXhhbXBsZS5jb20iLCJlbWFpbCI6InVzZXJAZXhhbXBsZS5jb20iLCJ0eXBlIjoiYXBwIiwiaWF0IjoxNjk5OTkwMDAwLCJleHAiOjQxMDI0NDQ4MDB9.EB5REsjzW0aorg0B7SrvAAZ7t6iuEWWAXxxce0G1VXOmMVVDD9WjQ7XdshRuJgYjNtv0DsdZ-C-Vn6cJ8g65h04ZueKMYU709wnH90Vc2fjtxM_hE5KoH-exsgxUsVBfMshpqag0D5xPzaycCfrRcfUY2w3UNZWkGCUijL87O7JD_Yfilab9KrES0PqKrMCVySb4qy4fRhpX_93lST9Wv6_U7bYLPAuhcyXJxN2Br-w89NKfST8StIfMoSm1OPrYYxAB7A9sXq4GgEQmOqUv_lKfAeZLmAjbtZ1oMH2di9BwT-l1hGD-sD8UtMX-RGO-Al5IYkboVA1J9w8ROKs0RQ";
const CF_TEST_EXPIRED: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJpc3MiOiJodHRwczovL3RlYW0uZXhhbXBsZS5jbG91ZGZsYXJlYWNjZXNzLmNvbSIsImF1ZCI6InRlc3QtYXBwLWF1ZCIsInN1YiI6InVzZXJAZXhhbXBsZS5jb20iLCJlbWFpbCI6InVzZXJAZXhhbXBsZS5jb20iLCJ0eXBlIjoiYXBwIiwiaWF0IjoxNjk5OTkwMDAwLCJleHAiOjEwMDAwMDAwMDB9.gwg3U4Ht9ZzijLofJQ2GKAWzGdNQDRLnGlrUt43ho0kxBnguUD2xDhdtO6ot8IJaplbZICmetuubfLo8IUDV3-qfn8Rz6Gpz9K2njEw8JYE0NfaSVwKtDXwynvZ3h9obBMV2dYI5nCihv0L75cd8f8trTCnFzojpKxU18Y7HjkexecQDPY-ePxKSQg5_hK5a_EYGa0scmnBDHXiKZRDsVHtHwFiARVqfTHvSSrSCqDt8aNCqcPly0lGLM0uah1ezn1sx_69lRNnrecUVxhT6ngbb6wjP9cS9DDUsIRtTFbbPgzyHR3X9ylvYg_M9vNKlUmRl_JMTj2woI1PUZhtEjA";
const CF_TEST_WRONG_AUD: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJpc3MiOiJodHRwczovL3RlYW0uZXhhbXBsZS5jbG91ZGZsYXJlYWNjZXNzLmNvbSIsImF1ZCI6Im90aGVyLWF1ZCIsInN1YiI6InVzZXJAZXhhbXBsZS5jb20iLCJlbWFpbCI6InVzZXJAZXhhbXBsZS5jb20iLCJ0eXBlIjoiYXBwIiwiaWF0IjoxNjk5OTkwMDAwLCJleHAiOjQxMDI0NDQ4MDB9.bBADinkv6e7YqG8hO1jcMPySRMpenYI_DFxdhPtFxwuQYe3_IdrWnrKpe7yK9Xq6kT_zrEWNa6rdz5swX0w946tvBQfx7hrNV8CDIPGPGa02kbjgYyXZLeLfPL9q1HS05FQigJ-siQw7KsE9PxB7v9XHmze-6vkgCU4t1EN6H6aGZmTUZ0SYr4s0FWFaBdx3dOa9rALO65Mgt50wxBIb2Du35WDKAXMPpGnYr-RK7YhVdoEZZZdCqQGSYDE1M4Dzdk4sdak9YjS64BJRBFkPzB8DWX88grykj3c-SjAmliXj6F5sGGQCQT6V0SUWAT-5SUdMa3LhAiQ9Rl7yCJUkTw";
const CF_TEST_WRONG_ISS: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJpc3MiOiJodHRwczovL2V2aWwuY2xvdWRmbGFyZWFjY2Vzcy5jb20iLCJhdWQiOiJ0ZXN0LWFwcC1hdWQiLCJzdWIiOiJ1c2VyQGV4YW1wbGUuY29tIiwiZW1haWwiOiJ1c2VyQGV4YW1wbGUuY29tIiwidHlwZSI6ImFwcCIsImlhdCI6MTY5OTk5MDAwMCwiZXhwIjo0MTAyNDQ0ODAwfQ.FhCQlA3iyVrQ0Mhu3y1QgbXoxAQXb2suESAiwsKIxRVipqEaGhzj5Acet1tXpkET4D4E2slnTHtKuBZ_qNVwCQflq3rzBBI22wG5xgFry70w7F2chix9o5MEL4scpihPwz5tppqhRdVABraKbDbMa6QTBlv3LknozIHEAVAjcCP_eM8dXL8Yar9bEU1KhF1LP4_qB73_2xPUbWRMasKy2iU08a6-bSA9I-XKaH1Bz55VYWtqvGR463Nddul7o3i3QshuLqyOy5S7cKnAiV7AiFJvf7CnZ4wHXS7PwHyeFoQL_4ZrQ-OzTm3UNqMu61Hj68hkyDQ1xOZ5V2dqeSE0qA";
const CF_TEST_TAMPERED: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJpc3MiOiJodHRwczovL3RlYW0uZXhhbXBsZS5jbG91ZGZsYXJlYWNjZXNzLmNvbSIsImF1ZCI6InRlc3QtYXBwLWF1ZCIsInN1YiI6InVzZXJAZXhhbXBsZS5jb20iLCJlbWFpbCI6InVzZXJAZXhhbXBsZS5jb20iLCJ0eXBlIjoiYXBwIiwiaWF0IjoxNjk5OTkwMDAwLCJleHAiOjQxMDI0NDQ4MDB9.EB5REsjzW0aorg0B7SrvAAZ7t6iuEWWAXxxce0G1VXOmMVVDD9WjQ7XdshRuJgYjNtv0DsdZ-C-Vn6cJ8g65h04ZueKMYU709wnH90Vc2fjtxM_hE5KoH-exsgxUsVBfMshpqag0D5xPzaycCfrRcfUY2w3UNZWkGCUijL87O7JD_Yfilab9KrES0PqKrMCVySb4qy4fRhpX_93lST9Wv6_U7bYLPAuhcyXJxN2Br-w89NKfST8StIfMoSm1OPrYYxAB7A9sXq4GgEQmOqUv_lKfAeZLmAjbtZ1oMH2di9BwT-l1hGD-sD8UtMX-RGO-Al5IYkboVA1J9w8ROKs0AA";
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judge_before_close_reaches_pending_episode_through_worker_hook() {
        // Records review C1 through production wiring: the exact
        // hook closure shape lib.rs installs (apply_rollup_judge
        // -> on 0 rows, note_pending_judge_for) must stamp a
        // judge that beat the close, and the subsequent
        // pending_rollup must carry judged clean/basis/score.
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(store::Store::open(dir.path()).unwrap());
        let sessions = Arc::new(sessions::SessionStore::new());
        // Seed a pending episode for turn 1 (no rollup yet).
        let entry = sessions.entry_for(
            &pipeline::SessionContext {
                session_id: Some("ses_jbc".to_string()),
                ..Default::default()
            },
            1_000,
        );
        {
            let mut g = entry.lock().unwrap();
            g.meta.turn_index = 1;
            g.meta.pending_attempts = 1;
            g.meta.pending_last_status = Some("ok".to_string());
            g.meta.pending_last_test_outcome = "none".to_string();
            g.meta.pending_first_model = Some("model-a".to_string());
            g.meta.pending_cost_usd = Some(0.10);
        }
        // The production hook behavior, verbatim shape:
        let hook = {
            let rollups = store.clone();
            let judge_sessions = sessions.clone();
            move |session: &str, _turn: i64, score: i64, verdict: Option<String>| {
                match rollups.apply_rollup_judge(session, _turn, score, verdict.clone()) {
                    Ok(0) => {
                        let _ = judge_sessions.note_pending_judge_for(session, score, verdict);
                    }
                    Ok(_) => {}
                    Err(e) => panic!("judge stamp: {e}"),
                }
            }
        };
        hook("ses_jbc", 1, 95, Some("pass".to_string()));
        // No rollup exists yet — the stamp must live in pending.
        assert!(store.task_rollups_for("ses_jbc").unwrap().is_empty());
        let row = {
            let g = entry.lock().unwrap();
            g.meta.pending_rollup("ses_jbc", 2_000).expect("pending closes")
        };
        assert_eq!(row.clean, Some(1), "judge-before-close must resolve judged-clean");
        assert_eq!(row.basis, "judged");
        assert_eq!(row.judge_score, Some(95));
        store.shutdown().unwrap();
    }

    #[tokio::test]
    async fn restart_pollers_spawns_no_live_pollers_in_tests() {
        // Live-catalog poller race: under cfg(test) no models poller
        // (or post-refresh migration hook) may be installed, else a
        // background fetch of the live catalog rewrites this test's
        // own stored config mid-run.
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(store::Store::open(dir.path()).unwrap());
        let catalog = Arc::new(catalog::CatalogService::new(store, Vec::new()));
        let state = AppState::new();
        state.restart_pollers_for(&catalog);
        assert!(
            state.inner.poller_handles.lock().unwrap().is_empty(),
            "no poller handles may be installed under cfg(test)"
        );
    }

    #[test]
    fn patterns_cache_reuses_arc_until_config_save() {
        // B46: same Arc reused without a config change; a save clears
        // the cache so edited titlePatterns apply on the next request.
        let state = AppState::new().with_config_value(json!({
            "duskrouter": {"titlePatterns": ["^\\[Title\\]"]},
        }));
        let a = state.patterns_for("auto");
        let b = state.patterns_for("auto");
        assert!(Arc::ptr_eq(&a, &b), "second call reuses the same compiled Arc");
        state.set_config_value(json!({
            "duskrouter": {"titlePatterns": ["^changed$"]},
        }));
        let c = state.patterns_for("auto");
        assert!(!Arc::ptr_eq(&a, &c), "config save must invalidate the cache");
        let hits: Vec<bool> = c
            .title
            .iter()
            .map(|re| re.is_match("changed"))
            .collect();
        assert!(hits.iter().any(|h| *h), "new titlePatterns live after save: {hits:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn startup_catalog_uses_rebased_models_url() {
        // Item 3: startup must rebase custom models_url like apply path,
        // so a refresh right after build lists the mock /models rows.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "m0", "context_length": 128000, "max_output_tokens": 8192}]
            })))
            .mount(&mock)
            .await;
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(store::Store::open(dir.path()).unwrap());
        let svc = Arc::new(auth::AuthService::open(dir.path().to_path_buf(), store.clone()).unwrap());
        let doc = json!({"duskrouter": {"connections": {
            "my-conn": {"type": "openai-compat", "baseUrl": mock.uri()},
        }}});
        let built = build_live_engine(&doc, &svc).expect("valid config builds");
        let rows = built.catalog.refresh_connection_models("my-conn").await;
        assert!(matches!(&rows, Ok(n) if *n >= 1), "startup refresh must list models: {rows:?}");
        let _ = store::Store::shutdown(&store);
    }

    #[test]
    fn engine_fingerprint_tracks_jev_provider_and_name() {
        // set-once fix: the live judge rebuilds on jevProvider/jevName
        // changes, not only url/model/timeout.
        let base = json!({"duskrouter": {"jevProvider": "shim", "jevName": "lab"}});
        let fp = AppState::engine_fingerprint(&base);
        let by_provider = json!({"duskrouter": {"jevProvider": "openrouter", "jevName": "lab"}});
        assert_ne!(fp, AppState::engine_fingerprint(&by_provider), "provider change must rebuild");
        let by_name = json!({"duskrouter": {"jevProvider": "custom", "jevName": "other"}});
        assert_ne!(fp, AppState::engine_fingerprint(&by_name), "name change must rebuild");
        let same = json!({"duskrouter": {"jevProvider": "shim", "jevName": "lab", "irrelevant": 1}});
        assert_eq!(fp, AppState::engine_fingerprint(&same), "unrelated fields keep the engine");
    }

    #[test]
    fn engine_fingerprint_tracks_jev_struggle_and_quality_wording() {
        let base = json!({"duskrouter": {"jevStruggle": {"instructions": "aaaaaaaaaaaaaaaaaaaa"}, "jevQuality": {"instructions": "bbbbbbbbbbbbbbbbbbbb"}}});
        let fp = AppState::engine_fingerprint(&base);
        let by_struggle = json!({"duskrouter": {"jevStruggle": {"instructions": "cccccccccccccccccccc"}, "jevQuality": {"instructions": "bbbbbbbbbbbbbbbbbbbb"}}});
        assert_ne!(fp, AppState::engine_fingerprint(&by_struggle), "struggle wording change must rebuild");
        let by_quality = json!({"duskrouter": {"jevStruggle": {"instructions": "aaaaaaaaaaaaaaaaaaaa"}, "jevQuality": {"instructions": "dddddddddddddddddddd"}}});
        assert_ne!(fp, AppState::engine_fingerprint(&by_quality), "quality wording change must rebuild");
    }

    #[test]
    fn engine_fingerprint_tracks_jev_fallbacks() {
        // Ordered judge fallbacks are a live-engine input: adding,
        // removing, reordering, or editing one must rebuild the engine.
        let base = json!({"duskrouter": {"jevFallbacks": [
            {"provider": "openrouter", "model": "org/a"},
            {"provider": "opencode-zen", "model": "b"},
        ]}});
        let fp = AppState::engine_fingerprint(&base);
        let reordered = json!({"duskrouter": {"jevFallbacks": [
            {"provider": "opencode-zen", "model": "b"},
            {"provider": "openrouter", "model": "org/a"},
        ]}});
        assert_ne!(fp, AppState::engine_fingerprint(&reordered), "reorder must rebuild");
        let added = json!({"duskrouter": {"jevFallbacks": [
            {"provider": "openrouter", "model": "org/a"},
            {"provider": "opencode-zen", "model": "b"},
            {"provider": "local-judge", "model": "c"},
        ]}});
        assert_ne!(fp, AppState::engine_fingerprint(&added), "add must rebuild");
        // A fresh doc with identical entries keeps the same fingerprint;
        // unrelated duskrouter keys are not part of the fingerprint.
        let same = json!({"duskrouter": {"jevFallbacks": [
            {"provider": "openrouter", "model": "org/a"},
            {"provider": "opencode-zen", "model": "b"},
        ]}, "unrelated": true});
        assert_eq!(fp, AppState::engine_fingerprint(&same), "unrelated fields keep the engine");
    }

    #[test]
    fn engine_fingerprint_tracks_duskrouter_routers() {
        // Named decision/audio routers are runtime dispatch inputs:
        // adding, editing, or removing one must refresh the engine.
        let base = json!({"duskrouter": {"jevModel": "m"}});
        let fp = AppState::engine_fingerprint(&base);
        let added = json!({"duskrouter": {"jevModel": "m", "routers": {
            "lab-decider": {"kind": "decision", "judge": {"provider": "custom", "model": "n"}},
        }}});
        assert_ne!(fp, AppState::engine_fingerprint(&added), "adding a named router must rebuild");
        let edited = json!({"duskrouter": {"jevModel": "m", "routers": {
            "lab-decider": {"kind": "decision", "judge": {"provider": "custom", "model": "n2"}},
        }}});
        assert_ne!(AppState::engine_fingerprint(&added), AppState::engine_fingerprint(&edited), "editing a named router must rebuild");
        // Identical routers keep the same fingerprint; unrelated keys do not.
        let same = json!({"duskrouter": {"jevModel": "m", "routers": {
            "lab-decider": {"kind": "decision", "judge": {"provider": "custom", "model": "n"}},
        }}, "unrelated": true});
        assert_eq!(AppState::engine_fingerprint(&added), AppState::engine_fingerprint(&same), "unrelated fields keep the engine");
    }

    #[test]
    fn build_live_engine_returns_none_for_corrupt_config() {
        // Startup regression: corrupt config must fail the build
        // (None), never an empty settings that later looks like
        // "every connection removed" to the catalog prune.
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(store::Store::open(dir.path()).unwrap());
        let svc = Arc::new(auth::AuthService::open(dir.path().to_path_buf(), store).unwrap());
        assert!(
            build_live_engine(&json!({"auto": "nope"}), &svc).is_none(),
            "invalid merged config must fail closed"
        );
        // A known-good doc still builds exactly one live connection.
        let good = json!({"duskrouter": {"connections": {
            "live-conn": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:4000/v1"},
        }}});
        let built = build_live_engine(&good, &svc).expect("valid config builds");
        assert_eq!(built.catalog.connection_ids(), vec!["live-conn".to_string()]);
        assert!(built.catalog.has_connections());
        // Item 5: a migrated claude-bridge-only config must seed its
        // catalog rows at engine build, so a direct legacy-alias pick
        // never lands on an empty catalog ("unknown or unavailable").
        let bridge = json!({"duskrouter": {"connections": {
            "claude-bridge": {"type": "claude-bridge", "baseUrl": "http://127.0.0.1:4142"},
        }}});
        let built = build_live_engine(&bridge, &svc).expect("bridge config builds");
        assert_eq!(
            built.catalog.candidate("claude-bridge", "claude-haiku-5-5").is_some(),
            true,
            "build must seed bridge rows"
        );
        store::Store::shutdown(&svc.store()).unwrap();
    }

    #[test]
    fn startup_with_empty_config_never_wipes_catalog() {
        // Restart with a config that yields no connections must
        // leave stored catalog rows untouched (prune guarded).
        let dir = tempfile::TempDir::new().unwrap();
        let store_path = dir.path().to_path_buf();
        let store = Arc::new(store::Store::open(&store_path).unwrap());
        let row = store::CatalogRow {
            conn: "custom-gw".to_string(),
            model: "m1".to_string(),
            ..Default::default()
        };
        store.upsert_catalog(vec![row]).unwrap();
        store.shutdown().unwrap();
        drop(store);

        let state = AppState::new().with_data_dir(store_path.clone());
        let svc = state.auth_service().expect("startup built an auth service");
        assert_eq!(
            svc.store().catalog_rows("custom-gw").unwrap().len(),
            1,
            "stored catalog survives empty-config startup"
        );
        svc.store().shutdown().unwrap();
    }

    #[tokio::test]
    async fn engine_build_wires_declared_custom_models() {
        // Declared `models` on a custom connection must reach the
        // CatalogService built on engine build (startup and every
        // config-save rebuild), and clearing them must clear the
        // service's declared list on the rebuilt catalog.
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(store::Store::open(dir.path()).unwrap());
        let svc = Arc::new(auth::AuthService::open(dir.path().to_path_buf(), store).unwrap());
        let with_models = json!({"duskrouter": {"connections": {
            "local": {"type": "custom", "baseUrl": "http://192.168.1.10:8765/v1",
                "models": ["swift-qwen4-35b", "embeddinggemma-2"]},
        }}});
        let built = build_live_engine(&with_models, &svc).expect("valid config builds");
        assert_eq!(
            built.catalog.declared_models("local"),
            vec!["swift-qwen4-35b".to_string(), "embeddinggemma-2".to_string()],
            "declared models wired at engine build"
        );
        let cleared = json!({"duskrouter": {"connections": {
            "local": {"type": "custom", "baseUrl": "http://192.168.1.10:8765/v1"},
        }}});
        let rebuilt = build_live_engine(&cleared, &svc).expect("valid config builds");
        assert!(
            rebuilt.catalog.declared_models("local").is_empty(),
            "clearing models empties declared list on rebuild"
        );
        store::Store::shutdown(&svc.store()).unwrap();
    }

    #[test]
    fn periodic_retention_prune_job_wired() {
        let src = include_str!("./lib.rs");
        assert!(src.contains("spawn_periodic_retention_prune(store.clone())"),
            "retention prune must run on a timer, not only at boot");
        let prune_calls = src.matches(&format!("retention_prune{}", "(100_000)")).count();
        assert!(prune_calls >= 2,
            "periodic job reuses the boot prune (newest 100k): {prune_calls} call site(s)");
    }

    // B2: unknown paths must 404, not the /mcp bearer 401 (Router::layer
    // on the mcp sub-router wrapped its fallback too; route_layer does not).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_paths_return_404_not_mcp_401() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new().with_data_dir(dir.path().to_path_buf());
        let svc = state.auth_service().unwrap();
        let _master = svc.bootstrap("admin", "test-password-123").unwrap();
        let (sid, _csrf) = svc.create_session();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let client = reqwest::Client::new();
        for path in ["/gui/does-not-exist-xyz", "/zzz-nope", "/favicon.ico"] {
            for authed in [false, true] {
                let mut req = client.get(format!("http://{addr}{path}"));
                if authed {
                    req = req.header("cookie", format!("{}={sid}", auth::SESSION_COOKIE));
                }
                let resp = req.send().await.unwrap();
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap();
                assert_eq!(status, 404, "B2: GET {path} authed={authed} must 404, got {status}: {text}");
                assert!(!text.contains("invalid_api_key"), "B2: {path} authed={authed} must not be mcp 401 body: {text}");
            }
        }
        server.abort();
    }

    // MCP Origin: evil Origin must 403 even with a valid bearer
    // (rmcp layer never checks Origin itself).
    #[tokio::test]
    async fn mcp_rejects_evil_origin() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new().with_data_dir(dir.path().to_path_buf());
        let svc = state.auth_service().unwrap();
        let master = svc.bootstrap("admin", "test-password-123").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let url = format!("http://{addr}/mcp");
        let client = reqwest::Client::new();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"wire-test","version":"0.1"}}}"#;
        let resp = client
            .post(&url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("origin", "https://evil.example.com")
            .bearer_auth(&master)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 403, "evil Origin must be rejected");
        server.abort();
    }

    // FIX-C2: with no auth service configured, /mcp must fail
    // closed — 401 invalid_api_key, never pass through.
    #[tokio::test]
    async fn mcp_without_auth_service_fails_closed_401() {
        let state = AppState::new();
        assert!(state.auth_service().is_none(), "precondition: no auth service");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let url = format!("http://{addr}/mcp");
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"wire-test","version":"0.1"}}}"#;
        let resp = reqwest::Client::new()
            .post(&url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 401, "no-auth-service /mcp must fail closed");
        assert_eq!(resp.headers()["x-should-retry"], "false");
        let v: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(v["error"]["code"], "invalid_api_key");
        server.abort();
    }

    // FIX-D2 wiring: the production upstream client (built by
    // `with_live_engine`) must carry a secret source seeded from
    // the auth service's provider keys, so a key echoed in an
    // upstream error body is scrubbed. Exercised end-to-end here:
    // a non-pattern-shaped key set via `set_provider_key` must not
    // survive into the client-visible 400. (The seam itself is
    // covered by upstream.rs `seeded_provider_key_scrubbed_from_error_body`.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_upstream_scrubs_seeded_provider_key() {
        const SEEDED: &str = "opaque-prod-key-9f27-DO-NOT-ECHO";
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .respond_with(
                wiremock::ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": {"message": format!("invalid key {SEEDED} provided")}
                })),
            )
            .mount(&mock)
            .await;
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new().with_data_dir(dir.path().to_path_buf());
        let svc = state.auth_service().unwrap();
        let master = svc.bootstrap("admin", "test-password-123").unwrap();
        svc.set_provider_key("testconn", Some(SEEDED)).unwrap();
        state.set_config_value(json!({
            "duskrouter": {
                "connections": {"testconn": {"type": "openai-compat", "baseUrl": mock.uri()}},
                "maxFailoverAttempts": 1,
                "firstChunkTimeoutMs": 60000
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["testconn/test-model"],
                    "MEDIUM": [], "COMPLEX": [], "REASONING": []
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/v1/chat/completions"))
            .bearer_auth(&master)
            .json(&json!({"model": "Auto", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400, "upstream 400 must surface as 400");
        let text = resp.text().await.unwrap();
        assert!(!text.contains(SEEDED), "seeded provider key must be scrubbed from the client error: {text}");
        server.abort();
    }

    // FIX-C4: allowed Origin passes the /mcp gate (evil Origin ->
    // 403 is covered by `mcp_rejects_evil_origin` above).
    #[tokio::test]
    async fn mcp_allows_configured_origin() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new().with_data_dir(dir.path().to_path_buf());
        state.set_config_value(json!({"duskrouter": {"publicHost": "router.example.com"}}));
        let svc = state.auth_service().unwrap();
        let master = svc.bootstrap("admin", "test-password-123").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let url = format!("http://{addr}/mcp");
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"wire-test","version":"0.1"}}}"#;
        let resp = reqwest::Client::new()
            .post(&url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("origin", "https://router.example.com")
            .bearer_auth(&master)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200, "configured Origin + valid bearer must pass");
        server.abort();
    }

    #[tokio::test]
    async fn mcp_endpoint_requires_bearer_then_answers_initialize() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new().with_data_dir(dir.path().to_path_buf());
        let svc = state.auth_service().unwrap();
        let master = svc.bootstrap("admin", "test-password-123").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let url = format!("http://{addr}/mcp");
        let client = reqwest::Client::new();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"wire-test","version":"0.1"}}}"#;

        let denied = client
            .post(&url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status().as_u16(), 401);

        let allowed = client
            .post(&url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .bearer_auth(&master)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(allowed.status().as_u16(), 200);

        server.abort();
    }

    // Fix 2: /mcp bearer failures are throttled per client. Six bad
    // Bearer tokens from one client bucket to 429 + Retry-After
    // (per-client 5/60s cap, same bucket helper as login).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_bad_bearer_throttled_per_client_then_429() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new().with_data_dir(dir.path().to_path_buf());
        let svc = state.auth_service().unwrap();
        let _master = svc.bootstrap("admin", "test-password-123").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let url = format!("http://{addr}/mcp");
        let client = reqwest::Client::new();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"wire-test","version":"0.1"}}}"#;
        // 5 bad tokens -> 401 each; 6th trips the per-client cap -> 429.
        for i in 0..5 {
            let resp = client
                .post(&url)
                .header("accept", "application/json, text/event-stream")
                .header("content-type", "application/json")
                .bearer_auth(format!("sk-dkr-bad-mcp-{i}"))
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 401, "bad bearer {i} must be plain 401");
        }
        let resp = client
            .post(&url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .bearer_auth("sk-dkr-bad-mcp-5")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 429, "6th bad /mcp bearer must be throttled");
        assert!(resp.headers().contains_key("retry-after"), "429 must carry Retry-After");
        server.abort();
    }

    // Fix 1 (wire): with publicHost + valid master bearer but NO
    // Cf-Access JWT, requests are rejected 401 when an Access team is
    // configured; with a valid JWT they pass. Keys are served by a
    // local wiremock stand-in for the Cloudflare certs endpoint.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cf_access_jwt_required_when_team_configured() {
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/cdn-cgi/access/certs"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "keys": [{
                    "kty": "RSA", "kid": "test-key-1", "alg": "RS256", "use": "sig",
                    "n": CF_TEST_N, "e": CF_TEST_E,
                }]
            })))
            .mount(&mock)
            .await;
        let certs_url = format!("{}/cdn-cgi/access/certs", mock.uri());
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new().with_data_dir(dir.path().to_path_buf());
        let svc = state.auth_service().unwrap();
        let master = svc.bootstrap("admin", "test-password-123").unwrap();
        state.set_config_value(json!({
            "duskrouter": {
                "publicHost": "router.example.com",
                "accessTeamDomain": "team.example",
                "accessAud": "test-app-aud",
            }
        }));
        state.set_cf_access_certs_url_override(Some(certs_url));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let client = reqwest::Client::new();
        // Valid master bearer, no Access JWT -> 401 (Access enforced).
        let denied = client
            .get(format!("http://{addr}/api/config"))
            .bearer_auth(&master)
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status().as_u16(), 401, "missing Cf-Access JWT must be rejected");
        // Valid master bearer + valid JWT -> passes (200).
        let allowed = client
            .get(format!("http://{addr}/api/config"))
            .bearer_auth(&master)
            .header("cf-access-jwt-assertion", CF_TEST_VALID)
            .send()
            .await
            .unwrap();
        assert_eq!(allowed.status().as_u16(), 200, "valid Cf-Access JWT must pass");
        server.abort();
    }

    #[tokio::test]
    async fn connect_info_xff_buckets_logins_per_client() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new().with_data_dir(dir.path().to_path_buf());
        let svc = state.auth_service().unwrap();
        let _master = svc.bootstrap("admin", "test-password-123").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let url = format!("http://{addr}/api/auth/login");
        let http = reqwest::Client::new();
        for _ in 0..5 {
            let r = http
                .post(&url)
                .header("x-forwarded-for", "203.0.113.7")
                .header("cf-ray", "abc123")
                .json(&json!({"username": "admin", "password": "definitely-wrong-password"}))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 401);
        }
        let r = http
            .post(&url)
            .header("x-forwarded-for", "203.0.113.7")
            .header("cf-ray", "abc123")
            .json(&json!({"username": "admin", "password": "definitely-wrong-password"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 429, "6th failure from the same XFF client must throttle");
        let r = http
            .post(&url)
            .header("x-forwarded-for", "203.0.113.8")
            .header("cf-ray", "abc123")
            .json(&json!({"username": "admin", "password": "definitely-wrong-password"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 401, "a fresh XFF client has its own bucket");
        server.abort();
    }

    #[test]
    fn post_refresh_migrations_bare_grouped_idempotent() {
        let doc = json!({
            "duskrouter": {
                "connections": {
                    "opencode-go": {"type": "opencode-go"},
                    "opencode": {"type": "opencode-go"},
                    "opendesign": {"type": "opendesign", "plan": "od-go"},
                    "claude-bridge": {"type": "claude-bridge"}
                }
            },
            "auto": {
                "tiers": {
                    "SIMPLE": [
                        "opencode/muse-ember-1.1-free#xhigh",
                        "opencode-go/muse-ember-1.1#max",
                        "opendesign/muse-ember-1.1#high",
                        "opencode-go/claude-haiku-5-5#high",
                        "claude-bridge/claude-sonnet-5-6#xhigh",
                        "local/swift-qwen4-35b#xhigh"
                    ],
                    "MEDIUM": ["opencode-go/muse-ember-1.1#max"]
                },
                "shareGroups": {"SIMPLE": [["opencode/muse-ember-1.1-free#xhigh", "opencode-go/muse-ember-1.1#max"]]}
            }
        });
        let by_conn = std::collections::BTreeMap::from([
            ("opencode-go".to_string(), vec!["muse-ember-1.1".to_string(), "claude-haiku-5-5".to_string()]),
            ("opencode".to_string(), vec!["muse-ember-1.1-free".to_string(), "claude-haiku-5-5".to_string()]),
            ("opendesign".to_string(), vec!["muse-ember-1.1".to_string()]),
            ("claude-bridge".to_string(), vec!["claude-sonnet-5-6".to_string()]),
        ]);
        let (out, changed) = apply_catalog_post_refresh_migrations(&doc, &by_conn);
        assert!(changed, "first pass must change provider-qualified tiers");
        assert_eq!(out["auto"]["tiers"]["SIMPLE"], json!([
            "muse-ember-1.1#xhigh",
            "muse-ember-1.1#max",
            "muse-ember-1.1#high",
            "claude-haiku-5-5#high",
            "claude-bridge/claude-sonnet-5-6#xhigh",
            "local/swift-qwen4-35b#xhigh"
        ]), "#21 preserves #effort on grouped and bare refs");
        assert_eq!(out["auto"]["tiers"]["MEDIUM"], json!(["muse-ember-1.1#max"]));
        assert_eq!(out["auto"]["shareGroups"], json!({}));
        let (out2, changed2) = apply_catalog_post_refresh_migrations(&out, &by_conn);
        assert!(!changed2, "second pass must be a no-op");
        assert_eq!(out2, out);
    }
}

/// Live engine pieces built from one merged-config snapshot: the JEV
/// judge client and the catalog service (connections + key seam). One
/// builder feeds startup (`with_live_engine`) and every later save
/// (`set_config_value` reload), so a GUI/API save takes effect without
/// a restart. Sessions/upstream/adapter brain state are NOT rebuilt —
/// only these config-derived clients.
struct BuiltEngine {
    jev: Option<Arc<jev::HttpJevClient>>,
    catalog: Arc<catalog::CatalogService>,
}

/// Push every connection's declared `models` (if any) into `catalog`.
/// Invalid/absent shapes parse to empty, which `set_declared_models`
/// treats as "none declared" — harmless by construction.
fn wire_declared_models(catalog: &catalog::CatalogService, doc: &serde_json::Value) {
    let Some(conns) = doc
        .get("duskrouter")
        .and_then(|d| d.get("connections"))
        .and_then(|c| c.as_object())
    else {
        return;
    };
    for (id, conn) in conns {
        catalog.set_declared_models(id, catalog::parse_declared_models_value(conn));
    }
}

/// Push manual `funded: true` Zen connection ids into the catalog so
/// paid Zen rows are included by default for funded accounts.
fn wire_zen_funds(catalog: &catalog::CatalogService, doc: &serde_json::Value) {
    catalog.set_zen_manual_funded(crate::zen_balance::funded_zen_conn_ids(doc));
}

fn build_live_engine(
    doc: &serde_json::Value,
    svc: &Arc<auth::AuthService>,
) -> Option<BuiltEngine> {
    let settings = config_store::build_runtime(&doc.to_string())
        .map(|r| r.duskrouter)
        .ok()?;
    let connections: Vec<connections::ConnectionConfig> = settings
        .connections
        .iter()
        .filter(|(_, v)| config_store::connection_enabled(v))
        .map(|(id, v)| {
            let typ = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
            let kind = connections::ConnectionKind::parse(typ);
            let mut cfg = connections::connection_defaults(id, &kind);
            if let Some(b) = v.get("baseUrl").and_then(|b| b.as_str()) {
                if !b.is_empty() {
                    cfg = connections::with_base_url(cfg, b);
                }
            }
            // claudeSidecar serves /healthz (with its model list), not
            // /v1/models; polling the latter 404s every cycle.
            if v.get("claudeSidecar").and_then(serde_json::Value::as_bool) == Some(true)
                && !cfg.base_url.is_empty()
            {
                cfg.models_url = format!("{}/healthz", cfg.base_url.trim_end_matches('/'));
                cfg.models_fallback_url = None;
            }
            cfg
        })
        .collect();
    let store = svc.store().clone();
    let key_for: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> = {
        let s = svc.clone();
        Arc::new(move |id: &str| s.provider_key(id))
    };
    let catalog = Arc::new(
        catalog::CatalogService::new(store.clone(), connections).with_key_resolver(key_for),
    );
    wire_declared_models(&catalog, doc);
    wire_zen_funds(&catalog, doc);
    // Item 5: seed bridge rows on every engine build, not only at
    // startup -- a rebuilt engine (config save adding the bridge)
    // must not serve direct picks from an empty catalog.
    let _ = catalog.seed_harness_catalog();
    let jev_enabled = doc
        .pointer("/duskrouter/jevEnabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let jev_ok = api::validate_judge_url(&settings, settings.allow_remote_jev).is_ok();
    let jev = if jev_enabled && jev_ok {
        Some(Arc::new(jev::HttpJevClient::new(
            api::jev_client_config_for(svc, doc, &settings),
        )))
    } else {
        None
    };
    Some(BuiltEngine { jev, catalog })
}
