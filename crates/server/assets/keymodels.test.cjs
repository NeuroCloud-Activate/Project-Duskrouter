"use strict";
/* Per-key model picker (12-28): pure helpers live in app.js and are
 * exported for this file (no DOM needed). Run:
 * node crates/server/assets/keymodels.test.cjs */
const assert = require("node:assert/strict");
const core = require("./app.js");

assert.equal(typeof core.keyModelMatches, "function", "keyModelMatches exported");
assert.equal(typeof core.keyModelsSummaryText, "function", "keyModelsSummaryText exported");

// --- summary line: All when nothing ticked, N chosen otherwise ---
assert.equal(core.keyModelsSummaryText(0), "Models: All");
assert.equal(core.keyModelsSummaryText(1), "Models: 1 chosen");
assert.equal(core.keyModelsSummaryText(3), "Models: 3 chosen");

// --- search: case-insensitive substring over the row label ---
assert.equal(core.keyModelMatches("Router: fast-cheap", ""), true, "empty search shows all");
assert.equal(core.keyModelMatches("Router: fast-cheap", "fast"), true);
assert.equal(core.keyModelMatches("Router: Fast-Cheap", "FAST"), true, "case-insensitive");
assert.equal(core.keyModelMatches("Model: testconn/model-a", "model-a"), true);
assert.equal(core.keyModelMatches("Model: testconn/model-a", "  model-a  "), true, "trimmed query");
assert.equal(core.keyModelMatches("Model: testconn/model-a", "zzz"), false);
assert.equal(core.keyModelMatches(null, "x"), false);
assert.equal(core.keyModelMatches(undefined, ""), true);

// --- autosave body exclusion: the search input has no name, so it
// can never ride (or trigger) a save; a ticked box does. ---
function fakeEl(name, type, checked) {
  return { name: name, type: type || "text", checked: !!checked, disabled: false, tagName: "INPUT" };
}
assert.equal(core.autosaveFieldIncluded(fakeEl("", "search")), false, "unnamed search input excluded");
assert.equal(core.autosaveFieldIncluded(fakeEl("allowed_models", "checkbox", true)), true, "ticked box included");
assert.equal(core.autosaveFieldIncluded(fakeEl("allowed_models", "checkbox", false)), false, "unticked box excluded");

console.log("keymodels.test.cjs: all checks passed");
