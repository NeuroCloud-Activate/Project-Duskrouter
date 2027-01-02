//! Plan Task 16: CoreAdapter - typed run_step, share fields, cost hydration, alignment.
//!
//! The adapter is the only bridge between the HTTP engine (proxy/upstream)
//! and the copied brain (`autorouter_core_impl::machine::run_step`). It
//! * builds the brain event JSON for every trigger (prompt, tool_result,
//! model_error, model_selected, turn_settled) through one shared builder,
//! * hydrates winning-tier `ModelRef.cost_per_1k` from the price book before
//!   calling `run_step` (powered by `machine` `cfg.tiers` so `est_cost` /
//!   `baseline_cost` are priced, and `costPer1k` rides the emitted `ref`),
//! * attaches the five share fields (`shareTierGroups`, `shareWeights`,
//!   `shareFreeRefs`, `shareCounters`, `shareServed`) mirroring
//!   `index.ts:2154-2207` exactly, and
//! * aligns `pending_switch` before confirming an engine-served `on_commit`
//!   ref so a substituted pick still commits the pin (T14) instead of
//!   clearing `on_auto` (core `model_selected` mismatch rule).
//!
//! Spec §7.6 pins the struct shape to two public fields so callers may
//! still write a struct literal; shared runtime state (allowance meters,
//! price source, cooldown floors, group serve counters) therefore lives
//! behind `share` (`Arc<ShareTracker>`, interior `Mutex`). `jev_noul` is
//! `Arc<Mutex<HashMap<String, f64>>>` because `dashmap` is not a dependency
//! (the mandated deviation); keys are `noul_key(tier_ctx)` so the prompt
//! event reads struggle `noul` by tier-state hash per §7.6.
//!
//! `RequestAnalysis` / `Purpose` / `ToolResultSig` live here (spec §7.3)
//! until Task 18 exports them from `pipeline.rs`; they are the single
//! definitions the engine should reuse (`pub use` from pipeline is a
//! one-line follow-up). `force_fresh` is the §7.4 repick signal Task 18
//! derives from `Purpose::PostCompaction` unseen checkpoint / needs_repick
//! and passes in on the analysis (or via `step_for`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use autorouter_core_impl::allowance;
use autorouter_core_impl::cache::{canon_ref, norm_ref_str};
use autorouter_core_impl::canon_variant;
use autorouter_core_impl::config::{
    normalize_config_json, parse_ref_value, ttl_for, Config, Mode, RouterCfg, DEFAULT_ROUTER_KEY,
};
use autorouter_core_impl::machine::{self, Action, PendingSwitch, Row, State};
use autorouter_core_impl::decide::Mechanical;
use autorouter_core_impl::ModelRef;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::catalog::CatalogService;
use crate::jev::{build_tier_state, JevSource, Tier, TierContext, TierVerdict};
use crate::pipeline::{canonical_tier_name, tier_of_ref_preferred, SessionContext};
use crate::pricing::PriceBook;

/// A single new tool result feeding one `tool_result` brain event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolResultSig {
    pub call_id: String,
    pub tool: String,
    pub args_json: String,
    pub signature: String,
    pub failed: bool,
    /// Expected (TDD-red / grep no-match) failure per pipeline
    /// classifier — core must not count it toward struggle.
    pub expected_failure: bool,
    /// Real error kind when derivable from result text; `None` = omit
    /// `errorKind` entirely (never forward a generic "failed"/"kind").
    pub error_kind: Option<String>,
}

/// Routing purpose of one request (`classify_purpose`, Task 18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Purpose {
    Title,
    Compaction,
    PostCompaction,
    ToolLoop,
    #[default]
    Primary,
}

/// Per-request analysis feeding `CoreAdapter::step` (spec §7.3).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RequestAnalysis {
    pub purpose: Purpose,
    pub tier_ctx: TierContext,
    pub evidence: String,
    pub estimated_input_tokens: u64,
    pub tools: Option<Value>,
    pub stream: bool,
    pub max_tokens: Option<u64>,
    pub checkpoint_hash: Option<String>,
    pub new_tool_results: Vec<ToolResultSig>,
    /// §7.4 `force_fresh`: clear `last_ref/switched_at/last_used_at`
    /// before the prompt `run_step` (core has no repick flag, so a fresh
    /// ask ignores the warm pin and is `ttl_cold`). Task 18 sets this on
    /// unseen post-compaction checkpoint / `needs_repick` only; a repeated
    /// checkpoint keeps the pin and rules.
    pub force_fresh: bool,
    /// Slice 1 (§5.3/B2): pending-turn accumulators threaded to settle.
    /// `None`/empty in literal constructions = nothing classified yet.
    pub tool_fail_count: u64,
    pub tool_fail_expected_count: u64,
    pub last_test_outcome: String,
    /// Slice 2 (FR3-G5): coarse task type from tool names at analyze
    /// time (priority edit > test > explore > explain). Stored as a
    /// rollup scalar; empty/`explain` when no tool signal.
    pub task_type: String,
    /// I2: estimated tokens carried by images in the ask message
    /// alone (ask-image count x per-image estimate). The judge 8k
    /// screen totals `tier_ctx.ask` chars/4 + this, never the
    /// whole-body/session estimate. 0 for literal constructions.
    pub ask_image_tokens: u64,
}

/// Step-priced cost-per-1k seam over the landed `PriceBook`.
/// Returns the brain `cost_per_1k` input rate for `conn/model` at
/// `ctx_tokens` (step-selected, `/1000` once), `None` when unpriced.
pub trait CostPer1k: Send + Sync {
    fn cost_per_1k(&self, conn: &str, model: &str, ctx_tokens: u64) -> Option<f64>;
}

impl CostPer1k for PriceBook {
    fn cost_per_1k(&self, conn: &str, model: &str, ctx_tokens: u64) -> Option<f64> {
        PriceBook::core_cost_per_1k(self, conn, model, ctx_tokens)
    }
}

impl CostPer1k for Arc<PriceBook> {
    fn cost_per_1k(&self, conn: &str, model: &str, ctx_tokens: u64) -> Option<f64> {
        (**self).cost_per_1k(conn, model, ctx_tokens)
    }
}

/// Extra commit alignment/estimate inputs for `on_commit` (§7.10
/// "kind/`est` overwrite"). `None` on every field keeps pure brain state:
/// existing row / kind / cause win and priced estimates are computed from
/// the hydrated book.
#[derive(Debug, Clone, Default)]
pub struct CommitMeta {
    pub kind: Option<String>,
    pub db_cause: Option<String>,
    pub est_cost_usd: Option<f64>,
    pub baseline_cost_usd: Option<f64>,
    /// Tier the serve was picked from (judged/brain tier). Threads
    /// the actual ladder through alignment so a model heading
    /// several ladders pins under the judged tier, not SIMPLE.
    pub tier: Option<String>,
}

/// §30 catalog eligibility for one config ref. A catalog row for
/// `(conn, model)` whose caps carry `eligible=false` or no usable `api`
/// makes the ref ineligible; refs with no catalog row stay allowed
/// (config/defaults remain authoritative until the catalog knows them).
fn catalog_ref_eligible(catalog: &CatalogService, m: &ModelRef) -> bool {
    catalog_eligible_cached(catalog, &m.provider, &m.model)
}

/// True when the catalog has a row for `(conn, model)` that passes
/// the direct-pick predicates. Unlike eligibility above (a missing
/// row stays allowed), sibling expansion invents a ladder ref, so
/// it requires the row itself: unknown-api / assumed / opencode-only
/// rows never become candidates.
fn catalog_has_usable_row(catalog: &CatalogService, conn: &str, model: &str) -> bool {
    catalog
        .catalog_page(model, Some(conn), 50)
        .iter()
        .any(|r| r.model == model && crate::catalog::direct_row_ok(r))
}

/// PERF: short-TTL eligibility memo. Every `catalog_page` read
/// serializes on the store's single read-conn mutex; `step` asks
/// per ref (filter + share groups), so 32 concurrent turns queue
/// behind hundreds of SQLite reads (measured 3-16 ms in the
/// filter alone at 32-way). Eligibility only changes on catalog
/// refresh, so a 2 s memo keyed by catalog identity collapses
/// steady-state reads to memory hits; the failover walk still
/// guards a just-refreshed ref. shortcut: 2 s staleness ceiling,
/// upgrade when CatalogService grows a generation counter.
fn catalog_eligible_cached(catalog: &CatalogService, conn: &str, model: &str) -> bool {
    let book = catalog.price_book();
    let key = (
        catalog as *const CatalogService as usize,
        Arc::as_ptr(&book) as usize,
        conn.to_string(),
        model.to_string(),
    );
    let now = std::time::Instant::now();
    {
        let g = lock(eligibility_memo());
        if let Some((v, at)) = g.get(&key) {
            if at.elapsed() < std::time::Duration::from_secs(2) {
                return *v;
            }
        }
    }
    let rows = catalog.catalog_page(model, Some(conn), 50);
    let eligible = catalog_eligible_from_rows(&rows, conn, model);
    let mut memo = lock(eligibility_memo());
    // Every price-book reload makes new keys; drop expired ones so it stays small.
    memo.retain(|_, (_, at)| at.elapsed() < std::time::Duration::from_secs(2));
    memo.insert(key, (eligible, now));
    eligible
}

static ELIGIBILITY_MEMO: std::sync::OnceLock<
    Mutex<HashMap<(usize, usize, String, String), (bool, std::time::Instant)>>,
> = std::sync::OnceLock::new();

fn eligibility_memo() -> &'static Mutex<
    HashMap<(usize, usize, String, String), (bool, std::time::Instant)>,
> {
    ELIGIBILITY_MEMO.get_or_init(|| Mutex::new(HashMap::new()))
}

fn catalog_eligible_from_rows(
    rows: &[crate::store::CatalogRow],
    conn: &str,
    model: &str,
) -> bool {
    let Some(row) = rows.iter().find(|r| r.conn == conn && r.model == model) else {
        return true;
    };
    let caps: Value = row
        .caps_extra_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    if caps.get("eligible").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    if crate::catalog::zen_row_restricted(&caps) {
        return false;
    }
    // tierfix: a present catalog row with no ineligibility signal
    // (NULL/absent caps, or caps without `api`) stays eligible, matching
    // the no-row case and the failover walk gate. Live refreshes write
    // NULL caps for every model, so requiring `api` here emptied every
    // brain ladder and a judged verdict produced no pick.
    true
}

/// PERF: batched eligibility for a whole config. The per-ref path
/// above runs one SQLite `catalog_page` (single read-conn mutex)
/// per ladder ref per request; at 32-way concurrency that queue
/// measured 16-41 ms inside the pre-upstream window. One page read
/// per distinct (provider, model) pair per call (tiers repeat refs
/// across routers/tiers, so distinct pairs are far fewer than ref
/// occurrences), evaluated in memory. Each pair still delegates to
/// the shared 2 s eligibility memo (`catalog_eligible_cached`), so
/// results can be up to 2 s stale across requests — the batching
/// only collapses duplicate pairs within one call.
fn catalog_eligibility_map(
    catalog: &CatalogService,
    refs: impl Iterator<Item = ModelRef>,
) -> HashMap<(String, String), bool> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for m in refs {
        let key = (m.provider, m.model);
        if !pairs.contains(&key) {
            pairs.push(key);
        }
    }
    let mut out = HashMap::new();
    for (provider, model) in &pairs {
        out.insert(
            (provider.clone(), model.clone()),
            catalog_eligible_cached(catalog, provider, model),
        );
    }
    out
}

/// Drop catalog-ineligible refs from every tier ladder and share group in
/// `cfg` (in place). Returns true when anything was removed.
fn filter_catalog_ineligible(catalog: &CatalogService, cfg: &mut Config) -> bool {
    // PERF: one batched eligibility map for the whole config
    // (one catalog_page per distinct provider) instead of one
    // SQLite read per ref. See `catalog_eligibility_map`.
    let all_refs = cfg
        .default_router
        .tiers
        .iter()
        .flatten()
        .chain(
            cfg.default_router
                .share_groups
                .iter()
                .flatten()
                .flatten(),
        )
        .chain(cfg.routers.values().flat_map(|r| r.tiers.iter().flatten()))
        .chain(
            cfg.routers
                .values()
                .flat_map(|r| r.share_groups.iter().flatten().flatten()),
        )
        .cloned();
    let eligible = catalog_eligibility_map(catalog, all_refs);
    let keep = |m: &ModelRef| {
        eligible
            .get(&(m.provider.clone(), m.model.clone()))
            .copied()
            .unwrap_or(true)
    };
    fn prune_tiers(
        tiers: &mut [Vec<ModelRef>],
        keep: &dyn Fn(&ModelRef) -> bool,
    ) -> bool {
        let mut changed = false;
        for ladder in tiers.iter_mut() {
            let before = ladder.len();
            ladder.retain(|m| keep(m));
            changed |= ladder.len() != before;
        }
        changed
    }
    fn prune_groups(
        groups: &mut [Vec<Vec<ModelRef>>],
        keep: &dyn Fn(&ModelRef) -> bool,
    ) -> bool {
        let mut changed = false;
        for group in groups.iter_mut().flatten() {
            let before = group.len();
            group.retain(|m| keep(m));
            changed |= group.len() != before;
        }
        changed
    }
    let mut changed = prune_tiers(&mut cfg.default_router.tiers, &keep);
    changed |= prune_groups(&mut cfg.default_router.share_groups, &keep);
    for r in cfg.routers.values_mut() {
        changed |= prune_tiers(&mut r.tiers, &keep);
        changed |= prune_groups(&mut r.share_groups, &keep);
    }
    changed
}

/// Drop free Go/Zen refs from every tier ladder and share group
/// (in place) for requests carrying no session identity: the brain
/// must never pick a free model a bare device cannot serve (mirror
/// of `pipeline::ConfigCandidateProvider`'s candidate filter; the
/// adapter has no merged config, so Go-ness is the published Go ids
/// plus the `opencode-go`/`opencode-zen`/`opencode` id shapes).
/// Returns true when anything was removed.
fn filter_free_go_zen_without_session(go_ids: &[String], cfg: &mut Config) -> bool {
    let keep = |m: &ModelRef| {
        !(m.model.to_ascii_lowercase().contains("free")
            && (go_ids.iter().any(|id| id == &m.provider)
                || m.provider == "opencode"
                || m.provider.starts_with("opencode-go")
                || m.provider.starts_with("opencode-zen")))
    };
    fn prune_tiers(tiers: &mut [Vec<ModelRef>], keep: &dyn Fn(&ModelRef) -> bool) -> bool {
        let mut changed = false;
        for ladder in tiers.iter_mut() {
            let before = ladder.len();
            ladder.retain(|m| keep(m));
            changed |= ladder.len() != before;
        }
        changed
    }
    fn prune_groups(groups: &mut [Vec<Vec<ModelRef>>], keep: &dyn Fn(&ModelRef) -> bool) -> bool {
        let mut changed = false;
        for group in groups.iter_mut().flatten() {
            let before = group.len();
            group.retain(|m| keep(m));
            changed |= group.len() != before;
        }
        changed
    }
    let mut changed = prune_tiers(&mut cfg.default_router.tiers, &keep);
    changed |= prune_groups(&mut cfg.default_router.share_groups, &keep);
    for r in cfg.routers.values_mut() {
        changed |= prune_tiers(&mut r.tiers, &keep);
        changed |= prune_groups(&mut r.share_groups, &keep);
    }
    changed
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `ShareTracker` interior: allowance inputs, price source + memo,
/// cooldown floors, and grouped serve accounting. All fields sit behind
/// one short-held `Mutex` (mirrors `index.ts` single in-memory state),
/// never a global lock on the request path.
#[derive(Default)]
struct ShareInner {
    allowance: Option<Value>,
    go_limits: Option<Value>,
    go_split: bool,
    /// W2 defect 2: configured per-connection sibling weights (from
    /// `connections::sibling_share_weights`); missing = equal 1.0.
    sibling_weights: BTreeMap<String, f64>,
    /// Go-split state shared with the proxy walk expansion: enabled
    /// flag + the Go connection ids (config order) whose catalogs
    /// may serve sibling refs. Set by `sync_go_share` alongside the
    /// allowance snapshot.
    go_split_enabled: bool,
    go_ids: Vec<String>,
    catalog: Option<Arc<CatalogService>>,
    eligible_by_group: HashMap<String, String>,
    served_by_group: HashMap<String, HashMap<String, f64>>,
    prices: Option<Arc<dyn CostPer1k>>,
    /// Full price book for cold predicted costs (S3). Set alongside
    /// `prices` by `set_price_book`; hydration keeps using the
    /// `CostPer1k` seam. `None` = cold candidates price from the
    /// catalog book only (engine wiring stamps both). Shared by
    /// `Arc` (D2): readers clone the pointer, never the book.
    price_book_full: Option<Arc<PriceBook>>,
    price_epoch: u64,
    price_cache: Option<(String, Arc<Config>)>,
    cooldown_floors: BTreeMap<String, u64>,
    /// Issue 12: active local-model lanes keyed by `provider/model`
    /// (a permit is held until the committed body/stream ends).
    active_lanes: BTreeMap<String, usize>,
    /// Slice 5 (§5.9/§8): turn-scoped trial counter — keyed by
    /// `(router, sha256(turn-identity))`, incremented only on the
    /// first request-step of a turn (`trial_turn_seen`), so a
    /// multi-request turn draws once (never per request). Finding 4:
    /// the turn identity is `(session, turn_index)` when the engine
    /// stamps one — ask-hash keying deduped repeated identical asks
    /// ("ok") into one draw. Seen keys are pruned on successful settle
    /// (`prune_trial_turn`) so the set stays bounded.
    trial_counter: BTreeMap<String, u64>,
    trial_turn_seen: std::collections::HashSet<String>,
    /// §5.9 item 3: failover send budget (`duskrouter.maxFailoverAttempts`,
    /// default 4) published by the engine per request, keyed by router
    /// (finding 2: one global slot let concurrent routers overwrite a
    /// budget-1 stamp with budget-3); a budget of 1 leaves no fallback
    /// for a failed trial, so trials never draw then. Missing key =
    /// unstamped (tests/direct adapter use): trials allowed. The
    /// engine stamps the clamped 1..=7 budget per request.
    failover_max_attempts: BTreeMap<String, u32>,
    /// Tier-wide ranking stats cache (S3): rollup aggregates read at
    /// the meter cadence (~1/min), never per request. `None` until
    /// the engine wires a store via `set_ranking_store`; a stale
    /// snapshot is reused rather than re-reading the DB hot path.
    ranking_store: Option<Arc<crate::store::Store>>,
    ranking_stats: Option<(std::time::Instant, Vec<crate::store::SuggestionRow>)>,
    /// Engine-stamped observed stats (tests / a future poller may
    /// publish rows directly; when present these win over the store
    /// read and are freshness-bound by the same cadence check on
    /// their stamp time is skipped — stamped rows are trusted until
    /// replaced).
    ranking_stats_stamped: Option<Vec<crate::store::SuggestionRow>>,
    /// B1: measured per-(provider, model) token mixes (analytics
    /// TokenMix logic), cached on the same 60 s cadence as
    /// `ranking_stats` (never a per-request table read).
    token_mix_cache: Option<(std::time::Instant, std::collections::HashMap<(String, String), crate::analytics::TokenMix>)>,
    /// B1: stamped mixes win over the store read (tests).
    token_mix_stamped: Option<std::collections::HashMap<(String, String), crate::analytics::TokenMix>>,
}

/// Group serve bookkeeping + share/price/cooldown inputs for one adapter.
/// Clone is via `Arc`; all setters are `&self` so the engine can rewire
/// meters / price generation without rebuilding brain state.
#[derive(Default)]
pub struct ShareTracker {
    inner: Mutex<ShareInner>,
}

impl ShareTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install configured sibling weights for non-Go load-share (W2):
    /// map `provider -> weight` from `connections::sibling_share_weights`.
    pub fn set_sibling_weights(&self, weights: BTreeMap<String, f64>) {
        lock(&self.inner).sibling_weights = weights;
    }

    /// Install the allowance snapshot document
    /// (`{usage: {provider: entry}, providers: {provider: {...}}}`).
    /// `Value::Null` clears meters (every weight then omits, shares
    /// fall back to first-available order).
    pub fn set_allowance_snapshot(&self, doc: Value) {
        let mut g = lock(&self.inner);
        g.allowance = if doc.is_null() { None } else { Some(doc) };
    }

    /// Install the Go limits cache (`{models: {id: {go, go-plus, ...}}}`),
    /// consumed by `allowance::ref_weight_for` per-model factors.
    pub fn set_go_limits(&self, limits: Option<Value>) {
        lock(&self.inner).go_limits = limits;
    }

    /// Wire the rollup store for tier-wide ranking stats. Reads are
    /// cached ~60 s (meter cadence) inside `ranking_rows_cached`;
    /// never one SQLite pass per request.
    pub fn set_ranking_store(&self, store: Arc<crate::store::Store>) {
        let mut g = lock(&self.inner);
        g.ranking_store = Some(store);
        g.ranking_stats = None;
    }

    /// Publish observed stats rows directly (poller/tests). Wins over
    /// the store read until replaced; `None` clears the stamp.
    pub fn set_ranking_stats(&self, rows: Option<Vec<crate::store::SuggestionRow>>) {
        lock(&self.inner).ranking_stats_stamped = rows;
    }

    /// Direct grouped serve credit/reads (review CRIT-4): keyed by
    /// bare group key so sessionless direct calls deficit-balance
    /// by the same counters routers use for share groups.
    pub fn direct_group_served(&self, key: &str, provider: &str) -> f64 {
        lock(&self.inner).served_by_group.get(&format!("direct:{key}")).and_then(|m| m.get(provider)).copied().unwrap_or(0.0)
    }
    pub fn direct_group_counter(&self, key: &str) -> f64 {
        lock(&self.inner).served_by_group.get(&format!("direct:{key}")).map(|m| m.values().sum()).unwrap_or(0.0)
    }
    pub fn credit_direct_group_serve(&self, key: &str, provider: &str) {
        let mut g = lock(&self.inner);
        let slot = g.served_by_group.entry(format!("direct:{key}")).or_default().entry(provider.to_string()).or_insert(0.0);
        *slot += 1.0;
    }

    /// Go-split switch: only when on do bare `"provider"` share weight
    /// keys ride the event (§7.6). Defaults off; Task 19 wires
    /// `config_store::effective_share_go_accounts` here.
    pub fn set_go_split(&self, enabled: bool) {
        lock(&self.inner).go_split = enabled;
    }

    pub fn go_split(&self) -> bool {
        lock(&self.inner).go_split
    }

    /// Publish the Go-split expansion inputs: whether sharing is on
    /// and the Go connection ids (config order). Sibling refs are
    /// derived from these + the catalog at step time.
    pub fn set_go_expansion(&self, enabled: bool, go_ids: Vec<String>) {
        let mut g = lock(&self.inner);
        g.go_split_enabled = enabled;
        g.go_ids = go_ids;
    }

    /// Whether Go sibling expansion is on, plus the Go ids.
    pub fn go_expansion(&self) -> (bool, Vec<String>) {
        let g = lock(&self.inner);
        (g.go_split_enabled, g.go_ids.clone())
    }

    /// The one effective-book resolver every `price_book_full`
    /// reader shares (D1): the stamped book when present (shared
    /// by `Arc`), else a snapshot of the live catalog book when it
    /// holds any models. `None` = no book anywhere (unknown stays
    /// unknown; callers keep today's behaviour).
    pub fn effective_book(&self) -> Option<Arc<PriceBook>> {
        let (stamped, catalog) = {
            let g = lock(&self.inner);
            (g.price_book_full.clone(), g.catalog.clone())
        };
        if let Some(book) = stamped {
            return Some(book);
        }
        let cat = catalog?;
        let arc = cat.price_book();
        let book = arc.lock().unwrap_or_else(|p| p.into_inner());
        (book.models_len() > 0).then(|| Arc::new(book.clone()))
    }

    /// Install the live catalog used by catalog-aware steps to drop
    /// catalog-ineligible refs (§30: `eligible=false` / `api=None`).
    pub fn set_catalog(&self, catalog: Arc<CatalogService>) {
        lock(&self.inner).catalog = Some(catalog);
    }

    /// Install/replace the price source; bumps the cache epoch so the
    /// next `hydrated_config` re-prices from the new book.
    pub fn set_price_source(&self, source: Arc<dyn CostPer1k>) {
        let mut g = lock(&self.inner);
        g.prices = Some(source);
        g.price_cache = None;
        g.price_epoch = g.price_epoch.wrapping_add(1);
    }

    /// Merge one cooldown floor `(ref_key, until_epoch_ms)`; only ever
    /// raises the stored until (never lowers a stronger floor).
    pub fn set_cooldown_floor(&self, r: &ModelRef, until_ms: u64) {
        let key = ref_key_of(r);
        let mut g = lock(&self.inner);
        let slot = g.cooldown_floors.entry(key).or_insert(0);
        if until_ms > *slot {
            *slot = until_ms;
        }
    }

    /// Merge raw `ref_key_of`-keyed floors (engine/store maps).
    pub fn set_cooldown_floors(&self, floors: impl IntoIterator<Item = (String, u64)>) {
        let mut g = lock(&self.inner);
        for (key, until_ms) in floors {
            let slot = g.cooldown_floors.entry(key).or_insert(0);
            if until_ms > *slot {
                *slot = until_ms;
            }
        }
    }

    /// Current floor for one ref key (max published), for tests/GUI.
    pub fn cooldown_floor_until(&self, r: &ModelRef) -> Option<u64> {
        lock(&self.inner).cooldown_floors.get(&ref_key_of(r)).copied()
    }

    pub fn clear_cooldown_floors(&self) {
        lock(&self.inner).cooldown_floors.clear();
    }

    /// Issue 12: acquire one local-model lane permit if `active < cap`
    /// (non-blocking). The permit releases on Drop, so callers hold it
    /// until the committed body/stream ends.
    pub fn try_acquire_lane(self: &Arc<Self>, key: &str, cap: usize) -> Option<LanePermit> {
        if cap == 0 {
            return None;
        }
        let mut g = lock(&self.inner);
        let count = g.active_lanes.entry(key.to_string()).or_insert(0);
        if *count >= cap {
            return None;
        }
        *count += 1;
        Some(LanePermit { owner: Arc::clone(self), key: key.to_string() })
    }

    /// Active lane count for one key (tests).
    pub fn active_lane_count(&self, key: &str) -> usize {
        lock(&self.inner)
            .active_lanes
            .get(key)
            .copied()
            .unwrap_or(0)
    }

    /// Served count for one `(router, tier, group, provider)` (0 if none).
    pub fn group_served(&self, router_key: &str, tier_idx: usize, group_idx: usize, provider: &str) -> f64 {
        let key = group_internal_key(router_key, tier_idx, group_idx);
        lock(&self.inner)
            .served_by_group
            .get(&key)
            .and_then(|m| m.get(provider))
            .copied()
            .unwrap_or(0.0)
    }

    /// Total served counter for one `(router, tier, group)` (0 if none).
    pub fn group_counter(&self, router_key: &str, tier_idx: usize, group_idx: usize) -> f64 {
        let key = group_internal_key(router_key, tier_idx, group_idx);
        lock(&self.inner)
            .served_by_group
            .get(&key)
            .map(|m| m.values().sum())
            .unwrap_or(0.0)
    }
}

/// Holds one local-model lane until dropped.
pub struct LanePermit {
    owner: Arc<ShareTracker>,
    key: String,
}

impl Drop for LanePermit {
    fn drop(&mut self) {
        let mut g = lock(&self.owner.inner);
        if let Some(c) = g.active_lanes.get_mut(&self.key) {
            if *c > 0 {
                *c -= 1;
            }
            if *c == 0 {
                g.active_lanes.remove(&self.key);
            }
        }
    }
}

/// The per-request brain adapter (spec §7.6, exact two-field shape).
pub struct CoreAdapter {
    pub jev_noul: Arc<Mutex<HashMap<String, f64>>>,
    pub share: Arc<ShareTracker>,
}

impl Default for CoreAdapter {
    fn default() -> Self {
        Self::new(Arc::new(Mutex::new(HashMap::new())), Arc::new(ShareTracker::new()))
    }
}

// ---------------------------------------------------------------------------
// Small pure helpers
// ---------------------------------------------------------------------------

/// Lowercase hex SHA-256 of a byte slice (the `jev_noul` key space).
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// The `jev_noul` map key for a tier context: `sha256(build_tier_state(ctx))`.
pub fn noul_key(tier_ctx: &TierContext) -> String {
    sha256_hex(build_tier_state(tier_ctx).as_bytes())
}

/// Canonical brain cooldown key for `r`, mirroring core private `ref_key`
/// byte-for-byte: sorted `{"model":..,"provider":..[,"variant":..]}`
/// with `"default"` variant omitted. T3 proves it against brain-inserted
/// `State.cooldowns` keys.
pub fn ref_key_of(r: &ModelRef) -> String {
    let mut v = json!({"provider": r.provider.clone(), "model": r.model.clone()});
    if let Some(var) = canon_variant(&r.variant) {
        v["variant"] = json!(var);
    }
    v.to_string()
}

/// Provider+model+variant equality ignoring price (core `same_ref`).
fn same_model_ref(a: &ModelRef, b: &ModelRef) -> bool {
    a.provider == b.provider
        && a.model == b.model
        && canon_variant(&a.variant) == canon_variant(&b.variant)
}

/// Clear the three pin fields `force_fresh` wipes pre-step (§7.4).
/// Exposed so the engine / tests clear exactly the spec fields.
pub fn clear_pin_fields(state: &mut State) {
    state.last_ref = None;
    state.switched_at = None;
    state.last_used_at = None;
    state.pending_trial_ref = None;
}

/// §5.9 item 9: the pin is warm while the provider cache TTL has not
/// expired since `switched_at` (the same `ttl_cold` the brain computes).
/// No `switched_at` record = cold (never held).
fn pin_is_warm(cfg: &Config, ctx: &SessionContext, state: &State, now_ms: u64) -> bool {
    let (Some(pin), Some(at)) = (&state.last_ref, state.switched_at) else {
        return false;
    };
    let (r_cfg, _) = resolved_router(cfg, ctx, state);
    at <= now_ms && now_ms.saturating_sub(at) <= ttl_for(r_cfg, &pin.provider)
}

/// `index.ts` namespaced internal group key: `"{len}#{router_key}#{ti}.{gi}"`.
fn group_internal_key(router_key: &str, tier_idx: usize, group_idx: usize) -> String {
    format!("{}#{}#{}.{}", router_key.len(), router_key, tier_idx, group_idx)
}

/// W2 defect 2: every `(tier, group)` whose member list contains
/// canonical `r`. Serve credits use ALL of them: the brain's resolved
/// tier is internal to `decide` (heuristic/JEV/pin), and the same
/// siblings commonly span every tier, so first-match crediting (the
/// old behavior) landed credits in SIMPLE while the pick resolved in
/// MEDIUM — the deficit counters for the picking tier never moved.
fn grouped_indexes_all(groups: &[Vec<Vec<String>>], r: &ModelRef) -> Vec<(usize, usize)> {
    let canon = norm_ref_str(&canon_ref(r));
    let mut out = Vec::new();
    for (ti, tier_groups) in groups.iter().enumerate() {
        for (gi, group) in tier_groups.iter().enumerate() {
            if group.iter().any(|x| norm_ref_str(x) == canon) {
                out.push((ti, gi));
            }
        }
    }
    out
}

/// Find the `(tier, group)` whose member list contains canonical `r`.
fn grouped_indexes(groups: &[Vec<Vec<String>>], r: &ModelRef) -> Option<(usize, usize)> {
    let canon = norm_ref_str(&canon_ref(r));
    for (ti, tier_groups) in groups.iter().enumerate() {
        for (gi, group) in tier_groups.iter().enumerate() {
            if group.iter().any(|x| norm_ref_str(x) == canon) {
                return Some((ti, gi));
            }
        }
    }
    None
}

