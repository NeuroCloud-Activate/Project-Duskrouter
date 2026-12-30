//! Plan Task 3: Config store — atomic save, mtime poll, ArcSwap, last-good.
//! Plan Task 8: config validation + panel-save preservation.
//!
//! Single write path (§9.2): validate → build `RuntimeConfig` →
//! `config.json.tmp` → fsync file+dir → `.bak-<ts>` copy → rename over
//! `config.json` → `ArcSwap::store`. External edits are picked up by a
//! 2 s `(mtime,size)` poll; a bad external file keeps the last-good
//! snapshot serving and sets the GUI banner flag (`last_error`).
//! §22 shape: the `duskrouter` namespace is flat (one nesting level);
//! the inherited model-selector shape stays exactly as core parses it.
//! Runtime is multi-threaded (§21): readers take lock-free `ArcSwap`
//! snapshots; the poll runs on its own spawned task.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use autorouter_core_impl::config::{parse_config_value, Mode, TIER_NAMES};
use autorouter_core_impl::merged_config::parse_merged_config;
use autorouter_core_impl::panel_save::merge_panel_save;
use autorouter_core_impl::selector::validate_selector_config;
use autorouter_core_impl::ModelRef;
use serde_json::{json, Map, Value};

/// Flat `duskrouter` namespace settings (§10.2) parsed from the merged
/// document's top-level `duskrouter` object. Unknown keys inside it are
/// preserved in `RuntimeConfig::merged`, never dropped.
#[derive(Debug, Clone)]
pub struct DuskRouterSettings {
    /// `duskrouter.jevProvider`: `"shim"` (default, local TorchCast),
    /// `"openrouter"` (OpenRouter Decisions API), or `"custom"` (generic
    /// endpoint; `jevUrl` posted verbatim). B43 dropdown field.
    pub jev_provider: String,
    /// `duskrouter.jevName`: display label for the judge (GUI + status).
    /// Never a secret; never used for routing.
    pub jev_name: String,
    pub jev_url: String,
    pub jev_model: String,
    pub jev_timeout_ms: u64,
    pub jev_max_in_flight: u64,
    /// `duskrouter.jevFallbackTier`: `"Simple"` (default) | `"Medium"` |
    /// `"Complex"` | `"Maximum"` — tier used when the JEV judge fails.
    pub jev_fallback_tier: String,
    pub allow_remote_jev: bool,
    pub context_limit: u64,
    pub output_limit: u64,
    pub max_failover_attempts: u32,
    pub first_chunk_timeout_ms: u64,
    pub image_token_estimate: u64,
    pub retention_rows: u64,
    /// `duskrouter.priceOverrides`: "conn/model" -> price map (object,
    /// default {}). Typed by pricing; preserved verbatim here.
    pub price_overrides: Value,
    /// Explicit `auto.shareGoAccounts` when present in the document.
    pub share_go_accounts_configured: Option<bool>,
    /// `duskrouter.loadBalanceProfile`: `"balanced"` (default) | `"usage-first"`
    /// | `"capacity-first"` (decisions §34; validated in `validate_duskrouter`).
    pub load_balance_profile: String,
    /// `duskrouter.efficiency` knobs (§5.6/§5.4): win margin (points),
    /// min clean-rate floor, priced-coverage floor, unknown-share block,
    /// gate thresholds, primary ledger. Defaults: margin 10, floor 0.70,
    /// priced floor 0.80, unknown block 0.50, gates 30/200, ledger list.
    pub efficiency_margin_points: f64,
    pub efficiency_min_clean_rate: f64,
    pub efficiency_priced_share_floor: f64,
    pub efficiency_unknown_share_block: f64,
    pub efficiency_provisional_min: f64,
    pub efficiency_suggest_min: f64,
    pub efficiency_primary_ledger: String,
    /// `connections`: id → {type, name, baseUrl, ...} (non-secret only).
    pub connections: BTreeMap<String, Value>,
    /// Per-router `duskrouter` overrides keyed by router slug.
    pub routers: BTreeMap<String, Value>,
}

impl DuskRouterSettings {
    /// Effective judge endpoint: OpenRouter posts to `{jev_url}/decisions`;
    /// shim and custom post `jev_url` verbatim (it IS the full endpoint).
    pub fn jev_endpoint_url(&self) -> String {
        match crate::jev::JevProvider::parse(&self.jev_provider) {
            crate::jev::JevProvider::OpenRouter => {
                crate::jev::openrouter_decisions_url(&self.jev_url)
            }
            crate::jev::JevProvider::Shim | crate::jev::JevProvider::Custom => self.jev_url.clone(),
        }
    }

    /// Typed judge provider (`"shim"` default / `"openrouter"`).
    pub fn jev_provider_kind(&self) -> crate::jev::JevProvider {
        crate::jev::JevProvider::parse(&self.jev_provider)
    }
}

impl Default for DuskRouterSettings {
    fn default() -> Self {
        Self {
            jev_provider: "shim".to_string(),
            jev_name: String::new(),
            jev_url: "http://192.168.2.11:8013/v1/systemone".to_string(),
            jev_model: "torchcast-decision-4b-v1.3".to_string(),
            jev_timeout_ms: 2000,
            jev_max_in_flight: 4,
            jev_fallback_tier: "Simple".to_string(),
            allow_remote_jev: false,
            context_limit: 256_000,
            output_limit: 32_768,
            max_failover_attempts: 4,
            first_chunk_timeout_ms: 60_000,
            image_token_estimate: 2000,
            retention_rows: 100_000,
            price_overrides: json!({}),
            share_go_accounts_configured: None,
            load_balance_profile: "balanced".to_string(),
            efficiency_margin_points: 10.0,
            efficiency_min_clean_rate: 0.70,
            efficiency_priced_share_floor: 0.80,
            efficiency_unknown_share_block: 0.50,
            efficiency_provisional_min: 30.0,
            efficiency_suggest_min: 200.0,
            efficiency_primary_ledger: "list".to_string(),
            connections: BTreeMap::new(),
            routers: BTreeMap::new(),
        }
    }
}

/// One validated, normalized config generation. `merged` is the
/// `parse_merged_config` output (version/cooldown pinned, auto block
/// normalized, unknowns preserved).
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub merged: Value,
    pub duskrouter: DuskRouterSettings,
}

/// File stamp used by the 2 s poll: `(mtime, size)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    mtime: SystemTime,
    size: u64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let md = std::fs::metadata(path).ok()?;
    Some(Stamp {
        mtime: md.modified().ok()?,
        size: md.len(),
    })
}

#[derive(Debug)]
struct Inner {
    dir: PathBuf,
    inner: ArcSwap<RuntimeConfig>,
    last_error: Mutex<Option<String>>,
    stamp: Mutex<Option<Stamp>>,
}

/// Hot-reloadable config handle. `snapshot()` is lock-free (ArcSwap).
/// Clone shares the same underlying store (poll task holds a clone).
#[derive(Debug, Clone)]
pub struct ConfigStore {
    inner: Arc<Inner>,
}

impl ConfigStore {
    /// Open the store at `dir`, loading `config.json` (defaults when
    /// missing/empty). Spawn the 2 s mtime poll task.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let dir = dir.to_path_buf();
        let cfg = load_dir(&dir)?;
        let initial_error = validate_duskrouter(&cfg).err();
        if let Some(e) = &initial_error {
            // First load has no last-good to fall back to: serve the raw
            // parsed doc (engine points where the user configured) and
            // surface the rejection in GUI banner + log instead of
            // discarding the doc. SSRF/secret checks still hard-reject
            // all later reloads and writes; only enforce-mode tier
            // emptiness is deferred (validated on writes).
            tracing::warn!(
                "config.json rejected on first load, serving raw doc: {e}"
            );
        }
        let store = ConfigStore {
            inner: Arc::new(Inner {
                stamp: Mutex::new(stamp(&dir.join("config.json"))),
                dir: dir.clone(),
                inner: ArcSwap::new(Arc::new(cfg)),
                last_error: Mutex::new(initial_error),
            }),
        };
        let poll_store = store.clone();
        // Spawn the poll only inside a runtime (sync unit tests open
        // the store without one; the server always runs under tokio).
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::spawn(poll_loop(poll_store));
        }
        Ok(store)
    }

    /// Current generation (lock-free). In-flight requests keep the
    /// prior `Arc` across a swap.
    pub fn snapshot(&self) -> Arc<RuntimeConfig> {
        self.inner.inner.load_full()
    }

    /// GUI banner flag: last reload/validation error, if any.
    pub fn last_error(&self) -> Option<String> {
        self.inner.last_error.lock().ok().and_then(|g| g.clone())
    }

    fn set_error(&self, e: Option<String>) {
        if let Ok(mut g) = self.inner.last_error.lock() {
            *g = e;
        }
    }

    fn refresh_stamp(&self) {
        if let Ok(mut s) = self.inner.stamp.lock() {
            *s = stamp(&self.inner.dir.join("config.json"));
        }
    }

    /// Validate + atomically write `text` as the new `config.json`,
    /// then swap the snapshot. On any failure the file and the
    /// serving snapshot are untouched (§9.2 rename-failure rule).
    pub fn save_text(&self, text: &str) -> Result<(), String> {
        let cfg = build_runtime(text)?;
        validate_duskrouter(&cfg)?;
        save_atomic(&self.inner.dir, text)?;
        self.inner.inner.store(Arc::new(cfg));
        self.set_error(None);
        self.refresh_stamp();
        Ok(())
    }

    /// Force a re-read of `config.json` (POST /api/config/reload path).
    /// Parse failure keeps last-good serving and sets `last_error`.
    pub fn reload(&self) -> Result<(), String> {
        match load_dir(&self.inner.dir).and_then(|cfg| {
            // FIX-D1: polled on-disk edits must clear the same SSRF
            // gate as PUT /api/config — otherwise a hand-edited
            // config.json naming a metadata host swaps in unvalidated.
            // Full validation keeps last-good on any rejection.
            validate_duskrouter(&cfg)?;
            Ok(cfg)
        }) {
            Ok(cfg) => {
                self.inner.inner.store(Arc::new(cfg));
                self.set_error(None);
                self.refresh_stamp();
                Ok(())
            }
            Err(e) => {
                self.set_error(Some(e.clone()));
                Err(e)
            }
        }
    }
}

/// Poll loop: every 2 s compare `(mtime,size)`; on change run the same
/// validate→swap pipeline. Bad external files keep last-good serving.
async fn poll_loop(store: ConfigStore) {
    let path = store.inner.dir.join("config.json");
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let cur = stamp(&path);
        let known = store.inner.stamp.lock().ok().and_then(|g| *g);
        if cur != known {
            let _ = store.reload();
            // Mark seen even on failure so a corrupt file does not
            // retry every 2 s; fixing the file changes the stamp again.
            if let Ok(mut g) = store.inner.stamp.lock() {
                *g = cur;
            }
        }
    }
}

/// Parse + normalize merged text into a `RuntimeConfig`.
/// Pipeline (§9.2 steps 1–2 + duskrouter parse).
pub fn build_runtime(text: &str) -> Result<RuntimeConfig, String> {
    // Slice 5 (§5.9): raw-shape gate for `auto.trial` BEFORE
    // normalization (core drops wrong shapes silently; the config
    // write path must reject them with the field named).
    validate_trial_shape(text)?;
    let merged = parse_merged_config(text)?;
    let duskrouter = parse_duskrouter_settings(&merged);
    Ok(RuntimeConfig { merged, duskrouter })
}

