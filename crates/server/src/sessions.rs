//! Plan Task 18: session keying/store (spec §7.11).
//!
//! In-memory `DashMap`-shaped map (std `Mutex<HashMap>` behind `Arc`
//! entries — `dashmap` is not a dependency) plus SQLite write-behind on
//! the shared `session_states` table: dirty entries flush every 2 s or
//! 50 dirty, idle entries sweep after 24 h, and above 10,000 entries the
//! idle->1 h tail is evicted down to 8,000. Cold-load happens on first
//! request for a session id via the [`SessionPersister`] seam.
//!
//! State is keyed ONLY on `x-opencode-session-id` (spec §7.2/U4):
//! headerless requests get a fresh ephemeral [`StoredSession`] that is
//! never inserted, so `entry_for` with no session id cannot mutate (or
//! even observe) any real session's pin.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use autorouter_core_impl::machine::State;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context_fit::{self, UsageSnapshot};
use crate::pipeline::SessionContext;

/// Idle eviction threshold (spec §7.11 sweep).
pub const SESSION_TTL_MS: u64 = 24 * 3_600_000;
/// Records review C2: a pending episode closes (without
/// eviction) once its session has been idle this long — long
/// enough that a thinking pause never closes a live turn, short
/// enough that abandoned tasks land the same day they end.
pub const IDLE_CLOSE_THRESHOLD_MS: u64 = 30 * 60_000;
/// Above this many live sessions, idle->1 h entries are evicted (§7.11).
pub const SESSION_CAP: usize = 10_000;
/// Eviction target once the cap trips (§7.11).
pub const SESSION_CAP_TARGET: usize = 8_000;
/// Write-behind cadence: flush at most this stale (§7.11).
pub const FLUSH_INTERVAL_MS: u64 = 2_000;
/// Write-behind batch size: flush once this many entries are dirty (§7.11).
pub const FLUSH_DIRTY_COUNT: usize = 50;
/// Dedupe ring for `tool_call_id`s (§7.4).
pub const SEEN_TOOL_ID_RING: usize = 500;

/// Per-session bookkeeping beside the brain state (spec §7.11).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionMeta {
    pub last_checkpoint_hash: Option<String>,
    /// B47: sha256 of the sanitized ask (`tier_ctx.ask`) last judged at a
    /// turn boundary. In-memory only — serde-skipped, never persisted
    /// (no schema migration); a restart simply re-judges the live turn.
    #[serde(skip)]
    pub last_judged_ask_hash: Option<String>,
    pub compaction_pending: bool,
    pub needs_repick: bool,
    /// Slice 1 (§5.1/B1): persisted task counter, advanced only at the
    /// §38 boundary gate. 0 = no task opened yet.
    #[serde(default)]
    pub turn_index: i64,
    /// Slice 1 (§5.3/B2): pending-turn tool-outcome accumulators,
    /// reset when the counter advances. (`none`/`pass`/`fail` on
    /// `last_test_outcome`, empty = none.)
    #[serde(default)]
    pub pending_tool_fail_count: i64,
    #[serde(default)]
    pub pending_tool_fail_expected_count: i64,
    #[serde(default)]
    pub pending_last_test_outcome: String,
    /// Slice 2 (FR3-G2): persisted pending-episode accumulators flushed
    /// through the same write-behind `meta_json`, so restart neither drops
    /// an episode nor double-counts it. Reset by `advance_turn` (boundary)
    /// and by eviction-close (G1a). `pending_first_*` = first-serving
    /// candidate/tier/router (FR3-G4, immutable once the episode opens);
    /// `pending_served_by` lists every distinct serving candidate.
    #[serde(default)]
    pub pending_provider_send_failures: i64,
    #[serde(default)]
    pub pending_model_send_failures: i64,
    #[serde(default)]
    pub pending_attempts: i64,
    #[serde(default)]
    pub pending_cost_usd: Option<f64>,
    #[serde(default)]
    pub pending_actual_cost: Option<f64>,
    /// Plan factor for the first-serving candidate (`price/cap`
    /// Go-style, 0 free, 1 PAYG/api) stamped at settle time by the
    /// caller that knows the connection plan. `pending_rollup`
    /// falls back to `list_cost * factor` when no explicit actual
    /// cost was folded in, so actual_cost_usd is stamped instead
    /// of staying NULL for every closed episode.
    #[serde(default)]
    pub pending_actual_factor: Option<f64>,
    #[serde(default)]
    pub pending_prompt_tokens: i64,
    #[serde(default)]
    pub pending_completion_tokens: i64,
    #[serde(default)]
    pub pending_escalated: bool,
    /// Late judge score (0..=100, quality `combined_score * 100`) for
    /// the pending episode, stamped by the quality worker join and
    /// consumed by `pending_rollup` only when the objective outcome
    /// is unknown. Persisted so a close after restart still judges.
    #[serde(default)]
    pub pending_judge_score: Option<i64>,
    #[serde(default)]
    pub pending_judge_verdict: Option<String>,
    /// Escalation floor feed-forward: objective outcome of the turn
    /// closed by the last `advance_turn` (`Some(false)` = not-clean,
    /// `Some(true)` = clean, `None` = unknown/no close yet). Stamped
    /// at boundary from pending accumulators via `derive_clean`
    /// (expected-only failures never count); next boundary floors
    /// +1 tier and re-judges when `Some(false)`. Persisted in
    /// meta_json so a restart keeps the floor.
    #[serde(default)]
    pub previous_turn_clean: Option<bool>,
    #[serde(default)]
    pub pending_first_provider: Option<String>,
    #[serde(default)]
    pub pending_first_model: Option<String>,
    #[serde(default)]
    pub pending_first_variant: Option<String>,
    #[serde(default)]
    pub pending_first_tier: Option<String>,
    #[serde(default)]
    pub pending_first_router: Option<String>,
    #[serde(default)]
    pub pending_is_child: bool,
    #[serde(default)]
    pub pending_task_type: Option<String>,
    #[serde(default)]
    pub pending_served_by: Vec<String>,
    #[serde(default)]
    pub pending_last_status: Option<String>,
    #[serde(default)]
    pub pending_last_error_class: Option<String>,
    /// §5.9: whole-turn assignment captured at the episode's first
    /// settled request (`trial`/`router`/`shadow`/`user-pin`); trial
    /// turns log the effective rate as propensity (never 1.0).
    #[serde(default)]
    pub pending_assignment: Option<String>,
    #[serde(default)]
    pub pending_propensity: Option<f64>,
    /// Records review C2: true for sessionless/direct episodes
    /// (no real session id, no boundary). Their rollup closes at
    /// turn 0 under a synthetic key at settle time; keyed turns
    /// never set this.
    #[serde(default)]
    pub pending_sessionless: bool,
    /// Records review C3/M1: per-attempt actual spend folded in
    /// at settle time (each attempt priced with ITS provider's
    /// factor, or its explicit actual). `pending_rollup` prefers
    /// this exact sum over the first-factor fallback; the
    /// fallback remains only when no attempt was priced.
    #[serde(default)]
    pub pending_actual_sum: Option<f64>,
    /// Records review C3: request ids already folded into this
    /// pending episode. A client retry that REALLY re-sent folds
    /// again (new id or no id); only an exact re-fold of the
    /// same settled request (same request_id) is deduped, so no
    /// upstream spend is ever dropped.
    #[serde(default)]
    pub pending_seen_request_ids: Vec<String>,
    pub seen_tool_call_ids: VecDeque<String>,
    pub last_prompt_tokens: u64,
    pub last_message_prefix_hash: Option<String>,
    pub last_message_count: usize,
    pub last_used_ms: u64,
}

