# Model Advertisement Controls Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let the user check/uncheck which providers and which individual models are advertised in `GET /v1/models`, with provider controls beside auto-grouping ticks and per-model menu overrides pre-populated from the provider selection.

**Architecture:** Two nested `duskrouter.*` config fields (`advertisedProviders`, `advertisedModels`) are parsed/validated once in `config_store.rs`, consumed by the GUI (Dynamic Weighting provider column + Models row `⋮` menu) and by `proxy.rs::get_models` when building the advertised listing from the full live catalog. Listing-only; serving and auto-grouping semantics unchanged.

**Tech Stack:** Rust (axum, Askama, serde_json, SQLite catalog), plain HTML forms with `data-autosave` + `assets/app.js`, CSS in `app.css`/`enhance.css`.

**Spec:** `docs/superpowers/specs/2026-12-29-model-advertisement-design.md`

## Global Constraints

- No commits, branches, worktrees, pushes, or deploys. Shared workspace `C:\Users\<user>\Project-Duskrouter`; native edit tool only; never rewrite source via PowerShell or Node.
- Shell timeout at most 300,000 ms; never print secrets.
- New config fields live under `duskrouter.*` only (PUT `/api/config` allowlist at `api.rs:6099`), and must not contain `secret`, `token`, or `apiKey` in their names (`gate_config_write` strips those).
- `MODEL_SORT_COLUMNS` and `models_columns_are_grid_contract_with_deepswe` stay exact: no new Models column and no server-rendered detail row.
- Existing `duskrouter.exposeDirectModels`, `dynamicWeighting.autoGroup`/`autoGroupProviders`, share-group seeding, per-key `allowedModels`, and catalog schema are unchanged.
- Full workspace gate must pass (`cargo test --workspace --release -- --test-threads=8` equivalent on host) plus asset tests (`node --test crates/server/assets/*.test.cjs`).

## Review Focus

| Input / condition | Expected behavior | Owning test |
|---|---|---|
| `advertisedProviders` absent vs explicit `[]` | Absent = all advertised; `[]` = none. Must round-trip distinctly. | Task 1 Step 1 |
| Provider Advertise off, one model explicitly allowed (`true`) | Only that `conn/model` appears in `/v1/models`; its provider's other models do not. | Task 4 Step 1 |
| Provider Advertise on, one model explicitly disallowed (`false`) | That model (or grouped key) is absent from `/v1/models` and `/v1/models/{id}` returns 404. | Task 4 Step 1 |
| Model only offered by one advertised provider | Listed once as a bare grouped key with `groupMembers` (including single-provider groups). | Task 4 Step 1 |
| Unticked-for-grouping providers (e.g. OpenRouter 466 rows) | Advertised by default as individual `conn/model` entries until their Advertise tick is removed. | Task 4 Step 1 |
| Per-model `⋮` menu initial state | Pre-checked from provider Advertise tick; explicit `advertisedModels` override wins. | Task 3 Step 1 |
| Untick-all Advertise on Dynamic Weighting | Must be distinguishable from form-not-submitted via hidden presence marker; auto-group ticks and `autoGroupProviders` untouched. | Task 2 Step 1 |
| Stale `config_revision` on per-model save | 409 JSON, no config mutation. | Task 3 Step 1 |
| Restricted API key + new advertised list | `filter_models_for_key` still hides disallowed models. | Task 4 Step 1 |

---

### Task 1: Advertisement config fields and predicates

**Files:**
- Modify: `crates/server/src/config_store.rs` (parse ~:805-818, validate ~:2237-2257, tests ~:3872+)

**Interfaces:**
- Consumes: `parse_duskrouter_settings` / `validate_duskrouter_inner`, `duskrouter.connections` keys.
- Produces (public in `config_store`):
  - `pub fn advertised_provider_ids(doc: &Value) -> Option<HashSet<String>>` — `None` = no `advertisedProviders` key (all advertised); `Some(set)` = explicit allowlist (empty set = none).
  - `pub fn provider_advertised(doc: &Value, conn: &str) -> bool`
  - `pub fn advertised_model_override(doc: &Value, key: &str) -> Option<bool>` — `key` is `conn/model` or bare normalized group key; `None` = follow provider tick.
  - `pub fn direct_row_advertised(doc: &Value, conn: &str, model: &str) -> bool` — override for `format!("{conn}/{model}")` wins, else `provider_advertised`.
  - `pub fn gui_row_advertised(doc: &Value, row_key: &str, providers: &[String]) -> bool` — explicit override for `row_key` wins, else all `providers` satisfy `provider_advertised` (empty providers = true).

- [ ] **Step 1: Write the failing test**

