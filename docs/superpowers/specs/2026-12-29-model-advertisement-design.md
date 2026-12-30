# Model advertisement controls — design (2026-12-29)

## Intent

Harnesses and devices read `GET /v1/models`. Today that list is assembled from router/role pickers, config-referenced catalog refs, auto-groups, and judge rows, so it neither reflects the whole catalog nor gives the user control over what is advertised. The user wants:

1. Provider-level checkboxes under model settings deciding which providers are advertised to any harness or device.
2. A per-model menu option (three-dot `⋮`) to allow or disallow a specific model in the advertised list.
3. The per-model menu's initial checked state pre-populated from the provider's advertisement selection (an explicit per-model override wins).
4. Provider advertisement checkboxes placed alongside the existing automatic-grouping provider checkboxes.
5. Grouped model names alongside the auto-router model IDs are acceptable.
6. `/api/grouping` and its GUI grouping panel are no longer required and are removed; model selection (`GET /v1/models`) is the single user-facing surface for harnesses and devices.

## Decisions (defaults stated explicitly)

- **Default with no saved block**: all providers are advertised, and models default to allowed. Grouping is decided independently by `duskrouter.dynamicWeighting.autoGroupProviders`, so unticked-for-grouping providers (e.g. OpenRouter) still appear individually as `conn/model` until their *Advertise* tick is removed.
- **Provider off + model on**: an explicit per-model `true` override advertises that one model even when its provider's Advertise tick is off.
- **Provider on + model off**: an explicit per-model `false` override hides that one model (or grouped key).
- **Listing-only**: advertisement never changes routing or serving. `duskrouter.exposeDirectModels` keeps its existing meaning (direct POST gating). A model hidden from `/v1/models` can still be called by ID.

## Approaches considered

| Approach | Verdict |
|---|---|
| **A. Separate `duskrouter.advertisedProviders` + `duskrouter.advertisedModels`** | Chosen. Independent of grouping/routing, survives config save/restore, small diff. |
| B. Reuse `autoGroupProviders` + catalog `hidden` flag | Rejected: couples advertisement to grouping and changes the Models page and serving eligibility. |
| C. Per-key `allowedModels` only | Rejected: already exists, but per-key rather than global; unrestricted harness keys still see everything. |

## How it works

### Config (`crates/server/src/config_store.rs`)

- `duskrouter.advertisedProviders: Option<Vec<String>>` of `duskrouter.connections` IDs. Absent = all advertised; present `[]` = none; explicit list = only those. Mirrors `autoGroupProviders`' present-vs-absent semantics.
- `duskrouter.advertisedModels: HashMap<String, bool>` keyed by `conn/model` or normalized grouped key. Absent entry = follow provider tick.
- Parse in `parse_duskrouter_settings` next to `dw_auto_group_providers` (~:805-818); validate in `validate_duskrouter_inner` (~:2237-2257) like `validate_dynamic_weighting` (array of non-empty strings / bool map; unknown IDs tolerated). Nested under `duskrouter` so `PUT /api/config`'s allowlist (`api.rs:6099`), `persist_doc`, and backup/restore keep it automatically. Field names avoid `secret`/`token`/`apiKey` so `gate_config_write` does not strip them.

### Provider checkboxes (`templates/dynamic_weighting.html`, `crates/server/src/gui.rs`)

- Add an **Advertise** checkbox column beside the existing **Auto-group** checkbox in `build_dynamic_weighting` (`gui.rs:12014-12023`, `DwProviderRow` :4669-4673) / `templates/dynamic_weighting.html:81-92`.
- `dynamic_weighting_post` (`gui.rs:12124-12155`) saves `duskrouter.advertisedProviders[]` alongside `autoGroupProviders[]`, using its own hidden `advert_conn_form_present` marker so untick-all is distinguishable from form-not-submitted. Existing `autoGroup`/`autoGroupProviders` behaviour stays unchanged.

### Per-model `⋮` menu (`templates/models.html`, `crates/server/src/gui.rs`)