impl SessionMeta {
    /// Prior-turn snapshot for the prefix-hit token estimate (§7.8).
    pub fn snapshot(&self) -> UsageSnapshot {
        UsageSnapshot {
            prompt_tokens: self.last_prompt_tokens,
            last_message_prefix_hash: self.last_message_prefix_hash.clone(),
            last_message_count: self.last_message_count,
        }
    }

    /// Record a completed request's usage for the next prefix estimate.
    pub fn record_usage(&mut self, body: &Value, prompt_tokens: u64, now_ms: u64) {
        let snap = context_fit::snapshot_for(body, prompt_tokens);
        self.last_prompt_tokens = snap.prompt_tokens;
        self.last_message_prefix_hash = snap.last_message_prefix_hash;
        self.last_message_count = snap.last_message_count;
        self.last_used_ms = now_ms;
    }

    /// Merge call ids into the dedupe ring (newest wins, capped at 500).
    pub fn note_tool_call_ids(&mut self, ids: impl IntoIterator<Item = String>) {
        for id in ids {
            if id.is_empty() || self.seen_tool_call_ids.iter().any(|x| x == &id) {
                continue;
            }
            self.seen_tool_call_ids.push_back(id);
            while self.seen_tool_call_ids.len() > SEEN_TOOL_ID_RING {
                self.seen_tool_call_ids.pop_front();
            }
        }
    }

    /// Slice 1 (§5.1): advance the task counter at a §38 boundary and
    /// reset the pending-turn B2 accumulators. Title/compaction/tool
    /// loops never call this.
    pub fn advance_turn(&mut self) -> i64 {
        // Feed-forward stamp BEFORE reset: objective outcome of the
        // turn being closed. Expected-only failures never count
        // (derive_clean ignores pending_tool_fail_expected_count);
        // unknown stays None so no floor fires on a guess.
        let (clean, _basis) = crate::pipeline::derive_clean(
            &self.pending_last_test_outcome,
            self.pending_tool_fail_count,
            self.pending_last_status.as_deref().map_or(true, |s| s == "ok"),
            self.pending_model_send_failures,
            self.pending_provider_send_failures,
        );
        self.previous_turn_clean = clean.map(|c| c == 1);
        self.turn_index = self.turn_index.saturating_add(1).max(1);
        self.pending_tool_fail_count = 0;
        self.pending_tool_fail_expected_count = 0;
        self.pending_last_test_outcome = "none".to_string();
        self.reset_pending_episode();
        self.turn_index
    }

    /// Previous-turn objective outcome for the escalation floor
    /// (`Some(false)` floors +1 tier and forces re-judge; clean or
    /// unknown never floors).
    pub fn previous_turn_clean(&self) -> Option<bool> {
        self.previous_turn_clean
    }

    /// Test/direct stamp of the previous-turn outcome (the boundary
    /// path stamps via `advance_turn`).
    pub fn record_previous_outcome(&mut self, clean: bool) {
        self.previous_turn_clean = Some(clean);
    }

    /// Slice 2 (FR3-G2): clear every pending-episode accumulator. Called
    /// by `advance_turn` (the §38 boundary already closed the previous
    /// turn through the store) and by eviction-close (FR3-G1a).
    pub fn reset_pending_episode(&mut self) {
        self.pending_provider_send_failures = 0;
        self.pending_model_send_failures = 0;
        self.pending_attempts = 0;
        self.pending_cost_usd = None;
        self.pending_actual_cost = None;
        self.pending_actual_factor = None;
        self.pending_prompt_tokens = 0;
        self.pending_completion_tokens = 0;
        self.pending_escalated = false;
        self.pending_first_provider = None;
        self.pending_first_model = None;
        self.pending_first_variant = None;
        self.pending_first_tier = None;
        self.pending_first_router = None;
        self.pending_is_child = false;
        self.pending_task_type = None;
        self.pending_served_by.clear();
        self.pending_last_status = None;
        self.pending_last_error_class = None;
        self.pending_assignment = None;
        self.pending_propensity = None;
        self.pending_judge_score = None;
        self.pending_judge_verdict = None;
        self.pending_sessionless = false;
        self.pending_actual_sum = None;
        self.pending_seen_request_ids.clear();
    }

    /// Slice 2 (FR3-G1a/G2): is there an open episode worth closing?
    /// Non-empty pending turn = any accumulator has moved.
    /// Turn 0 is closable ONLY for sessionless/direct episodes
    /// (records review C2): those never get a boundary-advanced
    /// counter, so closing turn 0 under a synthetic key is their
    /// only record path. Keyed turns keep the turn>0 rule.
    pub fn pending_non_empty(&self) -> bool {
        (self.turn_index > 0 || self.pending_sessionless)
            && (self.pending_attempts > 0
                || self.pending_tool_fail_count > 0
                || self.pending_tool_fail_expected_count > 0
                || self.pending_provider_send_failures > 0
                || self.pending_model_send_failures > 0
                || self.pending_first_model.is_some()
                || self.pending_cost_usd.is_some()
                || self.pending_last_status.is_some())
    }

