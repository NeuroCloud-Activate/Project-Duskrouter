# Phone Tables Implementation Plan

> **For agentic workers:** execute with subagent-driven-development. Four parallel tasks with disjoint files.

**Goal:** Compact, sortable, filterable phone tables and tighter provider cards.
**Architecture:** Server templates emit a plain `table.grid` carrying `data-*` column metadata; `app.js` enhances it; CSS overrides the phone stacking. Without JS every column is still shown and scrolls.
**Tech Stack:** Rust/axum, Askama, vanilla JS (CSP: no inline script, no eval), CSS.
**Spec:** docs/superpowers/specs/2026-12-26-phone-tables-design.md

## Global Constraints
- No new dependencies, no external requests, dark tokens from theme.css only.
- Plain language on screen: no internal ids, config keys or error class names.
- No commit, push, branch or deploy. Unknown values show "—", never $0.

## Grid contract (all tasks)
```html
<div class="grid-wrap" tabindex="0">
<table class="grid" id="grid-NAME" data-grid>
<thead><tr>
  <th data-type="text" data-filter="text">Model</th>
  <th data-type="num" data-filter="min">AA</th>
  <th data-type="num" data-filter="max">Halluc.</th>
  <th data-type="text" data-filter="select">Level</th>
  <th data-detail data-type="tags" data-filter="tags">Can do</th>
</tr></thead>
<tbody><tr><td data-sort="anthropic/claude-opus-5.6">claude-opus-5.6</td>...</tr></tbody>
</table>
</div>
```
- `id` is unique per page; first column is the name/identity column and gets pinned.
- `data-type`: `text` | `num` | `tags` (comma separated).
- `num` parsing: ignore `$ , %` and spaces; suffix K = 1e3, M = 1e6; first number wins; empty or "—" is missing and sorts last in both directions.
- `td[data-sort]` overrides the cell text for sorting and filtering.
- `data-filter`: `text` (contains) | `select` (distinct values) | `tags` (distinct tags) | `min` | `max`. Absent = no filter.
- `th[data-detail]`: column hidden in the grid; shown in the tapped row as "Label: value"; still searchable, filterable, and listed in a "Sort by" control.
- All `th` and `td` of a row are in the same order; no `colspan`/`rowspan` rows inside a grid.
- JS adds the class `is-grid`, a toolbar before `.grid-wrap` (search box, "Filters" button, panel), "No rows match." when filtered empty, and keeps sort/filter/search/open row per table id across `htmx:afterSwap`.
- Initial order is server order.

## Review Focus
1. htmx refresh (Activity weights, Savings every 60s) must not reset sort, filters or the open row, nor add a second toolbar.
2. Blank / "—" values: sort last, and a `min`/`max` filter excludes them.
3. 390px width: page body never scrolls sideways; only the table box does.
4. Saving provider settings must keep the stored type and plan now that the fields are hidden.
5. A pending delete confirmation or a test result must be visible (Settings opened), not hidden in a collapsed section.

### Task 1: Grid behaviour and styles
**Files:** Modify `crates/server/assets/app.js`, `app.css`, `enhance.css`, `templates/base.html`; Test `crates/server/assets/grid.test.cjs` (run with `node`).
- [ ] Failing node test for number parsing ("1M" > "262K", "$0.04" = 0.04, "—" sorts last both ways), min/max and tags filtering; then implement the contract.
- [ ] CSS: `.grid-wrap` scrolls both ways (max-height 70vh), sticky header and first column (max-width ~150px, ellipsis), compact rows (text-xs/sm), overrides the `max-width:759px` and `.frame-390` stacking for `table.grid`.
- [ ] CSS `.provider-sub` (text-xs, muted, regular weight); provider summary must not enlarge it.
- [ ] base.html: `<meta name="format-detection" content="telephone=no">`.

### Task 2: Models and Providers
**Files:** Modify `crates/server/src/gui.rs`, `templates/models.html`, `templates/providers.html`; tests in gui.rs.
- [ ] Failing test: `ctx_fmt` gives "200K", "1M" for 1_000_000 and 1_048_576, "1.5M" for 1_500_000, "" for none; then implement.
- [ ] models.html: one `grid-models` table per the contract and spec columns; model cell shows the part after "/" with full name in `data-sort`/title; no extra detail row; server search form inside `<noscript>`; score explanation inside a collapsed `<details>`.
- [ ] providers.html per spec: one `p.provider-sub` line (status, "updated <time>" = oldest window update, model count); signed-in bridge status not repeated; meters without "left"/per-meter updated; Settings and Replace key closed unless delete confirmation or test result is showing; Type hidden input only; Plan visible only for OpenCode Go; no API key or key test for sign-in providers. Verify the update handler keeps type and plan (test).

### Task 3: Activity
**Files:** Modify `templates/activity.html` (and `weights_partial.html` only if needed); Test `crates/server/tests/grid_activity.rs`.
- [ ] Failing template test (`include_str!`) for `grid-activity`, the data-detail headings and a closed history section; then implement the spec's Activity bullet. Row order stays newest first; Time cell `data-sort` keeps that order.

### Task 4: Savings
**Files:** Modify `templates/savings.html`; Test `crates/server/tests/grid_savings.rs`.
- [ ] Failing template test for a unique `grid-` id on each table; then convert every table, fold long explanations into collapsed `<details>`, and keep the htmx refresh working.

### Gate
- [ ] `cargo test --workspace --no-fail-fast`, `node crates/server/assets/grid.test.cjs`, a 390px browser check of the four pages with sample data, then review.
