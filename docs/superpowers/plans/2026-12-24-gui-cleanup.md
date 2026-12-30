# DuskRouter GUI cleanup Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the DuskRouter web GUI condensed and understandable: clearer pick text, a 4-item bottom bar with a menu for the rest, a numbered expandable model catalog grouped by model across connections with blanks filled from models.dev, and the harness-specific Roles page removed.

**Architecture:** All changes are in `crates/server` (Rust/axum + Askama templates, plain CSS/JS). Page work stays in `gui.rs` + templates + `assets/`. The models.dev fill is a fetch at refresh time in `catalog.rs`, filling only fields that are `None`.

**Tech Stack:** Rust, axum, Askama, serde_json, existing reqwest client. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-24-gui-cleanup-design.md`

## Global Constraints

- Dark mode only. No light-mode code.
- Bottom bar: Home, Routers, Activity, Savings. Desktop top nav unchanged.
- Catalog keeps its 50-row cap.
- Tests never hit the real network (local fixture/URL seam).
- API-price basis uses filled prices; Actual basis stays subscription-derived. OpenCode Go keeps declared provider prices.
- models.dev fills only `None` fields; never overwrites existing values; on failure keep last-good data.
- No commits, pushes, branches or worktrees.

## Review Focus

1. models.dev unreachable or slow: refresh still succeeds with last-good data.
2. A model name in models.dev that differs from the provider's name: no price attached to the wrong model.
3. A row with existing provider prices: models.dev must not overwrite them.
4. Two connections offering the same model: the merged row must show each connection's own price, plan and availability, not one blended figure.
5. A model present under only one connection: the merged row must render exactly like a single row.
6. The catalog search and filters must still work after grouping (a filter must not hide a group's only match).

---

### Task 1: Copy, nav and menu

**Files:**
- Modify: `crates/server/templates/base.html` (gear ~L43, bottom nav L51-60)
- Modify: `crates/server/templates/home.html` (feed rows L68-73)
- Modify: `crates/server/src/gui.rs` (`cause_label` L297, `why` ~L3230, headline strings ~L4176-4178)
- Modify: `crates/server/assets/app.css`, `enhance.css`
- Test: `crates/server/src/gui.rs` tests (~L8694)

**Interfaces:**
- Produces: `cause_label(&str) -> String`, same signature, new tier-name output that does not repeat the chip.
- Produces: header menu markup, ids `menu-btn` / `menu-panel`, items Models, Wizard, Settings (Roles removed).

- [ ] Step 1: Change the `cause_label` test to expect a non-duplicating tier label, e.g. `assert_eq!(cause_label("COMPLEX"), "matched its difficulty")`.
- [ ] Step 2: Run `cargo test -p duskrouter-server cause_label`; confirm it fails.
- [ ] Step 3: Map tier-name causes to a phrase that does not repeat the chip tier.
- [ ] Step 4: Remove "you're" from both headline strings; prefix the pick reason with `Why:`.
- [ ] Step 5: Replace the gear anchor with a menu button + panel (no-JS `<details>` allowed) holding Models, Wizard, Settings. Trim the bottom nav to Home, Routers, Activity, Savings.
- [ ] Step 6: `cargo test -p duskrouter-server`, then `cargo test --workspace`; all green.

### Task 2: Catalog grouped by model

**Files:**
- Modify: `crates/server/templates/models.html` (table L200-214)
- Modify: `crates/server/src/gui.rs` (`CatalogRowView` L1906, `catalog_row_to_view` L2795, `catalog_limit` L5924, build_models)
- Modify: `crates/server/assets/app.css`
- Test: `crates/server/src/gui.rs` catalog test (~L7994)

**Interfaces:**
- Produces: `CatalogGroupView { model: String, entries: Vec<CatalogEntryView> }`, `CatalogEntryView { conn: String, conn_label: String, price_label: String, plan_label: String, context_label: String, caps_label: String, tags_label: String, api_label: String, eligible: bool, eligibility_label: String }`.
- Produces: template renders one numbered `<details>` per group; summary shows `#n`, the model name and how many connections carry it; the body lists one line per connection.

- [ ] Step 1: Write a test with two rows for the same model under different connections plus one single-connection model. Assert one group for the shared model with both connections listed, and a single-entry group for the other.
- [ ] Step 2: Run `cargo test -p duskrouter-server catalog`; confirm it fails.
- [ ] Step 3: Group rows by lowercased model name, keeping connection order. Number groups in display order.
- [ ] Step 4: Replace the table with numbered `<details>` groups; keep the filters and the 50 cap.
- [ ] Step 5: `cargo test -p duskrouter-server`, then `cargo test --workspace`; all green.

### Task 3: models.dev fill at refresh

**Files:**
- Modify: `crates/server/src/catalog.rs` (`finish_refresh` L302, `refresh_connection_models` L394)
- Test: `crates/server/src/catalog.rs` tests (~L1769)

**Interfaces:**
- Produces: `pub async fn fetch_models_dev() -> Result<HashMap<String, ModelsDevEntry>, String>`, `ModelsDevEntry { input: Option<f64>, output: Option<f64>, cache_read: Option<f64>, context: Option<u64>, max_output: Option<u64>, vision: Option<bool>, reasoning: Option<bool> }` keyed by model id.
- Consumes: the existing reqwest pattern in `catalog.rs`; a `MODELS_DEV_URL` constant overridable in tests.

- [ ] Step 1: Test `fetch_models_dev` against a fixture with one priced model and one bare model; assert only present fields are parsed.
- [ ] Step 2: Run `cargo test -p duskrouter-server fetch_models_dev`; confirm it fails.
- [ ] Step 3: Implement `fetch_models_dev` with a short timeout; `Err` on any failure.
- [ ] Step 4: In `finish_refresh`, after the PriceBook fill, fill only `None` row fields from models.dev by exact model-id match, or by the `provider/model` id for LiteLLM/custom. Never overwrite a non-`None` value. On `Err`, skip and keep last-good.
- [ ] Step 5: Add a test: a row with existing prices keeps them; a bare row takes models.dev values.
- [ ] Step 6: `cargo test -p duskrouter-server`, then `cargo test --workspace`; all green.

### Task 4: Remove the Roles page

**Files:**
- Modify: `crates/server/src/gui.rs` (`build_roles` L5621, `roles_save_post` L5679, route table ~L7253-7308, `rules_route_roles` L3114)
- Delete: `crates/server/templates/roles.html`
- Modify: `crates/server/templates/base.html` (menu from Task 1)
- Test: `crates/server/src/gui.rs` roles tests

**Interfaces:**
- Consumes: Task 1's menu markup, without a Roles item.
- Produces: `/gui/roles` returns 404; no template or nav reference remains.

- [ ] Step 1: Write a test asserting `/gui/roles` is not routed and the menu has no Roles link.
- [ ] Step 2: Run `cargo test -p duskrouter-server roles`; confirm it fails.
- [ ] Step 3: Remove the roles routes, `build_roles`, `roles_save_post`, the template and the `RolesTemplate` struct. Keep `rules_route_roles` and the `routes` config, since `pipeline.rs resolve_router` still uses them.
- [ ] Step 4: `cargo test -p duskrouter-server`, then `cargo test --workspace`; all green.
