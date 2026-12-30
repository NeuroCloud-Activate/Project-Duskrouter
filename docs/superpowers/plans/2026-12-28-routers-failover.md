# Routers Failover + Activity Logging Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Put failover for decision/judge and transcription/speech routing under three Routers tabs, with automatic 60 s failover of dead targets, and record useful Activity details for audio and decision (System One) calls.

**Architecture:** Add ordered `duskrouter.jevFallbacks` config consumed by one shared judge-target resolver, a shared process-wide rest tracker used by the internal judge client, the System One active-judge path and audio chains. Move the old Models > Decision models content to a new Routers > Decisions tab, add a Routers > Transcription & speech tab, and extend audio/System One activity rows with candidate attempts, selection rule, latency and token-free presentation.

**Tech Stack:** Rust (axum, askama, reqwest, rusqlite), vanilla JS/CSS assets, node source-string tests, cargo tests.

**Spec:** `docs/superpowers/specs/2026-12-28-routers-failover-design.md`

## Global Constraints

- Shared workspace `C:\Users\<user>\Project-Duskrouter`; uncommitted work already exists. No commits, branches, worktrees, pushes, PRs, containers, or live config edits during implementation (live validation task uses only a throwaway instance). Never use PowerShell to rewrite source files; use the edit tool. Preserve every other uncommitted change.
- Work is out-of-root for lean-ctx: `ctx_compose` refuses it; use native read/grep/edit/shell and say so. Memory search (`tools.memory`) first for each worker.
- Judge cooldown and audio cooldown are both 60 seconds, shared across requests in one process. Config/connection-unavailable errors never rest a candidate.
- Stored secrets/keys never enter config.json, logs, HTML, errors, or activity attempts. Judge state/questions/answers and upstream audio bodies never enter activity rows.
- Models catalog: grouping is opt-in per user rule (OpenRouter models are not grouped with anything else by default; combined only when the existing grouping rules group them via `grouping::grouped_keys`). Ungrouped rows use exact `(connection, full model id)` identity with their own providers, prices and exact-member usage; grouped rows union providers, take min prices and sum member usage. Rows with no live provider label are dropped; `:batch` model ids are skipped at catalog ingestion, treated as catalog-ineligible, forced ineligible as routing candidates (`catalog::candidate_for_row`, `failover::candidate_eligible` via one shared `is_batch_model`) and filtered from `build_model_list_full`; Providers cells are plain body-font text (no `<code>`/mono wrapper).
- No `window.location.reload()` in new save paths; autosave saves stay in place and preserve scroll/open sections.
- Counts/copy rules: active judge is primary; `duskrouter.jevFallbacks` max 8 entries; fallback provider enum `local-judge | openrouter | opencode-zen`; model max 200 chars, no `#`, non-blank; name max 80 chars. Rule codes: `audio-first`, `audio-fallback`, `audio-pinned`, `systemone-active`, `systemone-model`, `systemone-fallback`.
- Test commands (use a worker-specific `CARGO_TARGET_DIR` under `C:\Users\<user>\AppData\Local\Temp\opencode\`):
  - Rust focused: `$env:PATH = "$env:USERPROFILE\.cargo\bin;" + $env:PATH; $env:CARGO_TARGET_DIR = "<worker>\target"; cargo test -p duskrouter-server --release --lib <filter>`
  - JS: `node --check crates/server/assets/app.js`; run each `crates/server/assets/*.test.cjs` except pre-existing jsdom `grid-detail-search.test.cjs`.
- No git commit steps: end every task with its stated verification commands and report results.

## Review Focus

1. A local/custom `jevApiKey` reaching OpenRouter or Zen when a judge fallback runs — expected: each fallback uses only its own provider key; missing key makes target unavailable, never cross-sent.
2. A resting target staying skipped past 60 s or a missing-connection error poisoning a candidate after config is fixed — expected: automatic retry after 60 s, config errors never rest.
3. Moving Decision models content to Routers breaks judge autosave, in-place refresh, open details, scroll retention, old links or redirects — expected: same forms/IDs work at `/gui/routers?tab=decisions`, old `/gui/models?tab=decision` 303s there.
4. Audio explicit full-ref pinning, resting skips and all-resting fail-fast change normal success/status codes or record misleading attempts — expected: pin still single-candidate, all-resting fails fast with stored error class and row, existing audio clients unaffected.
5. Activity row view mishandles old stored attempts shapes or changes chat token/semantics — expected: old rows render as before; only audio/System One rows use new chain/latency/rule/token presentation.
6. Models catalog key mismatch, batch rows or provider typography — expected: provider-prefixed (`org/model`) rows show their attached providers and API price; rows without a configured provider never list; `:batch` rows vanish from ingestion/list/routing; Providers text uses the same body font as other text cells.
7. Phone table scroll — expected: every grid scrolls horizontally without the sticky first column covering scrolled cells.
8. Navigation spacing (iPad/tablet) — expected: top-bar items keep their natural widths with clear gaps (no icon/text overlap or shrunk links at ~1024–1366 px); brand/header and page content share the same gutter; nav link/tab spacing uses the shared space tokens consistently across breakpoints; no horizontal page scroll bake-in.

## Execution Waves (maximum safe parallelism)

Dependencies and shared files decide the waves; same-file owners run in sequence, disjoint files launch together.

**Mandatory per-wave gate (no exceptions):** after every wave's implementers report, dispatch one fresh read-only `final-reviewer` per task in that wave concurrently, on explicit model `litellm-gateway/opencode-go/muse-ember-1.1`. Reviewers must *check functionality firsthand*, not trust the implementer report or just skim the diff:
- Read the task section here + relevant spec section, then inspect the actual changed files/hunks.
- Run the task's focused test commands fresh in a worker-specific `CARGO_TARGET_DIR` (or node tests) and compare counts/output against the report.
- Exercise observable behavior where the task has a runnable surface: render the route via throwaway server/test client and assert markup/text/JSON; call the handler/function with success and failure inputs; use a throwaway local mock upstream where failover/cooldown is involved; for UI/JS tasks run `node --check`, the asset test suite, and a headless/browser or scripted DOM check where feasible (report explicitly if a check only static-read was possible).
- For every acceptance criterion in the task, record evidence (file:line, command + output, or HTTP/render snippet) and a verdict: `pass`, or findings with severity + exact location + repro/evidence.
- No live port 4141, no project volume, no commits/branches/worktrees; reviewers never edit files.

**Gate rule:** do not launch the next wave until every reviewer for the current wave reports `pass`. If a reviewer returns findings, send them to a fresh implementer (disjoint-slice fixers in parallel only when their files are disjoint, otherwise one fixer carries all findings for that file), then a fresh `re-reviewer` per affected task with a `Re-review reason: <finding, fix, seam>` line verifying each fix by test/behavior, and only then open the next wave. Independent slices of the next wave stay unlaunched until the gate passes (user requirement: a reviewer actually checks each wave's functionality before moving on).

- **Wave 1 (parallel):** Task 1 (`jevFallbacks`) + Task 11 (Models catalog fixes) — disjoint files. Gate reviewers: 2 (one per task).
- **Wave 2 (3 parallel, disjoint files):** Task 2 (rest tracker, judge target resolver: `rest.rs`, `lib.rs`, `api.rs`) — depends on Task 1's `JevFallback`; Task 12 (tier summary text refresh after router autosave: `gui.rs` `routers_save_post`, `app.js`) — after Task 11 releases `gui.rs`; Task 13 (navigation spacing/iPad top bar and consistent GUI spacing: `enhance.css`/`app.css` + new `nav-spacing.test.cjs`, no `gui.rs`/templates) — runs before Task 7's `enhance.css` edits. Gate reviewers: 3 concurrent (one per task; Task 2 resolver/tracker tests, Task 12 autosave JSON summaries + JS helper test, Task 13 CSS rule/behavior checks at tablet + phone widths + rendered nav/cascade check).
- **Wave 3 (4 parallel, disjoint files):** Task 3 (internal judge failover: `jev.rs`, `api.rs`, `proxy.rs`), Task 4 (`systemone.rs`), Task 5 (`audio.rs`), Task 7 (Routers tabs/template move/table scroll: templates + `gui.rs`). Gate reviewers: 4 concurrent (one per task; run mock-upstream failover/rest checks and rendered-route/scroll checks).
- **Wave 4:** Task 6 (Activity row view in `gui.rs`) — after Tasks 4 & 5. Gate reviewer: 1 (feed stored audio/System One attempt shapes and verify rendered rows/filters/latency/tokens).
- **Wave 5:** Task 8 (Decisions fallback UI + status text: `routers_decisions.html`, `gui.rs`, `app.js`) — after Tasks 3 & 7. Gate reviewer: 1 (render Decisions tab + test autosave persistence/validation/status text + JS helpers).
- **Wave 6:** Task 9 (Audio tab UI + save: `routers_audio.html`, `gui.rs`, `app.js`) — after Task 8 (shares `gui.rs`/`app.js`). Gate reviewer: 1 (render both cards/options, POST validation/persistence, JS helper tests).
- **Wave 7 (validation):** Task 10 full gate + throwaway live validation; then concurrent final reviewers across all risk lenses (one per lens, read-only), each running the checks needed for its lens rather than only reading diffs.

---

### Task 1: `jevFallbacks` config schema, validation, fingerprint

**Files:**
- Modify: `crates/server/src/config_store.rs`
- Modify: `crates/server/src/lib.rs` (`engine_fingerprint`, ~line 180)
- Test: same files (`#[cfg(test)] mod tests`)

**Interfaces:**
- Produces: `pub struct JevFallback { pub provider: String, pub model: String, pub name: String }` (derive `Debug, Clone, PartialEq, Eq, Default`); `pub const MAX_JEV_FALLBACKS: usize = 8;`; `DuskRouterSettings.jev_fallbacks: Vec<JevFallback>` default empty.
- Produces: `pub fn parse_jev_fallbacks(raw: Option<&Value>) -> Result<Vec<JevFallback>, String>` (absent/null/empty array => empty vec; error messages start `duskrouter.jevFallbacks:`).

- [ ] **Step 1: Write failing tests** in `config_store.rs`:
  - `jev_fallbacks_parse_and_defaults`: empty config => `jev_fallbacks.is_empty()`; valid array with all three providers and optional names parses in order; single-provider entry without `name` yields empty name; sibling `duskrouter` keys preserved after runtime build.
  - `jev_fallbacks_reject_bad_shapes`: non-array, non-object entry, unknown provider, case/space provider (`"OpenRouter"`), blank model, model >200 chars, model containing `#`, name >80 chars, 9 entries, all rejected with `duskrouter.jevFallbacks` in error text.
  - `engine_fingerprint_tracks_jev_fallbacks`: adding/changing/reordering fallbacks changes `AppState::engine_fingerprint`; equal arrays keep same fingerprint.
- [ ] **Step 2: Run tests and confirm fail** with the Rust focused command filter `jev_fallbacks` / `engine_fingerprint_tracks_jev_fallbacks`.
- [ ] **Step 3: Implement** `JevFallback`, parser/validator (exact bounds from Global Constraints; provider must equal one of the three lowercase enum values), add field/default filling in `DuskRouterSettings` + runtime parse (`build_runtime` / settings extraction near `jevFallbackTier`), call validation from the existing config validator beside audio/JEV validation so `build_runtime` rejects bad config, and add `"jevFallbacks"` to `engine_fingerprint`'s `duskrouter` object.
- [ ] **Step 4: Run tests to verify pass** (same filters), then run `cargo test -p duskrouter-server --release --lib config_store` and report counts.

---

### Task 2: Shared rest tracker, judge target resolution, local endpoint helper

**Files:**
- Create: `crates/server/src/rest.rs`; add `pub mod rest;` in `crates/server/src/lib.rs`.
- Modify: `crates/server/src/decision_models.rs` (add `local_judge_endpoint_url`)
- Modify: `crates/server/src/jev.rs` (add `judge_url_for`, `JevModelTarget`, `JevFallbackConn`, `resolve_fallback_targets`, extend `JevClientConfig` with `fallbacks`; move URL shaping from `systemone.rs`)
- Modify: `crates/server/src/systemone.rs` (call `crate::jev::judge_url_for`)
- Modify: `crates/server/src/api.rs` (`jev_client_config`, `jev_client_config_for`: gather connections + keys and fill `fallbacks`)
- Test: `rest.rs`, `jev.rs`, `decision_models.rs`, `api.rs` test modules

**Interfaces:**
- Produces `rest.rs`:
  ```rust
  pub const REST_TTL: Duration = Duration::from_secs(60);
  pub struct RestTracker { /* Mutex<HashMap<String, (Instant /*until*/, Option<String> /*reason*/)>> */ }
  impl RestTracker {
      pub const fn new() -> Self;
      pub fn is_resting_at(&self, key: &str, now: Instant) -> bool;
      pub fn mark_at(&self, key: &str, now: Instant, ttl: Duration);
      pub fn clear(&self, key: &str);
      pub fn is_resting(&self, key: &str) -> bool; // now = Instant::now()
      pub fn mark(&self, key: &str);             // ttl = REST_TTL
      pub fn mark_reason(&self, key: &str, reason: &str); // mark + remember error class
      pub fn reason(&self, key: &str) -> Option<String>;  // stored reason while resting (audio all-resting)
      pub fn clear_all(&self);                   // tests/tools
  }
  pub static JEV_REST: RestTracker = RestTracker::new(); // shared by internal judge + System One
  pub fn target_rest_key(url: &str, model: &str) -> String; // "{url trimmed of trailing /}|{model}"
  pub fn fallback_conns_from_doc(doc: &Value, key_for: &dyn Fn(&str) -> Option<String>) -> Vec<JevFallbackConn>;
  ```
  `target_rest_key` is the canonical shared identity so the internal judge and System One active-alias path mark/skip the same resting target. `fallback_conns_from_doc` builds one `JevFallbackConn` per `duskrouter.connections` entry (id, `ConnectionKind::parse(type)`, base URL configured `baseUrl`/`base_url` or `connection_defaults` base, key from `key_for(id)`), shared by `api.rs` and `systemone.rs` so cloud-resolved bases agree.
- Produces `decision_models::local_judge_endpoint_url(settings: &DuskRouterSettings) -> Option<String>`: OpenRouter active provider => `Some(DEFAULT_JEV_URL)`; otherwise `settings.jev_url` when non-empty and the same URL passes the local-listing derivation rule (`local_judge_listing_url_for_url` returns Some), else None. Keep `local_judge_listing_url` in parity.
- Produces `jev::judge_url_for(conn_type: &str, base: &str) -> String` (move existing `systemone.rs` function unchanged; systemone delegates).
- Produces:
  ```rust
  #[derive(Clone)]
  pub struct JevFallbackConn { pub id: String, pub kind: ConnectionKind, pub base_url: String, pub api_key: Option<String> }
  #[derive(Clone)]
  pub struct JevModelTarget {
      pub provider: JevProvider, pub conn: String, pub conn_type: String,
      pub url: String, // final POST URL (already shaped with judge_url_for / endpoint rules)
      pub model: String, pub api_key: Option<String>,
      pub name: String, pub allow_remote: bool,
  }
  impl JevModelTarget { pub fn identity(&self) -> String; } // target_rest_key(&self.url, &self.model)
  pub struct JevClientConfig { /* existing fields */ pub fallbacks: Vec<JevModelTarget> }
  pub fn resolve_fallback_targets(settings: &DuskRouterSettings, active_provider: JevProvider, explicit_jev_key: Option<&str>, conns: &[JevFallbackConn]) -> Vec<JevModelTarget>;
  ```
  Resolution rules: local-judge => provider `Shim`, endpoint `local_judge_endpoint_url(settings)` (skip if None; store final POST URL), key = `explicit_jev_key` only when active provider is not OpenRouter, conn `"local-judge"`, conn_type `active_provider.as_str()`, allow_remote false; openrouter => first OpenRouter connection sorted by id, provider `OpenRouter`, url = `judge_url_for("openrouter", base)` (final decisions POST URL), key = that conn's key (only use explicit_jev_key when active provider is OpenRouter and no conn key), allow_remote true; opencode-zen => first Zen connection sorted by id, provider `Custom`, url `judge_url_for("opencode-zen", base)`, key that conn's key, allow_remote true. Skip unavailable kinds; preserve saved order; de-dupe by `identity()` (keep first).
- `JevClientConfig::default()` adds empty fallbacks.

- [ ] **Step 1: Write failing tests**:
  - `rest_tracker_marks_skips_and_expires`: mark at t0 with 60 s; resting at t0+59; not resting at t0+60; clear removes; `mark_at` with shorter ttl expired at boundary; `mark_reason`/`reason` returns stored class only while resting and clears after expiry.
  - `local_judge_endpoint_matches_listing_rule`: shim with `/v1/systemone` URL returns same; OpenRouter active returns default judge URL; empty/custom non-derivable returns None.
  - `resolve_fallback_targets_keys_and_order`: fixtures with local, OR and Zen connections in non-sorted insertion order pick first sorted id per kind, shape Zen URL via `judge_url_for`, preserve config order; local fallback gets explicit key only when active provider Shim/Custom; OR fallback never receives a local-session `jevApiKey` when active provider is Shim and OR conn has no key (skipped unavailable); OR fallback uses explicit key only when active provider OpenRouter; Zen fallback uses Zen conn key only; missing Zen connection drops that entry; duplicate entries collapse; saved fallback for uncallable provider does not call another provider.
  - `api_jev_client_config_fills_fallbacks`: state/svc fixture with stored keys + config produces expected `fallbacks` order/urls/keys, without exposing keys elsewhere.
- [ ] **Step 2: Run tests; confirm compile/test failures** for missing types.
- [ ] **Step 3: Implement** rest module, helper, resolver, config field plumbing (`jev_client_config` and `_for`: gather `explicit_jev_key` = explicit `jevApiKey` provider key only, call `fallback_conns_from_doc` with per-connection `provider_key(id)` lookups, call `resolve_fallback_targets`; keep primary `api_key` = existing `jev_api_key_for` rules). For `jev_client_config_for`, mirror provider-key lookups available from `AuthService`/doc.
- [ ] **Step 4: Run tests to verify pass** and existing `systemone::tests::systemone_judge_urls_per_provider`, `api::tests::jev_status_*`; report counts. (Note: `crates/server/src/lib.rs` `pub mod rest;` is a one-line edit; Task 1 owns lib.rs `engine_fingerprint` only, so if Tasks 1 and 2 run in separate waves there is no conflict. Task 2 still runs after Task 1's `JevFallback`/settings interface is available.)

---

### Task 3: Internal judge failover, status serving descriptor

**Files:**
- Modify: `crates/server/src/jev.rs` (`HttpJevClient` target-aware post/walk/rest, `last_serving` snapshot)
- Modify: `crates/server/src/api.rs` (JevTrack/status fields, `record_live_jev_call`, `test_jev`)
- Modify: `crates/server/src/proxy.rs` (record serving descriptor after judge call)
- Test: `jev.rs`, `api.rs`, `proxy.rs` tests

**Interfaces:**
- Produces `pub struct JudgeServing { pub provider: String, pub model: String, pub label: String, pub fallback: bool }` in `jev.rs`; `HttpJevClient::last_serving(&self) -> Option<JudgeServing>`.
- Consumes `crate::rest::{JEV_REST, target_rest_key}` from Task 2 keyed by `target_rest_key(post_url, model)` for the primary and `JevModelTarget::identity()` for fallbacks. Status UI text (Home/Decisions) is rendered later in Task 8 from the API fields added here.
- `record_live_jev_call(...)` gains `serving: Option<&JudgeServing>` (update every caller/test).
- `/api/jev/status` JSON adds `failedOver` (bool), `servingProvider`, `servingModel`, `servingLabel` (strings, empty when none); `reset_jev_track` clears them. Existing keys unchanged (update the API key-list test at api.rs ~9290).
- Walk behavior exactly as spec: primary then fallbacks; skip resting/unavailable; per-attempt timeout `min(timeout_ms, remaining walk budget)`; total walk budget `timeout_ms.saturating_mul(2).max(timeout_ms)`; one semaphore permit for walk; failure = transport/timeout/non-2xx/invalid or missing tier answer; partial tier-valid/struggle-missing = success; mark rest 60 s on failure; clear on success; failed attempts never cached; all fail returns heuristic verdict as today.
- Per-target sender: `post_url_for(target)` uses primary shaped `post_url()` or fallback `target.url` (already final); `pinned_client_for(url, allow_remote)` uses each target's `allow_remote` (primary: `config.allow_remote_jev || provider == OpenRouter`; fallback: `target.allow_remote`); `api_key_for(target)` uses primary `config.api_key` or fallback `target.api_key` (never cross-provider). Do not edit `gui.rs` in this task.

- [ ] **Step 1: Write failing tests**:
  - `judge_walk_falls_back_and_rests_primary`: wiremock primary 500, fallback 200 valid tier; verdict Server from fallback; `last_serving` says fallback true with fallback model/label; clear rest; primary marked resting; second call hits only fallback (primary mock request count unchanged); clear that rest entry (`rest::JEV_REST.clear(target_rest_key(primary_url, model))`) then primary is tried again and recovers on 200 (serving fallback false).
  - `judge_walk_failure_taxonomy`: 400/401/429/timeout/bad JSON/tier-missing each walk to fallback and mark primary resting; partial answer (tier valid, struggle missing) succeeds on primary, does not rest, no fallback call.
  - `judge_walk_total_budget_and_all_fail`: primary delay > timeout and fallback valid within remaining budget serves fallback; all fail => existing heuristic verdict with error; no fallback-tier behavior change (proxy test if existing covers; assert error present).
  - `judge_target_security_and_key_isolation`: fallback target receives its own key only; local/Custom target never posts remote host unless that target has allow_remote; OpenRouter/Zen target remote allowed and pinned; no key/upstream body in error text/log capture.
  - `jev_status_reports_fallback_serving`: API status after fallback success has `reachable=true`, `failedOver=true`, serving fields; after all fail `reachable=false`, `failedOver=false`/serving empty, `lastError` set; judge save/reset clears fields. Home/Decisions display is tested in Task 8.
- [ ] **Step 2: Run tests; confirm fail.**
- [ ] **Step 3: Implement** target-aware post/client/key selection, `run_pair` target loop + budget + rest + serving snapshot, proxy/test callers pass serving to `record_live_jev_call`, JevTrack/status fields. Do not edit `gui.rs` here: Home/Decisions status text is Task 8.
- [ ] **Step 4: Run tests; fix existing constructors/tests broken by `jev_client_config`/`record_live_jev_call` signature changes; run all `jev::tests`, `api::tests::jev`, `proxy` judge tests; report counts.**

---

### Task 4: System One active-alias failover and attempt/latency/rule recording

**Files:**
- Modify: `crates/server/src/systemone.rs`
- Test: `systemone.rs` tests

**Interfaces:**
- Active-judge-alias path (`is_active_judge_alias(model_part) && pin.is_none()`) builds targets: `active_target(settings, config)` then fallback `JudgeTarget`s from `resolve_fallback_targets(settings, active_provider, explicit_jev_key, &fallback_conns_from_doc(&config, &|id| /* stored connection key for id, same lookup upstream_key uses */))` in order, where `explicit_jev_key` is only the explicit `jevApiKey` lookup (same key access `active_credential` uses, without its connection-key fallback). Map each fallback target to `JudgeTarget` preserving conn (connection id, or `"local-judge"`), conn_type, final POST url, model, `needs_key` (false local, true OR/Zen), `cost_per_call`; keep its resolved `api_key: Option<String>` alongside the target (never log it). Explicit named/aliased model requests keep current catalog/discovery walk unchanged (including BadRequest stopping).
- Shared `crate::rest::JEV_REST` keyed by `target_rest_key(&target.url, &target.model)` (same key the internal judge marks): skip resting, mark resting after any active-alias failure (transport/timeout/non-2xx/parse, including 400), clear on success; total deadline = `started + 30s` shared across all alias attempts; if no target answers return existing failure (503 `provider_error` for alias). Per-key model gate applies to alias + fallback targets as today with `filter_judge_targets`.
- Extend `post_judge_once_with_deadline(runtime, target, body, deadline: tokio::time::Instant, key_override: Option<Option<String>>)`: outer `None` = existing key resolution (used by explicit-model walk and active target); `Some(Some(k))` = send that key; `Some(None)` = send no authorization (local fallback under an OpenRouter active judge, where explicit `jevApiKey` must not apply). All existing callers pass `now + ATTEMPT_TIMEOUT, None`. Alias walk passes a shared deadline and, for fallback targets, the resolver's `api_key` (so OpenRouter/Zen use only their connection key and never receive a local/custom judge key).
- `record_systemone_row` becomes internal with args/struct carrying `attempts: &[Value]` (each `{"conn","model","error"?}` in considered order; resting skips include `"error":"resting after recent failure"`), `sends: usize`, `latency_ms`, `rule: Option<&'static str>`; writes `attempts_json` object `{"systemone":true,"attempts":<candidates>,"sends":N,"latencyMs":lat}`, `ttft_ms: Some(latency_ms as i64)`, `rule`. Rules: `systemone-active` (active-alias request answered by the primary on the first considered candidate), `systemone-model` (explicit named decision model answered on its first considered candidate), `systemone-fallback` (served after an earlier candidate failed or was skipped resting, alias or named walk). Failures before routing keep rule None/attempts empty.