/// Slice 5 (§5.9): `auto.trial` / `auto.routers.*.trial` raw-shape
/// validation. Absent/`null` = unconfigured (allowed). Present must be
/// an object `{enabled: bool, candidate: "provider/model[#variant]",
/// every: int >= 2}` (legacy `task_split` accepted alone; `taskSplit`
/// and both-keys-present are rejected — never silently merged).
/// Errors name the offending path.
fn validate_trial_shape(text: &str) -> Result<(), String> {
    let Ok(doc) = serde_json::from_str::<Value>(text) else {
        return Ok(());
    };
    fn check(label: &str, trial: &Value) -> Result<(), String> {
        if trial.is_null() {
            return Ok(());
        }
        let Some(obj) = trial.as_object() else {
            return Err(format!("{label}.trial: must be an object {{enabled, candidate, every}}"));
        };
        if let Some(en) = obj.get("enabled") {
            if !en.is_boolean() {
                return Err(format!("{label}.trial.enabled: must be a boolean, got {en}"));
            }
        }
        if let Some(cand) = obj.get("candidate") {
            let ok = cand
                .as_str()
                .is_some_and(|s| autorouter_core_impl::config::parse_ref_string(s).is_some());
            if !ok {
                return Err(format!(
                    "{label}.trial.candidate: must be a parseable provider/model[#variant] ref, got {cand}"
                ));
            }
        }
        if obj.contains_key("taskSplit") {
            return Err(format!("{label}.trial.taskSplit: unsupported spelling (use every or legacy task_split)"));
        }
        let has_every = obj.contains_key("every");
        let has_legacy = obj.contains_key("task_split");
        if has_every && has_legacy {
            return Err(format!("{label}.trial: every and task_split are both present; keep one"));
        }
        if let Some(ev) = obj.get("every") {
            if ev.as_u64().filter(|n| *n >= 2).is_none() || ev.as_f64().map(|f| f.fract() != 0.0).unwrap_or(false) {
                return Err(format!("{label}.trial.every: must be an integer >= 2, got {ev}"));
            }
        }
        if let Some(ev) = obj.get("task_split") {
            if ev.as_u64().filter(|n| *n >= 2).is_none() || ev.as_f64().map(|f| f.fract() != 0.0).unwrap_or(false) {
                return Err(format!("{label}.trial.task_split: must be an integer >= 2, got {ev}"));
            }
        }
        Ok(())
    }
    if let Some(t) = doc.pointer("/auto/trial") {
        check("auto", t)?;
    }
    if let Some(routers) = doc.pointer("/auto/routers").and_then(|v| v.as_object()) {
        for (key, router) in routers {
            if let Some(t) = router.get("trial") {
                check(&format!("auto.routers.{key}"), t)?;
            }
        }
    }
    Ok(())
}

fn parse_duskrouter_settings(merged: &Value) -> DuskRouterSettings {
    let mut s = DuskRouterSettings::default();
    let Some(dr) = merged.get("duskrouter").and_then(|v| v.as_object()) else {
        // Still read shareGoAccounts: it lives under `auto`.
        s.share_go_accounts_configured = merged
            .get("auto")
            .and_then(|v| v.as_object())
            .and_then(|o| o.get("shareGoAccounts"))
            .and_then(|v| v.as_bool());
        return s;
    };
    let get_str = |k: &str| dr.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let get_u64 = |k: &str| dr.get(k).and_then(|v| v.as_u64());
    // Keep raw (unvalidated) provider text: validate_duskrouter rejects
    // anything but "shim"/"openrouter"/"custom", so an unknown string
    // must survive parsing to be reported. Normalization happens below.
    if let Some(v) = get_str("jevProvider") {
        s.jev_provider = v;
    }
    if let Some(v) = get_str("jevName") {
        s.jev_name = v;
    }
    let has_url = dr.get("jevUrl").and_then(|v| v.as_str()).is_some();
    let has_model = dr.get("jevModel").and_then(|v| v.as_str()).is_some();
    if let Some(v) = get_str("jevUrl") {
        s.jev_url = v;
    }
    if let Some(v) = get_str("jevModel") {
        s.jev_model = v;
    }
    // OpenRouter defaults apply only when the keys are absent (explicit
    // values always win): base https://openrouter.ai/api/v1 + pinned
    // canonical pplx-decider slug.
    if s.jev_provider.eq_ignore_ascii_case("openrouter") {
        s.jev_provider = "openrouter".to_string();
        if !has_url {
            s.jev_url = crate::jev::DEFAULT_OPENROUTER_JEV_URL.to_string();
        }
        if !has_model {
            s.jev_model = crate::jev::DEFAULT_OPENROUTER_JEV_MODEL.to_string();
        }
    } else if s.jev_provider.eq_ignore_ascii_case("shim") {
        s.jev_provider = "shim".to_string();
    } else if s.jev_provider.eq_ignore_ascii_case("custom") {
        s.jev_provider = "custom".to_string();
    }
    if let Some(v) = get_u64("jevTimeoutMs") {
        s.jev_timeout_ms = v;
    }
    if let Some(v) = get_u64("jevMaxInFlight") {
        s.jev_max_in_flight = v;
    }
    if let Some(v) = get_str("jevFallbackTier") {
        s.jev_fallback_tier = v;
    }
    if let Some(v) = dr.get("allowRemoteJev").and_then(|v| v.as_bool()) {
        s.allow_remote_jev = v;
    }
    if let Some(v) = get_u64("contextLimit") {
        s.context_limit = v;
    }
    if let Some(v) = get_u64("outputLimit") {
        s.output_limit = v;
    }
    if let Some(v) = get_u64("maxFailoverAttempts") {
        s.max_failover_attempts = v as u32;
    }
    if let Some(v) = get_u64("firstChunkTimeoutMs") {
        s.first_chunk_timeout_ms = v;
    }
    if let Some(v) = get_u64("imageTokenEstimate") {
        s.image_token_estimate = v;
    }
    if let Some(v) = get_u64("retentionRows") {
        s.retention_rows = v;
    }
    if let Some(v) = dr.get("priceOverrides").cloned() {
        s.price_overrides = v;
    }
    if let Some(v) = get_str("loadBalanceProfile") {
        s.load_balance_profile = v;
    }
    if let Some(eff) = dr.get("efficiency").and_then(|v| v.as_object()) {
        let get_f = |k: &str| eff.get(k).and_then(|v| v.as_f64());
        if let Some(v) = get_f("marginPoints") { s.efficiency_margin_points = v; }
        if let Some(v) = get_f("minCleanRate") { s.efficiency_min_clean_rate = v; }
        if let Some(v) = get_f("pricedShareFloor") { s.efficiency_priced_share_floor = v; }
        if let Some(v) = get_f("unknownShareBlock") { s.efficiency_unknown_share_block = v; }
        if let Some(v) = get_f("provisionalMin") { s.efficiency_provisional_min = v; }
        if let Some(v) = get_f("suggestMin") { s.efficiency_suggest_min = v; }
        if let Some(v) = eff.get("primaryLedger").and_then(|v| v.as_str()) { s.efficiency_primary_ledger = v.to_string(); }
    }
    s.share_go_accounts_configured = merged
        .get("auto")
        .and_then(|v| v.as_object())
        .and_then(|o| o.get("shareGoAccounts"))
        .and_then(|v| v.as_bool());
    if let Some(conns) = dr.get("connections").and_then(|v| v.as_object()) {
        for (id, v) in conns {
            s.connections.insert(id.clone(), v.clone());
        }
    }
    if let Some(routers) = dr.get("routers").and_then(|v| v.as_object()) {
        for (id, v) in routers {
            s.routers.insert(id.clone(), v.clone());
        }
    }
    s
}

/// Load `config.json` from `dir` (defaults when missing/empty) and
/// normalize via `parse_merged_config`. Task 3 interface.
pub fn load_dir(dir: &Path) -> Result<RuntimeConfig, String> {
    let text = match std::fs::read_to_string(dir.join("config.json")) {
        Ok(t) if !t.trim().is_empty() => t,
        _ => "{}".to_string(),
    };
    let cfg = build_runtime(&with_seed_routers(&text))?;
    // FIX-D1: SSRF/secret checks run on every load so an on-disk
    // config naming a metadata/link-local host can never become
    // the serving snapshot. LAN/loopback literals pass. Tier
    // emptiness in enforce mode is validated on writes only: on
    // first load with no last-good, the raw doc must still serve
    // (ConfigStore::open records the rejection), else a partial
    // user config silently falls back to production defaults.
    validate_duskrouter_first_load(&cfg)?;
    Ok(cfg)
}

/// Bare `"<conn>/<model>"` refs for models `models_by_conn` serves on
/// more than one connection, grouped per model. Deterministic: model
/// name ascending, connections ascending within a group (the input map
/// and model lists are sorted before grouping, so the result does not
/// depend on caller ordering). Only parseable refs are kept.
fn shared_model_groups(
    models_by_conn: &std::collections::BTreeMap<String, Vec<String>>,
) -> Vec<Vec<String>> {
    let mut by_model: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for (conn, models) in models_by_conn {
        let mut models: Vec<&String> = models.iter().filter(|m| !m.trim().is_empty()).collect();
        models.sort();
        models.dedup();
        for model in models {
            let r = format!("{conn}/{model}");
            if autorouter_core_impl::config::parse_ref_string(&r).is_some() {
                let entry = by_model.entry(model.clone()).or_default();
                if !entry.contains(&r) {
                    entry.push(r);
                }
            }
        }
    }
    by_model
        .into_values()
        .filter(|refs| refs.len() >= 2)
        .collect()
}

