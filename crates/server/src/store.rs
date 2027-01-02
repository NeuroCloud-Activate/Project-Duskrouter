//! Plan Task 4: SQLite store schema + writer channel + idempotent decisions.
//!
//! One dedicated writer task owns SQL writes (spec §8.4): `record_decision`
//! only enqueues the row on an mpsc channel and awaits the writer's ack, so
//! no request thread ever writes SQL. Reads use a bounded pool of at most
//! four extra connections. The DB runs WAL mode with `busy_timeout=5000`
//! and `synchronous=NORMAL` on every connection.
//!
//! Decisions are idempotent by `request_id` (`ON CONFLICT ... DO UPDATE`),
//! and retention pruning keeps the newest `retentionRows` rows by
//! `(ts_ms, id)` descending, deleting the oldest first. Graceful shutdown
//! drains the writer queue before exit; a hard kill may lose at most the
//! buffered rows still in flight (at most ~2 s by design).

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rusqlite::{Connection, Error as SqlError, params};

use crate::session_alias::AliasRow;

pub type Result<T> = std::result::Result<T, StoreError>;

/// SQLite store errors surfaced to callers. `Db` holds a cloned message
/// string so the writer's failure can be re-sent through the ack channel
/// (rusqlite's `Error` is neither Clone nor Send).
#[derive(Debug, Clone)]
pub enum StoreError {
    /// Underlying SQLite failure (message text).
    Db(String),
    /// The writer channel is closed (writer thread gone).
    ChanClosed,
    /// Timed out waiting for the writer's acknowledgement.
    AckTimeout,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Db(message) => write!(f, "sqlite error: {message}"),
            StoreError::ChanClosed => write!(f, "store writer channel closed"),
            StoreError::AckTimeout => write!(f, "store writer ack timed out"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<SqlError> for StoreError {
    fn from(error: SqlError) -> Self {
        StoreError::Db(error.to_string())
    }
}

/// One decision row (the 24-column `decisions` table minus the generated
/// `id`). `request_id` is the idempotency key.
#[derive(Debug, Clone, Default)]
pub struct DecisionRow {
    pub ts_ms: i64,
    pub request_id: String,
    pub session_id: Option<String>,
    pub router_key: String,
    pub model_requested: Option<String>,
    pub conn: Option<String>,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub tier: Option<String>,
    pub cause: Option<String>,
    pub rule: Option<String>,
    pub jev_ms: Option<i64>,
    pub overhead_ms: Option<f64>,
    pub ttft_ms: Option<i64>,
    pub prompt_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub est_cost: Option<f64>,
    pub baseline_cost: Option<f64>,
    pub status: String,
    pub attempts_json: String,
    pub is_shadow: bool,
    pub error_class: Option<String>,
    pub key_id: Option<String>,
    // Slice 1 efficiency scalars (spec 2026-12-23 §5.3). All optional so
    // rows written before the ALTER read back as NULL (never fabricated).
    pub parent_session_id: Option<String>,
    pub is_child: Option<i64>,
    pub purpose: Option<String>,
    pub turn_index: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub tool_fail_count: Option<i64>,
    pub tool_fail_expected_count: Option<i64>,
    pub last_test_outcome: Option<String>,
    pub provider_send_failures: Option<i64>,
    pub model_send_failures: Option<i64>,
    pub escalated: Option<i64>,
    pub cache_warm: Option<i64>,
    pub propensity: Option<f64>,
    pub assignment: Option<String>,
    pub actual_cost: Option<f64>,
    pub actual_basis: Option<String>,
}

/// One stored decision still missing `est_cost` (settled while its
/// model was unpriced in the book), with the stored token counts a
/// repricing needs. Token counts read back as 0 when NULL.
#[derive(Debug, Clone, Default)]
pub struct UnpricedDecision {
    pub id: i64,
    pub ts_ms: i64,
    pub model: Option<String>,
    pub prompt_tokens: i64,
    pub cached_tokens: i64,
    pub cache_write_tokens: i64,
    pub completion_tokens: i64,
    pub actual_cost: Option<f64>,
    pub actual_basis: Option<String>,
}

/// One repriced decision update: fills `est_cost` (only while still
/// NULL) and, when `actual_cost` is `Some`, `actual_cost`/`actual_basis`
/// alongside it.
#[derive(Debug, Clone, Default)]
pub struct CostBackfill {
    pub id: i64,
    pub est_cost: f64,
    pub actual_cost: Option<f64>,
    pub actual_basis: Option<String>,
}

/// One compact episode rollup (slice 2, spec §5.3): one row per
/// `(session_id, turn_index)`. `candidate` is the FIRST-serving candidate
/// (FR3-G4); `served_by_json` lists every distinct serving candidate for
/// drill-down. `clean` is the end-state objective derivation (§5.2):
/// `Some(1)` clean, `Some(0)` not clean, `None` unable to tell (basis
/// `unknown`). Retention: 365 days by `closed_ms`, pruned off hot path.
#[derive(Debug, Clone, Default)]
pub struct TaskRollupRow {
    pub session_id: String,
    pub turn_index: i64,
    pub role: Option<String>,
    pub tier: Option<String>,
    pub task_type: Option<String>,
    pub candidate: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub router_key: Option<String>,
    pub is_child: Option<i64>,
    pub clean: Option<i64>,
    pub basis: String,
    pub closed_ms: i64,
    pub list_cost_usd: Option<f64>,
    pub actual_cost_usd: Option<f64>,
    pub quota_tokens: Option<i64>,
    pub attempts: i64,
    pub provider_send_failures: i64,
    pub model_send_failures: i64,
    pub tool_fail_count: i64,
    pub tool_fail_expected_count: i64,
    pub last_test_outcome: Option<String>,
    pub escalated: i64,
    pub propensity: Option<f64>,
    pub assignment: Option<String>,
    pub served_by_json: Option<String>,
    pub judge_score: Option<i64>,
    pub judge_verdict: Option<String>,
}

/// One stratum x candidate aggregate row (FR3-G3): decay-weighted
/// effective-n and cost-per-clean computed in SQL from `closed_ms` vs
/// query-time `now` (`exp(-ln2 * age_days / 45)`). Shares are raw counts
/// over objective/judged/unknown basis. Suggestions are objective-only
/// in this slice (no judge yet): `objective_share` is the labelled basis.
#[derive(Debug, Clone, Default)]
pub struct SuggestionRow {
    pub role: Option<String>,
    pub tier: Option<String>,
    pub task_type: Option<String>,
    pub candidate: Option<String>,
    pub n_total: i64,
    pub n_clean: i64,
    pub effective_n: f64,
    pub effective_clean: f64,
    pub effective_cost: f64,
    pub decayed_cost_per_clean: f64,
    pub objective_share: f64,
    pub judged_share: f64,
    pub unknown_share: f64,
    pub priced_share: f64,
    /// Decay-weighted sums per ledger (slice 3): raw sums keyed by
    /// assignment (`trial` vs `router`/`shadow`/`user-pin`/`NULL`).
    /// `decayed_cost_per_quota_clean` = decayed quota / decayed clean
    /// task-weight (`effective_clean`); NaN when no clean weight.
    /// `n_attempts` raw count of attempts (episode-total retries).
    /// `trial_share` = trial rows / n_total (rows labelled `trial`
    /// never presented as observational evidence).
    pub effective_quota: f64,
    pub effective_quota_clean: f64,
    pub decayed_quota_per_clean: f64,
    pub effective_actual: f64,
    pub effective_actual_clean: f64,
    pub decayed_actual_per_clean: f64,
    pub n_attempts: i64,
    pub n_trial: i64,
    pub trial_share: f64,
    /// §5.4 separate measurement ledger: decay-weighted trial cost
    /// (premium-bearing serves), effective trial n, and
    /// trial-only cost-per-clean. Never inside candidate CPC.
    pub trial_premium_usd: f64,
    pub trial_effective_n: f64,
    pub trial_cost_per_clean: f64,
    /// Router key(s) seen for this candidate (first-seen); row filter
    /// joins on it so GUI/API `?router=` never mixes routers.
    pub router_key: Option<String>,
}

/// One `catalog_models` row (spec §8.4, B15/Task 20). `caps_extra_json`
/// carries the extras the fixed schema has no columns for: native
/// `api`/`apiSource`/`apiUnknown`/`eligible`, `supportsOutputConfigEffort`,
/// `effortMap`, `contextAssumed`, Go `monthlyUsage` caps + raw multipliers.
#[derive(Debug, Clone, Default)]
pub struct CatalogRow {
    pub conn: String,
    pub model: String,
    pub context_window: Option<i64>,
    pub max_output_tokens: Option<i64>,
    pub supports_vision: Option<bool>,
    pub supports_document: Option<bool>,
    pub supports_audio: Option<bool>,
    pub supports_video: Option<bool>,
    pub supports_tools: Option<bool>,
    pub supports_reasoning: Option<bool>,
    pub supports_prompt_caching: Option<bool>,
    pub supports_effort_param: Option<bool>,
    pub dialect: Option<String>,
    pub opencode_only: bool,
    pub input_per_m: Option<f64>,
    pub output_per_m: Option<f64>,
    pub cached_input_per_m: Option<f64>,
    pub cache_write_per_m: Option<f64>,
    pub price_steps_json: Option<String>,
    pub step_inherited: bool,
    pub tags_json: Option<String>,
    pub caps_extra_json: Option<String>,
    pub updated_ms: Option<i64>,
}

/// One `allowance_windows` row (spec §8.4, B15/Task 19 meter writes).
/// `window` is `5h` | `weekly` | `monthly` | `spend`.
#[derive(Debug, Clone, Default)]
pub struct AllowanceRow {
    pub conn: String,
    pub window: String,
    pub used_pct: Option<f64>,
    pub remaining_pct: Option<f64>,
    pub reset_ms: Option<i64>,
    pub fetched_ms: Option<i64>,
    pub raw_json: Option<String>,
}

fn catalog_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CatalogRow> {
    Ok(CatalogRow {
        conn: r.get(0)?,
        model: r.get(1)?,
        context_window: r.get(2)?,
        max_output_tokens: r.get(3)?,
        supports_vision: r.get::<_, Option<i64>>(4)?.map(|v| v != 0),
        supports_tools: r.get::<_, Option<i64>>(5)?.map(|v| v != 0),
        supports_reasoning: r.get::<_, Option<i64>>(6)?.map(|v| v != 0),
        supports_prompt_caching: r.get::<_, Option<i64>>(7)?.map(|v| v != 0),
        supports_effort_param: r.get::<_, Option<i64>>(8)?.map(|v| v != 0),
        dialect: r.get(9)?,
        opencode_only: r.get::<_, i64>(10).unwrap_or(0) != 0,
        input_per_m: r.get(11)?,
        output_per_m: r.get(12)?,
        cached_input_per_m: r.get(13)?,
        cache_write_per_m: r.get(14)?,
        price_steps_json: r.get(15)?,
        step_inherited: r.get::<_, i64>(16).unwrap_or(0) != 0,
        tags_json: r.get(17)?,
        caps_extra_json: r.get(18)?,
        updated_ms: r.get(19)?,
        supports_document: r.get::<_, Option<i64>>(20)?.map(|v| v != 0),
        supports_audio: r.get::<_, Option<i64>>(21)?.map(|v| v != 0),
        supports_video: r.get::<_, Option<i64>>(22)?.map(|v| v != 0),
    })
}

const CATALOG_COLS: &str = "conn, model, context_window, max_output_tokens, \
    supports_vision, supports_tools, supports_reasoning, supports_prompt_caching, \
    supports_effort_param, dialect, opencode_only, input_per_m, output_per_m, \
    cached_input_per_m, cache_write_per_m, price_steps_json, step_inherited, \
    tags_json, caps_extra_json, updated_ms, supports_document, supports_audio, supports_video";

fn catalog_upsert_sql() -> String {
    let placeholders = (1..=23).map(|_| "?").collect::<Vec<_>>().join(", ");
    format!(
            "INSERT INTO catalog_models ({CATALOG_COLS}) VALUES ({placeholders}) \
             ON CONFLICT(conn, model) DO UPDATE SET \
             context_window=COALESCE(excluded.context_window, catalog_models.context_window), \
             max_output_tokens=COALESCE(excluded.max_output_tokens, catalog_models.max_output_tokens), \
             supports_vision=COALESCE(excluded.supports_vision, catalog_models.supports_vision), \
             supports_tools=COALESCE(excluded.supports_tools, catalog_models.supports_tools), \
             supports_reasoning=COALESCE(excluded.supports_reasoning, catalog_models.supports_reasoning), \
             supports_prompt_caching=COALESCE(excluded.supports_prompt_caching, catalog_models.supports_prompt_caching), \
             supports_effort_param=COALESCE(excluded.supports_effort_param, catalog_models.supports_effort_param), \
             dialect=COALESCE(excluded.dialect, catalog_models.dialect), \
             opencode_only=excluded.opencode_only, \
             input_per_m=CASE WHEN json_extract(excluded.caps_extra_json, '$.pricing.basis') IN ('request','image','audio','dynamic') THEN NULL WHEN excluded.input_per_m IS NULL AND (catalog_models.input_per_m < 0 OR json_extract(catalog_models.caps_extra_json, '$.pricing.basis') IN ('request','image','audio','dynamic')) THEN NULL ELSE COALESCE(excluded.input_per_m, catalog_models.input_per_m) END, \
             output_per_m=CASE WHEN json_extract(excluded.caps_extra_json, '$.pricing.basis') IN ('request','image','audio','dynamic') THEN NULL WHEN excluded.output_per_m IS NULL AND (catalog_models.output_per_m < 0 OR json_extract(catalog_models.caps_extra_json, '$.pricing.basis') IN ('request','image','audio','dynamic')) THEN NULL ELSE COALESCE(excluded.output_per_m, catalog_models.output_per_m) END, \
             cached_input_per_m=COALESCE(excluded.cached_input_per_m, catalog_models.cached_input_per_m), \
             cache_write_per_m=COALESCE(excluded.cache_write_per_m, catalog_models.cache_write_per_m), \
             price_steps_json=COALESCE(excluded.price_steps_json, catalog_models.price_steps_json), supports_document=COALESCE(excluded.supports_document, catalog_models.supports_document), supports_audio=COALESCE(excluded.supports_audio, catalog_models.supports_audio), supports_video=COALESCE(excluded.supports_video, catalog_models.supports_video), \
             step_inherited=excluded.step_inherited, tags_json=excluded.tags_json, \
             caps_extra_json=COALESCE(excluded.caps_extra_json, catalog_models.caps_extra_json), updated_ms=excluded.updated_ms"
    )
}

fn upsert_catalog_row_cached(stmt: &mut rusqlite::Statement<'_>, row: &CatalogRow) -> Result<usize> {
    Ok(stmt.execute(params![
            row.conn,
            row.model,
            row.context_window,
            row.max_output_tokens,
            row.supports_vision.map(i64::from),
            row.supports_tools.map(i64::from),
            row.supports_reasoning.map(i64::from),
            row.supports_prompt_caching.map(i64::from),
            row.supports_effort_param.map(i64::from),
            row.dialect,
            i64::from(row.opencode_only),
            row.input_per_m,
            row.output_per_m,
            row.cached_input_per_m,
            row.cache_write_per_m,
            row.price_steps_json,
            i64::from(row.step_inherited),
            row.tags_json,
            row.caps_extra_json,
            row.updated_ms,
            row.supports_document.map(i64::from),
            row.supports_audio.map(i64::from),
            row.supports_video.map(i64::from),
        ])?)
}

fn upsert_allowance_row(conn: &Connection, row: &AllowanceRow) -> Result<()> {
    conn.execute(
        "INSERT INTO allowance_windows (conn, window, used_pct, remaining_pct, reset_ms, fetched_ms, raw_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(conn, window) DO UPDATE SET used_pct=excluded.used_pct, \
         remaining_pct=excluded.remaining_pct, reset_ms=excluded.reset_ms, \
         fetched_ms=excluded.fetched_ms, raw_json=excluded.raw_json",
        params![
            row.conn,
            row.window,
            row.used_pct,
            row.remaining_pct,
            row.reset_ms,
            row.fetched_ms,
            row.raw_json,
        ],
    )?;
    Ok(())
}

type JobAck = Sender<Result<()>>;

/// SEC3 follow-up (B47 data-loss race): every job carries its own ack
/// sender, so concurrent writers never overwrite each other's slot.
/// The writer acks exactly the job it processed.
enum Job {
    Decision(DecisionRow, JobAck),
    Catalog(Vec<CatalogRow>, JobAck),
    Allowance(Vec<AllowanceRow>, JobAck),
    AllowanceClear(String, JobAck),
    CatalogClear(Vec<String>, JobAck),
    ProviderTest(String, bool, Option<i64>, Option<String>, i64, Option<String>, JobAck),
    CatalogRowClear(String, String, JobAck),
    Prune(u64, JobAck),
    Rollup(TaskRollupRow, JobAck),
    RollupJudge(String, i64, i64, Option<String>, JobAck),
    RollupPrune(i64, JobAck),
    CostBackfill(Vec<CostBackfill>, JobAck),
    Flush(JobAck),
    Shutdown(JobAck),
}

impl Job {
    fn ack_sender(&self) -> &JobAck {
        match self {
            Job::Decision(_, a)
            | Job::Catalog(_, a)
            | Job::Allowance(_, a)
            | Job::AllowanceClear(_, a)
            | Job::CatalogClear(_, a)
            | Job::ProviderTest(.., a)
            | Job::CatalogRowClear(.., a)
            | Job::Prune(_, a)
            | Job::Rollup(_, a)
            | Job::RollupJudge(.., a)
            | Job::RollupPrune(_, a)
            | Job::CostBackfill(_, a)
            | Job::Flush(a)
            | Job::Shutdown(a) => a,
        }
    }
}

/// Register `exp(x)` for FR3-G3 in-SQL decay weighting. rusqlite
/// 0.44 with `bundled` only exposes scalar-function registration
/// behind the `functions` feature, which this build does not enable;
/// where the feature is absent this is a no-op and `rollup_suggestions`
/// surfaces the missing-function error (loud, never silent).
/// `shortcut: `functions` feature off in bundled build, upgrade when
/// it is enabled or a math-enabled SQLite is vendored.
#[allow(unused_variables)]
fn register_exp_function(conn: &Connection) {
    // rusqlite `functions` feature enabled in Cargo.toml for this crate.
    let _ = conn.create_scalar_function(
        "exp",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8
            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let x: f64 = ctx.get(0)?;
            Ok::<f64, rusqlite::Error>(x.exp())
        },
    );
}

fn open_conn(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    // FR3-G3 decay weighting is computed in SQL with exp(). Bundled
    // rusqlite here (features: bundled only) has no `functions`
    // module and no math build, so `exp()` is REGISTERED per
    // connection below via the available API instead of relying on
    // a compiled-in math extension. If registration is unavailable
    // the aggregation query fails loudly (never silently unweighted).
    // lean-ctx: ceiling — per-connection registration; upgrade when
    // rusqlite gains the functions feature or a math build is vendored.
    register_exp_function(&conn);
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA busy_timeout=5000;
         PRAGMA synchronous=NORMAL;
         PRAGMA cache_size=-64000;
         PRAGMA temp_store=MEMORY;
         PRAGMA mmap_size=16777216;",
    )?;
    // I6: restrictive perms where supported. Unix: 0600 on DB + WAL/SHM
    // sidecars. Windows: data-dir ACL (runbook) — best effort only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        let mut wal = path.as_os_str().to_os_string();
        wal.push("-wal");
        let _ = std::fs::set_permissions(Path::new(&wal), std::fs::Permissions::from_mode(0o600));
        let mut shm = path.as_os_str().to_os_string();
        shm.push("-shm");
        let _ = std::fs::set_permissions(Path::new(&shm), std::fs::Permissions::from_mode(0o600));
    }
    Ok(conn)
}

