# Zen Free-Model Auto-Include + Claude-Harness Mimic — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax.

**Goal:** Make OpenCode Zen free models auto-available and free-first when an opencode-go key is active (per-provider opt-in), gate paid Zen models on Zen funds, and relay the ACP sidecar's genuine claude-cli identity to Anthropic.

**Architecture:** Four code pieces: (1) `is_free_ref_parts` carve-out so Go-account `-free` models are free-first; (2) a per-provider `autoIncludeFree` flag that auto-adds `-free` models to the grouped catalog; (3) Claude-bound requests relay the sidecar's claude-cli UA/session headers/system framing instead of DuskRouter's; (4) a Zen balance query gates paid-Zen inclusion. Free-first stays a routing partition (cache.rs), not member order.

**Tech Stack:** Rust (duskrouter-server + core crates), cargo test, serde JSON config.

**Spec:** `docs/superpowers/specs/2026-12-31-zen-free-auto-include-design.md`

## Global Constraints

- Repo: `C:/Users/<user>/Project-DarkRouter`. Build/test: `cargo test` from repo root; per-lane `CARGO_TARGET_DIR` under `%TEMP%\opencode` to avoid contention.
- Explicit `kind` ("free"/"paid") on a provider entry still wins over heuristics in `is_free_ref_parts`.
- Go/Zen **non-free** path unchanged: derived-opaque `x-opencode-session` + `duskrouter/1.0` UA.
- `redact_session_ids` still strips raw `ses_*` tokens on every path.
- No new provider types; reuse `opencode-go` / `opencode-zen` connections.
- Zen balance endpoint unconfirmed: implement the query behind a trait/function with a manual `funded` flag fallback if no endpoint exists.

## Review Focus

- A Go-account `-free` model that is also explicitly `kind: "paid"` must stay paid (explicit kind wins) — pinned by Task 1.
- `autoIncludeFree` on a connection with no active key must not add models — pinned by Task 3.
- Claude mimic must not leak the OpenCode caller's raw `ses_*` id upstream — pinned by Task 4.
- Zen funds = 0 must exclude paid Zen models from default inclusion — pinned by Task 5.
- A `-free` Go model with an exhausted weight (0.0) must not be free-first-picked — pinned by Task 1 (cache partition unchanged, but the carve-out feeds it).

---

### Task 1: Go-account `-free` free-first carve-out

**Files:**
- Modify: `crates/core/src/allowance.rs:545-583` (`is_free_ref_parts`)
- Test: `crates/core/src/allowance.rs` unit tests (add to existing `#[cfg(test)] mod tests`)

**Interfaces:**
- Produces: `is_free_ref_parts(provider, model, providers) -> bool` — now returns `true` for a Go-typed provider whose `model` ends `-free`, unless explicit `kind: "paid"`.

- [ ] **Step 1: Write failing test** — in `allowance.rs` tests: a provider entry `{type:"opencode-go", plan:"go"}` with model `deepseek-v4.1-flash-free` returns `true`; same provider with `kind:"paid"` returns `false`; a non-Go provider with `-free` still `true`; a Go provider with a non-`-free` model still `false`.
- [ ] **Step 2: Run** `cargo test -p duskrouter-core allowance` — expect FAIL (Go branch returns false).
- [ ] **Step 3: Implement** — in the `is_go` branch (allowance.rs:575-581), before `return false`, add: if `model.ends_with("-free")` and explicit kind is not `"paid"`, `return true`. Keep explicit `kind` handling above unchanged.
- [ ] **Step 4: Run** `cargo test -p duskrouter-core allowance` — expect PASS.
- [ ] **Step 5: Commit** `feat: Go-account -free models count as free-first`

---

### Task 2: `autoIncludeFree` per-provider config option

**Files:**
- Modify: `crates/server/src/connections.rs:221` (`ConnectionConfig` struct — add `auto_include_free: bool`, serde default false)
- Modify: `crates/server/src/config_store.rs` (parse/emit the field under `duskrouter.connections[id]`)
- Modify: `crates/server/src/gui.rs` (surface the toggle on opencode-go provider rows)
- Test: `crates/server/src/connections.rs` or `config_store.rs` unit tests

**Interfaces:**
- Produces: `ConnectionConfig.auto_include_free: bool` (default `false`), readable by Task 3.

- [ ] **Step 1: Write failing test** — parse a config with `duskrouter.connections.opencode-go.autoIncludeFree: true`; assert `ConnectionConfig.auto_include_free == true`; default (absent) is `false`.
- [ ] **Step 2: Run** `cargo test -p duskrouter-server connections` — expect FAIL (field unknown).
- [ ] **Step 3: Implement** — add the field + serde `#[serde(default)]` to `ConnectionConfig`; wire parse/emit in `config_store.rs`; add the GUI toggle.
- [ ] **Step 4: Run** — expect PASS.
- [ ] **Step 5: Commit** `feat: autoIncludeFree per-provider option`

---

### Task 3: Auto-add `-free` models to the grouped catalog

**Files:**
- Modify: `crates/server/src/grouping.rs:503` (`grouped_catalog_rows`) — when a Go connection is active with `auto_include_free`, append its `-free` catalog rows to the grouped output.
- Test: `crates/server/src/grouping.rs` unit tests

