"use strict";
/* Node tests for Fix A (judge fallback wiring after form reload / htmx
 * swap) and Fix B (rejected router-form autosave reverts to last-saved).
 * Source-slice checks, same style as failover.test.cjs.
 * Run: node crates/server/assets/judge-revert-wiring.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const core = require("./app.js");

const appJs = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");

function sliceOf(startNeedle, label) {
  const at = appJs.indexOf(startNeedle);
  assert.ok(at >= 0, label + " present");
  const end = appJs.indexOf("\nfunction ", at + 1);
  return appJs.slice(at, end > at ? end : at + 30000);
}

// --- Fix A: drReloadForm wiring includes wireJudgeFallbacks(fresh) ---
const reloadSrc = sliceOf("function drReloadForm", "drReloadForm");
assert.ok(reloadSrc.indexOf("wireJudgeFallbacks(fresh)") >= 0, "drReloadForm wiring calls wireJudgeFallbacks(fresh)");
assert.ok(reloadSrc.indexOf("wireJudgePick()") >= 0, "drReloadForm wiring still calls wireJudgePick()");
assert.ok(reloadSrc.indexOf("wireAudioChains(fresh)") >= 0, "drReloadForm wiring still calls wireAudioChains(fresh)");
assert.ok(reloadSrc.indexOf("wireModelComboboxes(fresh)") >= 0, "drReloadForm wiring still calls wireModelComboboxes(fresh)");

// --- Fix A: htmx:afterSwap wiring includes judge wiring ---
const afterAt = appJs.indexOf("htmx:afterSwap");
assert.ok(afterAt >= 0, "htmx:afterSwap handler present");
const beforeAt = appJs.indexOf("htmx:beforeSwap", afterAt);
const afterSrc = appJs.slice(afterAt, beforeAt > afterAt ? beforeAt : afterAt + 8000);
assert.ok(afterSrc.indexOf("wireJudgePick()") >= 0, "htmx:afterSwap wiring calls wireJudgePick()");
assert.ok(afterSrc.indexOf("wireJudgeFallbacks(wireRoot)") >= 0, "htmx:afterSwap wiring calls wireJudgeFallbacks(wireRoot)");

// --- Fix B1: drReloadForm revert mode clears dirty, skips restore ---
assert.ok(reloadSrc.indexOf('opts.mode === "revert"') >= 0, "drReloadForm supports revert mode");
assert.ok(reloadSrc.indexOf("isRevert") >= 0, "drReloadForm revert branch present");
assert.ok(reloadSrc.indexOf("delete dirtyFieldValues") >= 0, "revert mode clears dirty marks");
assert.ok(reloadSrc.indexOf('mode === "conflict"') >= 0, "conflict mode still present (existing flow unchanged)");

// --- Fix B helper: drRevertForm reloads with mode revert, keeps message ---
const revertSrc = sliceOf("function drRevertForm", "drRevertForm helper");
assert.ok(revertSrc.indexOf('drReloadForm(live, { mode: "revert" })') >= 0, "helper calls drReloadForm revert mode");
assert.ok(revertSrc.indexOf("autosaveStatus(fresh, msg, true)") >= 0, "helper re-applies error status to fresh form");

// --- Fix B2/B3: autosaveRun error + validate branches trigger revert ---
const runSrc = sliceOf("function autosaveRun", "autosaveRun");
assert.ok(runSrc.indexOf("_revertErrorMsg") >= 0, "autosaveRun stores revert error message");
assert.ok(runSrc.indexOf("drRevertForm(") >= 0, "autosaveRun calls revert helper");
assert.ok(runSrc.indexOf('"Duplicate model"') >= 0 || runSrc.indexOf("Duplicate model") >= 0, "autosaveRun checks duplicate validation error");
assert.ok(runSrc.indexOf('form.id === "router-form"') >= 0, "revert scoped to router-form");
// Existing success/conflict paths unchanged.
assert.ok(runSrc.indexOf("applyTierSummaries") >= 0, "success path still applies tier summaries");
assert.ok(runSrc.indexOf("_reloadWhenIdle") >= 0, "judge/audio idle reload still present");
assert.ok(runSrc.indexOf('mode: "conflict"') >= 0, "409 conflict reload still present");

// --- Fix B4: wireTierActions structural JSON error reverts ---
const tierSrc = sliceOf("function wireTierActions", "wireTierActions");
assert.ok(tierSrc.indexOf("drRevertForm(") >= 0, "wireTierActions JSON error branch reverts to saved ladder");

// --- Server-contract text parsing (pure helper, already exported) ---
assert.equal(typeof core.autosaveErrorText, "function", "autosaveErrorText exported");
assert.equal(
  core.autosaveErrorText(400, '{"ok":false,"msg":"duplicate model ref x"}'),
  "Couldn't save: duplicate model ref x — your last good settings are still live",
  "400 JSON msg surfaces as Couldn't-save status"
);
assert.equal(
  core.autosaveErrorText(500, "boom"),
  "Couldn't save: server said 500 — your last good settings are still live",
  "non-JSON error falls back to generic status"
);

console.log("judge-revert-wiring.test.cjs: all checks passed");
