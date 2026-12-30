"use strict";
/* Routers page (routers-ia): open-row memory for the collapsed
 * section rows. Pure helpers live in app.js and are exported for
 * this file (no DOM needed). Run:
 *   node crates/server/assets/rowopen.test.cjs */
const assert = require("node:assert/strict");
const core = require("./app.js");

assert.equal(typeof core.rowKeyOf, "function", "rowKeyOf exported");
assert.equal(typeof core.rowOpenStorageKey, "function", "rowOpenStorageKey exported");
assert.equal(typeof core.rowShouldOpen, "function", "rowShouldOpen exported");
assert.equal(typeof core.rowOpenState, "function", "rowOpenState exported CB");

// --- rowKeyOf: what identifies a row across re-renders ---
assert.equal(core.rowKeyOf({ tier: "SIMPLE" }), "tier:SIMPLE");
assert.equal(core.rowKeyOf({ tier: "COMPLEX" }), "tier:COMPLEX");
assert.equal(core.rowKeyOf({ id: "tryit-card" }), "tryit-card");
assert.equal(core.rowKeyOf({ id: "tryit-card", tier: "SIMPLE" }), "tryit-card", "explicit id wins over tier");
assert.equal(core.rowKeyOf({}), "");
assert.equal(core.rowKeyOf(null), "");
assert.equal(core.rowKeyOf(undefined), "");

// --- storage key: router-scoped, so Lead's open rows never leak into Sub ---
assert.equal(core.rowOpenStorageKey("lead-agent-router", "tier:SIMPLE"), "dr-row-open:lead-agent-router:tier:SIMPLE");
assert.equal(core.rowOpenStorageKey("lead-agent-router", "tier:COMPLEX"), "dr-row-open:lead-agent-router:tier:COMPLEX");
assert.notEqual(
  core.rowOpenStorageKey("lead-agent-router", "tier:SIMPLE"),
  core.rowOpenStorageKey("sub-agent-router", "tier:SIMPLE"),
  "different routers, different keys",
);

// --- rowShouldOpen: force-open always wins; stored choice otherwise ---
assert.equal(core.rowShouldOpen({ forceOpen: true, stored: "0" }), true, "force-open beats a stored closed");
assert.equal(core.rowShouldOpen({ forceOpen: true, stored: null }), true);
assert.equal(core.rowShouldOpen({ forceOpen: false, stored: "1" }), true, "stored open reopens");
assert.equal(core.rowShouldOpen({ forceOpen: false, stored: "0" }), false, "stored closed stays closed");
assert.equal(core.rowShouldOpen({ forceOpen: false, stored: null }), false, "no stored choice: collapsed by default");
assert.equal(core.rowShouldOpen({ forceOpen: false, stored: undefined }), false);
assert.equal(core.rowShouldOpen({}), false);

// --- rowOpenState: what the toggle handler persists ---
assert.equal(core.rowOpenState(true), "1");
assert.equal(core.rowOpenState(false), "0");

// --- rowKeyOf from a data-row-open attribute value ---
assert.equal(core.rowKeyOf({ rowOpen: "tier:SIMPLE" }), "tier:SIMPLE");
assert.equal(core.rowKeyOf({ rowOpen: "sub-agent-trial" }), "sub-agent-trial");

// --- Providers status poll: status-only applier ---
assert.equal(typeof core.applyProviderStatus, "function", "applyProviderStatus exported");
function fakeCard(text) {
  const statusEl = { textContent: text };
  return {
    _statusEl: statusEl,
    querySelector(sel) { return sel === ".row-status" ? statusEl : null; },
  };
}
(function () {
  const cards = { "provider-opendesign": fakeCard("Not ready"), "provider-local-cohere": fakeCard("Not ready") };
  const doc = { getElementById(id) { return cards[id] || null; } };
  const n = core.applyProviderStatus(doc, { providers: [
    { id: "opendesign", ready_label: "Ready", summary_usage_label: "" },
    { id: "local-cohere", ready_label: "Ready", summary_usage_label: "" },
    { id: "missing", ready_label: "Ready", summary_usage_label: "" },
  ]});
  assert.equal(n, 2, "both rows updated in place");
  assert.equal(cards["provider-opendesign"]._statusEl.textContent, "Ready");
  assert.equal(cards["provider-local-cohere"]._statusEl.textContent, "Ready");
  // Idempotent: same data again changes nothing.
  assert.equal(core.applyProviderStatus(doc, { providers: [{ id: "opendesign", ready_label: "Ready", summary_usage_label: "" }] }), 0);
  // Usage figure rides along after the ready label.
  core.applyProviderStatus(doc, { providers: [{ id: "opendesign", ready_label: "Ready", summary_usage_label: "$15.00 left of $15.00 credit" }] });
  assert.equal(cards["provider-opendesign"]._statusEl.textContent, "Ready · $15.00 left of $15.00 credit");
  // Junk input is a no-op.
  assert.equal(core.applyProviderStatus(doc, null), 0);
  assert.equal(core.applyProviderStatus(null, { providers: [] }), 0);
})();

// --- Keyed disclosures (sv-2026-12-28): open panes survive htmx polls ---
assert.equal(typeof core.openKeyStorageKey, "function", "openKeyStorageKey exported");
assert.equal(typeof core.openKeyShouldOpen, "function", "openKeyShouldOpen exported");
assert.equal(core.openKeyStorageKey("savings-how"), "dr-open-key:savings-how");
assert.equal(core.openKeyShouldOpen({ forceOpen: true, stored: "0" }), true, "force-open wins over stored closed");
assert.equal(core.openKeyShouldOpen({ forceOpen: false, stored: "1" }), true, "stored open survives the 60s poll swap");
assert.equal(core.openKeyShouldOpen({ forceOpen: false, stored: "0" }), false, "user closed it: stays closed");
assert.equal(core.openKeyShouldOpen({}), false, "default closed");

console.log("rowopen.test.cjs: all assertions passed");
