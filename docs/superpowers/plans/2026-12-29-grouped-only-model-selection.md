# Grouped-Only Model Selection Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show and save only bare grouped model keys everywhere in the GUI (except the canonical `/v1/models` list), migrate saved auto-router tiers to grouped keys, close the warm-pin exhaustion gap, and add plain-language calculation explanations on Savings and Routers.

**Architecture:** One canonical grouped-key helper in `grouping.rs` (built from `catalog.models_by_conn` + `grouping_of(doc)`, including singletons and excluding `api=systemone`) feeds the Routers/Models/API-key pickers; `gui.rs` allows saving bare grouped keys; `config_store.rs` migrates saved routers once on load; `proxy.rs` re-checks allowance exhaustion before re-fronting a warm grouped pin. Existing `proxy.rs` tier expansion (`grouped_members`) and `decide()` cost/exhaustion logic already provide cheapest-actual-cost and failover.

**Tech Stack:** Rust (axum, Askama, serde_json, SQLite catalog), plain HTML templates with `data-autosave` + `assets/app.js`.

**Spec:** `docs/superpowers/specs/2026-12-29-grouped-only-model-selection-design.md`

## Global Constraints

- No commits, branches, worktrees, pushes, or live config mutation. Shared workspace `C:\Users\<user>\Project-Duskrouter`; native edit tool only; never rewrite source via PowerShell/Node.
- Shell timeout ≤300000 ms; never print secrets.
- Canonical exception: `/v1/models` keeps grouped entries with `groupMembers` plus provider-qualified entries for unticked/force-allowed models; no change to its output.
- Pinned copy bans: no "shop" in `savings.html` or `gui.rs` user strings (`grid_savings.rs:504-517`); no "model ref", "server-side", `opencode-go/`, ` lan ` in rendered savings/routers text (`gui.rs:22575-22650`). Preserve all exact strings in `#savings-how` (`grid_savings.rs:172-189`) and all router `data-tier`/`data-row-open`/`name="mode"` ordering (`gui.rs:26063-26085`).
- No new CSS; reuse `.muted` and `.disclosure`. Every `<details>` in the 60s-polled savings body needs a unique `data-open-key`.
- Serving, allowance, balancing, and failover semantics unchanged except the warm-pin exhaustion re-check.

## Review Focus

| Input / condition | Expected behavior | Owning test |
|---|---|---|
| Saved tier `opencode/muse-ember-1.1-free#xhigh` | Migrates to bare `muse-ember-1.1`, expands to live groupable members and serves | Task 3 |
| Unticked `claude-bridge/claude-sonnet-5-6#xhigh` | Kept verbatim (no groupable bare key), not dropped or broken | Task 3 |
| Dead `local/swift-qwen4-35b#xhigh` | Kept verbatim (no silent data loss) | Task 3 |
| Existing `shareGroups` with conn refs | Cleared to `{}` on migration; bare ladder passes validation | Task 3 |
| Saving a known bare grouped key in a tier cell | Accepted; arbitrary unknown bare string still rejected | Task 2 |
| Warm session pin on an exhausted group member | Re-checks exhaustion before re-fronting; picks another group member | Task 3 |
| Models settings page unticked-provider rows | Folded into grouped rows only | Task 2 |
| Savings / Routers explanation copy | Lay terms accurate, no banned strings, `#savings-how` exact pins intact | Task 4 |

---

### Task 1: Canonical grouped-key catalog helper

**Files:**
- Modify: `crates/server/src/grouping.rs`
- Test: `crates/server/src/grouping.rs` (tests module)

**Interfaces:**
- Consumes: `grouping_of`, `provider_groupable`, `model_split`, `config_store::normalized_model_key`, `catalog::models_by_conn` (`BTreeMap<String, Vec<String>>`).
- Produces: `pub fn grouped_catalog_rows(doc: &Value, by_conn: &BTreeMap<String, Vec<String>>) -> Vec<Value>` — one row per bare grouped key with `ref` = `model` = key, `grouped: true`, `groupMembers: [conn/model]`, sorted by key; strict groups (≥2 groupable members) **plus singletons**, honoring `split_models`, `provider_groupable` ticks, `join_models`, and excluding `api=systemone` rows (judge-only); returns empty when `!grouping_of(doc).auto_group`.