- [ ] **Step 1: Write failing tests**:
  - `systemone_active_alias_walks_fallbacks_with_rest`: alias request with active mock target 500 and OR/Zen/local fallback target 200 returns fallback answer with `x-duskrouter-model`; rest causes second request to skip dead primary (mock hit count unchanged); clearing/expiring rest lets primary resume; all failing targets return 503 provider error and no key/body leak.
  - `systemone_explicit_model_keeps_existing_walk`: explicit model still gives 404 unknown, catalog target behavior unchanged, BadRequest still stops walk.
  - `systemone_alias_fallback_uses_shared_rest_and_budget`: shared `rest::JEV_REST` entry at `target_rest_key(active_url, model)` marked by the internal client skips the same target for the alias; alias marks `target_rest_key(fallback.url, fallback.model)` that the internal client then skips; deadline is computed once at alias start and passed into every `post_judge_once_with_deadline` call.
  - `systemone_alias_fallback_key_isolation`: active local judge (provider shim) with explicit `jevApiKey` saved + OpenRouter fallback connection with its own key: dead local primary fails over to OpenRouter using only the OpenRouter connection key, never the local `jevApiKey`; an OpenRouter fallback with no connection key is unavailable/skipped (never uses local `jevApiKey`).
  - `systemone_row_records_attempts_latency_rule`: inspect stored decision row after fallback success: attempts_json attempts entries order/reasons, sends=2, latencyMs/ttft_ms > =0, rule `systemone-fallback`; single direct model success rule `systemone-model`; active alias first-try `systemone-active`; resting skip recorded; never contains state/questions/answers or keys.