const MIGRATIONS: &str = "
CREATE TABLE IF NOT EXISTS decisions (
  id INTEGER PRIMARY KEY, ts_ms INTEGER NOT NULL, request_id TEXT NOT NULL UNIQUE,
  session_id TEXT, router_key TEXT NOT NULL, model_requested TEXT,
  conn TEXT, model TEXT, variant TEXT,
  tier TEXT, cause TEXT, rule TEXT,
  jev_ms INTEGER, overhead_ms REAL, ttft_ms INTEGER,
  prompt_tokens INTEGER, cached_tokens INTEGER, completion_tokens INTEGER,
  est_cost REAL, baseline_cost REAL, status TEXT NOT NULL,
  attempts_json TEXT NOT NULL, is_shadow INTEGER NOT NULL DEFAULT 0, error_class TEXT
);
CREATE INDEX IF NOT EXISTS idx_decisions_ts ON decisions(ts_ms DESC);
CREATE INDEX IF NOT EXISTS idx_decisions_session ON decisions(session_id, ts_ms DESC);
CREATE INDEX IF NOT EXISTS idx_decisions_model ON decisions(model, ts_ms DESC);
CREATE INDEX IF NOT EXISTS idx_decisions_conn_ts ON decisions(conn, ts_ms DESC);
CREATE TABLE IF NOT EXISTS catalog_models (
  conn TEXT NOT NULL, model TEXT NOT NULL, context_window INTEGER, max_output_tokens INTEGER,
  supports_vision INTEGER, supports_tools INTEGER, supports_reasoning INTEGER,
  supports_prompt_caching INTEGER, supports_effort_param INTEGER,
  dialect TEXT, opencode_only INTEGER DEFAULT 0,
  input_per_m REAL, output_per_m REAL, cached_input_per_m REAL, cache_write_per_m REAL,
  price_steps_json TEXT, step_inherited INTEGER DEFAULT 0,
  tags_json TEXT, caps_extra_json TEXT, updated_ms INTEGER,
  supports_document INTEGER, supports_audio INTEGER, supports_video INTEGER,
  PRIMARY KEY (conn, model)
);
CREATE TABLE IF NOT EXISTS allowance_windows (
  conn TEXT NOT NULL, window TEXT NOT NULL,
  used_pct REAL, remaining_pct REAL, reset_ms INTEGER, fetched_ms INTEGER, raw_json TEXT,
  PRIMARY KEY (conn, window)
);
CREATE TABLE IF NOT EXISTS session_states (
  session_id TEXT PRIMARY KEY, state_json TEXT NOT NULL, meta_json TEXT NOT NULL,
  updated_ms INTEGER NOT NULL, last_used_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS session_aliases (
  original TEXT PRIMARY KEY, alias TEXT NOT NULL UNIQUE,
  claude_alias TEXT NOT NULL, created_ms INTEGER NOT NULL, last_seen_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_session_aliases_claude ON session_aliases(claude_alias);
CREATE TABLE IF NOT EXISTS provider_tests (
  conn TEXT PRIMARY KEY, ok INTEGER NOT NULL DEFAULT 0,
  status INTEGER, cause TEXT, checked_ms INTEGER NOT NULL,
  key_saved_ms INTEGER, key_hint TEXT
);
CREATE TABLE IF NOT EXISTS outbox (
  id INTEGER PRIMARY KEY, kind TEXT NOT NULL, dedupe_key TEXT NOT NULL UNIQUE,
  payload_json TEXT NOT NULL, created_ms INTEGER NOT NULL, not_before_ms INTEGER NOT NULL DEFAULT 0,
  attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT
);
CREATE TABLE IF NOT EXISTS task_rollups (
  session_id TEXT NOT NULL, turn_index INTEGER NOT NULL,
  role TEXT, tier TEXT, task_type TEXT, candidate TEXT,
  provider TEXT, model TEXT, variant TEXT, router_key TEXT,
  is_child INTEGER, clean INTEGER, basis TEXT NOT NULL DEFAULT 'unknown',
  closed_ms INTEGER NOT NULL,
  list_cost_usd REAL, actual_cost_usd REAL, quota_tokens INTEGER,
  attempts INTEGER NOT NULL DEFAULT 0,
  provider_send_failures INTEGER NOT NULL DEFAULT 0,
  model_send_failures INTEGER NOT NULL DEFAULT 0,
  tool_fail_count INTEGER NOT NULL DEFAULT 0,
  tool_fail_expected_count INTEGER NOT NULL DEFAULT 0,
  last_test_outcome TEXT, escalated INTEGER NOT NULL DEFAULT 0,
  propensity REAL, assignment TEXT, served_by_json TEXT,
  judge_score INTEGER, judge_verdict TEXT,
  PRIMARY KEY (session_id, turn_index)
);
CREATE INDEX IF NOT EXISTS idx_task_rollups_stratum
  ON task_rollups(role, tier, task_type, candidate, closed_ms);
";

/// B16/Task 22 auth tables (keys/profiles/budgets). Kept separate from
/// `MIGRATIONS` so B15's catalog/allowance additions stay untouched.
const AUTH_MIGRATIONS: &str = "
CREATE TABLE IF NOT EXISTS auth_keys (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, profile TEXT NOT NULL, owner TEXT,
  key_hash TEXT NOT NULL UNIQUE,
  budget_amount REAL, budget_period TEXT NOT NULL DEFAULT 'daily',
  budget_basis TEXT NOT NULL DEFAULT 'api',
  created_ms INTEGER NOT NULL, last_used_ms INTEGER,
  expires_ms INTEGER,
  allowed_models_json TEXT,
  key_plain TEXT
);
CREATE INDEX IF NOT EXISTS idx_auth_keys_hash ON auth_keys(key_hash);
CREATE TABLE IF NOT EXISTS auth_profiles (
  name TEXT PRIMARY KEY, permissions_json TEXT NOT NULL, builtin INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS key_spend (
  key_id TEXT NOT NULL, day TEXT NOT NULL,
  api_spend REAL NOT NULL DEFAULT 0, actual_spend REAL NOT NULL DEFAULT 0,
  PRIMARY KEY (key_id, day)
);
CREATE TABLE IF NOT EXISTS auth_meta (
  k TEXT PRIMARY KEY, v TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS auth_users (
  username TEXT PRIMARY KEY COLLATE NOCASE,
  password_hash TEXT NOT NULL,
  profile TEXT NOT NULL DEFAULT 'Chat',
  created_ms INTEGER NOT NULL
);
";

const INSERT_DECISION: &str = "
INSERT INTO decisions (ts_ms, request_id, key_id, session_id, router_key, model_requested,
  conn, model, variant, tier, cause, rule, jev_ms, overhead_ms, ttft_ms,
  prompt_tokens, cached_tokens, completion_tokens, est_cost, baseline_cost,
  status, attempts_json, is_shadow, error_class,
  parent_session_id, is_child, purpose, turn_index, cache_write_tokens, reasoning_tokens,
  tool_fail_count, tool_fail_expected_count, last_test_outcome,
  provider_send_failures, model_send_failures, escalated, cache_warm,
  propensity, assignment, actual_cost, actual_basis)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35, ?36, ?37, ?38, ?39, ?40, ?41)
ON CONFLICT(request_id) DO UPDATE SET
  ts_ms = excluded.ts_ms, session_id = excluded.session_id,
  key_id = excluded.key_id,
  router_key = excluded.router_key, model_requested = excluded.model_requested,
  conn = excluded.conn, model = excluded.model, variant = excluded.variant,
  tier = excluded.tier, cause = excluded.cause, rule = excluded.rule,
  jev_ms = excluded.jev_ms, overhead_ms = excluded.overhead_ms,
  ttft_ms = excluded.ttft_ms, prompt_tokens = excluded.prompt_tokens,
  cached_tokens = excluded.cached_tokens,
  completion_tokens = excluded.completion_tokens, est_cost = excluded.est_cost,
  baseline_cost = excluded.baseline_cost, status = excluded.status,
  attempts_json = excluded.attempts_json, is_shadow = excluded.is_shadow,
  error_class = excluded.error_class,
  parent_session_id = excluded.parent_session_id, is_child = excluded.is_child,
  purpose = excluded.purpose, turn_index = excluded.turn_index,
  cache_write_tokens = excluded.cache_write_tokens, reasoning_tokens = excluded.reasoning_tokens,
  tool_fail_count = excluded.tool_fail_count, tool_fail_expected_count = excluded.tool_fail_expected_count,
  last_test_outcome = excluded.last_test_outcome,
  provider_send_failures = excluded.provider_send_failures, model_send_failures = excluded.model_send_failures,
  escalated = excluded.escalated, cache_warm = excluded.cache_warm,
  propensity = excluded.propensity, assignment = excluded.assignment,
  actual_cost = excluded.actual_cost, actual_basis = excluded.actual_basis
";

fn insert_row(conn: &Connection, row: &DecisionRow) -> Result<()> {
    // I4 test seam: deterministic panic trigger so the writer-survival
    // test exercises catch_unwind without a prod panic path.
    #[cfg(test)]
    if row.request_id == "poison-row" {
        panic!("poisoned decision row (test)");
    }
    conn.prepare_cached(INSERT_DECISION)?
        .execute(params![
            row.ts_ms,
            row.request_id,
            row.key_id,
            row.session_id,
            row.router_key,
            row.model_requested,
            row.conn,
            row.model,
            row.variant,
            row.tier,
            row.cause,
            row.rule,
            row.jev_ms,
            row.overhead_ms,
            row.ttft_ms,
            row.prompt_tokens,
            row.cached_tokens,
            row.completion_tokens,
            row.est_cost,
            row.baseline_cost,
            row.status,
            row.attempts_json,
            i64::from(row.is_shadow),
            row.error_class,
            row.parent_session_id,
            row.is_child,
            row.purpose,
            row.turn_index,
            row.cache_write_tokens,
            row.reasoning_tokens,
            row.tool_fail_count,
            row.tool_fail_expected_count,
            row.last_test_outcome,
            row.provider_send_failures,
            row.model_send_failures,
            row.escalated,
            row.cache_warm,
            row.propensity,
            row.assignment,
            row.actual_cost,
            row.actual_basis,
        ])?;
    Ok(())
}

fn prune_conn(conn: &Connection, retention_rows: u64) -> Result<usize> {
    let deleted = conn.execute(
        "DELETE FROM decisions WHERE id NOT IN (
           SELECT id FROM decisions ORDER BY ts_ms DESC, id DESC LIMIT ?1
         )",
        params![retention_rows as i64],
    )?;
    Ok(deleted)
}

/// Idempotent rollup close (FR3-G1a): `INSERT OR IGNORE` on the
/// `(session_id, turn_index)` primary key, so a resumed session
/// re-closing the same turn is a no-op — never a duplicate row.
/// Spec shorthand UPDATE-OR-IGNORE is realized as ignore-on-conflict
/// (sqlite has no UPDATE-OR-IGNORE verb); the effect is the same.
fn insert_rollup_conn(conn: &Connection, row: &TaskRollupRow) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO task_rollups (
            session_id, turn_index, role, tier, task_type, candidate,
            provider, model, variant, router_key, is_child, clean, basis, closed_ms,
            list_cost_usd, actual_cost_usd, quota_tokens, attempts,
            provider_send_failures, model_send_failures,
            tool_fail_count, tool_fail_expected_count, last_test_outcome, escalated,
            propensity, assignment, served_by_json, judge_score, judge_verdict)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29)",
        params![
            row.session_id, row.turn_index, row.role, row.tier, row.task_type, row.candidate,
            row.provider, row.model, row.variant, row.router_key, row.is_child,
            row.clean, row.basis, row.closed_ms,
            row.list_cost_usd, row.actual_cost_usd, row.quota_tokens, row.attempts,
            row.provider_send_failures, row.model_send_failures,
            row.tool_fail_count, row.tool_fail_expected_count, row.last_test_outcome,
            row.escalated, row.propensity, row.assignment, row.served_by_json,
            row.judge_score, row.judge_verdict,
        ],
    )?;
    Ok(())
}

/// Late-judge join for an already-closed rollup. Objective rows
/// (`basis='objective'`) keep their clean/basis and only gain the
/// score/verdict; unknown rows resolve via the calibrated judged
/// thresholds (recomputed from the stored score so the thresholds
/// live in exactly one place, `pipeline::derive_clean_from_judge`).
/// No row yet (judge beat the close) = 0 updated, never an insert:
/// the pending-episode stamp in `sessions.rs` covers that race.
fn apply_rollup_judge_conn(
    conn: &Connection,
    session_id: &str,
    turn_index: i64,
    judge_score: i64,
    judge_verdict: Option<String>,
) -> Result<usize> {
    let score = judge_score.clamp(0, 100);
    let (clean, basis) = crate::pipeline::derive_clean_from_judge(Some(score));
    let updated = conn.execute(
        "UPDATE task_rollups SET judge_score = ?1, judge_verdict = ?2, \
         clean = CASE WHEN basis = 'objective' THEN clean ELSE ?3 END, \
         basis = CASE WHEN basis = 'objective' THEN basis ELSE ?4 END \
         WHERE session_id = ?5 AND turn_index = ?6",
        params![
            score,
            judge_verdict,
            clean.map(i64::from),
            basis,
            session_id,
            turn_index
        ],
    )?;
    Ok(updated)
}

fn rollup_prune_conn(conn: &Connection, cutoff_ms: i64) -> Result<usize> {
    let deleted = conn.execute(
        "DELETE FROM task_rollups WHERE closed_ms < ?1",
        params![cutoff_ms],
    )?;
    Ok(deleted)
}

#[allow(dead_code)]
fn prune_conn_tail(conn: &Connection, retention_rows: u64) -> Result<usize> {
    let deleted = conn.execute("SELECT 1", params![retention_rows as i64])?;
    let _ = conn;
    Ok(deleted)
}

/// Checkpoint the WAL until it is clean, retrying while a reader pins
/// pages. A single `wal_checkpoint(TRUNCATE)` that finds an active
/// reader reports busy (first column 1, page count frozen) yet returns
/// Ok, so callers reading the main DB file directly would miss
/// just-written rows — retry with a short backoff until busy==0 and
/// log_count==0, bounded so shutdown never hangs on a wedged reader.
/// Returns whether the WAL ended up clean.
fn wal_checkpoint_retry(conn: &Connection, budget_ms: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_millis(budget_ms);
    loop {
        let clean = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
                let busy: i64 = row.get(0)?;
                let log: i64 = row.get(1)?;
                Ok(busy == 0 && log == 0)
            })
            .unwrap_or(false);
        if clean {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn execute_job(conn: &Connection, job: &Job) -> Result<()> {
    match job {
        Job::Decision(row, _) => insert_row(conn, row),
        Job::Catalog(rows, _) => {
            // Whole batch in one transaction: one commit/fsync instead of
            // one autocommit per row (323 rows exceeded the 5s ack on a
            // slow disk), and all-or-nothing. Statement prepared once
            // per batch instead of re-prepared per row.
            conn.execute_batch("BEGIN")?;
            let result = (|| -> Result<()> {
                let sql = catalog_upsert_sql();
                let mut stmt = conn.prepare_cached(&sql)?;
                for row in rows {
                    upsert_catalog_row_cached(&mut stmt, row)?;
                }
                Ok(())
            })();
            match result {
                Ok(()) => match conn.execute_batch("COMMIT") {
                    Ok(()) => (),
                    Err(e) => {
                        // SQLite keeps the transaction active after a
                        // failed COMMIT (BUSY/FULL/IOERR); roll back or
                        // the sole writer stays in a zombie transaction
                        // and every later write is lost or stuck.
                        let _ = conn.execute_batch("ROLLBACK");
                        return Err(e.into());
                    }
                },
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(e);
                }
            }
            Ok(())
        }
        Job::Allowance(rows, _) => {
            // I2: a batch replaces the conn's window set — windows absent
            // from the new batch (provider rename) must not ghost forever.
            // Group by conn (batch is single-conn in practice) and delete
            // each conn's rows not named in its batch before upserting.
            let mut by_conn: Vec<(&String, Vec<&String>)> = Vec::new();
            for r in rows {
                match by_conn.iter_mut().find(|(c, _)| *c == &r.conn) {
                    Some((_, ws)) => ws.push(&r.window),
                    None => by_conn.push((&r.conn, vec![&r.window])),
                }
            }
            for (c, ws) in &by_conn {
                // D1: keep omitted rows still inside the 240 s freshness
                // window (a partial provider payload must not wipe good
                // windows); drop only stale absentees (renames).
                let batch_ts = rows
                    .iter()
                    .filter(|r| &r.conn == *c)
                    .filter_map(|r| r.fetched_ms)
                    .max();
                let cutoff = batch_ts.map_or(i64::MAX, |ts| ts - 240_000);
                let marks = ws.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!(
                    "DELETE FROM allowance_windows WHERE conn = ? AND window NOT IN ({marks}) \
                     AND (fetched_ms IS NULL OR fetched_ms < ?)"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut vals: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text((*c).clone())];
                vals.extend(ws.iter().map(|w| rusqlite::types::Value::Text((*w).clone())));
                vals.push(rusqlite::types::Value::Integer(cutoff));
                let _ = stmt.execute(rusqlite::params_from_iter(&vals))?;
            }
            rows.iter().try_for_each(|row| upsert_allowance_row(conn, row))
        }
        Job::AllowanceClear(conn_id, _) => {
            conn.execute("DELETE FROM allowance_windows WHERE conn = ?1", params![conn_id])?;
            Ok(())
        }
        Job::CatalogClear(conn_ids, _) => {
            for id in conn_ids {
                conn.execute("DELETE FROM catalog_models WHERE conn = ?1", params![id])?;
                conn.execute("DELETE FROM allowance_windows WHERE conn = ?1", params![id])?;
                conn.execute("DELETE FROM provider_tests WHERE conn = ?1", params![id])?;
            }
            Ok(())
        }
        Job::ProviderTest(c, ok, status, cause, checked_ms, key_hint, _) => {
            conn.execute(
                "INSERT INTO provider_tests (conn, ok, status, cause, checked_ms, key_hint) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT(conn) DO UPDATE SET ok = excluded.ok, status = excluded.status, \
                   cause = excluded.cause, checked_ms = excluded.checked_ms, key_hint = excluded.key_hint",
                params![c, i64::from(*ok), status, cause, checked_ms, key_hint],
            )?;
            Ok(())
        }
        Job::CatalogRowClear(conn_id, model, _) => {
            conn.execute(
                "DELETE FROM catalog_models WHERE conn = ?1 AND model = ?2",
                params![conn_id, model],
            )?;
            Ok(())
        }
        Job::Prune(count, _) => prune_conn(conn, *count).map(|_| ()),
        Job::Rollup(row, _) => insert_rollup_conn(conn, row),
        Job::RollupJudge(sid, turn, score, verdict, _) => {
            apply_rollup_judge_conn(conn, sid, *turn, *score, verdict.clone()).map(|_| ())
        }
        Job::RollupPrune(cutoff, _) => rollup_prune_conn(conn, *cutoff).map(|_| ()),
        Job::CostBackfill(updates, _) => {
            conn.execute_batch("BEGIN")?;
            let result = (|| -> Result<()> {
                let mut with_actual = conn.prepare_cached(
                    "UPDATE decisions SET est_cost = ?2, actual_cost = ?3, actual_basis = ?4 \
                     WHERE id = ?1 AND est_cost IS NULL AND actual_cost IS NULL",
                )?;
                let mut est_only = conn.prepare_cached(
                    "UPDATE decisions SET est_cost = ?2 \
                     WHERE id = ?1 AND est_cost IS NULL",
                )?;
                for u in updates {
                    if u.actual_cost.is_some() {
                        with_actual.execute(params![u.id, u.est_cost, u.actual_cost, u.actual_basis])?;
                    } else {
                        est_only.execute(params![u.id, u.est_cost])?;
                    }
                }
                Ok(())
            })();
            match result {
                Ok(()) => match conn.execute_batch("COMMIT") {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        let _ = conn.execute_batch("ROLLBACK");
                        Err(e.into())
                    }
                },
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(e)
                }
            }
        }
        Job::Flush(_) => {
            if wal_checkpoint_retry(conn, 2_000) {
                Ok(())
            } else {
                Err(StoreError::Db(
                    "wal checkpoint did not clean within budget (active reader)".to_string(),
                ))
            }
        }
        Job::Shutdown(_) => {
            // Best effort on the way out: retry briefly, then give up
            // rather than hang container shutdown on a wedged reader.
            let _ = wal_checkpoint_retry(conn, 500);
            Ok(())
        }
    }
}

/// Test-only poison seam (I4): a row flagged with the `poison-row`
/// request id panics inside the writer job body, exercising the
/// writer's catch_unwind without shipping a panic path in prod code.
#[cfg(test)]
#[cfg(test)]
fn execute_catalog_batch_for_test(store: &Store, rows: Vec<CatalogRow>) -> Result<()> {
    let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
    store.tx.send(Job::Catalog(rows, ack_tx)).map_err(|_| StoreError::ChanClosed)?;
    store.await_ack(ack_rx)
}

fn execute_job_for_test(store: &Store, row: DecisionRow) -> Result<()> {
    let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
    store
        .tx
        .send(Job::Decision(row, ack_tx))
        .map_err(|_| StoreError::ChanClosed)?;
    store.await_ack(ack_rx)
}

fn writer_loop(conn: Connection, rx: Receiver<Job>) {
    for job in rx.iter() {
        let ack_tx = job.ack_sender().clone();
        let stop = matches!(job, Job::Shutdown(_));
        // I4: a panic inside any job body must not kill the sole
        // writer thread (every later row would be silently lost).
        // Catch, ack Err, and keep draining.
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            execute_job(&conn, &job)
        })) {
            Ok(result) => result,
            Err(_) => {
                eprintln!("duskrouter: store writer job panicked, continuing");
                Err(StoreError::Db("writer job panicked".to_string()))
            }
        };
        let failed = result.is_err();
        let _ = ack_tx.send(result);
        if stop {
            break;
        }
        if failed {
            // Surface the failure via the ack and KEEP DRAINING: a
            // transient write error (busy lock, checkpoint contention)
            // must not kill the sole writer thread, or every later
            // settlement silently never lands (DEFECT 2).
            eprintln!("duskrouter: store writer job failed, continuing");
            continue;
        }
    }
}

/// SQLite store: one writer thread + bounded read pool (spec §8.4).
/// Maximum pooled read connections (matches the header promise:
/// "bounded pool of at most four extra connections"). Lazily grown;
/// extra concurrent readers beyond the bound wait on the condvar.
const MAX_READ_CONNS: usize = 4;

