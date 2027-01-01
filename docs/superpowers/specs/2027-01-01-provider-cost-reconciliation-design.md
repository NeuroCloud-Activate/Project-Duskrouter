# Provider Cost Reconciliation — Design

## Intent and why
Confirm factually that DuskRouter's API list cost, actual cost, and savings agree with what OpenCode Go and Open Design report, accounting for each subscription's included usage. Per-request "actual cost" on a subscription is an attribution of the fixed plan fee and allowance burn, not a separate billed amount.

Live evidence (2027-01-01, read-only copy of `duskrouter.sqlite`): 6,817 Go decision rows (`opencode`, `opencode-go`, `opencode-go-a3`) have zero `opencode.allowance` or `opencode.list_cost` in `attempts_json`; `allowance_windows` holds current percent meters (`monthly`, `weekly`, `5h`) for each Go connection. Historical Go rows therefore cannot be reconciled per request — capture must start with new traffic. Open Design's `sk-amr-` key has no documented usage/balance API; itemized usage is visible only in the Cloud Console web UI.

## Goals
1. Capture provider-reported billing fields on each response with no extra network calls and negligible request-path CPU.
2. For Go, use `usage.opencode.allowance` when present to attribute the plan fee exactly, and use `usage.cost` for beyond-limit balance charges.
3. Provide a reconciliation comparison over a chosen window: DuskRouter's summed API list and actual vs provider allowance burn + balance charges, with variance and a note on shared-workspace usage outside DuskRouter.
4. Validate with focused unit tests, full workspace tests, and a read-only live-DB check of captured fields.

## Non-goals
- Reconstructing historical Go rows that never stored provider billing fields.
- Adding new usage-polling HTTP endpoints on the request path.
- Ingesting itemized Open Design Cloud Console usage (option 3), unless the user supplies an authenticated endpoint or export.
- Changing compiled-in plan fee/cap tables from a live provider feed.

## Constraints
- **Compute efficiency (user requirement):** zero extra HTTP calls; read `opencode.allowance`, `opencode.list_cost`, `opencode.billing_source`, `usage.cost` from the already-parsed response `usage` object in `upstream.rs` (existing single pass around L3509). Extend `UsageSnapshot` with a few `Option` fields; add ~3 small inserts to the `attempts` JSON already built on settle in `proxy.rs` (~L5153). No new per-request DB writes, no new DB table on the hot path, no extra JSON parse pass.
- Meter snapshots remain on the existing 60 s allowance poll into `allowance_windows`. Reconciliation aggregation runs on read (API/GUI), never on the request path.
- Shared-account honesty: Go allowance and Open Design credits cover desktop-app and other-agent usage too; reconciliation must flag that variance from traffic outside DuskRouter is expected, never silently attribute it to DuskRouter.
- No double counting: Go and Open Design plan fees are counted once as subscription lines in `analytics.rs`; stored per-request actual is attribution only (`actual_attribution_usd`), never added again to billed cash.
- Preserve uncommitted sibling work in this checkout (`gui.rs`, `proxy.rs`, `audio.rs`, `repair.rs`, assets); edits must be surgical, in-scope functions only, with no commit/branch/worktree.

## Decisions
- **Provider comparator (user choice):** captured per-request provider fields (`opencode.allowance`, `opencode.list_cost`, `usage.cost`, `billing_source`) are the primary comparator; **meter history** retained from the existing 60 s `/v1/usage` poll is the secondary comparator. No Console usage export.
- **Report window (user choice):** default to **provider reset cycles** (monthly, weekly, 5 h anchored to `resetsAt`), with an **arbitrary custom date range** also available.
- **Single canonical actual:** settlement stores one authoritative actual; `analytics`, `api`, and `gui` read the same rule instead of recomputing a second value.
- **Overage vs plan:** rows with `billing_source=balance` or `usage.cost > 0` count as billed cash; allowance-covered rows count only as plan attribution, so the subscription fee is never double counted.
- **Fee/cap precedence:** typed `monthlyCap`/`monthlyPrice` → per-model `go.monthly_usage` cap → built-in default; historical rows keep the cap frozen at settle time.
- **Grouping:** by subscription account where known (`analytics.rs:1923`), otherwise per connection; expose both.
- **Coverage boundary:** windows straddling the first captured row flag pre-capture estimates separately from provider-reported rows rather than mixing them silently.
- **Open Design:** fenced off from Go's captured-field attribution; stays estimate-only (published credit multipliers × list against the shared credit pool) until an authenticated usage source exists; beyond-pool purchases out of scope.

## Approach (chosen: capture provider fields per request, reconcile period sums)
1. **Extraction (`upstream.rs`):** in the existing usage parse, capture `usage.cost`, `usage.opencode.allowance`, `usage.opencode.list_cost`, `usage.opencode.billing_source` into `UsageSnapshot` (already has `upstream_cost_usd` for `usage.cost`). No new parsing.
2. **Persistence (`proxy.rs`, `store.rs`):** on settle, copy those fields into the existing `attempts` JSON with a few inserts. `store.rs:2354-2384` already reads `opencode.list_cost`; add readers for `opencode.allowance` and `billing_source` on the read/analytics path only.
3. **Meter history (`store.rs`, `catalog.rs`):** `allowance_windows` is currently upsert-only (current snapshot, `store.rs:496`). Add an append-only history of meter snapshots (`used_pct`/`remaining_pct`, `reset_ms`, `fetched_ms`) written by the existing 60 s allowance poller only when a reading changes — off the request path.
4. **Go attribution (`pipeline.rs`, `analytics.rs`):** when `opencode.allowance` is present, `actual = allowance × (plan fee / included allowance cap)`, basis `go`; when `billing_source == "balance"` or `usage.cost > 0` for beyond-limit spend, use `usage.cost` (basis `api`); otherwise keep the existing `est × actual_factor` fallback. Keep plan rows out of the billed split so plan fees are not double counted.
5. **Open Design attribution:** keep published credit multipliers × list cost attributed against the plan's shared credit pool (`pricing.rs` OPEN_DESIGN_PLANS), labeled as an estimate; actual = list, basis `api`, fee counted once. No fabricated precision from an unavailable API.
6. **Reconciliation view (`api.rs`, `gui.rs` or report endpoint):** default window = current provider reset cycle (`monthly` / `weekly` / `5h` from `resetsAt`), plus custom date range. Per connection and window, display `API list (DuskRouter)` vs `provider list_cost / catalog estimate`, `Actual (DuskRouter)` vs `provider allowance burn + balance charges`, `Variance`, retained meter snapshots, coverage (provider-reported vs estimated rows), and a shared-usage caveat. Aggregate with SQL over `decisions` + `attempts_json` on read; no per-request work.
7. **Validation:** unit tests for field extraction across OpenAI/Anthropic/Gemini usage shapes, Go settlement with allowance present / absent / balance overage, meter history retention, and reconciliation sums; full `cargo test --workspace`; a live Go response sample (redacted `usage` JSON) to confirm field presence on streaming final chunks and mixed balance cases; read-only live DB check after deploy to confirm new Go rows carry the provider fields.

## Left to the builder
- Exact presentation of the reconciliation view (API JSON plus a compact GUI section vs standalone report endpoint) — smallest useful surface consistent with existing `api.rs`/`gui.rs` patterns.

## Risks / limits
- Provider response shapes are documented for OpenCode Go but must be confirmed against live responses; fields may be absent on streaming final chunks or older connections, so all fallbacks must stay intact.
- Open Design remains an estimate until an authenticated usage source is available.
- Historical rows stay unreconciled; the report should state its start boundary (first row with captured provider fields).