**Interfaces:**
- Consumes: `ConnectionConfig.auto_include_free` (Task 2); catalog rows from the connection's model list.
- Produces: grouped catalog includes the `-free` rows; they appear in `/v1/models` and as group members.

- [ ] **Step 1: Write failing test** — a Go connection active with `auto_include_free: true` and a catalog containing `deepseek-v4.1-flash-free`; assert the `-free` row appears in `grouped_catalog_rows` output and under its normalized group key. With `auto_include_free: false`, assert it does not. With the connection inactive, assert it does not.
- [ ] **Step 2: Run** `cargo test -p duskrouter-server grouping` — expect FAIL.
- [ ] **Step 3: Implement** — in `grouped_catalog_rows`, when the connection is active and `auto_include_free`, append `-free` rows before the alphabetical member sort (order within group stays alphabetical; free-first is the routing partition, not this list).
- [ ] **Step 4: Run** — expect PASS.
- [ ] **Step 5: Commit** `feat: auto-include -free models in grouped catalog`

---

### Task 4: Relay the sidecar's claude-cli identity to Anthropic

**Files:**
- Modify: `crates/server/src/connections.rs:569` (`headers_for_connection` — Anthropic/ClaudeToken arm)
- Modify: `crates/server/src/acp_client/client.rs:452` (clientInfo currently announces "duskrouter")
- Modify: `crates/server/src/claude_sidecar.rs` (relay sidecar identity; secret check stays)
- Test: `crates/server/src/connections.rs` unit tests + a wire-style test via the e2e harness mock

**Interfaces:**
- Consumes: the ACP sidecar's claude-cli identity (UA/version, `x-claude-code-session-id`/parent headers, Claude Code system framing).
- Produces: Anthropic-bound requests carry the sidecar's claude-cli UA + session headers; `ses_*` caller tokens redacted.

- [ ] **Step 1: Write failing test** — an Anthropic-bound request through `headers_for_connection` carries `user-agent: claude-cli/<sidecar-version>` (not `duskrouter/1.0`) and a derived `x-claude-code-session-id`; a raw `ses_openctest` in the caller identity is redacted to `[session-id]` in the body; the ACP clientInfo no longer announces "duskrouter".
- [ ] **Step 2: Run** `cargo test -p duskrouter-server connections` — expect FAIL.
- [ ] **Step 3: Implement** — in the Anthropic/ClaudeToken arm, source UA + session headers from the sidecar (read the sidecar's claude-cli identity; don't hardcode a version); set ACP clientInfo to the sidecar's claude-cli name; relay the sidecar's Claude Code system framing; keep `redact_session_ids`.
- [ ] **Step 4: Run** — expect PASS.
- [ ] **Step 5: Commit** `feat: relay sidecar claude-cli identity to Anthropic`

---

### Task 5: Zen funds gate for paid-Zen inclusion

**Files:**
- Create: `crates/server/src/zen_balance.rs` (query Zen balance; manual `funded` flag fallback)
- Modify: `crates/server/src/connections.rs` (paid-Zen inclusion reads the funded flag)
- Modify: `crates/server/src/grouping.rs` or catalog build (paid-Zen rows included by default only when funded)
- Test: `crates/server/src/zen_balance.rs` unit tests

**Interfaces:**
- Consumes: Zen balance (API query if an endpoint exists, else manual `funded` flag on the zen connection).
- Produces: `zen_funded: bool` consumed by the catalog/grouping paid-Zen inclusion.

- [ ] **Step 1: Write failing test** — a `opencode-zen` connection with `funded: true` (or balance > 0) includes its paid models by default; `funded: false` / balance 0 excludes them; no zen connection → no paid-zen rows.
- [ ] **Step 2: Run** `cargo test -p duskrouter-server zen_balance` — expect FAIL.
- [ ] **Step 3: Implement** — `zen_balance.rs` exposes `funded(conn) -> bool`: query the Zen balance endpoint if one exists (confirm at implementation; if none, use the manual `funded` flag); wire the gate into paid-Zen catalog inclusion.
- [ ] **Step 4: Run** — expect PASS.
- [ ] **Step 5: Commit** `feat: gate paid-Zen inclusion on Zen funds`

---

## Parallel split

Two implementers, disjoint files except `connections.rs`:
- **Child 1 (free-model):** Tasks 1, 2, 3 — owns `allowance.rs`, `grouping.rs`, `config_store.rs`, `gui.rs`, and the `ConnectionConfig` struct region of `connections.rs`.
- **Child 2 (Claude mimic + Zen funds):** Tasks 4, 5 — owns the `headers_for_connection` region of `connections.rs`, `acp_client/client.rs`, `claude_sidecar.rs`, `zen_balance.rs`.

**Overlap:** `connections.rs` — Child 1 edits the `ConnectionConfig` struct (Task 2); Child 2 edits `headers_for_connection` (Task 4). Each writes `connections.rs.courier-<sessionid>` for its region; the primary merges, resolves, deletes the duplicate, and verifies fresh.

**Cross-child interface:** Child 2 produces `zen_funded: bool`; Child 1's catalog/grouping reads it for paid-Zen inclusion (Task 5 gate, Task 3 catalog). Declared in both packets.

## Execution

Subagent-driven: fresh implementer per task pair, fresh reviewer per task, whole-branch review at the end.