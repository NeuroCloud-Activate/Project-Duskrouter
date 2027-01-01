"use strict";
/* Node test: Dynamic Weighting option spacing (multi-line .dw-option must
   not be clipped to the 44px .check-label box; provider body gap 12px) and
   the compact Activity range bar (no stacked label margin) plus the
   wireActivityRange auto-date wiring in app.js.
   Run: node crates/server/assets/dw-spacing.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const assets = __dirname;
const enhance = fs.readFileSync(path.join(assets, "enhance.css"), "utf8");
const appJs = fs.readFileSync(path.join(assets, "app.js"), "utf8");
const tpl = fs.readFileSync(path.join(assets, "../templates/activity.html"), "utf8");

// --- CSS block extractor: body of the exact rule, or "" ---
function cssBody(css, rule) {
  const at = css.indexOf(rule);
  if (at < 0) return "";
  const open = css.indexOf("{", at);
  const close = css.indexOf("}", open);
  return css.slice(open + 1, close < 0 ? css.length : close);
}

// (a) Dynamic Weighting options grow past the fixed .check-label height.
const dwBody = cssBody(enhance, ".dw-option {");
assert.ok(dwBody.indexOf("height: auto") >= 0, ".dw-option overrides fixed height with height: auto");
assert.ok(dwBody.indexOf("max-height: none") >= 0, ".dw-option overrides max-height with none");
assert.ok(dwBody.indexOf("min-height: var(--touch-min)") >= 0, ".dw-option keeps the 44px tap target (min-height)");

const dwProviderBody = cssBody(enhance, ".dw-provider-body {");
assert.ok(dwProviderBody.indexOf("gap: var(--space-3)") >= 0, ".dw-provider-body gap is var(--space-3) (12px)");

// (b) Activity range bar: labels no longer stack a 12px bottom margin.
const barBody = cssBody(enhance, ".activity-range-bar {");
assert.ok(barBody.indexOf("gap: var(--space-2)") >= 0, ".activity-range-bar gap is var(--space-2) (8px)");

const barLabelBody = cssBody(enhance, ".activity-range-bar label {");
assert.ok(barLabelBody.indexOf("margin-bottom: 0") >= 0, ".activity-range-bar label drops the stacked bottom margin");
assert.ok(barLabelBody.indexOf("display: inline-flex") >= 0, ".activity-range-bar label is inline-flex (one-line rows)");
assert.ok(barLabelBody.indexOf("min-height: var(--touch-min)") >= 0, ".activity-range-bar label keeps the 44px tap target");

// (c) app.js wires the range form: preset dates on change, auto-filled
// dates disabled on submit so relative presets stay relative.
assert.ok(appJs.indexOf("function wireActivityRange") >= 0, "wireActivityRange defined in app.js");
assert.ok(appJs.indexOf("wireActivityRange(wireRoot)") >= 0, "wireActivityRange wired in the htmx afterSwap path");
assert.ok(appJs.indexOf("wireActivityRange(document)") >= 0, "wireActivityRange wired on DOMContentLoaded");
assert.ok(appJs.indexOf("data-auto-from") >= 0, "wireActivityRange reads the auto-filled baseline (data-auto-from)");
assert.ok(appJs.indexOf("data-from-") >= 0, "wireActivityRange reads per-preset dates (data-from-<range>)");
assert.ok(appJs.indexOf(".disabled = true") >= 0, "wireActivityRange disables unchanged auto-filled dates on submit");
const rangeWire = appJs.slice(appJs.indexOf("function wireActivityRange"), appJs.indexOf("function wireCatalogForm"));
assert.ok(rangeWire.indexOf(".disabled = false") >= 0, "wireActivityRange re-enables date inputs when the preset changes");
assert.ok(rangeWire.indexOf("pageshow") >= 0 && rangeWire.indexOf("persisted") >= 0, "wireActivityRange re-enables date inputs on BFCache pageshow");

// (d) Template renders computed display dates + per-preset data attributes,
// while the hidden filter inputs keep the raw explicit f_from/f_to.
assert.ok(tpl.indexOf('name="from" type="date" value="{{ display_from }}"') >= 0, "From input shows display_from");
assert.ok(tpl.indexOf('name="to" type="date" value="{{ display_to }}"') >= 0, "To input shows display_to");
assert.ok(tpl.indexOf('data-auto-from="{{ auto_from }}"') >= 0, "form carries data-auto-from baseline");
assert.ok(tpl.indexOf('data-auto-to="{{ auto_to }}"') >= 0, "form carries data-auto-to baseline");
assert.ok(tpl.indexOf('data-from-24h="{{ preset_from_24h }}"') >= 0, "form carries data-from-24h preset date");
assert.ok(tpl.indexOf('data-to-all="{{ preset_to_all }}"') >= 0, "form carries data-to-all preset date");
assert.ok(tpl.indexOf('<input type="hidden" name="from" value="{{ f_from }}">') >= 0, "hidden filter input keeps raw f_from");

console.log("dw-spacing.test.cjs: all assertions passed");