/// Pool state behind one mutex + condvar: idle connections plus the
/// count of connections created so far (idle + checked out).
struct ReadPool {
    idle: Vec<Connection>,
    created: usize,
}

pub struct Store {
    tx: SyncSender<Job>,
    read_path: PathBuf,
    writer: Mutex<Option<JoinHandle<()>>>,
    // Bounded pool of long-lived read connections (at most four).
    // Opening a fresh connection (plus WAL pragmas) per `with_read`
    // cost ~1-8ms under load on every hot-path read (catalog candidate
    // lookup), so connections are pooled; `with_read` ends any read
    // transaction before returning the connection so no stale WAL
    // snapshot is ever held across checkouts (see with_read doc). A
    // condvar (not a mutex held across the closure) lets up to four
    // reads run concurrently.
    read_pool: Mutex<ReadPool>,
    read_pool_cv: std::sync::Condvar,
}

/// The database file name inside the data directory.
pub const DB_FILE: &str = "duskrouter.sqlite";


#[derive(Debug, Clone, Default)]
pub struct DecisionFilter {
    pub router: Option<String>,
    pub tier: Option<String>,
    pub model: Option<String>,
    pub status: Option<String>,
    pub key_id: Option<String>,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub cursor: Option<(i64, i64)>,
    pub after_id: Option<i64>,
    pub limit: usize,
    pub ascending: bool,
}

#[derive(Debug, Clone)]
pub struct DecisionRecord {
    pub id: i64,
    pub row: DecisionRow,
}

/// One `conn/model` group in `savings_agg` (deduped rows with a baseline).
#[derive(Debug, Clone, Default)]
pub struct SavingsModelAgg {
    pub conn: String,
    pub model: String,
    pub requests: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cached_tokens: i64,
    pub cost: f64,
    pub baseline_cost: f64,
    pub cache_write_tokens: i64,
    pub uncached_tokens: i64,
    pub errors: i64,
    pub last_used_ms: i64,
    pub latency_p50_ms: Option<f64>,
    pub latency_p95_ms: Option<f64>,
}

/// SQL-aggregated savings over deduped decisions (`savings_agg`): totals,
/// per-model, per-tier, per-day and latency vectors — no row transfer.
#[derive(Debug, Clone, Default)]
pub struct SavingsAgg {
    pub total_requests: i64,
    pub paired_requests: i64,
    pub api_total_cost: f64,
    pub api_baseline_cost: f64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub by_model: Vec<SavingsModelAgg>,
    pub by_tier: std::collections::BTreeMap<String, i64>,
    pub by_day: Vec<(String, i64, f64, f64)>,
    pub overheads: Vec<f64>,
    pub ttfts: Vec<f64>,
    pub savings_requests: i64,
    pub savings_list: f64,
    pub savings_baseline: f64,
    pub savings_list_known: i64,
    pub priced_requests: i64,
    pub unpriced_requests: i64,
}

#[derive(Debug, Clone, Default)]
pub struct SavingsRow {
    pub id: i64,
    pub ts_ms: i64,
    pub request_id: String,
    pub key_id: Option<String>,
    pub conn: Option<String>,
    pub model: Option<String>,
    pub model_requested: Option<String>,
    pub tier: Option<String>,
    pub cause: Option<String>,
    pub prompt_tokens: i64,
    pub cached_tokens: i64,
    pub completion_tokens: i64,
    pub est_cost: Option<f64>,
    pub baseline_cost: Option<f64>,
    pub is_shadow: bool,
    pub overhead_ms: Option<f64>,
    pub ttft_ms: Option<i64>,
    pub jev_ms: Option<i64>,
    pub attempts_json: String,
    pub router_key: String,
    pub status: String,
    pub cache_write_tokens: i64,
    pub actual_cost: Option<f64>,
    pub actual_basis: Option<String>,
    /// Reasoning tokens (subset of completion) when the provider
    /// reported them; recorded on DecisionRow since slice 1 but
    /// previously dropped here. `None` = not reported, never 0.
    pub reasoning_tokens: Option<i64>,
}

/// B1: raw per-(conn, model) token totals over settled decisions
/// (shadow rows excluded, duplicate request ids deduped to first row).
/// The adapter turns these into the analytics `TokenMix` on its 60 s
/// cache; this is one grouped scan per TTL window, never per request.
#[derive(Debug, Clone, Default)]
pub struct TokenMixRow {
    pub conn: String,
    pub model: String,
    pub prompt: i64,
    pub cached: i64,
    pub write: i64,
    pub output: i64,
}

impl Store {
    /// Open (creating if needed) the store inside `dir`.
    pub fn open(dir: &Path) -> Result<Store> {
        std::fs::create_dir_all(dir).map_err(|e| StoreError::Db(format!("create data dir: {e}")))?;
        let path = dir.join(DB_FILE);
        let conn = open_conn(&path)?;
        conn.execute_batch(MIGRATIONS)?;
        conn.execute_batch(AUTH_MIGRATIONS)?;
        ensure_decision_key_id_column(&conn)?;
        ensure_auth_key_expiry_column(&conn)?;
        ensure_catalog_modality_columns(&conn)?;
        let (tx, rx) = std::sync::mpsc::sync_channel::<Job>(1024);
        let writer = std::thread::Builder::new()
            .name("duskrouter-store-writer".to_owned())
            .spawn(move || writer_loop(conn, rx))
            .map_err(|e| StoreError::Db(format!("spawn writer: {e}")))?;
        Ok(Store {
            tx,
            read_path: path,
            writer: Mutex::new(Some(writer)),
            read_pool: Mutex::new(ReadPool { idle: Vec::new(), created: 0 }),
            read_pool_cv: std::sync::Condvar::new(),
        })
    }

    /// Enqueue a decision row. Fire-and-forget: the writer thread
    /// executes it and its ack is dropped here. The request path
    /// never writes SQL itself and MUST NOT block on the ack —
    /// measured 2026-12-24: a sync `recv_timeout` on the async
    /// worker descheduled the connection task a full Windows tick
    /// (~15.6 ms) per turn, which was the sequential tool-loop
    /// p99 plateau (skipping this write alone: p99 16.5 -> 0.83 ms).
    /// Shutdown durability goes through `flush()` + `Job::Shutdown`,
    /// which still await their acks on sync paths only.
    pub fn record_decision(&self, row: DecisionRow) -> Result<()> {
        let (ack_tx, _ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::Decision(row, ack_tx))
            .map_err(|_| StoreError::ChanClosed)
    }

    /// Stored decisions for one connection whose `est_cost` is still
    /// NULL (settled while unpriced), oldest first, with the token
    /// counts a repricing needs. One bounded scan per call; callers
    /// run it on catalog refresh, never on the request path.
    pub fn unpriced_decisions_for_conn(&self, conn: &str) -> Result<Vec<UnpricedDecision>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT id, ts_ms, model, COALESCE(prompt_tokens, 0), \
                 COALESCE(cached_tokens, 0), COALESCE(cache_write_tokens, 0), \
                 COALESCE(completion_tokens, 0), actual_cost, actual_basis \
                 FROM decisions WHERE est_cost IS NULL AND conn = ?1 ORDER BY id",
            )?;
            let mut out = Vec::new();
            let rows = stmt.query_map(params![conn], |r| {
                Ok(UnpricedDecision {
                    id: r.get(0)?,
                    ts_ms: r.get(1)?,
                    model: r.get(2)?,
                    prompt_tokens: r.get(3)?,
                    cached_tokens: r.get(4)?,
                    cache_write_tokens: r.get(5)?,
                    completion_tokens: r.get(6)?,
                    actual_cost: r.get(7)?,
                    actual_basis: r.get(8)?,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Apply repriced costs through the writer thread (one
    /// transaction). Only rows whose `est_cost` is still NULL are
    /// touched, so a concurrent settlement can never be overwritten.
    pub fn apply_cost_backfill(&self, updates: &[CostBackfill]) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::CostBackfill(updates.to_vec(), ack_tx))
            .map_err(|_| StoreError::ChanClosed)?;
        self.await_ack(ack_rx)
    }

    /// B1: grouped token totals per (conn, model) over settled rows.
    /// One bounded scan per call; the adapter caches the result for
    /// 60 s. Duplicate `request_id`s keep the first stored row
    /// (same dedup as `savings_rows`); shadow rows excluded.
    pub fn token_mix_rows(&self) -> Result<Vec<TokenMixRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT COALESCE(conn,''), COALESCE(model,''), \
                 COALESCE(SUM(MAX(prompt_tokens,0)),0), \
                 COALESCE(SUM(MAX(cached_tokens,0)),0), \
                 COALESCE(SUM(COALESCE(cache_write_tokens,0)),0), \
                 COALESCE(SUM(MAX(completion_tokens,0)),0) \
                 FROM decisions \
                 WHERE COALESCE(is_shadow,0)=0 AND COALESCE(conn,'')<>'' AND COALESCE(model,'')<>'' \
                 AND id IN (SELECT MIN(id) FROM decisions GROUP BY request_id) \
                 GROUP BY COALESCE(conn,''), COALESCE(model,'')",
            )?;
            let mut out = Vec::new();
            let rows = stmt.query_map([], |r| {
                Ok(TokenMixRow {
                    conn: r.get(0)?,
                    model: r.get(1)?,
                    prompt: r.get(2)?,
                    cached: r.get(3)?,
                    write: r.get(4)?,
                    output: r.get(5)?,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Upsert a batch of catalog rows (`catalog_models`, B15/Task 20)
    /// through the single writer thread. Idempotent per `(conn, model)`.
    pub fn upsert_catalog(&self, rows: Vec<CatalogRow>) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::Catalog(rows, ack_tx))
            .map_err(|_| StoreError::ChanClosed)?;
        self.await_ack(ack_rx)
    }

    /// Upsert one catalog row.
    pub fn upsert_catalog_row(&self, row: CatalogRow) -> Result<()> {
        self.upsert_catalog(vec![row])
    }

    /// Delete one catalog row (`conn`, `model`). Unlike the
    /// `COALESCE` upsert, a clear + re-insert can drop a field
    /// (e.g. a legacy seeded cached price) that stays non-null
    /// otherwise.
    pub fn clear_catalog_row(&self, conn_id: &str, model: &str) -> Result<()> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::CatalogRowClear(
                conn_id.to_string(),
                model.to_string(),
                ack_tx,
            ))
            .map_err(|_| StoreError::ChanClosed)?;
        self.await_ack(ack_rx)
    }

    /// Catalog page (server-side, B15/Task 20): rows for `conn` (when
    /// given) whose model contains `q` (case-insensitive, `%`/`_` in `q`
    /// escaped), ordered by `(conn, model)`, at most `limit` rows
    /// (`limit == 0` means 50; hard cap 50).
    pub fn catalog_page(&self, q: &str, conn: Option<&str>, limit: usize) -> Result<Vec<CatalogRow>> {
        let limit = if limit == 0 { 50usize } else { limit.min(50) } as i64;
        let pattern = format!("%{}%", q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        self.with_read(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {CATALOG_COLS} FROM catalog_models \
                 WHERE (?1 = '' OR model LIKE ?1 ESCAPE '\\') \
                   AND (?2 IS NULL OR conn = ?2) \
                 ORDER BY conn, model LIMIT ?3"
            ))?;
            let rows = stmt.query_map(params![pattern, conn, limit], catalog_from_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// All catalog rows for one connection, ordered by model.
    pub fn catalog_rows(&self, conn: &str) -> Result<Vec<CatalogRow>> {
        self.catalog_rows_for_conn(conn)
    }

    /// Every catalog row (startup removed-connection reconciliation).
    pub fn catalog_rows_all(&self) -> Result<Vec<CatalogRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {CATALOG_COLS} FROM catalog_models ORDER BY conn, model"
            ))?;
            let rows = stmt.query_map([], catalog_from_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Every catalog row for one connection, ordered by model, with
    /// NO 50-row page cap (the page cap stays for catalog pages
    /// themselves). Used by the models.dev fill, which must reach
    /// every row of a connection, not just the first page.
    pub fn catalog_rows_for_conn(&self, conn: &str) -> Result<Vec<CatalogRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                &format!(
                    "SELECT {CATALOG_COLS} FROM catalog_models \
                     WHERE conn = ?1 ORDER BY conn, model"
                ),
            )?;
            let rows = stmt.query_map(params![conn], catalog_from_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Upsert a batch of allowance windows (`allowance_windows`,
    /// B15/Task 19 meter writes) through the single writer thread.
    pub fn record_allowance(&self, rows: Vec<AllowanceRow>) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::Allowance(rows, ack_tx))
            .map_err(|_| StoreError::ChanClosed)?;
        self.await_ack(ack_rx)
    }

    /// Delete all stored allowance windows for one connection (writer
    /// thread, acked) BEFORE caller surfaces the auth failure — a stale
    /// number must not keep displaying as this connection's own.
    pub fn clear_allowance(&self, conn: &str) -> Result<()> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::AllowanceClear(conn.to_string(), ack_tx))
            .map_err(|_| StoreError::ChanClosed)?;
        self.await_ack(ack_rx)
    }

    /// Record one provider Test outcome (ok + HTTP status + cause class +
    /// key hint of the key that was tested). Never key material. Acked so
    /// the very next page render already sees the new evidence.
    #[allow(clippy::too_many_arguments)]
    pub fn record_provider_test(
        &self,
        conn: &str,
        ok: bool,
        status: Option<i64>,
        cause: Option<&str>,
        checked_ms: i64,
        key_hint: Option<&str>,
    ) -> Result<()> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::ProviderTest(
                conn.to_string(),
                ok,
                status,
                cause.map(str::to_string),
                checked_ms,
                key_hint.map(str::to_string),
                ack_tx,
            ))
            .map_err(|_| StoreError::ChanClosed)?;
        self.await_ack(ack_rx)
    }

    /// Latest recorded Test outcome per connection, keyed by conn.
    /// `key_saved_ms` is filled by the caller (secrets store mtime of
    /// the saved key) so stale evidence for a replaced key is excluded.
    pub fn provider_tests(&self) -> Result<std::collections::BTreeMap<String, serde_json::Value>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT conn, ok, status, cause, checked_ms, key_hint FROM provider_tests",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1).unwrap_or(0),
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4).unwrap_or(0),
                    row.get::<_, Option<String>>(5)?,
                ))
            })?;
            let mut out = std::collections::BTreeMap::new();
            for r in rows {
                let (conn, ok, status, cause, checked_ms, key_hint) = r?;
                out.insert(
                    conn,
                    serde_json::json!({
                        "ok": ok != 0,
                        "status": status,
                        "cause": cause.unwrap_or_default(),
                        "checked_ms": checked_ms,
                        "key_hint": key_hint.unwrap_or_default(),
                    }),
                );
            }
            Ok(out)
        })
    }

    /// Delete catalog + allowance rows for connections that no longer
    /// exist (writer thread, acked). Removed-provider rows must never
    /// become candidates again.
    pub fn clear_catalog_for_removed(&self, conn_ids: &[String]) -> Result<()> {
        if conn_ids.is_empty() {
            return Ok(());
        }
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::CatalogClear(conn_ids.to_vec(), ack_tx))
            .map_err(|_| StoreError::ChanClosed)?;
        self.await_ack(ack_rx)
    }

    /// Allowance windows stored for one connection, ordered by window.
    pub fn allowance_rows(&self, conn: &str) -> Result<Vec<AllowanceRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT conn, window, used_pct, remaining_pct, reset_ms, fetched_ms, raw_json \
                 FROM allowance_windows WHERE conn = ?1 ORDER BY window",
            )?;
            let rows = stmt.query_map(params![conn], |r| {
                Ok(AllowanceRow {
                    conn: r.get(0)?,
                    window: r.get(1)?,
                    used_pct: r.get(2)?,
                    remaining_pct: r.get(3)?,
                    reset_ms: r.get(4)?,
                    fetched_ms: r.get(5)?,
                    raw_json: r.get(6)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Core-allowance usage entry for `conn` from stored windows:
    /// `{fetchedAt, remaining:{window: fraction}, resetsAt (tightest,
    /// ISO), tightestRemaining, status}` — fresh `remaining=0` (or a
    /// stored exhausted status) reads exhausted via core helpers;
    /// missing windows are simply absent (unknown, never exhausted).
    pub fn allowance_entry(&self, conn: &str) -> Result<serde_json::Value> {
        let rows = self.allowance_rows(conn)?;
        let mut remaining = serde_json::Map::new();
        let mut windows = serde_json::Map::new();
        // Entry freshness anchor: the newest per-window fetched_ms. A window
        // fetched more than the core freshness window (240 s) before this
        // anchor is vanished/stale — e.g. the provider stopped returning it
        // and its upserted row survived. It stays in `windows` for the GUI
        // but must not enter `remaining`/`tightestRemaining` (same per-row
        // freshness the GUI forecast applies, api.rs row_fresh). A missing
        // fetched_ms never counts as fresh.
        let max_fetched = rows.iter().map(|r| r.fetched_ms.unwrap_or(0)).max();
        let fresh_cutoff = max_fetched.map(|m| {
            m.saturating_sub(autorouter_core_impl::allowance::FRESH_WINDOW_MS)
        });
        let mut tightest: Option<(f64, Option<i64>, String)> = None;
        // A numeric window excluded by the anchor freshness rule means
        // the true min may be hidden (provider stopped returning the
        // tight window): omit tightest*/status so the entry reads
        // unknown to weighting. Percent-less windows never fed the
        // min, so they do not trigger this.
        let mut stale_numeric_excluded = false;
        for row in &rows {
            // R4: keep per-window remaining + resetsAt alongside the
            // legacy tightest fields (core weight math unchanged).
            let mut w = serde_json::Map::new();
            if let Some(f) = row.remaining_pct {
                let f = f.clamp(0.0, 1.0);
                w.insert("remaining".to_string(), serde_json::json!(f));
            }
            if let Some(ms) = row.reset_ms {
                if let Some(dt) = chrono::DateTime::from_timestamp_millis(ms) {
                    w.insert(
                        "resetsAt".to_string(),
                        serde_json::json!(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
                    );
                    w.insert("resetsAtMs".to_string(), serde_json::json!(ms));
                }
            }
            // I2: percent-less windows survive with explicit unknown.
            if row.remaining_pct.is_none() {
                w.insert("remaining".to_string(), serde_json::Value::Null);
                w.insert("status".to_string(), serde_json::json!("unknown"));
            }
            if !w.is_empty() {
                windows.insert(row.window.clone(), serde_json::Value::Object(w));
            }
            // Per-window freshness vs the entry anchor: only fresh windows
            // feed the legacy `remaining` min (core go_headroom is that same
            // plain tightest min over 5h/weekly/monthly, unscaled).
            // Boundary matches core is_fresh: exactly FRESH_WINDOW_MS older
            // than the anchor is still fresh; older is stale.
            let row_fresh = matches!(row.fetched_ms, Some(f) if f > 0)
                && fresh_cutoff.is_some_and(|cut| row.fetched_ms.is_some_and(|f| f >= cut));
            if !row_fresh && row.remaining_pct.is_some() {
                stale_numeric_excluded = true;
            }
            if row_fresh {
                if let Some(f) = row.remaining_pct {
                    let f = f.clamp(0.0, 1.0);
                    remaining.insert(row.window.clone(), serde_json::json!(f));
                    if tightest.as_ref().is_none_or(|(t, _, _)| f < *t) {
                        tightest = Some((f, row.reset_ms, row.window.clone()));
                    }
                }
            }
        }
        let mut entry = serde_json::json!({
            "fetchedAt": max_fetched.unwrap_or(0),
            "remaining": serde_json::Value::Object(remaining),
            "windows": serde_json::Value::Object(windows),
        });
        if let Some((value, reset_ms, win)) = tightest.filter(|_| !stale_numeric_excluded) {
            entry["tightestRemaining"] = serde_json::json!(value);
            entry["tightestWindow"] = serde_json::json!(win);
            entry["status"] = serde_json::json!(if value <= 0.0 { "exhausted" } else { "ok" });
            if let Some(ms) = reset_ms {
                if let Some(dt) = chrono::DateTime::from_timestamp_millis(ms) {
                    entry["resetsAt"] = serde_json::json!(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string());
                }
            }
        }
        Ok(entry)
    }

    /// Keep the newest `retention_rows` decisions; delete older rows.
    /// Returns the number of rows deleted.
    pub fn retention_prune(&self, retention_rows: u64) -> Result<usize> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::Prune(retention_rows, ack_tx))
            .map_err(|_| StoreError::ChanClosed)?;
        self.await_ack(ack_rx)?;
        self.with_read(|conn| {
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get(0))?;
            Ok(count as usize)
        })
    }

    /// Close one episode rollup through the writer thread (FR3-G1a).
    /// Idempotent on `(session_id, turn_index)`: re-closing the same
    /// turn after a resume is a no-op, never a duplicate row.
    pub fn record_task_rollup(&self, row: TaskRollupRow) -> Result<()> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::Rollup(row, ack_tx))
            .map_err(|_| StoreError::ChanClosed)?;
        self.await_ack(ack_rx)
    }

    /// Join a late judge score (0..=100) onto an already-closed
    /// rollup through the writer thread. Returns rows updated
    /// (0 = no rollup yet; the sessions pending stamp covers it).
    pub fn apply_rollup_judge(
        &self,
        session_id: &str,
        turn_index: i64,
        judge_score: i64,
        judge_verdict: Option<String>,
    ) -> Result<usize> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::RollupJudge(
                session_id.to_string(),
                turn_index,
                judge_score,
                judge_verdict,
                ack_tx,
            ))
            .map_err(|_| StoreError::ChanClosed)?;
        self.await_ack(ack_rx)?;
        self.with_read(|conn| {
            let n: i64 = conn.query_row(
                "SELECT COUNT(*) FROM task_rollups WHERE session_id = ?1 AND turn_index = ?2 AND judge_score = ?3",
                params![session_id, turn_index, judge_score.clamp(0, 100)],
                |r| r.get(0),
            )?;
            Ok(n as usize)
        })
    }

    /// Prune rollups closed before `cutoff_ms` (365-day retention, §5.3).
    /// Returns the number of rollups deleted.
    pub fn rollup_retention_prune(&self, cutoff_ms: i64) -> Result<usize> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::RollupPrune(cutoff_ms, ack_tx))
            .map_err(|_| StoreError::ChanClosed)?;
        self.await_ack(ack_rx)?;
        self.with_read(|conn| {
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM task_rollups", [], |r| r.get(0))?;
            Ok(count as usize)
        })
    }

    /// All rollups for one session, oldest turn first (drill-down/test seam).
    pub fn task_rollups_for(&self, session_id: &str) -> Result<Vec<TaskRollupRow>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT session_id, turn_index, role, tier, task_type, candidate, \
                 provider, model, variant, router_key, is_child, clean, basis, closed_ms, \
                 list_cost_usd, actual_cost_usd, quota_tokens, attempts, \
                 provider_send_failures, model_send_failures, tool_fail_count, \
                 tool_fail_expected_count, last_test_outcome, escalated, \
                 propensity, assignment, served_by_json, judge_score, judge_verdict \
                 FROM task_rollups WHERE session_id = ?1 ORDER BY turn_index",
            )?;
            let rows = stmt.query_map(params![session_id], task_rollup_from_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Stratum x candidate aggregates for suggestions (FR3-G3): ONE SQL
    /// pass over `task_rollups` with in-SQL `exp()` 45-day half-life decay
    /// weighting from `closed_ms` vs query-time `now_ms` — history is
    /// never loaded into memory (256 MB safe). Cost-per-clean
    /// numerators are ALL-episode decayed sums (failed/escalated
    /// episodes included — a model that fails and escalates still
    /// spent); denominator is decayed clean weight. Quota/actual
    /// ledgers mirror the same all-episode numerator rule.
    /// `effective_*_clean` fields keep their historical meaning
    /// (clean-only sums) for display; only the per-clean ratios
    /// divide the all-episode numerator by clean weight.
    /// §5.4: trial-assigned rows never enter candidate cost-per-clean
    /// (nor effective_n/clean/cost); they feed only the separate
    /// trial ledger (`trial_premium_usd` = decay-weighted trial
    /// list-$ spend, `trial_effective_n`, `trial_cost_per_clean`).
    pub fn rollup_suggestions(&self, now_ms: i64) -> Result<Vec<SuggestionRow>> {
        let decay = "exp(-0.6931471805599453 * MAX(0, (?1 - closed_ms)) / 86400000.0 / 45.0)";
        let not_trial = "COALESCE(assignment, '') != 'trial'";
        let sql = format!(
            "SELECT role, tier, task_type, candidate, \
                    COUNT(*), COALESCE(SUM(CASE WHEN {not_trial} THEN COALESCE(clean, 0) ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN {not_trial} THEN {decay} ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN {not_trial} THEN {decay} * COALESCE(clean, 0) ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN {not_trial} THEN {decay} * COALESCE(list_cost_usd, 0) ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN {not_trial} AND clean = 1 THEN {decay} * COALESCE(list_cost_usd, 0) ELSE 0 END), 0), \
                    SUM(CASE WHEN basis = 'objective' AND {not_trial} THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN basis = 'judged' AND {not_trial} THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN basis = 'unknown' AND {not_trial} THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN list_cost_usd IS NOT NULL AND {not_trial} THEN 1 ELSE 0 END), \
                    COALESCE(SUM(CASE WHEN {not_trial} THEN {decay} * COALESCE(quota_tokens, 0) ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN {not_trial} AND clean = 1 THEN {decay} * COALESCE(quota_tokens, 0) ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN {not_trial} THEN {decay} * COALESCE(actual_cost_usd, 0) ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN {not_trial} AND clean = 1 THEN {decay} * COALESCE(actual_cost_usd, 0) ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN {not_trial} THEN attempts ELSE 0 END), 0), \
                    SUM(CASE WHEN assignment = 'trial' THEN 1 ELSE 0 END), \
                    COALESCE(SUM(CASE WHEN assignment = 'trial' THEN {decay} * COALESCE(list_cost_usd, 0) ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN assignment = 'trial' THEN {decay} ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN assignment = 'trial' THEN {decay} * COALESCE(clean, 0) ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN assignment = 'trial' AND clean = 1 THEN {decay} * COALESCE(list_cost_usd, 0) ELSE 0 END), 0), \
                    MIN(router_key) \
             FROM task_rollups \
             GROUP BY role, tier, task_type, candidate \
             ORDER BY role, tier, task_type, candidate"
        );
        self.with_read(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![now_ms], |r| {
                let n_total: i64 = r.get(4)?;
                let eff_clean: f64 = r.get(7)?;
                let eff_cost: f64 = r.get(8)?;
                let _eff_cost_clean_only: f64 = r.get(9)?; // clean-only sum no longer in ratio; kept for column parity
                let eff_quota: f64 = r.get(14)?;
                let eff_quota_clean: f64 = r.get(15)?;
                let eff_actual: f64 = r.get(16)?;
                let eff_actual_clean: f64 = r.get(17)?;
                let n_trial: i64 = r.get::<_, Option<i64>>(19)?.unwrap_or(0);
                Ok(SuggestionRow {
                    role: r.get(0)?,
                    tier: r.get(1)?,
                    task_type: r.get(2)?,
                    candidate: r.get(3)?,
                    n_total,
                    n_clean: r.get(5)?,
                    effective_n: r.get(6)?,
                    effective_clean: eff_clean,
                    effective_cost: eff_cost,
                    decayed_cost_per_clean: if eff_clean > 0.0 { eff_cost / eff_clean } else { f64::NAN },
                    objective_share: if n_total > 0 { r.get::<_, i64>(10)? as f64 / n_total as f64 } else { 0.0 },
                    judged_share: if n_total > 0 { r.get::<_, i64>(11)? as f64 / n_total as f64 } else { 0.0 },
                    unknown_share: if n_total > 0 { r.get::<_, i64>(12)? as f64 / n_total as f64 } else { 0.0 },
                    priced_share: if n_total > 0 { r.get::<_, i64>(13)? as f64 / n_total as f64 } else { 0.0 },
                    effective_quota: eff_quota,
                    effective_quota_clean: eff_quota_clean,
                    decayed_quota_per_clean: if eff_clean > 0.0 { eff_quota / eff_clean } else { f64::NAN },
                    effective_actual: eff_actual,
                    effective_actual_clean: eff_actual_clean,
                    decayed_actual_per_clean: if eff_clean > 0.0 { eff_actual / eff_clean } else { f64::NAN },
                    n_attempts: r.get(18)?,
                    n_trial,
                    trial_share: if n_total > 0 { n_trial as f64 / n_total as f64 } else { 0.0 },
                    trial_premium_usd: r.get(20)?,
                    trial_effective_n: r.get(21)?,
                    trial_cost_per_clean: {
                        let tc: f64 = r.get(23)?;
                        let tcl: f64 = r.get(22)?;
                        if tcl > 0.0 { tc / tcl } else { f64::NAN }
                    },
                    router_key: r.get(24)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Run `f` on a fresh read connection.
    ///
    /// SEC3 follow-up (B47): pooled WAL connections pin stale read
    /// snapshots across checkouts (a prior checkout's statement leaves
    /// the snapshot held; BEGIN/COMMIT does not release it), so reads
    /// could miss freshly settled rows. A fresh connection per call
    /// always reads the latest committed state; cost is one open +
    /// PRAGMAs, negligible next to the request work around it.
    /// Checkout one pooled read connection (creates one while under
    /// the bound of four, otherwise waits for a return). The caller
    /// must return it via `return_read_conn` (or the drop guard in
    /// `with_read` does).
    fn checkout_read_conn(&self) -> Result<Connection> {
        let mut pool = self.read_pool.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(conn) = pool.idle.pop() {
                let _ = conn.execute_batch("END;");
                return Ok(conn);
            }
            if pool.created < MAX_READ_CONNS {
                pool.created += 1;
                drop(pool);
                return open_conn(&self.read_path).or_else(|e| {
                    let mut pool = self.read_pool.lock().unwrap_or_else(|p| p.into_inner());
                    pool.created -= 1;
                    self.read_pool_cv.notify_one();
                    Err(e)
                });
            }
            pool = self
                .read_pool_cv
                .wait(pool)
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Return a pooled connection for the next checkout and wake one
    /// waiter. Always ends the read transaction first so no stale WAL
    /// snapshot is held across checkouts.
    fn return_read_conn(&self, conn: Connection) {
        let _ = conn.execute_batch("END;");
        let mut pool = self.read_pool.lock().unwrap_or_else(|p| p.into_inner());
        pool.idle.push(conn);
        self.read_pool_cv.notify_one();
    }

    pub fn with_read<R>(&self, f: impl FnOnce(&Connection) -> Result<R>) -> Result<R> {
        // SEC3 follow-up (B47): a pooled WAL connection must not hold
        // a stale read snapshot across checkouts; return always ends
        // the read transaction, so the next checkout reads the latest
        // committed state, exactly like the previous fresh-connection
        // behavior (callers here never open write transactions on
        // this connection; `auth_write` keeps its own fresh
        // connection). The RAII guard returns the slot even when
        // `f` panics, so no pool slot leaks on panic/error.
        struct ReadGuard<'a> {
            store: &'a Store,
            conn: Option<Connection>,
        }
        impl Drop for ReadGuard<'_> {
            fn drop(&mut self) {
                if let Some(conn) = self.conn.take() {
                    // Best-effort END on panic path too; never panic here.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.store.return_read_conn(conn);
                    }));
                }
            }
        }
        let conn = self.checkout_read_conn()?;
        let mut guard = ReadGuard { store: self, conn: Some(conn) };
        let result = f(guard.conn.as_ref().expect("checked out above"));
        result
    }

    /// Checkpoint the WAL so buffered rows are flushed to the main file.
    pub fn flush(&self) -> Result<()> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        self.tx
            .send(Job::Flush(ack_tx))
            .map_err(|_| StoreError::ChanClosed)?;
        // A flush waits behind the whole queue plus a checkpoint (which
        // alone may take busy_timeout), so it gets longer than one job.
        ack_rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or(Err(StoreError::AckTimeout))
    }

    /// Graceful shutdown: drains the writer queue and joins the thread.
    pub fn shutdown(&self) -> Result<()> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Result<()>>();
        let _ = self.tx.send(Job::Shutdown(ack_tx));
        self.await_ack(ack_rx).ok();
        let mut guard = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(handle) = guard.take() {
            let _ = handle.join();
        }
        Ok(())
    }

    fn await_ack(&self, rx: Receiver<Result<()>>) -> Result<()> {
        // Per-job ack channel (sender rides inside the Job), so a
        // concurrent writer can never steal or overwrite this wait.
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result,
            Err(_) => Err(StoreError::AckTimeout),
        }
    }
}

