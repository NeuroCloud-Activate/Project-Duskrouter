"use strict";
/* Node test: audio chain row layout — label line first, action buttons one
   row below at every width, and no list markers from <ol>.
   Run: node crates/server/assets/audio-layout.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const assets = __dirname;
const enhance = fs.readFileSync(path.join(assets, "enhance.css"), "utf8");
const tpl = fs.readFileSync(path.join(assets, "../templates/routers_audio.html"), "utf8");
const appJs = fs.readFileSync(path.join(assets, "app.js"), "utf8");

// --- CSS block extractor: body of the exact rule, or "" ---
function cssBody(css, rule) {
  const at = css.indexOf(rule);
  if (at < 0) return "";
  const open = css.indexOf("{", at);
  const close = css.indexOf("}", open);
  return css.slice(open + 1, close < 0 ? css.length : close);
}

// (a) enhance.css audio-chain rules
const listBody = cssBody(enhance, ".audio-chain-list {");
assert.ok(listBody.indexOf("list-style: none") >= 0, "audio-chain-list removes list markers");
assert.ok(listBody.indexOf("padding-left: 0") >= 0, "audio-chain-list removes marker indent");

const rowBody = cssBody(enhance, ".audio-chain-row {");
assert.ok(rowBody.indexOf("display: flex") >= 0, "audio-chain-row is flex");
assert.ok(rowBody.indexOf("flex-wrap: wrap") >= 0, "audio-chain-row wraps to a second line");

const labelBody = cssBody(enhance, ".audio-chain-label {");
assert.ok(labelBody.indexOf("flex: 1 1 auto") >= 0, "audio-chain-label flexes on first line");
assert.ok(labelBody.indexOf("min-width: 0") >= 0, "audio-chain-label can shrink");
assert.ok(labelBody.indexOf("overflow-wrap: anywhere") >= 0, "audio-chain-label wraps long refs");

const actionsBody = cssBody(enhance, ".audio-chain-actions {");
assert.ok(actionsBody.indexOf("flex: 1 0 100%") >= 0, "audio-chain-actions takes full-width second line");
assert.ok(actionsBody.indexOf("display: flex") >= 0, "audio-chain-actions is a flex row");

// (b) template wrappers (transcription + speech)
const wrappers = tpl.match(/<span class="audio-chain-actions">/g) || [];
// 2 legacy cards + 2 named-router loop cards (Slice N2) + repair tiers/named
// loop cards reusing this row template.
assert.equal(wrappers.length, 6, "template has 6 audio-chain-actions wrappers (2 legacy + 2 named loops + repair tier + named repair)");
// Named-router cards reuse this row template; each mode keeps its own scoped save fields.
assert.ok(tpl.indexOf('name="audio_router"') >= 0, "named audio card scope field present");
assert.ok(tpl.indexOf("card.router_key") >= 0, "named audio chain scope bound to router key");
assert.ok(tpl.indexOf("card.kind") >= 0, "named audio chain mode bound to router kind");
for (const chunk of tpl.split('<span class="audio-chain-actions">').slice(1)) {
  const seg = chunk.slice(0, chunk.indexOf("</span>"));
  assert.ok(seg.indexOf('data-audio-move="up"') >= 0, "wrapper holds up button");
  assert.ok(seg.indexOf('data-audio-move="down"') >= 0, "wrapper holds down button");
  assert.ok(seg.indexOf("data-audio-remove") >= 0, "wrapper holds remove button");
}

// (c) app.js rebuildRow builds the same wrapper
assert.ok(appJs.indexOf("function rebuildRow") >= 0, "rebuildRow present");
const rbAt = appJs.indexOf("function rebuildRow");
const rbEnd = appJs.indexOf("\n    function ", rbAt + 1);
const rbSrc = appJs.slice(rbAt, rbEnd > rbAt ? rbEnd : rbAt + 4000);
assert.ok(rbSrc.indexOf('createElement("span")') >= 0, "rebuildRow creates a span");
assert.ok(rbSrc.indexOf("audio-chain-actions") >= 0, "rebuildRow creates the audio-chain-actions span");
assert.ok(rbSrc.indexOf("actions.appendChild(up)") >= 0, "rebuildRow puts up button in actions span");
assert.ok(rbSrc.indexOf("actions.appendChild(down)") >= 0, "rebuildRow puts down button in actions span");
assert.ok(rbSrc.indexOf("actions.appendChild(rm)") >= 0, "rebuildRow puts remove button in actions span");
assert.ok(rbSrc.indexOf("li.appendChild(actions)") >= 0, "rebuildRow appends actions span to the row");
assert.ok(rbSrc.indexOf('setAttribute("data-audio-move", "up")') >= 0, "rebuildRow keeps up attrs");
assert.ok(rbSrc.indexOf('setAttribute("data-audio-move", "down")') >= 0, "rebuildRow keeps down attrs");
assert.ok(rbSrc.indexOf('setAttribute("data-audio-remove"') >= 0, "rebuildRow keeps remove attr");

// (d) Named-routers add forms are <details> disclosures (summary button,
// name field inside, confirm button) — no permanent name fields.
const detailsBlocks = tpl.match(/<details[\s\S]*?<\/details>/g) || [];
assert.equal(detailsBlocks.length, 3, "template has 3 add-router <details> disclosures");
for (const labelVar of ["router_new_transcription.label", "router_new_speech.label", "router_new_repair.label"]) {
  assert.ok(tpl.indexOf('<summary class="btn-secondary">{{ ' + labelVar + " }}</summary>") >= 0, "summary button for " + labelVar);
}
assert.ok(tpl.indexOf("#router-new-audio-card summary.btn-secondary") >= 0, "scoped full-width rule for add-router summaries");
assert.ok(tpl.indexOf("width: 100%") >= 0 || tpl.indexOf("width:100%") >= 0, "add-router summaries are full width");
for (const block of detailsBlocks) {
  assert.ok(block.indexOf('name="name"') >= 0, "name field inside details disclosure");
  assert.ok(block.indexOf(">Add router</button>") >= 0, "confirm button inside details disclosure");
}
{
  const outside = tpl.replace(/<details[\s\S]*?<\/details>/g, "");
  const namedSection = outside.slice(0, outside.indexOf('id="{{ audio_wrapper_id }}"'));
  assert.ok(namedSection.indexOf('name="name"') < 0, "no permanent name field outside details");
  for (const id of ["router-new-audio-transcription-form", "router-new-audio-speech-form", "router-new-audio-repair-form"]) {
    assert.ok(tpl.indexOf('id="' + id + '"') >= 0, "add-router form id kept: " + id);
  }
}

// (e) Repair base tiers: "none" option instead of remove; custom tiers
// keep remove_tier.
assert.ok(tpl.indexOf("tier.is_base_tier") >= 0, "base-tier gate present in template");
assert.ok(tpl.indexOf("Set {{ tier.name }} tier to none") >= 0, "set-none button for base tiers");
assert.ok(tpl.indexOf("this tier is skipped") >= 0, "empty base tier shows skipped note");
assert.ok(tpl.indexOf('value="remove_tier"') >= 0, "remove_tier kept for custom tiers");

// (f) Repair quality test: status section + progress bar revealed on
// submit (app.js), duplicate label/stats span removed, CSS animation
// respects reduced motion.
const appCss = fs.readFileSync(path.join(assets, "app.css"), "utf8");
assert.ok(tpl.indexOf("data-repair-quality-status") >= 0, "quality status section in template");
assert.ok(tpl.indexOf("repair-progress-bar") >= 0, "progress bar fill in template");
assert.ok(tpl.indexOf("Running repair quality test") >= 0, "running status text in template");
assert.ok(tpl.indexOf("<span>{{ r.label }} — {{ r.quality_label }}</span>") < 0, "duplicate label/stats span removed from quality form");
assert.ok(tpl.indexOf(">Run repair quality test</button>") >= 0, "quality-test button kept");
assert.ok(appJs.indexOf("function wireRepairQualityTest") >= 0, "wireRepairQualityTest present in app.js");
assert.ok(appJs.indexOf("repair-quality-form") >= 0, "app.js wires repair-quality-form elements");
assert.ok(appJs.indexOf("data-repair-quality-status") >= 0, "app.js finds the status section");
assert.ok(appJs.indexOf("btn.disabled = true") >= 0, "app.js disables submit button on submit");
assert.ok(appCss.indexOf(".repair-progress-bar") >= 0, "progress bar styled in app.css");
assert.ok(appCss.indexOf("@keyframes repair-progress-slide") >= 0, "indeterminate progress keyframes in app.css");
assert.ok(appCss.indexOf("prefers-reduced-motion") >= 0, "reduced-motion guard in app.css");

// (g) Repair options form auto-saves live; no manual Save button.
const optionsForm = (tpl.split("<form").find(function (s) { return s.indexOf('value="save_options"') >= 0; }) || "").split("</form>")[0];
assert.ok(optionsForm.length > 0, "repair options form present");
assert.ok(optionsForm.indexOf('id="repair-options-form"') >= 0, "repair options form has stable id for autosave");
assert.ok(optionsForm.indexOf("data-autosave") >= 0, "repair options form opts into autosave");
assert.ok(optionsForm.indexOf('data-config-revision="{{ repair_config_revision }}"') >= 0, "repair options form carries config revision");
assert.ok(optionsForm.indexOf('name="config_revision"') >= 0, "repair options form carries revision input");
assert.ok(optionsForm.indexOf("data-autosave-status") >= 0, "repair options form shows autosave status");
assert.ok(optionsForm.replace(/<noscript>[\s\S]*?<\/noscript>/g, "").indexOf(">Save repair options</button>") < 0, "manual save button removed from repair options (noscript fallback kept)");

console.log("audio-layout.test.cjs: all assertions passed");