    /// Slice 2 (FR3-G1a/G2): fold one settled request into the pending
    /// episode accumulators. First-serving candidate is captured once
    /// (FR3-G4) and never overwritten by a later send; every distinct
    /// serving candidate joins `pending_served_by` for drill-down.
    #[allow(clippy::too_many_arguments)]
    pub fn note_episode_request(
        &mut self,
        provider: Option<&str>,
        model: Option<&str>,
        variant: Option<&str>,
        tier: Option<&str>,
        router_key: Option<&str>,
        is_child: bool,
        task_type: Option<&str>,
        status: Option<&str>,
        error_class: Option<&str>,
        sends: i64,
        provider_failures: i64,
        model_failures: i64,
        prompt_tokens: i64,
        completion_tokens: i64,
        cost_usd: Option<f64>,
        actual_cost: Option<f64>,
        escalated: bool,
        assignment: Option<&str>,
        propensity: Option<f64>,
    ) {
        if self.pending_first_model.is_none() {
            if self.pending_assignment.is_none() {
                self.pending_assignment = assignment.map(str::to_string);
                self.pending_propensity = propensity;
            }
            self.pending_first_provider = provider.map(str::to_string);
            self.pending_first_model = model.map(str::to_string);
            self.pending_first_variant = variant.map(str::to_string);
            self.pending_first_tier = tier.map(str::to_string);
            self.pending_first_router = router_key.map(str::to_string);
            self.pending_is_child = is_child;
        }
        if let Some(tt) = task_type {
            if self.pending_task_type.is_none() {
                self.pending_task_type = Some(tt.to_string());
            }
        }
        if let (Some(p), Some(m)) = (provider, model) {
            let cand = format!("{p}/{m}");
            if !self.pending_served_by.iter().any(|c| c == &cand) {
                self.pending_served_by.push(cand);
            }
        }
        self.pending_attempts = self.pending_attempts.saturating_add(sends.max(0));
        self.pending_provider_send_failures =
            self.pending_provider_send_failures.saturating_add(provider_failures.max(0));
        self.pending_model_send_failures =
            self.pending_model_send_failures.saturating_add(model_failures.max(0));
        self.pending_prompt_tokens = self.pending_prompt_tokens.saturating_add(prompt_tokens.max(0));
        self.pending_completion_tokens =
            self.pending_completion_tokens.saturating_add(completion_tokens.max(0));
        if let Some(c) = cost_usd {
            self.pending_cost_usd = Some(self.pending_cost_usd.unwrap_or(0.0) + c);
        }
        if let Some(c) = actual_cost {
            self.pending_actual_cost = Some(self.pending_actual_cost.unwrap_or(0.0) + c);
        }
        if escalated {
            self.pending_escalated = true;
        }
        if let Some(s) = status {
            self.pending_last_status = Some(s.to_string());
        }
        self.pending_last_error_class = error_class.map(str::to_string);
    }

    /// Stamp the plan factor for the pending episode (first-serving
    /// candidate only, like `pending_first_*`). Non-finite/negative
    /// factors are ignored so a bad stamp can never poison the
    /// actual-cost fallback.
    pub fn note_pending_actual_factor(&mut self, factor: f64) {
        if self.pending_actual_factor.is_none() && factor.is_finite() && factor >= 0.0 {
            self.pending_actual_factor = Some(factor);
        }
    }

    /// Records review C3: record one request_id against this
    /// episode. Returns false when the SAME settled request is
    /// folded a second time (exact duplicate — no new upstream
    /// call) so the caller skips the fold entirely. A real retry
    /// (new request id, or none) always folds again.
    pub fn note_episode_request_id(&mut self, request_id: Option<&str>) -> bool {
        let Some(id) = request_id.filter(|s| !s.is_empty()) else { return true };
        if self.pending_seen_request_ids.iter().any(|x| x == id) {
            return false;
        }
        self.pending_seen_request_ids.push(id.to_string());
        // Bounded ring (records C2): same cap as the tool-id ring,
        // so a long-lived session's seen set can never grow
        // unbounded. Evicted ids may fold again; recent ones dedupe.
        while self.pending_seen_request_ids.len() > SEEN_TOOL_ID_RING {
            self.pending_seen_request_ids.remove(0);
        }
        true
    }

    /// Records review C3/M1: fold one attempt's ACTUAL spend,
    /// already priced with that attempt's own provider factor
    /// (or its explicit actual). Summed exactly once per fold;
    /// `pending_rollup` prefers this sum when present.
    pub fn note_pending_actual(&mut self, actual_usd: Option<f64>) {
        if let Some(a) = actual_usd.filter(|v| v.is_finite() && *v >= 0.0) {
            self.pending_actual_sum = Some(self.pending_actual_sum.unwrap_or(0.0) + a);
        }
    }

    /// Stamp a late judge result (0..=100) onto the pending episode.
    /// Clamped to 0..=100; non-finite input is ignored by callers
    /// (they pass only finite combined scores).
    pub fn note_pending_judge(&mut self, score_100: i64, verdict: Option<String>) {
        self.pending_judge_score = Some(score_100.clamp(0, 100));
        self.pending_judge_verdict = verdict;
        self.pending_last_status.get_or_insert_with(|| "ok".to_string());
    }