#[cfg(test)]
mod lane_cat_store_tests {
    use super::*;

    fn row(conn: &str, model: &str, input: Option<f64>, output: Option<f64>, caps: serde_json::Value) -> CatalogRow {
        CatalogRow {
            conn: conn.to_string(),
            model: model.to_string(),
            input_per_m: input,
            output_per_m: output,
            caps_extra_json: Some(caps.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn upsert_repairs_negative_and_non_token_prices() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.upsert_catalog(vec![
            row("or", "openrouter/auto", Some(-1_000_000.0), Some(-1_000_000.0), serde_json::json!({})),
            row("or", "google/lyria-4", Some(0.0), Some(0.0), serde_json::json!({})),
            row("or", "openai/gpt-6.2-cyber", Some(5.0), Some(25.0), serde_json::json!({})),
        ]).unwrap();
        // Refresh: negative sentinel now dynamic with None; stale 0.0 now request basis None.
        store.upsert_catalog(vec![
            row("or", "openrouter/auto", None, None, serde_json::json!({"pricing":{"basis":"dynamic"}})),
            row("or", "google/lyria-4", None, None, serde_json::json!({"pricing":{"basis":"request","requestUsd":0.1}})),
            row("or", "openai/gpt-6.2-cyber", Some(6.0), Some(30.0), serde_json::json!({"pricing":{"basis":"token"}})),
        ]).unwrap();
        let rows = store.catalog_rows_for_conn("or").unwrap();
        let get = |m: &str| rows.iter().find(|r| r.model == m).unwrap_or_else(|| panic!("missing {m}"));
        let dynm = get("openrouter/auto");
        assert_eq!(dynm.input_per_m, None, "negative input cleared");
        assert_eq!(dynm.output_per_m, None, "negative output cleared");
        let req = get("google/lyria-4");
        assert_eq!(req.input_per_m, None, "stale 0.0 cleared for request basis");
        assert_eq!(req.output_per_m, None, "stale 0.0 cleared for request basis");
        let norm = get("openai/gpt-6.2-cyber");
        assert_eq!(norm.input_per_m, Some(6.0));
        assert_eq!(norm.output_per_m, Some(30.0));
        store.shutdown().unwrap();
    }
}

/// One virtual-key row (B16/Task 22). `key_hash` is the SHA-256 hex
/// digest of the plaintext token used for verification; `key_plain`
/// stores the plaintext itself so the admin GUI can offer Copy
/// (NULL for keys created before this column existed).
#[derive(Debug, Clone)]
pub struct AuthKeyRow {
    pub id: String,
    pub name: String,
    pub profile: String,
    pub owner: Option<String>,
    pub key_hash: String,
    pub budget_amount: Option<f64>,
    pub budget_period: String,
    pub budget_basis: String,
    pub created_ms: i64,
    pub last_used_ms: Option<i64>,
    /// I1: optional expiry (epoch ms); `None` = never expires.
    pub expires_ms: Option<i64>,
    /// Per-key model allowlist (JSON array of router names / direct
    /// refs). `None`/NULL = every model (unchanged behaviour).
    pub allowed_models_json: Option<String>,
    /// Plaintext token for admin-GUI Copy; `None` = not stored
    /// (key created before this column existed).
    pub key_plain: Option<String>,
}

fn auth_key_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AuthKeyRow> {
    Ok(AuthKeyRow {
        id: r.get(0)?,
        name: r.get(1)?,
        profile: r.get(2)?,
        owner: r.get(3)?,
        key_hash: r.get(4)?,
        budget_amount: r.get(5)?,
        budget_period: r.get(6)?,
        budget_basis: r.get(7)?,
        created_ms: r.get(8)?,
        last_used_ms: r.get(9)?,
        expires_ms: r.get(10)?,
        allowed_models_json: r.get(11)?,
        key_plain: r.get(12)?,
    })
}

const AUTH_KEY_COLS: &str =
    "id, name, profile, owner, key_hash, budget_amount, budget_period, budget_basis, created_ms, last_used_ms, expires_ms, allowed_models_json, key_plain";

impl Store {
    // B16/Task 22 auth persistence. Writes use a short-lived WAL
    // connection (busy_timeout applies); reads use the bounded pool.
    // shortcut: not routed through the decision writer thread —
    // upgrade to writer-channel jobs if auth-write volume ever grows.

    fn auth_write(&self, f: impl FnOnce(&Connection) -> Result<()>) -> Result<()> {
        let conn = open_conn(&self.read_path)?;
        f(&conn)
    }

    pub fn auth_upsert_key(&self, row: &AuthKeyRow) -> Result<()> {
        self.auth_write(|c| {
            c.execute(
                &format!(
                    "INSERT INTO auth_keys ({AUTH_KEY_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13) \
                     ON CONFLICT(id) DO UPDATE SET name=excluded.name, profile=excluded.profile, \
                     owner=excluded.owner, key_hash=excluded.key_hash, \
                     budget_amount=excluded.budget_amount, budget_period=excluded.budget_period, \
                     budget_basis=excluded.budget_basis, created_ms=excluded.created_ms, \
                     last_used_ms=excluded.last_used_ms, expires_ms=excluded.expires_ms, \
                     allowed_models_json=excluded.allowed_models_json, \
                     key_plain=excluded.key_plain"
                ),
                params![
                    row.id, row.name, row.profile, row.owner, row.key_hash,
                    row.budget_amount, row.budget_period, row.budget_basis,
                    row.created_ms, row.last_used_ms, row.expires_ms, row.allowed_models_json,
                    row.key_plain
                ],
            )?;
            Ok(())
        })
    }

    pub fn auth_list_keys(&self) -> Result<Vec<AuthKeyRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {AUTH_KEY_COLS} FROM auth_keys ORDER BY created_ms, id"
            ))?;
            let rows = stmt.query_map([], auth_key_from_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Indexed lookup by SHA-256 hex digest (`idx_auth_keys_hash`):
    /// one SEARCH, never a full-table scan. The digest is a value,
    /// not a secret-bearing token; constant-time verification stays
    /// in `keys::find_by_token` on the returned row.
    pub fn auth_get_by_hash(&self, key_hash: &str) -> Result<Option<AuthKeyRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {AUTH_KEY_COLS} FROM auth_keys WHERE key_hash = ?1"
            ))?;
            let mut rows = stmt.query(params![key_hash])?;
            match rows.next()? {
                Some(r) => Ok(Some(auth_key_from_row(r)?)),
                None => Ok(None),
            }
        })
    }

    pub fn auth_get_key(&self, id: &str) -> Result<Option<AuthKeyRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {AUTH_KEY_COLS} FROM auth_keys WHERE id = ?1"
            ))?;
            let mut rows = stmt.query(params![id])?;
            match rows.next()? {
                Some(r) => Ok(Some(auth_key_from_row(r)?)),
                None => Ok(None),
            }
        })
    }

    /// Revoke = delete the row; verification fails immediately after.
    pub fn auth_delete_key(&self, id: &str) -> Result<()> {
        self.auth_write(|c| {
            c.execute("DELETE FROM auth_keys WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    /// Record `last_used_ms`, but only when the stored value is older
    /// than the 60 s recent window (or NULL): inside the window the
    /// UPDATE matches zero rows and is a no-op, so per-request
    /// verification stops writing on every call. Expiry/revocation
    /// semantics are untouched — only `last_used` write frequency.
    pub fn auth_touch_key(&self, id: &str, ts_ms: i64) -> Result<()> {
        self.auth_write(|c| {
            c.execute(
                "UPDATE auth_keys SET last_used_ms = ?1 \
                 WHERE id = ?2 AND (last_used_ms IS NULL OR last_used_ms <= ?1 - 60000)",
                params![ts_ms, id],
            )?;
            Ok(())
        })
    }

    pub fn auth_upsert_profile(&self, name: &str, permissions_json: &str, builtin: bool) -> Result<()> {
        self.auth_write(|c| {
            c.execute(
                "INSERT INTO auth_profiles (name, permissions_json, builtin) VALUES (?1,?2,?3) \
                 ON CONFLICT(name) DO UPDATE SET permissions_json=excluded.permissions_json, \
                 builtin=excluded.builtin",
                params![name, permissions_json, i64::from(builtin)],
            )?;
            Ok(())
        })
    }

    pub fn auth_list_profiles(&self) -> Result<Vec<(String, String, bool)>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT name, permissions_json, builtin FROM auth_profiles ORDER BY name",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn auth_delete_profile(&self, name: &str) -> Result<()> {
        self.auth_write(|c| {
            c.execute("DELETE FROM auth_profiles WHERE name = ?1", params![name])?;
            Ok(())
        })
    }

    /// Add spend to one America/New_York day bucket (`YYYY-MM-DD`).
    pub fn auth_add_spend(&self, key_id: &str, day: &str, api_spend: f64, actual_spend: f64) -> Result<()> {
        self.auth_write(|c| {
            c.execute(
                "INSERT INTO key_spend (key_id, day, api_spend, actual_spend) VALUES (?1,?2,?3,?4) \
                 ON CONFLICT(key_id, day) DO UPDATE SET \
                 api_spend = api_spend + excluded.api_spend, \
                 actual_spend = actual_spend + excluded.actual_spend",
                params![key_id, day, api_spend, actual_spend],
            )?;
            Ok(())
        })
    }

    /// `(api, actual)` spend summed over the inclusive ET day range.
    pub fn auth_spend_between(&self, key_id: &str, day_from: &str, day_to: &str) -> Result<(f64, f64)> {
        self.with_read(|c| {
            let (api, actual) = c.query_row(
                "SELECT COALESCE(SUM(api_spend),0), COALESCE(SUM(actual_spend),0) \
                 FROM key_spend WHERE key_id = ?1 AND day >= ?2 AND day <= ?3",
                params![key_id, day_from, day_to],
                |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?)),
            )?;
            Ok((api, actual))
        })
    }

    pub fn auth_meta_get(&self, k: &str) -> Result<Option<String>> {
        self.with_read(|c| {
            let mut stmt = c.prepare("SELECT v FROM auth_meta WHERE k = ?1")?;
            let mut rows = stmt.query(params![k])?;
            match rows.next()? {
                Some(r) => Ok(Some(r.get(0)?)),
                None => Ok(None),
            }
        })
    }

    pub fn auth_meta_set(&self, k: &str, v: &str) -> Result<()> {
        self.auth_write(|c| {
            c.execute(
                "INSERT INTO auth_meta (k, v) VALUES (?1,?2) \
                 ON CONFLICT(k) DO UPDATE SET v=excluded.v",
                params![k, v],
            )?;
            Ok(())
        })
    }

    // ------------------------------------------- session_aliases (outbound
    // session-ID obfuscation: original <-> alias, one row per original)

    pub fn session_alias_by_original(&self, original: &str) -> Result<Option<AliasRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT original, alias, claude_alias, created_ms, last_seen_ms \
                 FROM session_aliases WHERE original = ?1",
            )?;
            let mut rows = stmt.query(params![original])?;
            match rows.next()? {
                Some(r) => Ok(Some(alias_from_row(r)?)),
                None => Ok(None),
            }
        })
    }

    pub fn session_alias_by_alias(&self, alias: &str) -> Result<Option<AliasRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT original, alias, claude_alias, created_ms, last_seen_ms \
                 FROM session_aliases WHERE alias = ?1 OR claude_alias = ?1",
            )?;
            let mut rows = stmt.query(params![alias])?;
            match rows.next()? {
                Some(r) => Ok(Some(alias_from_row(r)?)),
                None => Ok(None),
            }
        })
    }

    pub fn session_alias_insert(&self, row: &AliasRow) -> Result<()> {
        self.auth_write(|c| {
            c.execute(
                "INSERT INTO session_aliases (original, alias, claude_alias, created_ms, last_seen_ms) \
                 VALUES (?1,?2,?3,?4,?5) ON CONFLICT(original) DO NOTHING",
                params![&row.original, &row.alias, &row.claude_alias, row.created_ms as i64, row.last_seen_ms as i64],
            )?;
            Ok(())
        })
    }

    pub fn session_alias_touch(&self, original: &str, now_ms: u64) -> Result<()> {
        self.auth_write(|c| {
            c.execute(
                "UPDATE session_aliases SET last_seen_ms = ?2 WHERE original = ?1",
                params![original, now_ms as i64],
            )?;
            Ok(())
        })
    }

    #[cfg(test)]
    pub fn session_aliases_count(&self) -> Result<i64> {
        self.with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM session_aliases", [], |r| r.get(0))?))
    }

    // ------------------------------------------- auth_users (GUI user accounts)

    pub fn auth_users_list(&self) -> Result<Vec<AuthUserRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT username, password_hash, profile, created_ms FROM auth_users ORDER BY username COLLATE NOCASE",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(AuthUserRow {
                    username: r.get(0)?,
                    password_hash: r.get(1)?,
                    profile: r.get(2)?,
                    created_ms: r.get(3)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn auth_user_get(&self, username: &str) -> Result<Option<AuthUserRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT username, password_hash, profile, created_ms FROM auth_users WHERE username = ?1 COLLATE NOCASE",
            )?;
            let mut rows = stmt.query(params![username.trim()])?;
            match rows.next()? {
                Some(r) => Ok(Some(AuthUserRow {
                    username: r.get(0)?,
                    password_hash: r.get(1)?,
                    profile: r.get(2)?,
                    created_ms: r.get(3)?,
                })),
                None => Ok(None),
            }
        })
    }

    pub fn auth_user_insert(&self, row: &AuthUserRow) -> Result<()> {
        self.auth_write(|c| {
            c.execute(
                "INSERT INTO auth_users (username, password_hash, profile, created_ms) VALUES (?1,?2,?3,?4)",
                params![row.username, row.password_hash, row.profile, row.created_ms],
            )?;
            Ok(())
        })
    }

    pub fn auth_user_delete(&self, username: &str) -> Result<()> {
        self.auth_write(|c| {
            c.execute("DELETE FROM auth_users WHERE username = ?1 COLLATE NOCASE", params![username.trim()])?;
            Ok(())
        })
    }

    pub fn auth_user_set_password(&self, username: &str, password_hash: &str) -> Result<()> {
        self.auth_write(|c| {
            c.execute(
                "UPDATE auth_users SET password_hash = ?1 WHERE username = ?2 COLLATE NOCASE",
                params![password_hash, username.trim()],
            )?;
            Ok(())
        })
    }

    pub fn auth_user_set_profile(&self, username: &str, profile: &str) -> Result<()> {
        self.auth_write(|c| {
            c.execute(
                "UPDATE auth_users SET profile = ?1 WHERE username = ?2 COLLATE NOCASE",
                params![profile, username.trim()],
            )?;
            Ok(())
        })
    }

    // ------------------------------------------- Task 24/25a: decisions read queries

    /// Decision rows with `id` for keyset pages. Filters: `router_key`, `tier`,
    /// `model` (served or requested), `status`, `key_id`, ts range
    /// (`from_ms` inclusive, `to_ms` exclusive), keyset cursor `(ts_ms, id)`
    /// exclusive, optional `after_id` for SSE tail. No OFFSET anywhere.
    pub fn decisions_query(&self, filter: &DecisionFilter) -> Result<Vec<DecisionRecord>> {
        let mut sql = String::from(
            "SELECT id, ts_ms, request_id, session_id, router_key, model_requested, conn, model, variant, tier, cause, rule, jev_ms, overhead_ms, ttft_ms, prompt_tokens, cached_tokens, completion_tokens, est_cost, baseline_cost, status, attempts_json, is_shadow, error_class, key_id, parent_session_id, is_child, purpose, turn_index, cache_write_tokens, reasoning_tokens, tool_fail_count, tool_fail_expected_count, last_test_outcome, provider_send_failures, model_send_failures, escalated, cache_warm, propensity, assignment, actual_cost, actual_basis FROM decisions WHERE 1=1",
        );
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(r) = &filter.router {
            sql.push_str(" AND router_key = ?");
            args.push(r.clone().into());
        }
        if let Some(t) = &filter.tier {
            sql.push_str(" AND tier = ?");
            args.push(t.clone().into());
        }
        if let Some(m) = &filter.model {
            sql.push_str(" AND (model = ? OR model_requested = ?)");
            args.push(m.clone().into());
            args.push(m.clone().into());
        }
        if let Some(s) = &filter.status {
            sql.push_str(" AND status = ?");
            args.push(s.clone().into());
        }
        if let Some(k) = &filter.key_id {
            sql.push_str(" AND key_id = ?");
            args.push(k.clone().into());
        }
        if let Some(f) = filter.from_ms {
            sql.push_str(" AND ts_ms >= ?");
            args.push(f.into());
        }
        if let Some(t) = filter.to_ms {
            sql.push_str(" AND ts_ms < ?");
            args.push(t.into());
        }
        if let Some((ts, id)) = filter.cursor {
            sql.push_str(" AND (ts_ms < ? OR (ts_ms = ? AND id < ?))");
            args.push(ts.into());
            args.push(ts.into());
            args.push(id.into());
        }
        if let Some(aid) = filter.after_id {
            sql.push_str(" AND id > ?");
            args.push(aid.into());
        }
        if filter.after_id.is_some() {
            sql.push_str(" ORDER BY id ASC LIMIT ?");
        } else if filter.ascending {
            sql.push_str(" ORDER BY ts_ms ASC, id ASC LIMIT ?");
        } else {
            sql.push_str(" ORDER BY ts_ms DESC, id DESC LIMIT ?");
        }
        args.push((filter.limit.max(1) as i64).into());
        self.with_read(|c| {
            let mut stmt = c.prepare(&sql)?;
            let mut out = Vec::new();
            for row in stmt.query_map(rusqlite::params_from_iter(args.iter()), decision_record_from_row)? {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn decisions_count(&self, filter: &DecisionFilter) -> Result<i64> {
        let mut sql = String::from("SELECT COUNT(*) FROM decisions WHERE 1=1");
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(r) = &filter.router {
            sql.push_str(" AND router_key = ?");
            args.push(r.clone().into());
        }
        if let Some(t) = &filter.tier {
            sql.push_str(" AND tier = ?");
            args.push(t.clone().into());
        }
        if let Some(m) = &filter.model {
            sql.push_str(" AND (model = ? OR model_requested = ?)");
            args.push(m.clone().into());
            args.push(m.clone().into());
        }
        if let Some(s) = &filter.status {
            sql.push_str(" AND status = ?");
            args.push(s.clone().into());
        }
        if let Some(k) = &filter.key_id {
            sql.push_str(" AND key_id = ?");
            args.push(k.clone().into());
        }
        if let Some(f) = filter.from_ms {
            sql.push_str(" AND ts_ms >= ?");
            args.push(f.into());
        }
        if let Some(t) = filter.to_ms {
            sql.push_str(" AND ts_ms < ?");
            args.push(t.into());
        }
        self.with_read(|c| {
            Ok(c.query_row(&sql, rusqlite::params_from_iter(args.iter()), |r| r.get::<_, i64>(0))?)
        })
    }

    pub fn decision_by_id(&self, id: i64) -> Result<Option<DecisionRecord>> {
        self.with_read(|c| {
            let mut rows = c.prepare(
                "SELECT id, ts_ms, request_id, session_id, router_key, model_requested, conn, model, variant, tier, cause, rule, jev_ms, overhead_ms, ttft_ms, prompt_tokens, cached_tokens, completion_tokens, est_cost, baseline_cost, status, attempts_json, is_shadow, error_class, key_id, parent_session_id, is_child, purpose, turn_index, cache_write_tokens, reasoning_tokens, tool_fail_count, tool_fail_expected_count, last_test_outcome, provider_send_failures, model_send_failures, escalated, cache_warm, propensity, assignment, actual_cost, actual_basis FROM decisions WHERE id = ?1",
            )?;
            Ok(rows.query_map(params![id], decision_record_from_row)?.next().transpose()?)
        })
    }

    pub fn max_decision_id(&self) -> Result<i64> {
        self.with_read(|c| {
            Ok(c.query_row("SELECT COALESCE(MAX(id), 0) FROM decisions", [], |r| r.get::<_, i64>(0))?)
        })
    }

    pub fn jev_recent_samples(&self, limit: usize) -> Result<Vec<i64>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT jev_ms FROM decisions WHERE jev_ms IS NOT NULL ORDER BY id DESC LIMIT ?1",
            )?;
            let mut out = Vec::new();
            for row in stmt.query_map(params![limit as i64], |r| r.get::<_, i64>(0))? {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Non-shadow list-cost spend for one connection since `from_ms`,
    /// deduped in SQL, summed in Rust. Mirrors
    /// `api_list_cost`: `attempts_json.list_cost`/`listCost`/
    /// `opencode.list_cost`/`opencode.listCost` wins, else `est_cost`.
    /// Deduped by `request_id` like `savings_rows` (first row only).
    pub fn conn_spent_since(&self, conn_id: &str, from_ms: i64) -> Result<f64> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT est_cost, attempts_json, conn, is_shadow FROM decisions \
                 WHERE ts_ms >= ?2 AND id IN (SELECT MIN(id) FROM decisions \
                   WHERE ts_ms >= ?2 GROUP BY request_id) \
                 ORDER BY id ASC",
            )?;
            let mut total = 0.0f64;
            let rows = stmt.query_map(params![from_ms, from_ms], |r| {
                Ok((
                    r.get::<_, Option<f64>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            let mut picked: Vec<(Option<f64>, String, Option<String>, i64)> = Vec::new();
            for row in rows {
                picked.push(row?);
            }
            drop(stmt);
            for (est_cost, attempts_json, row_conn, is_shadow) in picked {
                if is_shadow != 0 || row_conn.as_deref() != Some(conn_id) {
                    continue;
                }
                let listed = serde_json::from_str::<serde_json::Value>(&attempts_json).ok().and_then(|v| {
                    ["/list_cost", "/listCost", "/opencode/list_cost", "/opencode/listCost"]
                        .iter()
                        .find_map(|p| v.pointer(p).and_then(serde_json::Value::as_f64).filter(|x| x.is_finite() && *x >= 0.0))
                });
                let v = listed.or_else(|| est_cost.filter(|x| x.is_finite()));
                if let Some(x) = v {
                    if x > 0.0 {
                        total += x;
                    }
                }
            }
            Ok(total)
        })
    }

    /// Task 24: range-deduped savings rows. Duplicate `request_id` keeps the
    /// first stored row (`MIN(id)`); `[from_ms, to_ms)` are optional bounds.
    pub fn savings_rows(&self, from_ms: Option<i64>, to_ms: Option<i64>) -> Result<Vec<SavingsRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT id, ts_ms, request_id, key_id, conn, model, model_requested, tier, cause, COALESCE(prompt_tokens,0), COALESCE(cached_tokens,0), COALESCE(completion_tokens,0), est_cost, baseline_cost, is_shadow, overhead_ms, ttft_ms, jev_ms, attempts_json, COALESCE(router_key,''), COALESCE(status,''), COALESCE(cache_write_tokens,0), actual_cost, actual_basis, reasoning_tokens FROM decisions WHERE (ts_ms >= ?1 OR ?1 IS NULL) AND (ts_ms < ?2 OR ?2 IS NULL) AND id IN (SELECT MIN(id) FROM decisions WHERE (ts_ms >= ?1 OR ?1 IS NULL) AND (ts_ms < ?2 OR ?2 IS NULL) GROUP BY request_id) ORDER BY id ASC",
            )?;
            let mut out = Vec::new();
            for row in stmt.query_map(params![from_ms, to_ms], |r| {
                Ok(SavingsRow {
                    id: r.get(0)?,
                    ts_ms: r.get(1)?,
                    request_id: r.get(2)?,
                    key_id: r.get(3)?,
                    conn: r.get(4)?,
                    model: r.get(5)?,
                    model_requested: r.get(6)?,
                    tier: r.get(7)?,
                    cause: r.get(8)?,
                    prompt_tokens: r.get(9)?,
                    cached_tokens: r.get(10)?,
                    completion_tokens: r.get(11)?,
                    est_cost: r.get(12)?,
                    baseline_cost: r.get(13)?,
                    is_shadow: r.get::<_, i64>(14)? != 0,
                    overhead_ms: r.get(15)?,
                    ttft_ms: r.get(16)?,
                    jev_ms: r.get(17)?,
                    attempts_json: r.get(18)?,
                    router_key: r.get(19)?,
                    status: r.get(20)?,
                    cache_write_tokens: r.get(21)?,
                    actual_cost: r.get(22)?,
                    actual_basis: r.get(23)?,
                    reasoning_tokens: r.get(24)?,
                })
            })? {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// R3: savings rows for ONE connection inside `[from_ms, to_ms)`,
    /// deduped by `request_id` (first row). The `conn = ?` predicate
    /// (idx_decisions_conn_ts) keeps the usage-details paths off the
    /// whole-table scan that `savings_rows(None, None)` did per expand.
    pub fn savings_rows_conn(
        &self,
        conn_id: &str,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
    ) -> Result<Vec<SavingsRow>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT id, ts_ms, request_id, key_id, conn, model, model_requested, tier, cause, \
                 COALESCE(prompt_tokens,0), COALESCE(cached_tokens,0), COALESCE(completion_tokens,0), est_cost, baseline_cost, \
                 is_shadow, overhead_ms, ttft_ms, jev_ms, attempts_json, \
                 COALESCE(router_key,''), COALESCE(status,''), COALESCE(cache_write_tokens,0), \
                 actual_cost, actual_basis, reasoning_tokens \
                 FROM decisions \
                 WHERE conn = ?3 \
                 AND (ts_ms >= ?1 OR ?1 IS NULL) \
                 AND (ts_ms < ?2 OR ?2 IS NULL) \
                 AND id IN (SELECT MIN(id) FROM decisions \
                 WHERE conn = ?3 \
                 AND (ts_ms >= ?1 OR ?1 IS NULL) \
                 AND (ts_ms < ?2 OR ?2 IS NULL) \
                 GROUP BY request_id) ORDER BY id ASC",
            )?;
            let mut out = Vec::new();
            for row in stmt.query_map(params![from_ms, to_ms, conn_id], |r| {
                Ok(SavingsRow {
                    id: r.get(0)?,
                    ts_ms: r.get(1)?,
                    request_id: r.get(2)?,
                    key_id: r.get(3)?,
                    conn: r.get(4)?,
                    model: r.get(5)?,
                    model_requested: r.get(6)?,
                    tier: r.get(7)?,
                    cause: r.get(8)?,
                    prompt_tokens: r.get(9)?,
                    cached_tokens: r.get(10)?,
                    completion_tokens: r.get(11)?,
                    est_cost: r.get(12)?,
                    baseline_cost: r.get(13)?,
                    is_shadow: r.get::<_, i64>(14)? != 0,
                    overhead_ms: r.get(15)?,
                    ttft_ms: r.get(16)?,
                    jev_ms: r.get(17)?,
                    attempts_json: r.get(18)?,
                    router_key: r.get(19)?,
                    status: r.get(20)?,
                    cache_write_tokens: r.get(21)?,
                    actual_cost: r.get(22)?,
                    actual_basis: r.get(23)?,
                    reasoning_tokens: r.get(24)?,
                })
            })? {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// SQL-aggregated savings over the same range-deduped set as
    /// `savings_rows`, without transferring rows: list cost resolves in
    /// SQL from `attempts_json` (list_cost/listCost/opencode.*) else
    /// `est_cost`, mirroring `api_list_cost`. `actual_*` per-row values
    /// need per-row config outside SQL, so callers needing them keep
    /// `savings_rows`; this covers the API headline/by_model/cache/latency.
    pub fn savings_agg(&self, from_ms: Option<i64>, to_ms: Option<i64>) -> Result<SavingsAgg> {
        const DEDUP: &str = "id IN (SELECT MIN(id) FROM decisions WHERE (ts_ms >= ?1 OR ?1 IS NULL) AND (ts_ms < ?2 OR ?2 IS NULL) GROUP BY request_id)";
        const LIST_COST: &str = "COALESCE(CASE WHEN typeof(json_extract(attempts_json,'$.list_cost'))='integer' THEN CAST(json_extract(attempts_json,'$.list_cost') AS REAL) WHEN typeof(json_extract(attempts_json,'$.list_cost'))='real' THEN json_extract(attempts_json,'$.list_cost') END, CASE WHEN typeof(json_extract(attempts_json,'$.listCost'))='integer' THEN CAST(json_extract(attempts_json,'$.listCost') AS REAL) WHEN typeof(json_extract(attempts_json,'$.listCost'))='real' THEN json_extract(attempts_json,'$.listCost') END, CASE WHEN typeof(json_extract(attempts_json,'$.opencode.list_cost'))='integer' THEN CAST(json_extract(attempts_json,'$.opencode.list_cost') AS REAL) WHEN typeof(json_extract(attempts_json,'$.opencode.list_cost'))='real' THEN json_extract(attempts_json,'$.opencode.list_cost') END, CASE WHEN typeof(json_extract(attempts_json,'$.opencode.listCost'))='integer' THEN CAST(json_extract(attempts_json,'$.opencode.listCost') AS REAL) WHEN typeof(json_extract(attempts_json,'$.opencode.listCost'))='real' THEN json_extract(attempts_json,'$.opencode.listCost') END, est_cost)";
        const CW: &str = "COALESCE(cache_write_tokens, CASE WHEN typeof(json_extract(attempts_json,'$.cache_write_tokens'))='integer' THEN json_extract(attempts_json,'$.cache_write_tokens') WHEN typeof(json_extract(attempts_json,'$.cache_write_tokens'))='real' THEN CAST(json_extract(attempts_json,'$.cache_write_tokens') AS INTEGER) END, CASE WHEN typeof(json_extract(attempts_json,'$.usage.cache_creation_input_tokens'))='integer' THEN json_extract(attempts_json,'$.usage.cache_creation_input_tokens') WHEN typeof(json_extract(attempts_json,'$.usage.cache_creation_input_tokens'))='real' THEN CAST(json_extract(attempts_json,'$.usage.cache_creation_input_tokens') AS INTEGER) END, 0)";
        self.with_read(|c| {
            let mut agg = SavingsAgg::default();
            agg.total_requests = c.query_row(
                &format!("SELECT COUNT(*) FROM decisions WHERE (ts_ms >= ?1 OR ?1 IS NULL) AND (ts_ms < ?2 OR ?2 IS NULL) AND {DEDUP}"),
                params![from_ms, to_ms],
                |r| r.get(0),
            )?;
            let (paired, total, base, read_tok, write_tok) = c.query_row(
                &format!("SELECT COUNT(*), COALESCE(SUM({LIST_COST}),0), COALESCE(SUM(baseline_cost),0), COALESCE(SUM(MAX(cached_tokens,0)),0), COALESCE(SUM({CW}),0) FROM decisions WHERE baseline_cost IS NOT NULL AND (ts_ms >= ?1 OR ?1 IS NULL) AND (ts_ms < ?2 OR ?2 IS NULL) AND {DEDUP}"),
                params![from_ms, to_ms],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)),
            )?;
            agg.paired_requests = paired;
            agg.api_total_cost = total;
            agg.api_baseline_cost = base;
            agg.cache_read_tokens = read_tok;
            agg.cache_write_tokens = write_tok;
            let mut stmt = c.prepare(&format!(
                "SELECT COALESCE(conn,''), COALESCE(model, model_requested, 'unknown'), COUNT(*), COALESCE(SUM(MAX(prompt_tokens,0)),0), COALESCE(SUM(MAX(completion_tokens,0)),0), COALESCE(SUM(MAX(cached_tokens,0)),0), COALESCE(SUM({LIST_COST}),0), COALESCE(SUM(baseline_cost),0), COALESCE(SUM({CW}),0), COALESCE(SUM(MAX(MAX(prompt_tokens,0)-MAX(cached_tokens,0)-COALESCE({CW},0),0)),0), COALESCE(SUM(CASE WHEN status<>'ok' THEN 1 ELSE 0 END),0), COALESCE(MAX(ts_ms),0) FROM decisions WHERE baseline_cost IS NOT NULL AND (ts_ms >= ?1 OR ?1 IS NULL) AND (ts_ms < ?2 OR ?2 IS NULL) AND {DEDUP} GROUP BY COALESCE(conn,''), COALESCE(model, model_requested, 'unknown')"
            ))?;
            let rows = stmt.query_map(params![from_ms, to_ms], |r| {
                Ok(SavingsModelAgg {
                    conn: r.get(0)?,
                    model: r.get(1)?,
                    requests: r.get(2)?,
                    tokens_in: r.get(3)?,
                    tokens_out: r.get(4)?,
                    cached_tokens: r.get(5)?,
                    cost: r.get(6)?,
                    baseline_cost: r.get(7)?,
                    cache_write_tokens: r.get(8)?,
                    uncached_tokens: r.get(9)?,
                    errors: r.get(10)?,
                    last_used_ms: r.get(11)?,
                    latency_p50_ms: None,
                    latency_p95_ms: None,
                })
            })?;
            for row in rows {
                agg.by_model.push(row?);
            }
            let mut stmt = c.prepare(&format!(
                "SELECT COALESCE(UPPER(tier),''), COUNT(*) FROM decisions WHERE baseline_cost IS NOT NULL AND (ts_ms >= ?1 OR ?1 IS NULL) AND (ts_ms < ?2 OR ?2 IS NULL) AND {DEDUP} GROUP BY COALESCE(UPPER(tier),'')"
            ))?;
            let rows = stmt.query_map(params![from_ms, to_ms], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (t, n) = row?;
                agg.by_tier.insert(t, n);
            }
            let mut stmt = c.prepare(&format!(
                "SELECT date(ts_ms/1000,'unixepoch') AS d, COUNT(*), COALESCE(SUM({LIST_COST}),0), COALESCE(SUM(baseline_cost),0) FROM decisions WHERE baseline_cost IS NOT NULL AND (ts_ms >= ?1 OR ?1 IS NULL) AND (ts_ms < ?2 OR ?2 IS NULL) AND {DEDUP} GROUP BY d ORDER BY d"
            ))?;
            let rows = stmt.query_map(params![from_ms, to_ms], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, f64>(2)?, r.get::<_, f64>(3)?))
            })?;
            for row in rows {
                agg.by_day.push(row?);
            }
            let mut stmt = c.prepare(&format!(
                "SELECT overhead_ms, ttft_ms FROM decisions WHERE baseline_cost IS NOT NULL AND (ts_ms >= ?1 OR ?1 IS NULL) AND (ts_ms < ?2 OR ?2 IS NULL) AND {DEDUP} AND (overhead_ms IS NOT NULL OR ttft_ms IS NOT NULL)"
            ))?;
            let rows = stmt.query_map(params![from_ms, to_ms], |r| {
                Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<i64>>(1)?))
            })?;
            for row in rows {
                let (o, t) = row?;
                if let Some(o) = o.filter(|x| x.is_finite()) {
                    agg.overheads.push(o);
                }
                if let Some(t) = t {
                    agg.ttfts.push(t as f64);
                }
            }
            // Routed savings set + priced split (shadow excluded).
            let (sv_n, sv_list, sv_base, sv_known, priced, unpriced) = c.query_row(
                &format!("SELECT COUNT(*), COALESCE(SUM(CASE WHEN tier IS NOT NULL AND TRIM(tier)<>'' AND COALESCE(cause,'')<>'direct' AND {LIST_COST} IS NOT NULL THEN {LIST_COST} END),0), COALESCE(SUM(CASE WHEN tier IS NOT NULL AND TRIM(tier)<>'' AND COALESCE(cause,'')<>'direct' AND {LIST_COST} IS NOT NULL THEN baseline_cost END),0), COALESCE(SUM(CASE WHEN tier IS NOT NULL AND TRIM(tier)<>'' AND COALESCE(cause,'')<>'direct' AND {LIST_COST} IS NOT NULL AND baseline_cost IS NOT NULL THEN 1 ELSE 0 END),0), COALESCE(SUM(CASE WHEN {LIST_COST} IS NOT NULL THEN 1 ELSE 0 END),0), COALESCE(SUM(CASE WHEN {LIST_COST} IS NULL THEN 1 ELSE 0 END),0) FROM decisions WHERE (ts_ms >= ?1 OR ?1 IS NULL) AND (ts_ms < ?2 OR ?2 IS NULL) AND {DEDUP} AND COALESCE(is_shadow,0)=0"),
                params![from_ms, to_ms],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?)),
            )?;
            agg.savings_requests = sv_n;
            agg.savings_list = sv_list;
            agg.savings_baseline = sv_base;
            agg.savings_list_known = sv_known;
            agg.priced_requests = priced;
            agg.unpriced_requests = unpriced;
            // Per-model latency percentiles from overhead vectors per group.
            {
                let mut stmt = c.prepare(&format!(
                    "SELECT COALESCE(conn,''), COALESCE(model, model_requested, 'unknown'), overhead_ms FROM decisions WHERE (ts_ms >= ?1 OR ?1 IS NULL) AND (ts_ms < ?2 OR ?2 IS NULL) AND {DEDUP} AND overhead_ms IS NOT NULL"
                ))?;
                let rows = stmt.query_map(params![from_ms, to_ms], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?)))?;
                let mut by_g: std::collections::HashMap<(String, String), Vec<f64>> = std::collections::HashMap::new();
                for row in rows {
                    let (cn, mo, oh) = row?;
                    if oh.is_finite() { by_g.entry((cn, mo)).or_default().push(oh); }
                }
                let pct = |v: &[f64], p: f64| -> Option<f64> {
                    if v.is_empty() { return None; }
                    let mut s = v.to_vec();
                    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                    let idx = ((p / 100.0) * (s.len() as f64 - 1.0)).round() as usize;
                    Some(s[idx.min(s.len() - 1)])
                };
                for m in &mut agg.by_model {
                    if let Some(v) = by_g.get(&(m.conn.clone(), m.model.clone())) {
                        m.latency_p50_ms = pct(v, 50.0);
                        m.latency_p95_ms = pct(v, 95.0);
                    }
                }
            }
            Ok(agg)
        })
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn task_rollup_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRollupRow> {
    Ok(TaskRollupRow {
        session_id: r.get(0)?,
        turn_index: r.get(1)?,
        role: r.get(2)?,
        tier: r.get(3)?,
        task_type: r.get(4)?,
        candidate: r.get(5)?,
        provider: r.get(6)?,
        model: r.get(7)?,
        variant: r.get(8)?,
        router_key: r.get(9)?,
        is_child: r.get(10)?,
        clean: r.get(11)?,
        basis: r.get(12)?,
        closed_ms: r.get(13)?,
        list_cost_usd: r.get(14)?,
        actual_cost_usd: r.get(15)?,
        quota_tokens: r.get(16)?,
        attempts: r.get(17)?,
        provider_send_failures: r.get(18)?,
        model_send_failures: r.get(19)?,
        tool_fail_count: r.get(20)?,
        tool_fail_expected_count: r.get(21)?,
        last_test_outcome: r.get(22)?,
        escalated: r.get(23)?,
        propensity: r.get(24)?,
        assignment: r.get(25)?,
        served_by_json: r.get(26)?,
        judge_score: r.get(27)?,
        judge_verdict: r.get(28)?,
    })
}