- [ ] **Step 2: Run tests; confirm fail.**
- [ ] **Step 3: Implement** alias targets/resolution conversion, shared rest/budget walk, attempt list tracking, row recording fields/signature updates across all call sites.
- [ ] **Step 4: Run `cargo test -p duskrouter-server --release --lib systemone::tests` plus existing decision model tests; report counts.**

---

### Task 5: Audio chain rest/cooldown, latency/attempts/rule recording

**Files:**
- Modify: `crates/server/src/audio.rs`
- Test: `audio.rs` tests

**Interfaces:**
- `resolve_candidates(config, key, requested)` returns `Result<(Vec<AudioRef>, bool /*pinned*/), Response>`; `pinned` is true only when the request named a full `conn/model` whose connection exists (direct single candidate). Chain fallback stays `pinned=false`.
- `static AUDIO_REST: rest::RestTracker` keyed `"{mode}|{conn}/{model}"` (`mode` is `"transcription"`/`"speech"`). Rest only on actual upstream attempt failure (connect/timeout/non-2xx/read/parse body) via `mark_reason(key, class_wire_name(class))`; never rest missing connection/parse/SSRF-pin/pre-request errors.
- Walk: skip resting candidates; if all candidates resting, no upstream call, build per-candidate `UpstreamError`s from each stored reason (`AUDIO_REST.reason(key)`, default `connect`) with message `"candidate resting after recent failure"`, return `exhausted_response` and record row with attempts (skipped entries), sends 0. Successful attempt clears that candidate's rest. Pinned full-ref single candidate honors rest/fail-fast too. Order otherwise unchanged. Measure `started = Instant::now()` at handler entry, latency at successful response ready.
- Recorded attempts list entries `{"conn","model","error"?}` for every considered candidate in order (failed attempts carry the failure class wire name, successful candidate has no error, resting skips carry `"resting after recent failure"`); `sends` counts upstream attempts; `attempts_json` object keeps `"audio": kind, "attempts": [candidate entries], "sends": N`. `ttft_ms: Some(latency_ms as i64)` on success, None on failure. Rule: `audio-pinned` when `pinned`; `audio-first` when served candidate is the first considered candidate and no prior failed/skipped attempt; `audio-fallback` otherwise. `record_audio_row` signature extended for attempts/latency/rule.