In `config_store.rs` tests, add `advertisement_config_absent_vs_empty_and_predicates`:
- `json!({})` → `advertised_provider_ids == None`, `provider_advertised(doc,"ore") == true`, `direct_row_advertised(doc,"ore","m") == true`, `gui_row_advertised(doc,"muse-ember-1.1",&["opencode-go".into(),"opendesign".into()]) == true`.
- `json!({"duskrouter":{"advertisedProviders":[]}})` → `advertised_provider_ids == Some(HashSet::new())`, `provider_advertised(doc,"ore") == false`, `direct_row_advertised(doc,"ore","m") == false`.
- `json!({"duskrouter":{"advertisedProviders":["opencode-go"],"advertisedModels":{"ore/special":true,"muse-ember-1.1":false}}})` → `provider_advertised(doc,"opencode-go") == true`, `provider_advertised(doc,"ore") == false`, `direct_row_advertised(doc,"ore","special") == true`, `direct_row_advertised(doc,"ore","other") == false`, `gui_row_advertised(doc,"muse-ember-1.1",&["opencode-go".into()]) == false`, `advertised_model_override(doc,"muse-ember-1.1") == Some(false)`.
- `validate_duskrouter(&json!({"duskrouter":{"advertisedProviders":["a"],"advertisedModels":{"a/b":false}}}))` succeeds; non-string array element and non-bool map value fail.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p duskrouter-server --lib --release advertisement_config_absent_vs_empty_and_predicates`
Expected: FAIL (helpers not defined).

- [ ] **Step 3: Implement the fields and predicates**

Parse `advertisedProviders` as `Option<Vec<String>>` and `advertisedModels` as `HashMap<String,bool>` in `parse_duskrouter_settings`; validate array-of-non-empty-strings and string→bool map in `validate_duskrouter_inner` (tolerate absent/null). Add the five helper functions above in `config_store.rs`. Do not change `autoGroupProviders` handling.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p duskrouter-server --lib --release advertisement_config_absent_vs_empty_and_predicates`
Expected: PASS.

- [ ] **Step 5: Commit**

No commit (standing instruction: do not commit).

---

### Task 2: Dynamic Weighting provider Advertise checkboxes

**Files:**
- Modify: `crates/server/src/gui.rs` (DwProviderRow ~:4669, `build_dynamic_weighting` ~:12014, `dynamic_weighting_post` ~:12124, tests ~:20955-21049)
- Modify: `crates/server/templates/dynamic_weighting.html` (form3 ~:81-92)

**Interfaces:**
- Consumes: `config_store::advertised_provider_ids`, `advertised_provider_ids(doc).map_or(true, |s| s.contains(id))`.
- Produces: `DwProviderRow` gains `advertised: bool`; `duskrouter.advertisedProviders` written as `Option<Vec<String>>` by `dynamic_weighting_post` (absent only when marker missing, `[]` when marker present and none checked).

- [ ] **Step 1: Write the failing test**

Add `dw_post_saves_advertised_providers_without_touching_autogroup` in `gui.rs` tests:
- Post `duskrouter.dynamicWeighting.autoGroup=1`, `autoGroupProvider=opencode-go`, `advert_conn_form_present=1`, `advertiseProvider=opencode-go`, `_csrf=<valid>`.
- Assert saved `doc["duskrouter"]["dynamicWeighting"]["autoGroupProviders"] == ["opencode-go"]` and `doc["duskrouter"]["advertisedProviders"] == ["opencode-go"]`.
- Post again with `advert_conn_form_present=1` and no `advertiseProvider`; assert `advertisedProviders == []` and `autoGroupProviders` unchanged.
- Add `dw_provider_row_advertised_reflects_provider_tick` asserting `DwProviderRow.advertised` is `false` for a conn excluded by `advertisedProviders`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p duskrouter-server --lib --release dw_post_saves_advertised_providers_without_touching_autogroup`
Expected: FAIL.

- [ ] **Step 3: Implement checkboxes and save**

Add `advertised: bool` to `DwProviderRow` and populate in `build_dynamic_weighting`. Add an **Advertise** checkbox `name="advertiseProvider" value="{{p.id}}"` beside the existing `autoGroupProvider` checkbox in `templates/dynamic_weighting.html`, plus hidden `advert_conn_form_present` marker in the same form. In `dynamic_weighting_post`, if `advert_conn_form_present` is set, replace `doc["duskrouter"]["advertisedProviders"]` with the checked list (possibly `[]`); otherwise preserve it verbatim. Keep all `autoGroup` / `autoGroupProviders` logic unchanged.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p duskrouter-server --lib --release dw_`
Expected: PASS (all DW tests including new ones).

- [ ] **Step 5: Commit**

No commit.

---

### Task 3: Per-model `⋮` advertise menu and save handler

**Files:**
- Modify: `crates/server/src/gui.rs` (`ModelListView` ~:3564, `ModelsTemplate` ~:4784, `build_models` ~:13224, new POST handler, routes ~:16042)
- Modify: `crates/server/templates/models.html` (Model cell ~:47-62)