/// Seed `shareGroups` for every router in `auto` (the default router and
/// each `auto.routers.*`): models served by >=2 connections
/// (`models_by_conn`, from the catalog) become one share group of bare
/// `"<conn>/<model>"` refs per tier. A group lands in a tier only when
/// every member ref is already in that tier's ladder — core
/// (`validate_share_groups`) and `check_router` both require group
/// members to be ladder refs, so groups are never seeded for refs no
/// ladder carries; those models group only once a ladder holds them.
/// MERGE is idempotent and lossless: existing groups (including
/// user-authored, variant-carrying ones) are kept verbatim, seeded
/// groups append only when an identical group is not already present,
/// and nothing is ever deleted. Named routers without their own tiers
/// inherit the default tiers for the check, matching core parse.
pub fn seed_share_groups_from_connections(
    doc: &mut Value,
    models_by_conn: &std::collections::BTreeMap<String, Vec<String>>,
) {
    let seeded = shared_model_groups(models_by_conn);
    if seeded.is_empty() {
        return;
    }
    fn merge_into(router: &mut Map<String, Value>, fallback_tiers: Option<&Map<String, Value>>, seeded: &[Vec<String>]) {
        let ladder_of = |tier: &str| -> Vec<String> {
            let tiers = router
                .get("tiers")
                .and_then(Value::as_object)
                .and_then(|t| t.get(tier))
                .or_else(|| fallback_tiers.and_then(|t| t.get(tier)));
            tiers
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| match v {
                            // Ladders may carry object-form refs; normalise
                            // both forms to the canonical bare string.
                            Value::String(s) => autorouter_core_impl::config::parse_ref_string(s.as_str())
                                .map(|m| match m.variant.as_deref() {
                                    Some(var) => format!("{}/{}#{var}", m.provider, m.model),
                                    None => format!("{}/{}", m.provider, m.model),
                                }),
                            Value::Object(o) => {
                                let provider = o.get("provider").and_then(Value::as_str)?;
                                let model = o.get("model").and_then(Value::as_str)?;
                                if provider.is_empty() || model.is_empty() {
                                    return None;
                                }
                                match o.get("variant").and_then(Value::as_str) {
                                    Some(var) if !var.is_empty() && var != "default" => {
                                        Some(format!("{provider}/{model}#{var}"))
                                    }
                                    _ => Some(format!("{provider}/{model}")),
                                }
                            }
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut additions: Map<String, Value> = Map::new();
        for tier in TIER_NAMES {
            let ladder = ladder_of(tier);
            let fresh: Vec<Value> = seeded
                .iter()
                .filter(|g| g.iter().all(|r| ladder.contains(r)))
                // Members in ladder order (engine/grouping preserve this).
                .map(|g| {
                    let mut ordered: Vec<String> = Vec::new();
                    for r in &ladder {
                        if g.contains(r) && !ordered.contains(r) {
                            ordered.push(r.clone());
                        }
                    }
                    json!(ordered)
                })
                .collect();
            if !fresh.is_empty() {
                additions.insert(tier.to_string(), Value::Array(fresh));
            }
        }
        if additions.is_empty() {
            return;
        }
        let entry = router
            .entry("shareGroups".to_string())
            .or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        let groups = entry.as_object_mut().unwrap();
        for (tier, fresh) in additions {
            let list = groups
                .entry(tier)
                .or_insert_with(|| json!([]));
            if !list.is_array() {
                *list = json!([]);
            }
            let arr = list.as_array_mut().unwrap();
            for g in fresh.as_array().unwrap() {
                if !arr.contains(g) {
                    arr.push(g.clone());
                }
            }
        }
    }
    let Some(auto) = doc.get_mut("auto").and_then(Value::as_object_mut) else {
        return;
    };
    let default_tiers: Option<Map<String, Value>> = auto
        .get("tiers")
        .and_then(Value::as_object)
        .cloned();
    // Default router: shareGroups live beside `tiers` at the top level.
    merge_into(auto, None, &seeded);
    if let Some(routers) = auto.get_mut("routers").and_then(Value::as_object_mut) {
        for router in routers.values_mut() {
            if let Some(obj) = router.as_object_mut() {
                merge_into(obj, default_tiers.as_ref(), &seeded);
            }
        }
    }
}

/// One canonical Claude connection: every `litellm`/`claude-bridge` ref
/// whose model is a `claude-*` model moves to the single
/// `claude-headless` (`claude-token`) connection. Model and variant are
/// unchanged and position is preserved (1:1 swap, so the max-7 ladder
/// rule is unaffected). Walks `auto.tiers`, `auto.routers.*.tiers`,
/// `shareGroups` at both levels, and the scalar `auto.shadowBaseline`
/// string. Object-form refs
/// (`{provider, model, variant?}`) rewrite `provider`; string refs
/// (`"provider/model#variant"`) and share-group members rewrite the
/// provider prefix. Null/other entries are left untouched, as are
/// non-Claude models on `litellm`. No-op (returns false) unless a
/// `claude-token` connection with id `claude-headless` is configured —
/// refs never point at a missing connection. Idempotent; returns
/// whether anything changed.
pub fn canonicalize_claude_refs(doc: &mut Value) -> bool {
    fn is_canonical_target(doc: &Value) -> bool {
        doc.get("duskrouter")
            .and_then(|dr| dr.get("connections"))
            .and_then(|c| c.get("claude-headless"))
            .and_then(|c| c.get("type"))
            .and_then(Value::as_str)
            == Some("claude-token")
    }
    fn rewrite_object(obj: &mut Map<String, Value>) -> bool {
        let applies = matches!(
            obj.get("provider").and_then(Value::as_str),
            Some("litellm" | "claude-bridge")
        ) && obj
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|m| m.starts_with("claude-"));
        if applies {
            obj.insert(
                "provider".to_string(),
                Value::String("claude-headless".to_string()),
            );
            true
        } else {
            false
        }
    }
    fn rewrite_string(s: &str) -> Option<String> {
        let r = autorouter_core_impl::config::parse_ref_string(s)?;
        if matches!(r.provider.as_str(), "litellm" | "claude-bridge")
            && r.model.starts_with("claude-")
        {
            Some(match &r.variant {
                Some(v) => format!("claude-headless/{}#{v}", r.model),
                None => format!("claude-headless/{}", r.model),
            })
        } else {
            None
        }
    }
    fn rewrite_tier(items: &mut Vec<Value>) -> bool {
        let mut changed = false;
        for item in items.iter_mut() {
            match item {
                Value::Object(o) => changed |= rewrite_object(o),
                Value::String(s) => {
                    if let Some(new) = rewrite_string(s) {
                        *s = new;
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        changed
    }
    fn rewrite_tiers(router: &mut Map<String, Value>) -> bool {
        let mut changed = false;
        if let Some(tiers) = router.get_mut("tiers").and_then(Value::as_object_mut) {
            for ladder in tiers.values_mut() {
                if let Some(items) = ladder.as_array_mut() {
                    changed |= rewrite_tier(items);
                }
            }
        }
        changed
    }
    fn rewrite_share_groups(router: &mut Map<String, Value>) -> bool {
        let mut changed = false;
        if let Some(groups) = router
            .get_mut("shareGroups")
            .and_then(Value::as_object_mut)
        {
            for tier_groups in groups.values_mut() {
                if let Some(tier_groups) = tier_groups.as_array_mut() {
                    for group in tier_groups.iter_mut() {
                        if let Some(members) = group.as_array_mut() {
                            changed |= rewrite_tier(members);
                        }
                    }
                }
            }
        }
        changed
    }

    if !is_canonical_target(doc) {
        return false;
    }
    let Some(auto) = doc.get_mut("auto").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut changed = rewrite_tiers(auto) | rewrite_share_groups(auto);
    let baseline = auto.get("shadowBaseline").and_then(Value::as_str).and_then(rewrite_string);
    if let Some(baseline) = baseline {
        auto.insert("shadowBaseline".to_string(), Value::String(baseline));
        changed = true;
    }
    if let Some(routers) = auto.get_mut("routers").and_then(Value::as_object_mut) {
        for router in routers.values_mut() {
            if let Some(router) = router.as_object_mut() {
                changed |= rewrite_tiers(router);
                changed |= rewrite_share_groups(router);
            }
        }
    }
    changed
}

/// Seed the default (Auto) router tiers from the configured connections
/// when Auto has no tiers of its own: every tier gets the first model
/// known for each connection (from `catalog_page`). Connections with no
/// known model are skipped — a ref is never invented from the connection
/// id. Rewrites only empty tiers — a user-edited Auto is never touched.
/// Share-group seeding runs first, so models served by >=2 connections
/// group even when tiers already exist.
pub fn seed_auto_tiers_from_connections(
    doc: &mut Value,
    models_by_conn: &std::collections::BTreeMap<String, Vec<String>>,
) {
    // Canonicalize Claude refs onto the single `claude-headless`
    // connection first, so share-group seeding and tier seeding below
    // see (and keep) only canonical refs. No-op without the connection.
    canonicalize_claude_refs(doc);
    // Runs before the has_refs early return so existing tiers still gain
    // share groups for shared models on the next seed pass.
    seed_share_groups_from_connections(doc, models_by_conn);
    let Some(auto) = doc.get_mut("auto") else {
        return;
    };
    if !auto.is_object() {
        return;
    }
    let has_refs = auto
        .get("tiers")
        .and_then(Value::as_object)
        .map(|o| {
            o.values().any(|v| {
                v.as_array()
                    .map(|a| {
                        !a.is_empty()
                            && autorouter_core_impl::config::parse_ref_value(&a[0]).is_some()
                    })
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    if has_refs {
        return;
    }
    let mut ladder: Vec<Value> = Vec::new();
    for (conn, models) in models_by_conn {
        let Some(model) = models.first() else {
            continue; // never invent `conn/conn` from the connection id
        };
        let r = format!("{conn}/{model}");
        if autorouter_core_impl::config::parse_ref_string(&r).is_some() {
            ladder.push(json!(r));
        }
    }
    if ladder.is_empty() {
        return;
    }
    let obj = auto.as_object_mut().unwrap();
    let tiers_entry = obj
        .entry("tiers".to_string())
        .or_insert_with(|| json!({}));
    if !tiers_entry.is_object() {
        *tiers_entry = json!({});
    }
    let tiers_obj = tiers_entry.as_object_mut().unwrap();
    for t in TIER_NAMES {
        let entry = tiers_obj.entry(t.to_string()).or_insert_with(|| json!([]));
        let empty = entry.as_array().map(|a| a.is_empty()).unwrap_or(true);
        if empty {
            *entry = Value::Array(ladder.clone());
        }
    }
}

/// Default named seed routers (§26 Sub-Agent unchanged, §33 Lead-Agent).
fn default_seed_routers() -> Value {
    // REASONING tier is shown to users as "Maximum"; the internal
    // config key stays REASONING and every ref there carries #max.
    let sub_muse = "opencode-go/muse-ember-1.1#max";
    let sub_deepseek = "opencode-go/deepseek-v4.1-flash#max";
    let sub_hy4 = "opencode-go/hy4-flash#high";
    let sub_haiku = "claude-headless/claude-haiku-5-5#high";
    let sub_simple = json!([
        "opencode/muse-ember-1.1-free#xhigh",
        "opencode/deepseek-v4.1-flash-free#max",
        sub_muse,
        sub_hy4,
        sub_deepseek,
        sub_haiku,
    ]);
    let sub_medium = json!([
        sub_muse,
        sub_deepseek,
        sub_hy4,
        sub_haiku,
    ]);
    let sub_complex = json!([
        sub_muse,
        "opencode-go/kimi-k3.2-flash#max",
        "claude-headless/claude-sonnet-5-6#high",
    ]);
    let sub_reasoning = json!([
        sub_muse,
        "opencode-go/kimi-k3.2-flash#max",
        "claude-headless/claude-opus-5-6#max",
    ]);
    json!({
        "lead-agent-router": {
            "name": "Lead-Agent-Router",
            "mode": "shadow",
            "tiers": {
                "SIMPLE": [
                    "local/swift-qwen4-35b#xhigh",
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "opencode-go/glm-5.3-flash#high",
                    "claude-bridge/claude-haiku-5-5#xhigh",
                ],
                "MEDIUM": [
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "claude-headless/claude-sonnet-5-6#high",
                    "opencode-go/kimi-k3.2-flash#high",
                ],
                "COMPLEX": [
                    "claude-headless/claude-sonnet-5-6#xhigh",
                    "claude-bridge/claude-opus-5-6#medium",
                    "opencode-go/kimi-k3.2-flash#max",
                ],
                "REASONING": [
                    "claude-bridge/claude-opus-5-6#max",
                    "opencode-go/kimi-k3.2-flash#max",
                    "opencode-go/minimax-m4#max",
                ],
            },
        },
        "sub-agent-router": {
            "name": "Sub-Agent-Router",
            "mode": "shadow",
            "tiers": {
                "SIMPLE": sub_simple,
                "MEDIUM": sub_medium,
                "COMPLEX": sub_complex,
                "REASONING": sub_reasoning,
            },
        },
    })
}

/// Insert default named routers only when the document has never declared an
/// `auto.routers` map (first-run or pre-router config). An explicit `routers` map
/// — including `{}` after deleting every router — is never reseeded (§26).
fn with_seed_routers(text: &str) -> String {
    let Ok(mut raw) = serde_json::from_str::<Value>(text) else {
        return text.to_string();
    };
    if raw.get("auto").and_then(|a| a.get("routers")).is_some() {
        return text.to_string();
    }
    let Some(obj) = raw.as_object_mut() else {
        return text.to_string();
    };
    match obj.entry("auto".to_string()) {
        serde_json::map::Entry::Vacant(v) => {
            v.insert(json!({"routers": default_seed_routers()}));
        }
        serde_json::map::Entry::Occupied(mut o) => {
            let Some(auto_obj) = o.get_mut().as_object_mut() else {
                return text.to_string();
            };
            auto_obj.insert("routers".to_string(), default_seed_routers());
        }
    }
    serde_json::to_string(&raw).unwrap_or_else(|_| text.to_string())
}

/// `load(dir)` per Task 3 interface: read `dir/config.json`.
pub fn load(dir: &Path) -> Result<RuntimeConfig, String> {
    load_dir(dir)
}

/// Atomic write: `config.json.tmp` → fsync file+dir → `.bak-<ts>`
/// copy of previous → rename over `config.json`. `config.json` is
/// never partial; rename failure leaves the old file serving.
/// Task 8 note: text written here is the already-validated document;
/// callers at the API layer go through `save_text`/`save_panel`.
pub fn save_atomic(dir: &Path, text: &str) -> Result<(), String> {
    // Validate before touching disk when the text parses as a merged
    // doc (Task 8: validation on every save before touching disk).
    // Plain-text atomic writes from tests/tools that do not parse as
    // a full config still go through the atomic path unchanged.
    if let Ok(cfg) = build_runtime(text) {
        validate_duskrouter(&cfg)?;
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("create data dir: {e}"))?;
    let target = dir.join("config.json");
    let tmp = dir.join("config.json.tmp");

    let mut pretty = text.to_string();
    if !pretty.ends_with('\n') {
        pretty.push('\n');
    }
    {
        // FIX3: config.json can carry no keys, but keep the same 0600
        // discipline as secrets.json on Unix (data-dir ACL on Windows).
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(|e| format!("create tmp: {e}"))?;
        f.write_all(pretty.as_bytes())
            .map_err(|e| format!("write tmp: {e}"))?;
        f.sync_all().map_err(|e| format!("fsync tmp: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
    }
    fsync_dir(dir);

    // Keep previous file as config.json.bak-<ts> (and plain .bak alias).
    if target.exists() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = std::fs::copy(&target, dir.join(format!("config.json.bak-{ts}")));
        let _ = std::fs::copy(&target, dir.join("config.json.bak"));
    }

    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename tmp over config.json: {e}")
    })?;
    fsync_dir(dir);
    Ok(())
}

fn fsync_dir(dir: &Path) {
    // Best-effort directory fsync (no-op where unsupported, e.g. some
    // Windows volumes); the file fsync above is the hard guarantee.
    if let Ok(f) = std::fs::File::open(dir) {
        let _ = f.sync_all();
    }
}

/// Reject a raw model id containing '#' on catalog import so
/// `lib::parse_ref` never sees `MultipleVariantSeparators` from a
/// model id that itself carries a hash (Task 8 T1).
pub fn reject_raw_hash_model_id(model_id: &str) -> Result<(), String> {
    if model_id.contains('#') {
        return Err(format!(
            "model id {model_id:?} contains '#': raw-hash model ids are rejected on catalog import (use provider/model#variant refs)"
        ));
    }
    Ok(())
}

/// Panel-save (Task 8): full-map merge via core `merge_panel_save`,
/// shallow-merge any top-level `duskrouter` edits, validate, atomic
/// write, swap snapshot. `edits` for one-router tier edits is
/// `{"auto":{"routers":<full surviving map>}}` (missing key = deleted).
pub fn save_panel(
    store: &ConfigStore,
    tab: &str,
    fresh_text: &str,
    edits_json: &str,
) -> Result<(), String> {
    let merged_doc = merge_panel_save(tab, fresh_text, edits_json)?;
    let final_doc = if let Ok(edits) = serde_json::from_str::<Value>(edits_json) {
        if let Some(dr) = edits.get("duskrouter").cloned() {
            let mut out = merged_doc.as_object().cloned().unwrap_or_default();
            match (out.get_mut("duskrouter"), &dr) {
                (Some(Value::Object(cur)), Value::Object(new)) => {
                    for (k, v) in new {
                        cur.insert(k.clone(), v.clone());
                    }
                }
                _ => {
                    out.insert("duskrouter".to_string(), dr);
                }
            }
            Value::Object(out)
        } else {
            merged_doc
        }
    } else {
        merged_doc
    };
    let text = serde_json::to_string_pretty(&final_doc)
        .map_err(|e| format!("merged doc not serializable: {e}"))?;
    store.save_text(&text)
}

fn is_secret_looking(s: &str) -> bool {
    let t = s.trim();
    let low = t.to_ascii_lowercase();
    low.starts_with("sk-")
        || low.starts_with("oc_sk_")
        || low.starts_with("sk-ant-")
        || low.contains("api_key=")
        || low.contains("api_key:")
        || low.contains("apikey=")
}

/// Task 8 validation (§9.2 steps 2–4 + §10.2 ranges):
/// - selector roles shape via core `validate_selector_config` (when
///   `routes` present)
/// - ladders ≤7 refs/line, every ref parses, group members in ladder
/// - slug-safe named-router keys (`slugify_router_id(k) == k`)
/// - no secret-looking strings anywhere in the doc (value redacted)
/// - every ladder ref provider resolves to a known
///   `duskrouter.connections` id (fail-closed when connections are
///   configured; unknown → Err naming the provider)
/// - `jevTimeoutMs` 100..=5000, `jevMaxInFlight` 1..=16
/// - tiers non-empty when mode=enforce
/// - every `connections[*].baseUrl` and `jevUrl` passes
///   `ssrf::validate_connection_url` (FIX-D1: PUT /api/config and
///   on-disk polls are write paths too, not just provider CRUD)
/// Errors name the offending tier/index/provider (spec T4 → 400).
pub fn validate_duskrouter(cfg: &RuntimeConfig) -> Result<(), String> {
    validate_duskrouter_inner(cfg, true)
}

/// First-load validation: identical to [`validate_duskrouter`] except
/// an empty enforce-mode tier ladder is tolerated (see `load_dir`).
/// SSRF, secret-string, provider, and shape checks remain hard.
fn validate_duskrouter_first_load(cfg: &RuntimeConfig) -> Result<(), String> {
    validate_duskrouter_inner(cfg, false)
}

fn validate_duskrouter_inner(
    cfg: &RuntimeConfig,
    enforce_tier_nonempty: bool,
) -> Result<(), String> {
    let merged = &cfg.merged;

    // `duskrouter.exposeDirectModels` (spec §1.5): boolean-or-absent.
    if let Some(v) = merged.get("duskrouter").and_then(|d| d.get("exposeDirectModels")) {
        if !v.is_null() && v.as_bool().is_none() {
            return Err(format!(
                "duskrouter.exposeDirectModels: must be a boolean, got {v}"
            ));
        }
    }

    fn walk(v: &Value) -> Result<(), String> {
        match v {
            Value::String(s) => {
                if is_secret_looking(s) {
                    return Err(
                        "config contains a secret-looking string (value redacted)".to_string()
                    );
                }
                Ok(())
            }
            Value::Array(a) => {
                for x in a {
                    walk(x)?;
                }
                Ok(())
            }
            Value::Object(o) => {
                for x in o.values() {
                    walk(x)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
    walk(merged)?;

    // FIX-D1: SSRF gate on the config write path. Every connection
    // baseUrl and the judge URL must pass the literal check here;
    // hostname resolution is pinned at fetch time (upstream.rs).
    // Errors name the offending field path.
    if let Some(conns) = merged
        .get("duskrouter")
        .and_then(|v| v.get("connections"))
        .and_then(|v| v.as_object())
    {
        for (id, conn) in conns {
            if let Some(base) = conn.get("baseUrl").and_then(|v| v.as_str()) {
                if !base.trim().is_empty() {
                    crate::ssrf::validate_connection_url(base).map_err(|e| {
                        format!("duskrouter.connections.{id}.baseUrl: {e}")
                    })?;
                }
            }
        }
    }
    // Audio chains: `duskrouter.audio.{transcription,speech}` each
    // absent/null or an array of non-empty strings; a present but
    // wrong-shaped block must never load (same posture as trial).
    if let Some(audio) = merged.get("duskrouter").and_then(|v| v.get("audio")) {
        if !audio.is_null() {
            if !audio.is_object() {
                return Err(format!("duskrouter.audio: must be object, got {audio}"));
            }
            for key in ["transcription", "speech"] {
                if let Some(chain) = audio.get(key) {
                    if chain.is_null() {
                        continue;
                    }
                    let Some(arr) = chain.as_array() else {
                        return Err(format!(
                            "duskrouter.audio.{key}: must be array of strings, got {chain}"
                        ));
                    };
                    for (i, item) in arr.iter().enumerate() {
                        match item.as_str() {
                            Some(s) if !s.trim().is_empty() => {}
                            _ => {
                                return Err(format!(
                                    "duskrouter.audio.{key}[{i}]: must be non-empty string, got {item}"
                                ))
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(jev) = merged
        .get("duskrouter")
        .and_then(|v| v.get("jevUrl"))
        .and_then(|v| v.as_str())
    {
        if !jev.trim().is_empty() {
            // Judge-grade gate, not connection-grade: a public jevUrl
            // without allowRemoteJev must never persist to config.json
            // (the OpenRouter provider keeps its public-host waiver).
            let judge_ok = if cfg.duskrouter.jev_provider_kind() == crate::jev::JevProvider::OpenRouter {
                crate::ssrf::validate_connection_url(jev)
            } else {
                crate::ssrf::validate_jev_url(jev, cfg.duskrouter.allow_remote_jev)
            };
            judge_ok.map_err(|e| format!("duskrouter.jevUrl: {e}"))?;
        }
    }

    // Cloudflare Access keys: when present each must be a non-empty
    // string; team domain must be a bare hostname or https URL.
    // Absent = LAN mode (skip). Non-string/empty rejected.
    if let Some(v) = merged.get("duskrouter").and_then(|d| d.get("accessTeamDomain")) {
        if v.is_null() {
            // null = absent (LAN mode), skip
        } else if let Some(s) = v.as_str() {
            if !crate::api::valid_access_team_domain(s) {
                return Err(format!(
                    "duskrouter.accessTeamDomain: must be a non-empty bare hostname or https URL, got {:?}",
                    s
                ));
            }
        } else {
            return Err(format!(
                "duskrouter.accessTeamDomain: must be a non-empty string, got {v}"
            ));
        }
    }
    if let Some(v) = merged.get("duskrouter").and_then(|d| d.get("accessAud")) {
        if v.is_null() {
            // null = absent (LAN mode), skip
        } else if let Some(s) = v.as_str() {
            if s.trim().is_empty() {
                return Err(
                    "duskrouter.accessAud: must be a non-empty string".to_string()
                );
            }
        } else {
            return Err(format!(
                "duskrouter.accessAud: must be a non-empty string, got {v}"
            ));
        }
    }

    // Selector roles shape (only when routes present; core requires
    // version==1 which parse_merged_config pins).
    if merged.get("routes").is_some() {
        validate_selector_config(&merged.to_string())
            .map_err(|e| format!("selector shape invalid: {e}"))?;
    }

    // Judge provider: only "shim" | "openrouter" | "custom" (B43 dropdown
    // values). Unknown strings fail closed here; never default to shim.
    if let Some(raw) = merged
        .get("duskrouter")
        .and_then(|v| v.get("jevProvider"))
        .filter(|v| !v.is_string())
    {
        return Err(format!(
            "duskrouter.jevProvider: must be one \"shim\", \"openrouter\", \"custom\", got {raw}"
        ));
    }
    if crate::jev::JevProvider::parse_strict(&cfg.duskrouter.jev_provider).is_none() {
        return Err(format!(
            "duskrouter.jevProvider: must be one \"shim\", \"openrouter\", \"custom\", got {:?}",
            cfg.duskrouter.jev_provider
        ));
    }
    // Judge label: display-only string, ≤100 chars when present.
    if let Some(raw) = merged
        .get("duskrouter")
        .and_then(|v| v.get("jevName"))
        .filter(|v| !v.is_string())
    {
        return Err(format!(
            "duskrouter.jevName: must be a string label (<=100 chars), got {raw}"
        ));
    }
    if cfg.duskrouter.jev_name.chars().count() > 100 {
        return Err(
            "duskrouter.jevName: must be a string label (<=100 chars)".to_string()
        );
    }

    let dto = cfg.duskrouter.jev_timeout_ms;
    if !(100..=5000).contains(&dto) {
        return Err(format!(
            "duskrouter.jevTimeoutMs: must be in 100..5000, got {dto}"
        ));
    }
    let mf = cfg.duskrouter.jev_max_in_flight;
    if !(1..=16).contains(&mf) {
        return Err(format!(
            "duskrouter.jevMaxInFlight: must be in 1..16, got {mf}"
        ));
    }
    // §36: JEV fallback tier must be one of the four display labels.
    if let Some(raw) = merged
        .get("duskrouter")
        .and_then(|v| v.get("jevFallbackTier"))
        .filter(|v| !v.is_string())
    {
        return Err(format!(
            "duskrouter.jevFallbackTier: must be one of \"Simple\", \"Medium\", \"Complex\", \"Maximum\", got {raw}"
        ));
    }
    if !matches!(
        cfg.duskrouter.jev_fallback_tier.as_str(),
        "Simple" | "Medium" | "Complex" | "Maximum"
    ) {
        return Err(format!(
            "duskrouter.jevFallbackTier: must be one of \"Simple\", \"Medium\", \"Complex\", \"Maximum\", got {:?}",
            cfg.duskrouter.jev_fallback_tier
        ));
    }
    // B3 keys (tolerant defaults in parse; strict only on clear abuse):
    // retentionRows 1000..=1000000; priceOverrides object; per-connection
    // plan string|null, monthlyPrice/monthlyCap number|null.
    let rr = cfg.duskrouter.retention_rows;
    if !(1000..=1_000_000).contains(&rr) {
        return Err(format!(
            "duskrouter.retentionRows: must be in 1000..1000000, got {rr}"
        ));
    }
    if let Some(raw) = merged
        .get("duskrouter")
        .and_then(|v| v.get("loadBalanceProfile"))
        .filter(|v| !v.is_string())
    {
        return Err(format!(
            "duskrouter.loadBalanceProfile: must be one of \"balanced\", \"usage-first\", \"capacity-first\", got {raw}"
        ));
    }
    if !matches!(
        cfg.duskrouter.load_balance_profile.as_str(),
        "balanced" | "usage-first" | "capacity-first"
    ) {
        return Err(format!(
            "duskrouter.loadBalanceProfile: must be one of \"balanced\", \"usage-first\", \"capacity-first\", got {:?}",
            cfg.duskrouter.load_balance_profile
        ));
    }
    // Efficiency knobs (§5.6): ranges keep stats sane, never GUI-edited.
    {
        let d = &cfg.duskrouter;
        let bad = |k: &str, v: f64, lo: f64, hi: f64| -> Option<String> {
            if !v.is_finite() || v < lo || v > hi {
                Some(format!("duskrouter.efficiency.{k}: must be in {lo}..{hi}, got {v}"))
            } else { None }
        };
        for (k, v, lo, hi) in [
            ("marginPoints", d.efficiency_margin_points, 1.0, 30.0),
            ("minCleanRate", d.efficiency_min_clean_rate, 0.0, 1.0),
            ("pricedShareFloor", d.efficiency_priced_share_floor, 0.0, 1.0),
            ("unknownShareBlock", d.efficiency_unknown_share_block, 0.0, 1.0),
            ("provisionalMin", d.efficiency_provisional_min, 1.0, 200.0),
            ("suggestMin", d.efficiency_suggest_min, 1.0, 1000.0),
        ] {
            if let Some(e) = bad(k, v, lo, hi) { return Err(e); }
        }
        if d.efficiency_suggest_min < d.efficiency_provisional_min {
            return Err("duskrouter.efficiency.suggestMin: must be >= provisionalMin".to_string());
        }
        if !matches!(d.efficiency_primary_ledger.as_str(), "list" | "quota" | "actual") {
            return Err(format!(
                "duskrouter.efficiency.primaryLedger: must be one of \"list\", \"quota\", \"actual\", got {:?}",
                d.efficiency_primary_ledger
            ));
        }
        if let Some(raw) = merged.get("duskrouter").and_then(|v| v.get("efficiency")) {
            if !raw.is_object() {
                let _ = raw;
                return Err("duskrouter.efficiency: must be an object".to_string());
            }
        }
    }
    if let Some(po) = merged.get("duskrouter").and_then(|v| v.get("priceOverrides")) {
        if !po.is_object() {
            return Err("duskrouter.priceOverrides: must be an object map \"conn/model\" -> {inputPerM?,outputPerM?,cachedInputPerM?,cacheWritePerM?}".to_string());
        }
    }
    if let Some(conns) = merged.get("duskrouter").and_then(|v| v.get("connections")).and_then(|v| v.as_object()) {
        for (id, conn) in conns {
            let obj = conn.as_object().ok_or_else(|| format!("duskrouter.connections.{id}: must be an object"))?;
            if let Some(p) = obj.get("plan") {
                if !p.is_null() && !p.is_string() {
                    return Err(format!("duskrouter.connections.{id}.plan: must be string|null"));
                }
            }
            for k in ["monthlyPrice", "monthlyCap"] {
                if let Some(n) = obj.get(k) {
                    if !n.is_null() && !n.is_number() {
                        return Err(format!("duskrouter.connections.{id}.{k}: must be number|null"));
                    }
                }
            }
        }
    }

    let auto = merged.get("auto").cloned().unwrap_or_else(|| json!({}));
    let parsed =
        parse_config_value(&auto).map_err(|e| format!("auto block invalid: {e}"))?;

    let known: std::collections::HashSet<String> =
        cfg.duskrouter.connections.keys().cloned().collect();

    fn check_router(
        label: &str,
        tiers: &[Vec<ModelRef>],
        groups: &[Vec<Vec<ModelRef>>],
        enforce: bool,
        enforce_nonempty: bool,
        known: &std::collections::HashSet<String>,
    ) -> Result<(), String> {
        for (ti, ladder) in tiers.iter().enumerate() {
            let tier = TIER_NAMES[ti];
            if ladder.len() > 7 {
                return Err(format!(
                    "{label}.tiers.{tier}: ladder has {} refs, max 7 (index 7)",
                    ladder.len()
                ));
            }
            if enforce_nonempty && enforce && ladder.is_empty() {
                return Err(format!(
                    "{label}.tiers.{tier}: tier must be non-empty in enforce mode"
                ));
            }
            for (i, r) in ladder.iter().enumerate() {
                if r.provider.is_empty() || r.model.is_empty() {
                    return Err(format!(
                        "{label}.tiers.{tier}[{i}]: invalid model ref (missing provider/model)"
                    ));
                }
                // Built-in seed connection ids (§26/§33) stay valid on partial
                // configs (ineligible candidates until configured); arbitrary
                // unknown providers still fail closed.
                let builtin_conn = matches!(
                    r.provider.as_str(),
                    "local" | "claude-bridge" | "claude-headless" | "litellm" | "opencode-go" | "opencode"
                );
                if !known.is_empty() && !known.contains(&r.provider) && !builtin_conn {
                    return Err(format!(
                        "{label}.tiers.{tier}[{i}]: unknown connection {:?} (not in duskrouter.connections)",
                        r.provider
                    ));
                }
            }
            for (gi, g) in groups[ti].iter().enumerate() {
                if g.len() < 2 {
                    return Err(format!(
                        "{label}.shareGroups.{tier}[{gi}]: group has {} refs, min 2",
                        g.len()
                    ));
                }
                for m in g {
                    if !ladder.contains(m) {
                        return Err(format!(
                            "{label}.shareGroups.{tier}[{gi}]: group ref {}/{} not in tier ladder",
                            m.provider, m.model
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    // §5.9 item 1: the trial candidate's provider must be a configured
    // connection (the tier-check rule, no builtin exemption — a builtin
    // id with no connection configured can never serve a trial).
    fn check_trial_candidate(
        label: &str,
        candidate: &Option<ModelRef>,
        known: &std::collections::HashSet<String>,
    ) -> Result<(), String> {
        if let Some(c) = candidate {
            if !known.contains(&c.provider) {
                return Err(format!(
                    "{label}.trial.candidate: unknown connection {:?} (not in duskrouter.connections)",
                    c.provider
                ));
            }
        }
        Ok(())
    }
    check_trial_candidate("auto", &parsed.default_router.trial_candidate, &known)?;

    let enforce = parsed.default_router.mode == Mode::Enforce;
    check_router("auto", &parsed.default_router.tiers, &parsed.default_router.share_groups, enforce, enforce_tier_nonempty, &known)?;
    for (key, r) in &parsed.routers {
        if autorouter_core_impl::config::slugify_router_id(key) != *key {
            return Err(format!(
                "auto.routers.{key:?}: router key is not slug-safe (must match slugify_router_id)"
            ));
        }
        check_trial_candidate(&format!("auto.routers.{key}"), &r.trial_candidate, &known)?;
        let named_enforce = r.mode == Mode::Enforce;
        check_router(
            &format!("auto.routers.{key}"),
            &r.tiers,
            &r.share_groups,
            named_enforce,
            enforce_tier_nonempty,
            &known,
        )?;
    }

    // Regex fields must compile (§9.2 step 4).
    for field in [
        "titlePatterns",
        "auxiliaryPatterns",
        "compactionPatterns",
        "contextOverflowPatterns",
        "toolFailurePatterns",
    ] {
        if let Some(arr) = merged
            .get("duskrouter")
            .and_then(|v| v.get(field))
            .and_then(|v| v.as_array())
        {
            for (i, p) in arr.iter().enumerate() {
                if let Some(pat) = p.as_str() {
                    regex::Regex::new(pat).map_err(|e| {
                        format!("duskrouter.{field}[{i}]: bad regex: {e}")
                    })?;
                }
            }
        }
    }

    Ok(())
}

/// Effective `shareGoAccounts` (§20): configured value when set, else
/// defaulted true when ≥2 Go connections serve the same model; forced
/// false when <2 Go connections exist. Go connections are those whose
/// `duskrouter.connections[id].type` is `opencode-go` (or whose id
/// starts with `opencode-go`).
pub fn effective_share_go_accounts(cfg: &RuntimeConfig) -> bool {
    let go_ids: Vec<&String> = cfg
        .duskrouter
        .connections
        .iter()
        .filter(|(id, v)| {
            let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
            ty == "opencode-go" || id.starts_with("opencode-go")
        })
        .map(|(id, _)| id)
        .collect();
    if go_ids.len() < 2 {
        return false;
    }
    // ≥2 Go connections: default true only when they serve a common
    // model (provider differs, model id overlaps).
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut shared = false;
    if let Some(tiers) = cfg
        .merged
        .get("auto")
        .and_then(|v| v.get("tiers"))
        .and_then(|v| v.as_object())
    {
        'outer: for ladder in tiers.values() {
            let Some(items) = ladder.as_array() else { continue };
            for item in items {
                let (p, m) = match item {
                    Value::Object(o) => (
                        o.get("provider").and_then(|x| x.as_str()).unwrap_or(""),
                        o.get("model").and_then(|x| x.as_str()).unwrap_or(""),
                    ),
                    Value::String(s) => match s.split_once('/') {
                        Some((p, rest)) => (p, rest.split('#').next().unwrap_or("")),
                        None => continue,
                    },
                    _ => continue,
                };
                if go_ids.iter().any(|g| *g == p) && !m.is_empty() {
                    if !seen.insert(m.to_string()) {
                        shared = true;
                        break 'outer;
                    }
                }
            }
        }
    }
    cfg.duskrouter.share_go_accounts_configured.unwrap_or(shared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({
            "version": 1,
            "cooldownMs": 240000,
            "customThing": {"keep": "me"},
            "duskrouter": {
                "connections": {
                    "opencode-go": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go", "plan": "go", "monthlyPrice": 10.0, "monthlyCap": 100.0},
                    "litellm": {"type": "litellm", "baseUrl": "http://192.168.2.11:4000/v1"}
                },
                "jevTimeoutMs": 2000,
                "priceOverrides": {"opencode-go/claude-haiku-5-5": {"inputPerM": 1.25}}
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["opencode-go/deepseek-v4.1-flash"],
                    "MEDIUM": ["opencode-go/kimi-k2.5"],
                    "COMPLEX": ["opencode-go/kimi-k2.5"],
                    "REASONING": ["opencode-go/deepseek-reasoner"]
                }
            }
        })
    }

    fn seed_models() -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([
            (
                "opencode-go".to_string(),
                vec![
                    "deepseek-v4.1-flash".to_string(),
                    "only-here".to_string(),
                    "shared-not-laddered".to_string(),
                ],
            ),
            (
                "litellm".to_string(),
                vec![
                    "deepseek-v4.1-flash".to_string(),
                    "shared-not-laddered".to_string(),
                ],
            ),
        ])
    }

    #[test]
    fn seed_share_groups_autogroups_laddered_shared_models_and_skips_rest() {
        // sample() ladders opencode-go/deepseek-v4.1-flash in SIMPLE (and
        // opencode-go/kimi-k2.5 in MEDIUM/COMPLEX); litellm/deepseek is
        // added to SIMPLE here so the shared model is laddered on both
        // connections and may group. The shared-not-laddered model is
        // laddered nowhere and must not group (its refs are not ladder
        // refs, so core/config_store would reject/drop such a group).
        let mut doc = sample();
        doc["auto"]["tiers"]["SIMPLE"] = json!(["opencode-go/deepseek-v4.1-flash", "litellm/deepseek-v4.1-flash"]);
        let once = doc.clone();
        seed_auto_tiers_from_connections(&mut doc, &seed_models());
        assert_eq!(
            doc["auto"]["shareGroups"]["SIMPLE"],
            json!([["opencode-go/deepseek-v4.1-flash", "litellm/deepseek-v4.1-flash"]]),
            "shared model laddered on both conns groups; unique/not-laddered models do not"
        );
        // Seeding never rewrites tiers once refs exist.
        assert_eq!(doc["auto"]["tiers"], once["auto"]["tiers"]);
        // Second pass is a byte-identical no-op.
        let first = doc.to_string();
        seed_auto_tiers_from_connections(&mut doc, &seed_models());
        assert_eq!(doc.to_string(), first, "second seed must be byte-identical");
    }

    #[test]
    fn seed_share_groups_preserves_user_group_and_merges_new() {
        // Pre-existing user group (variant-carrying members) must survive
        // verbatim; a newly laddered shared model merges in beside it.
        let mut doc = sample();
        doc["auto"]["tiers"]["SIMPLE"] = json!(["opencode-go/deepseek-v4.1-flash", "litellm/deepseek-v4.1-flash"]);
        doc["auto"]["shareGroups"] = json!({"SIMPLE": [["opencode-go/deepseek-v4.1-flash#max", "litellm/deepseek-v4.1-flash#max"]]});
        seed_share_groups_from_connections(&mut doc, &seed_models());
        let groups = doc["auto"]["shareGroups"]["SIMPLE"].as_array().unwrap();
        assert_eq!(groups.len(), 2, "user group kept + seeded group merged: {doc}");
        assert_eq!(
            groups[0],
            json!(["opencode-go/deepseek-v4.1-flash#max", "litellm/deepseek-v4.1-flash#max"]),
            "user-authored group preserved verbatim"
        );
        assert_eq!(
            groups[1],
            json!(["opencode-go/deepseek-v4.1-flash", "litellm/deepseek-v4.1-flash"]),
            "bare seeded group appended"
        );
    }

    #[test]
    fn seed_share_groups_no_shared_noop_and_named_router_inherits() {
        // No model served on >=2 conns: document untouched.
        let mut plain = sample();
        let before = plain.to_string();
        seed_share_groups_from_connections(
            &mut plain,
            &BTreeMap::from([("opencode-go".to_string(), vec!["a".to_string()])]),
        );
        assert_eq!(plain.to_string(), before);

        // Named router without tiers inherits default ladders for the
        // ladder check (core parse inheritance), so its groups seed too.
        let mut doc = sample();
        doc["auto"]["tiers"]["SIMPLE"] = json!(["opencode-go/deepseek-v4.1-flash", "litellm/deepseek-v4.1-flash"]);
        doc["auto"]["routers"] = json!({"lead": {"mode": "shadow"}});
        seed_share_groups_from_connections(&mut doc, &seed_models());
        assert_eq!(
            doc["auto"]["routers"]["lead"]["shareGroups"]["SIMPLE"],
            json!([["opencode-go/deepseek-v4.1-flash", "litellm/deepseek-v4.1-flash"]])
        );
        assert_eq!(
            doc["auto"]["shareGroups"]["SIMPLE"],
            json!([["opencode-go/deepseek-v4.1-flash", "litellm/deepseek-v4.1-flash"]])
        );
    }

    fn canonical_doc() -> Value {
        json!({
            "duskrouter": {"connections": {
                "claude-headless": {"type": "claude-token", "baseUrl": "https://api.anthropic.com"},
                "litellm": {"type": "litellm", "baseUrl": "http://192.168.2.11:4000/v1"},
                "claude-bridge": {"type": "claude-bridge"},
                "opencode-go": {"type": "opencode-go"},
            }},
            "auto": {
                "tiers": {
                    "COMPLEX": ["litellm/claude-sonnet-5-6#high", "litellm/agentic-lead-complex#max", "litellm/Private-Lead"],
                    "REASONING": [{"provider": "litellm", "model": "claude-opus-5-6", "variant": "max"}, null, "opencode-go/muse-ember-1.1#max"],
                },
                "routers": {
                    "lead-agent-router": {"tiers": {
                        "SIMPLE": ["claude-bridge/claude-haiku-5-5#xhigh"],
                        "COMPLEX": ["litellm/claude-sonnet-5-6#xhigh", "claude-bridge/claude-opus-5-6#medium"],
                    }},
                },
                "shareGroups": {"COMPLEX": [["litellm/claude-sonnet-5-6#high", "claude-bridge/claude-opus-5-6#medium"]]},
            },
        })
    }

    #[test]
    fn canonicalize_rewrites_litellm_and_bridge_claude_refs_preserving_variant_position() {
        let mut doc = canonical_doc();
        assert!(canonicalize_claude_refs(&mut doc));
        assert_eq!(
            doc["auto"]["tiers"]["COMPLEX"],
            json!(["claude-headless/claude-sonnet-5-6#high", "litellm/agentic-lead-complex#max", "litellm/Private-Lead"]),
            "position/variant preserved; non-Claude litellm refs untouched"
        );
        assert_eq!(
            doc["auto"]["tiers"]["REASONING"][0],
            json!({"provider": "claude-headless", "model": "claude-opus-5-6", "variant": "max"}),
            "object-form ref rewrites provider only"
        );
        assert!(doc["auto"]["tiers"]["REASONING"][1].is_null(), "null entries untouched");
        assert_eq!(doc["auto"]["tiers"]["REASONING"][2], json!("opencode-go/muse-ember-1.1#max"));
        assert_eq!(
            doc["auto"]["routers"]["lead-agent-router"]["tiers"]["SIMPLE"],
            json!(["claude-headless/claude-haiku-5-5#xhigh"])
        );
        assert_eq!(
            doc["auto"]["routers"]["lead-agent-router"]["tiers"]["COMPLEX"],
            json!(["claude-headless/claude-sonnet-5-6#xhigh", "claude-headless/claude-opus-5-6#medium"])
        );
    }

    #[test]
    fn canonicalize_noop_without_claude_token_connection() {
        // Wrong type under the canonical id.
        let mut doc = canonical_doc();
        doc["duskrouter"]["connections"]["claude-headless"]["type"] = json!("litellm");
        let before = doc.to_string();
        assert!(!canonicalize_claude_refs(&mut doc));
        assert_eq!(doc.to_string(), before, "wrong-type connection must be a no-op");
        // Connection absent entirely.
        let mut doc = canonical_doc();
        doc["duskrouter"]["connections"].as_object_mut().unwrap().remove("claude-headless");
        let before = doc.to_string();
        assert!(!canonicalize_claude_refs(&mut doc));
        assert_eq!(doc.to_string(), before, "missing connection must be a no-op");
    }

    #[test]
    fn canonicalize_idempotent_and_rewrites_share_groups() {
        let mut doc = canonical_doc();
        assert!(canonicalize_claude_refs(&mut doc));
        assert_eq!(
            doc["auto"]["shareGroups"]["COMPLEX"],
            json!([["claude-headless/claude-sonnet-5-6#high", "claude-headless/claude-opus-5-6#medium"]]),
            "shareGroup member refs rewritten"
        );
        let after_first = doc.to_string();
        assert!(!canonicalize_claude_refs(&mut doc), "second run changes nothing");
        assert_eq!(doc.to_string(), after_first);
    }

    #[test]
    fn seed_entry_canonicalizes_before_seeding() {
        let mut doc = canonical_doc();
        seed_auto_tiers_from_connections(&mut doc, &BTreeMap::new());
        assert_eq!(
            doc["auto"]["tiers"]["COMPLEX"][0],
            json!("claude-headless/claude-sonnet-5-6#high"),
            "seed entry canonicalizes existing tiers"
        );
    }

    #[test]
    fn canonicalize_rewrites_shadow_baseline_scalar() {
        let mut doc = canonical_doc();
        doc["auto"]["shadowBaseline"] = json!("litellm/claude-sonnet-5-6");
        assert!(canonicalize_claude_refs(&mut doc));
        assert_eq!(doc["auto"]["shadowBaseline"], json!("claude-headless/claude-sonnet-5-6"));

        let mut doc = canonical_doc();
        doc["auto"]["shadowBaseline"] = json!("claude-bridge/claude-opus-5-6#max");
        assert!(canonicalize_claude_refs(&mut doc));
        assert_eq!(doc["auto"]["shadowBaseline"], json!("claude-headless/claude-opus-5-6#max"));

        let mut doc = canonical_doc();
        doc["auto"]["shadowBaseline"] = json!("litellm/deepseek-v4.1-flash");
        let before = doc.to_string();
        assert!(canonicalize_claude_refs(&mut doc)); // tiers still canonicalize
        assert_eq!(doc["auto"]["shadowBaseline"], json!("litellm/deepseek-v4.1-flash"), "non-Claude baseline unchanged");
        assert_ne!(before, doc.to_string());

        let mut doc = canonical_doc();
        doc["auto"]["shadowBaseline"] = json!("claude-headless/claude-sonnet-5-6");
        assert!(canonicalize_claude_refs(&mut doc)); // tiers still canonicalize
        assert_eq!(doc["auto"]["shadowBaseline"], json!("claude-headless/claude-sonnet-5-6"), "already-headless unchanged");
    }

    #[test]
    fn config_roundtrip_preserves_unknown() {
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &sample().to_string()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        let cfg = build_runtime(&text).unwrap();
        assert_eq!(cfg.merged["customThing"], json!({"keep": "me"}));
        assert_eq!(cfg.merged["version"], json!(1));
        assert_eq!(cfg.duskrouter.jev_timeout_ms, 2000);
    }

    #[test]
    fn mtime_poll_swaps_snapshot() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            save_atomic(dir.path(), &sample().to_string()).unwrap();
            let store = ConfigStore::open(dir.path()).unwrap();
            let before = store.snapshot();
            // External edit.
            let mut edited = sample();
            edited["customThing"] = json!({"keep": "edited"});
            save_atomic(dir.path(), &edited.to_string()).unwrap();
            // Condition-poll with deadline (never sleep-fix).
            let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
            loop {
                let snap = store.snapshot();
                if !Arc::ptr_eq(&snap, &before) {
                    assert_eq!(snap.merged["customThing"], json!({"keep": "edited"}));
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "poll never swapped snapshot"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    }

    #[test]
    fn invalid_json_keeps_last_good() {
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &sample().to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        let before = store.snapshot();
        // Corrupt the file externally; reload must keep last-good.
        std::fs::write(dir.path().join("config.json"), "{not json").unwrap();
        assert!(store.reload().is_err());
        let after = store.snapshot();
        assert!(Arc::ptr_eq(&after, &before));
        assert_eq!(after.merged["version"], json!(1));
        assert!(store.last_error().is_some());
    }

    #[test]
    fn save_is_atomic_with_bak() {
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &sample().to_string()).unwrap();
        // Second save: .tmp must not remain, .bak-<ts> must exist,
        // config.json must always parse (never partial).
        let mut v2 = sample();
        v2["customThing"] = json!({"keep": "v2"});
        save_atomic(dir.path(), &serde_json::to_string_pretty(&v2).unwrap()).unwrap();
        assert!(!dir.path().join("config.json.tmp").exists());
        let bak_exists = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("config.json.bak-")
            });
        assert!(bak_exists, "expected config.json.bak-<ts> backup");
        let parsed: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["customThing"], json!({"keep": "v2"}));
    }

    #[test]
    fn efficiency_knobs_parse_validate_and_roundtrip() {
        let def = build_runtime("{}").unwrap();
        assert_eq!(def.duskrouter.efficiency_margin_points, 10.0);
        assert_eq!(def.duskrouter.efficiency_min_clean_rate, 0.70);
        assert_eq!(def.duskrouter.efficiency_primary_ledger, "list");
        assert!(validate_duskrouter(&def).is_ok());

        let dir = tempfile::tempdir().unwrap();
        let mut doc = sample();
        doc["duskrouter"]["efficiency"] = json!({
            "marginPoints": 5.0, "minCleanRate": 0.80, "pricedShareFloor": 0.90,
            "unknownShareBlock": 0.40, "provisionalMin": 40.0, "suggestMin": 300.0,
            "primaryLedger": "quota"
        });
        save_atomic(dir.path(), &doc.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        let snap = store.snapshot();
        assert_eq!(snap.duskrouter.efficiency_margin_points, 5.0);
        assert_eq!(snap.duskrouter.efficiency_suggest_min, 300.0);
        assert_eq!(snap.duskrouter.efficiency_primary_ledger, "quota");

        for bad in [
            json!({"marginPoints": 99.0}),
            json!({"minCleanRate": 2.0}),
            json!({"primaryLedger": "bogus"}),
            json!({"provisionalMin": 300.0, "suggestMin": 100.0}),
        ] {
            let mut d = sample();
            d["duskrouter"]["efficiency"] = bad.clone();
            let cfg = build_runtime(&d.to_string()).unwrap();
            assert!(validate_duskrouter(&cfg).is_err(), "bad eff must fail: {bad}");
        }
        let _ = store.snapshot().duskrouter.efficiency_margin_points;
    }

    #[test]
    fn load_balance_profile_config_parses_and_validates() {
        // Default is balanced.
        let def = build_runtime("{}").unwrap();
        assert_eq!(def.duskrouter.load_balance_profile, "balanced");
        assert!(validate_duskrouter(&def).is_ok());

        for p in ["balanced", "usage-first", "capacity-first"] {
            let mut doc = sample();
            doc["duskrouter"]["loadBalanceProfile"] = json!(p);
            let cfg = build_runtime(&doc.to_string()).unwrap();
            assert_eq!(cfg.duskrouter.load_balance_profile, p);
            assert!(validate_duskrouter(&cfg).is_ok(), "{p} must validate");
        }

        // Unknown string and non-string both fail naming the field, and
        // never overwrite last-good on reload.
        let dir = tempfile::tempdir().unwrap();
        let mut good = sample();
        good["duskrouter"]["loadBalanceProfile"] = json!("usage-first");
        save_atomic(dir.path(), &good.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();

        for bad_val in [json!("aggressive"), json!(5)] {
            // Also without priceOverrides present (no nesting dependency).
            let minimal = json!({"duskrouter": {"loadBalanceProfile": bad_val}});
            let mcfg = build_runtime(&minimal.to_string()).unwrap();
            assert!(validate_duskrouter(&mcfg).is_err());

            let mut bad = good.clone();
            bad["duskrouter"]["loadBalanceProfile"] = bad_val;
            let cfg = build_runtime(&bad.to_string()).unwrap();
            let err = validate_duskrouter(&cfg).expect_err("bad profile rejected");
            assert!(err.contains("duskrouter.loadBalanceProfile"), "error names field: {err}");
            assert!(save_atomic(dir.path(), &bad.to_string()).is_err());
            assert!(store.save_text(&bad.to_string()).is_err(), "validated write rejects bad profile");
        }
        assert_eq!(store.snapshot().duskrouter.load_balance_profile, "usage-first");
    }

    #[test]
    fn jev_fallback_tier_config_parses_and_validates() {
        // Default is Simple.
        let def = build_runtime("{}").unwrap();
        assert_eq!(def.duskrouter.jev_fallback_tier, "Simple");
        assert!(validate_duskrouter(&def).is_ok());

        for t in ["Simple", "Medium", "Complex", "Maximum"] {
            let mut doc = sample();
            doc["duskrouter"]["jevFallbackTier"] = json!(t);
            let cfg = build_runtime(&doc.to_string()).unwrap();
            assert_eq!(cfg.duskrouter.jev_fallback_tier, t);
            assert!(validate_duskrouter(&cfg).is_ok(), "{t} must validate");
        }

        // Unknown string and non-string both fail naming the field, and
        // never overwrite last-good on save.
        let dir = tempfile::tempdir().unwrap();
        let mut good = sample();
        good["duskrouter"]["jevFallbackTier"] = json!("Complex");
        save_atomic(dir.path(), &good.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();

        for bad_val in [json!("Huge"), json!(5)] {
            let minimal = json!({"duskrouter": {"jevFallbackTier": bad_val}});
            let mcfg = build_runtime(&minimal.to_string()).unwrap();
            assert!(validate_duskrouter(&mcfg).is_err());

            let mut bad = good.clone();
            bad["duskrouter"]["jevFallbackTier"] = bad_val;
            let cfg = build_runtime(&bad.to_string()).unwrap();
            let err = validate_duskrouter(&cfg).expect_err("bad fallback tier rejected");
            assert!(err.contains("duskrouter.jevFallbackTier"), "error names field: {err}");
            assert!(save_atomic(dir.path(), &bad.to_string()).is_err());
            assert!(store.save_text(&bad.to_string()).is_err(), "validated write rejects bad fallback tier");
        }
        assert_eq!(store.snapshot().duskrouter.jev_fallback_tier, "Complex");
    }

    #[test]
    fn seed_router_refs_do_not_block_save_with_partial_connections() {
        // First-run user has configured ONLY litellm (non-empty connections map);
        // seeded named routers also reference opencode-go (built-in), which
        // stays valid/ineligible until configured.
        let mut doc = json!({
            "version": 1,
            "duskrouter": {
                "connections": {
                    "litellm": {"type": "litellm", "baseUrl": "http://192.168.2.11:4000/v1"}
                }
            },
            "auto": {
                "mode": "shadow",
                "tiers": {
                    "SIMPLE": ["litellm/claude-haiku-5-5"],
                    "MEDIUM": ["litellm/claude-sonnet-5-6"],
                    "COMPLEX": ["litellm/claude-sonnet-5-6"],
                    "REASONING": ["litellm/claude-opus-5-6"]
                },
                "routers": default_seed_routers()
            }
        });
        let cfg = build_runtime(&doc.to_string()).unwrap();
        validate_duskrouter(&cfg).expect("built-in seed refs must not block partial-connection save");

        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &doc.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        store.save_text(&doc.to_string()).expect("router save persists seed routers");
        let saved = store.snapshot();
        assert!(saved.merged.pointer("/auto/routers/lead-agent-router").is_some());
        assert_eq!(saved.duskrouter.connections.len(), 1);

        // Arbitrary unknown providers and near-miss lookalikes still hard-fail.
        for bad_provider in ["mystery-provider", "local2", "opencode-zen", "claude-bridge-alt"] {
            let mut bad = doc.clone();
            bad["auto"]["routers"]["lead-agent-router"]["tiers"]["SIMPLE"] =
                json!(["litellm/claude-haiku-5-5", format!("{bad_provider}/model-x")]);
            let bad_cfg = build_runtime(&bad.to_string()).unwrap();
            let err = validate_duskrouter(&bad_cfg).expect_err("unknown provider still rejected");
            assert!(err.contains(bad_provider), "error names provider {bad_provider}: {err}");
            assert!(store.save_text(&bad.to_string()).is_err(), "save_text rejects {bad_provider}");
        }
        // Untouched good config still saves after rejected attempts.
        assert!(store.save_text(&doc.to_string()).is_ok());
        doc["auto"]["routers"] = json!({});
        assert!(validate_duskrouter(&build_runtime(&doc.to_string()).unwrap()).is_ok());
    }

    #[test]
    fn jev_provider_openrouter_defaults_and_validation() {
        // Default: shim (local TorchCast), unchanged legacy behavior.
        let def = build_runtime("{}").unwrap();
        assert_eq!(def.duskrouter.jev_provider, "shim");
        assert_eq!(def.duskrouter.jev_url, "http://192.168.2.11:8013/v1/systemone");
        assert_eq!(def.duskrouter.jev_model, "torchcast-decision-4b-v1.3");
        assert_eq!(def.duskrouter.jev_max_in_flight, 4, "default judge concurrency");
        assert!(validate_duskrouter(&def).is_ok());

        // jevProvider=openrouter with no explicit url/model: OpenRouter
        // base + pinned canonical pplx-decider slug.
        let doc = json!({"duskrouter": {"jevProvider": "openrouter"}});
        let cfg = build_runtime(&doc.to_string()).unwrap();
        assert_eq!(cfg.duskrouter.jev_provider, "openrouter");
        assert_eq!(cfg.duskrouter.jev_url, "https://openrouter.ai/api/v1");
        assert_eq!(
            cfg.duskrouter.jev_model,
            "perplexity/pplx-decider-v1.3-20261112"
        );
        assert!(validate_duskrouter(&cfg).is_ok());
        // Effective endpoint is the Decisions path on that base.
        assert_eq!(
            cfg.duskrouter.jev_endpoint_url(),
            "https://openrouter.ai/api/v1/decisions"
        );

        // Explicit url/model win over OpenRouter defaults.
        let doc = json!({"duskrouter": {
            "jevProvider": "openrouter",
            "jevUrl": "https://openrouter.ai/api/v1/decisions",
            "jevModel": "typesafe/jev-1.16-20261216"
        }});
        let cfg = build_runtime(&doc.to_string()).unwrap();
        assert_eq!(cfg.duskrouter.jev_url, "https://openrouter.ai/api/v1/decisions");
        assert_eq!(cfg.duskrouter.jev_model, "typesafe/jev-1.16-20261216");
        assert_eq!(
            cfg.duskrouter.jev_endpoint_url(),
            "https://openrouter.ai/api/v1/decisions"
        );

        // Unknown / non-string provider rejected, naming the field,
        // and save_text keeps last-good.
        for bad in [json!("perplexity"), json!(5)] {
            let doc = json!({"duskrouter": {"jevProvider": bad}});
            let cfg = build_runtime(&doc.to_string()).unwrap();
            let err = validate_duskrouter(&cfg).expect_err("bad jevProvider rejected");
            assert!(err.contains("duskrouter.jevProvider"), "error names field: {err}");
        }
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &json!({"duskrouter": {"jevProvider": "shim"}}).to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        assert!(store
            .save_text(&json!({"duskrouter": {"jevProvider": "bogus"}}).to_string())
            .is_err());
        assert_eq!(store.snapshot().duskrouter.jev_provider, "shim");
    }

    #[test]
    fn jev_provider_custom_label_and_validation() {
        // Generic custom judge: jevUrl is the full endpoint verbatim,
        // jevName is a display label, jevKey optional (stored in
        // secrets via api.rs jev_api_key_for, never trusted from config
        // text here beyond presence).
        let doc = json!({"duskrouter": {
            "jevProvider": "custom",
            "jevName": "lab-judge",
            "jevUrl": "http://192.168.2.11:9000/v1/systemone",
            "jevModel": "my-decider-1"
        }});
        let cfg = build_runtime(&doc.to_string()).unwrap();
        assert_eq!(cfg.duskrouter.jev_provider, "custom");
        assert_eq!(cfg.duskrouter.jev_name, "lab-judge");
        assert_eq!(cfg.duskrouter.jev_url, "http://192.168.2.11:9000/v1/systemone");
        assert_eq!(cfg.duskrouter.jev_model, "my-decider-1");
        assert_eq!(
            cfg.duskrouter.jev_endpoint_url(),
            "http://192.168.2.11:9000/v1/systemone",
            "custom jevUrl is the endpoint verbatim"
        );
        assert_eq!(
            cfg.duskrouter.jev_provider_kind(),
            crate::jev::JevProvider::Custom
        );
        assert!(validate_duskrouter(&cfg).is_ok());

        // Custom with no label: name defaults empty (GUI shows model host).
        let doc2 = json!({"duskrouter": {"jevProvider": "custom"}});
        let cfg2 = build_runtime(&doc2.to_string()).unwrap();
        assert_eq!(cfg2.duskrouter.jev_name, "");
        assert!(validate_duskrouter(&cfg2).is_ok());

        // Non-string label rejected, naming the field. Over-long label too.
        let bad = json!({"duskrouter": {"jevProvider": "custom", "jevName": 5}});
        let err = validate_duskrouter(&build_runtime(&bad.to_string()).unwrap())
            .expect_err("non-string jevName rejected");
        assert!(err.contains("duskrouter.jevName"), "error names field: {err}");
        let long = json!({"duskrouter": {"jevProvider": "custom", "jevName": "x".repeat(101)}});
        let err = validate_duskrouter(&build_runtime(&long.to_string()).unwrap())
            .expect_err("over-long jevName rejected");
        assert!(err.contains("duskrouter.jevName"), "error names field: {err}");
    }

    // FIX-D1: PUT /api/config (validate_duskrouter) and on-disk polls
    // (reload → load_dir) reject metadata/link-local baseUrls naming
    // the field; LAN LiteLLM/JEV literals pass.
    #[test]
    fn ssrf_gate_rejects_metadata_base_url_on_write_and_reload() {
        // Bad connection baseUrl rejected, naming the field path.
        let bad_conn = json!({"duskrouter": {"connections": {
            "evil": {"type": "openai-compat", "baseUrl": "http://169.254.169.254/latest"},
        }}});
        let err = validate_duskrouter(&build_runtime(&bad_conn.to_string()).unwrap())
            .expect_err("metadata baseUrl rejected on write");
        assert!(err.contains("duskrouter.connections.evil.baseUrl"), "names field: {err}");

        // Bad jevUrl rejected, naming duskrouter.jevUrl.
        let bad_jev = json!({"duskrouter": {"jevUrl": "http://100.100.100.200/v1/systemone"}});
        let err = validate_duskrouter(&build_runtime(&bad_jev.to_string()).unwrap())
            .expect_err("metadata jevUrl rejected on write");
        assert!(err.contains("duskrouter.jevUrl"), "names field: {err}");

        // Good LAN literals pass (LiteLLM + JEV on 192.168.2.11).
        let good = json!({"duskrouter": {
            "connections": {"litellm": {"type": "litellm", "baseUrl": "http://192.168.2.11:4000/v1"}},
            "jevUrl": "http://192.168.2.11:8013/v1/systemone",
        }});
        assert!(validate_duskrouter(&build_runtime(&good.to_string()).unwrap()).is_ok());

        // On-disk poll path: reload of a metadata config keeps last-good.
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &good.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("config.json"), bad_conn.to_string()).unwrap();
        assert!(store.reload().is_err(), "polled metadata config rejected");
        let after = store.snapshot();
        assert_eq!(
            after.duskrouter.connections.get("litellm")
                .and_then(|c| c.get("baseUrl")).and_then(|v| v.as_str()),
            Some("http://192.168.2.11:4000/v1"),
            "last-good survives rejected poll"
        );
    }

    #[test]
    fn public_jev_url_rejected_at_write_first_load_and_reload_unless_remote_allowed() {
        // Public judge URL + allowRemoteJev=false: rejected at write,
        // naming duskrouter.jevUrl (was: connection-grade check passed).
        let public = json!({"duskrouter": {
            "jevUrl": "https://jev.example.com/v1/systemone",
            "allowRemoteJev": false,
        }});
        let err = validate_duskrouter(&build_runtime(&public.to_string()).unwrap())
            .expect_err("public jevUrl rejected without allowRemoteJev");
        assert!(err.contains("duskrouter.jevUrl"), "names field: {err}");

        // Same URL passes once remote judges are explicitly allowed.
        let allowed = json!({"duskrouter": {
            "jevUrl": "https://jev.example.com/v1/systemone",
            "allowRemoteJev": true,
        }});
        assert!(validate_duskrouter(&build_runtime(&allowed.to_string()).unwrap()).is_ok(),
            "public jevUrl passes with allowRemoteJev=true");

        // OpenRouter provider keeps its public-host waiver.
        let or_doc = json!({"duskrouter": {
            "jevProvider": "openrouter",
            "jevUrl": "https://openrouter.ai/api/v1",
            "allowRemoteJev": false,
        }});
        assert!(validate_duskrouter(&build_runtime(&or_doc.to_string()).unwrap()).is_ok(),
            "OpenRouter public host waived");

        // Write path: save_text refuses the public URL and keeps last-good.
        let dir = tempfile::tempdir().unwrap();
        save_atomic(dir.path(), &allowed.to_string()).unwrap();
        let store = ConfigStore::open(dir.path()).unwrap();
        assert!(store.save_text(&public.to_string()).is_err(), "save_text refuses public jevUrl");
        assert_eq!(store.snapshot().duskrouter.allow_remote_jev, true);

        // Reload path: a polled public-URL config keeps last-good.
        std::fs::write(dir.path().join("config.json"), public.to_string()).unwrap();
        assert!(store.reload().is_err(), "reload refuses public jevUrl");
        assert_eq!(store.snapshot().duskrouter.jev_url, "https://jev.example.com/v1/systemone");
    }

    #[test]
    fn access_keys_validated_when_present_skipped_when_absent() {
        // Absent = LAN mode: skip.
        assert!(validate_duskrouter(&build_runtime("{}").unwrap()).is_ok());
        // Valid pair passes (bare hostname and https URL both ok).
        for team in ["team.example", "https://team.example"] {
            let doc = json!({"duskrouter": {"accessTeamDomain": team, "accessAud": "test-app-aud"}});
            assert!(validate_duskrouter(&build_runtime(&doc.to_string()).unwrap()).is_ok(),
                "valid team {team} must validate");
        }
        // Empty / wrong-scheme team rejected, naming the field.
        for bad in ["", "  ", "http://team.example", "https://team.example/path"] {
            let doc = json!({"duskrouter": {"accessTeamDomain": bad}});
            let err = validate_duskrouter(&build_runtime(&doc.to_string()).unwrap())
                .expect_err("bad accessTeamDomain rejected");
            assert!(err.contains("duskrouter.accessTeamDomain"), "names field: {err}");
        }
        // Non-string team rejected.
        let doc = json!({"duskrouter": {"accessTeamDomain": 42}});
        let err = validate_duskrouter(&build_runtime(&doc.to_string()).unwrap())
            .expect_err("non-string accessTeamDomain rejected");
        assert!(err.contains("duskrouter.accessTeamDomain"), "names field: {err}");
        // Empty / non-string AUD rejected; any non-empty token passes.
        for bad in [
            json!({"duskrouter": {"accessAud": ""}}),
            json!({"duskrouter": {"accessAud": "  "}}),
            json!({"duskrouter": {"accessAud": 42}}),
        ] {
            let err = validate_duskrouter(&build_runtime(&bad.to_string()).unwrap())
                .expect_err("bad accessAud rejected");
            assert!(err.contains("duskrouter.accessAud"), "names field: {err}");
        }
        let doc = json!({"duskrouter": {"accessAud": "550e8400-e29b-41d4-a716-446655440000"}});
        assert!(validate_duskrouter(&build_runtime(&doc.to_string()).unwrap()).is_ok());
    }

    #[test]
    fn seed_routers_ladders_are_valid_distinct_and_reasoning_max() {
        let routers = default_seed_routers();
        for router in ["lead-agent-router", "sub-agent-router"] {
            let mut ladders: Vec<Vec<String>> = Vec::new();
            for tier in TIER_NAMES {
                let ladder_val = &routers[router]["tiers"][tier];
                let refs: Vec<&str> = ladder_val
                    .as_array()
                    .unwrap_or_else(|| panic!("{router}.{tier} must be an array"))
                    .iter()
                    .map(|v| v.as_str().expect("seed ref must be a string"))
                    .collect();
                assert!(!refs.is_empty(), "{router}.{tier} must be non-empty");
                assert!(refs.len() <= 7, "{router}.{tier} has {} refs, max 7", refs.len());
                for r in &refs {
                    let parsed = autorouter_core_impl::parse_ref(r)
                        .unwrap_or_else(|e| panic!("{router}.{tier} ref {r:?} must parse: {e}"));
                    // Built-in seed providers from the user-specified
                    // ladders; parse must succeed and provider non-empty.
                    assert!(
                        matches!(
                            parsed.provider.as_str(),
                            "local"
                                | "claude-bridge"
                                | "claude-headless"
                                | "litellm"
                                | "opencode-go"
                                | "opencode"
                        ),
                        "{router}.{tier} ref {r:?} provider must be a built-in seed provider"
                    );
                    if tier == "REASONING" {
                        assert_eq!(
                            parsed.variant.as_deref(),
                            Some("max"),
                            "{router}.REASONING ref {r:?} must carry #max variant, got {:?}",
                            parsed.variant
                        );
                    }
                }
                ladders.push(refs.iter().map(|s| s.to_string()).collect());
            }
            for i in 0..ladders.len() {
                for j in (i + 1)..ladders.len() {
                    assert_ne!(
                        ladders[i], ladders[j],
                        "{router} tiers {} and {} must be pairwise distinct",
                        TIER_NAMES[i], TIER_NAMES[j]
                    );
                }
            }
        }
        // Exact user-specified ladders (REASONING = user-facing "Maximum").
        let expected: [(&str, &str, &[&str]); 8] = [
            (
                "lead-agent-router",
                "SIMPLE",
                &[
                    "local/swift-qwen4-35b#xhigh",
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "opencode-go/glm-5.3-flash#high",
                    "claude-bridge/claude-haiku-5-5#xhigh",
                ],
            ),
            (
                "lead-agent-router",
                "MEDIUM",
                &[
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "claude-headless/claude-sonnet-5-6#high",
                    "opencode-go/kimi-k3.2-flash#high",
                ],
            ),
            (
                "lead-agent-router",
                "COMPLEX",
                &[
                    "claude-headless/claude-sonnet-5-6#xhigh",
                    "claude-bridge/claude-opus-5-6#medium",
                    "opencode-go/kimi-k3.2-flash#max",
                ],
            ),
            (
                "lead-agent-router",
                "REASONING",
                &[
                    "claude-bridge/claude-opus-5-6#max",
                    "opencode-go/kimi-k3.2-flash#max",
                    "opencode-go/minimax-m4#max",
                ],
            ),
            (
                "sub-agent-router",
                "SIMPLE",
                &[
                    "opencode/muse-ember-1.1-free#xhigh",
                    "opencode/deepseek-v4.1-flash-free#max",
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/hy4-flash#high",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "claude-headless/claude-haiku-5-5#high",
                ],
            ),
            (
                "sub-agent-router",
                "MEDIUM",
                &[
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/deepseek-v4.1-flash#max",
                    "opencode-go/hy4-flash#high",
                    "claude-headless/claude-haiku-5-5#high",
                ],
            ),
            (
                "sub-agent-router",
                "COMPLEX",
                &[
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/kimi-k3.2-flash#max",
                    "claude-headless/claude-sonnet-5-6#high",
                ],
            ),
            (
                "sub-agent-router",
                "REASONING",
                &[
                    "opencode-go/muse-ember-1.1#max",
                    "opencode-go/kimi-k3.2-flash#max",
                    "claude-headless/claude-opus-5-6#max",
                ],
            ),
        ];
        for (router, tier, want) in expected {
            let got: Vec<&str> = routers[router]["tiers"][tier]
                .as_array()
                .unwrap_or_else(|| panic!("{router}.{tier} must be an array"))
                .iter()
                .map(|v| v.as_str().expect("seed ref must be a string"))
                .collect();
            assert_eq!(got, want, "{router}.{tier} exact seed ladder");
        }
    }
}