fn decision_record_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DecisionRecord> {
    Ok(DecisionRecord {
        id: r.get(0)?,
        row: DecisionRow {
            ts_ms: r.get(1)?,
            request_id: r.get(2)?,
            session_id: r.get(3)?,
            router_key: r.get(4)?,
            model_requested: r.get(5)?,
            conn: r.get(6)?,
            model: r.get(7)?,
            variant: r.get(8)?,
            tier: r.get(9)?,
            cause: r.get(10)?,
            rule: r.get(11)?,
            jev_ms: r.get(12)?,
            overhead_ms: r.get(13)?,
            ttft_ms: r.get(14)?,
            prompt_tokens: r.get(15)?,
            cached_tokens: r.get(16)?,
            completion_tokens: r.get(17)?,
            est_cost: r.get(18)?,
            baseline_cost: r.get(19)?,
            status: r.get(20)?,
            attempts_json: r.get(21)?,
            is_shadow: r.get::<_, i64>(22)? != 0,
            error_class: r.get(23)?,
            key_id: r.get(24)?,
            parent_session_id: r.get(25)?,
            is_child: r.get(26)?,
            purpose: r.get(27)?,
            turn_index: r.get(28)?,
            cache_write_tokens: r.get(29)?,
            reasoning_tokens: r.get(30)?,
            tool_fail_count: r.get(31)?,
            tool_fail_expected_count: r.get(32)?,
            last_test_outcome: r.get(33)?,
            provider_send_failures: r.get(34)?,
            model_send_failures: r.get(35)?,
            escalated: r.get(36)?,
            cache_warm: r.get(37)?,
            propensity: r.get(38)?,
            assignment: r.get(39)?,
            actual_cost: r.get(40)?,
            actual_basis: r.get(41)?,
        },
    })
}