**Interfaces:**
- Consumes: `config_store::gui_row_advertised`, `advertised_model_override`, `gui_config_revision` (~:570), `autosave_stale` (~:11195), `autosave_ok_rev` (~:11231).
- Produces: `ModelListView.advertised: bool`; `ModelsTemplate.config_revision_field: String`; route `POST /gui/models/advertise` with fields `row_key`, `advertise` (`1` or absent), `config_revision`, `_csrf`. Writes `doc["duskrouter"]["advertisedModels"][row_key] = bool`.

- [ ] **Step 1: Write the failing test**

Add `models_advertise_post_overrides_provider_tick_and_guards_revision` in `gui.rs` tests:
- With `advertisedProviders: ["opencode-go"]` and no explicit override, GET `/gui/models` (or `build_model_list_full` + view) shows a grouped row (`row_key = "muse-ember-1.1"`, providers `["opencode-go","opendesign"]`) with `advertised == false`, and a single-provider row with `advertised == true`.
- POST `/gui/models/advertise` with `row_key="muse-ember-1.1"`, `advertise=1`, valid CSRF/revision → 200/redirect, saved `doc["duskrouter"]["advertisedModels"]["muse-ember-1.1"] == true`, `advertisedProviders` unchanged.
- POST same with stale `config_revision` → 409 JSON, no config change.
- POST `row_key="muse-ember-1.1"` with no `advertise` → saved override `false`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p duskrouter-server --lib --release models_advertise_post_overrides_provider_tick_and_guards_revision`
Expected: FAIL.

- [ ] **Step 3: Implement menu and handler**

Add `advertised: bool` to `ModelListView`, computed via `gui_row_advertised(config, &row_key, &providers)` (reuse the providers already unioned in `build_model_list_full`). Add `config_revision_field` to `ModelsTemplate` and pass from `models_get`. In `templates/models.html`, inside the existing Model cell add `<details class="keys-menu"><summary class="keys-menu-btn" aria-label="Advertise options">⋮</summary><form method="post" action="/gui/models/advertise" data-autosave data-config-revision="{{config_revision_field}}">…<input type="checkbox" name="advertise" value="1" {% if m.advertised %}checked{% endif %}>Advertise in model list…</form></details>` (hidden `row_key`, `_csrf`, hidden `models_advertise_form_present` marker, `<p class="autosave-status">` as in DW/settings). Add `POST /gui/models/advertise` handler following `dynamic_weighting_post`: CSRF, `autosave_stale` before mutation, set only `doc["duskrouter"]["advertisedModels"][row_key]`, `backend.save_config`, `autosave_ok_rev` or PRG redirect. No new table column, no hidden detail row.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p duskrouter-server --lib --release models_advertise_post_overrides_provider_tick_and_guards_revision`
Expected: PASS; also run `node --test crates/server/assets/*.test.cjs` and `models_columns_are_grid_contract_with_deepswe`.

- [ ] **Step 5: Commit**

No commit.

---

### Task 4: Advertised full-catalog `/v1/models` listing

**Files:**
- Modify: `crates/server/src/proxy.rs` (`get_models` ~:5464-5495, `get_model_by_id` ~:5498, direct/grouped helpers ~:1156-1330, tests ~:8312/9202)

**Interfaces:**
- Consumes: `config_store::provider_advertised`, `direct_row_advertised`, `advertised_model_override`, `config_store::normalized_model_key`, `catalog.models_by_conn`, `catalog::direct_row_ok`, `grouping::grouped_keys`/`grouped_key_for`, `pipeline::picker_model_ids`, `filter_models_for_key`.
- Produces: `get_models` output with picker IDs + advertised catalog entries + judge rows; `get_model_by_id` 404s for hidden advertised IDs.

- [ ] **Step 1: Write the failing test**