    /// Slice 2 (FR3-G1a): close the pending turn into a rollup row, or
    /// `None` when the pending turn is empty (never close an empty turn,
    /// never close turn 0). Next-turn signal is `unknown` on this path
    /// (no boundary ever judged it); eviction callers pass `closed_ms` =
    /// eviction time, boundary callers pass the boundary time.
    pub fn pending_rollup(&self, session_id: &str, closed_ms: i64) -> Option<crate::store::TaskRollupRow> {
        if !self.pending_non_empty() {
            return None;
        }
        let (clean, basis) = crate::pipeline::derive_clean(
            &self.pending_last_test_outcome,
            self.pending_tool_fail_count,
            self.pending_last_status.as_deref() == Some("ok"),
            self.pending_model_send_failures,
            self.pending_provider_send_failures,
        );
        // Objective outcome always wins; judge only fills unknown.
        let (clean, basis) = if clean.is_none() {
            crate::pipeline::derive_clean_from_judge(self.pending_judge_score)
        } else {
            (clean, basis)
        };
        let candidate = match (&self.pending_first_provider, &self.pending_first_model) {
            (Some(p), Some(m)) => Some(format!("{p}/{m}")),
            (_, Some(m)) => Some(m.clone()),
            _ => None,
        };
        let served_by_json = if self.pending_served_by.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&self.pending_served_by).unwrap_or_default())
        };
        Some(crate::store::TaskRollupRow {
            session_id: session_id.to_string(),
            turn_index: self.turn_index,
            role: Some(if self.pending_is_child { "sub".to_string() } else { "lead".to_string() }),
            tier: self.pending_first_tier.clone(),
            task_type: self.pending_task_type.clone(),
            candidate,
            provider: self.pending_first_provider.clone(),
            model: self.pending_first_model.clone(),
            variant: self.pending_first_variant.clone(),
            router_key: self.pending_first_router.clone(),
            is_child: Some(i64::from(self.pending_is_child)),
            clean: clean.map(i64::from),
            basis: basis.to_string(),
            closed_ms,
            list_cost_usd: self.pending_cost_usd,
            // Explicit actual (upstream breakdown) wins; else the
            // per-attempt exact sum (each attempt priced with its
            // own provider's factor — records C3/M1); else stamp
            // list x first plan-factor as the legacy fallback.
            actual_cost_usd: self.pending_actual_cost.or_else(|| self.pending_actual_sum).or_else(|| {
                match (self.pending_cost_usd, self.pending_actual_factor) {
                    (Some(list), Some(f))
                        if list.is_finite() && list >= 0.0 && f.is_finite() && f >= 0.0 =>
                    {
                        Some(list * f)
                    }
                    _ => None,
                }
            }),
            quota_tokens: Some(self.pending_prompt_tokens.saturating_add(self.pending_completion_tokens)),
            attempts: self.pending_attempts,
            provider_send_failures: self.pending_provider_send_failures,
            model_send_failures: self.pending_model_send_failures,
            tool_fail_count: self.pending_tool_fail_count,
            tool_fail_expected_count: self.pending_tool_fail_expected_count,
            last_test_outcome: if self.pending_last_test_outcome.is_empty() {
                None
            } else {
                Some(self.pending_last_test_outcome.clone())
            },
            escalated: i64::from(self.pending_escalated),
            propensity: self.pending_propensity.or(Some(1.0)),
            assignment: self.pending_assignment.clone().or_else(|| Some("router".to_string())),
            served_by_json,
            judge_score: self.pending_judge_score,
            judge_verdict: self.pending_judge_verdict.clone(),
        })
    }

    /// Stamp a sessionless close row with its unique key (records
    /// C2 + r2-1): every REAL upstream call gets
    /// `sessionless:<request-id>-<closed_ms>-<seq>`, so two distinct
    /// headerless episodes with an identical body (same body-hash
    /// request_id) never share a key and the second rollup cannot
    /// drop behind the first on the `(session_id, turn_index)` PK.
    /// `turn_index` stays 0; uniqueness comes from the suffix. A
    /// replay that made no upstream call never reaches here (no
    /// settle, no fold), so it cannot recount.
    pub fn stamp_sessionless_close(
        &self,
        row: &mut crate::store::TaskRollupRow,
        uniq: &str,
        closed_ms: i64,
        seq: u64,
    ) {
        let base = if uniq.is_empty() {
            "noseq".to_string()
        } else {
            uniq.to_string()
        };
        row.session_id = format!("sessionless:{base}-{closed_ms}-{seq}");
        row.turn_index = 0;
    }

    /// A compaction request succeeded: the NEXT primary/post-compaction
    /// request may force-fresh (§7.1 rows 2/3/5).
    pub fn note_compaction_success(&mut self) {
        self.compaction_pending = true;
        self.needs_repick = true;
    }

    /// B47: record the sanitized-ask hash judged at this turn boundary.
    /// Same-session retries/tool-loop continuations of that ask skip the
    /// judge (0 POSTs); a new ask hash or a failed judge leaves it unset
    /// so the same input may be judged again. In-memory only.
    pub fn note_judged(&mut self, hash: &str) {
        if hash.trim().is_empty() {
            self.last_judged_ask_hash = None;
        } else {
            self.last_judged_ask_hash = Some(hash.to_string());
        }
    }

    /// A post-compaction request was judged with this checkpoint hash:
    /// later repeats of the same hash keep normal pin rules.
    pub fn note_checkpoint_seen(&mut self, hash: Option<&str>) {
        if let Some(h) = hash {
            self.last_checkpoint_hash = Some(h.to_string());
        }
        self.compaction_pending = false;
        self.needs_repick = false;
    }
}

/// One stored session: brain state + pipeline metadata (§7.11).
#[derive(Debug, Clone)]
pub struct StoredSession {
    pub core: State,
    pub meta: SessionMeta,
}

impl Default for StoredSession {
    fn default() -> Self {
        Self {
            core: State::default(),
            meta: SessionMeta::default(),
        }
    }
}

/// SQLite write-behind seam for `session_states` rows. The landed
/// `crate::store::Store` exposes no session API, so Task 18 owns this
/// tiny persister against the same database file/schema.
pub trait SessionPersister: Send + Sync {
    fn load(&self, session_id: &str) -> Option<(State, SessionMeta)>;
    fn upsert(&self, session_id: &str, state: &State, meta: &SessionMeta, now_ms: u64);
    fn delete_expired(&self, cutoff_ms: u64);
}

/// Persister on the shared `duskrouter.sqlite` in the data directory.
pub struct SqliteSessionPersister {
    path: PathBuf,
    // One long-lived connection behind a mutex (created lazily on
    // first use, pragmas applied once). Opening a fresh connection
    // per load/upsert (WAL pragma + CREATE TABLE IF NOT EXISTS +
    // open/close) turned every distinct-session request into a
    // ~0.5-8ms sqlite open under load; the mutex serializes only
    // the short sqlite calls themselves.
    conn: std::sync::OnceLock<std::sync::Mutex<Option<rusqlite::Connection>>>,
}

impl SqliteSessionPersister {
    pub fn new(path: PathBuf) -> Self {
        Self { path, conn: std::sync::OnceLock::new() }
    }

    fn with_conn<R>(&self, f: impl FnOnce(&rusqlite::Connection) -> Option<R>) -> Option<R> {
        let cell = self.conn.get_or_init(|| std::sync::Mutex::new(None));
        let mut guard = cell.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_none() {
            let conn = rusqlite::Connection::open(&self.path).ok()?;
            let _ = conn.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; PRAGMA synchronous=NORMAL;\
                 CREATE TABLE IF NOT EXISTS session_states (\
                   session_id TEXT PRIMARY KEY, state_json TEXT NOT NULL, meta_json TEXT NOT NULL,\
                   updated_ms INTEGER NOT NULL, last_used_ms INTEGER NOT NULL);"
            );
            *guard = Some(conn);
        }
        let conn = guard.as_ref()?;
        f(conn)
    }
}

impl SessionPersister for SqliteSessionPersister {
    fn load(&self, session_id: &str) -> Option<(State, SessionMeta)> {
        self.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT state_json, meta_json FROM session_states WHERE session_id = ?1",
                    rusqlite::params![session_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .ok()?;
            let state: State = serde_json::from_str(&row.0).ok()?;
            let meta: SessionMeta = serde_json::from_str(&row.1).ok()?;
            Some((state, meta))
        })
    }

    fn upsert(&self, session_id: &str, state: &State, meta: &SessionMeta, now_ms: u64) {
        let state_json = serde_json::to_string(state).unwrap_or_default();
        let meta_json = serde_json::to_string(meta).unwrap_or_default();
        let last_used = meta.last_used_ms.max(now_ms);
        let _ = self.with_conn(|conn| {
            conn.execute(
            "INSERT INTO session_states (session_id, state_json, meta_json, updated_ms, last_used_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(session_id) DO UPDATE SET state_json = excluded.state_json, \
               meta_json = excluded.meta_json, updated_ms = excluded.updated_ms, \
               last_used_ms = excluded.last_used_ms",
            rusqlite::params![session_id, state_json, meta_json, now_ms as i64, last_used as i64],
            );
            Some(())
        });
    }

    fn delete_expired(&self, cutoff_ms: u64) {
        let _ = self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM session_states WHERE last_used_ms < ?1",
                rusqlite::params![cutoff_ms as i64],
            );
            Some(())
        });
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// In-memory session map + write-behind flush (§7.11). Entries are
/// `Arc<Mutex<StoredSession>>` so the engine can hold one across a
/// request without holding the map lock.
pub struct SessionStore {
    entries: Mutex<HashMap<String, Arc<Mutex<StoredSession>>>>,
    dirty: Mutex<HashSet<String>>,
    persister: Option<Arc<dyn SessionPersister>>,
    /// Slice 2 (FR3-G1a): eviction-close hook. `sweep` calls it for every
    /// entry with a non-empty pending turn BEFORE dropping the entry, so
    /// an evicted episode still lands its rollup. Wired at engine start
    /// (lib.rs) to `Store::record_task_rollup`; `None` keeps tests and
    /// legacy mode untouched.
    close_hook: Mutex<Option<Arc<dyn Fn(crate::store::TaskRollupRow) + Send + Sync>>>,
}