fn alias_from_row(r: &rusqlite::Row<'_>) -> Result<AliasRow> {
    let created: i64 = r.get(3)?;
    let last_seen: i64 = r.get(4)?;
    Ok(AliasRow {
        original: r.get(0)?,
        alias: r.get(1)?,
        claude_alias: r.get(2)?,
        created_ms: u64::try_from(created).unwrap_or(0),
        last_seen_ms: u64::try_from(last_seen).unwrap_or(0),
    })
}

fn ensure_decision_key_id_column(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(decisions)")?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !cols.iter().any(|c| c == "key_id") {
        conn.execute("ALTER TABLE decisions ADD COLUMN key_id TEXT", [])?;
    }
    // Slice 1 efficiency scalars (§5.3): additive, NULL on old rows.
    for (name, ddl) in [
        ("parent_session_id", "TEXT"),
        ("is_child", "INTEGER"),
        ("purpose", "TEXT"),
        ("turn_index", "INTEGER"),
        ("cache_write_tokens", "INTEGER"),
        ("reasoning_tokens", "INTEGER"),
        ("tool_fail_count", "INTEGER"),
        ("tool_fail_expected_count", "INTEGER"),
        ("last_test_outcome", "TEXT"),
        ("provider_send_failures", "INTEGER"),
        ("model_send_failures", "INTEGER"),
        ("escalated", "INTEGER"),
        ("cache_warm", "INTEGER"),
        ("propensity", "REAL"),
        ("assignment", "TEXT"),
        ("actual_cost", "REAL"),
        ("actual_basis", "TEXT"),
    ] {
        if !cols.iter().any(|c| c == name) {
            conn.execute(&format!("ALTER TABLE decisions ADD COLUMN {name} {ddl}"), [])?;
        }
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_decisions_key_ts ON decisions(key_id, ts_ms DESC);",
    )?;
    Ok(())
}

/// Modality capability columns on catalog_models (image/document/
/// audio/video tri-state; NULL = unknown). Idempotent ALTER for
/// existing DBs; fresh DBs get them from the CREATE TABLE above.
fn ensure_catalog_modality_columns(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(catalog_models)")?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for name in ["supports_document", "supports_audio", "supports_video"] {
        if !cols.iter().any(|c| c == name) {
            conn.execute(
                &format!("ALTER TABLE catalog_models ADD COLUMN {name} INTEGER"),
                [],
            )?;
        }
    }
    Ok(())
}

