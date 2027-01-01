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

console.log("audio-layout.test.cjs: all assertions passed");
