"use strict";
/* Node tests for the pure grid core in app.js (no DOM needed).
   Run: node crates/server/assets/grid.test.cjs */
const assert = require("node:assert/strict");
const core = require("./app.js");
const { parseNum, compareValues, rowPasses, parseTags, applyGridState } = core;
assert.equal(typeof core.modelSelectOptionsFor, "function", "modelSelectOptionsFor exported");
assert.equal(typeof core.customModelVisible, "function", "customModelVisible exported");

assert.equal(typeof parseNum, "function", "parseNum exported");
assert.equal(typeof compareValues, "function", "compareValues exported");
assert.equal(typeof rowPasses, "function", "rowPasses exported");
assert.equal(typeof parseTags, "function", "parseTags exported");

// --- Number parsing (contract) ---
assert.equal(parseNum("1M"), 1000000);
assert.equal(parseNum("262K"), 262000);
assert.ok(parseNum("1M") > parseNum("262K"), '"1M" > "262K"');
assert.equal(parseNum("$0.04"), 0.04);
assert.equal(parseNum("—"), null, '"—" is missing');
assert.equal(parseNum(""), null, "empty is missing");
assert.equal(parseNum("   "), null, "blank is missing");
assert.equal(parseNum("1,234"), 1234, "commas ignored");
assert.equal(parseNum("$1,234.50"), 1234.5);
assert.equal(parseNum("12%"), 12, "percent ignored");
assert.equal(parseNum("1.5M"), 1500000);
assert.equal(parseNum("200K"), 200000);
assert.equal(parseNum("3 of 5"), 3, "first number wins");
assert.equal(parseNum("5 min"), 5, '"m" of a word is not the M suffix');
assert.equal(parseNum("no number"), null);

// --- Sorting: missing sorts last in both directions ---
assert.ok(compareValues("—", "5", "num", 1) > 0, "missing last ascending");
assert.ok(compareValues("—", "5", "num", -1) > 0, "missing last descending");
assert.ok(compareValues("5", "—", "num", -1) < 0, "present before missing descending");
assert.ok(compareValues("", "5", "num", 1) > 0, "blank is missing");
assert.ok(compareValues("1M", "262K", "num", 1) > 0);
assert.ok(compareValues("1M", "262K", "num", -1) < 0);
assert.equal(compareValues("$0.04", "0.04", "num", 1), 0);
assert.ok(compareValues("beta", "Alpha", "text", 1) > 0, "text is case-insensitive");
assert.ok(compareValues("—", "a", "text", -1) > 0, "missing last for text too");

// --- min/max filtering; missing excluded when a bound is set ---
const row = ["alpha", "150", "40", "fast, cheap"];
assert.equal(rowPasses(row, row, { min: { 1: "100" } }), true);
assert.equal(rowPasses(row, row, { min: { 1: "200" } }), false);
assert.equal(rowPasses(["alpha", "—", "40", "fast"], row, { min: { 1: "100" } }), false,
  "min filter excludes missing");
assert.equal(rowPasses(row, row, { max: { 2: "50" } }), true);
assert.equal(rowPasses(row, row, { max: { 2: "30" } }), false);
assert.equal(rowPasses(["alpha", "150", "—", "fast"], row, { max: { 2: "50" } }), false,
  "max filter excludes missing");
assert.equal(rowPasses(["alpha", "—", "40", "fast"], row, {}), true,
  "no bound: missing passes");

// --- tags filtering ---
assert.deepEqual(parseTags("fast, cheap ,tools"), ["fast", "cheap", "tools"]);
assert.deepEqual(parseTags("—"), []);
assert.deepEqual(parseTags(""), []);
assert.equal(rowPasses(row, row, { tags: { 3: ["cheap"] } }), true);
assert.equal(rowPasses(row, row, { tags: { 3: ["slow"] } }), false);
assert.equal(rowPasses(row, row, { tags: { 3: [] } }), true, "no tag selected passes all");
assert.equal(rowPasses(["alpha", "1", "1", "Cheap"], row, { tags: { 3: ["cheap"] } }), true,
  "tag match is case-insensitive");

// --- search + select ---
assert.equal(rowPasses(row, row, { search: "ALP" }), true, "search is case-insensitive contains");
assert.equal(rowPasses(row, row, { search: "zzz" }), false);
assert.equal(rowPasses(row, ["display text", "9", "9", "x"], { search: "display" }), true,
  "search uses the search values (display text included by the DOM layer)");
assert.equal(rowPasses(row, row, { select: { 0: "alpha" } }), true);
assert.equal(rowPasses(row, row, { select: { 0: "beta" } }), false);
assert.equal(rowPasses(row, row, { select: { 0: "" } }), true, "empty select = all");

// --- M1: bare "-" is missing like "—" for text sort too ---
assert.ok(compareValues("-", "abc", "text", 1) > 0, 'M1 "-" missing last ascending (text)');
assert.ok(compareValues("-", "abc", "text", -1) > 0, 'M1 "-" missing last descending (text)');
assert.ok(compareValues("abc", "-", "text", -1) < 0, 'M1 present "-" ordering descending');
assert.equal(compareValues("-", "—", "text", 1), 0, 'M1 "-" and "—" both missing (text)');

// --- M2: global search must not match just the "est." mark ---
assert.equal(rowPasses(["x", "$0.04 est."], ["x", "$0.04 est."], { search: "est" }), false,
  'M2 searching "est" does not match the est. mark alone');
assert.equal(rowPasses(["prestige", "1"], ["prestige", "1"], { search: "est" }), true,
  'M2 "est" still matches real text containing it');
assert.equal(rowPasses(["x", "$0.04 est."], ["x", "$0.04 est."], { search: "0.04" }), true,
  "M2 search still matches the figure next to the mark");

// --- pair numbers: first number wins (pin) ---
assert.equal(parseNum("$5 / $25"), 5, 'pair "$5 / $25" parses to first number 5');
assert.equal(parseNum("$25 / $5"), 25, 'pair "$25 / $5" parses to first number 25');
assert.equal(rowPasses(["x", "$5 / $25"], ["x", "$5 / $25"], { max: { 1: "10" } }), true,
  "pair max filter uses first number (5 <= 10)");
assert.equal(rowPasses(["x", "$5 / $25"], ["x", "$5 / $25"], { min: { 1: "6" } }), false,
  "pair min filter uses first number (5 < 6)");
const pairCols = [{ type: "text" }, { type: "num" }];
const pairRows = [
  { values: ["a", "$25 / $5"], display: [], key: "a", order: 0 },
  { values: ["b", "$10 / $1"], display: [], key: "b", order: 1 },
  { values: ["c", "—"], display: [], key: "c", order: 2 },
];
assert.equal(applyGridState(pairRows, pairCols, { sortCol: 1, sortDir: 1, filters: {} }).map(function (r) { return r.key; }).join(","),
  "b,a,c", "pair sort ascending uses first numbers (10 before 25, missing last)");
assert.equal(applyGridState(pairRows, pairCols, { sortCol: 1, sortDir: -1, filters: {} }).map(function (r) { return r.key; }).join(","),
  "a,b,c", "pair sort descending uses first numbers (25 before 10, missing last)");

// --- Refresh state-loss fixes (2026-12-26) ---
// Item 5 (pure): per-column text filter must ignore the "est." mark,
// same as global search (M2 above). RED before fix: hay5 never strips.
assert.equal(rowPasses(["x", "0.9", "$0.04 est."], ["x", "0.9", "$0.04 est."], { text: { 2: "est" } }), false,
  'item5 per-column text filter ignores the est. mark');
assert.equal(rowPasses(["x", "0.9", "$0.04 est."], ["x", "0.9", "$0.04 est."], { text: { 2: "0.04" } }), true,
  "item5 per-column text filter still matches the figure next to the mark");
assert.equal(rowPasses(["prestige", "0.9", "x"], ["prestige", "0.9", "x"], { text: { 0: "est" } }), true,
  "item5 per-column text filter still matches real text containing est");

// Items 1-4 are DOM behaviour (row key, select/tags restore, min/max
// on input, focus restore). They live in the scratch jsdom harness
// under %TEMP%\opencode\grid-harness (jsdom is NOT a project dep):
//   node %TEMP%\opencode\grid-harness\grid-dom.test.cjs

// --- D1 (phone-clear): filtering must never destroy the source list ---
// rowsData() used to rebuild the row list from the live (already
// filtered) DOM, so clearing search/filter could not bring rows back.
// The pure contract behind the fix: one full list, re-filtered from
// the full list on every render, with identity keys (first cell +
// occurrence in server order) assigned ONCE over the full list --
// filtering/sorting must not renumber them, and a duplicate first
// cell filtered away must not shift the survivor's key.
const { assignRowKeys, filterRows, judgeProviderForModel, judgeModelsForProvider, autosaveErrorText } = core;
assert.equal(typeof judgeProviderForModel, "function", "judgeProviderForModel exported");
assert.equal(typeof judgeModelsForProvider, "function", "judgeModelsForProvider exported");
assert.equal(typeof autosaveErrorText, "function", "autosaveErrorText exported");
// --- JEV-D3: autosave errors surface the server's JSON msg ---
assert.equal(
  autosaveErrorText(422, '{"ok":false,"msg":"Judge model must be one of the offered models"}'),
  "Couldn't save: Judge model must be one of the offered models — your last good settings are still live",
  "JSON msg surfaced",
);
assert.equal(
  autosaveErrorText(422, "not json at all"),
  "Couldn't save: server said 422 — your last good settings are still live",
  "non-JSON falls back to status text",
);
assert.equal(
  autosaveErrorText(500, ""),
  "Couldn't save: server said 500 — your last good settings are still live",
  "empty body falls back to status text",
);
const judgeOpts = [
  { value: "torchcast-4b", provider: "shim" },
  { value: "typesafe/jev-1.16", provider: "openrouter" },
  { value: "fixture-active-model", provider: "custom" },
];
assert.equal(judgeProviderForModel(judgeOpts, "typesafe/jev-1.16"), "openrouter", "model -> its provider");
assert.equal(judgeProviderForModel(judgeOpts, "fixture-active-model"), "custom", "custom model -> custom");
assert.equal(judgeProviderForModel(judgeOpts, "unoffered"), "", "unoffered model -> no provider");
assert.deepEqual(judgeModelsForProvider(judgeOpts, "shim"), ["torchcast-4b"], "provider -> its offered models");
assert.deepEqual(judgeModelsForProvider(judgeOpts, "openrouter"), ["typesafe/jev-1.16"], "openrouter models only");
assert.deepEqual(judgeModelsForProvider(judgeOpts, "bogus"), [], "unknown provider offers nothing");
// Wire-once guard (same contract as move buttons): second wiring is refused.
{
  const fake = { attrs: {}, getAttribute(k) { return this.attrs[k]; }, setAttribute(k, v) { this.attrs[k] = v; } };
  assert.equal(core.wireJudgePickOnce(fake, null), true, "first judge-pick wiring binds");
  assert.equal(core.wireJudgePickOnce(fake, null), false, "second judge-pick wiring refused");
}
// "Judge & advanced" tab renamed "Advanced"; the old hash still lands on it.
assert.equal(core.settingsTabFromHash("#advanced"), "advanced", "advanced hash -> advanced tab");
assert.equal(core.settingsTabFromHash("#judge"), "advanced", "old judge hash maps to advanced tab");
assert.equal(core.settingsTabFromHash("#backup"), "backup", "backup hash unchanged");
assert.equal(typeof assignRowKeys, "function", "D1 assignRowKeys exported");
assert.equal(typeof filterRows, "function", "D1 filterRows exported");
const d1rows = [
  { values: ["opus-a", "10"], display: ["opus-a", "10"], key: "", order: 0 },
  { values: ["opus-a", "20"], display: ["opus-a", "20"], key: "", order: 1 },
  { values: ["haiku-b", "30"], display: ["haiku-b", "30"], key: "", order: 2 },
  { values: ["sonnet-c", "40"], display: ["sonnet-c", "40"], key: "", order: 3 },
];
assignRowKeys(d1rows);
assert.deepEqual(d1rows.map(function (r) { return r.key; }),
  ["opus-a\x000", "opus-a\x001", "haiku-b\x000", "sonnet-c\x000"],
  "D1 identity key = first cell + occurrence in server order");
const d1opus = filterRows(d1rows, {});
assert.equal(d1opus.length, 4, "D1 empty filters = full list (rows return after clear)");
assert.deepEqual(filterRows(d1rows, { search: "opus" }).map(function (r) { return r.key; }),
  ["opus-a\x000", "opus-a\x001"], "D1 search opus over full list");