/// Is one provider subscription-kind (Go/Claude/OpenDesign) by the
/// allowance-doc entry alone (type-first, no catalog): the view-side
/// mirror of `subscription_kind_ids` for a single provider.
pub fn subscription_kind_of(doc: &Value, provider: &str) -> bool {
    let entry = doc.get("providers").and_then(|p| p.get(provider));
    if crate::connections::allowance_provider_is_go(provider, entry) {
        return true;
    }
    entry.is_some_and(|e| {
        let ty = e
            .get("type")
            .or_else(|| e.get("connectionType"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        matches!(
            ty.as_str(),
            "claude-bridge" | "claude-token" | "claude-max" | "claude-headless" | "open-design" | "opendesign"
        )
    })
}

/// Subscription-kind connection ids among share-group providers
/// (Task B cost-first partition): type-first classification from the
/// live catalog kind map (`CatalogService::connection_kind`) —
/// OpenCodeGo (incl. the bare `opencode` type-Go second account,
/// already in `go_ids`), Claude subscription kinds
/// (ClaudeBridge/ClaudeToken), and OpenDesign (subscription-credit).
/// Everything else is pay-as-you-go. Mirrors the analytics type-first
/// predicates; no name-sniffing. With no catalog installed, the
/// published Go ids are the only known subscription kinds.
fn subscription_kind_ids(
    groups: &[Vec<Vec<String>>],
    catalog: Option<&CatalogService>,
    go_ids: &[String],
    providers_doc: Option<&Value>,
) -> HashSet<String> {
    use crate::connections::ConnectionKind;
    let mut out: HashSet<String> = HashSet::new();
    for norm in groups.iter().flatten().flatten() {
        let Some((p, _rest)) = norm.split_once('/') else { continue };
        if out.contains(p) {
            continue;
        }
        // Catalog kind (when installed) is authoritative — including
        // negative answers — so a stale `go_ids` entry from a prior
        // sync never marks a now-payg member as subscription.
        let is_sub = match catalog.and_then(|c| c.connection_kind(p)) {
            Some(kind) => matches!(
                kind,
                ConnectionKind::OpenCodeGo
                    | ConnectionKind::ClaudeBridge
                    | ConnectionKind::ClaudeToken
                    | ConnectionKind::OpenDesign
            ),
            None => {
                // No catalog (tests/direct adapter use): published Go
                // ids, else the allowance providers entry (type-first
                // Go check via `allowance_provider_is_go`, plus
                // Claude/OpenDesign type strings).
                go_ids.iter().any(|id| id == p)
                    || crate::connections::allowance_provider_is_go(
                        p,
                        providers_doc.and_then(|d| d.get(p)),
                    )
                    || providers_doc.and_then(|d| d.get(p)).is_some_and(|e| {
                        let ty = e
                            .get("type")
                            .or_else(|| e.get("connectionType"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase();
                        matches!(
                            ty.as_str(),
                            "claude-bridge"
                                | "claude-token"
                                | "claude-max"
                                | "claude-headless"
                                | "open-design"
                                | "opendesign"
                        )
                    })
            }
        };
        if is_sub {
            out.insert(p.to_string());
        }
    }
    out
}

/// Meter freshness uses core `allowance::is_fresh` (`<=240_000` ms and
/// not past `resetsAt`), with `status:"error"` treated as unknown. This
/// keeps the boundary identical to the brain/JS (`>240_000` is stale).
fn meter_is_fresh(entry: &Value, now_ms: u64) -> bool {
    let now = now_ms as i64;
    if !allowance::is_fresh(entry, now) {
        return false;
    }
    !matches!(entry.get("status").and_then(Value::as_str), Some("error"))
}

fn clamp01(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// S3: meter cadence for ranking-stats reads. Rollup aggregates are
/// stamped at weight time (~1/min), never per request.
const RANKING_STATS_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// B1: minimum total prompt volume (across settled rows for one
/// (provider, model)) before the measured token mix may replace the
/// marked estimate. 30 typical tasks at 12k prompt tokens.
const TOKEN_MIX_MIN_PROMPT_TOKENS: i64 = 360_000;

/// Tier names in ladder order.
const TIER_NAMES: [&str; 4] = ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"];

/// ISO timestamp -> epoch ms (rank windows carry both `resetsAt`
/// ISO and `resetsAtMs`; prefer the numeric).
fn iso_to_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%SZ")
                .ok()
                .map(|d| d.and_utc().timestamp_millis())
        })
}

fn window_period_ms(name: &str) -> i64 {
    let n = name.to_ascii_lowercase();
    if n == "monthly" {
        30 * 86_400_000
    } else if n == "5h" || n == "rolling" {
        5 * 3_600_000
    } else {
        7 * 86_400_000
    }
}

fn window_cap_fraction(name: &str) -> Option<f64> {
    let n = name.to_ascii_lowercase();
    if n == "weekly" {
        Some(0.50)
    } else if n == "5h" || n == "rolling" {
        Some(0.20)
    } else if n == "monthly" {
        Some(1.0)
    } else {
        None
    }
}

/// One ranked tier (S3): ranked rows in rank order plus the raw
/// candidate inputs the weights view mirrors.
#[derive(Debug, Clone)]
pub struct TierRanking {
    pub tier_idx: usize,
    pub rows: Vec<autorouter_core_impl::ranking::RankedCandidate>,
    pub candidates: Vec<autorouter_core_impl::ranking::RankCandidate>,
}

/// Meter windows for one provider from the allowance doc entry:
/// `windows{w:{remaining,resetsAtMs|resetsAt}}` first, else the
/// legacy `remaining{w:frac}` map (no reset = 0, pace-only).
fn meter_windows_of(entry: &Value) -> Vec<autorouter_core_impl::ranking::MeterWindow> {
    use autorouter_core_impl::ranking::MeterWindow;
    let mut out: Vec<MeterWindow> = Vec::new();
    if let Some(w) = entry.get("windows").and_then(Value::as_object) {
        for (name, wv) in w {
            let Some(rem) = wv.get("remaining").and_then(Value::as_f64).filter(|v| v.is_finite()) else {
                continue;
            };
            let resets = wv
                .get("resetsAtMs")
                .and_then(Value::as_i64)
                .or_else(|| wv.get("resetsAt").and_then(Value::as_str).and_then(iso_to_ms))
                .unwrap_or(0);
            out.push(MeterWindow {
                name: name.clone(),
                remaining: rem.clamp(0.0, 1.0),
                resets_at_ms: resets,
                period_ms: window_period_ms(name),
                cap_fraction: window_cap_fraction(name),
            });
        }
    }
    if out.is_empty() {
        if let Some(rem) = entry.get("remaining").and_then(Value::as_object) {
            for (name, v) in rem {
                let Some(f) = v.as_f64().filter(|x| x.is_finite()) else {
                    continue;
                };
                out.push(MeterWindow {
                    name: name.clone(),
                    remaining: f.clamp(0.0, 1.0),
                    resets_at_ms: 0,
                    period_ms: window_period_ms(name),
                    cap_fraction: window_cap_fraction(name),
                });
            }
        }
    }
    out
}

/// Subscription kind check for one provider (catalog-first, then
/// published Go ids / allowance type strings).
fn provider_is_subscription(
    provider: &str,
    catalog: Option<&CatalogService>,
    go_ids: &[String],
    providers_doc: Option<&Value>,
) -> bool {
    use crate::connections::ConnectionKind;
    if let Some(kind) = catalog.and_then(|c| c.connection_kind(provider)) {
        return matches!(
            kind,
            ConnectionKind::OpenCodeGo
                | ConnectionKind::ClaudeBridge
                | ConnectionKind::ClaudeToken
                | ConnectionKind::OpenDesign
        );
    }
    if go_ids.iter().any(|id| id == provider) {
        return true;
    }
    let entry = providers_doc.and_then(|d| d.get(provider));
    crate::connections::allowance_provider_is_go(provider, entry)
        || entry.is_some_and(|e| {
            let ty = e
                .get("type")
                .and_then(Value::as_str)
                .or_else(|| e.get("connectionType").and_then(Value::as_str))
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            matches!(
                ty.as_str(),
                "claude-bridge" | "claude-token" | "claude-max" | "claude-headless" | "open-design"
            )
        })
}

/// Plan string for factor resolution: doc `providers[id].plan`,
/// else the plan on the usage entry, else "".
fn plan_of(doc: Option<&Value>, entry: Option<&Value>, provider: &str) -> String {
    let pick = |v: Option<&Value>| -> Option<String> {
        v.and_then(|e| e.get("plan"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
    };
    pick(doc.and_then(|d| d.get("providers")).and_then(|p| p.get(provider)))
        .filter(|s| !s.is_empty())
        .or_else(|| pick(entry).filter(|s| !s.is_empty()))
        .unwrap_or_default()
}

/// Subscription price factor for predicted cost: Go = plan price /
/// monthly cap; Claude = 7/30 weekly amortisation; OpenDesign =
/// fee / credit cap. `None` = unknown (caller prices unknown).
fn subscription_factor_over(
    book: &PriceBook,
    provider: &str,
    model: &str,
    plan: &str,
    catalog_kind: Option<crate::connections::ConnectionKind>,
    typed_cap: Option<f64>,
    typed_price: Option<f64>,
) -> Option<f64> {
    use crate::connections::ConnectionKind;
    let plan = plan.trim();
    if plan.is_empty() {
        // Ranking review I4: plan-less rows must never read as
        // unpriced when the catalogue kind is known. Claude-kind
        // kinds price by the fixed weekly amortisation (7/30);
        // OpenDesign kind has no factor without a plan price.
        // Go-kind with no plan keeps the default "go" plan factor
        // path via actual_factor below only when a plan exists —
        // absent that, unknown stays None (never free).
        if matches!(
            catalog_kind,
            Some(ConnectionKind::ClaudeBridge | ConnectionKind::ClaudeToken)
        ) {
            return Some(crate::pricing::CLAUDE_WINDOW_DAYS / 30.0);
        }
        return None;
    }
    let pl = plan.to_ascii_lowercase();
    let is_go_kind = matches!(catalog_kind, Some(ConnectionKind::OpenCodeGo))
        || provider.to_ascii_lowercase().starts_with("opencode-go")
        || matches!(pl.as_str(), "go" | "go-plus" | "go-teams");
    if is_go_kind {
        return book.actual_factor(plan, model);
    }
    let is_claude = matches!(
        catalog_kind,
        Some(ConnectionKind::ClaudeBridge | ConnectionKind::ClaudeToken)
    ) || matches!(pl.as_str(), "claude-pro" | "claude-max" | "claude-max-5x" | "claude-max-20x");
    if is_claude {
        return Some(crate::pricing::CLAUDE_WINDOW_DAYS / 30.0);
    }
    let is_od = matches!(catalog_kind, Some(ConnectionKind::OpenDesign))
        || crate::pricing::is_open_design_plan(plan);
    if is_od {
        let fee = typed_price
            .filter(|p| p.is_finite() && *p > 0.0)
            .or_else(|| crate::pricing::open_design_plan_price(plan))?;
        // Per-model included usage when published; unmapped models
        // fall back to the plan total (marked at the pricing layer).
        // The Coding credit multiplier governs shared-pool credit
        // draw, not this exclusive-use cap (every published per-model
        // usage cap sits at/under the plan credit cap, so the usage
        // cap binds), hence it does not enter the factor.
        let allowance = crate::pricing::od_model_allowance(plan, model);
        // Typed monthlyCap wins over the built-in per-model number.
        let cap = typed_cap
            .filter(|c| c.is_finite() && *c > 0.0)
            .or_else(|| allowance.map(|a| a.monthly_usd))?;
        if cap > 0.0 {
            return Some(fee / cap);
        }
    }
    None
}

/// Typed `monthlyCap`/`monthlyPrice` for `provider` on `doc`
/// (`providers[id]`), finite positive only; either `None` falls
/// back to built-ins inside `subscription_factor_over`.
fn typed_overrides(doc: Option<&Value>, provider: &str) -> (Option<f64>, Option<f64>) {
    let prov = doc.and_then(|d| d.get("providers")).and_then(|p| p.get(provider));
    let cap = prov.and_then(|p| p.get("monthlyCap")).and_then(Value::as_f64).filter(|x| x.is_finite() && *x > 0.0);
    let price = prov.and_then(|p| p.get("monthlyPrice")).and_then(Value::as_f64).filter(|x| x.is_finite() && *x > 0.0);
    (cap, price)
}

fn subscription_factor(
    book: &PriceBook,
    provider: &str,
    model: &str,
    plan: &str,
    catalog_kind: Option<crate::connections::ConnectionKind>,
) -> Option<f64> {
    subscription_factor_over(book, provider, model, plan, catalog_kind, None, None)
}

/// Predicted marginal cost per clean task for a cold candidate:
/// token rates × factor × attempts-per-clean. `None` unpriced.
fn predicted_cost_per_clean_over(
    book: Option<&PriceBook>,
    provider: &str,
    model: &str,
    class: autorouter_core_impl::ranking::RankClass,
    plan: &str,
    catalog_kind: Option<crate::connections::ConnectionKind>,
    attempts_per_clean: f64,
    ctx_tokens: u64,
    typed_cap: Option<f64>,
    typed_price: Option<f64>,
    measured_mix: Option<&crate::analytics::TokenMix>,
) -> Option<f64> {
    use autorouter_core_impl::ranking::RankClass;
    if class == RankClass::Free {
        return Some(0.0);
    }
    let book = book?;
    let (input_m, output_m, cached_m, write_m) = book.rates_per_m_full(provider, model, ctx_tokens)?;
    // B1: measured per-(provider, model) mix (cache read/write included)
    // when the candidate has enough history; else the marked estimate
    // (12k in / 1.5k out). Mix is per 1M prompt tokens, so scale to the
    // same attempt size; output scales with prompt volume.
    let list_attempt = match measured_mix {
        Some(m) if (m.uncached + m.cache_read + m.cache_write) > 0.0 => {
            let prompt = m.uncached + m.cache_read + m.cache_write;
            let scale = 12_000.0 / prompt;
            (m.uncached * input_m + m.cache_read * cached_m + m.cache_write * write_m + m.output * output_m) * scale / 1_000_000.0
        }
        _ => (12_000.0 * input_m + 1_500.0 * output_m) / 1_000_000.0,
    };
    if !(list_attempt.is_finite() && list_attempt >= 0.0) {
        return None;
    }
    let factor = match class {
        RankClass::Payg => 1.0,
        RankClass::Subscription => subscription_factor_over(book, provider, model, plan, catalog_kind, typed_cap, typed_price)?,
        RankClass::Free => 0.0,
    };
    let att = if attempts_per_clean.is_finite() && attempts_per_clean > 0.0 {
        attempts_per_clean
    } else {
        1.25
    };
    let v = list_attempt * factor * att;
    v.is_finite().then_some(v.max(0.0))
}

fn predicted_cost_per_clean(
    book: Option<&PriceBook>,
    provider: &str,
    model: &str,
    class: autorouter_core_impl::ranking::RankClass,
    plan: &str,
    catalog_kind: Option<crate::connections::ConnectionKind>,
    attempts_per_clean: f64,
    ctx_tokens: u64,
) -> Option<f64> {
    predicted_cost_per_clean_over(book, provider, model, class, plan, catalog_kind, attempts_per_clean, ctx_tokens, None, None, None)
}

/// Observed base cost per attempt from rollup aggregates: the
/// all-episode decayed actual ledger when priced else the list
/// ledger, divided by attempts-per-clean so `base × s` and the
/// predicted cost share one basis.
fn observed_base_per_attempt(row: &crate::store::SuggestionRow) -> Option<f64> {
    let per_clean = if row.decayed_actual_per_clean.is_finite() && row.decayed_actual_per_clean >= 0.0 {
        row.decayed_actual_per_clean
    } else if row.decayed_cost_per_clean.is_finite() && row.decayed_cost_per_clean >= 0.0 {
        row.decayed_cost_per_clean
    } else {
        return None;
    };
    // Per-clean units (ranking I1): decayed_*_per_clean is total
    // spend per finished task already; the predicted leg reaches
    // the same units by multiplying per-attempt cost by
    // attempts-per-clean. No division here.
    let v = per_clean;
    v.is_finite().then_some(v.max(0.0))
}

/// Blend observed/predicted base (design S2b): shrinkage-weighted
/// by decayed clean count; missing legs degrade to the other.
fn blend_base(obs: Option<f64>, pred: Option<f64>, eff_clean: f64, is_free: bool) -> Option<f64> {
    if is_free {
        return Some(0.0);
    }
    let k = autorouter_core_impl::ranking::SHRINK_K;
    let ec = if eff_clean.is_finite() { eff_clean.max(0.0) } else { 0.0 };
    match (obs, pred) {
        (Some(o), Some(p)) => {
            let v = (ec * o + k * p) / (ec + k);
            v.is_finite().then_some(v.max(0.0))
        }
        (Some(o), None) => Some(o),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    }
}

/// Config fingerprint for the hydration memo: canonical normalized JSON.
fn config_fingerprint(cfg: &Config) -> String {
    normalize_config_json(cfg).to_string()
}

/// Effective `RouterCfg` + label for one request, mirroring core
/// `resolve_router` exactly (explicit `ctx.router_key`, else the state
/// label, else `"auto"`; `"auto"` always the default router; unknown
/// labels fall back to the default router's config with the label kept).
fn resolved_router<'a>(
    cfg: &'a Config,
    ctx: &SessionContext,
    state: &State,
) -> (&'a RouterCfg, String) {
    let label = if !ctx.router_key.trim().is_empty() {
        ctx.router_key.clone()
    } else if state.router.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        state.router.clone().unwrap_or_else(|| DEFAULT_ROUTER_KEY.to_string())
    } else {
        DEFAULT_ROUTER_KEY.to_string()
    };
    if label == DEFAULT_ROUTER_KEY {
        return (&cfg.default_router, label);
    }
    match cfg.routers.get(&label) {
        Some(r) => (r, label),
        None => (&cfg.default_router, label),
    }
}

/// `current` picker model name for a resolved router (§7.4).
fn picker_model(label: &str, r_cfg: &RouterCfg) -> String {
    if label == DEFAULT_ROUTER_KEY {
        "Auto".to_string()
    } else if !r_cfg.id.trim().is_empty() {
        r_cfg.id.clone()
    } else {
        label.to_string()
    }
}

// ---------------------------------------------------------------------------
// Engine input normalization (`handle_event`)
// ---------------------------------------------------------------------------

/// Lowercase event kind without the core-private normalizer
/// (dots/dashes fold to underscores, `session_` prefixes stripped).
fn event_kind_norm(event: &Value) -> String {
    let raw = event
        .get("type")
        .or_else(|| event.get("kind"))
        .or_else(|| event.get("event"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase()
        .replace(['.', '-'], "_");
    let mut s = raw.as_str();
    while let Some(rest) = s.strip_prefix("session_") {
        s = rest;
    }
    s.to_string()
}

/// Engine `outcome` → brain kind string. `ProxyHandleEvent`/engine
/// outcomes (`succeeded`/`interrupted`/`failed`) pass through verbatim
/// (lowercased); anything else defaults to `succeeded`.
fn settle_outcome_kind(outcome: &str) -> String {
    let s = outcome.trim().to_ascii_lowercase();
    if s.contains("fail") {
        "failed".to_string()
    } else if s.is_empty() || s == "interrupted" || s == "settled" {
        // `interrupted` stays interrupted (no cooldown walk in core).
        if s == "interrupted" {
            "interrupted".to_string()
        } else {
            "succeeded".to_string()
        }
    } else {
        s
    }
}

impl CoreAdapter {
    pub fn new(jev_noul: Arc<Mutex<HashMap<String, f64>>>, share: Arc<ShareTracker>) -> Self {
        Self { jev_noul, share }
    }

    /// Smart-move (prompt events only): the pinned account's tightest
    /// remaining fraction is below 10% while a same-group sibling holds
    /// >= 25%. Reads the live allowance snapshot the step will stamp onto
    /// the event, so the step gate can let a near-empty pin reach decide
    /// (which owns the move) instead of holding it blind.
    fn pin_is_near_empty(&self, state: &State, cfg: &Config, ctx: &SessionContext) -> bool {
        let Some(pin) = state.last_ref.as_ref() else {
            return false;
        };
        let doc = lock(&self.share.inner).allowance.clone();
        let Some(doc) = doc.as_ref() else {
            return false;
        };
        // Any plan with live windows (Go, Claude, ...) counts via its
        // fresh tightest-remaining fraction: same <10% / >=25% rule as
        // the Go pin move. Go weights still feed the same-model sibling
        // leg below.
        let now_ms = crate::upstream::now_ms();
        let usage = doc.get("usage").and_then(Value::as_object);
        let headroom = |prov: &str| -> Option<f64> {
            let entry = usage?.get(prov)?;
            if !meter_is_fresh(entry, now_ms) {
                return None;
            }
            let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "exhausted" || status == "rate_limited" {
                return Some(0.0);
            }
            allowance::tightest_remaining(entry)
        };
        let weights = crate::connections::go_share_weights(
            doc,
            &pin.model,
            None,
            now_ms as i64,
        );
        let pin_frac = weights
            .get(&pin.provider)
            .copied()
            .filter(|w| w.is_finite())
            .or_else(|| headroom(&pin.provider));
        let Some(pin_w) = pin_frac else {
            return false;
        };
        if pin_w >= 0.10 {
            return false;
        }
        // Any healthier rung in the pin's OWN tier arms the move (core
        // decides the destination): same-model siblings (share-group
        // case) OR any different-provider rung in that ladder with
        // >=25% fresh headroom. A warm pin that is not the ladder head
        // must move too, so the whole ladder counts — not only rungs
        // after the pin. Rungs in OTHER tiers never arm this.
        let (r_cfg, _) = resolved_router(cfg, ctx, state);
        if r_cfg
            .tiers
            .iter()
            .flatten()
            .any(|m| {
                m.model == pin.model
                    && m.provider != pin.provider
                    && weights.get(m.provider.as_str()).is_some_and(|w| *w >= 0.25)
            })
        {
            return true;
        }
        let pin_tier = r_cfg.tiers.iter().enumerate().find(|(_, ladder)| {
            ladder.iter().any(|m| m.provider == pin.provider && m.model == pin.model)
        });
        if let Some((_, ladder)) = pin_tier {
            return ladder.iter().any(|m| {
                m.provider != pin.provider
                    && headroom(&m.provider).is_some_and(|f| f >= 0.25)
            });
        }
        false
    }

    // -- setters (engine wiring) --

    /// Install a fresh `PriceBook` (bumps the hydration epoch).
    pub fn set_price_book(&self, book: PriceBook) {
        let arc = Arc::new(book);
        lock(&self.share.inner).price_book_full = Some(arc.clone());
        self.share.set_price_source(arc);
    }

    /// Install any `CostPer1k` source (tests / wrappers).
    pub fn set_price_source(&self, source: Arc<dyn CostPer1k>) {
        self.share.set_price_source(source);
    }

    /// Install the allowance snapshot document for share weights.
    pub fn set_allowance_snapshot(&self, doc: Value) {
        self.share.set_allowance_snapshot(doc);
    }

    /// Wire the rollup store for tier-wide ranking stats (cached
    /// ~60 s; see `ShareTracker::set_ranking_store`).
    pub fn set_ranking_store(&self, store: Arc<crate::store::Store>) {
        self.share.set_ranking_store(store);
    }

    /// Publish observed ranking stats rows directly (poller/tests).
    pub fn set_ranking_stats(&self, rows: Option<Vec<crate::store::SuggestionRow>>) {
        self.share.set_ranking_stats(rows);
    }

    // No `rankings_for`: balanced serving runs no per-event
    // ranking pass, and the GUI weights view renders allowance
    // group weights directly (`weight_view::tier_weights`).

    /// Install the Go limits cache for per-model ref weights.
    pub fn set_go_limits(&self, limits: Option<Value>) {
        self.share.set_go_limits(limits);
    }

    /// Enable/disable bare `"provider"` share-weight keys (Go-split).
    pub fn set_go_split(&self, enabled: bool) {
        self.share.set_go_split(enabled);
    }

    /// Publish Go-split + allowance snapshot through the canonical
    /// `failover::sync_go_share_tracker` seam: `go_split` derives from
    /// `connections::effective_share_go_accounts(configured, count,
    /// weighted same-model siblings >= 2)` and per-model bare-provider
    /// weights come from `connections::go_share_weights(doc, model,
    /// limits, now)`. Prefer this over `set_go_split` +
    /// `set_allowance_snapshot` in engine wiring.
    pub fn sync_go_share(
        &self,
        config: &Value,
        allowance_doc: &Value,
        limits: Option<&Value>,
        model: &str,
        now_ms: u64,
    ) {
        crate::failover::sync_go_share_tracker(
            &self.share,
            config,
            allowance_doc,
            limits,
            model,
            now_ms,
        );
    }

    /// Install the live catalog for §30 eligibility filtering in `step`.
    pub fn set_catalog(&self, catalog: Arc<CatalogService>) {
        self.share.set_catalog(catalog);
    }

    /// Merge one cooldown floor `(ref, until_epoch_ms)` into the set
    /// merged before the next brain step (Enforce only; floors only rise).
    pub fn set_cooldown_floor(&self, r: &ModelRef, until_ms: u64) {
        self.share.set_cooldown_floor(r, until_ms);
    }

    /// §5.9 item 3: publish the per-request failover send budget so
    /// `step_for` can refuse trial draws when no fallback remains.
    /// Keyed by router (finding 2): concurrent routers must not
    /// overwrite each other's stamp.
    pub fn set_failover_max_attempts_for(&self, router_key: &str, max_attempts: u32) {
        lock(&self.share.inner)
            .failover_max_attempts
            .insert(router_key.to_string(), max_attempts.clamp(1, 7));
    }

    /// Legacy single-slot stamp (default router). Kept for existing
    /// callers/tests; new engine wiring stamps per router.
    pub fn set_failover_max_attempts(&self, max_attempts: u32) {
        self.set_failover_max_attempts_for("auto", max_attempts);
    }

    /// Stamped failover budget for `router_key` (0 = unstamped:
    /// trials allowed).
    pub fn failover_max_attempts_for(&self, router_key: &str) -> u32 {
        lock(&self.share.inner)
            .failover_max_attempts
            .get(router_key)
            .copied()
            .unwrap_or(0)
    }

    /// Legacy single-slot read (default router).
    pub fn failover_max_attempts(&self) -> u32 {
        self.failover_max_attempts_for("auto")
    }

    /// Slice 5 (§5.9): advance the turn-scoped trial counter for
    /// `router_key` ONCE per turn identity (`turn_key` = sha256 of the
    /// sanitized ask + session + displayed tier); returns the 1-based
    /// count, or 0 when this turn already drew (mid-turn continuation —
    /// the caller keeps the installed trial pin and never recounts).
    /// Shadow steps never advance the live counter (item 8): they
    /// return the current count without consuming a slot.
    pub fn note_trial_dispatch(&self, router_key: &str, turn_key: &str, shadow: bool) -> u64 {
        let mut g = lock(&self.share.inner);
        if shadow {
            return g.trial_counter.get(router_key).copied().unwrap_or(0);
        }
        if !g.trial_turn_seen.insert(turn_key.to_string()) {
            return 0;
        }
        let slot = g.trial_counter.entry(router_key.to_string()).or_insert(0);
        *slot = slot.wrapping_add(1);
        *slot
    }

    /// §5.9: drop a turn's draw registration so a skipped draw (REASONING
    /// pick, warm pin, cooling/ineligible candidate, budget 1, or a
    /// same-model pick) does not consume a counter slot (item 8).
    /// `note_trial_dispatch` already advanced the counter for this turn;
    /// this rolls it back exactly when this call consumed it.
    pub fn unnote_trial_dispatch(&self, router_key: &str, turn_key: &str, consumed: bool) {
        if !consumed {
            return;
        }
        let mut g = lock(&self.share.inner);
        g.trial_turn_seen.remove(turn_key);
        if let Some(slot) = g.trial_counter.get_mut(router_key) {
            *slot = slot.saturating_sub(1);
        }
    }

    /// Finding 4: prune a finished turn's seen key(s) so
    /// `trial_turn_seen` stays bounded (it grew one entry per turn
    /// forever). Called on successful settle; both key shapes are
    /// removed (turn-indexed and ask-hash fallback).
    pub fn prune_trial_turn(&self, ctx: &SessionContext, ask: &str) {
        let mut g = lock(&self.share.inner);
        let sid = ctx.session_id.as_deref().unwrap_or("sessionless");
        if let Some(turn) = ctx.turn_index {
            g.trial_turn_seen.remove(&format!("{sid}|{turn}"));
        }
        g.trial_turn_seen
            .remove(&format!("{sid}|{}", sha256_hex(ask.as_bytes())));
        // Both key shapes share the "{sid}|" prefix; settle does not
        // know the ask text, so sweep the session's keys.
        let prefix = format!("{sid}|");
        g.trial_turn_seen.retain(|k| !k.starts_with(&prefix));
    }

    /// Current `trial_turn_seen` size (boundedness observability/tests).
    pub fn trial_turn_seen_len(&self) -> usize {
        lock(&self.share.inner).trial_turn_seen.len()
    }

    /// Current trial counter for `router_key` (0 if none).
    pub fn trial_counter(&self, router_key: &str) -> u64 {
        lock(&self.share.inner)
            .trial_counter
            .get(router_key)
            .copied()
            .unwrap_or(0)
    }

    /// Record a struggle `noul` under `noul_key(tier_ctx)` (clamped).
    pub fn record_noul(&self, tier_ctx: &TierContext, noul: f64) {
        let key = noul_key(tier_ctx);
        lock(&self.jev_noul).insert(key, clamp01(noul));
    }

    // -- hydration --

    /// Hydrate every tier `ModelRef.cost_per_1k` from the price source at
    /// `ctx_tokens` (step-selected). Priced once per
    /// `(source epoch, ctx_tokens, config fingerprint)` (memo hit clones
    /// the cached `Config`); with no source the config is cloned unchanged
    /// so a pre-priced `Config` keeps its costs. Unpriced members become
    /// `None` when a source IS installed (honest 0 est, never NaN).
    /// Go sibling expansion for the brain's view: with Go sharing
    /// on, every Go ladder ref gains the same model on every other
    /// Go account that has a usable catalog row, inserted right
    /// after the source ref (listed order otherwise untouched) and
    /// joined into a share group with the source. The brain can
    /// then weigh/pick siblings by each account's own usage and
    /// credit their serves; pins carry the chosen account back
    /// into the walk. Switch off (or no catalog) = identity.
    fn expand_go_siblings(&self, cfg: &Config) -> Config {
        let (enabled, go_ids) = self.share.go_expansion();
        if !enabled || go_ids.len() < 2 {
            return cfg.clone();
        }
        let catalog = lock(&self.share.inner).catalog.clone();
        let Some(catalog) = catalog else {
            return cfg.clone();
        };
        let mut out = cfg.clone();
        let mut expand_router = |r: &mut RouterCfg| {
            for ti in 0..r.tiers.len() {
                let ladder: Vec<ModelRef> = r.tiers[ti].clone();
                let mut expanded: Vec<ModelRef> = Vec::with_capacity(ladder.len());
                let mut twins_of: Vec<(ModelRef, Vec<ModelRef>)> = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                for src in &ladder {
                    expanded.push(src.clone());
                    seen.insert(canon_ref(src));
                    if !go_ids.iter().any(|id| id == &src.provider) {
                        continue;
                    }
                    let mut twins: Vec<ModelRef> = Vec::new();
                    for q in &go_ids {
                        if q == &src.provider {
                            continue;
                        }
                        if !catalog_has_usable_row(&catalog, q, &src.model) {
                            continue;
                        }
                        let twin = ModelRef {
                            provider: q.clone(),
                            model: src.model.clone(),
                            variant: src.variant.clone(),
                            // Issue 3: created after pricing; copy source cost.
                            cost_per_1k: src.cost_per_1k,
                        };
                        let key = canon_ref(&twin);
                        if seen.contains(&key) {
                            continue;
                        }
                        seen.insert(key);
                        expanded.push(twin.clone());
                        twins.push(twin);
                    }
                    if !twins.is_empty() {
                        twins_of.push((src.clone(), twins));
                    }
                }
                if expanded.len() != ladder.len() {
                    // Register each source+twins set as one share
                    // group; a source already grouped keeps its
                    // group extended by its twins.
                    let groups = &mut r.share_groups[ti];
                    for (src, twins) in &twins_of {
                        let target = groups
                            .iter_mut()
                            .find(|g| g.iter().any(|m| same_model_ref(m, src)));
                        match target {
                            Some(g) => {
                                for t in twins {
                                    if !g.iter().any(|m| same_model_ref(m, t)) {
                                        g.push(t.clone());
                                    }
                                }
                            }
                            None => {
                                let mut g = vec![src.clone()];
                                g.extend(twins.iter().cloned());
                                groups.push(g);
                            }
                        }
                    }
                    r.tiers[ti] = expanded;
                }
            }
        };
        expand_router(&mut out.default_router);
        for r in out.routers.values_mut() {
            expand_router(r);
        }
        out
    }

    pub fn hydrated_config(&self, cfg: &Config, ctx_tokens: u64) -> Config {
        (*self.hydrated_arc(cfg, ctx_tokens)).clone()
    }

    fn hydrated_arc(&self, cfg: &Config, ctx_tokens: u64) -> Arc<Config> {
        let mut g = lock(&self.share.inner);
        let Some(prices) = g.prices.clone() else {
            return Arc::new(cfg.clone());
        };
        let key = format!("{}:{}:{}", g.price_epoch, ctx_tokens, config_fingerprint(cfg));
        if let Some((k, hit)) = &g.price_cache {
            if *k == key {
                return hit.clone();
            }
        }
        let mut priced = cfg.clone();
        let mut cache: HashMap<(String, String), Option<f64>> = HashMap::new();
        let mut fill = |tiers: &mut [Vec<ModelRef>]| {
            for ladder in tiers.iter_mut() {
                for m in ladder.iter_mut() {
                    let meter = (m.provider.clone(), m.model.clone());
                    let v = match cache.get(&meter) {
                        Some(v) => *v,
                        None => {
                            let v = prices.cost_per_1k(&m.provider, &m.model, ctx_tokens);
                            cache.insert(meter.clone(), v);
                            v
                        }
                    };
                    m.cost_per_1k = v.filter(|x| x.is_finite());
                }
            }
        };
        fill(&mut priced.default_router.tiers);
        for r in priced.routers.values_mut() {
            fill(&mut r.tiers);
        }
        let arc = Arc::new(priced);
        g.price_cache = Some((key, arc.clone()));
        arc
    }

    /// Resolved (hydrated) router `RouterCfg` for alignment/rows.
    fn hydrated_router<'a>(
        hydrated: &'a Config,
        cfg: &Config,
        ctx: &SessionContext,
        state: &State,
    ) -> (&'a RouterCfg, String) {
        let _ = cfg;
        resolved_router(hydrated, ctx, state)
    }

    /// Price one ref at `ctx_tokens` (fills `cost_per_1k` when priced).
    fn hydrate_ref(&self, r: &ModelRef, ctx_tokens: u64) -> ModelRef {
        let mut m = r.clone();
        let prices = lock(&self.share.inner).prices.clone();
        if let Some(p) = prices {
            if let Some(v) = p.cost_per_1k(&m.provider, &m.model, ctx_tokens) {
                if v.is_finite() {
                    m.cost_per_1k = Some(v);
                }
            }
        }
        m
    }

    // -- share fields (one build for every trigger) --

    /// Build `shareTierGroups` (4-tier `canon_ref` strings) from `r_cfg`.
    /// With a catalog installed, a group member the catalog marks
    /// ineligible (§30) is dropped; groups shrink below 2 members drop.
    ///
    /// W2 defect 2: when a tier declares NO groups at all, derive them
    /// from same-model siblings in that tier's ladder (distinct
    /// providers, same model) so two keys of one provider load-share
    /// instead of failover-only. Declared groups are untouched; a tier
    /// with explicit groups keeps exactly those.
    fn share_groups_of(
        r_cfg: &RouterCfg,
        catalog: Option<&CatalogService>,
    ) -> Vec<Vec<Vec<String>>> {
        let mut out: Vec<Vec<Vec<String>>> = vec![Vec::new(); 4];
        for (ti, tier_groups) in r_cfg.share_groups.iter().enumerate().take(4) {
            let mut groups: Vec<Vec<String>> = Vec::new();
            for group in tier_groups {
                let members: Vec<String> = group
                    .iter()
                    .filter(|m| catalog.as_deref().is_none_or(|c| catalog_ref_eligible(c, m)))
                    .map(canon_ref)
                    .collect();
                if members.len() < 2 {
                    continue;
                }
                groups.push(members);
            }
            if groups.is_empty() {
                // Derive: group ladder refs by normalized model key
                // (`config_store::normalized_model_key`: vendor prefix,
                // trailing date and trailing "-free" fold), so e.g.
                // `anthropic/claude-sonnet-5-6` and `claude-sonnet-5-6`
                // on different providers share; a model served by
                // >=2 distinct providers becomes one share group.
                if let Some(ladder) = r_cfg.tiers.get(ti) {
                    let mut by_model: BTreeMap<String, Vec<String>> = BTreeMap::new();
                    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                    for m in ladder {
                        let s = canon_ref(m);
                        if !seen.insert(s.clone()) {
                            continue;
                        }
                        if catalog.as_deref().is_some_and(|c| !catalog_ref_eligible(c, m)) {
                            continue;
                        }
                        by_model
                            .entry(crate::config_store::normalized_model_key(&m.model))
                            .or_default()
                            .push(s);
                    }
                    for members in by_model.into_values() {
                        let mut providers: Vec<&str> = Vec::new();
                        for s in &members {
                            if let Some((p, _)) = s.split_once('/') {
                                if !providers.contains(&p) {
                                    providers.push(p);
                                }
                            }
                        }
                        if providers.len() >= 2 {
                            groups.push(members);
                        }
                    }
                }
            }
            out[ti] = groups;
        }
        out
    }

    /// Share groups for crediting serves: same shape the brain
    /// reads from `attach_share_fields`. Balanced profile (user
    /// decision): same-model cross-provider groups only, tier
    /// and model-group order preserved — cross-model cost
    /// ranking never enters the live path.
    fn credit_groups_of(
        &self,
        r_cfg: &RouterCfg,
        catalog: Option<&CatalogService>,
        _now_ms: u64,
    ) -> Vec<Vec<Vec<String>>> {
        Self::share_groups_of(r_cfg, catalog)
    }

    /// Whether any ranking input exists (stats, price book, or live
    /// meter windows). Without inputs tier-wide ranking is a no-op
    /// in ladder order, so callers keep legacy groups byte-identical.
    fn has_ranking_inputs(&self, now_ms: u64) -> bool {
        if !self.ranking_rows_cached(now_ms).is_empty() {
            return true;
        }
        let g = lock(&self.share.inner);
        if g.price_book_full.is_some() {
            return true;
        }
        // B1: live catalog price book (production path: lib.rs wires
        // only catalog + ranking store, never set_price_book). A priced
        // catalog book counts as a ranking input even before any stats.
        if let Some(cat) = g.catalog.as_ref() {
            let arc = cat.price_book();
            let book = arc.lock().unwrap_or_else(|p| p.into_inner());
            if book.models_len() > 0 {
                return true;
            }
        }
        g.allowance.as_ref().is_some_and(|d| {
            d.get("usage").and_then(Value::as_object).is_some_and(|o| {
                !o.is_empty()
                    && o.values().any(|e| {
                        e.get("windows")
                            .and_then(Value::as_object)
                            .is_some_and(|w| !w.is_empty())
                            || e.get("remaining")
                                .and_then(Value::as_object)
                                .is_some_and(|r| !r.is_empty())
                    })
            })
        })
    }

    /// S3 stats feed: engine-stamped rows win; else the store read
    /// cached ~60 s (meter cadence). Never a per-request DB read:
    /// a fresh snapshot is reused until the TTL expires. Missing
    /// store/rows = empty (every candidate cold-priced).
    fn ranking_rows_cached(&self, now_ms: u64) -> Vec<crate::store::SuggestionRow> {
        let _ = now_ms;
        let mut g = lock(&self.share.inner);
        if let Some(rows) = g.ranking_stats_stamped.as_ref() {
            return rows.clone();
        }
        let now = std::time::Instant::now();
        if let Some((at, rows)) = g.ranking_stats.as_ref() {
            if at.elapsed() < RANKING_STATS_TTL {
                return rows.clone();
            }
        }
        let Some(store) = g.ranking_store.clone() else {
            return Vec::new();
        };
        drop(g);
        let rows = store
            .rollup_suggestions(now_ms as i64)
            .unwrap_or_default();
        let mut g = lock(&self.share.inner);
        g.ranking_stats = Some((now, rows.clone()));
        rows
    }

    /// B1: stamp measured token mixes directly (tests; wins over the
    /// store read until replaced with `None`).
    pub fn set_token_mixes(
        &self,
        mixes: Option<std::collections::HashMap<(String, String), crate::analytics::TokenMix>>,
    ) {
        lock(&self.share.inner).token_mix_stamped = mixes;
    }

    /// B1: measured per-(provider, model) token mixes, cached on the
    /// same 60 s cadence as `ranking_rows_cached` (never a per-request
    /// table read). Aggregates settled `decisions` rows in SQL via
    /// `Store::token_mix_rows`, then reuses the analytics mix math
    /// (`uncached_tokens` + per-1M scaling). Shadow rows excluded.
    /// Pairs with prompt volume below `TOKEN_MIX_MIN_PROMPT_TOKENS`
    /// are dropped (not enough history; caller falls back to the
    /// marked estimate).
    fn token_mixes_cached(
        &self,
    ) -> std::collections::HashMap<(String, String), crate::analytics::TokenMix> {
        let mut g = lock(&self.share.inner);
        if let Some(m) = g.token_mix_stamped.as_ref() {
            return m.clone();
        }
        let now = std::time::Instant::now();
        if let Some((at, mixes)) = g.token_mix_cache.as_ref() {
            if at.elapsed() < RANKING_STATS_TTL {
                return mixes.clone();
            }
        }
        let Some(store) = g.ranking_store.clone() else {
            return std::collections::HashMap::new();
        };
        drop(g);
        let rows = store.token_mix_rows().unwrap_or_default();
        let mut mixes: std::collections::HashMap<
            (String, String),
            crate::analytics::TokenMix,
        > = std::collections::HashMap::new();
        for r in rows {
            if r.prompt <= 0 || r.prompt < TOKEN_MIX_MIN_PROMPT_TOKENS {
                continue;
            }
            let scale = 1_000_000.0 / r.prompt as f64;
            mixes.insert(
                (r.conn.clone(), r.model.clone()),
                crate::analytics::TokenMix {
                    uncached: crate::analytics::uncached_tokens(r.prompt, r.cached, r.write) as f64 * scale,
                    cache_read: r.cached as f64 * scale,
                    cache_write: r.write as f64 * scale,
                    output: r.output as f64 * scale,
                    reasoning: 0.0,
                },
            );
        }
        let mut g = lock(&self.share.inner);
        g.token_mix_cache = Some((now, mixes.clone()));
        mixes
    }

    /// S3 brain weight for one ranked row: share as-is for PAYG,
    /// negated for subscription (the core subscription-active
    /// partition sign), 1.0 for free (equal-share partition).
    /// Demoted/banned/unknown-price rows weigh 0 (excluded while
    /// any priced passer exists; banned rows are also dropped by
    /// the core used-up step).
    pub fn tier_rank_weight(row: &autorouter_core_impl::ranking::RankedCandidate) -> f64 {
        use autorouter_core_impl::ranking::RankClass;
        if row.share <= 0.0 || !row.share.is_finite() {
            return 0.0;
        }
        match row.class {
            RankClass::Free => 1.0,
            RankClass::Subscription => -row.share,
            RankClass::Payg => row.share,
        }
    }

    /// S3: rank every tier-wide tier (see `attach_share_fields`).
    /// Never crosses tiers; warm pin and incumbent ride
    /// `RankContext` so pin/hysteresis behaviour is the core rule's.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_tier_rankings(
        r_cfg: &RouterCfg,
        catalog: Option<&CatalogService>,
        go_ids: &[String],
        doc: Option<&Value>,
        book: Option<&PriceBook>,
        rows: &[crate::store::SuggestionRow],
        now_ms: u64,
        tier_wide: &[bool],
        token_mixes: &std::collections::HashMap<(String, String), crate::analytics::TokenMix>,
    ) -> Vec<TierRanking> {
        use autorouter_core_impl::ranking::{
            rank_within_tier, BalanceProfile, RankCandidate, RankClass, RankContext,
        };
        let providers_doc = doc.and_then(|d| d.get("providers"));
        let profile_s = doc
            .and_then(|d| {
                d.get("loadBalanceProfile")
                    .or_else(|| d.pointer("/duskrouter/loadBalanceProfile"))
            })
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let profile = if matches!(profile_s.as_str(), "failover" | "usage-first" | "capacity-first") {
            BalanceProfile::FailoverAccount
        } else {
            BalanceProfile::Balanced
        };
        // Per-candidate stats aggregated across ALL strata
        // (ranking review I2): rows are (role, tier, task_type,
        // candidate) groups; first-insert wins made a candidate's
        // stats depend on stratum order. Sum decayed counts and
        // weight per-clean costs by effective n (clean-weighted
        // where clean differs) so the aggregate is deterministic.
        let mut by_cand: HashMap<String, crate::store::SuggestionRow> = HashMap::new();
        for r in rows {
            if let Some(c) = r.candidate.as_deref() {
                let bare = c.split('#').next().unwrap_or(c).to_string();
                let e = by_cand.entry(bare).or_insert_with(|| {
                    // Clone a zeroed shell carrying identity only;
                    // every numeric field is summed below.
                    let mut s = r.clone();
                    s.n_total = 0;
                    s.n_attempts = 0;
                    s.effective_n = 0.0;
                    s.effective_clean = 0.0;
                    s.effective_cost = 0.0;
                    s.decayed_cost_per_clean = f64::NAN;
                    s.decayed_actual_per_clean = f64::NAN;
                    s.unknown_share = 0.0;
                    s
                });
                // Weight per-clean costs by effective_n BEFORE
                // overwriting the running total (0-weight rows
                // contribute nothing).
                let w = if r.effective_n.is_finite() && r.effective_n > 0.0 {
                    r.effective_n
                } else {
                    0.0
                };
                let wc = if r.effective_clean.is_finite() && r.effective_clean > 0.0 {
                    r.effective_clean
                } else {
                    0.0
                };
                let blend = |cur: f64, add: f64, weight: f64, add_weight: f64| -> f64 {
                    let cw = if cur.is_finite() { weight } else { 0.0 };
                    let aw = if add.is_finite() { add_weight } else { 0.0 };
                    if cw + aw <= 0.0 {
                        f64::NAN
                    } else if !cur.is_finite() {
                        add
                    } else if !add.is_finite() {
                        cur
                    } else {
                        (cur * cw + add * aw) / (cw + aw)
                    }
                };
                e.decayed_cost_per_clean =
                    blend(e.decayed_cost_per_clean, r.decayed_cost_per_clean, e.effective_n, w);
                e.decayed_actual_per_clean = blend(
                    e.decayed_actual_per_clean,
                    r.decayed_actual_per_clean,
                    e.effective_n,
                    w,
                );
                e.n_total += r.n_total;
                e.n_attempts += r.n_attempts;
                e.effective_n += if r.effective_n.is_finite() {
                    r.effective_n.max(0.0)
                } else {
                    0.0
                };
                e.effective_clean += if r.effective_clean.is_finite() {
                    r.effective_clean.max(0.0)
                } else {
                    0.0
                };
                e.effective_cost += if r.effective_cost.is_finite() {
                    r.effective_cost.max(0.0)
                } else {
                    0.0
                };
                // unknown_share is a share of n: weight by n_total.
                let unk_w = r.n_total.max(0) as f64;
                e.unknown_share = if e.n_total > 0 && unk_w > 0.0 {
                    let share = if r.unknown_share.is_finite() {
                        r.unknown_share.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    (e.unknown_share * (e.n_total as f64 - unk_w).max(0.0) + share * unk_w)
                        / e.n_total as f64
                } else {
                    e.unknown_share
                };
                let _ = wc;
            }
        }
        let mut out: Vec<TierRanking> = Vec::new();
        for ti in 0..4.min(r_cfg.tiers.len()) {
            if !tier_wide.get(ti).copied().unwrap_or(false) {
                continue;
            }
            let ladder = &r_cfg.tiers[ti];
            // Tier prior: decayed clean rate over the tier's rows.
            let (mut pn, mut pc) = (0.0f64, 0.0f64);
            for m in ladder {
                let bare = format!("{}/{}", m.provider, m.model);
                if let Some(r) = by_cand.get(&bare) {
                    if r.effective_n.is_finite() && r.effective_n > 0.0 {
                        pn += r.effective_n;
                        pc += r.effective_clean.clamp(0.0, r.effective_n);
                    }
                }
            }
            let prior = if pn > 0.0 { (pc / pn).clamp(0.0, 1.0) } else { 0.0 };
            // Median attempts-per-clean for cold prediction.
            let mut atts: Vec<f64> = Vec::new();
            for m in ladder {
                let bare = format!("{}/{}", m.provider, m.model);
                if let Some(r) = by_cand.get(&bare) {
                    if r.n_total > 0 && r.n_attempts > 0 {
                        atts.push((r.n_attempts as f64 / r.n_total as f64).max(1.0));
                    }
                }
            }
            atts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let median_att = if atts.is_empty() {
                1.25
            } else {
                atts[atts.len() / 2]
            };
            let mut candidates: Vec<RankCandidate> = Vec::new();
            for (pos, m) in ladder.iter().enumerate() {
                if catalog.as_deref().is_some_and(|c| !catalog_ref_eligible(c, m)) {
                    continue;
                }
                let ref_str = canon_ref(m);
                let bare = format!("{}/{}", m.provider, m.model);
                let entry = doc
                    .and_then(|d| d.get("usage"))
                    .and_then(|u| u.get(m.provider.as_str()));
                let fresh = entry.is_some_and(|e| meter_is_fresh(e, now_ms));
                let windows = entry.map(meter_windows_of).unwrap_or_default();
                let tightest = if fresh {
                    windows
                        .iter()
                        .filter(|w| w.remaining.is_finite())
                        .map(|w| w.remaining.clamp(0.0, 1.0))
                        .fold(None::<f64>, |acc, r| Some(acc.map_or(r, |m: f64| m.min(r))))
                } else {
                    None
                };
                let is_free =
                    allowance::is_free_ref_parts(&m.provider, &m.model, providers_doc);
                let is_sub = !is_free
                    && provider_is_subscription(
                        &m.provider,
                        catalog,
                        go_ids,
                        providers_doc,
                    );
                let class = if is_free {
                    RankClass::Free
                } else if is_sub {
                    RankClass::Subscription
                } else {
                    RankClass::Payg
                };
                let stat = by_cand.get(&bare);
                let (eff_n, eff_clean, unk) = match stat {
                    Some(r) => (
                        if r.effective_n.is_finite() { r.effective_n.max(0.0) } else { 0.0 },
                        if r.effective_clean.is_finite() {
                            r.effective_clean.max(0.0)
                        } else {
                            0.0
                        },
                        if r.unknown_share.is_finite() {
                            r.unknown_share.clamp(0.0, 1.0)
                        } else {
                            0.0
                        },
                    ),
                    None => (0.0, 0.0, 0.0),
                };
                let plan = plan_of(doc, entry, &m.provider);
                let kind = catalog.and_then(|c| c.connection_kind(&m.provider));
                // No catalog installed (tests/direct adapter): infer the
                // kind from the allowance providers entry so plan-seeded
                // weights and accumulating flags still resolve.
                let kind = kind.or_else(|| {
                    let prov = doc
                        .and_then(|d| d.get("providers"))
                        .and_then(|p| p.get(&m.provider))?;
                    if crate::connections::allowance_provider_is_go(&m.provider, Some(prov)) {
                        Some(crate::connections::ConnectionKind::OpenCodeGo)
                    } else {
                        let ty = prov
                            .get("type")
                            .or_else(|| prov.get("connectionType"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        match crate::connections::ConnectionKind::parse(ty) {
                            crate::connections::ConnectionKind::OpenDesign => {
                                Some(crate::connections::ConnectionKind::OpenDesign)
                            }
                            _ => None,
                        }
                    }
                });
                let (typed_cap, typed_price) = typed_overrides(doc, &m.provider);
                let pred = predicted_cost_per_clean_over(
                    book,
                    &m.provider,
                    &m.model,
                    class,
                    &plan,
                    kind,
                    median_att,
                    12_000,
                    typed_cap,
                    typed_price,
                    token_mixes.get(&(m.provider.clone(), m.model.split('#').next().unwrap_or(&m.model).to_string())),
                );
                let obs = stat.and_then(|r| observed_base_per_attempt(r));
                // B1: observed costs must be plan-effective too. The
                // rollup ledger is list-basis (`decayed_cost_per_clean`)
                // unless an actual ledger exists; apply the same
                // subscription factor as the predicted leg so both legs
                // share one basis. PAYG factor is 1.0; unknown plan /
                // unknown price keeps the list figure (never invented
                // zero), matching the pre-B1 blend for unpriced rows.
                let obs = obs.map(|o| {
                    if is_free {
                        o
                    } else {
                        match class {
                            RankClass::Subscription => {
                                match subscription_factor_over(book.unwrap_or(&PriceBook::default()), &m.provider, &m.model, &plan, kind, typed_cap, typed_price) {
                                    Some(f) if f.is_finite() => o * f,
                                    _ => o,
                                }
                            }
                            _ => o,
                        }
                    }
                });
                let base = blend_base(obs, pred, eff_clean, is_free);
                candidates.push(RankCandidate {
                    ref_str,
                    ladder_pos: pos,
                    class,
                    base_cost_per_clean: base,
                    eff_n,
                    eff_clean,
                    unknown_share: unk,
                    meter_fresh: fresh,
                    tightest_remaining: tightest,
                    windows,
                    // Go/OpenDesign kinds accumulate against a monthly
                    // pool (short windows inside it); TTL stickiness is
                    // stamped below from the router `ttlTable`.
                    accumulates_monthly: matches!(
                        kind,
                        Some(crate::connections::ConnectionKind::OpenCodeGo
                            | crate::connections::ConnectionKind::OpenDesign)
                    ),
                });
            }
            if candidates.is_empty() {
                continue;
            }
            // Incumbent = ladder head among candidates (first
            // eligible rung); warm pin unknown at stamp time (the
            // brain's pin stays authoritative via core pin logic).
            let incumbent_pos = candidates.first().map(|c| c.ladder_pos);
            let rctx = RankContext {
                tier_prior_clean: prior,
                incumbent_pos,
                now_ms: now_ms as i64,
                profile,
            };
            let ranked = rank_within_tier(&candidates, &rctx);
            out.push(TierRanking {
                tier_idx: ti,
                rows: ranked,
                candidates,
            });
        }
        out
    }

    /// Starting weight for one subscription (provider, model) from
    /// its selected plan's per-model allowance, before any usage is
    /// observed: `1 / factor` where `factor = fee / included usage`
    /// (how much of that model the plan buys). `None` when the plan
    /// is unset or the price/allowance is unknown — callers keep
    /// today's behaviour, never invent a plan.
    fn plan_start_weight(
        g: &ShareInner,
        book: Option<&PriceBook>,
        doc: &Value,
        provider: &str,
        model: &str,
    ) -> Option<f64> {
        let book = book?;
        let prov = doc.get("providers").and_then(|p| p.get(provider))?;
        let plan = prov.get("plan").and_then(Value::as_str).unwrap_or("").trim();
        if plan.is_empty() {
            return None;
        }
        let kind = g
            .catalog
            .as_ref()
            .and_then(|c| c.connection_kind(provider))
            .or_else(|| {
                if crate::connections::allowance_provider_is_go(provider, Some(prov)) {
                    Some(crate::connections::ConnectionKind::OpenCodeGo)
                } else {
                    let ty = prov
                        .get("type")
                        .or_else(|| prov.get("connectionType"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    match crate::connections::ConnectionKind::parse(ty) {
                        crate::connections::ConnectionKind::OpenDesign => {
                            Some(crate::connections::ConnectionKind::OpenDesign)
                        }
                        _ => None,
                    }
                }
            });
        let (typed_cap, typed_price) = typed_overrides(Some(doc), provider);
        let f = subscription_factor_over(book, provider, model, plan, kind, typed_cap, typed_price)?;
        if f.is_finite() && f > 0.0 {
            Some(1.0 / f)
        } else {
            None
        }
    }

    /// Seed starting weights for every group model of `provider`
    /// from its plan allowance (no/stale meter path). Exhausted or
    /// rate-limited fresh meters never reach here (handled by the
    /// meter path with weight 0).
    #[allow(clippy::too_many_arguments)]
    fn seed_plan_weights(
        g: &ShareInner,
        book: Option<&PriceBook>,
        doc_ref: &Value,
        provider: &str,
        groups: &[Vec<Vec<String>>],
        _now_ms: u64,
        raw: &mut HashMap<String, f64>,
        weights_obj: &mut Map<String, Value>,
    ) {
        let mut seen_models: HashSet<String> = HashSet::new();
        for bare in groups.iter().flatten().flatten() {
            let Some((p, rest)) = bare.split_once('/') else { continue };
            if p != provider {
                continue;
            }
            let model = rest.split('#').next().unwrap_or(rest).to_string();
            seen_models.insert(model);
        }
        for model in seen_models {
            if let Some(w) = Self::plan_start_weight(g, book, doc_ref, provider, &model)
                .filter(|w| w.is_finite() && *w > 0.0)
            {
                let bare = format!("{provider}/{model}");
                raw.insert(bare.clone(), w);
                weights_obj.insert(bare, json!(w));
            }
        }
    }

    /// Attach the five share fields to `event` (mutates only `event` and
    /// the tracker counters). Shadow parity: emitted fields are real in
    /// every mode; *core itself* forces equal `1.0` weights in Shadow
    /// (`build_input`), so Shadow previews are never skewed here.
    fn attach_share_fields(
        &self,
        event: &mut Value,
        r_cfg: &RouterCfg,
        router_label: &str,
        now_ms: u64,
        warm_pin: Option<ModelRef>,
    ) {
        let catalog = lock(&self.share.inner).catalog.clone();
        // Expanded siblings must weigh too: run the same expansion
        // run_events applies before the brain sees the config.
        let expanded;
        let r_cfg_view = if self.share.go_expansion().0 {
            let mut synthetic = Config::default();
            synthetic.default_router = r_cfg.clone();
            expanded = self.expand_go_siblings(&synthetic).default_router;
            &expanded
        } else {
            r_cfg
        };
        let mut groups = Self::share_groups_of(r_cfg_view, catalog.as_deref());
        let _ = warm_pin;
        // Cost-first ranking BEFORE the share lock is held for
        // writing (helpers read inner state; re-locking while held
        // would deadlock).
        let mut pre_ranked = self.live_rankings(r_cfg_view, now_ms);
        // B1: ungrouped models need stamped costs too, or the core
        // cheapest-in-tier pick has nothing to price them with.
        // live_rankings only runs with ranking inputs; without a
        // priced catalog book there is nothing honest to stamp.
        // B1b: the costs-only gate is GONE — a ranked order stamps
        // even when no priced candidate exists (an unpriced plan
        // model must still out-rank a priced payg model), and the
        // core event carries `tierRankings` again so the fresh
        // pick follows that order (see `attach_share_fields`).
        if pre_ranked.0.is_empty() && pre_ranked.1.is_empty() {
            if let Some(book) = self.share.effective_book() {
                let mut fallback: Map<String, Value> = Map::new();
                for ladder in &r_cfg_view.tiers {
                    for m in ladder {
                        let bare = format!("{}/{}", m.provider, m.model);
                        if let Some(p) = book.core_cost_per_1k(&m.provider, &m.model.split('#').next().unwrap_or(&m.model), 12_000) {
                            if p.is_finite() && p >= 0.0 {
                                fallback.entry(bare).or_insert_with(|| json!(p));
                            }
                        }
                    }
                }
                if !fallback.is_empty() {
                    pre_ranked.1 = fallback;
                }
            }
        }
        // D1: one effective-book resolution (stamped else catalog)
        // feeds the day-one/stale seed weights below; resolved
        // before the lock because the resolver locks `inner`.
        let eff_book = self.share.effective_book();
        let mut g = lock(&self.share.inner);

        // Per-provider meter weights (`"provider/model"`; bare `"provider"`
        // only when Go-split is on, §7.6).
        let mut weights_obj = Map::new();
        let mut raw: HashMap<String, f64> = HashMap::new();
        let doc = g.allowance.clone();
        if let Some(doc_ref) = doc.as_ref() {
            let usage = doc_ref.get("usage").and_then(Value::as_object);
            let mut providers_in_groups: HashSet<String> = HashSet::new();
            for group in groups.iter().flatten().flatten() {
                if let Some((p, _)) = group.split_once('/') {
                    providers_in_groups.insert(p.to_string());
                }
            }
            for provider in &providers_in_groups {
                let entry_opt = usage.and_then(|u| u.get(provider));
                let Some(entry) = entry_opt else {
                    // No meter yet: seed the starting weight from the
                    // selected plan's per-model allowance (before any
                    // usage is observed). Unknown plan/price keeps
                    // today's behaviour (no weight, never invented).
                    Self::seed_plan_weights(
                        &g,
                        eff_book.as_deref(),
                        doc_ref,
                        provider,
                        &groups,
                        now_ms,
                        &mut raw,
                        &mut weights_obj,
                    );
                    continue;
                };
                if !meter_is_fresh(entry, now_ms) {
                    Self::seed_plan_weights(
                        &g,
                        eff_book.as_deref(),
                        doc_ref,
                        provider,
                        &groups,
                        now_ms,
                        &mut raw,
                        &mut weights_obj,
                    );
                    continue;
                }
                let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
                let exhausted = status == "exhausted" || status == "rate_limited";
                let provider_weight = if exhausted {
                    Some(0.0)
                } else {
                    // Balanced: tightest window limits (weekly AND
                    // monthly both count), with the soon-expiring
                    // preference — unused allowance about to reset
                    // is served first, still capped by the tightest
                    // window (core `balanced_headroom_weight`).
                    allowance::balanced_headroom_weight(entry, now_ms as i64)
                        .map(|t| t * allowance::plan_scale_for(doc_ref, provider))
                };
                // Per-ref models in groups for this provider.
                let mut seen_models: HashSet<String> = HashSet::new();
                for bare in groups.iter().flatten().flatten() {
                    let Some((p, rest)) = bare.split_once('/') else { continue };
                    if p != provider.as_str() {
                        continue;
                    }
                    let model = rest.split('#').next().unwrap_or(rest).to_string();
                    seen_models.insert(model);
                }
                // Go-split members (providers in the go set): per-ref
                // weight is `go_share_weights(...).get(provider)` — the
                // tightest-window x profile value — NOT
                // `allowance::ref_weight_for`, which now takes the same
                // plain tightest-window minimum (`go_headroom` no longer
                // scales weekly/monthly, so both paths see the same min).
                // `ref_weight_for` only backs non-Go / split-off weights.
                let go_w_for_model = |model: &str| {
                    crate::connections::go_share_weights(
                        doc_ref,
                        model,
                        g.go_limits.as_ref(),
                        now_ms as i64,
                    )
                    .get(provider)
                    .copied()
                };
                for model in seen_models {
                    let rw = if exhausted {
                        Some(0.0)
                    } else if g.go_split {
                        go_w_for_model(&model)
                            .or(provider_weight)
                    } else {
                        allowance::ref_weight_for(
                            doc_ref,
                            provider,
                            entry,
                            &model,
                            g.go_limits.as_ref(),
                            now_ms as i64,
                        )
                        .map(|w| {
                            // Carry the expiry preference through the
                            // per-model factor: scale the plain
                            // tightest-window weight by the balanced
                            // boost ratio (never shrinks a weight).
                            let plain = allowance::tightest_remaining(entry).unwrap_or(0.0);
                            let boosted = allowance::balanced_headroom_weight(entry, now_ms as i64)
                                .unwrap_or(plain);
                            if plain > 0.0 && boosted > plain {
                                w * (boosted / plain)
                            } else {
                                w
                            }
                        })
                        .or(provider_weight)
                    };
                    if let Some(w) = rw.filter(|w| w.is_finite()) {
                        let bare = format!("{provider}/{model}");
                        raw.insert(bare.clone(), w);
                        weights_obj.insert(bare, json!(w));
                    }
                    // Bare `"provider"` key only under Go-split. The weight
                    // comes from the shared `connections::go_share_weights`
                    // seam for Go accounts; for non-Go group members it
                    // falls back to the same tightest*planScale provider
                    // weight core reads via `weights[provider]` (present
                    // key only while the split switch is on).
                    if g.go_split {
                        let go_w = crate::connections::go_share_weights(
                            doc_ref,
                            &model,
                            g.go_limits.as_ref(),
                            now_ms as i64,
                        );
                        let w = go_w
                            .get(provider)
                            .copied()
                            .or(provider_weight)
                            .filter(|w| w.is_finite());
                        if let Some(w) = w {
                            raw.insert(provider.clone(), w);
                            weights_obj.insert(provider.clone(), json!(w));
                        }
                    }
                }
            }
        }

        // W2 defect 2 + cost-first (Task B): in a MIXED group (at
        // least one subscription-kind member AND at least one
        // pay-as-you-go member), subscription-kind members stamp
        // NEGATIVE weights (core subscription-active partition;
        // magnitude = fresh tightest×planScale when measured, else
        // 1.0) so they always beat pay-as-you-go while active, and
        // payg members keep positive weights. Fresh-exhausted stays
        // unsigned 0.0 (payg pool, banned by core step 1).
        // All-subscription groups (Go-vs-Go sharing) and non-subscription
        // synthesis are byte-identical to before (smart-move and the
        // unread-Go-excluded contracts read unsigned magnitudes).
        {
            let providers_doc = doc.as_ref().and_then(|d| d.get("providers"));
            let is_free_bare = |p: &str, m: &str| allowance::is_free_ref_parts(p, m, providers_doc);
            let sub_ids = subscription_kind_ids(
                &groups,
                catalog.as_deref(),
                g.go_ids.as_slice(),
                providers_doc,
            );
            // Per-group mixed flags: groups index [tier][gi].
            let mut mixed_group: Vec<Vec<bool>> = Vec::with_capacity(groups.len());
            for tier_groups in &groups {
                let mut flags: Vec<bool> = Vec::with_capacity(tier_groups.len());
                for group in tier_groups {
                    let mut has_sub = false;
                    let mut has_payg = false;
                    for norm in group {
                        let Some((p, rest)) = norm.split_once('/') else { continue };
                        let m = rest.split('#').next().unwrap_or(rest);
                        if is_free_bare(p, m) {
                            continue; // free partition sits above both
                        }
                        if sub_ids.contains(p) {
                            has_sub = true;
                        } else {
                            has_payg = true;
                        }
                    }
                    flags.push(has_sub && has_payg);
                }
                mixed_group.push(flags);
            }
            let in_mixed = |p: &str, m: &str| -> bool {
                let bare = format!("{p}/{m}");
                for (ti, tier_groups) in groups.iter().enumerate() {
                    for (gi, group) in tier_groups.iter().enumerate() {
                        if mixed_group[ti][gi]
                            && group
                                .iter()
                                .any(|r| r.split('#').next().unwrap_or(r.as_str()) == bare)
                        {
                            return true;
                        }
                    }
                }
                false
            };
            let usage_keys: HashSet<&str> = doc
                .as_ref()
                .and_then(|d| d.get("usage"))
                .and_then(Value::as_object)
                .map(|u| u.keys().map(String::as_str).collect())
                .unwrap_or_default();
            let mut synthesized: Vec<(String, String, f64)> = Vec::new();
            for norm in groups.iter().flatten().flatten() {
                let Some((p, rest)) = norm.split_once('/') else { continue };
                let model = rest.split('#').next().unwrap_or(rest).to_string();
                let bare = format!("{p}/{model}");
                if raw.contains_key(&bare) {
                    continue;
                }
                // Mixed-group subscription member with no FRESH meter
                // (absent or stale): active partition at the MEASURED
                // AVERAGE magnitude of fresh siblings in its groups
                // (never the old flat 1.0, which double-weighted an
                // unknown twin). No measured sibling: 1.0 (equal
                // split). Stale-but-not-exhausted stays ACTIVE;
                // fresh-exhausted was stamped 0.0 above.
                if sub_ids.contains(p) && in_mixed(p, &model) && !is_free_bare(p, &model) {
                    let mut sum = 0.0f64;
                    let mut n = 0usize;
                    for tier_groups in groups.iter() {
                        for group in tier_groups {
                            if !group.iter().any(|r| r.split('#').next().unwrap_or(r.as_str()) == bare) { continue; }
                            for r in group {
                                let Some((rp, rrest)) = r.split_once('/') else { continue };
                                let rm = rrest.split('#').next().unwrap_or(rrest);
                                let rbare = format!("{rp}/{rm}");
                                if rbare == bare || is_free_bare(rp, rm) { continue; }
                                if let Some(w) = raw.get(&rbare).filter(|w| w.is_finite() && **w != 0.0) { sum += w.abs(); n += 1; }
                            }
                        }
                    }
                    let mag = if n > 0 { sum / n as f64 } else { 1.0 };
                    synthesized.push((bare, p.to_string(), -mag));
                    continue;
                }
                if usage_keys.contains(p) {
                    continue;
                }
                // Go accounts never get a synthesized positive
                // weight: unread or stale usage = unknown, and the
                // brain defaults a missing weight to 1.0, so stamp
                // an explicit 0 (no shared traffic; each account's
                // own fresh usage only).
                if g.go_ids.iter().any(|id| id == p) {
                    synthesized.push((bare, p.to_string(), 0.0));
                    continue;
                }
                // Unknown non-subscription member (no usage entry):
                // measured average of fresh group siblings, so shown
                // shares equal served shares; configured sibling
                // weight only when nothing measured exists.
                let mut sum = 0.0f64;
                let mut n = 0usize;
                for tier_groups in groups.iter() {
                    for group in tier_groups {
                        if !group.iter().any(|r| r.split('#').next().unwrap_or(r.as_str()) == bare) { continue; }
                        for r in group {
                            let Some((rp, rrest)) = r.split_once('/') else { continue };
                            let rm = rrest.split('#').next().unwrap_or(rrest);
                            let rbare = format!("{rp}/{rm}");
                            if rbare == bare { continue; }
                            if let Some(w) = raw.get(&rbare).filter(|w| w.is_finite() && **w != 0.0) { sum += w.abs(); n += 1; }
                        }
                    }
                }
                let w = if n > 0 {
                    sum / n as f64
                } else {
                    g.sibling_weights.get(p).copied().filter(|w| w.is_finite() && *w > 0.0).unwrap_or(1.0)
                };
                synthesized.push((bare, p.to_string(), w));
            }
            for (bare, _p, w) in synthesized {
                raw.insert(bare.clone(), w);
                weights_obj.insert(bare, json!(w));
            }
            // Measured subscription members in MIXED groups: flip fresh
            // positive weights negative (partition membership); the
            // magnitude keeps driving deficit RR inside the partition.
            // Exhausted (0.0)/non-finite stay unsigned; free refs keep
            // the free partition in core regardless of sign.
            for (bare, w) in raw.clone().iter() {
                let Some((p, m)) = bare.split_once('/') else { continue };
                if !sub_ids.contains(p) || !in_mixed(p, m) || is_free_bare(p, m) {
                    continue;
                }
                if w.is_finite() && *w > 0.0 {
                    let neg = -*w;
                    raw.insert(bare.clone(), neg);
                    weights_obj.insert(bare.clone(), json!(neg));
                }
            }
        }

        // Free refs (kind override wins; else opencode / `-free`).
        let providers_doc = doc.as_ref().and_then(|d| d.get("providers"));
        let mut free_refs: Vec<String> = Vec::new();
        let mut seen_free: HashSet<String> = HashSet::new();
        let mut stamp_free = |norm: &str| {
            let Some((p, rest)) = norm.split_once('/') else { return };
            let model = rest.split('#').next().unwrap_or(rest);
            if allowance::is_free_ref_parts(p, model, providers_doc)
                && seen_free.insert(norm.to_string())
            {
                free_refs.push(norm.to_string());
            }
        };
        for norm in groups.iter().flatten().flatten() {
            stamp_free(norm);
        }
        // Ungrouped lone rungs too (B-RR3-1): a free model in no share
        // group must still be known-free to core, else decide's
        // low-plan skip can ban it and serve a paid witness.
        for ladder in r_cfg_view.tiers.iter() {
            for m in ladder {
                stamp_free(&canon_ref(m));
            }
        }
        let free_set: HashSet<&str> = free_refs.iter().map(String::as_str).collect();

        // Counters/served with eligible-set reset (`index.ts:2186-2198`).
        let mut counters_obj = Map::new();
        let mut served_obj = Map::new();
        for (ti, tier_groups) in groups.iter().enumerate() {
            for (gi, group) in tier_groups.iter().enumerate() {
                let wire_key = format!("{ti}.{gi}");
                let internal = group_internal_key(router_label, ti, gi);
                let mut eligible: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
                for r in group {
                    let p = r.split_once('/').map(|(p, _)| p).unwrap_or("");
                    if p.is_empty() {
                        continue;
                    }
                    let bare = r.split('#').next().unwrap_or(r.as_str());
                    let w_ok = raw
                        .get(bare)
                        .or_else(|| raw.get(p))
                        .is_some_and(|w| w.is_finite() && *w > 0.0);
                    if w_ok || free_set.contains(r.as_str()) {
                        eligible.insert(p.to_string());
                    }
                }
                let sig_vec: Vec<String> = eligible.iter().cloned().collect();
                let sig = sig_vec.join("\n");
                if g.eligible_by_group.get(&internal).map(String::as_str) != Some(sig.as_str()) {
                    g.eligible_by_group.insert(internal.clone(), sig);
                    // W2 defect 2: drop only departed providers' counters
                    // (index.ts:2186-2198 intent) — the old whole-map
                    // remove wiped every credit on any sig flip, so the
                    // deficit pick reverted to the ladder head forever.
                    let eligible_now: HashSet<&str> =
                        sig_vec.iter().map(String::as_str).collect();
                    if let Some(by_p) = g.served_by_group.get_mut(&internal) {
                        by_p.retain(|p, _| eligible_now.contains(p.as_str()));
                    }
                    if g.served_by_group
                        .get(&internal)
                        .map(|m| m.is_empty())
                        .unwrap_or(false)
                    {
                        g.served_by_group.remove(&internal);
                    }
                }
                if let Some(by_p) = g.served_by_group.get(&internal).cloned() {
                    let mut total = 0.0f64;
                    for (p, n) in &by_p {
                        served_obj.insert(format!("{wire_key}|{p}"), json!(n));
                        total += n;
                    }
                    if total > 0.0 {
                        counters_obj.insert(wire_key, json!(total));
                    }
                }
            }
        }


        // Per-plan headroom (fresh tightest-remaining per provider in this
        // router's ladders): the core decide rung-skip reads this to move
        // new work off a nearly-empty plan (<10%) to a healthier rung.
        // Stale/unknown plans are absent (never near-empty by default).
        let mut usage_weights = Map::new();
        {
            let mut seen_prov: HashSet<String> = HashSet::new();
            for ladder in r_cfg.tiers.iter() {
                for m in ladder {
                    if !seen_prov.insert(m.provider.clone()) { continue; }
                    let Some(entry) = doc.as_ref().and_then(|d| d.get("usage")).and_then(|u| u.get(m.provider.as_str())) else { continue; };
                    if !meter_is_fresh(entry, now_ms) { continue; }
                    let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
                    if status == "exhausted" || status == "rate_limited" {
                        usage_weights.insert(m.provider.clone(), json!(0.0));
                    } else if let Some(t) = allowance::balanced_headroom_weight(entry, now_ms as i64) {
                        usage_weights.insert(m.provider.clone(), json!(t.min(allowance::tightest_remaining(entry).unwrap_or(t))));
                    }
                }
            }
        }

        // Cost-first (balanced = default): live tierRankings carry
        // the real ranking (which provider is first and why), and
        // shareCosts carries per-ref effective costs (cache included,
        // measured when enough data, else marked estimate) the core
        // brain reads for same-model cheapest-first picks. Unknown
        // plan = absent (today's behaviour, never $0).
        let (ranked_json, share_costs) = pre_ranked;

        // Dynamic Weighting: stamp the effective unchecked
        // providers (Auto-group off) and switch-away point for the
        // active profile so core decide applies them. Sharing off
        // keeps today's unweighted behaviour (no group pick).
        // Unchecked providers are also filtered out of the share
        // groups here: never a source or target of grouping.
        let dw_profile = doc
            .as_ref()
            .map(|d| crate::connections::load_balance_profile_for_doc_pub(d))
            .unwrap_or("balanced");
        let dw = doc
            .as_ref()
            .map(|d| crate::connections::dw_settings_for(d, dw_profile))
            .unwrap_or_else(|| crate::connections::dw_settings_for(&json!({}), dw_profile));

        // Unchecked providers never group: drop their refs from
        // every group (manual tier entries stay; the pick rule
        // still blocks same-model buys elsewhere when they spend).
        let unchecked: Vec<String> = doc
            .as_ref()
            .map(|d| crate::connections::unchecked_providers_in_doc(d))
            .unwrap_or_default();
        let groups: Vec<Vec<Vec<String>>> = groups
            .into_iter()
            .map(|tier| {
                tier.into_iter()
                    .map(|group| {
                        group
                            .into_iter()
                            .filter(|r| {
                                let p = r.split_once('/').map(|(p, _)| p).unwrap_or("");
                                !unchecked.iter().any(|u| u == p)
                            })
                            .collect::<Vec<String>>()
                    })
                    .filter(|group| group.len() >= 2)
                    .collect()
            })
            .collect();

        let Some(obj) = event.as_object_mut() else { return };
        if dw.sharing {
            if !unchecked.is_empty() {
                obj.insert("uncheckedProviders".into(), json!(unchecked));
            }
            // I7: stamp last-resort providers — only those both
            // marked AND ticked (groupable). Marked-but-unticked
            // providers never group, so the flag would be inert.
            if dw.auto_group {
                if let Some(marked) = &dw.last_resort_providers {
                let doc_ref = doc.clone().unwrap_or_else(|| json!({}));
                let lr: Vec<String> = marked
                    .iter()
                    .filter(|p| crate::connections::auto_group_checked_in_doc(&doc_ref, p))
                    .cloned()
                    .collect();
                if !lr.is_empty() {
                    obj.insert("lastResortProviders".into(), json!(lr));
                }
                }
            }
            obj.insert("switchAway".into(), json!(dw.switch_away));
            // Order within a tier ("cheapest" vs "order"): only an
            // explicit my-order must reach the core pick; cheapest
            // is the core default, so absent means cheapest.
            if dw.order == "order" {
                obj.insert("tierOrderCheapest".into(), json!(false));
            }
        }
        obj.insert("usageWeights".into(), Value::Object(usage_weights));
        obj.insert("shareTierGroups".into(), json!(groups));
        obj.insert("shareWeights".into(), Value::Object(weights_obj));
        obj.insert("shareCosts".into(), Value::Object(share_costs));
        obj.insert("shareFreeRefs".into(), json!(free_refs));
        obj.insert("shareCounters".into(), Value::Object(counters_obj));
        obj.insert("shareServed".into(), Value::Object(served_obj));
        obj.insert("tierRankings".into(), json!(ranked_json));
    }

    /// B3: stamp the router share fields for one grouped model's
    /// members as a synthetic single-tier router (tier 0, one share
    /// group in member order). The direct grouped walk feeds these
    /// exact fields to core `choose_rung_share_dw`, so grouped-name
    /// requests get the router's partition (free > included >
    /// pay-as-you-go), cheapest-first `shareCosts` with the same
    /// switch-away spill, and the same unchecked-provider rules.
    /// Member order is the walk's failover order; `attach_share_fields`
    /// re-derives groups of <2 away, so a lone member returns the
    /// untouched event.
    pub fn direct_group_event(
        &self,
        members: &[(String, String)],
        now_ms: u64,
    ) -> Value {
        let mut r_cfg = RouterCfg::default();
        r_cfg.tiers[0] = members
            .iter()
            .map(|(provider, model)| ModelRef {
                provider: provider.clone(),
                model: model.clone(),
                variant: None,
                cost_per_1k: None,
            })
            .collect();
        r_cfg.share_groups[0] = vec![r_cfg.tiers[0].clone()];
        let mut ev = json!({"type": "direct-group"});
        self.attach_share_fields(&mut ev, &r_cfg, "direct-group", now_ms, None);
        ev
    }

    /// Live tierRankings JSON for the explain/record surface.
    /// Same engine the weights view mirrors; empty when no ranking
    /// inputs exist (today's inert behaviour preserved).
    fn live_rankings(&self, r_cfg: &RouterCfg, now_ms: u64) -> (Vec<Value>, Map<String, Value>) {
        if !self.has_ranking_inputs(now_ms) {
            return (Vec::new(), Map::new());
        }
        let (catalog, go_ids, allowance) = {
            let g = lock(&self.share.inner);
            (
                g.catalog.clone(),
                g.go_ids.clone(),
                g.allowance.clone(),
            )
        };
        let rows = self.ranking_rows_cached(now_ms);
        let mixes = self.token_mixes_cached();
        // B1/D1: one effective-book resolver (stamped else live
        // catalog snapshot): production wires only catalog +
        // ranking store (lib.rs), never set_price_book, so startup,
        // reload and price refresh land with no extra wiring.
        let eff_book = self.share.effective_book();
        let book_ref: Option<&PriceBook> = eff_book.as_deref();
        let tier_wide = vec![true, true, true, true];
        let rankings = Self::compute_tier_rankings(
            r_cfg,
            catalog.as_deref(),
            &go_ids,
            allowance.as_ref(),
            book_ref,
            &rows,
            now_ms,
            &tier_wide,
            &mixes,
        );
        let mut out = Vec::new();
        let mut costs = Map::new();
        for r in &rankings {
            for row in &r.rows {
                out.push(json!({
                    "tier": autorouter_core_impl::config::TIER_NAMES.get(r.tier_idx).copied().unwrap_or(""),
                    "ref": row.ref_str,
                    "ladderPos": row.ladder_pos,
                    "class": match row.class {
                        autorouter_core_impl::ranking::RankClass::Free => "free",
                        autorouter_core_impl::ranking::RankClass::Subscription => "subscription",
                        autorouter_core_impl::ranking::RankClass::Payg => "payg",
                    },
                    "ecpc": row.ecpc,
                    "s": row.s,
                    "atRisk": row.at_risk,
                    "share": row.share,
                    "gatePass": row.gate_pass,
                    "demoted": row.demoted,
                    "banned": row.banned,
                    "reason": row.reason,
                }));
                if let Some(ecpc) = row.ecpc.filter(|v| v.is_finite() && *v >= 0.0) {
                    let bare = row.ref_str.split('#').next().unwrap_or(&row.ref_str);
                    costs.entry(bare.to_string()).or_insert_with(|| json!(ecpc));
                }
            }
        }
        (out, costs)
    }

    // -- shared event builder --

    /// Shared builder: every brain event carries `now,sessionID,router`
    /// plus the five share fields (§7.6 / §7.10). `extra` fields win on
    /// conflict except the base/share fields always refresh.
    pub fn build_event(
        &self,
        state: &State,
        cfg: &Config,
        ctx: &SessionContext,
        kind: &str,
        extra: Value,
        now_ms: u64,
    ) -> Value {
        let (r_cfg, label) = resolved_router(cfg, ctx, state);
        let mut ev = json!({
            "type": kind,
            "now": now_ms,
            "router": label,
        });
        if let Some(sid) = &ctx.session_id {
            ev["sessionID"] = json!(sid);
        }
        if let Some(extra_obj) = extra.as_object().cloned() {
            if let Some(base) = ev.as_object_mut() {
                for (k, v) in extra_obj {
                    base.insert(k, v);
                }
            }
        }
        let warm_pin = if pin_is_warm(cfg, ctx, state, now_ms) {
            state.last_ref.clone()
        } else {
            None
        };
        self.attach_share_fields(&mut ev, r_cfg, &label, now_ms, warm_pin);
        ev
    }

    /// `prompt` event object (§7.6/§7.4) for `Primary`/`PostCompaction`.
    pub fn prompt_event_json(
        &self,
        state: &State,
        cfg: &Config,
        ctx: &SessionContext,
        ana: &RequestAnalysis,
        verdict: &TierVerdict,
        now_ms: u64,
    ) -> Value {
        let (_r_cfg, label) = resolved_router(cfg, ctx, state);
        let picker = picker_model(&label, _r_cfg);
        let mut extra = json!({
            "current": {"provider": "autorouter", "model": picker},
            "prompt": ana.tier_ctx.ask.clone(),
            "contextTokens": ana.estimated_input_tokens,
            "jev": self.jev_object_pinned(ana, verdict, state),
        });
        let _ = &mut extra;
        self.build_event(state, cfg, ctx, "prompt", extra, now_ms)
    }

    /// `tool_result` event object for one `ToolResultSig` (§7.4).
    pub fn tool_result_event_json(
        &self,
        state: &State,
        cfg: &Config,
        ctx: &SessionContext,
        ana: &RequestAnalysis,
        sig: &ToolResultSig,
        now_ms: u64,
    ) -> Value {
        let (r_cfg, label) = resolved_router(cfg, ctx, state);
        let picker = picker_model(&label, r_cfg);
        let input: Value = serde_json::from_str(&sig.args_json)
            .unwrap_or_else(|_| Value::String(sig.args_json.clone()));
        let mut extra = json!({
            "current": {"provider": "autorouter", "model": picker},
            "contextTokens": ana.estimated_input_tokens,
            "tool": sig.tool.clone(),
            "input": input,
            "callSignature": sig.signature.clone(),
            "failed": sig.failed,
            "expectedFailure": sig.expected_failure,
        });
        // Omit errorKind entirely when there is no real kind — never
        // forward a generic "failed" (core would merge bare failures).
        if let Some(kind) = &sig.error_kind {
            if !kind.trim().is_empty() {
                extra["errorKind"] = json!(kind);
            }
        }
        self.build_event(state, cfg, ctx, "tool_result", extra, now_ms)
    }

    /// Every event JSON `step` will feed `run_step` (pure except share
    /// counters reset on eligible change; `state` is never mutated).
    /// Exposed so tests can prove `step_json` parity on the *exact* bytes.
    pub fn build_step_events(
        &self,
        state: &State,
        cfg: &Config,
        ctx: &SessionContext,
        ana: &RequestAnalysis,
        verdict: &TierVerdict,
        now_ms: u64,
    ) -> Vec<Value> {
        match ana.purpose {
            Purpose::Primary | Purpose::PostCompaction => {
                vec![self.prompt_event_json(state, cfg, ctx, ana, verdict, now_ms)]
            }
            Purpose::ToolLoop => ana
                .new_tool_results
                .iter()
                .map(|sig| self.tool_result_event_json(state, cfg, ctx, ana, sig, now_ms))
                .collect(),
            Purpose::Title | Purpose::Compaction => Vec::new(),
        }
    }

    /// B47 unjudged-ask pin keep: a None-heuristic verdict means NO judge
    /// ran for this ask (boundary gate / heuristic screen decided to keep
    /// the session model). Sending that upward would re-run the core
    /// heuristic re-pick and can move a live session to another account
    /// mid-turn, losing its prompt cache. Instead the prompt event carries
    /// the pinned tier as a one-hot `jev` object (from_server=false, so
    /// the core COMPLEX floor never engages) — the brain then holds the
    /// warm pin. Cold pins likewise keep their ref: no heuristic re-pick
    /// ever moves an unjudged ask. Judged verdicts (Server/Coalesced) and
    /// the api-preview path (no pin) keep the historical `null` behavior.
    fn jev_object_pinned(&self, ana: &RequestAnalysis, verdict: &TierVerdict, state: &State) -> Value {
        let obj = self.jev_object(ana, verdict);
        if !obj.is_null() {
            return obj;
        }
        let unjudged = !matches!(verdict.source, JevSource::Server | JevSource::Coalesced);
        if !unjudged {
            return obj;
        }
        let Some(pin) = state.last_ref.as_ref() else {
            return obj;
        };
        let Some(tier_name) = state.tier.as_deref().filter(|t| !t.trim().is_empty()) else {
            return obj;
        };
        let pin_tier = Tier::from_label(tier_name);
        let _ = pin;
        match pin_tier {
            Some(t) => {
                let idx = match t {
                    Tier::Simple => 0,
                    Tier::Medium => 1,
                    Tier::Complex => 2,
                    Tier::Reasoning => 3,
                };
                let mut probs = [0.0f64; 4];
                probs[idx] = 1.0;
                json!({
                    "tierProbs": {
                        "simple": probs[0],
                        "medium": probs[1],
                        "complex": probs[2],
                        "reasoning": probs[3],
                    },
                    "struggleNoul": 0.0,
                    "tierChoice": t.as_str(),
                    "tierProbsFromServer": false,
                })
            }
            None => obj,
        }
    }

    /// The `jev` value for a prompt event: object iff JEV answered
    /// (`Server|Coalesced` and a tier present), else `null` (core
    /// heuristic applies). `tierChoice` always rides as a string when
    /// the object is sent (parsed choice, else tier name); `tierProbs`
    /// carries only present finite entries, each clamped to `[0,1]`;
    /// `struggleNoul` comes from the `jev_noul` state-hash map
    /// (else `0.0`, §7.6).
    fn jev_object(&self, ana: &RequestAnalysis, verdict: &TierVerdict) -> Value {
        let from_server_source = matches!(verdict.source, JevSource::Server | JevSource::Coalesced);
        if !from_server_source || verdict.tier.is_none() {
            return Value::Null;
        }
        let mut probs_obj = Map::new();
        if let Some(probs) = &verdict.probs {
            for (tier, p) in Tier::ALL.iter().zip(probs.iter()) {
                if p.is_finite() {
                    probs_obj.insert(
                        tier.as_str().to_ascii_lowercase(),
                        json!(p.clamp(0.0, 1.0)),
                    );
                }
            }
        }
        let choice_str = verdict
            .choice
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| verdict.tier.map(|t| t.as_str().to_string()))
            .unwrap_or_else(|| "MEDIUM".to_string());
        let noul = {
            let key = noul_key(&ana.tier_ctx);
            let v = lock(&self.jev_noul).get(&key).copied().unwrap_or(0.0);
            clamp01(v)
        };
        json!({
            "tierProbs": Value::Object(probs_obj),
            "struggleNoul": noul,
            "tierChoice": choice_str,
            "tierProbsFromServer": verdict.from_server,
        })
    }

    // -- pre-step state hygiene --

    /// Merge stored cooldown floors into `state.cooldowns` (Enforce only;
    /// floors only rise, keys via `ref_key_of`).
    fn merge_cooldown_floors(&self, state: &mut State, mode: Mode) {
        if mode == Mode::Shadow {
            return;
        }
        let floors: Vec<(String, u64)> = lock(&self.share.inner)
            .cooldown_floors
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for (key, until) in floors {
            let slot = state.cooldowns.entry(key).or_insert(0);
            if until > *slot {
                *slot = until;
            }
        }
    }

    /// Pre-count one grouped serve for every `switch` action (Shadow
    /// skips: core emits only `record` there so none are counted).
    fn note_switch_actions(
        &self,
        actions: &[Action],
        groups: &[Vec<Vec<String>>],
        router_label: &str,
        pick_tier: Option<usize>,
    ) {
        if groups.iter().all(|tg| tg.is_empty()) {
            return;
        }
        let switches: Vec<ModelRef> = actions
            .iter()
            .filter(|a| a.type_ == "switch")
            .filter_map(|a| a.ref_.clone())
            .collect();
        if switches.is_empty() {
            return;
        }
        let mut g = lock(&self.share.inner);
        for r in &switches {
            // W2 defect 2: credit every tier whose group contains the
            // ref (see `grouped_indexes_all`); pick_tier is kept for
            // signature compatibility and unused.
            let _ = pick_tier;
            for (ti, gi) in grouped_indexes_all(groups, r) {
                let internal = group_internal_key(router_label, ti, gi);
                let slot = g.served_by_group.entry(internal).or_default();
                // Provider-level served only: shareCounters sums
                // every key in this map, so a second per-ref key
                // would double-count one serve. Core's C1
                // two-level deficit reads only the provider key
                // (winner) and settles rows by stamped share.
                let c = slot.entry(r.provider.clone()).or_insert(0.0);
                *c += 1.0;
            }
        }
    }

    /// Credit one grouped serve (W2): record-action picks (cold distinct
    /// sessions) count toward deficit round-robin, same as switches.
    fn credit_grouped_serve(
        &self,
        groups: &[Vec<Vec<String>>],
        r: &ModelRef,
        router_label: &str,
        pick_tier: Option<usize>,
    ) {
        let _ = pick_tier;
        let mut g = lock(&self.share.inner);
        for (ti, gi) in grouped_indexes_all(groups, r) {
            let internal = group_internal_key(router_label, ti, gi);
            let slot = g.served_by_group.entry(internal).or_default();
            // Provider-level served only (see note_switch_actions).
            let c = slot.entry(r.provider.clone()).or_insert(0.0);
            *c += 1.0;
        }
    }

    /// Roll back one pre-counted grouped serve (its switch failed).
    pub fn unnote_grouped_serve(&self, groups: &[Vec<Vec<String>>], r: &ModelRef, router_key: &str) {
        let Some((ti, gi)) = grouped_indexes(groups, r) else { return };
        let internal = group_internal_key(router_key, ti, gi);
        let mut g = lock(&self.share.inner);
        let mut drop_internal = false;
        if let Some(slot) = g.served_by_group.get_mut(&internal) {
            // Provider-level rollback only (mirror of credit).
            if let Some(n) = slot.get_mut(r.provider.as_str()) {
                *n -= 1.0;
                if *n <= 0.0 {
                    slot.remove(r.provider.as_str());
                }
            }
            drop_internal = slot.is_empty();
        }
        if drop_internal {
            g.served_by_group.remove(&internal);
        }
    }

    /// Shared step runner: hydrate once, merge floors, `run_step` each
    /// event in order, note grouped serves, then apply an optional
    /// post-step Retry-After floor. `state`/`actions` results are exactly
    /// the core brain's (tracking touches only `share` internals).
    fn run_events(
        &self,
        state: &mut State,
        cfg: &Config,
        ctx: &SessionContext,
        events: Vec<Value>,
        now_ms: u64,
        floor: Option<(&ModelRef, Option<u64>)>,
    ) -> Vec<Action> {
        // Price step selection uses THIS request's contextTokens (prompt /
        // tool events carry `estimated_input_tokens`) before `run_step`
        // updates `state.last_context_tokens`; lifecycle events fall back
        // to the state's last recorded context size.
        let ctx_tokens = events
            .first()
            .and_then(|ev| ev.get("contextTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(state.last_context_tokens as u64);
        let hydrated = self.hydrated_arc(cfg, ctx_tokens);
        // Shared-Go expansion (switch on, catalog required): the
        // brain sees sibling refs right after each Go ladder entry
        // so it can weigh/pick by each account's own usage.
        let hydrated = Arc::new(self.expand_go_siblings(&hydrated));
        // §30: when a catalog is installed, drop ineligible refs from the
        // brain's view (eligible=false / api=None) so the decision never
        // picks them. No catalog installed => config tiers pass through.
        let catalog = lock(&self.share.inner).catalog.clone();
        let hydrated: Arc<Config> = match catalog.as_deref() {
            Some(cat) => {
                let mut filtered = (*hydrated).clone();
                if filter_catalog_ineligible(cat, &mut filtered) {
                    Arc::new(filtered)
                } else {
                    hydrated
                }
            }
            None => hydrated,
        };
        // No session identity: free Go/Zen refs leave the brain's
        // ladder too, so its pick cannot reintroduce one the
        // candidate filter dropped (paid tiers serve bare devices).
        let hydrated: Arc<Config> = if crate::pipeline::has_opencode_session_identity(ctx) {
            hydrated
        } else {
            let (_enabled, go_ids) = self.share.go_expansion();
            let mut filtered = (*hydrated).clone();
            if filter_free_go_zen_without_session(&go_ids, &mut filtered) {
                Arc::new(filtered)
            } else {
                hydrated
            }
        };
        let (r_cfg, label) = Self::hydrated_router(&hydrated, cfg, ctx, state);
        let mode = r_cfg.mode;
        self.merge_cooldown_floors(state, mode);
        let groups = self.credit_groups_of(r_cfg, catalog.as_deref(), now_ms);
        let mut all: Vec<Action> = Vec::new();
        for ev in &events {
            let mut acts = machine::run_step(state, ev, &hydrated);
            // W2 defect 2: credit the grouped serve on the RECORDED
            // decision action too, not just `switch` — a cold distinct
            // session's first pick records without switching, so
            // switch-only crediting left every cold serve uncounted and
            // the deficit round-robin stuck on the first sibling.
            // Switch actions already credited above; skip those here.
            // W2 defect 2: the tier the brain picked in. Sources, in
            // order: the action Row's tier (record path), the pending
            // switch's tier (switch path — state.tier only commits on
            // the NEXT confirmation event, so it lags one step), then
            // jev.tierChoice. Without this the credit lands in the
            // FIRST tier containing the ref (SIMPLE) while the pick
            // happened in MEDIUM, and the counters never move.
            let tier_idx_of = |t: Option<&str>| match t {
                Some("SIMPLE") => Some(0usize),
                Some("MEDIUM") => Some(1usize),
                Some("COMPLEX") => Some(2usize),
                Some("REASONING") => Some(3usize),
                _ => None,
            };
            let pick_tier = acts
                .iter()
                .find_map(|a| a.row.as_ref().and_then(|r| tier_idx_of(r.tier.as_deref())))
                .or_else(|| {
                    state
                        .pending_switch
                        .as_ref()
                        .and_then(|p| tier_idx_of(p.tier.as_deref()))
                })
                .or_else(|| {
                    ev.pointer("/jev/tierChoice")
                        .and_then(Value::as_str)
                        .and_then(|s| tier_idx_of(Some(s)))
                });
            if !acts.iter().any(|a| a.type_ == "switch") {
                for a in acts.iter().filter(|a| a.type_ == "record") {
                    if let Some(r) = a.ref_.as_ref() {
                        self.credit_grouped_serve(&groups, r, &label, pick_tier);
                    }
                }
            }
            self.note_switch_actions(&acts, &groups, &label, pick_tier);
            all.append(&mut acts);
        }
        if mode != Mode::Shadow {
            if let Some((target, Some(retry_after_ms))) = floor {
                if retry_after_ms > 0 && target.provider != machine::AUTO_PROVIDER {
                    let until = now_ms
                        .saturating_add(retry_after_ms)
                        .min(now_ms.saturating_add(3_600_000));
                    if until > now_ms {
                        let key = ref_key_of(target);
                        let slot = state.cooldowns.entry(key).or_insert(0);
                        if until > *slot {
                            *slot = until;
                        }
                    }
                }
            }
        }
        let _ = now_ms;
        all
    }

    // -- step (prompt / tool-loop) --

    /// Brain step for one request (`Primary`/`PostCompaction` prompt,
    /// `ToolLoop` sequential results). `Title`/`Compaction` never step
    /// (`Vec::new()`; the engine pins auxiliary/compaction models, §7.1).
    /// `force_fresh` clears `last_ref/switched_at/last_used_at` pre-step.
    pub fn step(
        &self,
        state: &mut machine::State,
        cfg: &Config,
        ctx: &SessionContext,
        ana: &RequestAnalysis,
        verdict: &TierVerdict,
        now_ms: u64,
    ) -> Vec<machine::Action> {
        self.step_for(state, cfg, ctx, ana, verdict, ana.force_fresh, now_ms)
    }

    /// Step with an explicit `force_fresh` override (Task 18 wiring when
    /// the flag travels outside `RequestAnalysis`).
    pub fn step_for(
        &self,
        state: &mut machine::State,
        cfg: &Config,
        ctx: &SessionContext,
        ana: &RequestAnalysis,
        verdict: &TierVerdict,
        force_fresh: bool,
        now_ms: u64,
    ) -> Vec<machine::Action> {
        // B47: an ask the boundary gate kept off the judge (screened
        // confident, or already judged this turn) arrives with a
        // non-server verdict AND a pin — hold the pin: no prompt step,
        // so no heuristic re-pick to another account and no
        // last_used_at restamp masking a cold pin. Failover on errors
        // still works (on_error/on_commit are separate seams). A
        // judge-disabled/failed verdict (no pin yet, or an error to
        // report) steps exactly as before, as does force_fresh.
        //
        // The gate must key on source, not tier.is_none(): both
        // `pinned_verdict` (gate-skipped asks carry the pin tier) and
        // `apply_jev_fallback` (judge failed -> configured fallback,
        // default SIMPLE) stamp a tier onto Heuristic verdicts that
        // were never judged. Keying on tier alone let a fallback
        // SIMPLE step and demote a warm pin in enforce while shadow
        // (clone + record-only) showed the judged tier.
        let unjudged = ana.purpose == Purpose::Primary
            && !matches!(verdict.source, JevSource::Server | JevSource::Coalesced)
            && !ana.force_fresh
            && state.last_ref.is_some()
            && pin_is_warm(cfg, ctx, state, now_ms)
            && !self.pin_is_near_empty(state, cfg, ctx);
        if unjudged {
            return Vec::new();
        }
        let events = self.build_step_events(state, cfg, ctx, ana, verdict, now_ms);
        if events.is_empty() {
            return Vec::new();
        }
        if force_fresh {
            clear_pin_fields(state);
        }
        let mut actions = self.run_events(state, cfg, ctx, events, now_ms, None);
        // Shared-head relabel: the brain's pending/row tiers are
        // first-match (`machine::tier_name_of`), so a model heading
        // several ladders labels SIMPLE even when picked from the
        // judged ladder. Rewrite to the ladder actually picked from
        // (verdict tier when it holds the ref; first-match fallback
        // inside `tier_name_of_label`) so record, pin and proxy agree.
        {
            let preferred = canonical_tier_name(verdict.choice.as_deref())
                .or_else(|| verdict.tier.map(|t| t.as_str().to_string()));
            if let Some(pref) = preferred.as_deref() {
                let (r_cfg, _) = resolved_router(cfg, ctx, state);
                if let Some(p) = state.pending_switch.as_ref() {
                    let r = p.ref_.clone();
                    let t = self.tier_name_of_label(state, &r_cfg, &r, Some(pref));
                    if let Some(p) = state.pending_switch.as_mut() {
                        p.tier = Some(t.clone());
                        if let Some(row) = p.row.as_mut() {
                            row.tier = Some(t);
                        }
                    }
                }
                for a in actions.iter_mut() {
                    if let Some(row) = a.row.as_mut() {
                        let m = row.model.clone();
                        row.tier = Some(self.tier_name_of_label(state, &r_cfg, &m, Some(pref)));
                    }
                }
                // Same-as-current record path set `state.tier` from
                // the ref's first match; keep the pin on the picked
                // ladder when that ladder holds the pin ref.
                if let Some(last) = state.last_ref.clone() {
                    let pref_canon = canonical_tier_name(Some(pref));
                    if tier_of_ref_preferred(&r_cfg, &last, Some(pref)).and_then(|t| canonical_tier_name(Some(t))) == pref_canon {
                        state.tier = pref_canon;
                    }
                }
            }
        }
        // Slice 5 (§5.9): sub-agent trial. Child sessions only
        // (`is_child` or a relayed parent header), Primary/PostCompaction
        // step purposes only, brain `switch`/`record` picks only (never
        // ToolLoop re-picks). Every `trial_every`-th child dispatch
        // substitutes the configured candidate: rewrite the action ref +
        // row (kept tier, `cause`"trial"), and let the engine serve the
        // candidate (existing `on_commit` alignment confirms it).
        // Shadow routers never substitute and never advance the live
        // counter (item 8). A new draw fires only on a first-turn step
        // with no warm pin/record (item 4); mid-turn steps of a trial
        // turn re-assert `state.pending_trial_ref` as before. REASONING
        // picks (item 5), cooling candidates (item 2), catalog-
        // ineligible candidates (item 1), a failover budget of 1
        // (item 3), and same-model picks (item 8) never trial and
        // never consume a counter slot. ToolLoop purpose, lead
        // sessions, disabled/unconfigured trials never fire.
        let trial_purpose = matches!(ana.purpose, Purpose::Primary | Purpose::PostCompaction);
        let is_child_ctx = ctx.is_child
            || ctx.parent_session_id.as_deref().is_some_and(|s| !s.trim().is_empty());
        if trial_purpose && is_child_ctx {
            let (r_cfg, label) = resolved_router(cfg, ctx, state);
            // Item 8: shadow never substitutes and never advances the
            // live counter (proxy steps shadow on a cloned state).
            if r_cfg.trial_enabled && r_cfg.mode != Mode::Shadow {
                // Whole-turn pin first: mid-turn steps keep + re-assert the
                // trial candidate (never recount, never re-draw).
                let pinned = state.pending_trial_ref.clone();
                // Finding 4: turn identity = (session, turn_index) when
                // the engine stamps the persisted task counter — every
                // request-step of one task shares it, and repeated
                // identical asks ("ok") are distinct turns. Ask-hash
                // is only the fallback for unstamped contexts.
                let turn_key = match ctx.turn_index {
                    Some(turn) => format!(
                        "{}|{}",
                        ctx.session_id.as_deref().unwrap_or("sessionless"),
                        turn,
                    ),
                    None => format!(
                        "{}|{}",
                        ctx.session_id.as_deref().unwrap_or("sessionless"),
                        sha256_hex(ana.tier_ctx.ask.as_bytes()),
                    ),
                };
                let consumed = pinned.is_none();
                let count = self.note_trial_dispatch(&label, &turn_key, false);
                let every = if r_cfg.trial_every >= 2 { r_cfg.trial_every } else { 5 };
                // Item 5: REASONING picks are never trialled. The pick
                // tier rides the action row / pending switch / verdict.
                let pick_tier = actions
                    .iter()
                    .find_map(|a| a.row.as_ref().and_then(|r| r.tier.clone()))
                    .or_else(|| state.pending_switch.as_ref().and_then(|p| p.tier.clone()))
                    .or_else(|| verdict.tier.map(|t| t.as_str().to_string()))
                    .or_else(|| verdict.choice.clone().map(|c| c.to_ascii_uppercase()));
                let is_reasoning = pick_tier.as_deref().is_some_and(|t| t == "REASONING");
                // Finding 2: read this router's own stamp, not the
                // last-stamped router's.
                let budget_one = self.failover_max_attempts_for(&label) == 1;
                // Item 4: new draws only when the session has no warm
                // pin / warm record (first turn of a task). Mid-turn
                // steps of a trial turn keep the candidate (pinned).
                let warm_record = state.last_ref.is_some() && pin_is_warm(cfg, ctx, state, now_ms);
                let mut skip = false;
                if is_reasoning || budget_one || (pinned.is_none() && warm_record) {
                    skip = true;
                }
                let due = count > 0 && count % every == 0;
                let is_trial_turn = !skip && (pinned.is_some() || due);
                // Only a draw that reached the trial decision (due, or a
                // mid-turn pin) can leave the counter slot unconsumed;
                // a plain non-due draw (count 1 of N) keeps its slot.
                let draw_at_stake = skip || due || pinned.is_some();
                let mut fired = false;
                if is_trial_turn {
                    if let Some(candidate) = r_cfg.trial_candidate.clone() {
                        let catalog = lock(&self.share.inner).catalog.clone();
                        // Item 1: eligible only when a catalog exists and
                        // allows the candidate (absent catalog = allowed,
                        // §30 posture). The pin does not override.
                        let eligible = catalog
                            .as_deref()
                            .is_none_or(|c| catalog_ref_eligible(c, &candidate));
                        // Item 2: a cooling candidate is not trialled
                        // (cooldowns are never cleared here).
                        let cooling = state
                            .cooldowns
                            .get(&ref_key_of(&candidate))
                            .copied()
                            .is_some_and(|until| until > now_ms);
                        if eligible && !cooling {
                            let preserved = actions
                                .iter()
                                .find(|a| a.type_ == "switch")
                                .and_then(|a| a.ref_.clone())
                                .or_else(|| actions.iter().find(|a| a.type_ == "record").and_then(|a| a.ref_.clone()))
                                .or_else(|| pinned.clone())
                                .or_else(|| state.last_ref.clone())
                                .or_else(|| state.pending_switch.as_ref().map(|p| p.ref_.clone()));
                            if let Some(preserved) = preserved {
                                if !same_model_ref(&candidate, &preserved) || pinned.is_some() {
                                    let ctx_tokens = state.last_context_tokens as u64;
                                    let hydrated_cfg = self.hydrated_arc(cfg, ctx_tokens);
                                    let (r_cfg_h, _) = Self::hydrated_router(&hydrated_cfg, cfg, ctx, state);
                                    let cand_h = self.hydrate_ref(&candidate, ctx_tokens);
                                    // Cost gate (§5.9): trials are a cost-efficiency
                                    // probe, so only trial when the candidate is not
                                    // more expensive than the current pick. Prices
                                    // come from the installed book (`hydrate_ref`
                                    // already filled `cand_h`); the pick's price is
                                    // read on its hydrated ref (action refs already
                                    // ride hydration). Unknown on either side allows
                                    // the trial unverified: it still fires, but the
                                    // row keeps the plain "trial" cause both
                                    // consumers match on and the unverified state
                                    // rides the candidate's absent price.
                                    // shortcut: no separate unverified marker,
                                    // upgrade when proxy/pipeline accept a second
                                    // trial cause string.
                                    let pick_h = self.hydrate_ref(&preserved, ctx_tokens);
                                    let cand_price = cand_h.cost_per_1k.filter(|v| v.is_finite());
                                    let pick_price = pick_h.cost_per_1k.filter(|v| v.is_finite());
                                    let not_more_expensive = match (cand_price, pick_price) {
                                        (Some(c), Some(p)) => c <= p,
                                        _ => true,
                                    };
                                    if !not_more_expensive {
                                        // No trial: `fired` stays false and the
                                        // draw is unnoted (slot not consumed) below.
                                    } else {
                                    let pref = actions
                                        .iter()
                                        .find(|a| a.type_ == "switch" || a.type_ == "record")
                                        .and_then(|a| a.row.as_ref().and_then(|r| r.tier.clone()))
                                        .or_else(|| state.pending_switch.as_ref().and_then(|p| p.tier.clone()))
                                        .or_else(|| pick_tier.clone());
                                    let tier = self.tier_name_of_label(state, r_cfg_h, &preserved, pref.as_deref());
                                    let kind = actions
                                        .iter()
                                        .find(|a| a.type_ == "switch" || a.type_ == "record")
                                        .and_then(|a| a.row.as_ref().map(|r| r.tier.clone()).unwrap_or(None))
                                        .or_else(|| state.pending_switch.as_ref().and_then(|p| p.tier.clone()))
                                        .unwrap_or(tier.clone());
                                    for a in actions.iter_mut() {
                                        if a.type_ == "switch" || a.type_ == "record" {
                                            a.ref_ = Some(cand_h.clone());
                                            if let Some(row) = a.row.as_mut() {
                                                row.model = cand_h.clone();
                                                row.cause = "trial".to_string();
                                                row.tier = Some(kind.clone());
                                            }
                                        }
                                    }
                                    state.pending_trial_ref = Some(cand_h.clone());
                                    // A trial never pins: drop any brain
                                    // pending switch so `model_selected`
                                    // cannot confirm the candidate into
                                    // `last_ref` (the row still rides the
                                    // action for settle accounting).
                                    state.pending_switch = None;
                                    fired = true;
                                    }
                                }
                            }
                        }
                    }
                }
                // Item 8: a skipped draw (REASONING, budget 1, warm
                // record, ineligible/cooling candidate, same-model)
                // must not consume a counter slot.
                if !fired && draw_at_stake {
                    self.unnote_trial_dispatch(&label, &turn_key, consumed);
                }
            }
        }
        actions
    }

    // -- alignment (T14) --

    /// Tier name for a label `s`: the ladder it was picked from
    /// (`preferred` = judged/brain tier, then `state.tier` held pin)
    /// when that ladder contains `s`, else its first-match ladder,
    /// else `"MEDIUM"` (plan Task 16 formula, chosen so alignment never
    /// invents a rung the brain cannot price).
    fn tier_name_of_label(
        &self,
        state: &State,
        r_cfg: &RouterCfg,
        s: &ModelRef,
        preferred: Option<&str>,
    ) -> String {
        if let Some(t) = tier_of_ref_preferred(r_cfg, s, preferred) {
            return t.to_string();
        }
        "MEDIUM".to_string()
    }

    /// Cost quote for an alignment row.
    ///
    /// `est_cost` mirrors core `decide`: picked `cost_per_1k` times
    /// `ctx_tokens / 1000`. For a substituted row without engine USD, the
    /// baseline also mirrors core's ledger formula (first member of the
    /// highest non-empty tier). The §8.3 persisted `baseline_cost` used
    /// for savings is priciest COMPLEX; callers that persist the row can
    /// replace this provisional baseline with
    /// `PriceBook::baseline_cost_per_1k` at the same context size.
    fn align_quote(
        &self,
        meta: Option<&CommitMeta>,
        hydrated_s: &ModelRef,
        r_cfg_hyd: &RouterCfg,
        state: &State,
    ) -> (f64, f64) {
        let ctx_tokens = state.last_context_tokens as f64;
        let est = meta
            .and_then(|m| m.est_cost_usd)
            .unwrap_or_else(|| hydrated_s.cost_per_1k.unwrap_or(0.0) * (ctx_tokens / 1000.0));
        let baseline_per_1k = r_cfg_hyd
            .tiers
            .iter()
            .rev()
            .find(|ladder| !ladder.is_empty())
            .map(|ladder| ladder[0].cost_per_1k.unwrap_or(0.0))
            .unwrap_or(0.0);
        let baseline = meta
            .and_then(|m| m.baseline_cost_usd)
            .unwrap_or_else(|| baseline_per_1k * (ctx_tokens / 1000.0));
        (est, baseline)
    }

    /// Align `pending_switch` to the engine-served `served` ref *before*
    /// confirming it with `model_selected origin:"ours"`. When the brain
    /// already waits on this exact ref only `kind`/`est`/`baseline`
    /// overwrites from `meta` apply (row reuse keeps brain
    /// cause/jev/mechanical); otherwise a fresh pending switch is
    /// installed with a brain-ledger-shaped row (`via:"prompt"`,
    /// `cache_action` in `{stay, switch}`, engine USD overwrite per
    /// §7.10). Never touches `on_auto` itself.
    pub fn align_pending_switch(
        &self,
        state: &mut machine::State,
        cfg: &Config,
        ctx: &SessionContext,
        served: &ModelRef,
        meta: Option<&CommitMeta>,
        now_ms: u64,
    ) {
        if state.pending_trial_ref.as_ref().is_some_and(|t| same_model_ref(t, served)) {
            state.pending_trial_ref = None;
            state.pending_switch = None;
            return;
        }
        self.align_pending_switch_inner(state, cfg, ctx, served, meta, now_ms);
    }

    fn align_pending_switch_inner(
        &self,
        state: &mut machine::State,
        cfg: &Config,
        ctx: &SessionContext,
        served: &ModelRef,
        meta: Option<&CommitMeta>,
        now_ms: u64,
    ) {
        let ctx_tokens = state.last_context_tokens as u64;
        let prev_pin = state.last_ref.clone();
        // FIX2-3: the core step may have picked a BARE grouped ref
        // (provider:"", the grouped key) which the proxy expanded to
        // the concrete `served` member. Re-point the pending switch
        // at that concrete member BEFORE the same_ref check, so
        // model_selected confirms it (on_auto/pin kept) instead of
        // mismatching and turning Auto off. Only a bare pending whose
        // model names the same key as served is rewritten - a real
        // concrete pending is never touched.
        let bare_pending = state.pending_switch.as_ref().is_some_and(|p| {
            p.ref_.provider.is_empty()
                && crate::config_store::normalized_model_key(&p.ref_.model)
                    == crate::config_store::normalized_model_key(&served.model)
        });
        if bare_pending {
            if let Some(p) = state.pending_switch.as_mut() {
                p.ref_ = served.clone();
                if let Some(row) = p.row.as_mut() {
                    if row.model.provider.is_empty() {
                        row.model = served.clone();
                    }
                }
            }
        }
        let already = state
            .pending_switch
            .as_ref()
            .is_some_and(|p| same_model_ref(&p.ref_, served));
        if already {
            if let Some(m) = meta {
                // The already-correct pending may itself carry the
                // wrong first-match tier (brain row): prefer its
                // row/pending tier when it holds `served`, threaded
                // `meta.tier` (the picked ladder) otherwise.
                let pref_tier = canonical_tier_name(m.tier.as_deref())
                    .or_else(|| {
                        state
                            .pending_switch
                            .as_ref()
                            .and_then(|p| p.row.as_ref())
                            .and_then(|r| canonical_tier_name(r.tier.as_deref()))
                    })
                    .or_else(|| {
                        state
                            .pending_switch
                            .as_ref()
                            .and_then(|p| canonical_tier_name(p.tier.as_deref()))
                    });
                if let Some(p) = state.pending_switch.as_mut() {
                    if let Some(k) = &m.kind {
                        if !k.trim().is_empty() {
                            p.kind = k.clone();
                        }
                    }
                    if let Some(t) = pref_tier {
                        p.tier = Some(t.clone());
                        if let Some(row) = p.row.as_mut() {
                            row.tier = Some(t);
                        }
                    }
                    if let Some(row) = p.row.as_mut() {
                        if let Some(est) = m.est_cost_usd {
                            row.est_cost = est;
                        }
                        if let Some(base) = m.baseline_cost_usd {
                            row.baseline_cost = base;
                        }
                    }
                }
            }
            return;
        }

        let hydrated_cfg = self.hydrated_arc(cfg, ctx_tokens);
        let (r_cfg, label) = Self::hydrated_router(&hydrated_cfg, cfg, ctx, state);
        let s = self.hydrate_ref(served, ctx_tokens);
        let pref = meta
            .and_then(|m| canonical_tier_name(m.tier.as_deref()))
            .or_else(|| state.pending_switch.as_ref().and_then(|p| p.tier.clone()));
        let tier = self.tier_name_of_label(state, r_cfg, &s, pref.as_deref());
        let (est, baseline) = self.align_quote(meta, &s, r_cfg, state);
        let kind = meta
            .and_then(|m| m.kind.clone())
            .filter(|k| !k.trim().is_empty())
            .or_else(|| {
                state
                    .pending_switch
                    .as_ref()
                    .map(|p| p.kind.clone())
                    .filter(|k| !k.trim().is_empty())
            })
            .unwrap_or_else(|| "route".to_string());
        let jev = state
            .pending_switch
            .as_ref()
            .and_then(|p| p.row.as_ref())
            .map(|r| r.jev.clone())
            .unwrap_or_else(|| "heuristic".to_string());
        // Reuse the brain's pending row iff it already targets `s`.
        let reused = state
            .pending_switch
            .as_ref()
            .and_then(|p| p.row.as_ref())
            .filter(|r| same_model_ref(&r.model, &s))
            .cloned();
        let row = match reused {
            Some(mut r) => {
                // Reuse→overwrite est/baseline with engine USD (§7.10).
                if let Some(m) = meta {
                    if let Some(est_v) = m.est_cost_usd {
                        r.est_cost = est_v;
                    }
                    if let Some(base_v) = m.baseline_cost_usd {
                        r.baseline_cost = base_v;
                    }
                }
                r.model = s.clone();
                // Brain row tier is first-match; the shared-head
                // ladder it was actually picked from wins here too,
                // or the pin confirms under SIMPLE.
                r.tier = Some(tier.clone());
                r
            }
            None => {
                let cause = meta
                    .and_then(|m| m.db_cause.clone())
                    .filter(|c| !c.trim().is_empty())
                    .unwrap_or_else(|| {
                        if state.pending_switch.is_some() {
                            "failover".to_string()
                        } else {
                            "route".to_string()
                        }
                    });
                let cache_action = if prev_pin.as_ref().is_some_and(|p| same_model_ref(p, &s)) {
                    "stay".to_string()
                } else {
                    "switch".to_string()
                };
                Row {
                    t_ms: now_ms,
                    session_id: ctx.session_id.clone(),
                    message_id: None,
                    via: "prompt".to_string(),
                    router: label.clone(),
                    tier: Some(tier.clone()),
                    cause,
                    model: s.clone(),
                    cache_action,
                    est_cost: est,
                    baseline_cost: baseline,
                    jev,
                    mechanical: Mechanical::default(),
                    shadow: r_cfg.mode == Mode::Shadow,
                }
            }
        };
        state.pending_switch = Some(PendingSwitch {
            kind,
            ref_: s,
            tier: Some(tier),
            row: Some(row),
        });
    }

    // -- lifecycle (on_error / on_commit / on_settle) --

    /// `model_error` for one failed target (`kind`: `"failed"` |
    /// `"switch_failed"` | `"retry"`). Cools + recovers per core
    /// relevance; `retry_after_ms` raises the §7.7 capped floor
    /// post-step (never lowered, never past 1 h). A `switch_failed`
    /// failure rolls back its pre-counted grouped serve.
    pub fn on_error(
        &self,
        state: &mut machine::State,
        cfg: &Config,
        ctx: &SessionContext,
        target: &ModelRef,
        kind: &str,
        retry_after_ms: Option<u64>,
        now_ms: u64,
    ) -> Vec<machine::Action> {
        let ctx_tokens = state.last_context_tokens as u64;
        let hydrated_target = self.hydrate_ref(target, ctx_tokens);
        let kind_owned = if kind.trim().is_empty() { "failed".to_string() } else { kind.trim().to_ascii_lowercase() };
        let extra = json!({
            "ref": hydrated_target,
            "kind": kind_owned,
        });
        let ev = self.build_event(state, cfg, ctx, "model_error", extra, now_ms);
        let acts = self.run_events(state, cfg, ctx, vec![ev], now_ms, Some((target, retry_after_ms)));
        if kind_owned.contains("switch") {
            let hydrated_cfg = self.hydrated_arc(cfg, ctx_tokens);
            let (r_cfg, label) = Self::hydrated_router(&hydrated_cfg, cfg, ctx, state);
            let catalog = lock(&self.share.inner).catalog.clone();
            let groups = self.credit_groups_of(r_cfg, catalog.as_deref(), now_ms);
            self.unnote_grouped_serve(&groups, target, &label);
        }
        acts
    }

    /// Confirm an engine-committed `served` ref: align first, then
    /// `model_selected{origin:"ours"}` (keeps pin/alignment, T14).
    /// Emits exactly the brain's `record` row for the served ref.
    pub fn on_commit(
        &self,
        state: &mut machine::State,
        cfg: &Config,
        ctx: &SessionContext,
        served: &ModelRef,
        now_ms: u64,
    ) -> Vec<machine::Action> {
        self.on_commit_with(state, cfg, ctx, served, None, now_ms)
    }

    /// `on_commit` with estimate/kind overwrite inputs (§7.10).
    pub fn on_commit_with(
        &self,
        state: &mut machine::State,
        cfg: &Config,
        ctx: &SessionContext,
        served: &ModelRef,
        meta: Option<&CommitMeta>,
        now_ms: u64,
    ) -> Vec<machine::Action> {
        if state.pending_trial_ref.as_ref().is_some_and(|t| same_model_ref(t, served)) {
            state.pending_trial_ref = None;
            state.pending_switch = None;
            return Vec::new();
        }
        self.align_pending_switch(state, cfg, ctx, served, meta, now_ms);
        let ctx_tokens = state.last_context_tokens as u64;
        let hydrated_served = self.hydrate_ref(served, ctx_tokens);
        let mut extra = json!({
            "ref": hydrated_served,
            "origin": "ours",
        });
        // Alignment may have rewritten the pending tier to the
        // ladder actually picked from; the brain's confirmation
        // trusts `pending.tier` first, and only falls back to
        // first-match for a missing one — carry it so a stale
        // persisted/first-match row cannot re-collapse the pin.
        if let Some(t) = state
            .pending_switch
            .as_ref()
            .and_then(|p| canonical_tier_name(p.tier.as_deref()))
        {
            extra["tier"] = json!(t);
        }
        let ev = self.build_event(state, cfg, ctx, "model_selected", extra, now_ms);
        self.run_events(state, cfg, ctx, vec![ev], now_ms, None)
    }

    /// `turn_settled` for one finished turn (`outcome` verbatim-ish:
    /// `succeeded`/`failed`/`interrupted`). Keeps the pin, resets
    /// per-turn counters per core; `interrupted` never cools again.
    pub fn on_settle(
        &self,
        state: &mut machine::State,
        cfg: &Config,
        ctx: &SessionContext,
        outcome: &str,
        now_ms: u64,
    ) -> Vec<machine::Action> {
        self.on_settle_with_clean(state, cfg, ctx, outcome, None, now_ms)
    }

    /// `on_settle` with explicit clean flag when known at settle time.
    /// `clean=None` omits the field (core ok-default applies); callers
    /// at settle pass `Some` only on objective evidence, never unknown.
    pub fn on_settle_with_clean(
        &self,
        state: &mut machine::State,
        cfg: &Config,
        ctx: &SessionContext,
        outcome: &str,
        clean: Option<bool>,
        now_ms: u64,
    ) -> Vec<machine::Action> {
        let outcome = settle_outcome_kind(outcome);
        // Finding 4: a successful settle closes the turn — prune its
        // trial seen key(s) so `trial_turn_seen` stays bounded.
        if outcome == "succeeded" {
            self.prune_trial_turn(ctx, "");
        }
        let mut extra = json!({ "outcome": outcome });
        if let Some(clean) = clean {
            extra["clean"] = json!(clean);
        }
        let ev = self.build_event(state, cfg, ctx, "turn_settled", extra, now_ms);
        self.run_events(state, cfg, ctx, vec![ev], now_ms, None)
    }

    /// Brain entry point for engine-emitted events (`upstream.rs`
    /// `StreamObserver` values). Normalizes `now`/`router`/`sessionID`,
    /// refreshes share fields, hydrates config, aligns our own
    /// `model_selected` commits (engine USD on the event wins), and
    /// applies Retry-After floors. Unknown kinds return `[]` untouched
    /// (cooldown floors still merged only when a step runs).
    pub fn handle_event(
        &self,
        state: &mut machine::State,
        cfg: &Config,
        ctx: &SessionContext,
        event: &Value,
        now_ms: u64,
    ) -> Vec<machine::Action> {
        let kind = event_kind_norm(event);
        if kind.is_empty() {
            return Vec::new();
        }
        let ev_now = event.get("now").and_then(Value::as_u64).unwrap_or(now_ms);
        match kind.as_str() {
            "model_error" | "modelerror" => {
                let target = parse_event_ref(event, &["ref", "model", "current", "target"]);
                let kind_str = event_string(event, &["kind", "errorKind", "outcome"])
                    .unwrap_or_else(|| "failed".to_string());
                let retry_ms = event_retry_after_ms(event);
                match target {
                    Some(t) => self.on_error(state, cfg, ctx, &t, &kind_str, retry_ms, ev_now),
                    None => {
                        let ev2 = self.build_event(
                            state,
                            cfg,
                            ctx,
                            "model_error",
                            extra_fields_except(event, &["type", "now", "router", "sessionID"]),
                            ev_now,
                        );
                        self.run_events(state, cfg, ctx, vec![ev2], ev_now, None)
                    }
                }
            }
            "model_selected" | "modelselected" => {
                let origin = event_string(event, &["origin", "source"])
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let ours = origin == "ours" || origin == "self" || origin == "autorouter";
                match parse_event_ref(event, &["ref", "model", "current", "selected"]) {
                    Some(served) if ours => {
                        let meta = commit_meta_from_event(event);
                        self.on_commit_with(state, cfg, ctx, &served, Some(&meta), ev_now)
                    }
                    Some(served) => {
                        let _ = served;
                        let ev2 = self.build_event(
                            state,
                            cfg,
                            ctx,
                            "model_selected",
                            extra_fields_except(event, &["type", "now", "router", "sessionID"]),
                            ev_now,
                        );
                        self.run_events(state, cfg, ctx, vec![ev2], ev_now, None)
                    }
                    None => {
                        let ev2 = self.build_event(
                            state,
                            cfg,
                            ctx,
                            "model_selected",
                            extra_fields_except(event, &["type", "now", "router", "sessionID"]),
                            ev_now,
                        );
                        self.run_events(state, cfg, ctx, vec![ev2], ev_now, None)
                    }
                }
            }
            "turn_settled" | "turnsettled" | "execution_succeeded" | "execution_completed"
            | "execution_failed" | "execution_interrupted" | "execution_cancelled" => {
                let outcome = if kind.contains("failed") {
                    "failed".to_string()
                } else if kind.contains("interrupted") || kind.contains("cancelled") {
                    "interrupted".to_string()
                } else {
                    event_string(event, &["outcome", "result", "status"])
                        .unwrap_or_else(|| "succeeded".to_string())
                };
                // Engine path: no settle-time clean available — pass None
                // (omit field) rather than guessing from the event.
                self.on_settle_with_clean(state, cfg, ctx, &outcome, None, ev_now)
            }
            "prompt" => {
                // Engine-built prompt (rare): carry its fields through
                // the shared builder + hydrated run; no JEV synthesis.
                let ev2 = self.build_event(
                    state,
                    cfg,
                    ctx,
                    "prompt",
                    extra_fields_except(event, &["type", "now", "router", "sessionID"]),
                    ev_now,
                );
                self.run_events(state, cfg, ctx, vec![ev2], ev_now, None)
            }
            "tool_result" | "toolresult" | "tool" => {
                let ev2 = self.build_event(
                    state,
                    cfg,
                    ctx,
                    "tool_result",
                    extra_fields_except(event, &["type", "now", "router", "sessionID"]),
                    ev_now,
                );
                self.run_events(state, cfg, ctx, vec![ev2], ev_now, None)
            }
            _ => Vec::new(),
        }
    }
}

fn event_string(event: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|k| event.get(*k))
        .find_map(|v| v.as_str().map(str::to_string))
}

fn parse_event_ref(event: &Value, keys: &[&str]) -> Option<ModelRef> {
    keys.iter()
        .filter_map(|k| event.get(*k))
        .find_map(parse_ref_value)
}

/// `retryAfterMs` wins; else `retryAfterS` seconds; else `retry-after` seconds.
fn event_retry_after_ms(event: &Value) -> Option<u64> {
    if let Some(ms) = event.get("retryAfterMs").and_then(Value::as_u64) {
        return Some(ms);
    }
    if let Some(s) = event.get("retryAfterS").and_then(Value::as_u64) {
        return Some(s.saturating_mul(1000));
    }
    event.get("retryAfter").and_then(Value::as_u64).map(|s| s.saturating_mul(1000))
}

fn commit_meta_from_event(event: &Value) -> CommitMeta {
    CommitMeta {
        kind: event_string(event, &["kind"]).filter(|s| !s.trim().is_empty()),
        db_cause: event_string(event, &["cause", "dbCause"]).filter(|s| !s.trim().is_empty()),
        est_cost_usd: event.get("estCostUsd").and_then(Value::as_f64).filter(|v| v.is_finite()),
        baseline_cost_usd: event
            .get("baselineCostUsd")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite()),
        tier: event_string(event, &["tier"]).filter(|s| !s.trim().is_empty()),
    }
}

/// Event fields minus the shared-builder base fields.
fn extra_fields_except(event: &Value, omit: &[&str]) -> Value {
    match event.as_object() {
        Some(obj) => {
            let mut m = Map::new();
            for (k, v) in obj {
                if !omit.contains(&k.as_str()) {
                    m.insert(k.clone(), v.clone());
                }
            }
            Value::Object(m)
        }
        None => Value::Object(Map::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use autorouter_core_impl::config::parse_config_value;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // -- fixtures ------------------------------------------------------------

    #[test]
    fn observed_base_is_per_clean_task_total_spend_units() {
        // Ranking review I1: decayed_*_per_clean is already TOTAL
        // spend per finished task (all-episode numerator). Dividing
        // by attempts-per-clean halves it when att/clean = 2 while
        // the predicted leg multiplies by att — blended cost must
        // stay in per-clean units. True CPC $0.10 at att 2 must
        // read $0.10, not $0.05.
        let row = crate::store::SuggestionRow {
            n_total: 100,
            n_attempts: 200,
            decayed_cost_per_clean: 0.10,
            decayed_actual_per_clean: f64::NAN,
            ..Default::default()
        };
        let obs = observed_base_per_attempt(&row).expect("priced row");
        assert!(
            (obs - 0.10).abs() < 1e-12,
            "observed base must be per-clean total spend, got {obs}"
        );
    }

    #[test]
    fn plan_less_claude_kind_gets_week_amortised_factor() {
        // Ranking review I4: a Claude-kind connection with no plan
        // label must not read as unpriced. Its factor is the
        // catalogue-kind weekly amortisation (CLAUDE_WINDOW_DAYS/30),
        // so predicted cost is priced and the model is not dropped.
        let book = crate::pricing::PriceBook::new();
        let f = subscription_factor(
            &book,
            "claude-acc",
            "claude-sonnet-4-5",
            "",
            Some(crate::connections::ConnectionKind::ClaudeBridge),
        );
        assert_eq!(
            f,
            Some(crate::pricing::CLAUDE_WINDOW_DAYS / 30.0),
            "plan-less Claude kind must price via week amortisation, never None"
        );
    }

    #[test]
    fn strata_aggregate_per_candidate_in_tier_rankings() {
        // Ranking review I2: the same candidate in SIMPLE (n=1, CPC
        // $5) and MEDIUM (n=100, CPC $0.80) strata must not be
        // picked by whichever row the map inserted first. Aggregated
        // deterministically (eff_n-weighted), CPC is eff_n-weighted
        // mean ~$0.84, and a second call gives identical rows.
        let mk = |tier: &str, eff_n: f64, eff_clean: f64, cpc: f64| {
            crate::store::SuggestionRow {
                tier: Some(tier.to_string()),
                candidate: Some("custom-gw/mx".to_string()),
                n_total: eff_n as i64,
                n_attempts: eff_n as i64,
                effective_n: eff_n,
                effective_clean: eff_clean,
                decayed_cost_per_clean: cpc,
                decayed_actual_per_clean: f64::NAN,
                ..Default::default()
            }
        };
        let rows = vec![mk("SIMPLE", 1.0, 1.0, 5.0), mk("MEDIUM", 100.0, 80.0, 0.80)];
        let r_cfg = RouterCfg {
            tiers: vec![
                vec![refm("custom-gw", "mx", None), refm("custom-gw", "other", None)],
                vec![refm("custom-gw", "mx", None), refm("custom-gw", "other", None)],
                vec![],
                vec![],
            ],
            ..Default::default()
        };
        let tier_wide = vec![true, true, false, false];
        let first = CoreAdapter::compute_tier_rankings(
            &r_cfg, None, &[], None, None, &rows, 1_000, &tier_wide,
            &std::collections::HashMap::new(),
        );
        let second = CoreAdapter::compute_tier_rankings(
            &r_cfg, None, &[], None, None, &rows, 1_000, &tier_wide,
            &std::collections::HashMap::new(),
        );
        let sig = |rs: &Vec<TierRanking>| -> Vec<(usize, String, Option<f64>)> {
            rs.iter()
                .flat_map(|t| t.rows.iter().map(move |r| (t.tier_idx, r.ref_str.clone(), r.ecpc)))
                .collect()
        };
        assert_eq!(sig(&first), sig(&second), "aggregation must be deterministic");
        let mx = first
            .iter()
            .flat_map(|t| t.rows.iter())
            .find(|r| r.ref_str == "custom-gw/mx")
            .expect("mx ranked");
        // eff_n-weighted CPC: (1*5 + 100*0.8)/101 = 0.8416; blended
        // with no predicted leg (no price book), ecpc reflects the
        // aggregated observed base within [0.80, 0.85] — never the
        // $5 SIMPLE row picked first.
        let ecpc = mx.ecpc.expect("mx priced from aggregated stats");
        assert!(
            (0.79..=0.90).contains(&ecpc),
            "aggregated ecpc must track the MEDIUM-weighted mean, got {ecpc}"
        );
    }

    fn refm(provider: &str, model: &str, variant: Option<&str>) -> ModelRef {
        ModelRef {
            provider: provider.to_string(),
            model: model.to_string(),
            variant: variant.map(str::to_string),
            cost_per_1k: None,
        }
    }

    fn simple_ctx() -> SessionContext {
        SessionContext {
            session_id: Some("s1".to_string()),
            affinity: None,
            is_child: false,
            parent_session_id: None,
            turn_index: None,
            router_key: "auto".to_string(),
            router_cfg: RouterCfg::default(),
            relay_headers: Vec::new(),
            aliases: crate::session_alias::SessionAliases::default(),
        }
    }

    fn cfg_enforce() -> Config {
        let v = json!({
            "version": "1",
            "mode": "enforce",
            "tiers": {
                "SIMPLE": [{"provider":"prov","model":"simple-0"}],
                "MEDIUM": [{"provider":"prov","model":"medium-0"},{"provider":"prov2","model":"medium-1"}],
                "COMPLEX": [{"provider":"prov","model":"complex-0"},{"provider":"prov3","model":"complex-1"}],
                "REASONING": [{"provider":"prov","model":"reasoning-0"}]
            },
            "struggleThreshold": 0.35,
            "escalationCap": 1,
            "ttlTable": {"defaultMs": 300000},
            "cooldownMs": 240000
        });
        parse_config_value(&v).expect("parse cfg")
    }

    fn cfg_shadow() -> Config {
        let v = json!({
            "version": "1",
            "mode": "shadow",
            "tiers": {
                "SIMPLE": [{"provider":"prov","model":"simple-0"}],
                "MEDIUM": [{"provider":"prov","model":"medium-0"}],
                "COMPLEX": [{"provider":"prov","model":"complex-0"}],
                "REASONING": [{"provider":"prov","model":"reasoning-0"}]
            },
            "struggleThreshold": 0.35,
            "escalationCap": 1,
            "ttlTable": {"defaultMs": 300000}
        });
        parse_config_value(&v).expect("parse cfg")
    }

    fn verdict(source: JevSource, tier: Option<Tier>, choice: Option<&str>, probs: Option<[f64; 4]>, from_server: bool) -> TierVerdict {
        TierVerdict {
            tier,
            choice: choice.map(str::to_string),
            probs,
            noul: 0.0,
            from_server,
            source,
            latency_ms: 0,
            error: None,
        }
    }

    fn ana_primary(ask: &str) -> RequestAnalysis {
        RequestAnalysis {
            purpose: Purpose::Primary,
            tier_ctx: TierContext { ask: ask.to_string(), prior: String::new(), assistant_tail: String::new(), prior_chars: 0 },
            evidence: String::new(),
            estimated_input_tokens: 10_000,
            tools: None,
            stream: false,
            max_tokens: None,
            checkpoint_hash: None,
            new_tool_results: vec![],
            force_fresh: false,
            tool_fail_count: 0,
            tool_fail_expected_count: 0,
            last_test_outcome: String::new(),
            ask_image_tokens: 0,
            task_type: String::new(),
        }
    }

    fn assert_float_usd(got: f64, want: f64, what: &str) {
        assert!((got - want).abs() < 1e-9, "{what}: got {got} want {want}");
    }

    fn catalog_row(conn: &str, model: &str, caps: Option<&str>) -> crate::store::CatalogRow {
        crate::store::CatalogRow {
            conn: conn.to_string(),
            model: model.to_string(),
            context_window: None,
            max_output_tokens: None,
            supports_vision: None,
            supports_document: None,
            supports_audio: None,
            supports_video: None,
            supports_tools: None,
            supports_reasoning: None,
            supports_prompt_caching: None,
            supports_effort_param: None,
            dialect: None,
            opencode_only: false,
            input_per_m: None,
            output_per_m: None,
            cached_input_per_m: None,
            cache_write_per_m: None,
            price_steps_json: None,
            step_inherited: false,
            tags_json: None,
            caps_extra_json: caps.map(str::to_string),
            updated_ms: None,
        }
    }

    // tierfix: live catalog rows carry NULL caps_extra_json for every
    // model; a present row with no ineligibility signal must stay
    // eligible, otherwise the brain filter empties every ladder and a
    // judged COMPLEX verdict produces no pick (chat serves ladder head).
    #[test]
    fn catalog_row_without_caps_signal_stays_eligible() {
        let rows = vec![catalog_row("custom-gw", "deepseek-v4.1-flash", None)];
        assert!(
            catalog_eligible_from_rows(&rows, "custom-gw", "deepseek-v4.1-flash"),
            "NULL-caps catalog row must not make the ref brain-ineligible"
        );
        let rows = vec![catalog_row("custom-gw", "deepseek-v4.1-flash", Some("{}"))];
        assert!(
            catalog_eligible_from_rows(&rows, "custom-gw", "deepseek-v4.1-flash"),
            "empty-caps catalog row must not make the ref brain-ineligible"
        );
        let rows = vec![catalog_row("custom-gw", "deepseek-v4.1-flash", Some("{\"eligible\":false}"))];
        assert!(
            !catalog_eligible_from_rows(&rows, "custom-gw", "deepseek-v4.1-flash"),
            "explicit eligible=false must stay ineligible"
        );
        let rows = vec![catalog_row("custom-gw", "deepseek-v4.1-flash", Some("{\"api\":\"responses\"}"))];
        assert!(
            catalog_eligible_from_rows(&rows, "custom-gw", "deepseek-v4.1-flash"),
            "row with api must stay eligible"
        );
    }

    #[test]
    fn paid_zen_row_without_funds_is_catalog_ineligible() {
        let caps = "{\"api\":\"chat-completions\",\"eligible\":true,\"zenRequiresBalance\":true}";
        let rows = vec![catalog_row("opencode-zen", "paid-chat", Some(caps))];
        assert!(
            !catalog_eligible_from_rows(&rows, "opencode-zen", "paid-chat"),
            "unfunded paid Zen ref must be catalog-ineligible"
        );
        let now = crate::upstream::now_ms();
        let funded = serde_json::json!({
            "api": "chat-completions",
            "eligible": true,
            "zenRequiresBalance": true,
            "zenEntitled": true,
            "zenEntitledAt": now
        })
        .to_string();
        let rows = vec![catalog_row("opencode-zen", "paid-chat", Some(&funded))];
        assert!(
            catalog_eligible_from_rows(&rows, "opencode-zen", "paid-chat"),
            "freshly entitled paid Zen ref stays catalog-eligible"
        );
        let manual = "{\"api\":\"chat-completions\",\"eligible\":true,\"zenRequiresBalance\":true,\"zenManualFunded\":true}";
        let rows = vec![catalog_row("opencode-zen", "paid-chat", Some(manual))];
        assert!(
            catalog_eligible_from_rows(&rows, "opencode-zen", "paid-chat"),
            "manual funded paid Zen ref stays catalog-eligible"
        );
    }

    // -- T3: typed run_step == step_json -------------------------------------

    #[test]
    fn typed_run_step_matches_step_json() {
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();

        // Brain parity: typed run_step (adapter path) == step_json on the
        // adapter's exact event bytes, setup via build_step_events.
        let mut st_a = State::default();
        let ana = ana_primary("design a migration");
        let v = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.05, 0.1, 0.8, 0.05]), true);
        let now = 1_700_000_000_000u64;

        let evs = adapter.build_step_events(&st_a, &cfg, &ctx, &ana, &v, now);
        assert_eq!(evs.len(), 1);
        let ev = evs[0].clone();
        assert_eq!(ev["type"], "prompt");
        assert_eq!(ev["current"]["provider"], "autorouter");
        assert_eq!(ev["current"]["model"], "Auto");
        // Share fields all present on the prompt trigger.
        for key in ["shareTierGroups", "shareWeights", "shareFreeRefs", "shareCounters", "shareServed"] {
            assert!(ev.get(key).is_some(), "missing {key} in prompt event: {ev}");
        }
        assert_eq!(ev["shareTierGroups"].as_array().unwrap().len(), 4);

        let state_json = serde_json::to_string(&st_a).expect("state json");
        let ev_json = ev.to_string();
        let cfg_json = normalize_config_json(&cfg).to_string();
        let out_json = machine::step_json(&state_json, &ev_json, &cfg_json).expect("step_json");
        let out: Value = serde_json::from_str(&out_json).expect("step out");

        let acts = adapter.step(&mut st_a, &cfg, &ctx, &ana, &v, now);
        assert_eq!(acts.len(), 1, "typed actions {acts:?}");
        assert_eq!(acts[0].type_, "switch");
        let typed_state = serde_json::to_value(&st_a).expect("typed state");
        assert_eq!(typed_state, out["state"], "typed state != step_json state");
        assert_eq!(serde_json::to_value(&acts).expect("acts"), out["actions"]);

        // `handle_event`/`on_error` parity on the adapter-built error
        // bytes + `ref_key_of` byte proof against brain cooldown keys.
        let err_target = refm("prov", "complex-0", None);
        let mut st_b = st_a.clone();
        let before = serde_json::to_string(&st_b).expect("state");
        let err_ev = adapter.build_event(
            &st_b,
            &cfg,
            &ctx,
            "model_error",
            json!({"ref": err_target.clone(), "kind": "failed"}),
            now + 1_000,
        );
        let out2: Value = serde_json::from_str(
            &machine::step_json(&before, &err_ev.to_string(), &cfg_json).expect("step_json err"),
        )
        .expect("out2");
        let acts2 = adapter.on_error(&mut st_b, &cfg, &ctx, &err_target, "failed", None, now + 1_000);
        assert_eq!(serde_json::to_value(&st_b).expect("st_b"), out2["state"]);
        assert_eq!(serde_json::to_value(&acts2).expect("acts2"), out2["actions"]);
        assert!(
            st_b.cooldowns.contains_key(&ref_key_of(&err_target)),
            "ref_key_of must equal the brain-inserted cooldown key; keys={:?}",
            st_b.cooldowns.keys().collect::<Vec<_>>()
        );
    }

    // -- T4: prompt keeps Auto-armed, commit pins ----------------------------

    #[test]
    fn prompt_event_keeps_auto_armed_and_pins_on_commit() {
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        assert!(st.on_auto);
        let ana = ana_primary("design a migration");
        let v = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.05, 0.1, 0.8, 0.05]), true);
        let now = 1_800_000_000_000u64;

        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
        assert_eq!(acts.len(), 1);
        assert_eq!(acts[0].type_, "switch");
        let q = acts[0].ref_.clone().expect("switch ref");
        assert_eq!(q, cfg.default_router.tiers[2][0], "first COMPLEX member");
        assert_eq!(st.pending_switch.as_ref().expect("pending").ref_, q);
        assert_eq!(st.pending_switch.as_ref().expect("pending").kind, "route");
        assert!(st.last_ref.is_none(), "pin must not commit before model_selected");
        assert!(st.on_auto, "prompt with picker current keeps Auto armed");

        // Engine serves Q: origin:"ours" commit pins + exactly one record.
        let commit = adapter.on_commit(&mut st, &cfg, &ctx, &q, now + 500);
        assert_eq!(commit.len(), 1, "exactly one record row: {commit:?}");
        assert_eq!(commit[0].type_, "record");
        let row = commit[0].row.clone().expect("row");
        assert_eq!(row.model, q);
        assert_eq!(row.cache_action, "switch");
        assert_eq!(row.via, "prompt");
        assert_eq!(st.last_ref.as_ref().unwrap(), &q);
        assert!(st.on_auto, "on_auto stays true after our commit");
        assert_eq!(st.tier.as_deref(), Some("COMPLEX"));
    }

    // -- T14: engine substitution alignment -----------------------------------

    #[test]
    fn engine_substitution_keeps_alignment_and_pin() {
        // Brain picks Q (COMPLEX[0]); engine context-excludes Q and serves
        // R (MEDIUM[0]). Alignment must swap pending to R, keep on_auto,
        // and record exactly one row for R with R's tier.
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        let ana = ana_primary("design a migration");
        let v_complex = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.05, 0.1, 0.8, 0.05]), true);
        let now = 1_900_000_000_000u64;
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v_complex, now);
        assert_eq!(acts[0].type_, "switch");
        let q = acts[0].ref_.clone().unwrap();
        assert_eq!(q, cfg.default_router.tiers[2][0]);
        let r = cfg.default_router.tiers[1][0].clone(); // MEDIUM row
        assert_ne!(q, r);

        let commit = adapter.on_commit(&mut st, &cfg, &ctx, &r, now + 750);
        assert_eq!(commit.len(), 1, "exactly one record row for R: {commit:?}");
        assert_eq!(commit[0].row.as_ref().unwrap().model, r);
        assert_eq!(st.last_ref.as_ref().unwrap(), &r, "pin must be R");
        assert_eq!(st.tier.as_deref(), Some("MEDIUM"), "state.tier must be R's tier");
        assert!(st.on_auto, "never on_auto=false on substitution");
        assert_eq!(commit[0].row.as_ref().unwrap().via, "prompt");
        assert!(
            matches!(commit[0].row.as_ref().unwrap().cache_action.as_str(), "stay" | "switch"),
            "cache_action must be stay or switch: {:?}",
            commit[0].row.as_ref().unwrap().cache_action
        );

        // Second ask still routes through the brain (gen bumps, action emitted).
        let gen_before = st.r#gen;
        let ana2 = ana_primary("another ask");
        let v2 = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let acts2 = adapter.step(&mut st, &cfg, &ctx, &ana2, &v2, now + 5_000);
        assert_eq!(st.r#gen, gen_before + 1, "second ask must run through brain prompt");
        assert!(!acts2.is_empty(), "second ask must emit brain action");
        assert!(st.on_auto, "Auto stays armed after substitution");
    }

    #[test]
    fn bare_grouped_pick_records_concrete_served_member() {
        // FIX2-3: the core step picks the bare tier ref itself
        // (provider:""). When the concrete member actually served is
        // confirmed, pin/confirm state must record THAT member - not
        // strand the session with the bare ref (on_auto off, pin lost).
        let cfg = parse_config_value(&json!({
            "version": "1",
            "mode": "enforce",
            "tiers": {
                "SIMPLE": [{"provider":"","model":"shared-model"}],
                "MEDIUM": [{"provider":"","model":"shared-model"}],
                "COMPLEX": [{"provider":"","model":"shared-model"}],
                "REASONING": [{"provider":"","model":"shared-model"}]
            },
            "struggleThreshold": 0.35,
            "escalationCap": 1,
            "ttlTable": {"defaultMs": 300000},
            "cooldownMs": 240000
        })).expect("bare tier cfg");
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        let ana = ana_primary("design migration");
        let v = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.05, 0.1, 0.8, 0.05]), true);
        let now = 2_000_000_000_000u64;
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
        let bare = acts.iter().find_map(|a| a.ref_.clone()).expect("step pick");
        assert_eq!(bare.provider, "", "core picks the bare ref: {bare:?}");
        // Proxy expands the bare ref and the concrete member serves.
        let served = refm("conA", "shared-model", None);
        let committed = adapter.on_commit(&mut st, &cfg, &ctx, &served, now + 100);
        assert!(st.on_auto, "concrete served member must confirm, not turn Auto off");
        assert_eq!(st.last_ref.as_ref().map(|r| (r.provider.as_str(), r.model.as_str())),
            Some(("conA", "shared-model")), "pin records the concrete member that served");
        assert!(committed.iter().any(|a| a.row.as_ref().is_some_and(|r| r.model.provider == "conA")),
            "recorded row names the concrete member: {committed:?}");
    }

    #[test]
    fn model_selected_ours_keeps_alignment_and_pin() {
        // Same-ref commit keeps the brain row (reuse path), while a
        // user-origin manual pick still turns Auto off (core semantics,
        // untouched by alignment).
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        let ana = ana_primary("design a migration");
        let v = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.05, 0.1, 0.8, 0.05]), true);
        let now = 2_000_000_000_000u64;
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
        let q = acts[0].ref_.clone().unwrap();
        let cause_before = st.pending_switch.as_ref().unwrap().row.as_ref().unwrap().cause.clone();
        let est_before = st.pending_switch.as_ref().unwrap().row.as_ref().unwrap().est_cost;

        // 1) our commit: row reused (cause intact), pin lands on q.
        let c = adapter.on_commit(&mut st, &cfg, &ctx, &q, now + 100);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].row.as_ref().unwrap().cause, cause_before, "reuse keeps brain cause");
        assert_float_usd(c[0].row.as_ref().unwrap().est_cost, est_before, "reuse keeps brain est");
        assert!(st.on_auto);
        assert_eq!(st.last_ref.as_ref().unwrap(), &q);

        // 2) manual user pick via handle_event: Auto off, no alignment.
        let manual = refm("prov", "medium-0", None);
        let acts_m = adapter.handle_event(
            &mut st,
            &cfg,
            &ctx,
            &json!({"type": "model_selected", "now": now + 2_000, "sessionID": "s1", "ref": manual.clone(), "origin": "user"}),
            now + 2_000,
        );
        assert!(acts_m.is_empty(), "manual pick records nothing");
        assert!(!st.on_auto, "manual pick disarms Auto (core semantics preserved)");
    }

    // -- force_fresh ----------------------------------------------------------

    #[test]
    fn force_fresh_clears_pin_fields() {
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let now = 2_500_000_000_000u64;

        // Warm MEDIUM pin (within 300 s TTL), then a SIMPLE (lower) verdict:
        // without force_fresh the warm pin beats the lower judge; with it
        // the pin fields clear pre-step and SIMPLE wins.
        let mut st = State::default();
        let ana_m0 = ana_primary("plan a migration");
        let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let a1 = adapter.step(&mut st, &cfg, &ctx, &ana_m0, &v_m, now);
        let m_ref = a1[0].ref_.clone().unwrap();
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &m_ref, now + 100);
        assert!(st.last_ref.is_some());
        assert!(st.switched_at.is_some());
        st.last_used_at = Some(now + 200);

        let ana_s = ana_primary("status check");
        let v_s = verdict(JevSource::Server, Some(Tier::Simple), Some("SIMPLE"), Some([0.9, 0.05, 0.03, 0.02]), true);
        // Not fresh: warm MEDIUM pin holds against lower SIMPLE judge.
        let hold = adapter.step(&mut st, &cfg, &ctx, &ana_s, &v_s, now + 1_000);
        assert_eq!(hold.len(), 1);
        assert_eq!(hold[0].type_, "switch", "warm pin refreshes via switch: {hold:?}");
        assert_eq!(hold[0].ref_.as_ref().unwrap(), &m_ref);
        let stay = adapter.on_commit(&mut st, &cfg, &ctx, &m_ref, now + 1_100);
        assert_eq!(stay[0].type_, "record");
        assert_eq!(stay[0].row.as_ref().unwrap().model, m_ref);
        assert!(st.last_used_at.is_some());
        assert!(st.switched_at.is_some());

        // Fresh: same SIMPLE verdict now repicks SIMPLE and pin was cleared
        // first, so neither switched_at nor last_used_at survives pre-commit.
        st.last_used_at = Some(now + 500);
        let mut ana_f = ana_s.clone();
        ana_f.force_fresh = true;
        let fresh = adapter.step(&mut st, &cfg, &ctx, &ana_f, &v_s, now + 2_000);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].type_, "switch", "fresh ask switches: {fresh:?}");
        let s0 = cfg.default_router.tiers[0][0].clone();
        assert_eq!(fresh[0].ref_.as_ref().unwrap(), &s0);
        assert_eq!(st.switched_at, None, "force_fresh cleared switched_at");
        assert_eq!(st.last_used_at, None, "force_fresh cleared last_used_at and picker prompt leaves it");
    }

    // -- jev object shape ------------------------------------------------------

    #[test]
    fn tier_choice_always_string_and_probs_present_only() {
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let st = State::default();
        let ana = ana_primary("ask");
        let now = 3_000_000_000_000u64;

        // choice present wins over tier; probs clamped to [0,1].
        let mut v1 = verdict(JevSource::Server, Some(Tier::Complex), Some("SIMPLE"), Some([1.5, -0.2, 0.3, f64::NAN]), true);
        v1.noul = 0.9;
        let ev = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v1, now);
        let jev = &ev["jev"];
        assert!(jev.is_object(), "jev object expected: {jev}");
        assert_eq!(jev["tierChoice"], "SIMPLE", "explicit choice always emitted verbatim");
        assert_eq!(jev["tierProbsFromServer"], true);
        // Only present finite entries, clamped.
        let probs = jev["tierProbs"].as_object().unwrap();
        assert_eq!(probs.get("simple").unwrap(), &json!(1.0));
        assert_eq!(probs.get("medium").unwrap(), &json!(0.0));
        assert_eq!(probs.get("complex").unwrap(), &json!(0.3));
        assert!(probs.get("reasoning").is_none(), "non-finite entry omitted: {probs:?}");
        // noul from state-hash map (absent => 0, never verdict.noul).
        assert_eq!(jev["struggleNoul"], 0.0);

        // choice absent => fallback to tier name; still always a string.
        let v2 = verdict(JevSource::Server, Some(Tier::Medium), None, Some([0.1, 0.7, 0.1, 0.1]), true);
        assert_eq!(adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v2, now)["jev"]["tierChoice"], "MEDIUM");
        // Coalesced also sends the object.
        let v3 = verdict(JevSource::Coalesced, Some(Tier::Reasoning), None, Some([0.0, 0.0, 0.2, 0.8]), true);
        assert!(adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v3, now)["jev"].is_object());
        // Heuristic / Disabled / no-tier => null.
        for (src, tier) in [(JevSource::Heuristic, Some(Tier::Medium)), (JevSource::Disabled, None), (JevSource::Server, None)] {
            let vv = verdict(src, tier, None, None, false);
            assert_eq!(
                adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &vv, now)["jev"],
                Value::Null,
                "source={src:?} tier={tier:?} must send jev:null"
            );
        }
    }

    #[test]
    fn heavy_prompt_server_complex_picks_complex() {
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        let ana = ana_primary("Design and implement a distributed consensus protocol in Rust. Prove safety with a model-checking plan.");
        let v = verdict(
            JevSource::Server,
            Some(Tier::Complex),
            Some("COMPLEX"),
            Some([0.0318, 0.0519, 0.8878, 0.0284]),
            true,
        );
        let actions = adapter.step(&mut st, &cfg, &ctx, &ana, &v, 3_100_000_000_000u64);
        assert_eq!(actions.len(), 1, "one action: {actions:?}");
        let a = &actions[0];
        assert_eq!(a.ref_.as_ref().unwrap().model, "complex-0", "switch ref: {a:?}");
    }

    #[test]
    fn noul_from_state_hash_map() {
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        let ana = ana_primary("still broken after the fix");
        let v = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.7, 0.1, 0.1]), true);
        // Absent key => 0.0 ...
        let ev0 = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v, 3_100_000_000_000u64);
        assert_eq!(ev0["jev"]["struggleNoul"], 0.0);
        // ... recorded under sha256(build_tier_state) => clamped value rides.
        adapter.record_noul(&ana.tier_ctx, 1.7);
        let ev1 = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v, 3_100_000_000_000u64);
        assert_eq!(ev1["jev"]["struggleNoul"], 1.0, "noul clamped to [0,1]");
        // A different prior state hashes differently (key isolation).
        let mut ana2 = ana.clone();
        ana2.tier_ctx.prior = "earlier work".to_string();
        let ev2 = adapter.prompt_event_json(&st, &cfg, &ctx, &ana2, &v, 3_100_000_000_000u64);
        assert_eq!(ev2["jev"]["struggleNoul"], 0.0, "hash differs per state");
        let _ = &mut st;
    }

    // -- T6 / floor / warm -----------------------------------------------------

    #[test]
    fn warm_pin_beats_lower_judge_tier() {
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        let now = 4_000_000_000_000u64;
        // Pin a MEDIUM model warm (within 300 s TTL).
        let ana_m = ana_primary("plan a migration");
        let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let a1 = adapter.step(&mut st, &cfg, &ctx, &ana_m, &v_m, now);
        let m_ref = a1[0].ref_.clone().unwrap();
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &m_ref, now + 100);
        // Lower judge (SIMPLE) while warm: pin holds (brain re-confirms
        // the pin via a switch to it, engine commits => stay record).
        let ana_s = ana_primary("status check");
        let v_s = verdict(JevSource::Server, Some(Tier::Simple), Some("SIMPLE"), Some([0.9, 0.05, 0.03, 0.02]), true);
        let hold = adapter.step(&mut st, &cfg, &ctx, &ana_s, &v_s, now + 5_000);
        assert_eq!(hold[0].type_, "switch");
        assert_eq!(hold[0].ref_.as_ref().unwrap(), &m_ref);
        let stay = adapter.on_commit(&mut st, &cfg, &ctx, &m_ref, now + 5_100);
        assert_eq!(stay[0].row.as_ref().unwrap().model, m_ref);
        assert_eq!(stay[0].row.as_ref().unwrap().cache_action, "stay");
        // Core decide_json on identical input agrees on model/cause.
        let input = json!({
            "tierProbs": {"simple": 0.9, "medium": 0.05, "complex": 0.03, "reasoning": 0.02},
            "struggleNoul": 0.0,
            "pin": {"provider": m_ref.provider, "model": m_ref.model},
            "prompt": "status check",
            "contextTokens": 10000,
            "ttlCold": false,
            "tiers": cfg.default_router.tiers,
        });
        let dec: Value = serde_json::from_str(&autorouter_core_impl::decide_json(input.to_string()).expect("decide"))
            .expect("decision json");
        assert_eq!(
            serde_json::to_value(&stay[0].row.as_ref().unwrap().model).unwrap(),
            dec["model"],
            "brain action == core decide model"
        );
        // Expired TTL (301 s quiet): lower judge now wins (switch to SIMPLE).
        let later = adapter.step(&mut st, &cfg, &ctx, &ana_s, &v_s, now + 301_000);
        assert_eq!(later[0].type_, "switch", "expired TTL must repick: {later:?}");
        assert_eq!(later[0].ref_.as_ref().unwrap().model, "simple-0");
    }

    #[test]
    fn enforce_step_with_fresh_verdict_moves_off_stale_pin() {
        // Regression: enforce + unjudged (None) verdict + warm pin returned
        // no step, so the proxy served the stale pin even for a fresh ask.
        // A judged verdict (Server tier present) must step and move.
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        let now = 4_600_000_000_000u64;
        // Pin SIMPLE warm via a judged SIMPLE ask + commit.
        let ana_s = ana_primary("status check");
        let v_s = verdict(JevSource::Server, Some(Tier::Simple), Some("SIMPLE"), Some([0.9, 0.05, 0.03, 0.02]), true);
        let a1 = adapter.step(&mut st, &cfg, &ctx, &ana_s, &v_s, now);
        let s_ref = a1[0].ref_.clone().expect("simple switch");
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &s_ref, now + 100);
        assert_eq!(st.tier.as_deref(), Some("SIMPLE"));
        // Fresh judged COMPLEX ask (warm pin): must step, not hold.
        let ana_c = ana_primary("diagnose the intermittent failure");
        let v_c = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.05, 0.1, 0.8, 0.05]), true);
        let a2 = adapter.step(&mut st, &cfg, &ctx, &ana_c, &v_c, now + 5_000);
        assert_eq!(a2.len(), 1, "fresh verdict must step: {a2:?}");
        assert_eq!(a2[0].type_, "switch");
        assert_eq!(a2[0].ref_.as_ref().unwrap().model, "complex-0");
        // Unjudged None verdict + warm pin: still holds (no step) by design.
        let v_none = verdict(JevSource::Heuristic, None, None, None, false);
        let a3 = adapter.step(&mut st, &cfg, &ctx, &ana_c, &v_none, now + 6_000);
        assert!(a3.is_empty(), "unjudged hold preserved: {a3:?}");
        // Fallback-stamped Heuristic SIMPLE (judge failed) must NOT step as
        // if judged: it would demote a warm COMPLEX pin to SIMPLE in enforce
        // while shadow (clone + record-only) shows the judged tier. The
        // step gate keys on tier.is_none(), so the fallback tier defeats
        // the hold — regression test for the enforce SIMPLE collapse.
        let v_fb = verdict(JevSource::Heuristic, Some(Tier::Simple), Some("SIMPLE"), None, false);
        let a4 = adapter.step(&mut st, &cfg, &ctx, &ana_c, &v_fb, now + 7_000);
        assert!(a4.is_empty(), "fallback verdict must hold pin like unjudged: {a4:?}");
    }

    #[test]
    fn choice_rule_complex_floor_and_no_aba() {
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let now = 4_500_000_000_000u64;
        // P(COMPLEX)=0.45, P(REASONING)=0.05, P(MEDIUM)=0.50 with choice
        // COMPLEX and from_server:true -> floor keeps COMPLEX (0.45 >= 0.40).
        let ana = ana_primary("design a migration");
        let v = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.0, 0.50, 0.45, 0.05]), true);
        let mut st = State::default();
        let a = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
        assert_eq!(a[0].ref_.as_ref().unwrap().model, "complex-0", "floor keeps COMPLEX");
        // Floor triggers only from_server: same probs with from_server:false
        // (choice one-hot) pick COMPLEX by choice verbatim too, and a low
        // P(COMPLEX) demotes only when from_server is true.
        let v_low = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.1, 0.55, 0.30, 0.05]), true);
        let mut st2 = State::default();
        let a2 = adapter.step(&mut st2, &cfg, &ctx, &ana, &v_low, now);
        assert_eq!(a2[0].ref_.as_ref().unwrap().model, "medium-0", "from_server low complex demotes to MEDIUM");
        let v_onehot = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.0, 0.0, 1.0, 0.0]), false);
        let mut st3 = State::default();
        let a3 = adapter.step(&mut st3, &cfg, &ctx, &ana, &v_onehot, now);
        assert_eq!(a3[0].ref_.as_ref().unwrap().model, "complex-0", "one-hot never demotes");
        // No A->B->A inside TTL: after pinning MEDIUM c-model warm, a low
        // COMPLEX judge keeps the pin (no sideways flip).
        let mut st4 = State::default();
        let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let a4 = adapter.step(&mut st4, &cfg, &ctx, &ana, &v_m, now);
        let m_ref = a4[0].ref_.clone().unwrap();
        let _ = adapter.on_commit(&mut st4, &cfg, &ctx, &m_ref, now + 50);
        let hold_sw = adapter.step(&mut st4, &cfg, &ctx, &ana, &v_m, now + 1_000);
        assert_eq!(hold_sw[0].ref_.as_ref().unwrap(), &m_ref, "no sideways flip inside TTL");
        let hold = adapter.on_commit(&mut st4, &cfg, &ctx, &m_ref, now + 1_100);
        assert_eq!(hold[0].row.as_ref().unwrap().model, m_ref);
    }

    #[test]
    fn autorouter_current_records_once() {
        // Warm-pinned second ask: current is still the picker (never the
        // pin) and exactly one model_selected record results.
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        let now = 5_000_000_000_000u64;
        let ana = ana_primary("plan a migration");
        let v = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let a1 = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
        let pin = a1[0].ref_.clone().unwrap();
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &pin, now + 100);
        // The NEXT prompt still presents the picker (not the pin) ...
        let second = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v, now + 2_000);
        assert_eq!(second["current"]["provider"], "autorouter");
        assert_eq!(second["current"]["model"], "Auto");
        // ... so the brain re-confirms with a switch and the engine's
        // single our-commit yields exactly one record (no dup row).
        let a2 = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now + 2_000);
        assert_eq!(a2.len(), 1);
        let refs: Vec<&ModelRef> = a2.iter().filter_map(|a| a.ref_.as_ref()).collect();
        assert_eq!(refs.len(), 1);
        let commit = adapter.on_commit(&mut st, &cfg, &ctx, &pin, now + 2_500);
        assert_eq!(commit.len(), 1);
        assert_eq!(commit[0].row.as_ref().unwrap().model, pin);
        assert_eq!(st.last_ref.as_ref().unwrap(), &pin);
    }

    // -- ToolLoop / no cue promotion ------------------------------------------

    #[test]
    fn tool_loop_mechanical_escalates_once_via_core_only() {
        // Prompt MEDIUM pin, then repeated identical failing tool calls:
        // escalation arrives only through core `tool_result`
        // (`struggle_escalates` repeat>=3) and caps at escalationCap=1.
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        let now = 5_500_000_000_000u64;
        let v_m = |noul: f64| TierVerdict {
            tier: Some(Tier::Medium),
            choice: Some("MEDIUM".to_string()),
            probs: Some([0.1, 0.8, 0.05, 0.05]),
            noul,
            from_server: true,
            source: JevSource::Server,
            latency_ms: 0,
            error: None,
        };
        let a1 = adapter.step(&mut st, &cfg, &ctx, &ana_primary("plan a migration"), &v_m(0.0), now);
        let pin = a1[0].ref_.clone().unwrap();
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &pin, now + 100);
        assert_eq!(st.pending_ref.as_ref().unwrap(), &pin);
        let sig = |fails: bool| ToolResultSig {
            call_id: "c1".to_string(),
            tool: "shell.exec".to_string(),
            args_json: "{\"cmd\":\"test\"}".to_string(),
            signature: "shell.exec:test".to_string(),
            failed: fails,
            expected_failure: false,
            error_kind: None,
        };
        let ana_tools = |sigs: Vec<ToolResultSig>| RequestAnalysis {
            purpose: Purpose::ToolLoop,
            tier_ctx: ana_primary("plan a migration").tier_ctx.clone(),
            evidence: String::new(),
            estimated_input_tokens: 10_000,
            tools: None,
            stream: false,
            max_tokens: None,
            checkpoint_hash: None,
            new_tool_results: sigs,
            force_fresh: false,
            tool_fail_count: 0,
            tool_fail_expected_count: 0,
            last_test_outcome: String::new(),
            ask_image_tokens: 0,
            task_type: String::new(),
        };
        // Three identical failures in one turn -> escalated switch once.
        let esc = adapter.step(&mut st, &cfg, &ctx, &ana_tools(vec![sig(true), sig(true), sig(true)]), &v_m(0.0), now + 1_000);
        let switches: Vec<_> = esc.iter().filter(|a| a.type_ == "switch").collect();
        assert_eq!(switches.len(), 1, "exactly one escalation switch: {esc:?}");
        let escal_ref = switches[0].ref_.clone().unwrap();
        let ck = st.pending_switch.as_ref().unwrap().kind.clone();
        assert_eq!(ck, "escalate");
        // Confirm escalation, then another failing turn does NOT switch again
        // (bumps reached cap 1; same-turn repeats included).
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &escal_ref, now + 2_000);
        assert_eq!(st.bumps, 1);
        let again = adapter.step(&mut st, &cfg, &ctx, &ana_tools(vec![sig(true), sig(true), sig(true)]), &v_m(0.0), now + 3_000);
        assert!(
            again.iter().all(|a| a.type_ != "switch"),
            "no second escalation same turn (cap): {again:?}"
        );
        let _ = adapter.on_settle(&mut st, &cfg, &ctx, "succeeded", now + 4_000);
        assert_eq!(st.bumps, 0, "settle resets bumps");
        assert_eq!(st.mechanical.repeat_count, 0, "settle resets mechanical");
    }

    fn search148_fixture() -> Vec<Value> {
        let raw = include_str!("../../../test-vectors/jev_s10/search148.json");
        serde_json::from_str(raw).expect("search148 fixture")
    }

    #[test]
    fn no_cue_promotion_outside_core() {
        // syn-repeat-fail golden ask is struggling-COMPLEX by judge, but fed
        // JEV MEDIUM the adapter must NOT promote on cues: pick stays
        // MEDIUM until mechanical evidence arrives through tool_results.
        let fixture = search148_fixture();
        let case = fixture
            .iter()
            .find(|c| c["id"] == "syn-repeat-fail")
            .expect("syn-repeat-fail case present in search148.json")
            .clone();
        let messages = case["messages"].as_array().expect("messages").clone();
        let tier_ctx = crate::jev::conversation_parts(&messages);
        assert!(!tier_ctx.ask.trim().is_empty(), "ask extracted: {tier_ctx:?}");
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        let now = 6_000_000_000_000u64;
        let ana = RequestAnalysis {
            purpose: Purpose::Primary,
            tier_ctx: tier_ctx.clone(),
            evidence: "same stale pages, twice".to_string(),
            estimated_input_tokens: 10_000,
            tools: None,
            stream: false,
            max_tokens: None,
            checkpoint_hash: None,
            new_tool_results: vec![],
            force_fresh: false,
            tool_fail_count: 0,
            tool_fail_expected_count: 0,
            last_test_outcome: String::new(),
            ask_image_tokens: 0,
            task_type: String::new(),
        };
        // JEV verdict MEDIUM (below gold COMPLEX) is trusted as-is on prompt.
        let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.7, 0.15, 0.05]), true);
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v_m, now);
        assert_eq!(acts[0].type_, "switch");
        let picked = acts[0].ref_.clone().unwrap();
        assert_eq!(picked.model, "medium-0", "cue ask stays MEDIUM (no server-side promotion)");
        assert_eq!(picked.provider, "prov");
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &picked, now + 100);
        // Escalation exists only via mechanical evidence through tool_results.
        let sig = ToolResultSig {
            call_id: "c9".to_string(),
            tool: "shell.exec".to_string(),
            args_json: "{\"cmd\":\"purge\"}".to_string(),
            signature: "shell.exec:purge".to_string(),
            failed: true,
            expected_failure: false,
            error_kind: None,
        };
        let ana_t = RequestAnalysis {
            purpose: Purpose::ToolLoop,
            tier_ctx: tier_ctx.clone(),
            evidence: String::new(),
            estimated_input_tokens: 10_000,
            tools: None,
            stream: false,
            max_tokens: None,
            checkpoint_hash: None,
            new_tool_results: vec![sig.clone(), sig.clone(), sig.clone()],
            force_fresh: false,
            tool_fail_count: 0,
            tool_fail_expected_count: 0,
            last_test_outcome: String::new(),
            ask_image_tokens: 0,
            task_type: String::new(),
        };
        let esc = adapter.step(&mut st, &cfg, &ctx, &ana_t, &v_m, now + 1_000);
        assert!(esc.iter().any(|a| a.type_ == "switch"), "mechanical escalation via core: {esc:?}");
    }

    // -- T13 / cooldown floors ---------------------------------------------------

    #[test]
    fn error_cooldown_and_retry_after_floor() {
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let now = 7_000_000_000_000u64;
        let mut st = State::default();
        // Pin MEDIUM-0.
        let ana = ana_primary("plan a migration");
        let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let a1 = adapter.step(&mut st, &cfg, &ctx, &ana, &v_m, now);
        let pin = a1[0].ref_.clone().unwrap();
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &pin, now + 100);

        // Irrelevant model error: cools only, never switches, pin kept.
        let junk = refm("other", "junk", None);
        let irr = adapter.on_error(&mut st, &cfg, &ctx, &junk, "failed", None, now + 1_000);
        assert!(irr.is_empty(), "irrelevant error emits no switch: {irr:?}");
        assert_eq!(st.cooldowns.get(&ref_key_of(&junk)).copied(), Some(now + 1_000 + 240_000));
        assert_eq!(st.last_ref.as_ref().unwrap(), &pin);

        // Relevant failure with Retry-After 600 s: floor capped at 1 h and
        // raised above brain cooldown; recovery switches next MEDIUM rung.
        let pinned = adapter.on_error(&mut st, &cfg, &ctx, &pin, "failed", Some(600_000), now + 2_000);
        assert!(pinned.iter().any(|a| a.type_ == "switch"), "relevant error recovers: {pinned:?}");
        let until = st.cooldowns.get(&ref_key_of(&pin)).copied().unwrap_or(0);
        assert_eq!(until, now + 2_000 + 600_000, "Retry-After floor wins over 240 s brain cooldown");
        // Floor list merges only-er (lower floor is a no-op in Enforce).
        // The junk ref stays cooled from its brain 240 s floor; a weaker
        // floor must never pull it forward.
        let junk_until = st.cooldowns[&ref_key_of(&junk)];
        adapter.set_cooldown_floor(&junk, now + 5_000);
        let _ = adapter.on_error(&mut st, &cfg, &ctx, &refm("other", "x", None), "failed", None, now + 3_000);
        if let Some(v) = st.cooldowns.get(&ref_key_of(&junk)) {
            assert!(*v >= junk_until, "floor never lowers");
        }

        // Shadow: model_error is a strict routing no-op (no cooldown, no
        // clear, no pending mutation); matches `step_json` on identical
        // bytes (core `run_step` stamps `state.router` label pre-dispatch).
        let shadow_cfg = cfg_shadow();
        let mut st_s = State::default();
        let before_json = serde_json::to_string(&st_s).unwrap();
        let shadow_err_ev = adapter.build_event(
            &st_s,
            &shadow_cfg,
            &ctx,
            "model_error",
            json!({"ref": pin.clone(), "kind": "failed"}),
            now,
        );
        let expected: Value = serde_json::from_str(
            &machine::step_json(
                &before_json,
                &shadow_err_ev.to_string(),
                &normalize_config_json(&shadow_cfg).to_string(),
            )
            .expect("shadow step_json"),
        )
        .unwrap();
        let out = adapter.on_error(&mut st_s, &shadow_cfg, &ctx, &pin, "failed", Some(60_000), now);
        assert!(out.is_empty());
        assert!(st_s.cooldowns.is_empty(), "shadow never cools");
        assert_eq!(serde_json::to_value(&st_s).unwrap(), expected["state"]);
    }

    // -- T9/T32 share hydration ---------------------------------------------------

    // Issue 3: twin created after pricing must copy source cost.
    // RED until twin cost_per_1k = src.cost_per_1k.
    #[test]
    fn go_sibling_twin_copies_source_cost() {
        use crate::connections::{connection_defaults, ConnectionKind};
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let conns = ["opencode-go", "opencode"]
            .iter()
            .map(|id| connection_defaults(id, &ConnectionKind::OpenCodeGo))
            .collect::<Vec<_>>();
        let svc = Arc::new(CatalogService::new(store.clone(), conns));
        svc.refresh_from_payload(
            "opencode-go",
            r#"{"data":[{"id":"m0","api":"chat-completions","limit":{"context":128000}}]}"#,
        )
        .unwrap();
        svc.refresh_from_payload(
            "opencode",
            r#"{"data":[{"id":"m0","api":"chat-completions","limit":{"context":128000}}]}"#,
        )
        .unwrap();
        store.shutdown().unwrap();
        let adapter = CoreAdapter::default();
        adapter.set_catalog(svc);
        adapter.share.set_go_expansion(true, vec!["opencode-go".into(), "opencode".into()]);
        let v = json!({
            "version": "1", "mode": "enforce",
            "tiers": {
                "SIMPLE": [{"provider": "opencode-go", "model": "m0", "variant": "max", "costPer1k": 2.5}],
                "MEDIUM": [], "COMPLEX": [], "REASONING": []
            }
        });
        let cfg = parse_config_value(&v).expect("cfg");
        let out = adapter.expand_go_siblings(&cfg);
        let ladder = &out.default_router.tiers[0];
        let twin = ladder
            .iter()
            .find(|m| m.provider == "opencode" && m.model == "m0")
            .expect("sibling twin present");
        assert_eq!(twin.variant.as_deref(), Some("max"), "twin keeps #max variant");
        assert_eq!(twin.cost_per_1k, Some(2.5), "twin copies source cost after pricing");
    }

    fn share_cfg(mode: &str) -> Config {
        let v = json!({
            "version": "1",
            "mode": mode,
            "tiers": {
                "SIMPLE": [{"provider":"prov","model":"simple-0"}],
                "MEDIUM": [
                    "pa/m0#low",
                    "pb/m0#max",
                    {"provider":"pc","model":"outside"},
                    {"provider":"opencode","model":"free-model"},
                    {"provider":"pz","model":"fast-free"}
                ],
                "COMPLEX": [{"provider":"prov","model":"complex-0"}],
                "REASONING": [{"provider":"prov","model":"reasoning-0"}]
            },
            "shareGroups": {
                "MEDIUM": [["pa/m0#low", "pb/m0#max"]]
            },
            "struggleThreshold": 0.35,
            "escalationCap": 1,
            "ttlTable": {"defaultMs": 300000},
            "cooldownMs": 240000
        });
        parse_config_value(&v).expect("share cfg")
    }

    fn fetched_at(now_ms: u64, age_ms: u64) -> String {
        let t = (now_ms as i64 - age_ms as i64) as i64;
        chrono::DateTime::from_timestamp_millis(t)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    #[test]
    fn last_resort_providers_stamped_iff_sharing_and_ticked() {
        let cfg = share_cfg("enforce");
        let ctx = simple_ctx();
        let now = 8_000_000_000_000u64;
        let usage = json!({
            "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.2, "status": "ok"},
            "pb": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.8, "status": "ok"}
        });
        // Base doc: both Go providers ticked (explicit list). pc is unticked.
        let base_dw = json!({
            "duskrouter": {
                "connections": {
                    "pa": {"type": "opencode-go"},
                    "pb": {"type": "opencode-go"},
                    "pc": {"type": "openrouter"},
                },
                "dynamicWeighting": {
                    "autoGroupProviders": ["pa", "pb"],
                    "sharing": true,
                    "lastResortProviders": ["pb", "pc"]
                }
            }
        });
        let snap = |dw: &Value| {
            let a = CoreAdapter::default();
            let mut d = json!({"usage": usage.clone(), "providers": {}, "duskrouter": dw});
            d["duskrouter"] = dw.clone();
            a.set_allowance_snapshot(d);
            let mut st = State::default();
            let ana = ana_primary("plan a migration");
            let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
            a.prompt_event_json(&st, &cfg, &ctx, &ana, &v_m, now)
        };
        // Sharing on: only ticked pb stamped (pc marked but unticked -> excluded).
        let ev = snap(&base_dw["duskrouter"]);
        assert_eq!(ev["lastResortProviders"], json!(["pb"]),
            "only marked + ticked providers stamped: {ev}");
        // Sharing off: field absent entirely.
        let mut off = base_dw.clone();
        off["duskrouter"]["dynamicWeighting"]["sharing"] = json!(false);
        let ev_off = snap(&off["duskrouter"]);
        assert!(ev_off.get("lastResortProviders").is_none(),
            "sharing off must not stamp: {ev_off}");
        // Absent key: field absent (nobody last-resort).
        let mut absent = base_dw.clone();
        absent["duskrouter"]["dynamicWeighting"].as_object_mut().unwrap().remove("lastResortProviders");
        let ev_absent = snap(&absent["duskrouter"]);
        assert!(ev_absent.get("lastResortProviders").is_none(),
            "absent key must not stamp: {ev_absent}");
    }

    #[test]
    fn share_fields_on_all_triggers_and_counters() {
        let cfg = share_cfg("enforce");
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let now = 8_000_000_000_000u64;
        adapter.set_allowance_snapshot(json!({
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.2, "status": "ok"},
                "pb": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.8, "status": "ok"}
            },
            "providers": {}
        }));

        // Prompt event carries all five fields; groups are canonical strings.
        let mut st = State::default();
        let ana = ana_primary("plan a migration");
        let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let ev = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v_m, now);
        for key in ["shareTierGroups", "shareWeights", "shareFreeRefs", "shareCounters", "shareServed"] {
            assert!(ev.get(key).is_some(), "prompt missing {key}");
        }
        assert_eq!(
            ev["shareTierGroups"],
            json!([[], [["pa/m0#low", "pb/m0#max"]], [], []]),
            "4-tier canon_ref groups"
        );
        assert_eq!(ev["shareWeights"]["pa/m0"], 0.2);
        assert_eq!(ev["shareWeights"]["pb/m0"], 0.8);
        assert!(ev["shareWeights"].get("pa").is_none(), "bare provider key only with Go-split");
        assert!(ev["shareWeights"].get("pb").is_none());

        // Weighted pick chooses the heavier sibling (0.8) and pre-counts it.
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v_m, now);
        assert_eq!(acts[0].ref_.as_ref().unwrap().provider, "pb", "weighted pick: {acts:?}");
        assert_float_usd(
            adapter.share.group_served("auto", 1, 0, "pb"),
            1.0,
            "pre-counted grouped serve",
        );
        // Next prompt embeds counter + served for the group.
        let ev2 = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v_m, now + 1_000);
        assert_eq!(ev2["shareCounters"]["1.0"], 1.0);
        assert_eq!(ev2["shareServed"]["1.0|pb"], 1.0);
        // tool_result + model_error + model_selected + turn_settled also carry all five.
        let pin = refm("pb", "m0", Some("max"));
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &pin, now + 1_500);
        let tool_ev = adapter.tool_result_event_json(
            &st,
            &cfg,
            &ctx,
            &ana,
            &ToolResultSig {
                call_id: "c".to_string(),
                tool: "shell.read".to_string(),
                args_json: "{}".to_string(),
                signature: "shell.read:{}".to_string(),
                failed: false,
                expected_failure: false,
                error_kind: None,
            },
            now + 2_000,
        );
        let err_ev = adapter.build_event(&st, &cfg, &ctx, "model_error", json!({"ref": pin.clone(), "kind": "failed"}), now + 2_500);
        let sel_ev = adapter.build_event(&st, &cfg, &ctx, "model_selected", json!({"ref": pin.clone(), "origin": "ours"}), now + 3_000);
        let set_ev = adapter.build_event(&st, &cfg, &ctx, "turn_settled", json!({"outcome": "succeeded"}), now + 3_500);
        for e in [tool_ev, err_ev, sel_ev, set_ev] {
            assert_eq!(e["shareTierGroups"].as_array().unwrap().len(), 4);
            assert!(e.get("shareWeights").is_some() && e.get("shareFreeRefs").is_some());
            assert!(e.get("shareCounters").is_some() && e.get("shareServed").is_some());
        }

        // Go-split on: bare provider keys ride (per-ref keys still present).
        adapter.set_go_split(true);
        let ev_split = adapter.build_event(&st, &cfg, &ctx, "turn_settled", json!({"outcome": "succeeded"}), now + 4_000);
        assert_eq!(ev_split["shareWeights"]["pa"], 0.2);
        assert_eq!(ev_split["shareWeights"]["pa/m0"], 0.2);

        // Exhausted (0) group member is banned by decide (used-up).
        adapter.set_go_split(false);
        adapter.set_allowance_snapshot(json!({
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.0, "status": "exhausted"},
                "pb": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.8, "status": "ok"}
            },
            "providers": {}
        }));
        let mut st_ex = State::default();
        let ex = adapter.step(&mut st_ex, &cfg, &ctx, &ana, &v_m, now + 10_000);
        assert_ne!(ex[0].ref_.as_ref().unwrap().provider, "pa", "used-up member banned");
        assert!(ex.iter().all(|a| a.type_ != "record"), "ban must not record a stay: {ex:?}");
        // Direct reset proof on the FIRST attach after eligible change
        // (no intervening step/serve): pre-seed serves under the old
        // {pa,pb} signature, then flip eligibility (pa exhausted) and
        // verify the next attach drops ONLY the departed provider's
        // counters (W2 defect 2: whole-map wipe pinned every pick to
        // the ladder head); still-eligible pb keeps its count.
        adapter.set_allowance_snapshot(json!({
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.2, "status": "ok"},
                "pb": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.8, "status": "ok"}
            },
            "providers": {}
        }));
        let _ = adapter.prompt_event_json(&State::default(), &cfg, &ctx, &ana, &v_m, now + 11_000); // seeds {pa,pb}
        {
            let mut inner = adapter.share.inner.lock().unwrap_or_else(|e| e.into_inner());
            let internal = group_internal_key("auto", 1, 0);
            let slot = inner.served_by_group.entry(internal).or_default();
            slot.insert("pb".to_string(), 3.0);
            slot.insert("pa".to_string(), 2.0);
        }
        assert_float_usd(adapter.share.group_counter("auto", 1, 0), 5.0, "seeded 3 pb + 2 pa serves");
        adapter.set_allowance_snapshot(json!({
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.0, "status": "exhausted"},
                "pb": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.8, "status": "ok"}
            },
            "providers": {}
        }));
        let ev_reset = adapter.prompt_event_json(&State::default(), &cfg, &ctx, &ana, &v_m, now + 11_500);
        // pa departed eligibility; pb (still eligible) keeps its count.
        assert_eq!(ev_reset["shareCounters"], json!({"1.0": 3.0}), "only departed counters drop: {ev_reset}");
        assert_eq!(ev_reset["shareServed"], json!({"1.0|pb": 3.0}), "only departed served drops: {ev_reset}");
        assert_float_usd(adapter.share.group_counter("auto", 1, 0), 3.0, "pb count survives eligible change");

        // Boundary (core/JS): exactly 240_000 ms old is still fresh;
        // 240_001 ms is stale/unknown and omitted. Ages are relative to
        // the prompt time `now + 20_000`.
        adapter.set_allowance_snapshot(json!({
            "usage": {
                "pa": {"fetchedAt": fetched_at(now + 20_000, 240_000), "tightestRemaining": 0.9, "status": "ok"},
                "pb": {"fetchedAt": fetched_at(now + 20_000, 240_000), "tightestRemaining": 0.9, "status": "ok"}
            },
            "providers": {}
        }));
        let ev_edge = adapter.prompt_event_json(&st_ex, &cfg, &ctx, &ana, &v_m, now + 20_000);
        assert_eq!(ev_edge["shareWeights"]["pa/m0"], 0.9, "240_000 ms boundary is fresh: {ev_edge}");
        assert_eq!(ev_edge["shareWeights"]["pb/m0"], 0.9, "240_000 ms boundary is fresh: {ev_edge}");

        adapter.set_allowance_snapshot(json!({
            "usage": {
                "pa": {"fetchedAt": fetched_at(now + 20_000, 240_001), "tightestRemaining": 0.9, "status": "ok"},
                "pb": {"fetchedAt": fetched_at(now + 20_000, 240_001), "tightestRemaining": 0.9, "status": "ok"}
            },
            "providers": {}
        }));
        let ev_stale = adapter.prompt_event_json(&st_ex, &cfg, &ctx, &ana, &v_m, now + 20_000);
        let w = ev_stale["shareWeights"].as_object().unwrap();
        assert!(w.is_empty(), "240_001 ms meters omitted: {w:?}");

        // Free derivation: `opencode` provider + `-free` models are free even
        // without meters; explicit kind:"paid" overrides opencode.
        let mut st_free = State::default();
        let _ = adapter.step(&mut st_free, &cfg, &ctx, &ana, &v_m, now + 30_000);
        let ev_free = adapter.prompt_event_json(&st_free, &cfg, &ctx, &ana, &v_m, now + 31_000);
        // Ungrouped free rungs (pc/outside is paid; opencode/free-model and
        // pz/fast-free are free by predicate) ride shareFreeRefs from the
        // tier ladders too, not only from share groups (B-RR3-1).
        assert_eq!(
            ev_free["shareFreeRefs"],
            json!(["opencode/free-model", "pz/fast-free"]),
            "free refs stamped from tier ladders: {ev_free}"
        );

        // switchAway 0.0 ("switch plans at 0% remaining") must reach the
        // core when sharing is on; 0.0 was previously dropped, falling
        // back to the 15% core default. Failover profile with an
        // explicit 0% balanced switchAway.
        adapter.set_allowance_snapshot(json!({
            "dynamicWeighting": {
                "sharing": true,
                "balanced": {"order": "cheapest", "switchAway": 0.0}
            },
            "loadBalanceProfile": "balanced",
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.2, "status": "ok"},
                "pb": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.8, "status": "ok"}
            },
            "providers": {}
        }));
        let ev_zero = adapter.prompt_event_json(
            &State::default(),
            &cfg,
            &ctx,
            &ana,
            &v_m,
            now + 30_000,
        );
        assert_eq!(
            ev_zero["switchAway"], 0.0,
            "sharing on with switchAway 0 must stamp switchAway 0.0: {ev_zero}"
        );
    }

    // -- T18 cost hydration -------------------------------------------------------

    struct CountingPrice {
        calls: std::sync::Arc<AtomicUsize>,
        rates: HashMap<String, f64>,
    }
    impl CostPer1k for CountingPrice {
        fn cost_per_1k(&self, conn: &str, model: &str, _ctx_tokens: u64) -> Option<f64> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.rates.get(&format!("{conn}/{model}")).copied()
        }
    }

    #[test]
    fn cost_hydration_prices_before_run_step_and_memoizes() {
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let mut rates = HashMap::new();
        rates.insert("prov/complex-0".to_string(), 4.0f64);
        rates.insert("prov/simple-0".to_string(), 0.5f64);
        rates.insert("prov/medium-0".to_string(), 1.0f64);
        rates.insert("prov2/medium-1".to_string(), 2.0f64);
        rates.insert("prov3/complex-1".to_string(), 8.0f64);
        rates.insert("prov/reasoning-0".to_string(), 16.0f64); // must NOT price baseline
        adapter.set_price_source(Arc::new(CountingPrice { calls: calls.clone(), rates: rates.clone() }));

        let hyd = adapter.hydrated_config(&cfg, 10_000);
        assert_eq!(hyd.default_router.tiers[2][0].cost_per_1k, Some(4.0));
        assert_eq!(hyd.default_router.tiers[2][1].cost_per_1k, Some(8.0));
        let after_first = calls.load(Ordering::SeqCst);
        assert!(after_first > 0, "price source consulted");
        // Same generation + same ctx + same config: memo hit, zero new queries.
        let hyd2 = adapter.hydrated_config(&cfg, 10_000);
        assert_eq!(
            normalize_config_json(&hyd2),
            normalize_config_json(&hyd),
            "memo hit returns identical priced config"
        );
        assert_eq!(calls.load(Ordering::SeqCst), after_first, "memo hit must not re-query");
        // Baseline = priciest COMPLEX (8.0), never REASONING (16.0) — see
        // PriceBook::baseline_cost_per_1k (checked through a scored row).
        let now = 9_000_000_000_000u64;
        let mut st = State::default();
        let ana = ana_primary("design a migration");
        let v = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.05, 0.1, 0.8, 0.05]), true);
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
        let picked = acts[0].ref_.clone().unwrap();
        assert_eq!(picked.cost_per_1k, Some(4.0), "hydrated pick carries costPer1k");
        let commit = adapter.on_commit(&mut st, &cfg, &ctx, &picked, now + 100);
        let row = commit[0].row.as_ref().unwrap();
        // est = 4.0 * (10000/1000); baseline = highest non-empty tier first
        // member (REASONING 16.0) * (10000/1000) — brain formula parity,
        // not the §8.3 engine savings baseline (see align_quote).
        assert_float_usd(row.est_cost, 40.0, "est from hydrated costPer1k");
        assert_float_usd(row.baseline_cost, 160.0, "baseline mirrors core decide formula");
    }

    #[test]
    fn price_book_step_rates_and_commit_usd_overwrite() {
        // Real landed PriceBook: Haiku 5.5 step (<=100k $0.10/M, >100k $0.50/M).
        let fixture = concat!(
            "{\"openai/gpt-5-test\":{\"input_cost_per_token\":0.000003,\"output_cost_per_token\":0.000015},",
            "\"custom-gw/claude-haiku-5-5\":{\"input_cost_per_token\":0.0000001,\"output_cost_per_token\":0.0000005,",
            "\"input_cost_per_token_above_100k_tokens\":0.0000005,\"output_cost_per_token_above_100k_tokens\":0.0000025},",
            "\"opencode_go/claude-haiku-5-5\":{\"input_cost_per_token\":0.0000001,\"output_cost_per_token\":0.0000005}}"
        );
        let mut book = PriceBook::new();
        book.load_per_token_map(fixture).expect("load fixture");
        let adapter = CoreAdapter::default();
        adapter.set_price_book(book);
        let mut cfg = cfg_enforce();
        // Put Haiku 5.5 (step-priced) at COMPLEX[0] to prove run_step prices
        // from the request's contextTokens step, not state.last_context_tokens.
        cfg.default_router.tiers[2][0] = refm("custom-gw", "claude-haiku-5-5", None);
        let ctx = simple_ctx();
        let now = 9_500_000_000_000u64;
        // Step-exact hydrated rate at 50k ($0.10/M -> 0.0001/1k) vs 150k
        // ($0.50/M -> 0.0005/1k), keyed by ctx_tokens in the memo.
        let c50 = adapter.hydrated_config(&cfg, 50_000);
        let c150 = adapter.hydrated_config(&cfg, 150_000);
        assert_float_usd(c50.default_router.tiers[2][0].cost_per_1k.unwrap(), 0.0001, "50k step rate per 1k");
        assert_float_usd(c150.default_router.tiers[2][0].cost_per_1k.unwrap(), 0.0005, "150k step rate per 1k");

        // Two fresh runs at different context sizes price est_cost by the
        // matching step even though `state.last_context_tokens` started 0.
        let mut st50 = State::default();
        let mut ana50 = ana_primary("design a migration");
        ana50.estimated_input_tokens = 50_000;
        let v = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.05, 0.1, 0.8, 0.05]), true);
        let a50 = adapter.step(&mut st50, &cfg, &ctx, &ana50, &v, now);
        assert_float_usd(a50[0].ref_.as_ref().unwrap().cost_per_1k.unwrap(), 0.0001, "run_step 50k hydration");

        // `on_commit` on an already-matching pending_switch with `est`
        // overwrite (reuse path, §7.10).
        let mut st = State::default();
        let ana = ana_primary("design a migration");
        let a = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
        let q = a[0].ref_.clone().unwrap();
        let meta = CommitMeta { kind: Some("route".to_string()), db_cause: None, est_cost_usd: Some(0.0123), baseline_cost_usd: Some(0.09), tier: None };
        let c = adapter.on_commit_with(&mut st, &cfg, &ctx, &q, Some(&meta), now + 100);
        let row = c[0].row.as_ref().unwrap();
        assert_float_usd(row.est_cost, 0.0123, "engine est overwrite");
        assert_float_usd(row.baseline_cost, 0.09, "engine baseline overwrite");
    }

    // -- misc: strangeness preserved ---------------------------------------------

    #[test]
    fn post_compaction_shares_prompt_path() {
        // Same-hash post-compaction (no force_fresh) steps like Primary,
        // keeping the warm pin; unseen checkpoint (force_fresh) repicks.
        let cfg = cfg_enforce();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        let now = 10_000_000_000_000u64;
        let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let a1 = adapter.step(&mut st, &cfg, &ctx, &ana_primary("plan a migration"), &v_m, now);
        let pin = a1[0].ref_.clone().unwrap();
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &pin, now + 100);
        let ana_pc = RequestAnalysis {
            purpose: Purpose::PostCompaction,
            tier_ctx: ana_primary("continue").tier_ctx.clone(),
            evidence: String::new(),
            estimated_input_tokens: 10_000,
            tools: None,
            stream: false,
            max_tokens: None,
            checkpoint_hash: Some("abc".to_string()),
            new_tool_results: vec![],
            force_fresh: false,
            tool_fail_count: 0,
            tool_fail_expected_count: 0,
            last_test_outcome: String::new(),
            ask_image_tokens: 0,
            task_type: String::new(),
        };
        let hold_sw = adapter.step(&mut st, &cfg, &ctx, &ana_pc, &v_m, now + 1_000);
        assert_eq!(hold_sw[0].type_, "switch", "same-hash post-compaction re-confirms pin: {hold_sw:?}");
        assert_eq!(hold_sw[0].ref_.as_ref().unwrap(), &pin);
        let hold = adapter.on_commit(&mut st, &cfg, &ctx, &pin, now + 1_100);
        assert_eq!(hold[0].row.as_ref().unwrap().model, pin);
    }

    // -- B15: catalog eligibility + go-share sync ------------------------------

    #[test]
    fn catalog_ineligible_refs_are_skipped_by_step() {
        use crate::connections::{connection_defaults, ConnectionKind};
        // Go connection catalog: muse is known-api eligible, mystery has no
        // api (eligible=false), odd has an unrecognized api string
        // (eligible=false). COMPLEX ladder lists all three in that order;
        // without the catalog the first (muse) wins, and installing the
        // catalog must keep muse while never picking mystery/odd.
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let conn = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        let svc = Arc::new(CatalogService::new(store.clone(), vec![conn]));
        let payload = r#"{"data":[
          {"id":"muse","api":"responses","limit":{"context":400000,"output":128000}},
          {"id":"mystery","limit":{"context":128000}},
          {"id":"odd","api":"carrier-pigeon","limit":{"context":128000}}
        ]}"#;
        svc.refresh_from_payload("opencode-go", payload).unwrap();
        store.shutdown().unwrap();

        let mut cfg = cfg_enforce();
        cfg.default_router.tiers[2] = vec![
            refm("opencode-go", "odd", None),
            refm("opencode-go", "mystery", None),
            refm("opencode-go", "muse", None),
        ];
        let ctx = simple_ctx();
        let now = 11_000_000_000_000u64;
        let ana = ana_primary("design a migration");
        let v = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.05, 0.1, 0.8, 0.05]), true);

        // No catalog: first ladder member (odd) is picked as before.
        let adapter = CoreAdapter::default();
        let mut st0 = State::default();
        let a0 = adapter.step(&mut st0, &cfg, &ctx, &ana, &v, now);
        assert_eq!(a0[0].ref_.as_ref().unwrap().model, "odd", "no catalog keeps config order");

        // With catalog: odd (eligible=false, api present) + mystery
        // (api=None) dropped; muse (known api) is the pick.
        adapter.set_catalog(svc.clone());
        let mut st = State::default();
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now + 1_000);
        assert_eq!(acts[0].ref_.as_ref().unwrap().model, "muse", "catalog-ineligible refs skipped: {acts:?}");
        assert!(acts.iter().all(|a| a.ref_.as_ref().is_none_or(|r| r.model == "muse")));
        // Share groups also drop ineligible members when present.
        let ev = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v, now + 2_000);
        assert!(ev["shareTierGroups"].is_array());
    }

    #[test]
    fn sync_go_share_sets_split_and_bare_weights() {
        // Canonical seam: `sync_go_share` forwards to
        // `failover::sync_go_share_tracker` (connections math, no dup rule).
        let adapter = CoreAdapter::default();
        let now = 12_000_000_000_000u64;
        let cfg = share_cfg("enforce");
        let ctx = simple_ctx();
        let ana = ana_primary("plan a migration");
        let v = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);

        // 2 Go connections serving the same model, no explicit config.
        let config = json!({"duskrouter": {"connections": {
            "pa": {"type": "opencode-go"},
            "pb": {"type": "opencode-go"}
        }}});
        let doc = json!({
            "providers": {"pa": {"plan": "go"}, "pb": {"plan": "go-plus"}},
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.2, "status": "ok"},
                "pb": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.8, "status": "ok"}
            }
        });
        adapter.set_go_limits(None);
        adapter.sync_go_share(&config, &doc, None, "m0", now);
        assert!(adapter.share.go_split(), ">=2 weighted same-model Go siblings enables split");

        let ev = adapter.prompt_event_json(&State::default(), &cfg, &ctx, &ana, &v, now);
        // Bare Go provider keys (from go_share_weights) with the
        // tightest*planScale values; per-ref keys ride alongside.
        assert_eq!(ev["shareWeights"]["pa"], 0.2, "go bare weight pa: {ev}");
        assert_eq!(ev["shareWeights"]["pb"], 0.8, "go bare weight pb: {ev}");
        assert_eq!(ev["shareWeights"]["pa/m0"], 0.2);
        assert_eq!(ev["shareWeights"]["pb/m0"], 0.8);

        // <2 Go connections forces split off even when configured on.
        let one_go = json!({"duskrouter": {"shareGoAccounts": true, "connections": {
            "pa": {"type": "opencode-go"}
        }}});
        adapter.sync_go_share(&one_go, &doc, None, "m0", now);
        assert!(!adapter.share.go_split(), "<2 Go connections forces split off");
        let ev2 = adapter.prompt_event_json(&State::default(), &cfg, &ctx, &ana, &v, now + 1_000);
        assert!(ev2["shareWeights"].get("pa").is_none(), "bare key omitted when split off: {ev2}");
        assert!(ev2["shareWeights"].get("pb").is_none());
        assert_eq!(ev2["shareWeights"]["pa/m0"], 0.2, "per-ref keys unaffected");

        // Explicit configured=false forces off with >=2 connections.
        let forced_off = json!({"duskrouter": {"shareGoAccounts": false, "connections": {
            "pa": {"type": "opencode-go"},
            "pb": {"type": "opencode-go"}
        }}});
        adapter.sync_go_share(&forced_off, &doc, None, "m0", now);
        assert!(!adapter.share.go_split());
    }

    /// Review finding: bare-id Go account (`opencode`, type
    /// `opencode-go`) that is UNREAD (no usage windows) must weigh 0
    /// and never classify free. With the type marker stamped for
    /// every Go connection (proxy `stamp_live_weights`) and expansion
    /// published from config, `attach_share_fields` synthesizes an
    /// explicit 0 weight and `is_free_ref_parts` returns paid, so the
    /// core bans the unread member instead of free-first pinning it.
    /// Pre-fix shape (no provider entry, expansion off) weighed 1.0
    /// and put the ref in `shareFreeRefs` — it won every cold pick.
    #[test]
    fn unread_bare_opencode_weighs_zero_and_never_free() {
        let adapter = CoreAdapter::default();
        let ctx = simple_ctx();
        let ana = ana_primary("plan a migration");
        let v = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let now = 12_000_000_000_000u64;
        adapter.set_allowance_snapshot(json!({
            "providers": {
                "pa": {"type": "opencode-go", "plan": "go"},
                "opencode": {"type": "opencode-go", "plan": "go"}
            },
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.29, "status": "ok", "remaining": {"weekly": 0.29}}
            }
        }));
        adapter.share.set_go_expansion(true, vec!["pa".into(), "opencode".into()]);
        let v2 = json!({
            "version": "1", "mode": "enforce",
            "tiers": {
                "SIMPLE": [{"provider":"prov","model":"simple-0"}],
                "MEDIUM": ["pa/m0#low", "opencode/m0#max"],
                "COMPLEX": [{"provider":"prov","model":"complex-0"}],
                "REASONING": [{"provider":"prov","model":"reasoning-0"}]
            },
            "shareGroups": {"MEDIUM": [["pa/m0#low", "opencode/m0#max"]]},
            "struggleThreshold": 0.35, "escalationCap": 1,
            "ttlTable": {"defaultMs": 300000}, "cooldownMs": 240000
        });
        let cfg2 = parse_config_value(&v2).expect("cfg2");
        let ev = adapter.prompt_event_json(&State::default(), &cfg2, &ctx, &ana, &v, now);
        assert_eq!(ev["shareWeights"]["opencode/m0"], 0.0, "unread bare Go account must weigh 0: {}", ev["shareWeights"]);
        assert!(ev["shareWeights"]["pa/m0"].as_f64().unwrap_or(0.0) > 0.0, "read account keeps positive weight");
        let free: Vec<String> = serde_json::from_value(ev["shareFreeRefs"].clone()).unwrap_or_default();
        assert!(!free.iter().any(|r| r.starts_with("opencode/")), "unread bare Go account must never be free: {free:?}");
    }

    /// W2 defect 2: share-group members WITHOUT meter data (openai-compat
    /// siblings) must still get positive equal per-ref weights so the brain
    /// deficit round-robin actually load-shares, and must credit the
    /// served counters. Go behavior unchanged (bare keys split-only).
    #[test]
    fn non_go_share_group_members_get_equal_weights_and_counter_credit() {
        let adapter = CoreAdapter::default();
        let cfg = share_cfg("enforce");
        let ctx = simple_ctx();
        let ana = ana_primary("plan migration");
        let v = verdict(
            JevSource::Server,
            Some(Tier::Medium),
            Some("MEDIUM"),
            Some([0.1, 0.8, 0.05, 0.05]),
            true,
        );
        let now = 12_000_000_000_000u64;
        // No allowance snapshot at all: siblings pa/m0#low + pb/m0#max are
        // entitled share-group members without meters.
        let ev = adapter
            .prompt_event_json(&State::default(), &cfg, &ctx, &ana, &v, now);
        let () = ();
        assert_eq!(
            ev["shareWeights"]["pa/m0"].as_f64(),
            Some(1.0),
            "non-Go sibling pa gets equal weight: {}",
            ev["shareWeights"]
        );
        assert_eq!(
            ev["shareWeights"]["pb/m0"].as_f64(),
            Some(1.0),
            "non-Go sibling pb gets equal weight: {}",
            ev["shareWeights"]
        );
        assert!(
            ev["shareWeights"].get("pa").is_none(),
            "no bare provider keys without Go split: {}",
            ev["shareWeights"]
        );
        // Brain step over the same group: whichever ref it picks, the
        // grouped counter for that provider must be credited (steers the
        // deficit round-robin away from the same account next request).
        let mut st = State::default();
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
        let picked = acts
            .iter()
            .find(|a| a.type_ == "switch")
            .and_then(|a| a.ref_.clone())
            .map(|r| r.provider)
            .expect("switch action with ref");
        let served = adapter.share.group_served("auto", 1, 0, &picked);
        assert_eq!(
            served, 1.0,
            "picked provider {picked} must be counter-credited: {served} (acts={acts:?})"
        );
    }

    #[test]
    fn exhausted_share_sibling_routes_shared_model_to_other_conn() {
        // Seeded-group routing: pa is exhausted (status exhausted) while pb
        // is healthy, so the shared model must weight pa at 0 and route to
        // pb — the explicit seeded group (share_cfg) carries the member.
        let adapter = CoreAdapter::default();
        let cfg = share_cfg("enforce");
        let ctx = simple_ctx();
        let ana = ana_primary("plan a migration");
        let v = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let now = 13_000_000_000_000u64;
        adapter.set_allowance_snapshot(json!({
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.0, "status": "exhausted"},
                "pb": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.8, "status": "ok"}
            },
            "providers": {}
        }));
        let ev = adapter.prompt_event_json(&State::default(), &cfg, &ctx, &ana, &v, now);
        assert_eq!(ev["shareWeights"]["pa/m0"], 0.0, "exhausted sibling weighs 0: {}", ev["shareWeights"]);
        assert_eq!(ev["shareWeights"]["pb/m0"], 0.8);
        let mut st = State::default();
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
        let picked = acts
            .iter()
            .find(|a| a.type_ == "switch")
            .and_then(|a| a.ref_.clone())
            .map(|r| r.provider)
            .expect("switch action with ref");
        assert_eq!(picked, "pb", "shared model routes to the healthy sibling: {acts:?}");
        assert_eq!(adapter.share.group_served("auto", 1, 0, "pb"), 1.0);
    }

    /// Task B cost-first: a mixed subscription+payg group stamps the
    /// subscription member NEGATIVE (active partition) even when its
    /// fresh weight (0.3) is smaller than the synthesized payg weight
    /// (1.0); the brain then picks the subscription member. Regression
    /// vs. old rule where the synthesized 1.0 beat fresh Go by accident.
    #[test]
    fn mixed_group_fresh_go_beats_synthesized_payg_weight() {
        let adapter = CoreAdapter::default();
        let cfg = share_cfg("enforce");
        let ctx = simple_ctx();
        let ana = ana_primary("plan a migration");
        let v = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let now = 13_100_000_000_000u64;
        // pa = Go (measured 0.30 fresh); pb = unmetered payg sibling.
        adapter.set_allowance_snapshot(json!({
            "providers": {"pa": {"type": "opencode-go", "plan": "go"}},
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": 0.30, "status": "ok"}
            }
        }));
        adapter.share.set_go_expansion(true, vec!["pa".into()]);
        let ev = adapter.prompt_event_json(&State::default(), &cfg, &ctx, &ana, &v, now);
        assert_eq!(
            ev["shareWeights"]["pa/m0"].as_f64().map(|w| (w * 100.0).round() / 100.0),
            Some(-0.30),
            "fresh Go stamps negative magnitude in mixed group: {}",
            ev["shareWeights"]
        );
        // Unknown PAYG sibling synthesizes at the MEASURED AVERAGE
        // of fresh siblings (0.30 here), never flat 1.0 — shown
        // shares must equal served shares (records/balance round 2).
        assert_eq!(
            ev["shareWeights"]["pb/m0"].as_f64(),
            Some(0.30),
            "payg sibling synthesizes at measured average: {}",
            ev["shareWeights"]
        );
        let mut st = State::default();
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
        let picked = acts
            .iter()
            .find(|a| a.type_ == "switch")
            .and_then(|a| a.ref_.clone())
            .map(|r| r.provider)
            .expect("switch action with ref");
        assert_eq!(picked, "pa", "active Go beats synthesized payg: {acts:?}");
    }

    /// Task B: stale Claude subscription data (present but older than
    /// the fresh window) + synthesized payg sibling in a mixed group:
    /// Claude stamps active (-1.0) and serves. Regression vs. old rule
    /// where the stale member was omitted/unknown and payg won.
    #[test]
    fn mixed_group_stale_claude_subscription_still_beats_payg() {
        let adapter = CoreAdapter::default();
        let cfg = share_cfg("enforce");
        let ctx = simple_ctx();
        let ana = ana_primary("plan a migration");
        let v = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let now = 13_200_000_000_000u64;
        // pa = Claude subscription, meter stale (age > fresh window).
        adapter.set_allowance_snapshot(json!({
            "providers": {"pa": {"type": "claude-token", "plan": "claude-pro"}},
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000_000), "tightestRemaining": 0.05, "status": "ok"}
            }
        }));
        let ev = adapter.prompt_event_json(&State::default(), &cfg, &ctx, &ana, &v, now);
        assert_eq!(
            ev["shareWeights"]["pa/m0"].as_f64(),
            Some(-1.0),
            "stale subscription stamps active equal magnitude: {}",
            ev["shareWeights"]
        );
        let mut st = State::default();
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v, now);
        let picked = acts
            .iter()
            .find(|a| a.type_ == "switch")
            .and_then(|a| a.ref_.clone())
            .map(|r| r.provider)
            .expect("switch action with ref");
        assert_eq!(picked, "pa", "stale-not-exhausted subscription beats payg: {acts:?}");
    }

    // -- B47: unjudged asks keep the warm pin (prompt-cache stickiness) -----------

    fn verdict_none() -> TierVerdict {
        TierVerdict {
            tier: None,
            choice: None,
            probs: None,
            noul: 0.0,
            from_server: false,
            source: JevSource::Heuristic,
            latency_ms: 0,
            error: None,
        }
    }

    #[test]
    fn unjudged_primary_keeps_warm_pin_in_share_group() {
        // Two turns judged to the same tier keep connection+model even when
        // live share weights would move a fresh pick to the other account:
        // the pin stays, so the prompt cache is never lost mid-session.
        let cfg = share_cfg("enforce");
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let now = 9_000_000_000_000u64;
        let doc = |pa: f64, pb: f64| {
            json!({
                "usage": {
                    "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": pa, "status": "ok"},
                    "pb": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": pb, "status": "ok"}
                },
                "providers": {}
            })
        };
        adapter.set_allowance_snapshot(doc(0.2, 0.8));

        // Turn 1 (judged MEDIUM): weighted pick lands on pb.
        let mut st = State::default();
        let ana1 = ana_primary("plan a migration");
        let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let acts1 = adapter.step(&mut st, &cfg, &ctx, &ana1, &v_m, now);
        let pin = acts1.iter().find(|a| a.type_ == "switch").map(|a| a.ref_.clone()).flatten().expect("turn 1 switch");
        assert_eq!(pin.provider, "pb");
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &pin, now + 100);
        assert_eq!(st.last_ref.as_ref(), Some(&pin));
        // Tool use stamps last_used_at (core §9.1): one tool step warms the pin.
        let ana_tool = RequestAnalysis {
            purpose: Purpose::ToolLoop,
            tier_ctx: ana1.tier_ctx.clone(),
            evidence: String::new(),
            estimated_input_tokens: 10_000,
            tools: None,
            stream: false,
            max_tokens: None,
            checkpoint_hash: None,
            new_tool_results: vec![ToolResultSig {
                call_id: "c1".to_string(),
                tool: "shell".to_string(),
                args_json: "{}".to_string(),
                signature: "shell:{}".to_string(),
                failed: false,
                expected_failure: false,
                error_kind: None,
            }],
            force_fresh: false,
            ..ana1.clone()
        };
        let _ = adapter.step(&mut st, &cfg, &ctx, &ana_tool, &v_m, now + 500);
        let used_at = st.last_used_at.expect("tool step stamps last_used_at");

        // Weights flip hard; the ask is UNJUDGED (None verdict, not a new server tier).
        // Pin stays above the near-empty threshold (pb 0.50) so the
        // smart-move does not legitimately fire; it has its own proof.
        adapter.set_allowance_snapshot(doc(1.0, 0.50));
        let ana2 = ana_primary("plan a migration");
        let _ = adapter.build_step_events(&st, &cfg, &ctx, &ana2, &verdict_none(), now + 1_000);
        let acts2 = adapter.step(&mut st, &cfg, &ctx, &ana2, &verdict_none(), now + 1_000);
        assert!(
            !acts2.iter().any(|a| a.type_ == "switch"),
            "unjudged ask must not switch accounts: {acts2:?}"
        );
        assert_eq!(st.last_ref.as_ref(), Some(&pin), "pin unchanged");
        assert_eq!(
            st.last_used_at,
            Some(used_at),
            "unjudged ask must not restamp last_used_at (no pin movement)"
        );

        // A later JUDGED MEDIUM ask still holds the warm pin (core pin-warm
        // rule): the brain steps again (a `switch` confirming the same ref
        // is core's normal re-confirmation), but it must be the PIN ref —
        // never the heavier-weighted sibling account.
        let ana3 = ana_primary("plan the follow-up migration");
        let acts3 = adapter.step(&mut st, &cfg, &ctx, &ana3, &v_m, now + 2_000);
        for a in &acts3 {
            if a.type_ == "switch" {
                assert_eq!(
                    a.ref_.as_ref(),
                    Some(&pin),
                    "judged same-tier asks hold the warm pin: {acts3:?}"
                );
            }
        }
    }

    #[test]
    fn unjudged_cold_primary_steps_with_pinned_verdict() {
        // Item 9: a cold pin (past the provider TTL since switched_at)
        // no longer holds forever — the step runs with the pinned
        // verdict so the brain can repick. Warm pins still hold
        // (`unjudged_primary_keeps_warm_pin_in_share_group`).
        let cfg = share_cfg("enforce");
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let now = 9_500_000_000_000u64;
        let doc = |pa: f64, pb: f64| {
            json!({
                "usage": {
                    "pa": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": pa, "status": "ok"},
                    "pb": {"fetchedAt": fetched_at(now, 10_000), "tightestRemaining": pb, "status": "ok"}
                },
                "providers": {}
            })
        };
        adapter.set_allowance_snapshot(doc(0.2, 0.8));
        let mut st = State::default();
        let ana1 = ana_primary("plan a migration");
        let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let acts1 = adapter.step(&mut st, &cfg, &ctx, &ana1, &v_m, now);
        let pin = acts1.iter().find(|a| a.type_ == "switch").map(|a| a.ref_.clone()).flatten().expect("turn 1 switch");
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &pin, now + 100);
        assert_eq!(st.last_ref.as_ref(), Some(&pin));
        // Warm the pin via a tool step (core stamps last_used_at there),
        // then let it go cold (>1h AFFINITY_WARM_MS) before the unjudged ask.
        let ana_tool = RequestAnalysis {
            purpose: Purpose::ToolLoop,
            tier_ctx: ana1.tier_ctx.clone(),
            evidence: String::new(),
            estimated_input_tokens: 10_000,
            tools: None,
            stream: false,
            max_tokens: None,
            checkpoint_hash: None,
            new_tool_results: vec![ToolResultSig {
                call_id: "c1".to_string(),
                tool: "shell".to_string(),
                args_json: "{}".to_string(),
                signature: "shell:{}".to_string(),
                failed: false,
                expected_failure: false,
                error_kind: None,
            }],
            force_fresh: false,
            ..ana1.clone()
        };
        let _ = adapter.step(&mut st, &cfg, &ctx, &ana_tool, &v_m, now + 500);
        let used_at = st.last_used_at.expect("tool step stamps last_used_at");

        adapter.set_allowance_snapshot(doc(1.0, 0.05));
        // >1h later: pin cold past the 300 s provider TTL since
        // switched_at, so the unjudged ask steps with the pinned
        // verdict (brain may repick) instead of holding forever.
        let ana2 = ana_primary("plan a migration");
        let acts2 = adapter.step(&mut st, &cfg, &ctx, &ana2, &verdict_none(), now + 2 * 3_600_000);
        assert!(
            acts2.iter().any(|a| a.type_ == "switch" || a.type_ == "record"),
            "cold pin must step with the pinned verdict: {acts2:?}"
        );
        assert_eq!(st.last_ref.as_ref(), Some(&pin));
        let _ = used_at;
    }

    // -- §5.9 review fixes: trial gating ------------------------------------

    fn child_ctx(sid: &str) -> SessionContext {
        let mut c = simple_ctx();
        c.session_id = Some(sid.to_string());
        c.is_child = true;
        c.parent_session_id = Some("parent-1".to_string());
        c
    }

    fn cfg_trial(mode: &str, candidate: &str, every: u64) -> Config {
        let v = json!({
            "version": "1",
            "mode": mode,
            "tiers": {
                "SIMPLE": [{"provider":"prov","model":"simple-0"}],
                "MEDIUM": [{"provider":"prov","model":"medium-0"}],
                "COMPLEX": [{"provider":"prov","model":"complex-0"}],
                "REASONING": [{"provider":"prov","model":"reasoning-0"}]
            },
            "struggleThreshold": 0.35,
            "escalationCap": 1,
            "ttlTable": {"defaultMs": 300000},
            "cooldownMs": 240000,
            "trial": {"enabled": true, "candidate": candidate, "every": every}
        });
        parse_config_value(&v).expect("trial cfg")
    }

    fn verdict_complex_srv() -> TierVerdict {
        verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.05, 0.1, 0.8, 0.05]), true)
    }

    #[test]
    fn trial_skips_reasoning_picks_without_consuming() {
        // Item 5 + 8: REASONING picks never trial, and the skipped draw
        // must not consume a counter slot.
        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let ctx = child_ctx("child-reasoning");
        let adapter = CoreAdapter::default();
        let now = 13_000_000_000_000u64;
        let v_r = verdict(JevSource::Server, Some(Tier::Reasoning), Some("REASONING"), Some([0.0, 0.0, 0.0, 1.0]), true);
        let mut st = State::default();
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana_primary("prove the invariant"), &v_r, now);
        assert_eq!(acts.len(), 1);
        assert_ne!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "REASONING never trials: {acts:?}");
        assert!(st.pending_trial_ref.is_none(), "no trial pin on a REASONING pick");
        assert_eq!(adapter.trial_counter("auto"), 0, "skipped REASONING draw must not consume a slot");
        // The next eligible draw is still count 1 (no trial at every=2).
        let mut st2 = State::default();
        let acts2 = adapter.step(&mut st2, &cfg, &ctx, &ana_primary("design a migration next"), &verdict_complex_srv(), now + 1_000);
        assert_ne!(acts2[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "first eligible draw is 1 of 2");
        assert_eq!(adapter.trial_counter("auto"), 1);
    }

    #[test]
    fn trial_shadow_never_advances_counter() {
        // Item 8: shadow steps must not advance the live trial counter.
        let cfg = cfg_trial("shadow", "opencode-go/deepseek-v4.1-flash#max", 2);
        let ctx = child_ctx("child-shadow");
        let adapter = CoreAdapter::default();
        let now = 13_100_000_000_000u64;
        for i in 1..=3u64 {
            let mut st = State::default();
            let acts = adapter.step(&mut st, &cfg, &ctx, &ana_primary(&format!("shadow ask {i}")), &verdict_complex_srv(), now + i);
            assert_eq!(acts.len(), 1, "shadow step {i} records: {acts:?}");
            // Shadow records carry the row model (ref_ may ride the row).
            let model = acts[0].ref_.as_ref().map(|r| r.model.clone())
                .or_else(|| acts[0].row.as_ref().map(|r| r.model.model.clone()))
                .expect("shadow action carries a model");
            assert_ne!(model, "deepseek-v4.1-flash", "shadow never substitutes the candidate");
        }
        assert_eq!(adapter.trial_counter("auto"), 0, "shadow must not advance the live counter");
    }

    #[test]
    fn trial_no_draw_with_warm_pin() {
        // Item 4: new draws only when the session has no warm pin /
        // warm record, so a warm prompt cache is never broken.
        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let ctx = child_ctx("child-warm");
        let adapter = CoreAdapter::default();
        let now = 13_200_000_000_000u64;
        let mut st = State::default();
        // Turn 1 (no pin): draw 1 of 2, brain pick stands and commits.
        let a1 = adapter.step(&mut st, &cfg, &ctx, &ana_primary("warm turn one"), &verdict_complex_srv(), now);
        let pick = a1[0].ref_.clone().unwrap();
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &pick, now + 100);
        assert_eq!(st.last_ref.as_ref(), Some(&pick));
        assert!(st.switched_at.is_some(), "commit stamps switched_at (warm record)");
        // Turn 2 would draw (2 of 2), but the pin is warm: no trial.
        let a2 = adapter.step(&mut st, &cfg, &ctx, &ana_primary("warm turn two"), &verdict_complex_srv(), now + 2_000);
        assert_ne!(a2[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "warm pin blocks a new draw: {a2:?}");
        assert_eq!(adapter.trial_counter("auto"), 1, "blocked draw must not consume the slot");
    }

    #[test]
    fn trial_cooling_candidate_is_not_trialled_or_uncooled() {
        // Item 2: remove the cooldown clear; a cooling candidate is
        // not trialled (and its cooldown is left intact).
        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let ctx = child_ctx("child-cool");
        let adapter = CoreAdapter::default();
        let now = 13_300_000_000_000u64;
        let mut st = State::default();
        // Turn 1: draw 1 of 2 (no trial yet).
        let _ = adapter.step(&mut st, &cfg, &ctx, &ana_primary("cool turn one"), &verdict_complex_srv(), now);
        // Cool the candidate (board key for the candidate ref).
        let cand = cfg.default_router.trial_candidate.clone().unwrap();
        let key = ref_key_of(&cand);
        st.cooldowns.insert(key.clone(), now + 240_000);
        // Turn 2 would draw, but the candidate is cooling: brain pick stands.
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana_primary("cool turn two"), &verdict_complex_srv(), now + 1_000);
        assert_ne!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "cooling candidate must not trial: {acts:?}");
        assert_eq!(st.cooldowns.get(&key).copied(), Some(now + 240_000), "candidate cooldown must be left intact");
        assert_eq!(adapter.trial_counter("auto"), 1, "cooling-skip must not consume the slot");
    }

    #[test]
    fn trial_more_expensive_candidate_is_not_trialled() {
        // Cost gate: a trial candidate priced above the current pick must
        // never trial (trials are a cost-efficiency probe), and the blocked
        // draw must not consume the counter slot.
        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let ctx = child_ctx("child-expensive");
        let adapter = CoreAdapter::default();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let mut rates = HashMap::new();
        rates.insert("prov/complex-0".to_string(), 4.0f64);
        rates.insert("opencode-go/deepseek-v4.1-flash".to_string(), 10.0f64);
        adapter.set_price_source(Arc::new(CountingPrice { calls, rates }));
        let now = 13_700_000_000_000u64;
        let mut st = State::default();
        let _ = adapter.step(&mut st, &cfg, &ctx, &ana_primary("expensive turn one"), &verdict_complex_srv(), now);
        let mut st2 = State::default();
        let acts = adapter.step(&mut st2, &cfg, &ctx, &ana_primary("expensive turn two"), &verdict_complex_srv(), now + 1_000);
        assert_ne!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "more expensive candidate must not trial: {acts:?}");
        assert!(st2.pending_trial_ref.is_none(), "no trial pin for a more expensive candidate");
        assert_eq!(adapter.trial_counter("auto"), 1, "price-blocked draw must not consume slot");
    }

    #[test]
    fn trial_cheaper_candidate_trials_verified() {
        // Candidate priced below the current pick trials as before, with
        // the plain "trial" cause (verification succeeded).
        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let ctx = child_ctx("child-cheaper");
        let adapter = CoreAdapter::default();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let mut rates = HashMap::new();
        rates.insert("prov/complex-0".to_string(), 4.0f64);
        rates.insert("opencode-go/deepseek-v4.1-flash".to_string(), 1.0f64);
        adapter.set_price_source(Arc::new(CountingPrice { calls, rates }));
        let now = 13_800_000_000_000u64;
        let mut st = State::default();
        let _ = adapter.step(&mut st, &cfg, &ctx, &ana_primary("cheaper turn one"), &verdict_complex_srv(), now);
        let mut st2 = State::default();
        let acts = adapter.step(&mut st2, &cfg, &ctx, &ana_primary("cheaper turn two"), &verdict_complex_srv(), now + 1_000);
        assert_eq!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "cheaper candidate trials: {acts:?}");
        assert!(st2.pending_trial_ref.is_some(), "trial pin installed for cheaper candidate");
        assert_eq!(st2.pending_trial_ref.as_ref().unwrap().cost_per_1k, Some(1.0), "trial pin rides the verified candidate price");
    }

    #[test]
    fn trial_unpriced_candidate_trials_unverified() {
        // No price book: prices unknown on either side, so the trial is
        // allowed but marked unverified rather than silently blocked.
        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let ctx = child_ctx("child-unpriced");
        let adapter = CoreAdapter::default();
        let now = 13_900_000_000_000u64;
        let mut st = State::default();
        let _ = adapter.step(&mut st, &cfg, &ctx, &ana_primary("unpriced turn one"), &verdict_complex_srv(), now);
        let mut st2 = State::default();
        let acts = adapter.step(&mut st2, &cfg, &ctx, &ana_primary("unpriced turn two"), &verdict_complex_srv(), now + 1_000);
        assert_eq!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "unpriced candidate still trials: {acts:?}");
        assert!(st2.pending_trial_ref.is_some(), "trial pin installed for unpriced candidate");
        assert_eq!(st2.pending_trial_ref.as_ref().unwrap().cost_per_1k, None, "unpriced trial has no verified price");
    }

    #[test]
    fn trial_same_model_draw_does_not_consume() {
        // Item 8: a same-model draw (brain already picked the candidate)
        // must not consume a slot.
        let cfg = cfg_trial("enforce", "prov/complex-0", 2);
        let ctx = child_ctx("child-same");
        let adapter = CoreAdapter::default();
        let now = 13_400_000_000_000u64;
        let mut st = State::default();
        let _ = adapter.step(&mut st, &cfg, &ctx, &ana_primary("same turn one"), &verdict_complex_srv(), now);
        assert_eq!(adapter.trial_counter("auto"), 1);
        let mut st2 = State::default();
        let acts = adapter.step(&mut st2, &cfg, &ctx, &ana_primary("same turn two"), &verdict_complex_srv(), now + 1_000);
        assert_eq!(acts[0].ref_.as_ref().unwrap().model, "complex-0", "brain pick already the candidate");
        assert!(st2.pending_trial_ref.is_none(), "same-model draw installs no trial pin");
        assert_eq!(adapter.trial_counter("auto"), 1, "same-model draw must not consume a slot");
    }

    #[test]
    fn trial_ineligible_candidate_does_not_consume() {
        // Item 1 (adapter half): an ineligible candidate (catalog says
        // unusable) is never trialled, even mid-turn with a pin, and
        // the draw does not consume a slot.
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let conn = crate::connections::connection_defaults("opencode-go", &crate::connections::ConnectionKind::OpenCodeGo);
        let svc = Arc::new(CatalogService::new(store.clone(), vec![conn]));
        // mystery: no api at all -> ineligible. muse-ember-1.1: known api.
        let payload = "{\"data\":[{\"id\":\"deepseek-v4.1-flash\",\"limit\":{\"context\":128000}},{\"id\":\"muse\",\"api\":\"responses\",\"limit\":{\"context\":400000}}]}";
        svc.refresh_from_payload("opencode-go", payload).unwrap();
        store.shutdown().unwrap();

        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let ctx = child_ctx("child-ineligible");
        let adapter = CoreAdapter::default();
        adapter.set_catalog(svc);
        let now = 13_500_000_000_000u64;
        let mut st = State::default();
        let _ = adapter.step(&mut st, &cfg, &ctx, &ana_primary("ineligible turn one"), &verdict_complex_srv(), now);
        assert_eq!(adapter.trial_counter("auto"), 1);
        let mut st2 = State::default();
        let acts = adapter.step(&mut st2, &cfg, &ctx, &ana_primary("ineligible turn two"), &verdict_complex_srv(), now + 1_000);
        assert_ne!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "ineligible candidate never trials: {acts:?}");
        assert!(st2.pending_trial_ref.is_none(), "no trial pin for an ineligible candidate");
        assert_eq!(adapter.trial_counter("auto"), 1, "ineligible draw must not consume a slot");
    }

    #[test]
    fn trial_warm_mid_turn_pin_is_kept_without_recount() {
        // Item 4 (keep side): mid-turn steps of a trial turn keep the
        // candidate as today (no recount, pin re-asserted) even while
        // the (trial) record is warm.
        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let ctx = child_ctx("child-midturn");
        let adapter = CoreAdapter::default();
        let now = 13_600_000_000_000u64;
        let mut st = State::default();
        let _ = adapter.step(&mut st, &cfg, &ctx, &ana_primary("midturn turn one"), &verdict_complex_srv(), now);
        assert_eq!(adapter.trial_counter("auto"), 1);
        let a2 = adapter.step(&mut st, &cfg, &ctx, &ana_primary("midturn turn two"), &verdict_complex_srv(), now + 1_000);
        assert_eq!(a2[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "second draw trials");
        assert!(st.pending_trial_ref.is_some(), "trial pin installed");
        // Same ask again (mid-turn continuation): pin kept, no recount.
        let a3 = adapter.step(&mut st, &cfg, &ctx, &ana_primary("midturn turn two"), &verdict_complex_srv(), now + 2_000);
        assert_eq!(a3[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "mid-turn keeps the candidate");
        assert_eq!(adapter.trial_counter("auto"), 2, "mid-turn never recounts");
    }

    #[test]
    fn trial_budget_one_blocks_draw_without_consuming() {
        // Item 3: failover budget of 1 leaves no fallback for a failed
        // trial, so no draw fires and no slot is consumed.
        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let ctx = child_ctx("child-budget");
        let adapter = CoreAdapter::default();
        let now = 13_700_000_000_000u64;
        let mut st = State::default();
        let _ = adapter.step(&mut st, &cfg, &ctx, &ana_primary("budget turn one"), &verdict_complex_srv(), now);
        assert_eq!(adapter.trial_counter("auto"), 1);
        adapter.set_failover_max_attempts(1);
        let mut st2 = State::default();
        let acts = adapter.step(&mut st2, &cfg, &ctx, &ana_primary("budget turn two"), &verdict_complex_srv(), now + 1_000);
        assert_ne!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "budget 1 must not trial: {acts:?}");
        assert_eq!(adapter.trial_counter("auto"), 1, "budget-blocked draw must not consume");
        adapter.set_failover_max_attempts(4);
        let mut st3 = State::default();
        let acts3 = adapter.step(&mut st3, &cfg, &ctx, &ana_primary("budget turn two"), &verdict_complex_srv(), now + 2_000);
        assert_eq!(acts3[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "budget restored: the deferred draw trials");
    }

    #[test]
    fn trial_budget_is_keyed_per_router_not_global() {
        // Finding 2: the budget stamp must be per router — a budget-1
        // router ("lead") must not block, nor be unblocked by, the
        // budget-4 router ("auto") stamping last.
        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let mut lead = child_ctx("child-lead-budget");
        lead.router_key = "lead".to_string();
        let auto = child_ctx("child-auto-budget");
        let adapter = CoreAdapter::default();
        let now = 13_800_000_000_000u64;
        // Stamp order: lead=1 first, then auto=4 (the racy interleaving
        // that broke the single global slot).
        adapter.set_failover_max_attempts_for("lead", 1);
        adapter.set_failover_max_attempts_for("auto", 4);
        assert_eq!(adapter.failover_max_attempts_for("lead"), 1);
        assert_eq!(adapter.failover_max_attempts_for("auto"), 4);
        assert_eq!(adapter.failover_max_attempts_for("never-stamped"), 0, "unstamped routers read 0 (trials allowed)");
        // Lead draws: count 1 (no trial, every=2), count 2 blocked by budget 1.
        let mut st = State::default();
        let _ = adapter.step(&mut st, &cfg, &lead, &ana_primary("lead budget one"), &verdict_complex_srv(), now);
        let mut st2 = State::default();
        let acts = adapter.step(&mut st2, &cfg, &lead, &ana_primary("lead budget two"), &verdict_complex_srv(), now + 1_000);
        assert_ne!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "budget-1 router must not trial even though auto stamped 4 last: {acts:?}");
        // Auto still trials on its own budget after the lead stamp.
        let mut st3 = State::default();
        let _ = adapter.step(&mut st3, &cfg, &auto, &ana_primary("auto budget one"), &verdict_complex_srv(), now + 2_000);
        let mut st4 = State::default();
        let acts4 = adapter.step(&mut st4, &cfg, &auto, &ana_primary("auto budget two"), &verdict_complex_srv(), now + 3_000);
        assert_eq!(acts4[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "budget-4 router trials: {acts4:?}");
    }

    fn ctx_at_turn(sid: &str, turn: i64) -> SessionContext {
        let mut c = child_ctx(sid);
        c.turn_index = Some(turn);
        c
    }

    #[test]
    fn trial_repeated_identical_asks_each_draw() {
        // Finding 4: "ok" repeated as separate turns must advance the
        // counter per (session, turn) — not dedupe by ask hash.
        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let adapter = CoreAdapter::default();
        let now = 13_900_000_000_000u64;
        let mut st = State::default();
        let a1 = adapter.step(&mut st, &cfg, &ctx_at_turn("child-ok", 1), &ana_primary("ok"), &verdict_complex_srv(), now);
        assert_ne!(a1[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "first ok: count 1, no trial");
        let mut st2 = State::default();
        let a2 = adapter.step(&mut st2, &cfg, &ctx_at_turn("child-ok", 2), &ana_primary("ok"), &verdict_complex_srv(), now + 1_000);
        assert_eq!(a2[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "second identical ok must draw: {a2:?}");
        assert_eq!(adapter.trial_counter("auto"), 2);
        // Mid-turn continuation of turn 2 (same turn_index, fresh state
        // carrying the pin) never recounts.
        let mut st3 = State::default();
        st3.pending_trial_ref = st2.pending_trial_ref.clone();
        let a3 = adapter.step(&mut st3, &cfg, &ctx_at_turn("child-ok", 2), &ana_primary("ok"), &verdict_complex_srv(), now + 2_000);
        assert_eq!(a3[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "mid-turn re-asserts the pin");
        assert_eq!(adapter.trial_counter("auto"), 2, "same turn never recounts");
    }

    fn cfg_shared_head() -> Config {
        let v = json!({
            "version": "1",
            "mode": "enforce",
            "tiers": {
                "SIMPLE": [{"provider":"prov","model":"shared-head"}],
                "MEDIUM": [{"provider":"prov","model":"shared-head"}],
                "COMPLEX": [{"provider":"prov","model":"shared-head"}],
                "REASONING": [{"provider":"prov","model":"shared-head"}]
            },
            "struggleThreshold": 0.35,
            "escalationCap": 1,
            "ttlTable": {"defaultMs": 300000},
            "cooldownMs": 240000
        });
        parse_config_value(&v).expect("parse shared-head cfg")
    }

    #[test]
    fn shared_head_complex_verdict_pins_complex_not_simple() {
        // Shared-head router: one model heads every ladder. A judged
        // COMPLEX verdict must pin tier COMPLEX (record + pin trust
        // this), not the first-match SIMPLE; a trivial SIMPLE ask
        // still pins SIMPLE; and a tool-loop continuation on the
        // COMPLEX pin keeps tier COMPLEX.
        let cfg = cfg_shared_head();
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let now = 15_000_000_000_000u64;

        let mut st = State::default();
        let heavy = ana_primary("design distributed consensus protocol prove safety partitions");
        let v_complex = verdict(JevSource::Server, Some(Tier::Complex), Some("COMPLEX"), Some([0.05, 0.1, 0.8, 0.05]), true);
        let acts = adapter.step(&mut st, &cfg, &ctx, &heavy, &v_complex, now);
        assert_eq!(acts.len(), 1);
        assert_eq!(acts[0].type_, "switch");
        let head = acts[0].ref_.clone().expect("pick ref");
        assert_eq!(head.model, "shared-head");
        // (adapter-side pin label is asserted below through on_commit;
        // the core brain's pending row itself is first-match.)
        let commit = adapter.on_commit(&mut st, &cfg, &ctx, &head, now + 500);
        assert_eq!(commit.len(), 1, "exactly one record row: {commit:?}");
        let row = commit[0].row.clone().expect("row");
        assert_eq!(row.tier.as_deref(), Some("COMPLEX"), "COMPLEX verdict must record COMPLEX");
        assert_eq!(st.tier.as_deref(), Some("COMPLEX"), "pin must keep COMPLEX");
        assert_eq!(st.last_ref.as_ref().unwrap().model, "shared-head");

        // Tool-loop turn on the same pin: no fresh verdict, tier stays.
        let tool_ana = RequestAnalysis {
            purpose: Purpose::ToolLoop,
            tier_ctx: TierContext { ask: String::new(), prior: String::new(), assistant_tail: String::new(), prior_chars: 0 },
            evidence: String::new(),
            estimated_input_tokens: 10_000,
            tools: None,
            stream: false,
            max_tokens: None,
            checkpoint_hash: None,
            new_tool_results: vec![ToolResultSig {
                call_id: "c1".to_string(),
                tool: "shell".to_string(),
                args_json: "{}".to_string(),
                signature: "shell:{}".to_string(),
                failed: false,
                expected_failure: false,
                error_kind: None,
            }],
            force_fresh: false,
            tool_fail_count: 0,
            tool_fail_expected_count: 0,
            last_test_outcome: String::new(),
            ask_image_tokens: 0,
            task_type: String::new(),
        };
        let held = adapter.step(&mut st, &cfg, &ctx, &tool_ana, &verdict(JevSource::Heuristic, None, None, None, false), now + 2_000);
        assert_eq!(st.tier.as_deref(), Some("COMPLEX"), "tool-loop must keep COMPLEX pin: {held:?}");
        assert_eq!(st.last_ref.as_ref().unwrap().model, "shared-head");

        // Trivial ask on a fresh session still records SIMPLE.
        let mut st2 = State::default();
        let trivial = ana_primary("what is the capital of France");
        let v_simple = verdict(JevSource::Server, Some(Tier::Simple), Some("SIMPLE"), Some([0.9, 0.05, 0.03, 0.02]), true);
        let acts2 = adapter.step(&mut st2, &cfg, &ctx, &trivial, &v_simple, now + 5_000);
        assert_eq!(acts2.len(), 1);
        let head2 = acts2[0].ref_.clone().expect("pick ref");
        assert_eq!(head2.model, "shared-head");
        let commit2 = adapter.on_commit(&mut st2, &cfg, &ctx, &head2, now + 5_500);
        assert_eq!(commit2.len(), 1, "exactly one record row: {commit2:?}");
        assert_eq!(commit2[0].row.as_ref().unwrap().tier.as_deref(), Some("SIMPLE"), "trivial ask must record SIMPLE");
        assert_eq!(st2.tier.as_deref(), Some("SIMPLE"), "trivial ask must pin SIMPLE");
    }

    #[test]
    fn plan_seeded_weights_before_any_usage_and_calibrated_by_meter() {
        // Two Go accounts on one model (kimi-k3.2-flash): plan go cap
        // $15 (fee $10) vs plan go-plus cap $60 (fee $40). Before any
        // meter, starting weights come from the plan allowance;
        // after a fresh meter reads 25% used on the go account, its
        // weight drops proportionally (calibration, not double-count).
        let cfg = share_cfg("enforce");
        let ctx = simple_ctx();
        let adapter = CoreAdapter::default();
        let now = 8_000_000_000_000u64;
        let mut book = crate::pricing::PriceBook::new();
        book.load_go(r#"{"data":[
            {"id":"m0","go":{"monthly_usage":{"go":15,"go-plus":60,"go-teams":20}},"cost":{"text":{"input":{"price":0.3},"output":{"price":1.2}}}}
        ]}"#).unwrap();
        adapter.set_price_book(book);
        // pa = Go plan go-teams (cap 20, fee 20); pb = go-plus (cap 60,
        // fee 40). Named plans resolve the per-model factor. No meters yet.
        adapter.set_allowance_snapshot(json!({
            "providers": {
                "pa": {"type": "opencode-go", "plan": "go-teams"},
                "pb": {"type": "opencode-go", "plan": "go-plus"}
            },
            "usage": {}
        }));
        let st = State::default();
        let ana = ana_primary("plan a migration");
        let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        let ev = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v_m, now);
        let wa = ev["shareWeights"]["pa/m0"].as_f64().expect("pa seeded weight");
        let wb = ev["shareWeights"]["pb/m0"].as_f64().expect("pb seeded weight");
        assert!(wa > 0.0 && wb > 0.0, "both plans seed positive starting weight: {ev}");
        assert!((wa - wb).abs() > 1e-9, "different plans, different starting weights: {wa} vs {wb} ({ev})");
        // Fresh meter: pa 25% used (remaining 0.75 tightest). Its weight
        // must drop ~25% from the seeded start, not stay full (double
        // count) and not vanish (still 75% usable).
        adapter.set_allowance_snapshot(json!({
            "providers": {
                "pa": {"type": "opencode-go", "plan": "go-teams"},
                "pb": {"type": "opencode-go", "plan": "go-plus"}
            },
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "remaining": {"monthly": 0.75, "weekly": 0.75, "5h": 0.75}, "status": "ok"},
                "pb": {"fetchedAt": fetched_at(now, 10_000), "remaining": {"monthly": 1.0, "weekly": 1.0, "5h": 1.0}, "status": "ok"}
            }
        }));
        let ev2 = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v_m, now + 1_000);
        let wa2 = ev2["shareWeights"]["pa/m0"].as_f64().unwrap();
        assert!(wa2 < wa, "meter burn reduces starting weight: {wa2} < {wa}");
        assert!(wa2 > 0.0, "75% remaining still usable: {wa2} ({ev2})");
        // Exhausted fresh meter: weight exactly 0 (never seeded-positive).
        adapter.set_allowance_snapshot(json!({
            "providers": {
                "pa": {"type": "opencode-go", "plan": "go-teams"},
                "pb": {"type": "opencode-go", "plan": "go-plus"}
            },
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "remaining": {"monthly": 0.0}, "status": "exhausted"},
                "pb": {"fetchedAt": fetched_at(now, 10_000), "remaining": {"monthly": 1.0}, "status": "ok"}
            }
        }));
        let ev3 = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v_m, now + 2_000);
        assert_eq!(ev3["shareWeights"]["pa/m0"], 0.0, "exhausted weighs 0: {ev3}");
    }

    #[test]
    fn worked_example_kimi_flash_od_vs_go_tier_and_group() {
        // End-to-end worked example (brief §6): Kimi K3.2 Flash.
        // - OpenDesign Go (od-go): $100/month included (pricing page,
        //   2026-12-27), fee $10. Public list $0.30/$1.20 per 1M
        //   (router.open-design.ai/models, fetched 2026-12-27).
        // - OpenCode Go (go): $15/month included (go.monthly_usage
        //   payload), fee $10. List $0.30/$1.20 per 1M (same Go payload).
        // Nominally OD looks 6.7x better. With identical list prices the
        // effective factors are 10/100=0.10 (OD) vs 10/15=0.667 (Go):
        // OD is in fact cheaper per token on these figures. The test
        // proves tier ranking AND group deficit-RR both follow the
        // per-model figures, and shift as the OD meter burns down.
        let mut book = crate::pricing::PriceBook::new();
        book.load_go(r#"{"data":[
            {"id":"kimi-k3.2-flash","go":{"monthly_usage":{"go":15,"go-plus":60,"go-teams":20}},"cost":{"text":{"input":{"price":0.3},"output":{"price":1.2}}}}
        ]}"#).unwrap();
        use autorouter_core_impl::ranking::{rank_within_tier, RankCandidate, RankClass, RankContext, BalanceProfile};
        let cand = |ref_str: &str, pos: usize, base: Option<f64>| RankCandidate {
            ref_str: ref_str.to_string(),
            ladder_pos: pos,
            class: RankClass::Subscription,
            base_cost_per_clean: base,
            eff_n: 0.0,
            eff_clean: 0.0,
            unknown_share: 0.0,
            meter_fresh: true,
            tightest_remaining: None,
            windows: Vec::new(),
            accumulates_monthly: true,
        };
        let rctx = RankContext {
            tier_prior_clean: 0.75,
            incumbent_pos: None,
            now_ms: 8_000_000_000_000,
            profile: BalanceProfile::Balanced,
        };
        // Tier leg: predicted costs from the two plan factors. OD list
        // rates load via the per-token map (router-published
        // $0.30/$1.20 per 1M, fetched 2026-12-27).
        let mut book2 = book.clone();
        book2.load_per_token_map(r#"{"open-design/kimi-k3.2-flash":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012}}"#).unwrap();
        let p_go = predicted_cost_per_clean(Some(&book2), "opencode-go", "kimi-k3.2-flash", RankClass::Subscription, "go", Some(crate::connections::ConnectionKind::OpenCodeGo), 1.25, 12_000).unwrap();
        let p_od2 = predicted_cost_per_clean(Some(&book2), "open-design", "kimi-k3.2-flash", RankClass::Subscription, "od-go", Some(crate::connections::ConnectionKind::OpenDesign), 1.25, 12_000).unwrap();
        assert!(p_go.is_finite() && p_od2.is_finite(), "both priced: go {p_go} od {p_od2}");
        // Same list prices => ratio is exactly the factor ratio.
        assert!((p_go / p_od2 - (10.0 / 15.0) / (10.0 / 100.0)).abs() < 1e-9, "go {p_go} od {p_od2}");
        let go_c = cand("opencode-go/kimi-k3.2-flash", 0, None);
        let od_c = cand("open-design/kimi-k3.2-flash", 1, None);
        let mut go_c = go_c; go_c.base_cost_per_clean = Some(p_go);
        let mut od_c = od_c; od_c.base_cost_per_clean = Some(p_od2);
        let out = rank_within_tier(&[go_c.clone(), od_c.clone()], &rctx);
        assert_eq!(out[0].ref_str, "open-design/kimi-k3.2-flash", "OD wins tier on effective cost");
        assert!(out[0].share > out[1].share, "OD share larger: {:?}", out.iter().map(|r| r.share).collect::<Vec<_>>());
        // Group leg: deficit RR over starting weights (1/factor).
        // This fixture names the real Kimi model (not the shared
        // `share_cfg` placeholder `m0`) so OpenDesign resolves its
        // published $100 per-model cap instead of the $220 plan total.
        let adapter = CoreAdapter::default();
        adapter.set_price_book(book2);
        let now = 8_000_000_000_000u64;
        let cfg = parse_config_value(&json!({
            "version": "1",
            "mode": "enforce",
            "tiers": {
                "SIMPLE": [{"provider":"prov","model":"simple-0"}],
                "MEDIUM": [
                    "pa/kimi-k3.2-flash#low",
                    "pb/kimi-k3.2-flash#max",
                    {"provider":"pc","model":"outside"},
                    {"provider":"opencode","model":"free-model"},
                    {"provider":"pz","model":"fast-free"}
                ],
                "COMPLEX": [{"provider":"prov","model":"complex-0"}],
                "REASONING": [{"provider":"prov","model":"reasoning-0"}]
            },
            "shareGroups": {
                "MEDIUM": [["pa/kimi-k3.2-flash#low", "pb/kimi-k3.2-flash#max"]]
            },
            "struggleThreshold": 0.35,
            "escalationCap": 1,
            "ttlTable": {"defaultMs": 300000},
            "cooldownMs": 240000
        })).expect("worked-example cfg");
        let ctx = simple_ctx();
        let mut st = State::default();
        let ana = ana_primary("plan a migration");
        let v_m = verdict(JevSource::Server, Some(Tier::Medium), Some("MEDIUM"), Some([0.1, 0.8, 0.05, 0.05]), true);
        adapter.set_allowance_snapshot(json!({
            "providers": {
                "pa": {"type": "open-design", "plan": "od-go"},
                "pb": {"type": "opencode-go", "plan": "go-teams"}
            },
            "usage": {}
        }));
        let ev = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v_m, now);
        let w_od = ev["shareWeights"]["pa/kimi-k3.2-flash"].as_f64().expect("od seeded");
        let w_go = ev["shareWeights"]["pb/kimi-k3.2-flash"].as_f64().expect("go seeded");
        // Raw starting weights are 1/factor: OD 100/10=10 vs
        // Go-Teams 20/20=1 (deficit RR normalizes when serving).
        assert!((w_od - 10.0).abs() < 1e-9, "od start {w_od} ({ev})");
        assert!((w_go - 1.0).abs() < 1e-9, "go start {w_go} ({ev})");
        assert!((w_od / w_go - 10.0).abs() < 1e-9, "ratio od/go = 10: {w_od}/{w_go} ({ev})");
        // Burn OD meter to 10% remaining: its group weight collapses
        // and Go wins the deficit-RR pick.
        adapter.set_allowance_snapshot(json!({
            "providers": {
                "pa": {"type": "open-design", "plan": "od-go"},
                "pb": {"type": "opencode-go", "plan": "go-teams"}
            },
            "usage": {
                "pa": {"fetchedAt": fetched_at(now, 10_000), "remaining": {"monthly": 0.10, "weekly": 0.10, "5h": 0.10}, "status": "ok"},
                "pb": {"fetchedAt": fetched_at(now, 10_000), "remaining": {"monthly": 1.0, "weekly": 1.0, "5h": 1.0}, "status": "ok"}
            }
        }));
        let ev2 = adapter.prompt_event_json(&st, &cfg, &ctx, &ana, &v_m, now + 1_000);
        let w_od2 = ev2["shareWeights"]["pa/kimi-k3.2-flash"].as_f64().unwrap();
        assert!(w_od2 < w_od * 0.2, "burned OD weight collapses: {w_od2} vs start {w_od} ({ev2})");
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana, &v_m, now + 2_000);
        // B1b: the fresh cheapest-first pick follows the stamped
        // tier ranking. OD burned to 10% (scarce binding window,
        // s up to 2.0) yet still ranks in the subscription class
        // with gate pass, ahead of the tier's free opencode row
        // only at class level — the ranked MEDIUM head here is
        // the free `opencode/free-model` (class Free beats
        // Subscription), so it serves. Deliberate B1b expectation
        // change: the grouped deficit-RR pick (pb) no longer
        // governs the cross-model fresh pick.
        assert_eq!(acts[0].ref_.as_ref().unwrap().provider, "opencode", "ranked free head wins fresh pick (B1b): {acts:?}");
    }

    #[test]
    fn subscription_factor_uses_per_model_allowance_for_go_and_od() {
        // Go fixture caps: deepseek-v4.1-flash go=100 (fee 10 -> 0.10),
        // deepseek-v4-pro go=15 (fee 10 -> 0.667). Same plan, different
        // models must differ; two plans on one model must differ too.
        let mut book = crate::pricing::PriceBook::new();
        book.load_go(r#"{"data":[
            {"id":"deepseek-v4.1-flash","go":{"monthly_usage":{"go":100,"go-plus":200,"go-teams":105}},"cost":{"text":{"input":{"price":0.15},"output":{"price":0.6}}}},
            {"id":"deepseek-v4-pro","go":{"monthly_usage":{"go":15,"go-plus":60,"go-teams":20}},"cost":{"text":{"input":{"price":0.66},"output":{"price":1.98}}}}
        ]}"#).unwrap();
        use crate::connections::ConnectionKind;
        let f_go = subscription_factor(&book, "opencode-go", "deepseek-v4.1-flash", "go", Some(ConnectionKind::OpenCodeGo)).unwrap();
        let f_pro = subscription_factor(&book, "opencode-go", "deepseek-v4-pro", "go", Some(ConnectionKind::OpenCodeGo)).unwrap();
        assert!((f_go - 0.10).abs() < 1e-9, "go flash {f_go}");
        assert!((f_pro - 10.0 / 15.0).abs() < 1e-9, "go pro {f_pro}");
        let f_plus = subscription_factor(&book, "opencode-go", "deepseek-v4.1-flash", "go-plus", Some(ConnectionKind::OpenCodeGo)).unwrap();
        assert!((f_plus - 0.20).abs() < 1e-9, "plus flash {f_plus}");
        // Plan unset / unknown model: unknown stays None (never free).
        assert!(subscription_factor(&book, "opencode-go", "deepseek-v4.1-flash", "", Some(ConnectionKind::OpenCodeGo)).is_none());
        assert!(subscription_factor(&book, "opencode-go", "no-such-model", "go", Some(ConnectionKind::OpenCodeGo)).is_none());
        // OpenDesign: per-model allowance (Haiku $15 on od-go -> 10/15).
        let f_od = subscription_factor(&book, "open-design", "claude-haiku-5-5", "od-go", Some(ConnectionKind::OpenDesign)).unwrap();
        assert!((f_od - 10.0 / 15.0).abs() < 1e-9, "od haiku {f_od}");
        let f_od_max = subscription_factor(&book, "open-design", "claude-haiku-5-5", "od-go-max", Some(ConnectionKind::OpenDesign)).unwrap();
        assert!((f_od_max - 200.0 / 75.0).abs() < 1e-9, "od haiku max {f_od_max}");
        // Unmapped OD model falls back to plan total (220 on od-go).
        let f_un = subscription_factor(&book, "open-design", "brand-new-model", "od-go", Some(ConnectionKind::OpenDesign)).unwrap();
        assert!((f_un - 10.0 / 220.0).abs() < 1e-9, "od unmapped {f_un}");
        // Typed monthlyCap/monthlyPrice override wins over built-ins
        // in the live factor: cap 50 (not published 15) -> 10/50;
        // price 20 with cap 50 -> 20/50.
        let f_cap = subscription_factor_over(&book, "open-design", "claude-haiku-5-5", "od-go", Some(ConnectionKind::OpenDesign), Some(50.0), None).unwrap();
        assert!((f_cap - 10.0 / 50.0).abs() < 1e-9, "typed cap {f_cap}");
        let f_both = subscription_factor_over(&book, "open-design", "claude-haiku-5-5", "od-go", Some(ConnectionKind::OpenDesign), Some(50.0), Some(20.0)).unwrap();
        assert!((f_both - 20.0 / 50.0).abs() < 1e-9, "typed both {f_both}");
        // Typed cap also rescues an otherwise-unknown plan lookup
        // only when a price is known; bad typed values fall back.
        let f_bad = subscription_factor_over(&book, "open-design", "claude-haiku-5-5", "od-go", Some(ConnectionKind::OpenDesign), Some(f64::NAN), Some(-1.0)).unwrap();
        assert!((f_bad - 10.0 / 15.0).abs() < 1e-9, "invalid typed falls back {f_bad}");
    }

    #[test]
    fn predicted_cost_two_plans_differ_end_to_end() {
        let mut book = crate::pricing::PriceBook::new();
        book.load_go(r#"{"data":[
            {"id":"deepseek-v4.1-flash","go":{"monthly_usage":{"go":100,"go-plus":200,"go-teams":105}},"cost":{"text":{"input":{"price":0.15},"output":{"price":0.6}}}}
        ]}"#).unwrap();
        use crate::connections::ConnectionKind;
        use autorouter_core_impl::ranking::RankClass;
        let c_go = predicted_cost_per_clean(Some(&book), "opencode-go", "deepseek-v4.1-flash", RankClass::Subscription, "go", Some(ConnectionKind::OpenCodeGo), 1.25, 12_000).unwrap();
        let c_plus = predicted_cost_per_clean(Some(&book), "opencode-go", "deepseek-v4.1-flash", RankClass::Subscription, "go-plus", Some(ConnectionKind::OpenCodeGo), 1.25, 12_000).unwrap();
        assert!(c_go.is_finite() && c_plus.is_finite());
        assert!((c_plus - 2.0 * c_go).abs() < 1e-9, "go {c_go} plus {c_plus}: fee/cap 10/100 vs 40/200");
    }

    #[test]
    fn trial_turn_seen_pruned_on_success() {
        // Finding 4: trial_turn_seen must not grow unbounded — a
        // successful settle prunes the turn's key(s).
        let cfg = cfg_trial("enforce", "opencode-go/deepseek-v4.1-flash#max", 2);
        let adapter = CoreAdapter::default();
        let now = 14_000_000_000_000u64;
        let ctx = ctx_at_turn("child-prune", 1);
        let mut st = State::default();
        let acts = adapter.step(&mut st, &cfg, &ctx, &ana_primary("prune ask"), &verdict_complex_srv(), now);
        assert_eq!(acts.len(), 1);
        assert!(adapter.trial_turn_seen_len() >= 1, "drawn turn recorded in seen set");
        let served = acts[0].ref_.clone().unwrap();
        let _ = adapter.on_commit(&mut st, &cfg, &ctx, &served, now + 100);
        let _ = adapter.on_settle(&mut st, &cfg, &ctx, "succeeded", now + 200);
        assert_eq!(adapter.trial_turn_seen_len(), 0, "successful settle prunes the seen set");
    }
}
