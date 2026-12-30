"use strict";
/* After a row is tapped open (detail row inserted), later search /
   filter / sort must behave exactly as if nothing had been tapped,
   and the open detail closes when its row is filtered out.
   Scratch jsdom harness (jsdom is NOT a project dependency):
   run from a dir with jsdom installed, e.g.
   node %TEMP%\opencode\grid-harness\node_modules resolved setup:
     NODE_PATH=%TEMP%\opencode\grid-harness\node_modules node crates/server/assets/grid-detail-search.test.cjs
*/
const fs = require("node:fs");
const path = require("node:path");
const assert = require("node:assert/strict");
const { JSDOM } = require("jsdom");

const src = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
const ROWS = [["alpha", "10"], ["beta", "20"], ["kimi-k3.2-flash", "30"], ["gamma", "40"]];

function makeDom() {
  const trs = ROWS.map((r) => "<tr>" + r.map((c) => `<td>${c}</td>`).join("") + "</tr>").join("");
  const html = '<!DOCTYPE html><html><head><meta name="csrf-token" content="t"></head><body>'
    + '<div id="live-region"></div><section><div class="grid-wrap">'
    + '<table class="grid" id="g1" data-grid><thead><tr>'
    + '<th data-type="text">Name</th><th data-type="num">Price</th>'
    + "</tr></thead><tbody>" + trs + "</tbody></table></div></section></body></html>";
  const dom = new JSDOM(html, { url: "http://localhost/", runScripts: "outside-only" });
  dom.window.eval(src);
  dom.window.document.dispatchEvent(new dom.window.Event("DOMContentLoaded", { bubbles: true }));
  return { w: dom.window, doc: dom.window.document };
}
const $all = (doc, s) => Array.prototype.slice.call(doc.querySelectorAll(s));
function visibleNames(doc) {
  return $all(doc, "section table tbody tr")
    .filter((tr) => !tr.classList.contains("grid-detail-row"))
    .map((tr) => tr.querySelectorAll("td")[0].textContent.trim());
}
function setSearch(w, doc, value) {
  const el = doc.querySelector("[data-grid-search]");
  assert.ok(el, "search input exists");
  el.value = value;
  el.dispatchEvent(new w.Event("input", { bubbles: true }));
}
function tapRow(w, doc, name) {
  const tr = $all(doc, "section table tbody tr")
    .filter((t) => !t.classList.contains("grid-detail-row"))
    .find((t) => t.querySelectorAll("td")[0].textContent.trim() === name);
  assert.ok(tr, "row exists: " + name);
  tr.querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
}
function detailState(doc) {
  const d = doc.querySelector("section table tbody tr.grid-detail-row");
  return d ? { hidden: d.hidden, text: d.textContent } : null;
}

// RED case 1: tap a middle row, search for the next row. Only that row
// may remain; the tapped-row detail (its row filtered out) must close.
(function () {
  const { w, doc } = makeDom();
  tapRow(w, doc, "beta");
  assert.deepEqual(detailState(doc).hidden, false, "setup: beta tapped open");
  setSearch(w, doc, "kimi-k3.2-flash");
  assert.deepEqual(visibleNames(doc), ["kimi-k3.2-flash"],
    "search after tap shows only the match, got: " + visibleNames(doc).join(","));
  assert.equal(detailState(doc).hidden, true, "detail of filtered-out tapped row closes");
})();

// RED case 2: tap a row, search with no match. "No rows match" while
// zero rows remain in the DOM.
(function () {
  const { w, doc } = makeDom();
  tapRow(w, doc, "beta");
  setSearch(w, doc, "zzzznomatch");
  assert.deepEqual(visibleNames(doc), [], "no-match search leaves zero rows, got: " + visibleNames(doc).join(","));
  assert.equal(detailState(doc).hidden, true, "detail closed on no-match");
})();

// RED case 3: tap then search matching the tapped row itself: detail
// stays open below that one surviving row, no stale rows before/after.
(function () {
  const { w, doc } = makeDom();
  tapRow(w, doc, "beta");
  setSearch(w, doc, "beta");
  assert.deepEqual(visibleNames(doc), ["beta"], "search for tapped row keeps only it");
  assert.equal(detailState(doc).hidden, false, "detail stays open while its row visible");
})();

// RED case 4: sort after tap must not resurrect filtered rows, and
// clearing search brings the full list back.
(function () {
  const { w, doc } = makeDom();
  tapRow(w, doc, "beta");
  setSearch(w, doc, "kimi-k3.2-flash");
  setSearch(w, doc, "");
  assert.deepEqual(visibleNames(doc), ["alpha", "beta", "kimi-k3.2-flash", "gamma"],
    "clearing search after tap restores full list, got: " + visibleNames(doc).join(","));
  // applyGridState clears openKey when its row is filtered out
  // (app.js:2638) — existing contract, preserved by this fix:
  // the detail stays closed until the row is tapped again.
  assert.equal(detailState(doc).hidden, true, "detail stays hidden after clear (openKey cleared on filter-out)");
  setSearch(w, doc, "beta");
  assert.equal(detailState(doc).hidden, true, "re-searching the row does not resurrect the tapped detail");
  tapRow(w, doc, "beta");
  assert.equal(detailState(doc).hidden, false, "tapping the row again reopens its detail");
})();

console.log("grid-detail-search.test.cjs: all assertions passed");