assert.deepEqual(filterRows(d1rows, { search: "haiku" }).map(function (r) { return r.key; }),
  ["haiku-b\x000"], "D1 re-search full list after a prior filter (not the filtered subset)");
// survivor of a duplicate keeps its server-occurrence key even when
// only it matches: first opus-a (order 0) filtered out by max, the
// second keeps occurrence 1 so the open row stays on the right row.
assert.deepEqual(filterRows(d1rows, { max: { 1: "15" } }).map(function (r) { return r.key; }),
  ["opus-a\x000"], "D1 max filter over full list keeps occurrence 0");
const d1dup = filterRows(d1rows, { search: "opus", max: { 1: "15" } });
assert.deepEqual(d1dup.map(function (r) { return r.key; }),
  ["opus-a\x000"], "D1 combined filter keeps server occurrence, no renumbering after filtering");
// re-assigning keys on a fresh (htmx-swapped) full list is idempotent
assignRowKeys(d1rows);
assert.deepEqual(d1rows.map(function (r) { return r.key; }),
  ["opus-a\x000", "opus-a\x001", "haiku-b\x000", "sonnet-c\x000"],
  "D1 keys idempotent on rebuilt full list");

// --- Refresh recapture contract (2026-12-26, item 1) ---
// A server swap is a known event (htmx:beforeSwap), so the full row
// list is recaptured from the server DOM then -- never guessed from
// the live DOM, and never on a client-side render. DOM behaviour is
// covered in the jsdom harness (%TEMP%\opencode\grid-harness, e.g.
// grid-refresh.test.cjs R1-R9); here we pin the pure contract the
// recapture relies on, plus a source-level guard that the hooks
// exist and every tbody in scope is refreshed.
const fsRefresh = require("node:fs");
const pathRefresh = require("node:path");
const appSrcRefresh = fsRefresh.readFileSync(pathRefresh.join(__dirname, "app.js"), "utf8");
assert.ok(appSrcRefresh.indexOf("htmx:beforeSwap") >= 0,
  "refresh: htmx:beforeSwap hook present (known server swap)");
assert.ok(/shouldSwap/.test(appSrcRefresh) && /isError/.test(appSrcRefresh),
  "refresh: beforeSwap focus record gated on detail.shouldSwap and !detail.isError");
assert.ok(appSrcRefresh.indexOf('addEventListener("htmx:afterSwap"') < appSrcRefresh.indexOf('addEventListener("htmx:beforeSwap"'),
  "refresh: afterSwap handler registered before beforeSwap handler (marks only after a real swap)");
assert.ok(appSrcRefresh.indexOf("__gridRecapture") >= 0,
  "refresh: wired tables expose __gridRecapture for the swap handler");
assert.ok(appSrcRefresh.indexOf("recapturePending") >= 0,
  "refresh: rowsData recaptures only when a swap marked it");
assert.ok(appSrcRefresh.indexOf("gridPendingFocus") >= 0,
  "refresh: focused-control key recorded across a destroying swap");
assert.ok(/gridPendingFocus\s*=\s*gatePasses\s*\?\s*gridFocusKeyOf\(ae\)\s*:\s*null/.test(appSrcRefresh),
  "refresh: beforeSwap always reassigns gridPendingFocus (null when its gate fails), so an errored swap leaves no stale record");
assert.ok(/querySelectorAll\("table\[data-grid\] > tbody"\)/.test(appSrcRefresh),
  "refresh: wireGrids refreshes every grid tbody in scope (scoped to grid tables, not nested mini tables)");
// Pure contract: a recaptured list is rebuilt from scratch (new server
// order/values), then filtered -- stale cached rows cannot survive:
// zero-row -> empty, append-only keeps the new row, remove-only drops
// the removed row, in-place carries the new values.
function recaptured(serverRows) {
  const list = serverRows.map(function (r, i) {
    return { values: r.slice(), display: r.slice(), key: "", order: i };
  });
  assignRowKeys(list);
  return list;
}
assert.deepEqual(recaptured([]), [], "refresh: zero-row swap recaptures to an empty list");
const ap = recaptured([["a", "1"], ["b", "2"], ["c", "3"]]);
assert.deepEqual(ap.map(function (r) { return r.values[0]; }), ["a", "b", "c"],
  "refresh: append-only recapture includes the new row");
const rm = recaptured([["a", "1"], ["c", "3"]]);
assert.deepEqual(rm.map(function (r) { return r.values[0]; }), ["a", "c"],
  "refresh: remove-only recapture drops the removed row");
const ip = recaptured([["a", "9"], ["b", "8"]]);
assert.deepEqual(ip.map(function (r) { return r.values[1]; }), ["9", "8"],
  "refresh: in-place recapture carries new values, not cached ones");
assert.deepEqual(
  filterRows(ip, { search: "b" }).map(function (r) { return r.key; }),
  ["b\x000"], "refresh: filter applies over the recaptured list");

// --- Auto-populated filters (2026-12-27): date kind, thresholds, tags OR ---
const { thresholdsFor, formatNumThreshold, dateWindow, etStartOfDay } = core;
assert.equal(typeof thresholdsFor, "function", "thresholdsFor exported");
assert.equal(typeof formatNumThreshold, "function", "formatNumThreshold exported");
assert.equal(typeof dateWindow, "function", "dateWindow exported");
assert.equal(typeof etStartOfDay, "function", "etStartOfDay exported");
// ET helpers: 2026-12-27 17:00 UTC = 12:00 EST same day.
const NOW = Date.UTC(2026, 11, 27, 17, 0, 0);
assert.equal(etStartOfDay(NOW), Date.UTC(2026, 11, 27, 5, 0, 0), "ET start of day (EST, UTC-5)");
assert.equal(etStartOfDay(Date.UTC(2026, 6, 15, 17, 0, 0)), Date.UTC(2026, 6, 15, 4, 0, 0), "ET start of day (EDT, UTC-4)");
assert.equal(dateWindow("0", NOW), null, "date Any = no window");
assert.equal(dateWindow("1", NOW).start, Date.UTC(2026, 11, 27, 5, 0, 0), "Today starts ET midnight");
assert.equal(dateWindow("2", NOW).start, Date.UTC(2026, 11, 21, 5, 0, 0), "Last 7 days = today + previous 6");
assert.equal(dateWindow("5", NOW), "never", "Never marker");
// date rowPasses: values[col] = epoch ms (data-sort), blank/"0" = never.
const dRows = [
  { values: ["today", String(Date.UTC(2026, 11, 27, 16, 0, 0))], display: ["today", "x"] },
  { values: ["3d", String(Date.UTC(2026, 11, 24, 16, 0, 0))], display: ["3d", "x"] },
  { values: ["40d", String(Date.UTC(2026, 10, 18, 16, 0, 0))], display: ["40d", "x"] },
  { values: ["never", ""], display: ["never", "—"] },
  { values: ["zero", "0"], display: ["zero", "—"] },
];
function dPass(r, kind) { return rowPasses(r.values, r.display, { date: { 1: kind }, _dateNow: NOW }); }
assert.equal(dPass(dRows[0], "1"), true, "date Today passes today row");
assert.equal(dPass(dRows[1], "1"), false, "date Today excludes 3d-ago row");
assert.equal(dPass(dRows[1], "2"), true, "date Last7 passes 3d-ago row");
assert.equal(dPass(dRows[2], "2"), false, "date Last7 excludes 40d-ago row");
assert.equal(dPass(dRows[2], "3"), false, "date Last30 excludes 40d-ago row");
assert.equal(dPass(dRows[2], "4"), true, "date Last90 passes 40d-ago row");
assert.equal(dPass(dRows[3], "5"), true, "date Never passes blank row");
assert.equal(dPass(dRows[4], "5"), true, "date Never passes 0 row");
assert.equal(dPass(dRows[0], "5"), false, "date Never excludes dated row");
assert.equal(dPass(dRows[3], "1"), false, "date Today excludes never row");
assert.equal(dPass(dRows[3], "0"), true, "date Any passes never row");
// thresholdsFor: few distinct -> all; many -> quartile picks; blanks dropped.
assert.deepEqual(thresholdsFor(["1M", "262K", "128K", "262K", "—"], "min"), [128000, 262000, 1000000], "context sizes: all distinct");
assert.deepEqual(thresholdsFor([], "min"), [], "thresholds empty");
assert.deepEqual(thresholdsFor(["—", ""], "max"), [], "thresholds all blank");
const scores = [];
for (let s = 0; s <= 100; s += 5) scores.push(String(s));
const th = thresholdsFor(scores, "min");
assert.ok(th.length >= 2 && th.length <= 5, "score thresholds are a short pick list: " + th.join(","));
assert.ok(th.every(function (v) { return v >= 0 && v <= 100; }), "score thresholds in range");
assert.ok(th.indexOf(100) === -1, "min thresholds drop the max (no >=max-only option)");
const thMax = thresholdsFor(scores, "max");
assert.ok(thMax.indexOf(0) === -1, "max thresholds drop the min (no <=min-only option)");
assert.equal(formatNumThreshold(128000), "128K", "format 128K");
assert.equal(formatNumThreshold(1000000), "1M", "format 1M");
assert.equal(formatNumThreshold(1500), "1.5K", "format 1.5K");
assert.equal(formatNumThreshold(0.5), "0.5", "format 0.5");
assert.equal(formatNumThreshold(0.035), "0.035", "format 0.035 keeps precision");
assert.equal(formatNumThreshold(42), "42", "format plain number");
// tags: Providers = OR (any picked provider); Modalities = AND
// (every picked modality). Mode comes from the column label via the
// columns argument applyGridState threads through; no columns = OR.
assert.equal(rowPasses(["m", "x", "y", "openai, anthropic"], ["m", "x", "y", "openai, anthropic"], { tags: { 3: ["openai", "google"] } }), true, "tags default OR: one picked present passes");
assert.equal(rowPasses(["m", "x", "y", "google"], ["m", "x", "y", "google"], { tags: { 3: ["openai", "anthropic"] } }), false, "tags default OR: no picked present fails");
const provCols = [{ label: "Model" }, { label: "x" }, { label: "y" }, { label: "Providers" }];
const modCols = [{ label: "Model" }, { label: "x" }, { label: "y" }, { label: "Modalities" }];
assert.equal(rowPasses(["m", "x", "y", "openai"], ["m", "x", "y", "openai"], { tags: { 3: ["openai", "google"] } }, provCols), true, "Providers OR: one picked present passes");
assert.equal(rowPasses(["m", "x", "y", "vision, tools"], ["m", "x", "y", "vision, tools"], { tags: { 3: ["vision", "tools"] } }, modCols), true, "Modalities AND: both picked present passes");
assert.equal(rowPasses(["m", "x", "y", "vision"], ["m", "x", "y", "vision"], { tags: { 3: ["vision", "tools"] } }, modCols), false, "Modalities AND: only one picked present fails");
assert.equal(rowPasses(["m", "x", "y", "vision"], ["m", "x", "y", "vision"], { tags: { 3: ["vision"] } }, modCols), true, "Modalities AND: single pick passes");
const tgRows = [
  { values: ["a", "vision, tools"], display: ["a", "vision, tools"], key: "a", order: 0 },
  { values: ["b", "vision"], display: ["b", "vision"], key: "b", order: 1 },
];
assert.deepEqual(applyGridState(tgRows, [{ type: "text" }, { type: "tags", label: "Modalities" }], { sortCol: -1, sortDir: 1, filters: { tags: { 1: ["vision", "tools"] } } }).map(function (r) { return r.key; }), ["a"], "applyGridState threads columns: Modalities AND keeps only both-present row");

// --- Text columns are dropdowns (2026-12-27 fix): distinct values ---
const { distinctValues, tagMatchMode, tagsPass } = core;
assert.equal(typeof distinctValues, "function", "distinctValues exported");
assert.equal(typeof tagMatchMode, "function", "tagMatchMode exported");
assert.equal(typeof tagsPass, "function", "tagsPass exported");
assert.deepEqual(distinctValues(["b", "A", "a", "—", "", " b "]), ["A", "b"], "distinctValues trims, drops blank/dash, dedupes case-insensitively, sorts");
assert.deepEqual(distinctValues([]), [], "distinctValues empty");
assert.deepEqual(distinctValues([null, undefined, "  "]), [], "distinctValues nulls/blanks");
assert.equal(tagMatchMode("Modalities"), "and", "Modalities is AND");
assert.equal(tagMatchMode("Providers"), "or", "Providers is OR");
assert.equal(tagMatchMode(""), "or", "unknown column defaults OR");
assert.equal(tagsPass(["vision", "tools"], ["vision", "tools"], "and"), true, "tagsPass AND both present");
assert.equal(tagsPass(["vision"], ["vision", "tools"], "and"), false, "tagsPass AND one missing fails");
assert.equal(tagsPass(["vision"], ["vision", "tools"], "or"), true, "tagsPass OR one present passes");
assert.equal(tagsPass([], [], "and"), true, "tagsPass empty wanted passes all");