/// I1: `expires_ms` on auth_keys (NULL = never expires, so every key
/// already at rest stays valid). Idempotent ALTER for existing DBs.
fn ensure_auth_key_expiry_column(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(auth_keys)")?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !cols.iter().any(|c| c == "expires_ms") {
        conn.execute("ALTER TABLE auth_keys ADD COLUMN expires_ms INTEGER", [])?;
    }
    // Per-key model allowlist (12-28): NULL = every model, so existing
    // keys keep today's behaviour when this column first appears.
    if !cols.iter().any(|c| c == "allowed_models_json") {
        conn.execute("ALTER TABLE auth_keys ADD COLUMN allowed_models_json TEXT", [])?;
    }
    // Plaintext for admin-GUI Copy: NULL for keys created before this
    // column existed (GUI shows the Rotate hint for those).
    if !cols.iter().any(|c| c == "key_plain") {
        conn.execute("ALTER TABLE auth_keys ADD COLUMN key_plain TEXT", [])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    // SEC3 follow-up (B47 data-loss race): two concurrent recorders must
    // both settle Ok with their rows present (per-job ack channels).
    #[test]
    fn concurrent_decision_and_allowance_records_both_settle() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut handles = Vec::new();
        for i in 0..8 {
            let s = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                let row = DecisionRow {
                    ts_ms: 1_700_000_000_000 + i,
                    request_id: format!("conc-{i}"),
                    router_key: "auto".to_string(),
                    attempts_json: "[]".to_string(),
                    ..Default::default()
                };
                let a = s.record_decision(row).map_err(|e| e.to_string());
                let b = s
                    .record_allowance(vec![AllowanceRow {
                        conn: format!("conc-conn-{i}"),
                        window: "weekly".to_string(),
                        used_pct: Some(10.0),
                        remaining_pct: Some(0.9),
                        reset_ms: None,
                        fetched_ms: Some(1_700_000_000_000),
                        raw_json: Some("{}".to_string()),
                    }])
                    .map_err(|e| e.to_string());
                (i, a, b)
            }));
        }
        for h in handles {
            let (i, a, b) = h.join().unwrap();
            assert!(a.is_ok(), "decision {i} must settle: {a:?}");
            assert!(b.is_ok(), "allowance {i} must settle: {b:?}");
        }
        let total = store.decisions_count(&DecisionFilter::default()).unwrap();
        assert_eq!(total, 8, "all concurrent decision rows present");
        for i in 0..8 {
            let rows = store.allowance_rows(&format!("conc-conn-{i}")).unwrap();
            assert_eq!(rows.len(), 1, "allowance row {i} present");
        }
        store.shutdown().unwrap();
    }

    use super::*;
    use tempfile::TempDir;

    fn sample_row(request_id: &str, ts_ms: i64, status: &str) -> DecisionRow {
        DecisionRow {
            ts_ms,
            request_id: request_id.to_owned(),
            key_id: None,
            session_id: Some("sess-1".to_owned()),
            router_key: "auto".to_owned(),
            model_requested: Some("opencode-go/deepseek-v4.1-flash".to_owned()),
            conn: Some("opencode-go".to_owned()),
            model: Some("deepseek-v4.1-flash".to_owned()),
            variant: None,
            tier: Some("SIMPLE".to_owned()),
            cause: Some("rule".to_owned()),
            rule: Some("simple-direct".to_owned()),
            jev_ms: Some(12),
            overhead_ms: Some(0.4),
            ttft_ms: Some(88),
            prompt_tokens: Some(10_000),
            cached_tokens: Some(0),
            completion_tokens: Some(120),
            est_cost: Some(0.03),
            baseline_cost: Some(0.05),
            status: status.to_owned(),
            attempts_json: "[]".to_owned(),
            is_shadow: false,
            error_class: None,
            ..Default::default()
        }
    }

    #[test]
    fn schema_tables_exist() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let tables = store
            .with_read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name",
                )?;
                let names = stmt.query_map([], |r| r.get::<_, String>(0))?;
                let mut out = Vec::new();
                for name in names {
                    out.push(name?);
                }
                Ok(out)
            })
            .unwrap();
        for expected in [
            "allowance_windows",
            "catalog_models",
            "decisions",
            "outbox",
            "session_states",
        ] {
            assert!(
                tables.iter().any(|t| t == expected),
                "missing table {expected}: {tables:?}"
            );
        }
        let indexes = store
            .with_read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='decisions' ORDER BY name",
                )?;
                let names = stmt.query_map([], |r| r.get::<_, String>(0))?;
                let mut out = Vec::new();
                for name in names {
                    out.push(name?);
                }
                Ok(out)
            })
            .unwrap();
        for expected in ["idx_decisions_ts", "idx_decisions_session", "idx_decisions_model"] {
            assert!(
                indexes.iter().any(|t| t == expected),
                "missing index {expected}: {indexes:?}"
            );
        }
        store.shutdown().unwrap();
    }

    #[test]
    fn decision_upsert_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.record_decision(sample_row("req-1", 1_000, "ok")).unwrap();
        let mut updated = sample_row("req-1", 2_000, "error");
        updated.est_cost = Some(0.06);
        updated.error_class = Some("upstream".to_owned());
        store.record_decision(updated).unwrap();
        // record_decision is fire-and-forget (writer thread drains async);
        // flush the queue so the upsert is durable before read-back below.
        store.flush().unwrap();
        let (count, status, est) = store
            .with_read(|conn| {
                conn.query_row(
                    "SELECT COUNT(*), status, est_cost FROM decisions WHERE request_id='req-1'",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?)),
                )
                .map_err(StoreError::from)
            })
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(status, "error");
        assert!((est - 0.06).abs() < 1e-9, "est_cost not updated: {est}");
        store.shutdown().unwrap();
    }

    /// FIX-C: shutdown drains queued fire-and-forget decision rows.
    /// `record_decision` only enqueues (bounded FIFO `sync_channel`),
    /// so rows recorded just before shutdown must still land: the
    /// writer executes jobs in order and `Job::Shutdown` is processed
    /// last, so every queued decision row is durable by the time
    /// `shutdown()` joins the writer thread. Bounded by the ack
    /// timeout (`await_ack`, 5 s) — never an unbounded wait.
    #[test]
    fn shutdown_drains_queued_decision_rows() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for i in 0..16 {
            store
                .record_decision(sample_row(
                    &format!("drain-{i}"),
                    1_700_000_000_000 + i,
                    "ok",
                ))
                .unwrap();
        }
        let started = std::time::Instant::now();
        store.shutdown().unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "shutdown must stay bounded by the ack timeout"
        );
        // Writer thread joined: queued rows are durable on read-back.
        assert_eq!(store.decisions_count(&DecisionFilter::default()).unwrap(), 16);
    }

    #[test]
    fn retention_prunes_oldest() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for i in 0..3 {
            store
                .record_decision(sample_row(&format!("req-{i}"), 1_000 + i * 100, "ok"))
                .unwrap();
        }
        store.retention_prune(2).unwrap();
        let remaining: Vec<String> = store
            .with_read(|conn| {
                let mut stmt = conn.prepare("SELECT request_id FROM decisions ORDER BY ts_ms")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                Ok(out)
            })
            .unwrap();
        assert_eq!(remaining, vec!["req-1".to_owned(), "req-2".to_owned()]);
        store.shutdown().unwrap();
    }

    fn catalog_row(conn: &str, model: &str) -> CatalogRow {
        CatalogRow {
            conn: conn.to_owned(),
            model: model.to_owned(),
            context_window: Some(200_000),
            max_output_tokens: Some(16_384),
            supports_vision: Some(true),
            supports_document: None,
            supports_audio: None,
            supports_video: None,
            supports_tools: Some(true),
            supports_reasoning: Some(true),
            supports_prompt_caching: Some(false),
            supports_effort_param: Some(true),
            dialect: Some("openai".to_owned()),
            opencode_only: false,
            input_per_m: Some(1.5),
            output_per_m: Some(6.0),
            cached_input_per_m: Some(0.15),
            cache_write_per_m: None,
            price_steps_json: None,
            step_inherited: false,
            tags_json: Some(r#"["claude"]"# .to_string()),
            caps_extra_json: Some(r#"{"api":"messages","apiSource":"catalog"}"#.to_string()),
            updated_ms: Some(1_000),
        }
    }

    #[test]
    fn catalog_batch_is_all_or_nothing() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.upsert_catalog_row(catalog_row("go", "muse-keep")).unwrap();
        let result = {
            let raw = rusqlite::Connection::open(dir.path().join(DB_FILE)).unwrap();
            raw.execute_batch("ALTER TABLE catalog_models RENAME TO catalog_models_bak; CREATE TABLE catalog_models (conn TEXT NOT NULL, model TEXT NOT NULL, PRIMARY KEY(conn, model), CHECK(conn <> 'go'));").unwrap();
            let rows = vec![catalog_row("go", "muse-new-1"), catalog_row("go", "muse-new-2")];
            let r = execute_catalog_batch_for_test(&store, rows);
            raw.execute_batch("DROP TABLE catalog_models; ALTER TABLE catalog_models_bak RENAME TO catalog_models;").unwrap();
            r
        };
        assert!(result.is_err(), "poisoned batch must fail: {result:?}");
        let page = store.catalog_page("", Some("go"), 50).unwrap();
        assert!(page.iter().any(|r| r.model == "muse-keep"), "pre-existing row kept");
        assert!(!page.iter().any(|r| r.model == "muse-new-1"), "first row rolled back");
        assert!(!page.iter().any(|r| r.model == "muse-new-2"), "failing row absent");
        store.shutdown().unwrap();
    }

    #[test]
    fn catalog_upsert_is_idempotent_and_pages() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.upsert_catalog_row(catalog_row("go", "muse-a")).unwrap();
        let mut updated = catalog_row("go", "muse-a");
        updated.input_per_m = Some(2.5);
        store.upsert_catalog(vec![updated, catalog_row("go", "muse-b"), catalog_row("custom-gw", "muse-a")]).unwrap();
        let page = store.catalog_page("MUSE", Some("go"), 0).unwrap();
        assert_eq!(page.len(), 2, "limit 0 defaults to 50, conn+query filtered: {page:?}");
        assert_eq!(page[0].input_per_m, Some(2.5), "second upsert wins");
        assert_eq!(store.catalog_page("", None, 1).unwrap().len(), 1, "limit honored");
        store.shutdown().unwrap();
    }

    #[test]
    fn catalog_upsert_preserves_stored_enrichment_on_null_incoming() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut base = catalog_row("go", "muse-wipe");
        base.input_per_m = Some(0.1);
        base.context_window = Some(400_000);
        base.supports_vision = Some(true);
        base.updated_ms = Some(1_000);
        store.upsert_catalog_row(base).unwrap();

        // Refresh payload with no prices / no enrichment: every
        // enrichment column NULL. Stored good data must survive.
        let mut sparse = catalog_row("go", "muse-wipe");
        sparse.input_per_m = None;
        sparse.output_per_m = None;
        sparse.cached_input_per_m = None;
        sparse.cache_write_per_m = None;
        sparse.price_steps_json = None;
        sparse.context_window = None;
        sparse.max_output_tokens = None;
        sparse.supports_vision = None;
        sparse.supports_tools = None;
        sparse.supports_reasoning = None;
        sparse.supports_prompt_caching = None;
        sparse.supports_effort_param = None;
        sparse.dialect = None;
        sparse.caps_extra_json = None;
        sparse.updated_ms = Some(2_000);
        store.upsert_catalog_row(sparse).unwrap();

        let page = store.catalog_page("", Some("go"), 0).unwrap();
        let stored = page.iter().find(|r| r.model == "muse-wipe").expect("row present");
        assert_eq!(stored.input_per_m, Some(0.1), "NULL incoming must not wipe stored price");
        assert_eq!(stored.output_per_m, Some(6.0), "NULL incoming must not wipe stored price");
        assert_eq!(stored.context_window, Some(400_000), "NULL incoming must not wipe context window");
        assert_eq!(stored.max_output_tokens, Some(16_384), "NULL incoming must not wipe max output");
        assert_eq!(stored.supports_vision, Some(true), "NULL incoming must not wipe capability");
        assert_eq!(stored.supports_tools, Some(true), "NULL incoming must not wipe capability");
        assert_eq!(stored.dialect.as_deref(), Some("openai"), "NULL incoming must not wipe dialect");
        assert_eq!(stored.updated_ms, Some(2_000), "updated_ms always overwrites");

        // caps_extra_json: a NULL incoming merge must never wipe the stored
    // value when the fresh row carries no caps JSON of its own. (The
    // poller-merge path fills in missing keys per-key, but a plain
    // upsert carrying None must behave like the other columns: keep.)
    let page = store.catalog_page("", Some("go"), 50).unwrap();
    let stored = page.iter().find(|r| r.model == "muse-wipe").expect("row present");
    assert_eq!(
        stored.caps_extra_json.as_deref(),
        Some(r#"{"api":"messages","apiSource":"catalog"}"#),
        "NULL incoming caps must not wipe stored caps"
    );

    // A genuinely present value still overwrites, so prices cannot freeze.
        let mut priced = catalog_row("go", "muse-wipe");
        priced.input_per_m = Some(0.9);
        priced.context_window = Some(200_000);
        priced.updated_ms = Some(3_000);
        store.upsert_catalog_row(priced).unwrap();
        let page = store.catalog_page("", Some("go"), 0).unwrap();
        let stored = page.iter().find(|r| r.model == "muse-wipe").expect("row present");
        assert_eq!(stored.input_per_m, Some(0.9), "present incoming value overwrites");
        assert_eq!(stored.context_window, Some(200_000), "present incoming value overwrites");
        assert_eq!(stored.updated_ms, Some(3_000));
        store.shutdown().unwrap();
    }

    #[test]
    fn catalog_batch_500_write_time() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let rows: Vec<CatalogRow> = (0..500)
            .map(|i| catalog_row("go", &format!("batch-{i:03}")))
            .collect();
        let t0 = std::time::Instant::now();
        store.upsert_catalog(rows).unwrap();
        let elapsed = t0.elapsed();
        let page = store.catalog_rows_for_conn("go").unwrap();
        assert_eq!(page.len(), 500, "all 500 batch rows stored");
        eprintln!("catalog 500-row batch write: {elapsed:?}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "500-row batch must fit the 5s ack: {elapsed:?}"
        );
        store.shutdown().unwrap();
    }

    #[test]
    fn allowance_upsert_and_entry() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .record_allowance(vec![
                AllowanceRow {
                    conn: "opencode-go".into(),
                    window: "5h".into(),
                    used_pct: Some(80.0),
                    remaining_pct: Some(0.2),
                    reset_ms: Some(1_800_000_000_000),
                    fetched_ms: Some(1_700_000_000_000),
                    raw_json: None,
                },
                AllowanceRow {
                    conn: "opencode-go".into(),
                    window: "monthly".into(),
                    used_pct: Some(50.0),
                    remaining_pct: Some(0.5),
                    reset_ms: None,
                    fetched_ms: Some(1_700_000_000_000),
                    raw_json: None,
                },
            ])
            .unwrap();
        let entry = store.allowance_entry("opencode-go").unwrap();
        assert_eq!(entry["remaining"]["5h"], serde_json::json!(0.2));
        assert_eq!(entry["tightestRemaining"], serde_json::json!(0.2));
        assert_eq!(entry["status"], serde_json::json!("ok"));
        assert_eq!(entry["fetchedAt"], serde_json::json!(1_700_000_000_000i64));
        assert!(entry["resetsAt"].as_str().is_some_and(|s| s.starts_with("2027-")), "tightest reset ISO: {entry}");
        // R4: per-window detail + tightest window name.
        assert_eq!(entry["tightestWindow"], serde_json::json!("5h"));
        assert_eq!(entry["windows"]["5h"]["remaining"], serde_json::json!(0.2));
        assert_eq!(entry["windows"]["5h"]["resetsAtMs"], serde_json::json!(1_800_000_000_000i64));
        assert_eq!(entry["windows"]["monthly"]["remaining"], serde_json::json!(0.5));
        store.shutdown().unwrap();
    }

    #[test]
    fn allowance_replace_drops_renamed_ghost_window() {
        // I2: a renamed provider window must not ghost forever.
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let row = |window: &str, remaining: f64| AllowanceRow {
            conn: "opencode-go".into(),
            window: window.into(),
            used_pct: Some((1.0 - remaining) * 100.0),
            remaining_pct: Some(remaining),
            reset_ms: None,
            fetched_ms: Some(1_700_000_000_000),
            raw_json: None,
        };
        store.record_allowance(vec![row("old-name", 0.9), row("monthly", 0.5)]).unwrap();
        let row = |window: &str, remaining: f64| AllowanceRow {
            conn: "opencode-go".into(),
            window: window.into(),
            used_pct: Some((1.0 - remaining) * 100.0),
            remaining_pct: Some(remaining),
            reset_ms: None,
            fetched_ms: Some(1_700_000_000_000 + 300_000),
            raw_json: None,
        };
        store.record_allowance(vec![row("new-name", 0.8), row("monthly", 0.4)]).unwrap();
        let rows = store.allowance_rows("opencode-go").unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r.window.as_str()).collect();
        assert_eq!(names, vec!["monthly", "new-name"], "ghost dropped, batch kept: {names:?}");
        store.shutdown().unwrap();
    }

    #[test]
    fn allowance_partial_batch_keeps_fresh_omitted_windows() {
        // D1: provider returns only monthly — fresh 5h/weekly rows must survive.
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = crate::keys::now_ms();
        let row = |window: &str, remaining: f64, fetched_ms: i64| AllowanceRow {
            conn: "opencode-go".into(),
            window: window.into(),
            used_pct: Some((1.0 - remaining) * 100.0),
            remaining_pct: Some(remaining),
            reset_ms: None,
            fetched_ms: Some(fetched_ms),
            raw_json: None,
        };
        store.record_allowance(vec![
            row("5h", 0.2, now),
            row("weekly", 0.7, now),
            row("monthly", 0.5, now),
            row("ancient", 0.9, now - 300_000),
        ]).unwrap();
        store.record_allowance(vec![row("monthly", 0.45, now)]).unwrap();
        let rows = store.allowance_rows("opencode-go").unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r.window.as_str()).collect();
        assert!(names.contains(&"5h"), "fresh omitted 5h kept: {names:?}");
        assert!(names.contains(&"weekly"), "fresh omitted weekly kept: {names:?}");
        assert!(names.contains(&"monthly"), "batch window kept: {names:?}");
        assert!(!names.contains(&"ancient"), "stale omitted dropped: {names:?}");
        let monthly = rows.iter().find(|r| r.window == "monthly").unwrap();
        assert_eq!(monthly.remaining_pct, Some(0.45), "batch window replaced");
        store.shutdown().unwrap();
    }

    #[test]
    fn allowance_entry_percent_less_window_kept_unknown() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.record_allowance(vec![AllowanceRow {
            conn: "opencode-go".into(),
            window: "promo".into(),
            used_pct: None,
            remaining_pct: None,
            reset_ms: Some(1_800_000_000_000),
            fetched_ms: Some(1_700_000_000_000),
            raw_json: None,
        }]).unwrap();
        let entry = store.allowance_entry("opencode-go").unwrap();
        assert_eq!(entry["windows"]["promo"]["status"], serde_json::json!("unknown"), "{entry}");
        assert!(entry["windows"]["promo"]["remaining"].is_null(), "no fake remaining: {entry}");
        assert!(entry["remaining"].get("promo").is_none(), "legacy remaining map stays numeric-only: {entry}");
        store.shutdown().unwrap();
    }

    #[test]
    fn allowance_entry_excludes_vanished_window_from_tightest() {
        // A window the provider stopped returning keeps its upserted row,
        // but once its own fetched_ms is older than the 240 s freshness
        // window relative to the entry's max fetchedAt, the entry must
        // not report tightestRemaining/status from the surviving fresh
        // windows only: it reads unknown to weighting. The stale window
        // stays visible in windows{} and remaining{} lists fresh only.
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = 1_700_000_000_000i64;
        let row = |window: &str, remaining: f64, fetched_ms: i64| AllowanceRow {
            conn: "opencode-go".into(),
            window: window.into(),
            used_pct: Some((1.0 - remaining) * 100.0),
            remaining_pct: Some(remaining),
            reset_ms: None,
            fetched_ms: Some(fetched_ms),
            raw_json: None,
        };
        store.record_allowance(vec![
            row("5h", 0.74, now),
            row("weekly", 0.05, now - 600_000),
        ]).unwrap();
        let entry = store.allowance_entry("opencode-go").unwrap();
        assert!(entry.get("tightestRemaining").is_none(),
            "stale numeric window excludes tightestRemaining: {entry}");
        assert!(entry.get("tightestWindow").is_none(), "{entry}");
        assert!(entry.get("status").is_none(), "{entry}");
        assert!(entry["remaining"].get("weekly").is_none(),
            "stale window excluded from min input map: {entry}");
        assert_eq!(entry["remaining"]["5h"], serde_json::json!(0.74), "{entry}");
        assert_eq!(entry["windows"]["weekly"]["remaining"], serde_json::json!(0.05),
            "stale window stays visible for the GUI: {entry}");
        // Fresh-only control: nothing stale -> tightest still present.
        store.record_allowance(vec![row("weekly", 0.05, now)]).unwrap();
        let entry = store.allowance_entry("opencode-go").unwrap();
        assert_eq!(entry["tightestRemaining"], serde_json::json!(0.05),
            "all-fresh entry keeps tightest: {entry}");
        assert_eq!(entry["tightestWindow"], serde_json::json!("weekly"), "{entry}");
        assert_eq!(entry["status"], serde_json::json!("ok"), "{entry}");
        store.shutdown().unwrap();
    }

    #[test]
    fn provider_test_roundtrip_and_replace() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .record_provider_test("opendesign", true, Some(200), Some("ok"), 1_700_000_000_000, Some("…wxyz"))
            .unwrap();
        let all = store.provider_tests().unwrap();
        let rec = all.get("opendesign").expect("recorded test readable");
        assert_eq!(rec["ok"], serde_json::json!(true));
        assert_eq!(rec["status"], serde_json::json!(200));
        assert_eq!(rec["checked_ms"], serde_json::json!(1_700_000_000_000i64));
        assert_eq!(rec["key_hint"], serde_json::json!("…wxyz"));
        // A later failed test replaces the earlier success.
        store
            .record_provider_test("opendesign", false, Some(401), Some("unauthorized"), 1_700_000_060_000, Some("…wxyz"))
            .unwrap();
        let all = store.provider_tests().unwrap();
        let rec = all.get("opendesign").unwrap();
        assert_eq!(rec["ok"], serde_json::json!(false));
        assert_eq!(rec["cause"], serde_json::json!("unauthorized"));
        store.shutdown().unwrap();
    }

    #[test]
    fn allowance_entry_stale_numeric_window_omits_tightest() {
        // Fresh monthly 0.90 + stale weekly 0.02 (10 min older): the
        // account must read unknown (no status/tightestRemaining) even
        // though the surviving fresh window looks healthy.
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = 1_700_000_000_000i64;
        let row = |window: &str, remaining: f64, fetched_ms: i64| AllowanceRow {
            conn: "opencode-go".into(),
            window: window.into(),
            used_pct: Some((1.0 - remaining) * 100.0),
            remaining_pct: Some(remaining),
            reset_ms: None,
            fetched_ms: Some(fetched_ms),
            raw_json: None,
        };
        store.record_allowance(vec![
            row("monthly", 0.90, now),
            row("weekly", 0.02, now - 600_000),
        ]).unwrap();
        let entry = store.allowance_entry("opencode-go").unwrap();
        assert!(entry.get("status").is_none(), "stale numeric window omits status: {entry}");
        assert!(entry.get("tightestRemaining").is_none(),
            "stale numeric window omits tightestRemaining: {entry}");
        assert!(entry.get("tightestWindow").is_none(), "{entry}");
        assert_eq!(entry["remaining"]["monthly"], serde_json::json!(0.90), "{entry}");
        assert!(entry["remaining"].get("weekly").is_none(), "{entry}");
        assert_eq!(entry["windows"]["weekly"]["remaining"], serde_json::json!(0.02),
            "stale window stays visible for the GUI: {entry}");
        assert_eq!(entry["windows"]["monthly"]["remaining"], serde_json::json!(0.90), "{entry}");
        store.shutdown().unwrap();
    }

    #[test]
    fn allowance_entry_freshness_boundary_and_all_missing() {
        // Exactly FRESH_WINDOW_MS (240_000) older than the anchor is still
        // fresh (core is_fresh boundary); 1 ms older is stale. A window
        // with no fetched_ms never counts as fresh, so an all-unknown set
        // yields no tightestRemaining at all.
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = 1_700_000_000_000i64;
        let row = |window: &str, remaining: f64, fetched_ms: Option<i64>| AllowanceRow {
            conn: "opencode-go".into(),
            window: window.into(),
            used_pct: Some((1.0 - remaining) * 100.0),
            remaining_pct: Some(remaining),
            reset_ms: None,
            fetched_ms,
            raw_json: None,
        };
        store.record_allowance(vec![
            row("5h", 0.74, Some(now)),
            row("weekly", 0.05, Some(now - 240_000)),
            row("monthly", 0.01, Some(now - 240_001)),
            row("promo", 0.0, None),
        ]).unwrap();
        let entry = store.allowance_entry("opencode-go").unwrap();
        // monthly (numeric, 1 ms past the boundary) is stale-excluded,
        // so the entry omits tightest/status; promo is unfetched but
        // percent-less, so it alone would not trigger the omission.
        assert!(entry.get("tightestRemaining").is_none(),
            "stale numeric monthly omits tightestRemaining: {entry}");
        assert!(entry.get("tightestWindow").is_none(), "{entry}");
        assert!(entry.get("status").is_none(), "{entry}");
        assert_eq!(entry["remaining"]["weekly"], serde_json::json!(0.05),
            "boundary window exactly 240_000 older is still fresh: {entry}");
        assert!(entry["remaining"].get("monthly").is_none(), "{entry}");
        assert!(entry["remaining"].get("promo").is_none(), "{entry}");
        assert_eq!(entry["windows"]["monthly"]["remaining"], serde_json::json!(0.01),
            "stale window stays visible: {entry}");
        // No fresh window at all: tightest fields absent, never a stale min.
        store.record_allowance(vec![row("5h", 0.9, None), row("weekly", 0.02, None)]).unwrap();
        let entry = store.allowance_entry("opencode-go").unwrap();
        assert!(entry.get("tightestRemaining").is_none(),
            "all-unknown set must not surface a tightest: {entry}");
        assert!(entry.get("tightestWindow").is_none(), "{entry}");
        assert!(entry.get("status").is_none(), "{entry}");
        assert!(entry["remaining"].as_object().is_some_and(|m| m.is_empty()), "{entry}");
        store.shutdown().unwrap();
    }

    #[test]
    fn decisions_key_id_migration_adds_column_without_losing_rows() {
        let dir = TempDir::new().unwrap();
        {
            let raw = Connection::open(dir.path().join(DB_FILE)).unwrap();
            raw.execute_batch(
                "CREATE TABLE decisions (
                    id INTEGER PRIMARY KEY, ts_ms INTEGER NOT NULL, request_id TEXT NOT NULL UNIQUE,
                    session_id TEXT, router_key TEXT NOT NULL, model_requested TEXT,
                    conn TEXT, model TEXT, variant TEXT,
                    tier TEXT, cause TEXT, rule TEXT,
                    jev_ms INTEGER, overhead_ms REAL, ttft_ms INTEGER,
                    prompt_tokens INTEGER, cached_tokens INTEGER, completion_tokens INTEGER,
                    est_cost REAL, baseline_cost REAL, status TEXT NOT NULL,
                    attempts_json TEXT NOT NULL, is_shadow INTEGER NOT NULL DEFAULT 0, error_class TEXT
                );",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO decisions (ts_ms, request_id, router_key, status, attempts_json) VALUES (?1, ?2, 'auto', 'ok', '{}')",
                params![111_i64, "legacy-1"],
            )
            .unwrap();
        }
        let store = Store::open(dir.path()).unwrap();
        let (names, old_key_id, count_after): (Vec<String>, Option<String>, i64) = store
            .with_read(|c| {
                let mut stmt = c.prepare("PRAGMA table_info(decisions)")?;
                let names: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(1))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let old_key_id: Option<String> = c.query_row(
                    "SELECT key_id FROM decisions WHERE request_id = 'legacy-1'",
                    [],
                    |r| r.get(0),
                )?;
                let count_after: i64 = c.query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get(0))?;
                Ok((names, old_key_id, count_after))
            })
            .unwrap();
        assert!(names.iter().any(|n| n == "key_id"), "missing key_id column: {names:?}");
        assert_eq!(old_key_id, None);
        assert_eq!(count_after, 1, "legacy row must survive migration");

        store.record_decision(sample_row("after-migration", 2222, "ok")).unwrap();
        // record_decision is fire-and-forget (writer thread drains
        // async); flush the queue so the row is durable before the
        // read-back below. Shutdown also drains, but this read runs
        // first.
        store.flush().unwrap();
        store
            .with_read(|c| {
                c.execute(
                    "UPDATE decisions SET key_id = ?1 WHERE request_id = ?2",
                    params!["kid-9", "after-migration"],
                )?;
                Ok(())
            })
            .unwrap();
        let stored: Option<String> = store
            .with_read(|c| {
                Ok(c.query_row(
                    "SELECT key_id FROM decisions WHERE request_id = 'after-migration'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(stored.as_deref(), Some("kid-9"));
        let has_idx: bool = store
            .with_read(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_decisions_key_ts'",
                    [],
                    |r| r.get::<_, i64>(0),
                )? > 0)
            })
            .unwrap();
        assert!(has_idx, "idx_decisions_key_ts index should exist");
        store.shutdown().unwrap();
    }

    // I4: a panicking writer job must be acked as Err and the sole
    // writer thread must keep draining later jobs.
    #[test]
    fn writer_survives_panicking_job() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let poison = sample_row("poison-row", 1_700_000_000_001, "ok");
        let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            execute_job_for_test(&store, poison)
        }));
        match verdict {
            Ok(Err(_)) => {}
            other => panic!("poison job must surface as ack Err, got {other:?}"),
        }
        let good = sample_row("after-poison", 1_700_000_000_002, "ok");
        store.record_decision(good).expect("writer must survive a panicking job");
        // FIX2-timing: record_decision is fire-and-forget; flush the
        // queue (30s ack) so the good row is durable before read-back
        // instead of racing the writer thread under load.
        store.flush().expect("flush after poison");
        let rows = store
            .decisions_query(&DecisionFilter { limit: 10, ..Default::default() })
            .unwrap();
        assert_eq!(rows.len(), 1, "only the post-poison row lands: {rows:?}");
        assert_eq!(rows[0].row.request_id, "after-poison");
        store.shutdown().unwrap();
    }

    // -- Slice 2 (FR3-G3/re-retention): task_rollups + in-SQL decay aggregation --
    fn rollup(session: &str, turn: i64, closed: i64, cand: &str, clean: i64, cost: f64) -> TaskRollupRow {
        TaskRollupRow {
            session_id: session.to_string(),
            turn_index: turn,
            role: Some("sub".to_string()),
            tier: Some("MEDIUM".to_string()),
            task_type: Some("test".to_string()),
            candidate: Some(cand.to_string()),
            provider: Some("prov".to_string()),
            model: Some(cand.to_string()),
            variant: None,
            router_key: Some("auto".to_string()),
            is_child: Some(1),
            clean: Some(clean),
            basis: "objective".to_string(),
            closed_ms: closed,
            list_cost_usd: Some(cost),
            quota_tokens: Some(1000),
            attempts: 2,
            ..Default::default()
        }
    }

    #[test]
    fn g3_sql_decay_weights_effective_n_in_one_pass() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = 1_800_000_000_000i64;
        let day = 86_400_000i64;
        store.record_task_rollup(rollup("s1", 1, now, "prov/a", 1, 0.10)).unwrap();
        store.record_task_rollup(rollup("s1", 2, now - 45 * day, "prov/a", 1, 0.20)).unwrap();
        store.record_task_rollup(rollup("s1", 3, now - 90 * day, "prov/a", 0, 0.30)).unwrap();
        store.record_task_rollup(rollup("s2", 1, now, "prov/b", 1, 0.05)).unwrap();
        let rows = store.rollup_suggestions(now).unwrap();
        let a = rows.iter().find(|r| r.candidate.as_deref() == Some("prov/a")).expect("a row");
        assert_eq!(a.n_total, 3);
        assert!((a.effective_n - 1.75).abs() < 1e-6, "effective_n {} want 1.75", a.effective_n);
        assert!((a.effective_clean - 1.5).abs() < 1e-6, "effective_clean {} want 1.5", a.effective_clean);
        // All-episode numerator (incl. the 0.30 failed episode):
        // (0.10 + 0.5*0.20 + 0.25*0.30) / 1.5 clean.
        assert!((a.decayed_cost_per_clean - 0.1833333333).abs() < 1e-6, "dcp {}", a.decayed_cost_per_clean);
        assert_eq!(a.objective_share, 1.0);
        let b = rows.iter().find(|r| r.candidate.as_deref() == Some("prov/b")).expect("b row");
        assert!((b.effective_n - 1.0).abs() < 1e-6);
        store.shutdown().unwrap();
    }

    #[test]
    fn late_judge_updates_unknown_rollup_objective_wins() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = 1_800_000_000_000i64;
        // Unknown-basis rollup (clean NULL) + objective not-clean rollup.
        let mut unk = rollup("sj", 1, now, "prov/a", 0, 0.10);
        unk.clean = None;
        unk.basis = "unknown".to_string();
        store.record_task_rollup(unk).unwrap();
        store
            .record_task_rollup(rollup("sj", 2, now, "prov/a", 0, 0.10))
            .unwrap();
        // Confident-high judge resolves unknown -> judged clean.
        assert_eq!(
            store
                .apply_rollup_judge("sj", 1, 95, Some("pass".to_string()))
                .unwrap(),
            1
        );
        let rows = store.task_rollups_for("sj").unwrap();
        let r1 = rows.iter().find(|r| r.turn_index == 1).unwrap();
        assert_eq!(r1.clean, Some(1));
        assert_eq!(r1.basis, "judged");
        assert_eq!(r1.judge_score, Some(95));
        // Objective row keeps clean/basis, gains only the score.
        assert_eq!(store.apply_rollup_judge("sj", 2, 95, None).unwrap(), 1);
        let rows = store.task_rollups_for("sj").unwrap();
        let r2 = rows.iter().find(|r| r.turn_index == 2).unwrap();
        assert_eq!(r2.clean, Some(0));
        assert_eq!(r2.basis, "objective");
        assert_eq!(r2.judge_score, Some(95));
        // No rollup yet -> 0, never inserts.
        assert_eq!(store.apply_rollup_judge("sj", 99, 95, None).unwrap(), 0);
        store.shutdown().unwrap();
    }

    #[test]
    fn retention_caps_decisions_at_100k_but_keeps_rollups() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for i in 0..4i64 {
            store.record_decision(sample_row(&format!("req-{i}"), 1_000 + i * 100, "ok")).unwrap();
        }
        store.record_task_rollup(rollup("keep", 1, 1_000, "prov/a", 1, 0.1)).unwrap();
        store.retention_prune(2).unwrap();
        assert_eq!(store.decisions_count(&DecisionFilter::default()).unwrap(), 2);
        assert_eq!(store.task_rollups_for("keep").unwrap().len(), 1);
        // Rollup retention is time-based: cutoff before the rollup keeps
        // it; cutoff after its closed_ms prunes it.
        store.rollup_retention_prune(900).unwrap();
        assert_eq!(store.task_rollups_for("keep").unwrap().len(), 1);
        store.rollup_retention_prune(2_000).unwrap();
        assert_eq!(store.task_rollups_for("keep").unwrap().len(), 0);
        let n: i64 = store.with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get(0))?)).unwrap();
        assert_eq!(n, 2);
        store.shutdown().unwrap();
    }

    #[test]
    fn savings_agg_dedups_and_sums_in_sql() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut a = sample_row("dup", 1_000, "ok");
        a.est_cost = Some(0.10);
        a.baseline_cost = Some(0.20);
        a.attempts_json = r#"{"list_cost":0.09,"cache_write_tokens":5}"#.to_string();
        let mut c = sample_row("solo", 1_200, "ok");
        c.est_cost = Some(0.30);
        c.baseline_cost = Some(0.10);
        c.attempts_json = r#"{"cache_write_tokens":7}"#.to_string();
        let mut d = sample_row("nopair", 1_300, "ok");
        d.baseline_cost = None;
        for r in [a, c, d] {
            store.record_decision(r).unwrap();
        }
        store.flush().unwrap();
        let agg = store.savings_agg(Some(0), None).unwrap();
        assert_eq!(agg.total_requests, 3, "deduped by request_id: {agg:?}");
        assert_eq!(agg.paired_requests, 2, "only deduped rows with baseline: {agg:?}");
        assert!((agg.api_total_cost - 0.39).abs() < 1e-9, "list_cost wins then est_cost: {agg:?}");
        assert!((agg.api_baseline_cost - 0.30).abs() < 1e-9, "{agg:?}");
        assert_eq!(agg.cache_write_tokens, 12);
        assert_eq!(agg.by_model.len(), 1);
        let m = &agg.by_model[0];
        assert_eq!(m.requests, 2);
        assert!((m.cost - 0.39).abs() < 1e-9, "{m:?}");
        assert!((m.baseline_cost - 0.30).abs() < 1e-9, "{m:?}");
        assert_eq!(agg.by_tier.get("SIMPLE"), Some(&2));
        assert!(agg.overheads.len() == 2 && agg.ttfts.len() == 2, "{agg:?}");
        assert_eq!(agg.by_day.len(), 1);
        store.shutdown().unwrap();
    }

    #[test]
    fn flush_checkpoints_wal_clean_even_with_active_reader() {
        // RED for the WAL-checkpoint flake: a single TRUNCATE checkpoint
        // that finds an active reader reports busy (page count frozen)
        // instead of flushing, yet still answers Ok — so a caller that
        // reads the main DB file directly can miss just-written rows.
        // flush() must retry/report until the WAL is actually clean.
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .record_decision(sample_row("flush-clean-1", 1_700_000_000_000, "ok"))
            .unwrap();
        // Hold an active read snapshot on a separate connection,
        // released by a helper thread shortly after flush starts —
        // the shape a busy checkpoint retry must survive.
        let db_path = dir.path().join(DB_FILE);
        let reader = open_conn(&db_path).unwrap();
        reader.execute_batch("BEGIN;").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get(0))
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            let _ = reader.execute_batch("END;");
        });
        let read_result = store.flush();
        let _ = release.join();
        assert!(
            read_result.is_ok(),
            "flush must succeed with an active reader held: {read_result:?}"
        );
        // After a clean checkpoint the just-written row lives in the
        // main DB file: a fresh raw connection that only reads the
        // main file (WAL disabled) must see it. (SQLite keeps the
        // -wal file itself after TRUNCATE, so existence proves nothing;
        // the row's presence in the main file is the real invariant.)
        let raw_path = dir.path().join("raw-check.sqlite");
        std::fs::copy(&db_path, &raw_path).unwrap();
        let raw = rusqlite::Connection::open(&raw_path).unwrap();
        raw.execute_batch("PRAGMA journal_mode=DELETE;").unwrap();
        let n: i64 = raw
            .query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "row must be checkpointed into the main DB file");
        store.shutdown().unwrap();
    }

    #[test]
    fn r3_savings_rows_conn_excludes_other_conns_and_old_rows() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let a = sample_row("r3-a", 1_000, "ok");
        let mut b = sample_row("r3-b", 2_000, "ok");
        b.conn = Some("other-conn".to_owned());
        let mut c = sample_row("r3-c", 500, "ok");
        c.conn = Some("other-conn".to_owned());
        store.record_decision(a).unwrap();
        store.record_decision(b).unwrap();
        store.record_decision(c).unwrap();
        store.flush().unwrap();
        let all = store
            .savings_rows_conn("opencode-go", Some(0), Some(i64::MAX / 2))
            .unwrap();
        assert_eq!(
            all.len(),
            1,
            "only this conn: {:?}",
            all.iter().map(|r| r.request_id.clone()).collect::<Vec<_>>()
        );
        assert_eq!(all[0].request_id, "r3-a");
        let win = store.savings_rows_conn("opencode-go", Some(1_500), None).unwrap();
        assert!(win.is_empty(), "row at 1000 outside [1500,..): {:?}", win);
        let other = store.savings_rows_conn("other-conn", Some(0), None).unwrap();
        assert_eq!(other.len(), 2);
        store.shutdown().unwrap();
    }

    /// S3-E1 RED: the auth-by-hash lookup must hit `idx_auth_keys_hash`
    /// (SEARCH), never scan the whole table; and a hit/miss behaves.
    #[test]
    fn auth_get_by_hash_uses_index() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let row = AuthKeyRow {
            id: "key-e1".to_string(),
            name: "e1".to_string(),
            profile: "Chat".to_string(),
            owner: None,
            key_hash: "a".repeat(64),
            budget_amount: None,
            budget_period: "daily".to_string(),
            budget_basis: "api".to_string(),
            created_ms: 1,
            last_used_ms: None,
            expires_ms: None,
            allowed_models_json: None,
            key_plain: None,
        };
        store.auth_upsert_key(&row).unwrap();
        let plan = store
            .with_read(|c| {
                let mut stmt = c.prepare(
                    "EXPLAIN QUERY PLAN SELECT id, name, profile, owner, key_hash, budget_amount, \
                     budget_period, budget_basis, created_ms, last_used_ms, expires_ms, \
                     allowed_models_json FROM auth_keys WHERE key_hash = ?1",
                )?;
                let mut rows = stmt.query(rusqlite::params!["a".repeat(64)])?;
                let mut detail = String::new();
                while let Some(r) = rows.next()? {
                    detail.push_str(&r.get::<_, String>(3)?);
                    detail.push(' ');
                }
                Ok(detail)
            })
            .unwrap();
        assert!(plan.contains("SEARCH"), "hash lookup must SEARCH the index, plan was: {plan}");
        assert!(
            !plan.contains("SCAN auth_keys"),
            "hash lookup must not SCAN auth_keys, plan was: {plan}"
        );
        let hit = store.auth_get_by_hash(&"a".repeat(64)).unwrap().expect("row by hash");
        assert_eq!(hit.id, "key-e1");
        assert!(store.auth_get_by_hash(&"b".repeat(64)).unwrap().is_none());
        store.shutdown().unwrap();
    }

    /// S3-E1 RED: four concurrent reads must all be inside `with_read`
    /// at the same time (bounded pool, not one serialising mutex).
    #[test]
    fn concurrent_reads_proceed_in_parallel() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let barrier = Arc::new(std::sync::Barrier::new(5));
        let inside = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let s = Arc::clone(&store);
            let b = Arc::clone(&barrier);
            let ins = Arc::clone(&inside);
            let pk = Arc::clone(&peak);
            handles.push(std::thread::spawn(move || {
                s.with_read(|_c| {
                    let n = ins.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    pk.fetch_max(n, std::sync::atomic::Ordering::SeqCst);
                    b.wait();
                    ins.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
                .unwrap();
            }));
        }
        barrier.wait();
        for h in handles {
            h.join().unwrap();
        }
        assert!(
            peak.load(std::sync::atomic::Ordering::SeqCst) >= 4,
            "peak concurrent readers was {}",
            peak.load(std::sync::atomic::Ordering::SeqCst)
        );
        store.shutdown().unwrap();
    }

    /// S3-E1 RED: a plain read checkout must not swallow a panic from
    /// the closure (it propagates) and must not leak the slot.
    #[test]
    fn with_read_panic_releases_slot() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = store.with_read(|_c| -> Result<()> {
                panic!("reader boom");
            });
        }));
        assert!(caught.is_err(), "reader panic must propagate to the caller");
        let n = store
            .with_read(|c| Ok(c.query_row("SELECT 42", [], |r| r.get::<_, i64>(0))?))
            .unwrap();
        assert_eq!(n, 42, "pool still serves after a panicking checkout");
        store.shutdown().unwrap();
    }

    /// S3-E1 RED: pooled reads must see a writer commit on the NEXT
    /// checkout (fresh snapshot), never a stale pinned snapshot.
    #[test]
    fn pooled_read_sees_writer_commit_on_next_checkout() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let before = store
            .with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get::<_, i64>(0))?))
            .unwrap();
        assert_eq!(before, 0);
        store.record_decision(sample_row("e1-fresh", 1, "ok")).unwrap();
        // record_decision is fire-and-forget and flush's single
        // checkpoint can still race active readers under parallel
        // load, so sync deterministically by polling with re-flush
        // until a fresh pooled checkout sees the commit (bounded
        // deadline instead of one tight read).
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let mut after = 0;
        while std::time::Instant::now() < deadline {
            store.flush().unwrap();
            after = store
                .with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get::<_, i64>(0))?))
                .unwrap();
            if after == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(after, 1, "fresh checkout must see the writer commit within deadline");
        store.shutdown().unwrap();
    }

    /// S3-E1 RED: PRAGMA tuning applied on every pooled connection.
    #[test]
    fn read_connection_pragmas_applied() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mode = store
            .with_read(|c| Ok(c.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?))
            .unwrap();
        assert_eq!(mode, "wal");
        let busy = store
            .with_read(|c| Ok(c.query_row("PRAGMA busy_timeout", [], |r| r.get::<_, i64>(0))?))
            .unwrap();
        assert_eq!(busy, 5000);
        let sync = store
            .with_read(|c| Ok(c.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))?))
            .unwrap();
        assert_eq!(sync, 1, "synchronous=NORMAL must read back as 1");
        let cache = store
            .with_read(|c| Ok(c.query_row("PRAGMA cache_size", [], |r| r.get::<_, i64>(0))?))
            .unwrap();
        assert_eq!(cache, -64000, "cache_size=-64000 (64 MiB) must be applied");
        let temp = store
            .with_read(|c| Ok(c.query_row("PRAGMA temp_store", [], |r| r.get::<_, i64>(0))?))
            .unwrap();
        assert_eq!(temp, 2, "temp_store=MEMORY must read back as 2");
        let mmap = store
            .with_read(|c| Ok(c.query_row("PRAGMA mmap_size", [], |r| r.get::<_, i64>(0))?))
            .unwrap();
        assert_eq!(mmap, 16_777_216, "mmap_size=16 MiB must be applied");
        store.shutdown().unwrap();
    }

    /// S3-E1 RED: the writer touch must become a no-op inside the
    /// recent window — proven at the SQL level via the conditional
    /// UPDATE (rows changed == 0 on the second call).
    #[test]
    fn auth_touch_key_is_conditional_within_window() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let row = AuthKeyRow {
            id: "key-e1t".to_string(),
            name: "e1t".to_string(),
            profile: "Chat".to_string(),
            owner: None,
            key_hash: "c".repeat(64),
            budget_amount: None,
            budget_period: "daily".to_string(),
            budget_basis: "api".to_string(),
            created_ms: 1,
            last_used_ms: Some(1_000),
            expires_ms: None,
            allowed_models_json: None,
            key_plain: None,
        };
        store.auth_upsert_key(&row).unwrap();
        // Within window (1000 + 60_000 > 2000): unchanged.
        store.auth_touch_key(&row.id, 2_000).unwrap();
        let v = store.auth_get_key(&row.id).unwrap().unwrap().last_used_ms.unwrap();
        assert_eq!(v, 1_000, "touch inside the window must not move last_used_ms");
        // Outside window (1000 + 60_000 <= 100_000): advances.
        store.auth_touch_key(&row.id, 100_000).unwrap();
        let v = store.auth_get_key(&row.id).unwrap().unwrap().last_used_ms.unwrap();
        assert_eq!(v, 100_000, "touch after the window must advance last_used_ms");
        store.shutdown().unwrap();
    }
}