Add `advertised_catalog_models_list_grouped_and_unticked_individually` in `proxy.rs` tests with a catalog containing `conA/shared-model`, `conB/shared-model`, `conA/solo`, `ore/ore-only` (plus an ineligible/hidden row):
- No `advertisedProviders` → `shared-model` listed once with `groupMembers` `[conA/shared-model, conB/shared-model]`, `solo` listed once as a bare group key with `groupMembers` `[conA/solo]`, `ore/ore-only` listed as its own id. Hidden/ineligible row absent.
- `advertisedProviders: ["conA","conB"]` → `ore/ore-only` absent; `shared-model` still has both members.
- Add `advertisedModels: {"ore/ore-only": true, "shared-model": false}` → `ore/ore-only` present again, `shared-model` and its member direct ids absent, `GET /v1/models/conA%2Fshared-model` 404.
- Assert picker IDs and judge rows still present.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p duskrouter-server --lib --release advertised_catalog_models_list_grouped_and_unticked_individually`
Expected: FAIL.

- [ ] **Step 3: Implement the advertised catalog pass**

In `get_models`, replace the config-referenced direct/grouped portion with a pass over `catalog.models_by_conn` (filtered by `direct_row_ok`):
- Collect advertised rows (`direct_row_advertised(doc, conn, model)`), group by `normalized_model_key` using the existing grouping rules (respect `grouping::grouping_of(doc)` split/join), and emit one `direct_model_object` per group keyed by the bare normalized key with `grouped: true` and `groupMembers` (skip if `advertised_model_override(doc, key) == Some(false)` or key collides with picker IDs/slugs).
- Emit rows from non-advertised providers individually as `conn/model` only when `advertised_model_override(doc, &format!("{conn}/{model}")) == Some(true)`.
- Keep `picker_model_object` and `judge_model_objects` calls, `filter_models_for_key`, and `direct_models_enabled` early gate (`exposeDirectModels=false` still disables direct/grouped listing and POST). Make `get_model_by_id` apply the same advertised predicate to `conn/model` and bare group keys.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p duskrouter-server --lib --release advertised_catalog_models_list_grouped_and_unticked_individually`; then `cargo test --workspace --release` and `node --test crates/server/assets/*.test.cjs`.
Expected: all PASS.

- [ ] **Step 5: Commit**

No commit.

---

### Task 5: Remove `/api/grouping` and the orphaned GUI grouping panel

**Files:**
- Modify: `crates/server/src/api.rs` (delete `get_grouping`/`put_grouping` :5329-5396, route :6412, test `grouping_read_returns_full_groups_and_catalog` ~:11528-11580)
- Modify: `crates/server/src/gui.rs` (delete `GroupingPartialTemplate` :5010-5018, `grouping_summary_label` :5022-5024, `ModelsTemplate.grouping_html` :4799 + assignment :13303 + locals :13288-13290, `assets_version` `grouping.js` hash :5286, tests `models_grouping_section_wired_autosave_no_save_button` :25222-25271, `asset_links_are_content_versioned_and_card_summaries_padded` grouping lines :19665-19668, mojibake entry :19636, trim `models_page_renders_grouping_section_with_fixture_providers` :25318-25360 to its DW assertions)
- Delete: `crates/server/assets/grouping.js`, `crates/server/assets/grouping.test.cjs`, `crates/server/templates/grouping_partial.html`
- Modify: `crates/server/assets/app.js` (delete `groupingOpenStorageKey`, `groupingSummaryLabel`, `groupingShouldOpen`, `wireGroupingRow`, `openGroupingRowFromHash`, their call sites and 4 exports), `crates/server/assets/app.css` (delete `.grouping-*` rules :80-92), `crates/server/assets/rowopen.test.cjs` (delete grouping block :49-64), `crates/server/templates/models.html` (delete dangling grouping sentence :69), `crates/server/src/grouping.rs` module doc (:6)
- KEEP: core grouping engine (`grouping.rs` parse/grouped_keys/etc.), Dynamic Weighting `autoGroup`/`autoGroupProviders` form, `api.rs:1374` grouped_keys catalog call.

**Interfaces:**
- Consumes: none from Tasks 1-4.
- Produces: no `/api/grouping` route; `GET /api/grouping` and `PUT /api/grouping` return 404/405.

- [ ] **Step 1: Write the failing test**

Add `grouping_api_and_panel_are_removed` in `gui.rs` tests asserting `GET /api/grouping` is not a registered route and `models.html` contains neither `grouping_html` nor the dangling grouping link.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p duskrouter-server --lib --release grouping_api_and_panel_are_removed`
Expected: FAIL (route still registered).

- [ ] **Step 3: Apply the removal checklist**

Delete endpoint, route, dead template/JS/CSS/tests per the file list above in compile-safe order (`gui.rs:5286` include_bytes with `grouping.js`; `GroupingPartialTemplate` with `grouping_partial.html`; `app.js` exports with functions).

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p duskrouter-server --lib --release grouping_api_and_panel_are_removed`; then `cargo test --workspace --release` and `node --test crates/server/assets/*.test.cjs`.
Expected: all PASS, no dangling `/api/grouping` or `grouping.js` references.

- [ ] **Step 5: Commit**

No commit.

---

## Execution order and rollout

Task 1 first (shared helpers). Then Tasks 2+3 (both own `gui.rs` → one implementer), Task 4 (`proxy.rs`), and Task 5 (removal; disjoint from Tasks 1-4 except `gui.rs`, so run with Task 2+3 or after it) in parallel. Fresh reviewer per task/wave, then one final bundled release containing C1+C2 obfuscation, the `systemone` flake fix, Tasks 1-5, and full verification before deploy.