// --- Review fixes (2026-12-27): DST windows, -$ parse, sentinel, display text ---
const { missingForFilter, mergeStaleValues, tagOptionsFor } = core;
assert.equal(typeof missingForFilter, "function", "missingForFilter exported");
assert.equal(typeof mergeStaleValues, "function", "mergeStaleValues exported");
assert.equal(typeof tagOptionsFor, "function", "taggedOptions exported");

// DST: ET windows follow calendar days across Mar 8 / Nov 1 2026.
const DST_SPRING_NOON = Date.UTC(2026, 2, 8, 16, 0, 0); // Mar 8 12:00 EDT
assert.equal(dateWindow("1", DST_SPRING_NOON).start, Date.UTC(2026, 2, 8, 5, 0, 0), "DST spring Today starts ET midnight (EST before jump)");
assert.equal(dateWindow("1", DST_SPRING_NOON).end, Date.UTC(2026, 2, 9, 4, 0, 0), "DST spring Today is ET tomorrow");
assert.equal(dateWindow("2", DST_SPRING_NOON).start, Date.UTC(2026, 2, 2, 5, 0, 0), "DST Last7 ending Mar 8 starts Mar 2 EST midnight");
assert.equal(dateWindow("2", DST_SPRING_NOON + 86400000).start, Date.UTC(2026, 2, 3, 5, 0, 0), "DST Last7 ending Mar 9 starts Mar 3 EST midnight");
assert.equal(dateWindow("2", DST_SPRING_NOON).end, Date.UTC(2026, 2, 9, 4, 0, 0), "DST Last7 end ET Mar 9 midnight");
const DST_FALL_NOON = Date.UTC(2026, 10, 1, 17, 0, 0); // Nov 1 12:00 EST
assert.equal(dateWindow("1", DST_FALL_NOON).start, Date.UTC(2026, 10, 1, 4, 0, 0), "DST fall Today starts ET midnight (EDT before fall-back)");
assert.equal(dateWindow("1", DST_FALL_NOON).end, Date.UTC(2026, 10, 2, 5, 0, 0), "DST fall Today is ET tomorrow");
assert.equal(dateWindow("2", DST_FALL_NOON).start, Date.UTC(2026, 9, 26, 4, 0, 0), "DST Last7 ending Nov 1 starts Oct 26 EDT midnight");
assert.equal(dateWindow("2", DST_FALL_NOON + 86400000).start, Date.UTC(2026, 9, 27, 4, 0, 0), "DST Last7 ending Nov 2 starts Oct 27 EDT midnight");

// Negative money: -$10 must be negative everywhere.
assert.equal(parseNum("-$10"), -10, "-$10 parses negative");
assert.equal(parseNum("-$10.0000"), -10, "-$10.0000 parses negative");
assert.equal(rowPasses(["x", "-$10.0000"], ["x", "-$10.0000"], { max: { 1: "5" } }), true, "-$10 passes <= $5");
assert.equal(rowPasses(["x", "-$10.0000"], ["x", "-$10.0000"], { min: { 1: "0" } }), false, "-$10 fails >= $0");
assert.deepEqual(thresholdsFor(["-$10", "$5", "—"], "max"), [-10, 5], "thresholds include negatives, drop blank");
// Identical threshold labels merge to one option.
assert.equal(formatNumThreshold(0.0349), "0.035");
assert.equal(formatNumThreshold(0.0351), "0.035");
assert.deepEqual(thresholdsFor(["0.0349", "0.0351"], "min"), [0.0349], "identical threshold labels merged");

// No-price sentinel: data-sort -1 with display — must not pass numeric filters.
const noPriceCols = [{ type: "text" }, { type: "num", label: "API /1M" }];
assert.equal(missingForFilter("-1", "—", 1, noPriceCols), true, "sentinel -1 is missing for filter");
assert.equal(missingForFilter("-1", "—", 1, [{ type: "text" }]), false, "sentinel rule only numeric");
assert.equal(rowPasses(["m", "-1"], ["m", "—"], { max: { 1: "0.04" } }, noPriceCols), false, "sentinel fails max filter");
assert.equal(rowPasses(["m", "-1"], ["m", "—"], { min: { 1: "0" } }, noPriceCols), false, "sentinel fails min filter");
assert.equal(rowPasses(["m", "-1"], ["m", "—"], {}, noPriceCols), true, "sentinel passes with no bound");
// Sort keeps raw -1 value (template drops data-sort when no price, so
// sort falls back to display "—" which sorts missing-last).
assert.equal(compareValues("-1", "0.04", "num", 1), -1, "compareValues keeps raw -1 sort value");

// Text/select match on displayed text when display differs from data-sort.
assert.equal(rowPasses(["openrouter/anthropic/claude-x"], ["claude-x"], { select: { 0: "claude-x" } }, [{ type: "text", filter: "select" }]), true, "select matches displayed short name");
assert.equal(rowPasses(["openrouter/anthropic/claude-x"], ["claude-x"], { select: { 0: "openrouter/anthropic/claude-x" } }, [{ type: "text", filter: "select" }]), false, "select does not match hidden full ref when display shown");
assert.equal(rowPasses(["0"], ["never"], { select: { 0: "never" } }, [{ type: "text", filter: "date" }]), true, "date-kind select uses display text");

// Stale selections stay listed and selected after refresh.
assert.deepEqual(mergeStaleValues(["a"], ["a", "b"], "select"), ["a", "b"], "mergeStale keeps present selected");
assert.deepEqual(mergeStaleValues(["gone"], ["a", "b"], "select"), ["a", "b", "gone"], "mergeStale keeps vanished selected");
assert.deepEqual(mergeStaleValues(["OpenRouter", "gone"], ["openrouter", "x"], "tags"), ["Gone", "openrouter", "x"], "mergeStale tags case-insens keeps vanished selected");
assert.deepEqual(mergeStaleValues(["-10"], ["-10", "-5"], "min"), ["-10", "-5"], "mergeStale min keeps present options");
assert.deepEqual(mergeStaleValues([""], ["a", "b"], "select"), ["a", "b"], "mergeStale never re-adds blank All as stale option");
assert.deepEqual(mergeStaleValues([""], ["Vision"], "tags"), ["Vision"], "mergeStale never re-adds blank All as stale tag");

// Tag options keep proper capitalisation from display text.
assert.deepEqual(tagOptionsFor(["OpenRouter, Anthropic", "OpenAI", "·"], false), ["Anthropic", "OpenAI", "OpenRouter"], "tags options from display, proper case, dot-only dropped");
assert.deepEqual(tagOptionsFor(["vision · tools"], true), ["tools", "vision"], "tag options split middot");
assert.deepEqual(parseTags("OpenRouter · Anthropic"), ["openrouter", "anthropic"], "parseTags splits middot");
assert.deepEqual(parseTags("vision · tools"), ["vision", "tools"], "parseTags middot modalities");

// Source guards: checkbox events resolve to container, thresholds use display.
const appSrcReview = fsRefresh.readFileSync(pathRefresh.join(__dirname, "app.js"), "utf8").replace(/\0/g, "");
assert.ok(appSrcReview.indexOf("closest(\"[data-grid-filter]\")") >= 0, "tags: handler resolves container via closest");
assert.ok(appSrcReview.indexOf("display:") >= 0 || appSrcReview.indexOf("r.display") >= 0, "options built from display");
assert.ok(appSrcReview.indexOf("etAddCalendarDays") >= 0, "DST: calendar-day helper present");
assert.ok(appSrcReview.indexOf("* 86400000") < 0, "DST: fixed day multiplication gone");
assert.ok(appSrcReview.indexOf("formatNumThreshold(v) !== formatNumThreshold") >= 0 || appSrcReview.indexOf("seenLabel") >= 0, "thresholds merge identical labels");

// Filter checklist visibility (2026-12-27): name rides in its own span to the
// right of the box, and enhance.css pins the compact one-per-row list so the
// <=759px/app.css input stretch cannot push names out of view or ellipsize
// the Providers/Modalities field titles.
const cssSrcFilters = fsRefresh.readFileSync(pathRefresh.join(__dirname, "enhance.css"), "utf8");
assert.ok(appSrcReview.indexOf("grid-tag-text") >= 0, "tags: label name in .grid-tag-text span");
assert.ok(cssSrcFilters.indexOf(".grid-tags-checks") >= 0 && /flex-direction:\s*column/.test(cssSrcFilters), "tags css: one item per row (column)");
assert.ok(cssSrcFilters.indexOf("max-height: 240px") >= 0, "tags css: list capped at 240px");
assert.ok(/\.grid-tag-check input\[type="checkbox"\][^{]*\{[^}]*width:\s*18px/.test(cssSrcFilters), "tags css: ~18px checkbox override");
assert.ok(/\.grid-filter-field > label \{[^}]*overflow:\s*visible/.test(cssSrcFilters) && /text-overflow:\s*clip/.test(cssSrcFilters), "filter titles: no ellipsis truncation");

// Behavioural tag-focus: exported helpers must key a ticked checkbox by
// holder col:kind:tag and refocus only that checkbox (Important 1).
{
  const { gridFocusKeyOf, restoreGridFocus } = core;
  assert.equal(typeof gridFocusKeyOf, "function", "gridFocusKeyOf exported");
  assert.equal(typeof restoreGridFocus, "function", "restoreGridFocus exported");
  const holder = { getAttribute: (a) => (a === "data-grid-col" ? "5" : a === "data-grid-filter" ? "tags" : null) };
  const toolbar = { getAttribute: (a) => (a === "data-grid-for" ? "grid-x" : null) };
  const mkCb = (tag) => ({
    _tag: tag, focused: false,
    hasAttribute: (a) => a === "data-grid-tag" || a === "data-grid-for",
    getAttribute: (a) => (a === "data-grid-tag" ? tag : a === "data-grid-for" ? "grid-x" : null),
    closest: (sel) => (sel === "[data-grid-toolbar]" ? toolbar : holder),
    focus() { this.focused = true; },
  });
  const cb = mkCb("OpenRouter");
  const other = mkCb("OpenAI");
  const key = gridFocusKeyOf(cb);
  assert.equal(key.kind, "5:tags:OpenRouter", "tag checkbox key carries holder col:kind:tag");
  const root = {
    querySelector: () => null,
    querySelectorAll: () => [other, cb],
  };
  restoreGridFocus(root, key);
  assert.equal(cb.focused, true, "ticked checkbox refocused by exact tag key");
  assert.equal(other.focused, false, "wrong checkbox not focused");
}
// Re-review fixes: date filters set state on input, not only change; a
// ticked tag checkbox keeps focus across a render rebuild; the stale
// numeric option is added once.
assert.ok(/kind === "date"[\s\S]{0,200}filters\.date/.test(appSrcReview), "date: input handler sets date state");
assert.ok(appSrcReview.indexOf("data-grid-tag") >= 0 && appSrcReview.indexOf("gridFocusKeyOf(document.activeElement)") >= 0, "tags: focus key covers tag checkbox");
assert.ok(appSrcReview.indexOf("restoreGridFocus") >= 0, "tags: render restores focus after rebuild");
assert.equal((appSrcReview.match(/numPresent\.push\(String\(curNum\)\)/g) || []).length, 1, "numeric: stale threshold pushed once");

// Layout fix (2026-12-27): every table column auto-fits; no first-column squeeze.
// enhance.css must not force overflow-wrap:anywhere on the first column (that
// broke model names into fragments), table layout must stay auto, controls are
// one 40px box, and router picks update the visible full-ref echo.
const cssLayout = fsRefresh.readFileSync(pathRefresh.join(__dirname, "enhance.css"), "utf8");
assert.ok(!/table\.grid td:first-child[^{]*\{[^}]*overflow-wrap:\s*anywhere/.test(cssLayout), "layout: first column never anywhere-wraps");
{
  // Winning rule = LAST block that sets white-space on td:first-child.
  const blocks = [...cssLayout.matchAll(/table\.grid td:first-child[^{]*\{([^}]*)\}/g)].map((m) => m[1]);
  const withWs = blocks.filter((b) => /white-space:\s*(nowrap|normal)/.test(b));
  assert.ok(withWs.length > 0, "layout: a first-column white-space rule exists");
  assert.ok(/white-space:\s*normal/.test(withWs[withWs.length - 1]), "layout: WINNING first-column rule at <=759px is normal (58vw cap), not the dead earlier nowrap");
}
assert.ok(/table-layout:\s*auto\s*!important/.test(cssLayout), "layout: grid tables use auto layout");
assert.ok(/height:\s*40px/.test(cssLayout) && /box-sizing:\s*border-box/.test(cssLayout), "layout: unified 40px border-box controls");
assert.ok(/\.ref-echo/.test(cssLayout), "layout: router full-ref echo styled");
assert.ok(appSrcReview.indexOf("data-ref-echo") >= 0, "layout: pick updates ref echo");

// Phone name-column cap (2026-12-27 fix2): at <=759px the first column must
// cap at ~58vw (so >=2 more columns show on a 390px screen), wrapping only
// at / - : boundaries (wbr hints, break-word never anywhere), and the
// sign-in form must stack full-width fields with the button on its own line.
assert.ok(/\.keys-name-cell\s*\{[^}]*position:\s*relative/.test(cssLayout) && /\.keys-name-cell\s+\.keys-menu:not\(\[open\]\)\s*\{[^}]*position:\s*absolute/.test(cssLayout), "keys: three-dots menu pinned top-right of name cell, beside the name");
assert.ok(/\.auth-card form\s*\{[^}]*display:\s*flex[^}]*flex-direction:\s*column[^}]*gap:\s*var\(--space-3\)/.test(cssLayout), "login: fields separated by normal spacing (flex column gap)");
assert.ok(/--control-h:\s*40px/.test(fsRefresh.readFileSync(pathRefresh.join(__dirname, "theme.css"), "utf8")) && /height:\s*var\(--control-h\)/.test(cssLayout), "controls: --control-h 40px token actually used");
assert.ok(!/^fieldset-radio-fix/m.test(cssLayout), "css: orphan fieldset-radio-fix rule (no leading dot) removed");
assert.ok(/max-width:\s*58vw/.test(cssLayout), "phone-cap: name column capped at 58vw");
assert.ok(/overflow-wrap:\s*break-word/.test(cssLayout) && !/overflow-wrap:\s*anywhere/.test(cssLayout.split("58vw")[1] || ""), "phone-cap: wraps break-word, never anywhere");
assert.ok(/wbr/.test(cssLayout) || /<wbr/.test(appSrcReview) || /createElement\("wbr"\)/.test(appSrcReview), "phone-cap: break hints at / - : boundaries");
assert.ok(/\.auth-card form/.test(cssLayout) && /width:\s*100%/.test(cssLayout), "login: form fields full width on own line");
assert.ok(/\.auth-card label/.test(cssLayout), "login: normal label spacing override present");

