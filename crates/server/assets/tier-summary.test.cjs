"use strict";
/* Node tests for Task 12 tier-summary refresh (no real DOM needed).
   Run: node crates/server/assets/tier-summary.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const core = require("./app.js");

assert.equal(typeof core.applyTierSummaries, "function", "applyTierSummaries exported");

function el() { return { textContent: "" }; }
function rootWith(cards) {
  return {
    querySelector(sel) {
      const m = /^\.row-card\[data-tier="([^"]+)"\] \.tier-model-list$/.exec(sel);
      if (!m) return null;
      return Object.prototype.hasOwnProperty.call(cards, m[1]) ? cards[m[1]] : null;
    },
  };
}

// Minimal fake document: applyTierSummaries must only touch named tiers.
const simple = el(), medium = el(), complex = el(), reasoning = el();
simple.textContent = "old simple";
medium.textContent = "old medium";
complex.textContent = "old complex";
reasoning.textContent = "old reasoning";
const root = rootWith({ SIMPLE: simple, MEDIUM: medium, COMPLEX: complex, REASONING: reasoning });

const updated = core.applyTierSummaries(root, {
  SIMPLE: "new simple list",
  MEDIUM: "new medium list",
});
assert.equal(simple.textContent, "new simple list", "SIMPLE list updated");
assert.equal(medium.textContent, "new medium list", "MEDIUM list updated");
assert.equal(complex.textContent, "old complex", "unnamed COMPLEX untouched");
assert.equal(reasoning.textContent, "old reasoning", "unnamed REASONING untouched");
assert.equal(updated, 2, "returns count updated");

// Absent cards and non-string values are ignored without throwing; a blank
// string value clears an emptied tier's summary (server sends "" then).
const lone = el();
lone.textContent = "keep me";
const root2 = rootWith({ SIMPLE: lone });
assert.doesNotThrow(() => core.applyTierSummaries(root2, {
  SIMPLE: "only simple",
  MEDIUM: "no card for medium",
  COMPLEX: 42,
  REASONING: null,
}), "absent cards and non-string values ignored");
assert.equal(lone.textContent, "only simple", "present card still updated");
assert.equal(core.applyTierSummaries(root2, { SIMPLE: "" }), 1, "blank string clears an emptied tier summary");
assert.equal(lone.textContent, "", "emptied tier shows no stale summary text");
assert.equal(core.applyTierSummaries(root2, null), 0, "null summaries ignored");
assert.equal(core.applyTierSummaries(null, { SIMPLE: "x" }), 0, "null root ignored");
assert.equal(core.applyTierSummaries(root2, { SIMPLE: ["not", "a", "string"] }), 0, "array value ignored");

// Source assertions: autosaveRun success branch applies summaries for router-form only.
const appJs = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
assert.ok(appJs.indexOf("function applyTierSummaries") >= 0, "applyTierSummaries defined");
assert.ok(appJs.indexOf("applyTierSummaries: applyTierSummaries") >= 0, "applyTierSummaries exported in module.exports");
const runAt = appJs.indexOf("function autosaveRun");
assert.ok(runAt >= 0, "autosaveRun present");
const runEnd = appJs.indexOf("\n  function ", runAt + 1);
const runSrc = appJs.slice(runAt, runEnd > runAt ? runEnd : runAt + 30000);
assert.ok(runSrc.indexOf("res.status >= 200 && res.status < 300") >= 0, "success branch present in autosaveRun");
const call = 'if (form.id === "router-form" && parsed && parsed.summaries) applyTierSummaries(document, parsed.summaries);';
assert.ok(runSrc.indexOf(call) >= 0, "autosaveRun calls applyTierSummaries gated on router-form + parsed summaries");
assert.ok(runSrc.indexOf("var parsed = null;") >= 0, "autosaveRun parses res.txt once into parsed");
assert.ok(runSrc.indexOf("parsed = JSON.parse(res.txt)") >= 0, "autosaveRun parses res.txt into parsed");
assert.ok(runSrc.indexOf("j.rev") >= 0, "existing j.rev handling preserved");
assert.ok(!/window\.location\.reload\s*\(/.test(runSrc), "no location.reload introduced in autosaveRun");
// The call must sit inside the 2xx success branch, after the baseline updates.
const successAt = runSrc.indexOf("res.status >= 200 && res.status < 300");
const callAt = runSrc.indexOf(call);
assert.ok(callAt > successAt, "summaries applied inside success branch");
assert.ok(callAt < runSrc.indexOf("} else {", successAt), "summaries applied before the error branch");

console.log("tier-summary.test.cjs: all assertions passed");
