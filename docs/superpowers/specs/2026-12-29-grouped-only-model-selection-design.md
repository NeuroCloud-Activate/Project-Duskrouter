# Grouped-only model selection — design (2026-12-29)

## Intent

The user's decisions:
- `GET /v1/models` is the **one canonical model list** and may contain grouped entries (with `groupMembers`) plus provider-qualified individual entries for unticked/force-allowed models.
- Everywhere else in the application, model lists and selection controls show **only bare grouped model keys** (e.g. `muse-ember-1.1`), never `provider/model` or `#variant` strings.
- Existing saved auto-router tier refs and share-groups are **migrated to bare grouped keys** (dropping provider qualifiers and `#variant` pins) wherever the ref's normalized key has groupable catalog members.
- Behavioral contract the grouping serves:
  1. A **direct call to a bare grouped model name** (`/v1/chat/completions` with `"model": "muse-ember-1.1"`) selects lowest actual cost within that group and fails over **within the group** across its provider members on exhaustion/error.
  2. A **call through an auto-router complexity tier** picks the **lowest actual-cost group** in that tier.
  3. When a lower tier is exhausted, the engine **automatically escalates** to the next tier (where a higher-tier model can be cheaper/more available than the exhausted lower tier).

## Current root cause

`gui.rs:10483-10487` builds `/gui/routers` `picker_rows` from raw `backend.catalog("",None,1000)` rows (`conn/model`) and `picker_options` (`gui.rs:3003-3040`) uses the raw ref as both `value` and `label`. `tier_grouped_model_names` (`gui.rs:5476-5495`) already groups only the *summary text* ("cell/select displays keep full refs" at :5474-5475). `grouping::collapse_picker_rows` (`grouping.rs:450-492`) already groups the catalog autocomplete endpoint (`gui.rs:14327`) but is never used by `build_routers`. `build_router_save_doc` (`gui.rs:10784-10793`) rejects providerless cells, so bare grouped keys cannot be saved today.

## Design

### Canonical grouped key set

One shared helper in `grouping.rs`, built from `catalog.models_by_conn()` (all `direct_row_ok` catalog rows) and `grouping_of(doc)`:
- Group by `config_store::normalized_model_key(model)` (lowercase, strip vendor prefix, strip one `-free` XOR `-YYYYMMDD`), including **singletons** (matching `/v1/models` canonical grouped entries), respecting `model_split`, `provider_groupable` ticks, and `join_models` overrides.
- Exclude `api=systemone` rows (judge-only, matching `/v1/models`).
- Return sorted bare keys plus `(key, members)` so router tiers can expand a bare key at routing time via `grouped_members`.
- When `grouping.auto_group` is off, no groups exist; keep raw refs as a fallback in that mode only.

### GUI selectors (grouped-only)

- `gui.rs::build_routers` `picker_rows`: replace raw catalog rows with the canonical grouped rows (`ref`/`model` = bare key), then feed `picker_options` for tier cells, blank/addcell selects, `trial_options`, `baseline_options`. Current-value matching normalizes the current saved ref to its bare key (or adds the bare key as `current`).
- `gui.rs::key_model_picker_options` (API key allowed-models picker, :15083): emit bare grouped keys instead of `conn/model` refs (plus router IDs as before).
- `gui.rs::build_model_list_full` (Models settings page): emit grouped rows only — fold unticked-provider copies into their normalized key row rather than listing them as separate `conn/model` rows; the per-model Advertise `⋮` menu and provider Advertise ticks keep working on grouped keys.
- `/gui/catalog/options` already uses `collapse_picker_rows`; extend to include singletons for parity.

### Save + migration (bare keys everywhere)

- `gui.rs::build_router_save_doc` (:10784-10793): allow providerless bare cells when the value is in the canonical grouped key set; still reject arbitrary bare strings. `reconcile_draft_variants` (:11273-11282) must not re-attach `#variant` to bare cells.
- `config_store.rs` load migration: migrate saved auto-router `tiers` refs to bare `normalized_model_key(model)` **only when that key has ≥1 groupable catalog member** (DW-ticked providers, `auto_group` on); dedupe refs within a line, collapse multi-cell share-group lines to one bare-key cell when members share a key, preserve tier/line order, and clear per-tier `shareGroups` to `{}` (bare expansion supersedes them; validation requires every group member be an exact ladder ref, min 2). Provider-qualified refs with no groupable members (e.g. unticked `claude-bridge/claude-sonnet-5-6`, dead `local/swift-qwen4-35b`) are kept verbatim rather than silently deleted. Persist once when changed; idempotent.
- Proxy/pipeline routing already expands bare tier keys via `grouped_members` (`proxy.rs:2561-2586`) with balancing and failover. One real gap to close: `proxy.rs:1935-1952` warm session pin re-fronts a grouped candidate without re-checking allowance exhaustion, so a warm member can be tried after its 5-hour/weekly limit; re-check exhaustion before re-fronting. Keep `failover.order=order` / `switchAway=0.0` as-is (deliberate live settings; the `balanced` profile already gives cheapest actual cost and hard-zero exhaustion failover).

### Plain-language explanations on Savings and Routers

Both pages explain how the calculations work in lay terms, without new CSS or new explanatory blocks:
- **Savings** (`templates/savings.html:52-70`): extend the existing `#savings-how` disclosure with one short paragraph: "Really paid" = plan fees for the period (spread across tokens used) plus pay-per-token bills; "Saved" = the same requests priced at the baseline model's published API prices minus what was actually spent; already-paid plans count as a small per-request share, so they come before pay-as-you-go; unknown prices show as —, never $0.
- **Routers** (`templates/routers.html` after :57): add one collapsed `<details class="disclosure" data-open-key="routers-how"><summary>How models are chosen</summary>` paragraph: difficulty picks a tier; within that tier the lowest actual-cost group is used (free and already-paid plans first, then pay-as-you-go); a group is the same model offered by several providers, and calling a group directly also picks cheapest and fails over inside that group; when a plan reaches its 5-hour or weekly limit, DuskRouter moves to another provider in the group or escalates to the next tier if a cheaper model is available there.
- Copy must avoid pinned banned strings in `gui.rs:22580-22591` (e.g. "model ref", "server-side", `opencode-go/`, `lan `) and `grid_savings.rs:506` ("shop"), and must preserve the existing exact strings in `#savings-how`.

### Non-goals

`/v1/models` canonical listing (including `groupMembers` and unticked/force-allowed individual entries) is unchanged. Decision/judge model lists (`/v1/systemone`, Decisions), audio transcription/speech chains, provider connection names, and balancing/failover semantics are out of scope.

## Verification

- Unit/handler tests: canonical grouped key helper (strict + singleton, split, unticked providers, systemone exclusion); routers picker options bare-only including current-value normalization; bare-key save allowed and arbitrary bare rejected; config migration idempotent, dedupe, order/shareGroups preserved; `/gui/models` grouped-only rows; API key picker bare-only.
- Fresh full workspace gate and Node asset tests.
- Live read-only verification of `/gui/routers` option values, `/gui/models` rows, and `/v1/models` canonical shape after deploy.