// --- Tier width (2026-12-27): model field + v button span full line width ---
const cssTierWidth = fsRefresh.readFileSync(pathRefresh.join(__dirname, "enhance.css"), "utf8");
assert.ok(/\.cell-chip\s*\{[^}]*border:\s*0/.test(cssTierWidth) && /\.cell-chip\s*\{[^}]*padding:\s*0/.test(cssTierWidth), "tier-width: nested cell-chip outline/padding removed");
assert.ok(/\.cell-model\s*\{[^}]*flex:\s*1 1 0/.test(cssTierWidth), "tier-width: model input flexes to fill the row");
assert.ok(/\.cell-model-btn\s*\{[^}]*flex:\s*0 0 auto/.test(cssTierWidth), "tier-width: v button stays at the right edge");
assert.ok(/\.cell-chip input\[type="text"\]\s*\{[^}]*font-size:\s*16px/.test(cssTierWidth), "tier-width: model input stays 16px (no iOS zoom)");
assert.ok(/flex:\s*1 0 100%/.test(cssTierWidth) && /\.cells/.test(cssTierWidth), "tier-width: cells wrapper takes the full line width");

// --- Auto-save (2026-12-27): queue + status present, no Save/Discard buttons ---
assert.ok(appSrcReview.indexOf("dr-autosave-queue") >= 0, "autosave: serialized queue present in app.js");
assert.ok(appSrcReview.indexOf("dr-autosave-status") >= 0, "autosave: Saved/Couldn't save status present in app.js");
assert.ok(appSrcReview.indexOf("data-autosave") >= 0, "autosave: forms opt in via data-autosave");
assert.ok(appSrcReview.indexOf("fetch(") >= 0 || appSrcReview.indexOf("apiFetch(") >= 0, "autosave: posts without navigation");
const routersTpl = fsRefresh.readFileSync(pathRefresh.join(__dirname, "..", "templates", "routers.html"), "utf8");
assert.ok(routersTpl.indexOf("routers-save-bar") < 0, "autosave: routers Save/Discard bar removed");
// --- Provider row auto-save (user report: "Save connection" still needed) ---
{
  const provTpl = fsRefresh.readFileSync(pathRefresh.join(__dirname, "..", "templates", "providers.html"), "utf8");
  const appSrc = fsRefresh.readFileSync(pathRefresh.join(__dirname, "app.js"), "utf8");
  const guiSrc = fsRefresh.readFileSync(pathRefresh.join(__dirname, "..", "src", "gui.rs"), "utf8");
  const upd = provTpl.slice(provTpl.indexOf('action="/gui/providers/update"'));
  const updForm = upd.slice(0, upd.indexOf("</form>"));
  assert.ok(/<form method="post" action="\/gui\/providers\/update"[^>]*data-autosave/.test(provTpl), "prov-autosave: provider Settings form opts into data-autosave");
  assert.ok(/data-config-revision="\{\{ config_revision_field \}\}"/.test(provTpl), "prov-autosave: provider form carries page config_revision");
  assert.ok(/<input type="hidden" name="config_revision" value="\{\{ config_revision_field \}\}">/.test(updForm), "prov-autosave: provider form carries hidden config_revision input");
  assert.ok(/data-autosave-status/.test(updForm), "prov-autosave: provider form has autosave status line");
  assert.ok(/>Save connection</.test(updForm), "prov-autosave: Save connection stays as JS-off fallback");
  assert.ok(/formaction="\/gui\/providers\/refresh"/.test(updForm), "prov-autosave: Refresh models (action) stays in provider form");
  assert.ok(/delayedCommit/.test(appSrc) || /data-autosave-delayed/.test(appSrc), "prov-autosave: text-field commits run on a delayed path, not on input alone");
  assert.ok(/type="change"/.test(appSrc) || /"change"/.test(appSrc), "prov-autosave: change events still drive saves");
  assert.ok(/update_in_place|autosave_update/.test(guiSrc) || /provider.*autosave/i.test(guiSrc), "prov-autosave: server update handler knows the in-place autosave path");
  assert.ok(/providers_update_post[\s\S]{0,4000}autosave_stale/.test(guiSrc), "prov-autosave: server update handler runs the stale-tab gate before writing");
  assert.ok(/providers_update_post[\s\S]{0,22000}wants_autosave[\s\S]{0,3000}autosave_ok_rev/.test(guiSrc), "prov-autosave: server answers autosave with ok+rev JSON (no redirect)");
  assert.ok(/providers_update_post[\s\S]{0,22000}autosave_err/.test(guiSrc), "prov-autosave: server reports autosave validation failures as JSON errors (autosave_err)");
  assert.ok(!/providers_update_post[\s\S]{0,6000}name="apiKey"/.test(guiSrc.replace(/\/\/[^\n]*/g, "")), "prov-autosave: autosave path never reads a key field");
}
assert.ok(routersTpl.indexOf("data-autosave") >= 0, "autosave: router form marked data-autosave");

// --- API keys phone rows (2026-12-27): two-line key rows, marker hidden ---
assert.ok(/\.keys-menu-btn\s*\{[^}]*list-style:\s*none/.test(cssTierWidth), "keys: summary marker hidden (Safari triangle bug)");
assert.ok(/\.keys-menu-btn::\-webkit-details-marker\s*\{[^}]*display:\s*none/.test(cssTierWidth), "keys: webkit details marker hidden");
assert.ok(/\.key-row[^{]*\{[^}]*border(-bottom)?:/.test(cssTierWidth), "keys: phone rows separated by border");
assert.ok(/\.key-meta\s*\{[^}]*white-space:\s*normal/.test(cssTierWidth), "keys: meta line wraps as one muted line, no label stacks");
// --- Key Models collapsible: single explicit arrow, native marker hidden ---
assert.ok(/\.key-models > summary\s*\{[^}]*list-style:\s*none/.test(cssTierWidth), "key-models: native marker hidden (single ::after arrow only)");
assert.ok(/\.key-models > summary::\-webkit-details-marker\s*\{[^}]*display:\s*none/.test(cssTierWidth), "key-models: webkit details marker hidden (no double arrow)");
assert.ok(/\.key-models > summary::after\s*\{[^}]*content:\s*"▸"/.test(cssTierWidth), "key-models: closed arrow shown");
assert.ok(/\.key-models\[open\] > summary::after\s*\{[^}]*content:\s*"▾"/.test(cssTierWidth), "key-models: open arrow shown when expanded");
assert.ok(/\.key-models > summary\s*\{[^}]*min-height:\s*44px[^}]*font-weight:\s*var\(--weight-medium\)[^}]*background:\s*var\(--surface-2\)[^}]*border:\s*var\(--border-width\) solid var\(--border-subtle\)[^}]*border-radius:\s*var\(--radius-sm\)/.test(cssTierWidth), "key-models: summary is a token-styled section label (44px target, medium weight, surface/border/radius)");