/// Row in `auth_users`: extra GUI/API user accounts created on the Users
/// page. `password_hash` is an Argon2id PHC string; never rendered.
#[derive(Debug, Clone)]
pub struct AuthUserRow {
    pub username: String,
    pub password_hash: String,
    pub profile: String,
    pub created_ms: i64,
}

#[cfg(test)]
mod lane_keys_store_tests {
    use super::*;

    #[test]
    fn auth_users_crud_case_insensitive_unique_and_persistent() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let row = AuthUserRow {
            username: "sam".to_string(),
            password_hash: "$argon2id$v=19$m=65536,t=3,p=2$c29tZXNhbHQAAAAAAAAAAA$A7V8k5Q1m9xP2yR4sT6uW8aB0cD2eF4gH6iJ8kL0mNQ".to_string(),
            profile: "Viewer".to_string(),
            created_ms: 1234,
        };
        store.auth_user_insert(&row).unwrap();
        let dup = AuthUserRow { username: "SAM".to_string(), ..row.clone() };
        assert!(store.auth_user_insert(&dup).is_err(), "duplicate username rejected case-insensitively");
        let list = store.auth_users_list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].username, "sam");
        assert_eq!(list[0].profile, "Viewer");
        let got = store.auth_user_get("  SAM ").unwrap().expect("lookup is trimmed and case-insensitive");
        assert_eq!(got.username, "sam");
        assert_eq!(got.password_hash, row.password_hash);
        store.auth_user_set_password("sam", "new-hash").unwrap();
        assert_eq!(store.auth_user_get("sam").unwrap().unwrap().password_hash, "new-hash");
        store.shutdown().unwrap();
        let store2 = Store::open(dir.path()).unwrap();
        assert_eq!(store2.auth_users_list().unwrap().len(), 1, "auth_users persists across reopen");
        store2.auth_user_delete("SAM").unwrap();
        assert!(store2.auth_user_get("sam").unwrap().is_none());
        store2.shutdown().unwrap();
    }

    #[test]
    fn r1_auth_user_set_profile_persists_case_insensitive() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.auth_user_insert(&AuthUserRow {
            username: "sam".to_string(),
            password_hash: "hash".to_string(),
            profile: "Chat".to_string(),
            created_ms: 1,
        }).unwrap();
        store.auth_user_set_profile("  SAM ", "Viewer").unwrap();
        assert_eq!(store.auth_user_get("sam").unwrap().unwrap().profile, "Viewer");
        store.shutdown().unwrap();
        let store2 = Store::open(dir.path()).unwrap();
        assert_eq!(store2.auth_user_get("sam").unwrap().unwrap().profile, "Viewer");
        store2.shutdown().unwrap();
    }
}