- [ ] **Step 1: Write failing tests**:
  - `audio_chain_failover_rests_skips_and_recovers`: transcription chain A (500/connect fail) -> B (200 transcript): B serves, attempts entries A with error then B, sends 2, ttft Some, rule audio-fallback; second request skips A (A mock count unchanged) and serves B; expire/clear rest => A tried first and resumes (rule audio-first).
  - `audio_all_resting_fails_fast`: mark both candidates resting; request returns exhaustion/error (matching original class-derived status and retry headers), zero upstream requests, row attempts has both resting entries, sends 0, ttft None; pinned full ref resting also fails fast; missing connection candidate not rested and immediate error.
  - `audio_speech_uses_same_rest_and_recording`: speech chain failover + rest; pinned speech; attempts/rule/ttft.
  - `audio_attempts_never_store_bodies_or_keys`: mock 500 returns sentinel body/key; stored attempts_json has only conn/model/error class, no body/key; state exists only request.
  - `audio_pinned_and_first_rule`: pinned request uses rule `audio-pinned`; chain first-try success uses `audio-first`; second candidate after failed first uses `audio-fallback`; all-resting failed row has rule None.
  - Update existing audio tests expecting old `attempts_json` shape.
- [ ] **Step 2: Run tests; confirm fail.**
- [ ] **Step 3: Implement** pinned flag, rest map checks/clear-only-actual-failures, attempt tracking, started/latency, all-resting branch with stored class, pinned handling, `record_audio_row` new args/rule/ttft/attempts JSON.
- [ ] **Step 4: Run `cargo test -p duskrouter-server --release --lib audio` (plus audio integration tests if present) and report counts.**

---

### Task 6: Activity row view for audio/System One attempts, rules, latency, tokens

**Files:**
- Modify: `crates/server/src/gui.rs` (`attempts_to_chain`, row status attempts count, `rule_explain`, `decision_to_activity_view_with_caller`, detail labels if needed)
- Test: `gui.rs` tests (existing activity tests + new ones)