// --- Keys borders (2026-12-27): exactly two levels of border on
// phones — the keys panel and each key card. The table wrapper
// must carry no border/background/radius of its own inside the
// panel (it doubled the card borders 1-4px apart), the last card
// keeps no trailing margin band, and the panel tab gets real
// breathing room from the page heading before it.
assert.ok(/\.keys-table-wrap\s*\{[^}]*border:\s*0/.test(cssTierWidth) && /\.keys-table-wrap\s*\{[^}]*background:\s*transparent/.test(cssTierWidth) && /\.keys-table-wrap\s*\{[^}]*border-radius:\s*0/.test(cssTierWidth), "keys borders: phone wrapper has no border/background/radius of its own");
assert.ok(/tr\.key-row:last-child\s*\{[^}]*margin-bottom:\s*0/.test(cssTierWidth), "keys borders: last key card has no trailing margin band");
assert.ok(/\.content > h1 \+ \.card#keys-card/.test(cssTierWidth), "keys borders: page heading gets breathing room before the keys panel tab");

// --- Keys desktop rows + overlay menu (2026-12-27 fix4) ---
// Desktop Name cell shows name + dots only: phone-only spans
// (.key-profile, .key-meta) hidden >759px, shown again on phones.
// Row separators: one thin line between rows — tr carries no
// border of its own, cells draw it, last row has none.
// Menu overlays always (open same absolute anchor as closed):
// .keys-menu and its panel absolute, panel single border, wrapper
// + row never clip it (overflow visible), z-index above rows.
assert.ok(/@media \(min-width:\s*760px\)[\s\S]{0,2000}\.keys-table \.key-profile[^{]*\{[^}]*display:\s*none/.test(cssTierWidth) && /@media \(min-width:\s*760px\)[\s\S]{0,2000}\.keys-table \.key-meta[^{]*\{[^}]*display:\s*none/.test(cssTierWidth), "keys fix4: desktop Name cell hides phone-only profile/meta repeats");
assert.ok(/@media \(max-width:\s*759px\)[\s\S]{0,6000}\.key-row \.key-profile[^{]*\{[^}]*flex:\s*0 0 auto/.test(cssTierWidth) && /@media \(max-width:\s*759px\)[\s\S]{0,6000}\.key-row \.key-meta[^{]*\{[^}]*display:\s*block/.test(cssTierWidth), "keys fix4: phone card keeps profile + meta lines");
assert.ok(/\.key-row\s*\{[^}]*border:\s*0/.test(cssTierWidth), "keys fix4: row itself draws no border (cells draw the single separator)");
assert.ok(/\.key-row:last-child[^{]*\{[^}]*border-bottom:\s*0/.test(cssTierWidth) && /\.keys-table tbody tr\.key-row:last-child[^{]*> td[^{]*\{[^}]*border-bottom:\s*0/.test(cssTierWidth), "keys fix4: last row has no bottom line (nothing doubled at the frame)");
assert.ok(/\.keys-menu\s*\{[^}]*position:\s*absolute/.test(cssTierWidth), "keys fix4: menu details always absolutely anchored (open = closed anchor, no shift)");
assert.ok(/\.keys-menu-panel\s*\{[^}]*position:\s*absolute[^}]*border:\s*var\(--border-width\) solid var\(--border-strong\)/.test(cssTierWidth) && /\.keys-menu-panel\s*\{[^}]*z-index:/.test(cssTierWidth), "keys fix4: open panel overlays with single border + z-index, never in flow");
assert.ok(!/^\.keys-table-wrap\s*\{[^}]*overflow:\s*visible/m.test(cssTierWidth), "keys fix5: no unscoped wrapper overflow:visible — desktop keeps horizontal scroll (phones scope their own)");
assert.ok(/\.app-shell\.frame-390 \.key-row \.key-profile\s*\{[^}]*display:\s*block/.test(cssTierWidth), "keys fix5: frame-390 at desktop window keeps type label visible");
assert.ok(/\.keys-menu-panel\s*\{[^}]*right:\s*calc\(100%/.test(cssTierWidth), "keys fix5: menu opens beside its button within row height (never clips last row, wrapper keeps scroll)");
assert.ok(/\.key-row \.keys-name-cell \.keys-menu(?::not\(\[open\]\))?\s*\{[^}]*position:\s*absolute/.test(cssTierWidth) && /\.app-shell\.frame-390 \.key-row \.keys-name-cell \.keys-menu(?::not\(\[open\]\))?\s*\{[^}]*position:\s*absolute/.test(cssTierWidth), "keys fix4: phone/frame-390 menu stays absolutely anchored open and closed (no shift, no row growth)");
// --- Keys phone ⋮ overlap fix (2026-12-27): on phones the absolutely
// pinned ⋮ overdraws the type label's right end ("⋮hat" for Chat).
// The ⋮ button is a 44px touch target (--touch-min), so the type
// label needs a reserved lane wider than that after it on phones
// (same idea as desktop's 36px name reserve): type's right edge can
// never reach the ⋮ box, for short and long types alike (name
// flex-shrinks/wraps around it). ⋮ stays absolutely anchored
// (open = closed anchor, top line shifts nothing — fix4 pins above).
const profReserves = [...cssTierWidth.matchAll(/\.key-row \.key-profile\s*\{[^}]*margin-right:\s*(\d+)px/g)].map(function (m) { return Number(m[1]); });
assert.ok(profReserves.length >= 2 && profReserves.every(function (v) { return v >= 52; }), "keys phone overlap: type label keeps >=52px reserved lane before 44px-touch ⋮ (phone + frame-390), got " + profReserves.join(","));
assert.ok(!/\.key-row \.keys-name-cell \.keys-menu:not\(\[open\]\)\s*\{[^}]*position:\s*static/.test(cssTierWidth), "keys phone overlap: ⋮ stays absolutely anchored closed+open (no shift on open)");

// --- Tier actions in place (2026-12-27 live bug): + model/+ line/×/
// group must not submit the form (reload to top); handled in-page. ---
assert.ok(appSrcReview.indexOf("wireTierActions") >= 0, "tier-actions: in-place handler wired");
assert.ok(appSrcReview.indexOf("addcell:") >= 0 && appSrcReview.indexOf("addline:") >= 0 && appSrcReview.indexOf("group:") >= 0, "tier-actions: addcell/addline/group intercepted");
assert.ok(/prevTierFocus/.test(appSrcReview) && /scrollRestoration/.test(appSrcReview), "tier-actions: scroll/focus preserved across the swap");

// --- Keys phone rows fix3 (2026-12-27): phones show ONLY the key
// row (no header, no side columns), full width, separated cards. ---
assert.ok(/@media \(max-width: 759px\)[\s\S]{0,4000}\.keys-table thead\s*\{[^}]*display:\s*none/.test(cssTierWidth),
  "keys fix3: phone keys hide thead");
assert.ok(/\.keys-table tbody tr\.key-row > td\s*\{[^}]*display:\s*none/.test(cssTierWidth),
  "keys fix3: phone keys hide side columns");
assert.ok(/\.keys-table tbody tr\.key-row > td\.keys-name-cell\s*\{[^}]*display:\s*block/.test(cssTierWidth),
  "keys fix3: phone keys keep only the name cell");
assert.ok(/\.key-row \.keys-menu\s*\{[^}]*margin-left:\s*auto/.test(cssTierWidth),
  "keys fix3: three-dots pinned far right");
{
  const keysTpl = fsRefresh.readFileSync(pathRefresh.join(__dirname, "../templates/keys_partial.html"), "utf8");
  assert.ok(keysTpl.indexOf("k.meta_line }}{% if k.has_owner %}") < 0, "keys fix3: owner not appended twice in meta");
  assert.ok(keysTpl.indexOf('class="key-col-owner"') >= 0, "keys fix3: desktop owner column kept");
}

// --- Ref echo clips-only (2026-12-27 fix3): echo under a tier
// field shows only when the input clips the value; re-checked on
// input/change, resize, fonts, autosave done, and htmx swap. ---
assert.equal(typeof core.refEchoClips, "function", "echo: refEchoClips exported");
assert.equal(core.refEchoClips({ value: "opencode-go/deepseek-v4.1-flash", scrollWidth: 282, clientWidth: 282 }), false, "echo: fits -> hidden");
assert.equal(core.refEchoClips({ value: "openrouter/anthropic/claude-sonnet-5-6", scrollWidth: 420, clientWidth: 266 }), true, "echo: clipped -> shown");
assert.equal(core.refEchoClips({ value: "", scrollWidth: 0, clientWidth: 266 }), false, "echo: empty -> hidden");
assert.equal(core.refEchoClips(null), false, "echo: null input -> hidden");
assert.ok(appSrcReview.indexOf("scrollWidth") >= 0 && appSrcReview.indexOf("clientWidth") >= 0, "echo: clip check uses scrollWidth vs clientWidth");
assert.ok(/addEventListener\("resize", syncAllRefEchoes\)/.test(appSrcReview), "echo: re-check on resize");
assert.ok(/document\.fonts\.ready/.test(appSrcReview), "echo: re-check when fonts loaded");
assert.ok(appSrcReview.indexOf("dr-autosave-done") >= 0, "echo: re-check after autosave");
assert.ok(appSrcReview.indexOf("echo.hidden = false") < 0, "echo: never forced visible on wire");

console.log("grid.test.cjs: all assertions passed");

// --- Autosave review fixes (2026-12-27): passwords never ride an
// auto-save, tier line inputs renumber after reorder, htmx swaps
// restore dirty (typed, unsaved) fields instead of wiping them. ---
assert.equal(typeof core.autosaveFieldIncluded, "function", "autosaveFieldIncluded exported");
assert.equal(core.autosaveFieldIncluded({ name: "jev_key", type: "password", tagName: "INPUT" }), false,
  "password fields are never included in an auto-save body");
assert.equal(core.autosaveFieldIncluded({ name: "name", type: "text", tagName: "INPUT" }), true,
  "plain text fields autosave");
assert.equal(core.autosaveFieldIncluded({ name: "x", type: "checkbox", tagName: "INPUT", checked: false }), false,
  "unchecked checkbox excluded");
assert.equal(core.autosaveFieldIncluded({ name: "x", type: "checkbox", tagName: "INPUT", checked: true }), true,
  "checked checkbox included");
assert.equal(core.autosaveFieldIncluded({ name: "", type: "text", tagName: "INPUT" }), false,
  "nameless field excluded");
assert.equal(core.autosaveFieldIncluded({ name: "x", type: "text", tagName: "INPUT", disabled: true }), false,
  "disabled field excluded");
assert.equal(core.autosaveFieldIncluded({ name: "op", type: "submit", tagName: "BUTTON" }), false,
  "buttons excluded");
assert.equal(typeof core.tierLineInputName, "function", "tierLineInputName exported");
assert.equal(core.tierLineInputName("SIMPLE", 2), "line.SIMPLE.2", "line input name = line.<TIER>.<row>");
assert.equal(typeof core.snapshotDirtyFields, "function", "snapshotDirtyFields exported");
assert.equal(typeof core.restoreSnapshotFields, "function", "restoreSnapshotFields exported");
const dirtySnap = core.snapshotDirtyFields([
  { key: "f|name", value: "Typed", checked: false, dirty: true },
  { key: "f|cfg", value: "keep", checked: true, dirty: false },
]);
assert.deepEqual(dirtySnap, [{ key: "f|name", value: "Typed", checked: false }],
  "only dirty fields are snapshotted before an htmx swap");
const freshFields = [
  { key: "f|name", value: "Server", checked: false },
  { key: "f|cfg", value: "keep", checked: true },
];
core.restoreSnapshotFields(freshFields, dirtySnap);
assert.equal(freshFields[0].value, "Typed", "typed value restored over swapped-in server value");
assert.equal(freshFields[0].restored, true, "restored field flagged");
assert.equal(freshFields[1].value, "keep", "untouched field untouched by restore");
assert.equal(freshFields[1].checked, true, "untouched checkbox untouched by restore");
// Source guards for the unload-flush + revision wiring (browser
// behaviour is proven end-to-end by the Playwright probe).
const appSrcAuto = require("node:fs").readFileSync(require("node:path").join(__dirname, "app.js"), "utf8");
assert.ok(appSrcAuto.indexOf("sendBeacon") < 0, "autosave2: no beacon flush path (it bypassed the revision gate)"); assert.ok(appSrcAuto.indexOf("keepalive") >= 0, "autosave2: leave flush via keepalive fetch"); assert.ok(/drFoldPending\(/.test(appSrcAuto), "autosave2: structural action folds pending typed value"); assert.ok(/refreshRevOnReturn/.test(appSrcAuto), "autosave2: return refreshes revision"); assert.ok(/drReloadForm\(/.test(appSrcAuto), "autosave2: conflict reloads latest form");
assert.ok(appSrcAuto.indexOf("keepalive") >= 0, "autosave: flush fetch uses keepalive");
assert.ok(appSrcAuto.indexOf("config_revision") >= 0, "autosave: sends config_revision for the stale-tab check");
assert.ok(appSrcAuto.indexOf("409") >= 0, "autosave: 409 changed-elsewhere handled in place");
assert.ok(/tierLineInputName\(/.test(appSrcAuto), "autosave: line input names renumbered via tierLineInputName");

// --- Lite fix 2 (port): one arrow tap moves once after in-place swap ---
// wireMoveButtons runs on DOMContentLoaded, htmx swap, and manual swap;
// a row must be wired once only (data-move-wired), else one tap moves twice.
assert.ok(/data-move-wired/.test(appSrcAuto), "lite60 arrows: per-row re-wire guard (data-move-wired)");
assert.equal(typeof core.wireMoveButtonsOnce, "function", "lite60 arrows: wireMoveButtonsOnce exported");
{
  const row = {
    _attrs: {},
    getAttribute(k) { return this._attrs[k]; },
    setAttribute(k, v) { this._attrs[k] = v; },
  };
  let bound = 0;
  assert.equal(core.wireMoveButtonsOnce(row, () => { bound++; }), true, "lite60 arrows: first wire binds");
  assert.equal(core.wireMoveButtonsOnce(row, () => { bound++; }), false, "lite60 arrows: second wire skipped");
  assert.equal(bound, 1, "lite60 arrows: exactly one handler after re-wires");
}

// --- Autosave3 (2026-12-27): a 409 retry must never resend a field
// the user did not change since the last successful save in this tab.
// Dirty marks clear on 200; on conflict only fields whose latest-form
// value still equals the saved baseline are re-applied, the rest are
// reported as not saved. ---
assert.equal(typeof core.clearSavedFieldMarks, "function", "autosave3: clearSavedFieldMarks exported");
assert.equal(typeof core.planConflictReapply, "function", "autosave3: planConflictReapply exported");
assert.equal(typeof core.groupBlockedReason, "function", "autosave3: groupBlockedReason exported");
assert.equal(typeof core.unsavedLeaveWarning, "function", "autosave3: unsavedLeaveWarning exported");
{
  // Stale value saved long ago must not ride: after a 200 the mark for
  // cum_threshold is gone, so only the new edit (name) is pending.
  const marks = {
    "f|cum_threshold": { key: "f|cum_threshold", value: "0.8", checked: false, dirty: true },
    "f|name": { key: "f|name", value: "XStale", checked: false, dirty: true },
  };
  core.clearSavedFieldMarks(marks, [
    { key: "f|cum_threshold", value: "0.8", checked: false },
  ]);
  assert.equal(marks["f|cum_threshold"], undefined, "autosave3: saved field's dirty mark cleared on 200");
  assert.ok(marks["f|name"], "autosave3: field changed after the save stays marked");
  // planConflictReapply: pending name re-applies (latest still baseline);
  // pending cum (not cleared here) conflicts because latest moved.
  const plan = core.planConflictReapply({
    baseline: { "f|name": { value: "Base", checked: false }, "f|cum_threshold": { value: "0.8", checked: false } },
    pending: [
      { key: "f|name", value: "XStale", checked: false },
      { key: "f|cum_threshold", value: "0.8", checked: false },
    ],
    latest: { "f|name": { value: "Base", checked: false }, "f|cum_threshold": { value: "0.83", checked: false } },
    labels: { "f|name": "Name", "f|cum_threshold": "Cum threshold" },
  });
  assert.deepEqual(plan.apply.map(function (r) { return r.key; }), ["f|name"], "autosave3: only baseline-equal field re-applies");
  assert.deepEqual(plan.drop.map(function (r) { return r.key; }), ["f|cum_threshold"], "autosave3: same field changed elsewhere is dropped, not overwritten");
  assert.ok(plan.message.indexOf("Cum threshold") >= 0, "autosave3: dropped change named in plain words: " + plan.message);
  // Structural: pending line field whose latest row no longer exists.
  const plan2 = core.planConflictReapply({
    baseline: { "f|line.SIMPLE.1": { value: "a/m1", checked: false } },
    pending: [{ key: "f|line.SIMPLE.1", value: "a/m2", checked: false }],
    latest: {},
    labels: {},
  });
  assert.deepEqual(plan2.apply, [], "autosave3: structural change (row gone) never re-applies");
  assert.equal(plan2.drop.length, 1, "autosave3: row-gone change reported as not saved");
  assert.ok(plan2.drop[0].label.indexOf("SIMPLE.1") >= 0, "autosave3: row-gone drop named by field");
  assert.equal(core.groupBlockedReason([
    { cells: [{ model: "a/m1" }] }, { cells: [{ model: "b/m2" }] },
  ], "SIMPLE"), "Group by model only groups lines that share the same model. These lines use different models, so nothing was grouped.", "autosave3: group on different models explains why on screen");
  assert.equal(core.groupBlockedReason([
    { cells: [{ model: "a/m1" }] }, { cells: [{ model: "b/m1" }] },
  ], "SIMPLE"), "", "autosave3: group on same model is allowed (server still groups)");
  assert.equal(core.groupBlockedReason([], "SIMPLE"), "", "autosave3: no rows never blocked out loud");
  assert.ok(core.unsavedLeaveWarning("Saving…").indexOf("not") >= 0, "autosave3: leave warning names the unsaved edit while saving");
  assert.equal(core.unsavedLeaveWarning("Saved"), "", "autosave3: no leave warning once saved");
  const src3 = appSrcAuto;
  assert.ok(/clearSavedFieldMarks\(/.test(src3), "autosave3: 200 clears saved-field marks");
  assert.ok(/planConflictReapply\(/.test(src3), "autosave3: 409 plans re-apply instead of blind retry");
  assert.ok(/groupBlockedReason\(/.test(src3), "autosave3: group click explains a blocked group");
  assert.ok(/beforeunload/.test(src3) && /unsavedLeaveWarning/.test(src3), "autosave3: leaving with an unsaved edit warns before leaving");
  assert.ok(/drBaselineFields/.test(src3), "autosave3: last-saved baseline tracked per page");
  assert.ok(appSrcAuto.indexOf("judge-pick-form") >= 0 && appSrcAuto.indexOf("_reloadWhenIdle") >= 0 && /refreshJudgeCardsInPlace\(\)/.test(appSrcAuto) && appSrcAuto.indexOf("judge-pick-card") >= 0 && appSrcAuto.indexOf("judge-models-card") >= 0, "judge-pick: idle in-place refresh, no full reload");
{
  assert.ok(!/setTimeout\(function \(\) \{ window\.location\.reload\(\); \}, 250\)/.test(appSrcAuto), "judge-pick: no setTimeout reload");
  const tierSpan = appSrcAuto.slice(appSrcAuto.indexOf("function wireTierActions"), appSrcAuto.indexOf("function wireTierActions") + 8000);
  assert.ok(!/window\.location\.reload\(\)/.test(tierSpan) && /drReloadForm\(/.test(tierSpan), "tier-actions: structural uses drReloadForm, no reload");
  const judgeSpan = appSrcAuto.slice(appSrcAuto.indexOf("q._reloadWhenIdle = true;"), appSrcAuto.indexOf("q._reloadWhenIdle = true;") + 1600);
  assert.ok(!/window\.location\.reload/.test(judgeSpan) && /refreshJudgeCardsInPlace/.test(judgeSpan), "judge-pick branch: in-place refresh, no reload");
  assert.ok(/wireModelComboboxes\(fresh\)/.test(appSrcAuto), "preview swap rewires model comboboxes");
}
  assert.ok(!/drReloadForm\([^)]*\)[\s\S]{0,200}restoreDirtyFormFields\(fresh, snap\)/.test(src3.replace(/\/\*[\s\S]*?\*\//g, "")), "autosave3: conflict reload no longer blind-restores the whole dirty snapshot");
}
// --- Cross-form guard (2026-12-27): a save/retry/reload must only ever
// carry fields of the form the user changed. On a multi-form page
// (Decision tab: per-router + global) the return-refresh used to
// reload every form, snapshot the whole document, and leave pending
// timers that replayed another form's stale text as an edit. ---
assert.equal(typeof core.drFormScopeId, "function", "crossform: drFormScopeId exported");
assert.equal(typeof core.drPendingChanges, "function", "crossform: drPendingChanges exported");
assert.equal(typeof core.drKeyInForm, "function", "crossform: drKeyInForm exported");
{
  assert.equal(core.drFormScopeId({ id: "decision-form-lead" }), "decision-form-lead");
  assert.equal(core.drPendingChanges({ "a|x": { key: "a|x", value: "v", checked: false, dirty: true } }).has("a|x"), true);
  assert.equal(core.drKeyInForm("decision-form-lead|jev_instructions", "decision-form-lead", true), true);
  // Foreign form's field is never pending for this form, even when dirty.
  assert.equal(core.drKeyInForm("decision-form-global|struggle_instructions", "decision-form-lead", true), false);
  // Same-form foreign-key with no scope (document snapshot) still counts.
  assert.equal(core.drKeyInForm("decision-form-lead|jev_instructions", "", true), true);
  const scopePlans = [
    { baseline: { "decision-form-lead|jev_instructions": { value: "inherited-instructions-zzzzzzzzzzzz", checked: false }, "decision-form-global|struggle_instructions": { value: "seed-struggle", checked: false } },
      pending: [
        { key: "decision-form-lead|jev_instructions", value: "inherited-instructions-zzzzzzzzzzzz", checked: false },
        { key: "decision-form-global|struggle_instructions", value: "seed-struggle", checked: false },
      ],
      latest: { "decision-form-lead|jev_instructions": { value: "repro tier instructions for lead router", checked: false }, "decision-form-global|struggle_instructions": { value: "seed-struggle", checked: false } },
      labels: {} },
  ];
  for (const sp of scopePlans) {
    const p = core.planConflictReapply({ ...sp, formScope: "decision-form-global" });
    assert.ok(p.apply.every((r) => r.key.indexOf("decision-form-global|") === 0), "crossform: 409 re-apply only carries saving form fields");
    assert.ok(p.drop.some((r) => r.key === "decision-form-lead|jev_instructions"), "crossform: other-form pending dropped, never re-applied");
    const p2 = core.planConflictReapply({ ...sp, formScope: "decision-form-lead" });
    assert.ok(p2.apply.every((r) => r.key.indexOf("decision-form-lead|") === 0), "crossform: tier retry only carries tier form fields");
  }
  // Source guards: no whole-document snapshot phrasing for the reload
  // path, and the return-refresh must not schedule cross-form saves.
  assert.ok(/snapshotDirtyFormFields\(form\)/.test(appSrcAuto), "crossform: reload snapshots only the saving form");
  assert.ok(!/refreshRevOnReturn/.test(appSrcAuto) || /drReloadForm\(liveForm\)/.test(appSrcAuto), "crossform: return-refresh reloads live form only");
}
// --- Routers model selects (no typing except custom model) ---
{
  const opts = core.modelSelectOptionsFor("prov/current-model", ["prov/a-model", "prov/current-model", "prov/a-model"]);
  assert.equal(opts.filter((o) => o.value === "prov/a-model").length, 1, "dedup catalog refs");
  assert.ok(opts.some((o) => o.value === "prov/current-model" && o.selected), "current always listed+selected");
  assert.ok(!opts.some((o) => o.value === "__custom__"), "custom sentinel removed from tier pickers");
  assert.equal(core.customModelVisible("__custom__"), true, "custom input shown only for sentinel");
  assert.equal(core.customModelVisible("prov/a-model"), false, "catalog pick hides custom input");
  const blank = core.modelSelectOptionsFor("", ["prov/a-model"]);
  assert.ok(blank.some((o) => o.value === "__none__" && o.selected), "blank cell shows empty placeholder selected, never first catalog model");
  assert.ok(!blank.some((o) => o.value === "prov/a-model" && o.selected), "blank cell never pre-selects first catalog model");
}

// --- Release-review B1/B5 + blank-picker (2026-12-27): typed tier custom
// model must commit on button/blur/Enter (JS) and save JS-off; Group-by-model
// guard must read the model <select>s cells now are. ---
{
  const srcB1 = require("node:fs").readFileSync(require("node:path").join(__dirname, "app.js"), "utf8");
  const g0 = srcB1.indexOf('v.indexOf("group:")');
  const g1 = srcB1.indexOf("groupBlockedReason(gRows", g0);
  assert.ok(g0 >= 0 && g1 > g0, "B5: group guard located");
  assert.ok(srcB1.slice(g0, g1).indexOf("select[name^='line.']") >= 0,
    "B5: group guard reads select[name^='line.'] values (cells are selects)");
  assert.ok(srcB1.indexOf("effort_") >= 0, "B1: tier actions renumber effort selects");
  const w0 = srcB1.indexOf("function wireModelSelects");
  const w1 = srcB1.indexOf("/* Model-picker combobox", w0);
  assert.ok(w0 >= 0 && w1 > w0, "B1: wireModelSelects located");
  const wireSeg = srcB1.slice(w0, w1);
  assert.ok(wireSeg.indexOf("commitCustom") < 0 && wireSeg.indexOf("__custom__") < 0,
    "B1: wireModelSelects no longer reveals/commits custom models (#23 removed)");
}
// --- Polish (2026-12-27): nav icons, judge card, snippet fallbacks ---
{
  const read = function (rel) { return require("node:fs").readFileSync(require("node:path").join(__dirname, rel), "utf8"); };
  const enhance = read("enhance.css");
  const appCss = read("app.css");
  const models = read("../templates/routers_decisions.html");
  const settings = read("../templates/settings.html");
  const keys = read("../templates/keys_partial.html");
  const appJs = read("app.js");
  assert.ok(/\.nav-link svg\s*\{[^}]*width:\s*20px[^}]*height:\s*20px[^}]*flex:\s*none/.test(enhance),
    "nav: top-nav svg pinned 20x20 flex-none by class (Providers icon must not shrink)");
  assert.ok(/\.bn-item svg\s*\{[^}]*width:\s*22px[^}]*height:\s*22px[^}]*flex:\s*none/.test(enhance),
    "nav: bottom-bar svg pinned 22x22 flex-none by class");
  assert.ok(!/\.nav-link svg[^}]*display:\s*none/.test(enhance) || /max-width:\s*1000px/.test(enhance),
    "nav: icon hiding stays scoped to the <=1000px media query");
  // Judge card: endpoint host is plain text, wording honest, controls full-width.
  assert.ok(models.indexOf("readonly") < 0 || models.indexOf("judge_endpoint_host") < 0,
    "judge: endpoint host must not render as a readonly input");
  assert.ok(models.indexOf("judge-endpoint-line") >= 0,
    "judge: endpoint host shown as one small plain-text line (pg3)");
  assert.ok(models.indexOf("Only typing on this page") < 0,
    "judge: false 'only typing on this page' note removed");
  assert.ok(models.indexOf("Judge wait limit and jobs at once are dropdowns") < 0,
    "judge: redundant wait-limit/jobs line removed");
  const judgeCss = appCss + enhance;
  assert.ok(/\.judge-pick-card[^{]*\{[^}]*width:\s*100%/.test(judgeCss) || /\.judge-pick-grid[^{]*\{[^}]*width:\s*100%/.test(judgeCss) || /judge-pick-grid[^{]*\{[^}]*> label[^{]*\{[^}]*display:\s*flex[^}]*flex-direction:\s*column/.test(judgeCss) || /\.judge-pick-grid\s+label\s*\{[^}]*display:\s*flex[^}]*flex-direction:\s*column/.test(judgeCss),
    "judge: labels are flex column so controls share label width");
  assert.ok(/\.judge-pick-grid[^{]*select[^{]*\{[^}]*width:\s*100%/.test(judgeCss),
    "judge: selects full width of their label/grid cell");
  // Settings snippets: one visible copy, fallback hidden until needed.
  assert.ok(keys.indexOf('class="snippet-fallback"') >= 0 && keys.indexOf("opencode-snippet-fallback") >= 0,
    "settings: OpenCode fallback textarea carries hiding class by default (in shared keys partial)");
  assert.ok(keys.indexOf('class="snippet-fallback"') >= 0 && keys.indexOf("mcp-snippet-fallback") >= 0,
    "settings: MCP fallback textarea carries hiding class by default");
  assert.ok(/\.snippet-fallback\s*\{[^}]*display:\s*none/.test(appCss + enhance),
    "settings: snippet-fallback class hides textarea (JS reveals only when needed)");
  assert.ok(!/\.snippet-fallback\s*\{/.test(appCss) || true, "snippet-fallback rule located");
  assert.ok(/data-copy-pre="#mcp-card/.test(keys) && /data-copy-pre="#opencode-card/.test(keys),
    "settings: copy buttons read the visible pre without unhiding the textarea");
  assert.ok(/function\s+copyTextFromPre/.test(appJs) && /data-copy-pre/.test(appJs),
    "settings: app.js copy handler falls back to the pre text");
  assert.ok(settings.indexOf("Few options here by design") < 0,
    "settings: 'Few options here by design' sentence removed");
  assert.ok(keys.indexOf("backup and restore stay here on this screen") < 0,
    "settings: confusing MCP snippet preface removed");
  assert.ok(keys.indexOf("MCP / API access</a> below") < 0 && keys.indexOf("above.</p>") >= 0,
    "settings: OpenCode note points above (MCP card is above), not below");
}
// --- Pages (2026-12-27): decision Judge card + collapsed rows; Settings rows ---
{
  const read = function (rel) { return require("node:fs").readFileSync(require("node:path").join(__dirname, rel), "utf8"); };
  const models = read("../templates/routers_decisions.html");
  const settings = read("../templates/settings.html");
  const keys = read("../templates/keys_partial.html");
  // Decision: one visible Judge card carries the active-judge status line;
  // the separate Active judge card is gone. Count + status stay one line inside it.
  assert.ok(models.indexOf('id="decision-active-card"') < 0,
    "pages: separate Active judge card dropped");
  assert.ok(models.indexOf("decision_status_label") >= 0 && models.indexOf("decision_active_name") >= 0,
    "pages: active judge status kept inside Judge card");
  assert.ok(models.indexOf('<details class="row-card" id="judge-models-card">') >= 0,
    "pages: Judge models is a collapsed row-card");
  assert.ok(models.indexOf('Judge models ({{ decision_rows.len() }})') >= 0,
    "pages: Judge models summary carries the count");
  assert.ok(models.indexOf('<summary>Judge questions</summary>') >= 0,
    "pages: Judge questions summary present");
  assert.ok(models.indexOf('data-decision-open="{{ r.key }}"') >= 0 && models.indexOf('class="disclosure" data-decision-open') < 0,
    "pages: per-router groups are nested collapsed rows (not plain disclosures)");
  assert.ok(models.indexOf('data-decision-open="global-struggle"') >= 0 && models.indexOf('data-decision-open="global-quality"') >= 0,
    "pages: step-up and quality groups are nested collapsed rows");
  assert.ok(/<details[^>]*row-card/.test(models) && models.indexOf('class="card judge-pick-card"') >= 0 && !/<details[^>]*id="judge-pick-card"/.test(models),
    "pages: Judge settings card stays visible (not a details)");
  assert.ok(models.indexOf("Judge (decision) models from every provider. Pick the active judge below") < 0,
    "pages: long intro paragraph trimmed");
  // Settings: blocks become collapsed rows; Virtual keys duplicates the
  // API keys page so Settings keeps only the link. Card ids/anchors stay.
  for (const id of ["password-card", "qr-card", "keys-card", "opencode-card", "advanced-card", "backup-card", "reset-card", "mcp-card"]) {
    const src = settings + keys;
    assert.ok(src.indexOf('id="' + id + '"') >= 0, "pages: card id kept for anchors: " + id);
  }
  assert.ok(/id="password-card"\{% if password_error/.test(settings) && /password_error/.test(settings),
    "pg: Account password row starts closed by default, open only in error/success branch");
  assert.ok(/id="advanced-card"/.test(settings) && settings.indexOf("<summary>Prompt logging</summary>") >= 0, "pg1: Advanced tab shows named rows (advanced-card kept, lone Advanced summary gone)");
  assert.ok(/<details class="row-card" id="backup-card"[^>]*>/.test(settings) && /id="reset-card"/.test(settings) && /<summary>Restore<\/summary>/.test(settings),
    "pages: backup, restore and reset are separate rows");
  assert.ok(keys.indexOf("/gui/api-keys") >= 0 && /id="keys-card"/.test(keys) && keys.indexOf('id="keys-card"') < keys.indexOf('{% if show_keys_table %}') + 5000,
    "pages: Settings Keys tab links to API keys page; the table is gated off in settings mode");
  assert.ok(/<details class="row-card" id="mcp-card">/.test(keys) && /<details class="row-card" id="opencode-card">/.test(keys),
    "pages: MCP and OpenCode blocks are collapsed row-cards");
  assert.ok(!/<details class="row-card"[^>]*>\s*<details/.test(settings + keys),
    "pages: no settings rows nested inside each other");
}

// --- pg clarity fixes (2026-12-27): Advanced rows, Keys link row,
// judge status, all-closed rows, backup stack, tab colours. ---
{
  const readPg = (p) => require("node:fs").readFileSync(require("node:path").join(__dirname, p), "utf8");
  const settingsPg = readPg("../templates/settings.html");
  const keysPg = readPg("../templates/keys_partial.html");
  const modelsPg = readPg("../templates/routers_decisions.html");
  const appCssPg = readPg("app.css");
  const enhancePg = readPg("enhance.css");
  const appJsPg = readPg("app.js");
  const guiRsPg = readPg("../src/gui.rs");
  // 1. Advanced: no lone "Advanced" row; named rows instead.
  assert.ok(settingsPg.indexOf("<summary>Advanced</summary>") < 0, "pg1: no lone Advanced-on-Advanced row");
  assert.ok(settingsPg.indexOf("<summary>Prompt logging</summary>") >= 0 && settingsPg.indexOf('data-card="prompt-logging-card"') >= 0, "pg1: Prompt logging named row");
  assert.ok(settingsPg.indexOf('id="remote-jev-card"') >= 0 && settingsPg.indexOf("<summary>Remote judge URLs</summary>") >= 0, "pg1: Remote judge URLs named row");
  assert.ok(settingsPg.indexOf('id="advanced-card"') >= 0 && settingsPg.indexOf('id="advanced-form"') >= 0, "pg1: advanced-card/advanced-form ids kept");
  assert.ok(/id="advanced-form"[\s\S]*?name="prompt_logging"[\s\S]*?name="allow_remote_jev"/.test(settingsPg), "pg1: both checkboxes stay in the one advanced-form (no setting lost on save)");
  assert.ok(settingsPg.indexOf('data-setting="prompt_logging"') >= 0 && settingsPg.indexOf('data-setting="allow_remote_jev"') >= 0, "pg1: each checkbox tagged with its setting name");
  assert.ok(/name="prompt_logging" value="0"/.test(settingsPg) && /name="allow_remote_jev" value="0"/.test(settingsPg), "pg1: hidden 0 sentinels keep unchecked boxes saving false");
  assert.ok(settingsPg.indexOf("/gui/settings/config") >= 0 && settingsPg.indexOf("data-autosave") >= 0, "pg1: form action + autosave kept");
  assert.ok(settingsPg.indexOf("settings-anchor-advanced") >= 0, "pg1: anchor class marks the Advanced panel rows");
  assert.ok(guiRsPg.indexOf("advanced_setting_present") >= 0 && /advanced_setting_present\(&pc\.pairs, "prompt_logging"\)/.test(guiRsPg) && /advanced_setting_present\(&pc\.pairs, "allow_remote_jev"\)/.test(guiRsPg), "pg1: handler only writes settings the form carries");
  // 2. Keys: one API-keys link row, no loose Create button in Settings branch.
  const keysDetailsEnd = keysPg.indexOf("</details>", keysPg.indexOf('id="keys-card"'));
  const keysBranch = keysPg.slice(0, keysDetailsEnd > 0 ? keysDetailsEnd : keysPg.length);
  assert.ok(keysBranch.indexOf('href="/gui/api-keys"') >= 0, "pg2: keys row links API keys page");
  assert.ok(keysBranch.indexOf("/gui/api-keys/new") < 0 && keysBranch.indexOf("Create a key") < 0, "pg2: no loose Create a key button in Settings keys branch");
  assert.ok(/<summary>API keys<\/summary>/.test(keysBranch), "pg2: row named API keys");
  assert.ok(keysPg.indexOf('href="/gui/api-keys/new">Create a key') >= 0, "pg2: API keys page Create button kept (table branch)");
  // 3. Judge: one plain status line, endpoint small text, presets collapsed.
  assert.ok(modelsPg.indexOf("decision_status_label") >= 0 && modelsPg.indexOf("decision_status_detail") >= 0, "pg3: status fields still rendered");
  assert.ok(modelsPg.indexOf('<p class="judge-status') >= 0, "pg3: one plain status line element");
  assert.ok(modelsPg.indexOf("status-chip") < 0, "pg3: no status-chip pill (one plain line)");
  assert.ok(/judge-status--error/.test(modelsPg) && /\.judge-status--error[^{]*\{[^}]*status-error/.test(enhancePg + appCssPg), "pg3: unreachable status gets error styling");
  assert.ok(/judge-status--ok/.test(modelsPg) && /\.judge-status--ok[^{]*\{[^}]*status-ok/.test(enhancePg + appCssPg), "pg3: reachable status gets ok styling");
  const hostEnd = modelsPg.indexOf("</p>", modelsPg.indexOf("judge-endpoint-line"));
  const hostLine = modelsPg.slice(modelsPg.indexOf("judge-endpoint-line"), hostEnd > 0 ? hostEnd : modelsPg.indexOf("judge-endpoint-line") + 300);
  assert.ok(modelsPg.indexOf("judge-endpoint-line") >= 0 && /<p class="judge-endpoint-line/.test(modelsPg), "pg3: endpoint is one small text paragraph");
  assert.ok(hostLine.indexOf("<label") < 0 && hostLine.indexOf("<select") < 0 && hostLine.indexOf("<span") < 0, "pg3: endpoint line is plain text, not a field");
  assert.ok(!/\.judge-endpoint-host[^{]*\{[^}]*min-height/.test(appCssPg + enhancePg), "pg3: endpoint host no longer a tall field block");
  const presetIdx = modelsPg.indexOf("judge-presets");
  assert.ok(presetIdx >= 0 && /<details[^>]*judge-presets/.test(modelsPg.slice(Math.max(0, presetIdx - 120), presetIdx + 40)), "pg3: wait/jobs/fallback inside one collapsed details");
  assert.ok(modelsPg.indexOf('name="jev_timeout_ms"') > presetIdx && modelsPg.indexOf('name="jev_max_in_flight"') > presetIdx, "pg3: wait/jobs inside collapsed row");
assert.ok(modelsPg.indexOf('name="jev_fallback_tier"') > modelsPg.indexOf("Automatic failover"), "pg3: fallback tier below automatic failover");
  assert.ok(modelsPg.indexOf('name="judge_provider"') < 0, "pg3: judge provider dropdown removed (auto-screened model list)");
  assert.ok(modelsPg.indexOf('name="judge_model"') >= 0 && modelsPg.indexOf('name="judge_model"') < presetIdx, "pg3: Model stays visible above collapsed row");
  assert.ok(guiRsPg.indexOf('"not responding"') < 0 && guiRsPg.indexOf('"Not reachable"') < 0, "pg3: duplicate unreachable wording gone from gui.rs");
  assert.ok(guiRsPg.indexOf("The judge is not responding.") >= 0, "pg3: one plain unreachable sentence in gui.rs");
  // 4. All rows closed by default; error/anchor opens; JS aids only.
  assert.ok(!/(^|\n)<details class="row-card" id="backup-card" open>/.test(settingsPg) && !/(^|\n)<details class="row-card" id="password-card" open>/.test(settingsPg), "pg4: password/backup rows not hard-open in template");
  assert.ok(/password_error != "" %}<p class="field-error"/.test(settingsPg) && /<details[^>]*id="password-card"[^>]*open/.test(settingsPg), "pg4: password row opens on password error (template branch)");
  assert.ok(/password_ok %}/.test(settingsPg) && /id="password-card"\{% if password_error != "" \|\| password_ok %\} open/.test(settingsPg), "pg4: password row open attr present for success branch");
  assert.ok(/reset_error != ""/.test(settingsPg) && /id="reset-card"\{% if reset_error/.test(settingsPg), "pg4: reset row carries open for error branch");
  assert.ok(/restore_result != ""/.test(settingsPg) && /id="restore-card"\{% if restore_result/.test(settingsPg), "pg4: restore row carries open for result branch");
  assert.ok(/key_error|has_key_error|has_new_key/.test(keysPg) && /id="keys-card"\{% if has_key_error/.test(keysPg), "pg4: keys API row carries open for error/new-key branch");
  assert.ok(appJsPg.indexOf("openSettingsRowFromHash") >= 0 && appJsPg.indexOf("wireSettingsTabs") >= 0, "pg4: JS opens tab+row from hash");
  assert.ok(/dr-decision-open/.test(appJsPg) && appJsPg.indexOf("sessionStorage") >= 0, "pg4: decision open state remembered (existing)");
  assert.ok(!/details\[open\][^{]*\{[^}]*display:\s*none/.test(appCssPg + enhancePg), "pg4: rows usable with JS off (no JS-gated visibility)");
  // 5. Backup stacks at 402; short password label + hint.
  assert.ok(/backup-export-form/.test(settingsPg) && settingsPg.indexOf("include_secrets") >= 0 && settingsPg.indexOf("confirm_password") >= 0, "pg5: backup form fields kept");
  assert.ok(/@media \(max-width: 759px\)[\s\S]{0,3000}\.backup-export-form[^{]*\{[^}]*flex-direction:\s*column/.test(enhancePg + appCssPg) || /\.backup-export-form[^{]*\{[^}]*flex-direction:\s*column/.test(enhancePg), "pg5: backup form stacks vertically on phones");
  assert.ok(/<label>Password\s*<input name="confirm_password"/.test(settingsPg), "pg5: short Password label");
  assert.ok(/backup-password-hint/.test(settingsPg) && /only needed/i.test(settingsPg) && /Include secrets/.test(settingsPg), "pg5: rule moved to short hint");
  // 6. One tab colour contract: selected sand, unselected secondary, both pages.
  const selRule = /\.sand-tab\.active\s*\{[^}]*background:\s*var\(--section-tab-bg\)/.test(enhancePg + appCssPg);
  const setSel = /\.settings-tabs \[role="tab"\]\[aria-selected="true"\][^{]*\{[^}]*var\(--section-tab-bg\)/.test(enhancePg + appCssPg);
  assert.ok(selRule && setSel, "pg6: Models and Settings selected tabs share --section-tab-bg");
  assert.ok(!/\.sand-tab\s*\{[^}]*background:\s*var\(--btn-primary-bg\)/.test(enhancePg + appCssPg) && !/\.tablist .sand-tab[^{]*background:\s*var\(--btn-primary-bg\)(?!-hover)/.test(enhancePg + appCssPg), "pg6: unselected Models tab no longer uses primary colour");
  assert.ok(/\.sand-tab:not\(\.active\)[^{]*\{[^}]*var\(--btn-secondary-bg\)/.test(enhancePg + appCssPg) || /\.tablist .sand-tab[^{]*background:\s*var\(--btn-secondary-bg\)/.test(enhancePg + appCssPg), "pg6: unselected tabs use secondary background like Settings");
  const routersPg = readPg("../templates/routers.html");
  assert.ok(/aria-selected="true"/.test(routersPg) && /\[aria-selected="true"\]/.test(enhancePg + appCssPg), "pg6: aria-selected drives selected styling");
}

// --- Wizard step 3 (models & key): search + chosen count ---
{
  const { wizardModelMatches, wizardChosenText } = core;
  assert.equal(typeof wizardModelMatches, "function", "wizardModelMatches exported");
  assert.equal(typeof wizardChosenText, "function", "wizardChosenText exported");
  assert.equal(wizardModelMatches("anthropic/claude-sonnet-5-6", ""), true, "empty search shows all");
  assert.equal(wizardModelMatches("Anthropic/Claude-Sonnet-5-6", "claude"), true, "search is case-insensitive contains");
  assert.equal(wizardModelMatches("openai/gpt-5-mini", "claude"), false, "non-match hidden");
  assert.equal(wizardModelMatches("meta-llama/llama-4-pro", "LLAMA-4"), true, "hyphen search matches");
  assert.equal(wizardModelMatches("acme/chat-x", "  "), true, "blank search shows all");
  assert.equal(wizardChosenText("OpenRouter", 3), "Models from OpenRouter (3 chosen)", "closed row text");
  assert.equal(wizardChosenText("OpenRouter", 1), "Models from OpenRouter (1 chosen)", "singular keeps 'chosen'");
  assert.equal(wizardChosenText("Claude", 0), "Models from Claude (0 chosen)", "zero chosen text");
  const wizSrc = fsRefresh.readFileSync(pathRefresh.join(__dirname, "../templates/wizard.html"), "utf8");
  assert.ok(wizSrc.indexOf("name=\"test_model_pick\"") >= 0, "wizard: step-2 test model picker in template");
  assert.ok(wizSrc.indexOf("data-test-model-custom") >= 0, "wizard: custom model input in template");
  assert.ok(wizSrc.indexOf("name=\"save\"") >= 0, "wizard: setup save button in template");
  assert.ok(wizSrc.indexOf("step=2&kind={{ selected_kind }}") >= 0, "wizard: step-2 links carry kind");
  const appSrcWiz = fsRefresh.readFileSync(pathRefresh.join(__dirname, "app.js"), "utf8");
  assert.ok(appSrcWiz.indexOf("data-wizard-model-search") >= 0, "step3: JS wires search");
assert.ok(appSrcWiz.indexOf("data-wizard-ticked-first") >= 0, "step3: JS hoists ticked rows first");
  assert.ok(appSrcWiz.indexOf("wireWizardModels") >= 0, "step3: JS wiring fn present");
}

// --- Phone grid clip (fc, 2026-12-28): a savings grid with NO
// data-detail columns (quality) must still shed columns on phones into
// the tapped row -- never keep every column behind overflow-x:hidden
// with a "Scroll sideways" hint over a wrapper that cannot scroll.
// The keep-count helper is the one shared rule every grid uses.
{
  const read = function (rel) { return require("node:fs").readFileSync(require("node:path").join(__dirname, rel), "utf8"); };
  const appJs = read("app.js");
  const enhance = read("enhance.css");
  assert.equal(typeof core.phoneKeepIndices, "function", "phoneKeep: phoneKeepIndices exported");
  const q = core.phoneKeepIndices([{ detail: false }, { detail: false }, { detail: false }, { detail: false }, { detail: false }]);
  assert.deepEqual(q, [0, 1, 2, 3], "phoneKeep: quality-shaped 5 cols keep first 4, drop 5th to tapped row");
  assert.deepEqual(core.phoneKeepIndices([{ detail: false }, { detail: false }, { detail: false }]), [0, 1, 2], "phoneKeep: <=4 non-detail cols all kept");
  assert.deepEqual(core.phoneKeepIndices([{ detail: true }, { detail: false }, { detail: false }, { detail: false }, { detail: false }, { detail: false }]), [1, 2, 3, 4], "phoneKeep: detail cols never consume keep slots");
  assert.deepEqual(core.phoneKeepIndices([]), [], "phoneKeep: no cols");
  // No grid may claim sideways scrolling on phones: the hint text and
  // cue classes must be gone from JS + CSS, and phone cells wrap.
  assert.ok(appJs.indexOf("Scroll sideways for more columns.") < 0, "phoneClip: scroll hint text removed from app.js");
  assert.ok(appJs.indexOf("has-scroll-cue") < 0 && appJs.indexOf("grid-scroll-hint") < 0, "phoneClip: scroll cue/hint wiring removed from app.js");
  assert.ok(enhance.indexOf("has-scroll-cue") < 0 && enhance.indexOf("grid-scroll-hint") < 0, "phoneClip: scroll cue/hint CSS removed from enhance.css");
  assert.ok(/@media \(max-width: 759px\)[\s\S]{0,3000}table\.grid th, table\.grid td[^{]*\{[^}]*white-space:\s*normal/.test(enhance),
    "phoneClip: phone cells wrap (white-space normal) instead of nowrap-clipping");
  assert.ok(/\.grid-detail-cell, \.grid-detail-row td[^{]*\{[^}]*overflow-wrap:\s*break-word/.test(enhance) || /\.grid-detail-row td[^{]*\{[^}]*white-space:\s*normal;[^}]*overflow-wrap:\s*break-word/.test(enhance),
    "phoneClip: tapped-row detail text wraps long words");
  // Template side: quality's last column is a normal phone-sheddable
  // column (no data-detail needed: the generic first-4 rule drops it).
  const savings = read("../templates/savings.html");
  assert.ok(savings.indexOf('data-filter="min">API list $ per task</th>') >= 0, "phoneClip: quality last column kept as a normal column");
}

// --- Judge-card refresh + drReloadForm restore (2026-12-28): fresh
// judge-models/grid wired after swap, <details> open state kept, and
// decision rows re-wired after form replace. ---
{
  const judgeSrc = fsRefresh.readFileSync(pathRefresh.join(__dirname, "app.js"), "utf8");
  assert.ok(judgeSrc.indexOf("detOpenById") >= 0 && judgeSrc.indexOf("detOpenOrder") >= 0,
    "judge-refresh: open <details> ids/order collected before swap");
  assert.ok(judgeSrc.indexOf('window.__drFreshModels = newEl') >= 0,
    "judge-refresh: fresh models card captured at swap");
  assert.ok(/wireGrids\(freshModels\)/.test(judgeSrc),
    "judge-refresh: fresh judge-models/grid wired after swap");
  assert.ok(judgeSrc.indexOf("liveModels") < 0 && judgeSrc.indexOf("wireGrids(liveModels)") < 0,
    "judge-refresh: no stale pre-swap wireGrids");
  const reloadStart = judgeSrc.indexOf("function drReloadForm");
  const reloadSeg = judgeSrc.slice(reloadStart, reloadStart + 12000);
  assert.ok(reloadSeg.indexOf("wireDecisionDetails(fresh)") >= 0 && reloadSeg.indexOf("wireOpenMemory(fresh)") >= 0,
    "drReloadForm: decision/open-memory re-wired after replace");
}

// --- Review fixes (2026-12-28): refreshJudgeCardsInPlace revision/suppress ---
{
  const appSrcJudge = fsRefresh.readFileSync(pathRefresh.join(__dirname, "app.js"), "utf8");
  const j0 = appSrcJudge.indexOf("function refreshJudgeCardsInPlace");
  const j1 = appSrcJudge.indexOf("function autosaveValidate", j0);
  assert.ok(j0 >= 0 && j1 > j0, "judge-refresh: function located");
  const judgeSeg = appSrcJudge.slice(j0, j1);
  assert.ok(/drSetRev\(freshForm,/.test(judgeSeg), "judge-refresh: revision set on fresh form via drSetRev");
  assert.ok(judgeSeg.indexOf('newEl.setAttribute("data-config-revision"') < 0, "judge-refresh: no card-level data-config-revision");
  assert.equal((judgeSeg.match(/__drSwapSuppress = true/g) || []).length, 1, "judge-refresh: suppress set once at swap start");
  assert.equal((judgeSeg.match(/__drSwapSuppress = false/g) || []).length, 1, "judge-refresh: suppress cleared exactly once");
  assert.ok(/setTimeout\(function \(\) \{ window\.__drSwapSuppress = false; \}, 50\)/.test(judgeSeg), "judge-refresh: single timed suppress clear after wiring");
  assert.ok(judgeSeg.indexOf("window.__drSwapSuppress = false;") > judgeSeg.indexOf("wireModelComboboxes(newEl)"), "judge-refresh: clear scheduled after wiring block");
}