- [ ] **Step 1: Write the failing test**

Add `grouped_catalog_rows_strict_singletons_and_exclusions` asserting: ticked providers `opencode-go`, `opencode`, `opendesign` with `muse-ember-1.1` and `x-free` → bare `muse-ember-1.1` with 3 `groupMembers` and bare `x` (from `x-free`) as singleton; unticked `openrouter` excluded; `api=systemone` row excluded; `split_models: {"muse-ember-1.1"}` emits individual rows or drops grouping as configured; `autoGroup: false` → empty. Show RED.

- [ ] **Step 2: Implement helper**

Build from `by_conn` filtered by `direct_row_ok`-equivalent eligibility (callers pass already-filtered `models_by_conn`), skip `api=systemone` via caps check or caller-provided filter, group by `normalized_model_key`, apply `provider_groupable` per member, `model_split`, `join_models`. Emitted row shape matches `collapse_picker_rows` (`ref`/`model`/`grouped`/`groupMembers`).

- [ ] **Step 3: Verify**

Run `cargo test -p duskrouter-server --lib --release grouped_catalog_rows_strict_singletons_and_exclusions` and `grouping::tests`.

### Task 2: Grouped-only GUI pickers, Models page, and bare-key save

**Files:**
- Modify: `crates/server/src/gui.rs`, `crates/server/templates/models.html` (reuse existing `⋮` menu on grouped rows)

**Interfaces:**
- Consumes: `grouping::grouped_catalog_rows`, `grouping::grouped_key_set`, `config_store::normalized_model_key`.
- Produces: `/gui/routers` tier/blank/trial/baseline `<select>` options with `value` = bare grouped key; `/api/catalog/options` parity; `/gui/models` grouped-only rows; API key `key_model_picker_options` bare grouped keys; `build_router_save_doc` accepts known bare grouped keys.

- [ ] **Step 1: Write failing tests**

In `gui.rs` tests: (a) `routers_picker_options_are_grouped_only` — options from grouped catalog rows contain no `conn/model` values, current `opencode-go/muse-ember-1.1#max` normalizes to selected bare `muse-ember-1.1`; (b) `router_save_accepts_known_bare_grouped_key` — bare `muse-ember-1.1` saves, unknown bare `nope` still 400; (c) `models_page_lists_grouped_rows_only` — unticked provider does not add an individual row; (d) `key_model_picker_options_grouped_only`. Show RED.

- [ ] **Step 2: Implement**

`build_routers` `picker_rows` (~:10483): replace raw catalog rows with `grouped_catalog_rows(&config, &by_conn)`; normalize `trial_cur`/`baseline_cur`/`cell.ref_str` to `normalized_model_key` for `picker_options` current matching. `catalog_options_get` (~:14327): reuse `grouped_catalog_rows` for singleton parity. `build_router_save_doc` (~:10784-10793): allow empty-provider cell when `grouped_key_set(&config, ...).contains(&cell.model)`; keep rejecting other bare strings; ensure `reconcile_draft_variants` (~:11273) leaves bare cells unchanged. `build_model_list_full` (~:3880): fold all provider copies of a normalized key into one grouped row. `key_model_picker_options` (~:15083): grouped keys + router IDs.

- [ ] **Step 3: Verify**

Focused tests + `cargo test -p duskrouter-server --lib --release gui::tests` + `node --test crates/server/assets/*.test.cjs` with `NODE_PATH=C:\Users\<user>\AppData\Local\Temp\opencode\grid-harness\node_modules`.

### Task 3: Conditional saved-tier migration + warm-pin exhaustion re-check

**Files:**
- Modify: `crates/server/src/config_store.rs`, `crates/server/src/proxy.rs`

**Interfaces:**
- Consumes: `normalized_model_key`, `grouped_members`, `catalog.models_by_conn`, `config_store::advertised_*` unchanged.
- Produces: `pub fn migrate_router_tiers_to_grouped_keys(doc: &Value, by_conn: &BTreeMap<String,Vec<String>>) -> (Value, bool)` (changed flag), called once on load and idempotent.