impl SessionStore {
    pub fn new() -> Self {
        Self::with_persister(None)
    }

    pub fn with_persister(persister: Option<Arc<dyn SessionPersister>>) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            dirty: Mutex::new(HashSet::new()),
            persister,
            close_hook: Mutex::new(None),
        }
    }

    /// Slice 2 (FR3-G1a): install (or clear) the eviction-close hook.
    /// Called from `sweep` for each evicted entry whose pending turn is
    /// non-empty; the hook writes the rollup through the store writer.
    pub fn set_close_hook(
        &self,
        hook: Option<Arc<dyn Fn(crate::store::TaskRollupRow) + Send + Sync>>,
    ) {
        *lock(&self.close_hook) = hook;
    }

    fn close_hook(&self) -> Option<Arc<dyn Fn(crate::store::TaskRollupRow) + Send + Sync>> {
        lock(&self.close_hook).clone()
    }

    /// Records review C1: stamp a judge score that arrived for a
    /// turn whose rollup does not exist yet (judge-before-close)
    /// into the session's pending episode, so `pending_rollup`
    /// consults it at close. Returns false when no stored entry
    /// exists (sessionless traffic has no episode to stamp).
    pub fn note_pending_judge_for(
        &self,
        session_id: &str,
        score_100: i64,
        verdict: Option<String>,
    ) -> bool {
        let entry = {
            let map = lock(&self.entries);
            map.get(session_id).cloned()
        };
        let Some(entry) = entry else { return false };
        let mut guard = lock(&entry);
        guard.meta.note_pending_judge(score_100, verdict);
        true
    }

    /// Records review C2 shutdown path: close EVERY pending
    /// episode now (threshold 0), no eviction.
    pub fn close_all_pending(&self, now_ms: u64) -> usize {
        self.close_idle(0, now_ms)
    }

    pub fn len(&self) -> usize {
        lock(&self.entries).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn contains(&self, session_id: &str) -> bool {
        lock(&self.entries).contains_key(session_id)
    }

    pub fn dirty_count(&self) -> usize {
        lock(&self.dirty).len()
    }

    /// Entry for one request: the stored session when the request carries
    /// `x-opencode-session-id` (cold-loading from SQLite on first sight),
    /// else a throwaway ephemeral entry that is never stored (§7.2/U4).
    /// Keyed entries are marked dirty (use today, flush within 2 s).
    pub fn entry_for(
        &self,
        ctx: &SessionContext,
        now_ms: u64,
    ) -> Arc<Mutex<StoredSession>> {
        let Some(session_id) = ctx.session_id.as_deref().filter(|s| !s.is_empty()) else {
            let mut fresh = StoredSession::default();
            fresh.meta.last_used_ms = now_ms;
            return Arc::new(Mutex::new(fresh));
        };
        let entry = {
            let mut map = lock(&self.entries);
            if let Some(hit) = map.get(session_id) {
                hit.clone()
            } else {
                let loaded = self
                    .persister
                    .as_ref()
                    .and_then(|p| p.load(session_id))
                    .map(|(core, meta)| StoredSession { core, meta });
                let entry = Arc::new(Mutex::new(loaded.unwrap_or_default()));
                map.insert(session_id.to_string(), entry.clone());
                entry
            }
        };
        {
            let mut guard = lock(&entry);
            guard.meta.last_used_ms = now_ms;
        }
        lock(&self.dirty).insert(session_id.to_string());
        entry
    }

    pub fn mark_dirty(&self, session_id: &str) {
        lock(&self.dirty).insert(session_id.to_string());
    }

    /// Upsert every dirty entry through the persister; returns how many
    /// were flushed. With no persister this only clears the dirty set.
    pub fn flush_dirty(&self, now_ms: u64) -> usize {
        let ids: Vec<String> = lock(&self.dirty).drain().collect();
        let Some(persister) = self.persister.clone() else {
            return ids.len();
        };
        let map = lock(&self.entries);
        let mut flushed = 0usize;
        for id in &ids {
            let Some(entry) = map.get(id) else { continue };
            let guard = lock(entry);
            persister.upsert(id, &guard.core, &guard.meta, now_ms);
            flushed += 1;
        }
        flushed
    }

    /// Flush when 2 s elapsed since `last_flush_ms` or >=50 entries are
    /// dirty (§7.11). Returns true when a flush ran.
    pub fn flush_due(&self, last_flush_ms: &mut u64, now_ms: u64) -> bool {
        let due = now_ms.saturating_sub(*last_flush_ms) >= FLUSH_INTERVAL_MS
            || self.dirty_count() >= FLUSH_DIRTY_COUNT;
        if due {
            self.flush_dirty(now_ms);
            *last_flush_ms = now_ms;
        }
        due
    }

    /// Records review C2: close pending episodes of sessions idle
    /// longer than `idle_threshold_ms` WITHOUT evicting the entry
    /// (pin/core survive; a resumed session continues its next
    /// turn — the closed episode's pending accumulators reset, so
    /// re-close is a no-op). Timer/shutdown callers drive this;
    /// `sweep` still evicts at the 24h TTL with the same close.
    /// Returns how many episodes closed.
    pub fn close_idle(&self, idle_threshold_ms: u64, now_ms: u64) -> usize {
        let hook = self.close_hook();
        let Some(h) = hook else { return 0 };
        let closed_now = now_ms as i64;
        let ids: Vec<String> = {
            let map = lock(&self.entries);
            map.iter()
                .filter(|(_, entry)| {
                    let m = lock(entry);
                    m.meta.pending_non_empty()
                        && now_ms.saturating_sub(m.meta.last_used_ms) > idle_threshold_ms
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut closed = 0usize;
        for id in &ids {
            let entry = {
                let map = lock(&self.entries);
                map.get(id).cloned()
            };
            let Some(entry) = entry else { continue };
            let mut guard = lock(&entry);
            if guard.meta.last_used_ms > 0
                && now_ms.saturating_sub(guard.meta.last_used_ms) <= idle_threshold_ms
            {
                continue;
            }
            if let Some(row) = guard.meta.pending_rollup(id, closed_now) {
                guard.meta.reset_pending_episode();
                drop(guard);
                h(row);
                closed += 1;
            }
        }
        closed
    }

    /// Evict idle->24 h entries; above the 10,000 cap also evict the
    /// idle->1 h tail (oldest first) down to 8,000 (§7.11). Returns the
    /// number evicted.
    pub fn sweep(&self, now_ms: u64) -> usize {
        let mut evicted = 0usize;
        {
            let mut map = lock(&self.entries);
            let mut stale: Vec<String> = Vec::new();
            for (id, entry) in map.iter() {
                let last = lock(entry).meta.last_used_ms;
                if now_ms.saturating_sub(last) > SESSION_TTL_MS {
                    stale.push(id.clone());
                }
            }
            let hook = self.close_hook();
            let closed_now = now_ms as i64;
            for id in &stale {
                if let Some(h) = &hook {
                    if let Some(entry) = map.get(id) {
                        if let Some(row) = lock(entry).meta.pending_rollup(id, closed_now) {
                            h(row);
                        }
                    }
                }
                map.remove(id);
                evicted += 1;
            }
            if map.len() > SESSION_CAP {
                let mut idle: Vec<(u64, String)> = map
                    .iter()
                    .map(|(id, entry)| (lock(entry).meta.last_used_ms, id.clone()))
                    .filter(|(last, _)| now_ms.saturating_sub(*last) > 3_600_000)
                    .collect();
                idle.sort();
                for (_, id) in idle {
                    if map.len() <= SESSION_CAP_TARGET {
                        break;
                    }
                    if let Some(h) = &hook {
                        if let Some(entry) = map.get(&id) {
                            if let Some(row) = lock(entry).meta.pending_rollup(&id, closed_now) {
                                h(row);
                            }
                        }
                    }
                    map.remove(&id);
                    evicted += 1;
                }
            }
        }
        if evicted > 0 {
            if let Some(p) = &self.persister {
                p.delete_expired(now_ms.saturating_sub(SESSION_TTL_MS));
            }
            let mut dirty = lock(&self.dirty);
            dirty.retain(|id| lock(&self.entries).contains_key(id));
        }
        evicted
    }
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::SessionContext;
    use autorouter_core_impl::config::RouterCfg;

    fn ctx_with(session_id: Option<&str>) -> SessionContext {
        let mut ctx = SessionContext::default();
        ctx.session_id = session_id.map(str::to_string);
        ctx.router_key = "auto".to_string();
        ctx.router_cfg = RouterCfg::default();
        ctx
    }

    #[test]
    fn missing_session_header_is_stateless() {
        // U4: headerless requests run on ephemeral state and NEVER insert
        // into the session map (no pin mutation, no cross-chat bleed).
        let store = SessionStore::new();
        let entry = store.entry_for(&ctx_with(None), 1_000);
        {
            let mut guard = entry.lock().unwrap();
            guard.core.tier = Some("COMPLEX".to_string());
            guard.meta.needs_repick = true;
        }
        assert_eq!(store.len(), 0, "ephemeral entry must not be stored");
        assert!(!store.contains("anything"));

        let keyed = store.entry_for(&ctx_with(Some("ses_1")), 1_000);
        {
            let mut guard = keyed.lock().unwrap();
            guard.core.tier = Some("MEDIUM".to_string());
        }
        assert_eq!(store.len(), 1);
        assert!(store.contains("ses_1"));
        // Same key -> same underlying entry (pin persists across requests).
        let again = store.entry_for(&ctx_with(Some("ses_1")), 2_000);
        assert_eq!(again.lock().unwrap().core.tier.as_deref(), Some("MEDIUM"));
    }

    #[test]
    fn cold_load_roundtrip_via_sqlite_persister() {
        let dir = tempfile::tempdir().expect("tempdir");
        let persister = Arc::new(SqliteSessionPersister::new(
            dir.path().join(crate::store::DB_FILE),
        ));
        {
            let store = SessionStore::with_persister(Some(persister.clone()));
            let entry = store.entry_for(&ctx_with(Some("ses_cold")), 1_000);
            let mut guard = entry.lock().unwrap();
            guard.core.tier = Some("COMPLEX".to_string());
            guard.meta.last_prompt_tokens = 1234;
            guard.meta.last_checkpoint_hash = Some("abc".to_string());
            drop(guard);
            assert_eq!(store.flush_dirty(2_000), 1);
        }
        // Fresh store cold-loads from SQLite on first request (§7.11).
        let store2 = SessionStore::with_persister(Some(persister));
        let loaded = store2.entry_for(&ctx_with(Some("ses_cold")), 3_000);
        let guard = loaded.lock().unwrap();
        assert_eq!(guard.core.tier.as_deref(), Some("COMPLEX"));
        assert_eq!(guard.meta.last_prompt_tokens, 1234);
        assert_eq!(guard.meta.last_checkpoint_hash.as_deref(), Some("abc"));
    }

    #[test]
    fn flush_due_after_2s_or_50_dirty() {
        let store = SessionStore::new();
        let mut last_flush = 1_000u64;
        assert!(!store.flush_due(&mut last_flush, 2_999));
        assert!(store.flush_due(&mut last_flush, 3_000));
        assert_eq!(last_flush, 3_000);
        // 50 dirty entries flush immediately regardless of the clock.
        for i in 0..50 {
            let sid = format!("ses_{i}");
            let _ = store.entry_for(&ctx_with(Some(&sid)), 3_000);
            store.mark_dirty(&sid);
        }
        assert!(store.flush_due(&mut last_flush, 3_001));
    }

    #[test]
    fn note_judged_records_hash_in_memory_only() {
        let mut meta = SessionMeta::default();
        assert_eq!(meta.last_judged_ask_hash, None);
        meta.note_judged("abc123");
        assert_eq!(meta.last_judged_ask_hash.as_deref(), Some("abc123"));
        // Empty hash clears the marker (never judges on an empty ask).
        meta.note_judged("");
        assert_eq!(meta.last_judged_ask_hash, None);
    }

    #[test]
    fn pending_rollup_uses_judged_when_objective_unknown() {
        // No test signal, ok end -> objective unknown; a late judge
        // score must fill basis="judged" (high), and a middle score
        // must stay unknown while still stamping judge_score.
        let mut m = SessionMeta::default();
        m.turn_index = 1;
        m.pending_attempts = 1;
        m.pending_last_status = Some("ok".to_string());
        m.pending_last_test_outcome = "none".to_string();
        m.pending_first_model = Some("model-a".to_string());
        m.pending_cost_usd = Some(0.10);
        m.note_pending_judge(95, Some("pass".to_string()));
        let row = m.pending_rollup("ses_j", 100).unwrap();
        assert_eq!(row.clean, Some(1));
        assert_eq!(row.basis, "judged");
        assert_eq!(row.judge_score, Some(95));

        let mut m2 = SessionMeta::default();
        m2.turn_index = 1;
        m2.pending_attempts = 1;
        m2.pending_last_status = Some("ok".to_string());
        m2.pending_last_test_outcome = "none".to_string();
        m2.pending_first_model = Some("model-a".to_string());
        m2.note_pending_judge(50, None);
        let row2 = m2.pending_rollup("ses_j", 100).unwrap();
        assert_eq!(row2.clean, None);
        assert_eq!(row2.basis, "unknown");
        assert_eq!(row2.judge_score, Some(50));

        // Objective always wins over a contradicting judge score.
        let mut m3 = SessionMeta::default();
        m3.turn_index = 1;
        m3.pending_attempts = 1;
        m3.pending_last_status = Some("ok".to_string());
        m3.pending_last_test_outcome = "fail".to_string();
        m3.pending_first_model = Some("model-a".to_string());
        m3.note_pending_judge(95, None);
        let row3 = m3.pending_rollup("ses_j", 100).unwrap();
        assert_eq!(row3.clean, Some(0));
        assert_eq!(row3.basis, "objective");
    }

    #[test]
    fn pending_rollup_stamps_actual_from_list_times_factor() {
        // No explicit actual folded in: close must stamp
        // list_cost x plan-factor instead of leaving actual NULL.
        let mut m = SessionMeta::default();
        m.turn_index = 1;
        m.pending_attempts = 1;
        m.pending_last_status = Some("ok".to_string());
        m.pending_last_test_outcome = "none".to_string();
        m.pending_first_model = Some("model-a".to_string());
        m.pending_cost_usd = Some(0.20);
        m.note_pending_actual_factor(0.10);
        let row = m.pending_rollup("ses_j", 100).unwrap();
        assert_eq!(row.list_cost_usd, Some(0.20));
        assert!((row.actual_cost_usd.unwrap() - 0.02).abs() < 1e-12);
        // Explicit actual always wins over the factor fallback.
        let mut m2 = m.clone();
        m2.pending_actual_cost = Some(0.05);
        let row2 = m2.pending_rollup("ses_j", 100).unwrap();
        assert_eq!(row2.actual_cost_usd, Some(0.05));
    }

    #[test]
    fn advance_turn_stamps_previous_outcome_and_clean_reset() {
        // Not-clean close (objective test fail) feeds the next turn's
        // floor + re-judge; expected-only failures never count; a
        // clean close clears it so a new unrelated ask never inherits.
        let mut meta = SessionMeta::default();
        assert_eq!(meta.previous_turn_clean(), None);
        meta.pending_last_test_outcome = "fail".to_string();
        meta.pending_tool_fail_count = 2;
        meta.advance_turn();
        assert_eq!(meta.previous_turn_clean(), Some(false));
        // Expected (TDD-red) failures alone do not count.
        let mut m2 = SessionMeta::default();
        m2.pending_last_test_outcome = "pass".to_string();
        m2.pending_tool_fail_count = 0;
        m2.pending_tool_fail_expected_count = 3;
        m2.advance_turn();
        assert_eq!(m2.previous_turn_clean(), Some(true), "expected-only failures must not floor");
        // Clean close clears a prior not-clean stamp.
        let mut m3 = SessionMeta::default();
        m3.pending_last_test_outcome = "fail".to_string();
        m3.advance_turn();
        assert_eq!(m3.previous_turn_clean(), Some(false));
        m3.pending_last_test_outcome = "pass".to_string();
        m3.advance_turn();
        assert_eq!(m3.previous_turn_clean(), Some(true));
        // Unknown close (no objective signal) stamps None.
        let mut m4 = SessionMeta::default();
        m4.advance_turn();
        assert_eq!(m4.previous_turn_clean(), None);
    }

    #[test]
    fn advance_turn_resets_pending_accumulators() {
        let mut meta = SessionMeta::default();
        meta.pending_tool_fail_count = 3;
        meta.pending_last_test_outcome = "fail".to_string();
        assert_eq!(meta.advance_turn(), 1);
        assert_eq!(meta.pending_tool_fail_count, 0);
        assert_eq!(meta.pending_last_test_outcome, "none");
        assert_eq!(meta.advance_turn(), 2);
    }

    #[test]
    fn turn_index_and_pending_survive_meta_json_roundtrip() {
        let mut meta = SessionMeta::default();
        meta.turn_index = 7;
        meta.pending_tool_fail_expected_count = 2;
        meta.pending_last_test_outcome = "pass".to_string();
        let json = serde_json::to_string(&meta).unwrap();
        let back: SessionMeta = serde_json::from_str(&json).unwrap();
        assert_eq!(back.turn_index, 7);
        assert_eq!(back.pending_tool_fail_expected_count, 2);
        assert_eq!(back.pending_last_test_outcome, "pass");
    }

    #[test]
    fn judge_before_close_stamps_into_pending_rollup() {
        // Records review C1 through the store: a judge landing
        // BEFORE the boundary close must be stamped into the
        // pending episode (pending_rollup consults it), so the
        // closed row carries judged clean/basis and score.
        let mut m = SessionMeta::default();
        m.turn_index = 1;
        m.pending_attempts = 1;
        m.pending_last_status = Some("ok".to_string());
        m.pending_last_test_outcome = "none".to_string();
        m.pending_first_model = Some("model-a".to_string());
        m.pending_cost_usd = Some(0.10);
        m.note_pending_judge(95, Some("pass".to_string()));
        let row = m.pending_rollup("ses_j", 100).unwrap();
        assert_eq!(row.clean, Some(1));
        assert_eq!(row.basis, "judged");
        assert_eq!(row.judge_score, Some(95));
    }

    #[test]
    fn sweep_evicts_idle_over_24h() {
        let store = SessionStore::new();
        let now = 100_000_000u64;
        let _old = store.entry_for(&ctx_with(Some("ses_old")), now - 25 * 3_600_000);
        let _fresh = store.entry_for(&ctx_with(Some("ses_fresh")), now);
        assert_eq!(store.len(), 2);
        let evicted = store.sweep(now);
        assert_eq!(evicted, 1);
        assert_eq!(store.len(), 1);
        assert!(store.contains("ses_fresh"));
    }

    use crate::store::{DecisionRow, TaskRollupRow};

    fn evict_meta(turn: i64, bad: i64, tried: i64, first: &str) -> SessionMeta {
        let mut m = SessionMeta::default();
        m.turn_index = turn;
        m.pending_tool_fail_count = bad;
        m.pending_tool_fail_expected_count = 0;
        m.pending_last_test_outcome = "fail".to_string();
        m.pending_provider_send_failures = 1;
        m.pending_model_send_failures = bad;
        m.pending_attempts = tried;
        m.pending_cost_usd = Some(0.10);
        m.pending_actual_cost = Some(0.10);
        m.pending_prompt_tokens = 100;
        m.pending_completion_tokens = 10;
        m.pending_escalated = true;
        m.pending_first_provider = Some("prov".to_string());
        m.pending_first_model = Some(first.to_string());
        m.pending_first_variant = Some("high".to_string());
        m.pending_first_tier = Some("MEDIUM".to_string());
        m.pending_first_router = Some("auto".to_string());
        m.pending_is_child = false;
        m.pending_task_type = Some("test".to_string());
        m.pending_last_status = Some("ok".to_string());
        m.pending_last_error_class = None;
        m
    }

    #[test]
    fn close_idle_closes_abandoned_without_evicting() {
        // Records review C2: a timer-driven idle close writes the
        // pending rollup for a session idle past the threshold
        // WITHOUT evicting the entry (its pin must survive), and a
        // second close is a no-op (episode already reset/closed).
        use crate::store::{Store, TaskRollupRow};
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let ss = SessionStore::new();
        let hook_store = store.clone();
        ss.set_close_hook(Some(Arc::new(move |row: TaskRollupRow| {
            let _ = hook_store.record_task_rollup(row);
        })));
        let e = ss.entry_for(&ctx_with(Some("ses_idle")), 1_000);
        {
            let mut g = e.lock().unwrap();
            g.meta = evict_meta(2, 0, 3, "model-i");
            g.meta.last_used_ms = 1_000;
        }
        // Idle 1000ms at now=2000 with a 999ms threshold: closes.
        let closed = ss.close_idle(999, 2_000);
        assert_eq!(closed, 1, "abandoned episode must close");
        assert!(ss.contains("ses_idle"), "idle close must not evict the entry");
        let rows = store.task_rollups_for("ses_idle").unwrap();
        assert_eq!(rows.len(), 1, "exactly one rollup: {rows:?}");
        assert_eq!(rows[0].turn_index, 2);
        // Second pass closes nothing (pending reset by first close).
        assert_eq!(ss.close_idle(999, 3_000), 0);
        assert_eq!(store.task_rollups_for("ses_idle").unwrap().len(), 1);
        store.shutdown().unwrap();
    }

    #[test]
    fn g1a_eviction_closes_pending_turn_before_drop_ttl_and_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let ss = SessionStore::new();
        let now = 100_000_000u64;
        let a = ss.entry_for(&ctx_with(Some("ses_a")), now - 25 * 3_600_000);
        a.lock().unwrap().meta = evict_meta(3, 2, 4, "model-a");
        let hook_store = store.clone();
        ss.set_close_hook(Some(Arc::new(move |row: TaskRollupRow| {
            let _ = hook_store.record_task_rollup(row);
        })));
        let _ = ss.entry_for(&ctx_with(Some("ses_fresh")), now);
        assert_eq!(ss.sweep(now), 1);
        let rows = store.task_rollups_for("ses_a").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].turn_index, 3);
        assert_eq!(rows[0].clean, Some(0));
        assert_eq!(rows[0].basis, "objective");
        assert_eq!(rows[0].closed_ms, now as i64);
        // Cap tail eviction (idle >1h above 10k) also closes first.
        let ss2 = SessionStore::new();
        let hook_store2 = store.clone();
        ss2.set_close_hook(Some(Arc::new(move |row: TaskRollupRow| {
            let _ = hook_store2.record_task_rollup(row);
        })));
        for i in 0..10_001usize {
            let e = ss2.entry_for(&ctx_with(Some(&format!("ses_cap_{i}"))), 0);
            let mut g = e.lock().unwrap();
            g.meta = if i == 0 { evict_meta(7, 0, 2, "model-cap") } else { SessionMeta::default() };
            if i > 0 { g.meta.last_used_ms = 0; }
        }
        let evicted = ss2.sweep(now);
        assert!(evicted >= 2_001, "cap must evict down to target, got {evicted}");
        let cap_rows = store.task_rollups_for("ses_cap_0").unwrap();
        assert_eq!(cap_rows.len(), 1);
        assert_eq!(cap_rows[0].turn_index, 7);
        store.shutdown().unwrap();
    }

    #[test]
    fn g1a_empty_pending_writes_nothing_and_reclose_is_noop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let ss = SessionStore::new();
        let now = 100_000_000u64;
        let a = ss.entry_for(&ctx_with(Some("ses_empty")), now - 25 * 3_600_000);
        a.lock().unwrap().meta = SessionMeta::default();
        let hook_store = store.clone();
        ss.set_close_hook(Some(Arc::new(move |row: TaskRollupRow| {
            let _ = hook_store.record_task_rollup(row);
        })));
        assert_eq!(ss.sweep(now), 1);
        assert!(store.task_rollups_for("ses_empty").unwrap().is_empty());
        let row = TaskRollupRow {
            session_id: "ses_dup".to_string(),
            turn_index: 1,
            provider: Some("prov".to_string()),
            model: Some("m".to_string()),
            ..Default::default()
        };
        store.record_task_rollup(row.clone()).unwrap();
        store.record_task_rollup(row).unwrap();
        assert_eq!(store.task_rollups_for("ses_dup").unwrap().len(), 1);
        store.shutdown().unwrap();
    }

    #[test]
    fn g2_pending_episode_survives_restart_cold_load_without_double_count() {
        let dir = tempfile::tempdir().expect("tempdir");
        let persister = Arc::new(SqliteSessionPersister::new(dir.path().join(crate::store::DB_FILE)));
        {
            let store = SessionStore::with_persister(Some(persister.clone()));
            let e = store.entry_for(&ctx_with(Some("ses_p")), 1_000);
            e.lock().unwrap().meta = evict_meta(5, 1, 3, "model-p");
            assert_eq!(store.flush_dirty(2_000), 1);
        }
        // Production opens the Store first (creates task_rollups + index);
        // the persister alone shares the same file. Persistence must not
        // have closed the turn by itself.
        let store = crate::store::Store::open(dir.path()).unwrap();
        assert!(store.task_rollups_for("ses_p").unwrap().is_empty());
        store.shutdown().unwrap();
        let store2 = SessionStore::with_persister(Some(persister));
        let loaded = store2.entry_for(&ctx_with(Some("ses_p")), 3_000);
        let meta = loaded.lock().unwrap().meta.clone();
        assert_eq!(meta.turn_index, 5);
        assert_eq!(meta.pending_attempts, 3);
        assert_eq!(meta.pending_first_model.as_deref(), Some("model-p"));
        assert_eq!(meta.pending_cost_usd, Some(0.10));
    }
}