- `ModelsTemplate` (`gui.rs:4784-4800`) gains `config_revision_field`.
- Inside the existing Model cell (no new column, no server-rendered detail row — preserves `MODEL_SORT_COLUMNS` and `models_columns_are_grid_contract_with_deepswe`), add a small `<details class="keys-menu">` menu using the `keys_partial.html:35` pattern, with a checkbox form (`data-autosave`, `data-config-revision`, hidden marker + `_csrf`) labelled "Advertise in model list".
- `ModelListView` (`gui.rs:3564-3627`) gains `advertised: bool` computed as: explicit `advertisedModels` override for the row key if present, else the row's provider Advertise tick (grouped rows: all their providers ticked; unticked-provider rows: that provider's tick).
- New `/gui/models/advertise` POST handler copies the DW/settings autosave pattern: CSRF check, `autosave_stale` revision guard before mutation, patch only `duskrouter.advertisedModels`, `backend.save_config`, `autosave_ok_rev` / PRG redirect.

### Advertised `/v1/models` (`crates/server/src/proxy.rs`)

- `get_models` (:5464-5495) keeps picker IDs and judge rows, and replaces the config-referenced direct/grouped portion with an advertisement pass over the full live catalog (`catalog.models_by_conn`, `direct_row_ok` eligibility):
  - Group advertised members across advertised providers by `normalized_model_key` (including single-provider groups), emitting one bare normalized key with `groupMembers` and `grouped: true`. This covers "one grouped entry per model across ticked providers (including models only one ticked provider offers)".
  - Advertised members of unticked (non-advertised) providers with an explicit `true` per-model override are emitted individually as `conn/model`.
  - Explicit `false` overrides on a grouped key omit that group; explicit `false` on `conn/model` omits that direct row.
  - Skip collisions with picker slugs/IDs; `filter_models_for_key` still runs last; `get_model_by_id` (:5498) uses the same predicate so hidden IDs 404.

## Files touched

`config_store.rs`, `gui.rs`, `proxy.rs`, `templates/dynamic_weighting.html`, `templates/models.html`, `assets/app.js` (only if menu wiring needs it), plus focused Rust and JS/CSS tests.

## Verification

- Rust unit/handler tests: absent vs explicit-`[]` advertised providers, per-model override precedence, full-catalog grouping incl. single-provider groups, unticked provider individual entries, `false` override, `/v1/models` shape, `/v1/models/{id}` 404, DW post preserving `autoGroupProviders`, Models post revision guard.
- GUI/asset tests: `models_columns_are_grid_contract_with_deepswe`, existing `grid.test.cjs` / `routers-tier.test.cjs` assertions; new test for menu state pre-populated from provider tick.
- Full workspace gate and live read-only `/v1/models` + GUI verification after build/deploy.

## Removal of `/api/grouping` and the GUI grouping panel

The GUI grouping panel is already orphaned dead code (`ModelsTemplate.grouping_html` is never rendered on any page). Remove the live `/api/grouping` GET/PUT endpoint (`api.rs:5329-5396`, route `:6412`), `assets/grouping.js`, `assets/grouping.test.cjs`, `templates/grouping_partial.html`, the grouping CSS in `app.css:80-92`, `GroupingPartialTemplate`/`grouping_summary_label`/`grouping_html` and `assets_version`'s `grouping.js` hash in `gui.rs`, the grouping-only helpers in `assets/app.js` and their test pins, and the dangling link in `templates/models.html:69`. Keep the core grouping engine (`grouping.rs` parse/grouped_keys/etc.) used by `/v1/models`, the catalog, and routing; the Dynamic Weighting "Auto-group providers" form stays as the grouping-config UI.

## Non-goals

No change to `autoGroupProviders` defaults or share-group seeding, no catalog schema change, no per-key `allowedModels` change, no automatic cleanup of overrides when upstream model IDs change.

## Rollout and separate track

C1+C2 obfuscation fixes, this advertisement work, the `/api/grouping` removal, and the `systemone` flake fix ship in **one bundled release** (user decision); no interim `release-20261229d` deploy. The flake root cause is static `JEV_REST` pollution resurrected by wiremock pooled-port reuse, fixed with targeted test-only key clears.