- [ ] **Step 1: Write failing tests**

In `config_store.rs`: `migrate_tiers_only_groupable_refs` with live-shaped catalog (`muse-ember-1.1`, `claude-haiku-5-5`, `claude-sonnet-5-6` unticked, `swift-qwen4-35b` absent) — asserts `opencode/muse-ember-1.1-free#xhigh` → `muse-ember-1.1`, dedupe of 6→4 sub SIMPLE refs, `claude-bridge/claude-sonnet-5-6#xhigh` kept, `local/swift-qwen4-35b#xhigh` kept, `shareGroups` cleared to `{}`, second pass returns changed=false. In `proxy.rs`: `warm_pin_exhausted_group_member_not_refronted` — warm pin to exhausted member is not re-fronted; another group member is chosen. Show RED.

- [ ] **Step 2: Implement**

`config_store.rs`: migration over `auto.routers.*` and inherited `auto.tiers` — map `conn/model[#variant]` to bare `normalized_model_key(model)` only when `grouped_members(doc, by_conn, &key)` returns ≥1 groupable member; dedupe refs per line and collapse multi-cell share-group lines to one bare cell when members share a key; preserve tier/line order; set each router's `shareGroups` to `{}`; call from `build_runtime`/`load` migration chain before parse/validate, persist once via normal save path. `proxy.rs:1935-1952`: before re-fronting warm grouped pin, check exhaustion/weight via the same allowance data used by `choose_rung_share_dw`; if exhausted, skip re-front and keep the chosen member.

- [ ] **Step 3: Verify**

Focused tests + full `cargo test --workspace --release -- --test-threads=8`.

### Task 4: Plain-language calculation explanations on Savings and Routers

**Files:**
- Modify: `crates/server/templates/savings.html`, `crates/server/templates/routers.html`
- Test: `crates/server/tests/grid_savings.rs`, `crates/server/src/gui.rs` (new render assertions)

**Interfaces:**
- Consumes: existing template variables only (no new Rust fields).
- Produces: accurate lay-terms explanation on both pages passing all pinned copy tests.

- [ ] **Step 1: Write failing tests**

Add render assertions: savings `#savings-how` contains "plan fees for the period" and "published API prices"; routers contains `data-open-key="routers-how"` and "5-hour or weekly limit"; both pass `rendered_pages_hide_security_mechanism_copy`. Show RED.

- [ ] **Step 2: Add copy**

Extend `#savings-how` (`savings.html` before :70) with one `<p class="muted">`: "In plain terms: &ldquo;Really paid&rdquo; is your plan fees for the period (spread across the tokens you used) plus any pay-per-token bills. &ldquo;Saved&rdquo; is what those same requests would cost at the baseline model's published API prices minus what you actually spent. Plans already paid for count as a small per-request share, so DuskRouter uses them before pay-as-you-go; unknown prices show as —, never $0." Add after `routers.html:57`: `<details class="disclosure" data-open-key="routers-how"><summary>How models are chosen</summary><p class="muted">Difficulty picks a tier, and within that tier DuskRouter uses the lowest actual-cost group: free and already-paid plans first, then pay-as-you-go. A group is the same model offered by several providers; calling a group directly also picks cheapest and fails over inside that group. When a plan reaches its 5-hour or weekly limit, DuskRouter automatically moves to another provider in the group, or escalates to the next tier if a cheaper model is available there.</p></details>`. Preserve all existing exact strings and avoid banned substrings.

- [ ] **Step 3: Verify**

`cargo test --workspace --release -- --test-threads=8` and `node --test crates/server/assets/*.test.cjs`.

---

## Execution order and rollout

Task 1 first (shared grouped helper). Then Tasks 2, 3, 4 in parallel (disjoint file ownership). Fresh reviewer per wave, full host gate + Docker build, then one bundled release deploy with live read-only verification of `/gui/routers` grouped options, `/gui/models` grouped-only rows, `/v1/models` unchanged canonical shape, and both new explanations.