**Interfaces:**
- `attempts_to_chain(attempts_json, is_ok)` parses both a bare array and `{"attempts":[...]}`; entries may be strings (legacy), or objects `{"conn","model","error"?}` (label connection/model + `(detail)` when error), or legacy target objects. Never prints raw JSON/secret.
- Row status uses candidate attempts count (from a bare array OR the object's `attempts` array — the current top-level-array-only parse at gui.rs ~7017 misses the new audio/System One object shape) and `sends > 1`: success with >1 considered candidates => `"Succeeded after a retry"`, color warn; first-try success stays `"Succeeded"`; existing chat behavior unchanged. `attempts_indicate_failover` already checks object `attempts` length and `sends > 1`; keep that parity.
- `rule_explain` new arms:
  - `audio-first` => `first model in the chain`
  - `audio-fallback` => `fallback after an earlier model failed`
  - `audio-pinned` => `explicitly requested model`
  - `systemone-active` => `active judge`
  - `systemone-model` => `requested decision model`
  - `systemone-fallback` => `fallback judge`
- For audio (`router_key == "audio"` or tier transcription/speech) and System One (`router_key == "systemone"`): when prompt/completion token counts are both zero, `tokens_short` is `—` and `tokens_label` is empty (template shows `—`); if real positive counts exist show them. Chat rows unchanged.
- `ttft_label` comes from `ttft_ms` as today, now populated for audio/System One.

- [ ] **Step 1: Write failing tests** in `gui.rs`:
  - `activity_view_audio_row_shows_attempts_latency_rule_tokens`: audio row with attempts object candidate list (failure + success), ttft_ms 1400, router `audio`, rule `audio-fallback`, zero tokens => What was tried labels ordered + error, status `Succeeded after a retry` (warn), How picked phrase, Time to first reply non-blank, Tokens `—`/tokens label empty.
  - `activity_view_systemone_row_and_rules`: systemone row attempts/latency/rule active/model/fallback; rules exact strings; all-resting failed row shows resting reasons and Failed; `attempts_indicate_failover`/result=failover matches audio/systemone multi-candidate rows; first-try audio row status Succeeded.
  - `activity_view_legacy_and_chat_rows_unchanged`: old audio object attempts of class strings and old arrays render gracefully; chat row tokens/rule/attempts output unchanged from current behavior.
- [ ] **Step 2: Run tests; confirm fail.**
- [ ] **Step 3: Implement** parsing helper/arms/token gate in view; keep template compatible (if template needs `—` tweak, update `activity.html` row cell carefully).
- [ ] **Step 4: Run `cargo test -p duskrouter-server --release --lib gui::tests::activity` and relevant existing gui tests; report counts.**

---

### Task 7: Routers page three tabs, move Decision models content, Models cleanup, grid table horizontal scroll

**Files:**
- Create: `crates/server/templates/routers_decisions.html` (markup moved from `models.html` decision branch, keeping `data-grid-scroll` on the judge-models grid wrapper)
- Modify: `crates/server/templates/routers.html` (top tablist + Agents wrapper + decisions/audio insertion points)
- Modify: `crates/server/templates/models.html` (remove tablist + decision branch; catalog only; keep `data-grid-scroll` on `#grid-models`)
- Modify: `crates/server/templates/activity.html`, `crates/server/templates/savings.html` (add `data-grid-scroll` to every `.grid-wrap` holding `table.grid`: Activity grid + all six Savings grids)
- Modify: `crates/server/templates/home.html`, `crates/server/templates/settings.html` (links to new Decisions tab)
- Modify: `crates/server/assets/enhance.css` (phone scroll grids: release sticky first-column positioning so it never covers scrolled cells)
- Modify: `crates/server/src/gui.rs` (`RoutersTemplate`, `ModelsTemplate`, `build_routers`, `build_models`, `routers_get`, `models_get`, judge/decision save redirects, links in router config note)
- Test: `gui.rs` tests

**Interfaces:**
- `routers_get` query `tab`: absent/`agents` => Agents; `decisions` => Decisions; `audio` => Audio; unknown => Agents. Existing `router`, `msg` params preserved for Agents. Top tabs render `<a role="tab" ... href="/gui/routers?tab=agents">Agents</a>`, `?tab=decisions` Decisions, `?tab=audio` label `Transcription & speech`.
- Decide view: extract existing decision-tab build block from `build_models` into an async helper returning a view struct/template rendered via `RoutersDecisionsTemplate` (askama `#[template(path="routers_decisions.html")]`, partial template with no `{% extends %}`; includes existing decision fields). `build_routers` builds it only when tab=decisions and stores `decisions_html: String` inserted in `routers.html` via `{{ decisions_html|safe }}`. Agents content untouched and only rendered on Agents tab. `RoutersTemplate` also carries tab flags and audio fields (audio task fills markup).
- `models_get`: if `tab=decision`, return 303 to `/gui/routers?tab=decisions` preserving `msg` as query if present; otherwise render catalog. `ModelsTemplate` no decision fields/branch; models page has no tab bar.
- Save endpoints remain `/gui/models/judge-pick` and `/gui/models/decision-questions`; non-autosave redirects become `/gui/routers?tab=decisions&msg=Saved`; autosave JSON responses unchanged. Update links in templates/Rust to `/gui/routers?tab=decisions#judge-pick-card` / `#decision-questions-card`.
- App boot must wire judge/decision/grid/combobox/autosave/open-memory on Routers page: verify `app.js` init calls `wireJudgePick()`, `wireDecisionDetails()`, `wireOpenMemory()`, `wireGrids(document)`, `wireModelComboboxes(document)`, `wireAutosave()`; add any missing for the new page.

- [ ] **Step 1: Write failing tests**:
  - `routers_tabs_render_agents_by_default_and_switches`: GET `/gui/routers` and `?tab=agents` contain top tabs and Agents tier editor; `?tab=decisions` contains top tabs, `#judge-pick-card`, `#judge-models-card`, `#decision-questions-card`, no Agents `#router-form`; `?tab=audio` contains top tabs and audio placeholder (filled by Task 9); unknown tab falls back Agents.
  - `models_decision_tab_redirects_and_catalog_stays`: GET `/gui/models?tab=decision` -> 303 Location `/gui/routers?tab=decisions` (with `msg` preserved when supplied); GET `/gui/models`/`?tab=catalog`/`?tab=bogus` render catalog with `#grid-models`, no `#judge-pick-card`, no `Models` tablist.
  - Update existing decision-page tests from `/gui/models?tab=decision` to `/gui/routers?tab=decisions`; assert save redirect Location `/gui/routers?tab=decisions&msg=Saved`; links in home/settings/routers test updated.
  - `grid_tables_all_have_horizontal_scroll`: GET `/gui/activity`, `/gui/savings`, `/gui/models`, `/gui/routers?tab=decisions`; in each returned HTML every `class="grid-wrap"` wrapper containing `table.grid` includes `data-grid-scroll` (count/assert match; Activity includes it on `#grid-activity`'s wrapper; Savings includes it on all six grid wrappers; Decisions table keeps it). No `.grid-wrap > table.grid` wrapper is left without the attribute. Existing CSS/JS `isScrollGrid` path already handles scrolling/nowrap/no column hiding; add CSS (and source-string test) that on phone widths (`@media (max-width: 759px)` and `.app-shell.frame-390`) a `[data-grid-scroll]` grid's first column is not sticky (`position: static; left: auto; box-shadow: none;`) so the pinned Model column never overlaps scrolled cells as in the screenshot.
  - `routers_decisions_autosave_refresh_targets_current_url` JS/source test (in Task 8 if JS): ensure card IDs remain present for refresh.
- [ ] **Step 2: Run tests; confirm fail.**
- [ ] **Step 3: Implement** template move, view helper/struct, tab routing, redirects, links, Models cleanup; add `data-grid-scroll` to Activity/Savings grid wrappers and keep it on the moved Decisions and Models grids; in `enhance.css` add the phone-width unstick rule for `[data-grid-scroll]` first columns (both `@media (max-width: 759px)` and `.app-shell.frame-390`); keep CSS classes/IDs unchanged. Ensure empty/current values preserved. Update stale comment in `enhance.css`/`app.js` only if it asserts phones never scroll tables (behavior override is already in `[data-grid-scroll]` rules).
- [ ] **Step 4: Run `cargo test -p duskrouter-server --release --lib gui::tests::routers` + decision/judge tests; fix broken expectations; run `node --check crates/server/assets/app.js` and asset tests.**

---

### Task 8: Decisions fallback list UI, save, wiring

**Files:**
- Modify: `crates/server/templates/routers_decisions.html` (Automatic failover subsection in judge form)
- Modify: `crates/server/src/gui.rs` (fallback view rows/options, status line fallback text, `judge_pick_save_post` fallback field handling, redirect already set)
- Modify: `crates/server/assets/app.js` (`wireJudgeFallbacks`, helpers)
- Create: `crates/server/assets/failover.test.cjs` (pure helpers + static source assertions)
- Test: `gui.rs` tests

**Interfaces:**
- View model rows: `JudgeFallbackRowView { provider, model, name, label, unavailable, up_disabled/down_disabled }`; hidden input `<input type="hidden" name="judge_fallbacks" id="judge-fallbacks-json" value='[...]'>` serialized `[{"provider","model","name"?}]`; add picker `<select id="judge-fallback-add" class="model-select" aria-label="Add judge fallback">` options from callable judge rows excluding active provider+model and existing fallback pairs; each option value `provider|model`, label `Provider — model`; button `id="judge-fallback-add-btn" type="button"` text `Add fallback`; rows with buttons `data-fallback-move="up|down"` / `data-fallback-remove` and accessible aria-labels. Saved uncallable rows render with `unavailable` muted note `not available until its connection is configured`.
- Save: `judge_pick_save_post` reads `judge_fallbacks` field if present:
  - parse JSON -> `Value`, run `config_store::parse_jev_fallbacks(Some(&value))`; invalid/oversize => 422 rejection message containing `Judge fallbacks` and `nothing was saved` (autosave JSON error path consistent with existing judge_pick_reject).
  - on valid non-empty: `doc["duskrouter"]["jevFallbacks"] = json!(normalized array)`; empty: remove the key; absent field: leave existing config untouched. Save/redirect as existing. Reset judge track when fallback list changes too.
- Callable option rule: local-judge rows from current decision rows are offered when `local_judge_endpoint_url(settings).is_some()`; openrouter rows offered when a usable key exists per active rule (active OpenRouter or configured OR connection with key); opencode-zen rows offered only when an OpenCode Zen connection exists; unexpected provider rows skipped. Saved fallback row always rendered; `unavailable=true` when provider currently not callable per same rules.
- Status line text (from Task 3 fields): when the judge status has `reachable == true` and `failedOver == true`, the Decisions judge card and Home (`build_home`) detail starts `Primary offline — using fallback <servingLabel>` (if `servingLabel` is empty use `servingProvider` / `servingModel`; never URLs or keys); otherwise keep existing status text unchanged. This is the only place GUI status text is edited (Task 3 left `gui.rs` untouched).
- JS: `wireJudgeFallbacks(scope)`:
  - exports pure helpers in `module.exports` node branch: `judgeFallbackLabel(entry)`, `judgeFallbackCanAdd(entry, activeProvider, activeModel)`, `judgeFallbackFromOption(value)`, `judgeFallbackMove(list, index, dir)`, `judgeFallbackRemove(list, index)`. `judgeFallbackFromOption("openrouter|org/model")` => `{provider:"openrouter", model:"org/model", name:""}`.
  - reads/writes hidden JSON, updates rows DOM (server-rendered list container or rebuild rows), updates Add select disabling duplicates, moves up/down, removes; on every mutation writes hidden input and dispatches a bubbling `change` event on it so autosave saves; button clicks prevent default.
  - wire at boot and after `refreshJudgeCardsInPlace` (add to its `wireJudgePick(); wireModelComboboxes(newEl); wireAutosave();` block: `wireJudgeFallbacks(newEl)`); no global leak.
  - no `location.reload()`; keep existing scroll/details refresh behavior.
- Tests:
  - Rust: page renders saved fallback rows/order/hidden JSON/options; uncallable saved row has unavailable note; picker excludes uncallable/duplicates; POST autosave valid list persists normalized `duskrouter.jevFallbacks` and returns ok, preserves other config; reorder list persists new order; empty list removes key; invalid JSON/bad provider/too many => 422 and config unchanged; absent field preserves existing fallbacks; fallback change resets status track; save redirect correct; fallback-serving status text test (API status with failedOver/servingLabel shows `Primary offline — using fallback <label>` on Home and Decisions views, no URL/key).

  - JS `failover.test.cjs`: pure helpers add/move/remove/duplicate/empty-option; static source assertions: `wireJudgeFallbacks` exists/called at boot and in refresh, uses change dispatch, no `location.reload` in judge refresh/fallback code; existing asset tests pass.
- [ ] **Step 1: Write failing tests.**
- [ ] **Step 2: Run tests and confirm fail.**
- [ ] **Step 3: Implement templates/GUI/JS.**
- [ ] **Step 4: Run focused Rust tests, `node --check`, `node crates/server/assets/failover.test.cjs` plus all existing asset tests; report counts.**

---

### Task 9: Transcription & speech tab UI, save endpoint, wiring

**Files:**
- Create: `crates/server/templates/routers_audio.html` (two cards) or inline in `routers.html` from `RoutersAudioTemplate`
- Modify: `crates/server/src/gui.rs` (`RoutersTemplate`/audio view data, `build_routers` audio tab, new POST route `/gui/routers/audio-chains` + handler, route list ~15089)
- Modify: `crates/server/assets/app.js` (`wireAudioChains`, helpers)
- Test: `gui.rs`, `crates/server/assets/failover.test.cjs`

**Interfaces:**
- Route: `POST /gui/routers/audio-chains` registered next to router routes; handler follows `routers_save_post` auth/CSRF/autosave/revision conventions: `autosave_stale` check; `audio_mode` must be `transcription` or `speech`; `audio_chain` must be JSON array of strings; each string trimmed, parse via `audio::AudioRef::parse`, and connection must exist in `duskrouter.connections`; reject 422/error with message `Audio chain ... nothing was saved` (autosave JSON/error format matching existing handlers, non-autosave redirect back to `/gui/routers?tab=audio&msg=...`); on success write `doc["duskrouter"]["audio"][mode]` array (create audio object if absent; preserve other mode and keys), `save_config`, return autosave JSON ok or redirect `/gui/routers?tab=audio&msg=Saved`.
- View data: both cards titled `Transcription` and `Speech`; rows from existing chains in order (label = `conn/model`, muted unavailable note when the ref's connection is missing from `duskrouter.connections`); hidden `audio_chain` JSON; hidden `audio_mode`; `_csrf`, `config_revision`, autosave status; add picker select options of audio-capable models/refs: catalog rows where `supports_audio` truthy or caps api `audio`, plus every ref present in either configured chain (deduped, sorted provider/model or chain order), blank initial option; Add model button; custom text input placeholder `connection/model` + Add custom button; rows with up/down/remove buttons/aria-labels; helper text explains chain order, explicit full `connection/model` pinning, 60 s rest; empty state text.
- JS `wireAudioChains(scope)` pure helpers exported: `audioChainAdd(list, ref)`, `audioChainMove(list, index, dir)`, `audioChainRemove(list, index)`, `audioChainValidCustom(text)` (`conn/model` non-empty both sides, trimmed); wires both cards: add from select/custom updates hidden JSON + dispatches change on hidden input; move/remove same; rejects invalid custom inline status/announce without altering list; server rejects unknown connection on autosave. Wire at boot; no reload.

- [ ] **Step 1: Write failing tests**:
  - Rust: `routers_audio_tab_renders_both_chains`: GET `/gui/routers?tab=audio` contains Transcription and Speech cards, current refs from config in order, hidden JSON, add options including chain-only refs and catalog audio model; absent chains show empty state; `?tab=decisions` does not render audio cards and `?tab=audio` does not build decision data (assert no `#judge-pick-card`).
  - `routers_audio_chains_save_roundtrip`: autosave POST transcription new ordered refs -> 200 JSON ok, config transcription updated, speech + other duskrouter keys untouched; POST speech independently; reorder persists; empty array accepted and saves `[]`; non-autosave redirect `/gui/routers?tab=audio&msg=Saved`; CSRF/revision stale handled as existing autosave (409-style response) test if helpers available.
  - `routers_audio_chains_validation`: invalid mode, non-JSON, non-array, non-string item, malformed ref (`noconn`, `/model`, `a/`, spaces), unknown connection -> 422/error, config unchanged, message names audio chain.
  - JS failover.test additions: pure audio helpers add/move/remove/valid custom; static assertions `wireAudioChains` present/called/boot, uses change dispatch, no reload.
- [ ] **Step 2: Run tests; confirm fail.**
- [ ] **Step 3: Implement** template/view data/handler/route/JS; ensure live existing config (chains already present) renders exactly without mutation.
- [ ] **Step 4: Run focused Rust tests (`routers_audio`, `audio`), node check, `failover.test.cjs`, all asset tests; report counts.**

---

### Task 11: Models catalog accuracy, batch-variant cleanup, Providers typography (no dependencies; Wave 1)

**Files:**
- Modify: `crates/server/src/gui.rs` (`build_model_list_full` lookups, `is_catalog_ineligible`, batch filter, tests)
- Modify: `crates/server/src/catalog.rs` (`parse_models_payload_entries` skips `:batch`, tests)
- Modify: `crates/server/templates/models.html` only if a markup change is needed for the Providers cell (keep plain text)
- Modify: `crates/server/assets/enhance.css` only if a provider-cell font override exists to remove (or explicit inherit)
- Test: `gui.rs`, `catalog.rs` test modules

**Interfaces:**
- `normalized_model_key` (existing) is the single key for `by_model`, `provs`, `prices`, and usage-summary joins in `build_model_list_full`:
  - `provs.get(&crate::config_store::normalized_model_key(&row.model))`
  - `prices.get(&crate::config_store::normalized_model_key(&row.model))`
  - usage loop: compare `normalized_model_key(model_part)` against `normalized_model_key(&row.model)` where `model_part` is the part after the first `/` of the `conn/model` key (so `openrouter/anthropic/x` and `other/x` both fold to `x` and sum across connections as intended).
  - synthetic audio rows: derive `key = normalized_model_key(model)` for `provs`/`catalog_pairs` consistency; keep `row.model` original trimmed text.
- `:batch` exclusion (case-insensitive `contains(":batch")`):
  - `catalog::parse_models_payload_entries`: skip the entry after extracting/stripping `models/` prefix so refresh prunes existing rows (`upsert_catalog` replaces the conn window).
  - `gui::is_catalog_ineligible(v)`: true when the row model contains `:batch` (stale stored rows immediately ineligible for routing/pickers).
  - `build_model_list_full`: skip `:batch` values in the raw loop and synthetic audio loop (Models page defense before refresh).
- Drop rows without an attached live provider: keep the existing `live`-connection filter, then `out.retain(|r| !r.providers_label.trim().is_empty())` so every listed model displays at least one configured provider label.
- Providers column typography: `models.html` keeps `<td>{{ m.providers_label }}</td>` plain text with no `<code>`/chip wrapper; the cell must inherit the table's body font family and size like sibling text cells. Add no provider-specific font rule; if investigation finds one, remove it (or normalize with `font-family: inherit; font-size: inherit;` in `enhance.css`).
- Leave `:free` and `:tee` variants and other ineligible rows (audio etc.) listed as today.

- [ ] **Step 1: Write failing tests**:
  - `models_provider_prefixed_rows_show_providers_price_and_usage`: providers = openrouter + claude-bridge connections; raw rows include `openrouter`/`anthropic/claude-opus-5.6` (inputPerM 4, output 20) and a second provider's row sharing the normalized tail; assert `providers_label` includes both labels, `list_short_label` is `$4.00 / $20.00` (lowest across providers), `list_sort` is `Some(4.0)`, `price_label` has cached; summary `by_model` entries keyed `openrouter/anthropic/claude-opus-5.6` and `second/anthropic/claude-opus-5.6` sum into `calls_label`, `tokens_label` and actual.
  - `models_rows_without_live_provider_dropped`: raw row for `stale-provider` (not in providers) is absent; live-connection row present with non-empty `providers_label`.
  - `models_batch_variants_hidden_and_ineligible`: `is_catalog_ineligible` is true for an `eligible:true` row whose model ends `:batch`; `build_model_list_full(..., include_ineligible=true)` drops `:batch` rows and keeps normal, `:tee`, `:free`; `catalog::parse_models_payload` for an OpenRouter connection drops a `:batch` entry and keeps the normal entry (and `:tee`); existing wizard/seed `:batch` exclusion tests still pass.
  - `models_providers_cell_plain_text_and_font`: rendered `/gui/models` HTML contains a row with `<td>OpenRouter</td>` for the openrouter model and no `<code>` inside the Providers cell; `models.html` source keeps plain `<td>{{ m.providers_label }}</td>`; CSS contains no `font-family`/monospace rule selecting a providers cell.
  - Fix existing fixtures that relied on the old blank-provider/price mismatch.
- [ ] **Step 2: Run focused tests and confirm fail** (`models_provider_prefixed`, `models_rows_without`, `models_batch_variants`, `models_providers_cell`, `catalog` parse tests).
- [ ] **Step 3: Implement** the normalized-key fixes, batch exclusion at all three layers, empty-provider retain, and provider typography check/fix.
- [ ] **Step 4: Run** `cargo test -p duskrouter-server --release --lib gui::tests` plus `cargo test -p duskrouter-server --release --lib catalog` (or the exact module path) and report counts.

---

### Task 12: Tier summary text stays in sync after router autosave (no dependencies once Task 11 ends; Wave 2)

**Root cause:** the model list rendered under each tier chip (`.tier-model-list`, filled by `tier_model_list` in `build_routers`) is server-rendered only on page load. Router autosaves (model select changes, typed custom model commits, reorder via `moveRow`/`autosaveFormNow`) get `{"ok":true,...}` and never refresh the form, and `app.js` never updates `.tier-model-list` — so after saving different/reordered models the list under each tier keeps showing the pre-edit models until a manual page reload.

**Files:**
- Modify: `crates/server/src/gui.rs` (`routers_save_post` autosave success response; helper; tests)
- Modify: `crates/server/assets/app.js` (autosave success JSON handling; pure helper `applyTierSummaries`)
- Test: `gui.rs` tests, `crates/server/assets/tier-summary.test.cjs` (or extend `grid.test.cjs`)

**Interfaces:**
- Server: on `wants_autosave(&pc)` success in `routers_save_post`, return JSON `{"ok":true,"msg":"Saved","rev":"<rev>","summaries":{"SIMPLE":"...","MEDIUM":"...","COMPLEX":"...","REASONING":"..."}}`. Each value = `tier_model_list(&router_tier_lines(saved_router_obj, tier), &conn_names_map(&backend.providers().await))` using the saved doc's router (`router_json_for_key(&doc, &key)`), so the strings are exactly what a fresh render prints (friendly connection labels + `#variant`, order preserved). Keep `autosave_ok_rev` for other callers; add `autosave_ok_router(msg, rev, summaries)` or `autosave_ok_rev_with_summaries`. Empty/missing router yields empty strings. Plain non-autosave save redirect unchanged.
- JS: in `autosaveRun` success branch, retain parsed JSON (`var parsed = null; try { parsed = JSON.parse(res.txt); ... }`) and after marking saved call `if (form.id === "router-form" && parsed && parsed.summaries) applyTierSummaries(document, parsed.summaries);`. `applyTierSummaries(root, summaries)` (pure, exported for node test) sets for each `tier` key the `textContent` of `root.querySelector('.row-card[data-tier="' + tier + '"] .tier-model-list')`; ignore missing cards/blank non-string values. Covers model change, custom model commit, and up/down reorder autosaves without swapping the form (open tier cards and focus stay put; no `location.reload`).
- Do not change the existing structural-op refresh path (`drReloadForm` on JSON ok already shows fresh server summaries) or initial server render.

- [ ] **Step 1: Failing tests:**
  - Rust `router_autosave_returns_updated_tier_summaries`: POST `/gui/routers/save` for the named router with `X-Autosave: 1` and a changed model in one tier; response JSON `ok:true` includes `summaries` for all four tiers; the changed tier's text matches a fresh GET `/gui/routers?router=<key>` `.tier-model-list` content for that tier (and reflects the new model); untouched tiers unchanged; after a reorder op (`op=up:SIMPLE:1` with autosave) the summary order follows the new order.
  - JS `applyTierSummaries` updates only the named tier's `.tier-model-list` text, works with absent tier/blank value, and source asserts the success path in `autosaveRun` calls it for `router-form` and there is no `location.reload` in the router autosave path. `node --check crates/server/assets/app.js`.
- [ ] **Step 2: Run focused tests; confirm fail.**
- [ ] **Step 3: Implement** server summaries payload + JS helper/wiring.
- [ ] **Step 4: Run** focused Rust tests and `node crates/server/assets/tier-summary.test.cjs` (plus `grid.test.cjs`); report counts.

---

### Task 13: Navigation spacing / iPad top bar + consistent GUI spacing (no dependencies; Wave 2, before Task 7 edits `enhance.css`)

**Root cause (iPad screenshot):** the equal-width rule at `enhance.css:666` includes `.top-nav .nav-link { flex: 1 1 0; min-width: 0; ... }`, so on iPad-width top bars the seven links shrink below their content width and icon/text collide (no natural spacing); `@media (max-width: 1000px)` also sets `.top-nav { gap: 0 }`. Header horizontal padding (`--space-2` / 480px `--space-1`) does not match the page gutter (`.app-shell` `--space-4` desktop, `--space-2` <=759), and spacing between nav/tab controls uses inconsistent tokens.

**Files (ownership disjoint from Task 6):**
- Modify: `crates/server/assets/enhance.css` (append a clearly commented spacing override layer at the end; keep earlier asserted rule strings intact so existing gui.rs CSS tests keep passing unless explicitly updated by this task; do not touch `gui.rs` or templates)
- Modify: `crates/server/assets/app.css` only if a base rule needs correction (avoid duplicate overrides)
- Create: `crates/server/assets/nav-spacing.test.cjs` (pure Node assertions reading the CSS files)
- Do not change markup/JS/`gui.rs` tests.

**Required behavior:**
- Top nav links never shrink below content on tablet/desktop widths: `.top-bar .top-nav .nav-link { flex: 0 0 auto; min-width: max-content; }` (or equivalent with sufficient specificity to beat `.top-nav .nav-link { flex: 1 1 0; min-width: 0; }`), `justify-content: center`, keep `white-space: nowrap`. `.top-nav` remains horizontally scrollable (`overflow-x: auto; min-width: 0; overscroll-behavior-x: contain; -webkit-overflow-scrolling: touch`) only as a fallback when the viewport truly cannot fit all links; no page-level sideways scroll. Bottom nav / frame-390 equal-width rules stay untouched.
- Clear consistent spacing: `.top-bar` uses a single gap scale (`var(--space-3)` desktop default, `var(--space-1)` at <=480, no ad-hoc zeros); `.top-bar .top-nav { gap: var(--space-1); }` at every width >=760 (override the `gap: 0` at <=1000); `.nav-link` inner `gap: var(--space-1)` and horizontal padding `var(--space-2)` at all widths >=481 and `0 6px` only if needed <=480; hide `.brand-sub` earlier (`@media (max-width: 1280px) { .brand-sub { display: none; } }`) so the tagline never crowds the links on iPad landscape; at <=1000 hide nav icons as today but keep nonzero gap and padding.
- Consistent gutters/margins: top-bar horizontal padding `0` inside `.app-shell` at every width so brand and page content/cards share the same left/right edge (app-shell already supplies 16px desktop / 8px <=759); ensure `.content` top padding matches the spacing scale (`var(--space-4)` top; bottom unchanged); page title/heading-to-content and tab-row margins use one scale: `.content > .page-title, .content > h1 { margin-bottom: var(--space-3); }`, `.tablist, .settings-tabs { gap: var(--space-2); margin-bottom: var(--space-4); }` (with existing mobile 2-per-row/3-per-row widths preserved); keep card/section gaps on `--section-gap`/`--card-pad` unchanged. No blanket font/size/color redesign.
- Do not regress: 44px nav tap targets (`--nav-size`), phone 360/390 header fit (`.top-bar` gap `--space-1` at <=480, brand logo shrink rule, bottom nav), frame-390 layout, desktop top-nav active underline, and existing gui.rs CSS assertion tests (`nav_buttons_share_one_size_token`, `nav_groups_have_equal_width_rules`, `r2b_header_fits_360px_without_horizontal_overflow`) — appended overrides must leave asserted rule strings in place.

- [ ] **Step 1: Write failing tests** in `crates/server/assets/nav-spacing.test.cjs` (Node, reads `enhance.css`/`app.css`): assert the new non-shrinking top-nav rule exists with higher specificity/after the equal-width rule, `.top-nav` gap is never 0 (no `gap: 0` for top-nav), brand-sub hidden at <=1280, top-bar horizontal padding 0 inside app-shell for desktop/tablet/phone, consistent tablist/settings-tabs gap/margin and page-title margin rules, and existing required rules (44px `--nav-size`, phone 480 `.top-bar` 44px-compatible rule, bottom-nav equal flex) remain present. Run `node crates/server/assets/nav-spacing.test.cjs`; confirm fail before CSS changes.
- [ ] **Step 2: Implement** the appended CSS override layer (or base-rule fixes if safe), keeping existing gui.rs-asserted strings intact.
- [ ] **Step 3: Run** `node crates/server/assets/nav-spacing.test.cjs`, `node --check crates/server/assets/app.js`, and all `crates/server/assets/*.test.cjs` except pre-existing `grid-detail-search.test.cjs`; report exit codes.
- [ ] **Step 4: Visual/behavior check** (throwaway local render or static computed check; if no browser available, document CSS cascade specificity arithmetic and leave screenshots for Task 10): at ~1366, ~1024, ~768 and ~390 px widths, top-nav links are not overlapping/clipped, tagline hidden where expected, brand/content edges align, tab rows keep consistent gaps.

---

### Task 10: Full gate and throwaway live validation

**Files:** none required (fixes only if verification finds defects)

- [ ] **Step 1: Run full workspace gate fresh:** `cargo test --workspace --release` (worker target dir); expect exit 0, server lib all passed, 0 failed (only pre-existing ignored). Run `node --check crates/server/assets/app.js` and every asset `*.test.cjs` except `grid-detail-search.test.cjs`; expect exit 0 each.
- [ ] **Step 2: Throwaway live validation** (fresh temporary data dir + unused localhost port, never live port 4141 or project volume): build/run server binary; bootstrap/login; configure wiremock-style stand-ins (or local mock HTTP servers) for a dead primary judge + healthy fallback, and dead local transcription + healthy fallback; set config via temp config file/UI:
  - Routers page at ~390 px has three tabs; Decisions tab shows judge card/fallback editor, judge models table, judge questions; Agents tab retains tiers; Models page catalog only; `/gui/models?tab=decision` redirects.
  - Models page: an OpenRouter `org/model` row shows its Providers (`OpenRouter`) and real API list price; no `:batch` rows appear; Providers cells render in the same body font as other text columns; Models, Activity and Savings tables scroll horizontally at ~390 px without sticky first-column overlap or clipped chips.
  - Tier summaries: on `/gui/routers`, changing a tier model and reordering rows via their autosaves updates the model list under each tier chip to match the saved order/models without a page reload or collapsing an open tier card (verify via autosave response JSON `summaries` + JS/static check if no browser; browser check preferred).
  - Navigation/layout at ~1366 (iPad landscape), ~1024, ~768 and ~390 px: top-nav links show full icon+label with clear spacing and no overlap; tagline hidden at <=1280; brand/header left edge aligns with the content/cards gutter; secondary tab rows (Models, Routers, Settings) have consistent gaps/margins; no horizontal page overflow; phone 390 header/bottom nav unchanged. Capture/read screenshots before and after where a browser is available.
  - At ~390 px, Activity and Savings tables (and Models/Decisions grids) scroll horizontally inside their own wrappers with no clipped chips/cell text and no page-level sideways scroll.
  - Add a fallback judge and transcription/speech model through UI/autosave; verify config round-trip includes `duskrouter.jevFallbacks` and updated `duskrouter.audio.*` with no keys/URLs in fallback entries; verify open details/scroll retained/no full reload network request in a browser check if available (else static/source + HTTP check).
  - Judge call with dead primary routes to fallback; status shows fallback serving; repeated call skips primary; after clearing rest via restart or wait policy hook, primary recovers; all targets dead uses existing fallback tier.
  - Transcription request with dead local chain first uses fallback and records Activity row with What was tried, How it was picked, Time to first reply, Tokens `—`; repeat request skips rested local; System One row likewise shows attempts/latency/rule; no secrets/bodies in stored attempts_json or logs.
  - Stop the throwaway server and clean temporary data (only processes this task started).
- [ ] **Step 3: Report** exact commands/counts and rendered/behavioral evidence; do not deploy to production or touch live 4141.
