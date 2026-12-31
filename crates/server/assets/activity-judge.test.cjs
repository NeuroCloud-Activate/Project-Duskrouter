"use strict";
/* Activity Judge column: the closed row shows only the short judge
   summary; the tapped detail row shows the full judge note carried in
   the cell's data-detail-text (rather than the clipped/ellipsized
   cell text). Scratch jsdom harness (jsdom is NOT a project dependency):
     NODE_PATH=%TEMP%\opencode\grid-harness\node_modules node crates/server/assets/activity-judge.test.cjs
*/
const fs = require("node:fs");
const path = require("node:path");
const assert = require("node:assert/strict");
const { JSDOM } = require("jsdom");

const src = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
const FULL = "Judge SIMPLE 70/20/7/3 · perplexity/pplx-decider-latest (fallback) · 461 ms"
  + " · perplexity/pplx-decider-v1.3:free failed (http 429)"
  + " · torchcast-decision-4b-v1.3 failed (transport error)";
const SHORT = "perplexity/pplx-decider-latest (fallback) · 461 ms";
const FULL2 = "Judge SIMPLE · torchcast-decision-4b-v1.3 · 120 ms";
const SHORT2 = "torchcast-decision-4b-v1.3 · 120 ms";
const esc = (s) => s.replace(/&/g, "&amp;").replace(/"/g, "&quot;");

function makeDom() {
  const html = '<!DOCTYPE html><html><head><meta name="csrf-token" content="t"></head><body>'
    + '<div id="live-region"></div><section><div class="grid-wrap">'
    + '<table class="grid" id="activity-grid" data-grid><thead><tr>'
    + '<th data-type="text">Time</th><th data-detail data-type="text">Judge</th>'
    + "</tr></thead><tbody>"
    + '<tr class="act-row"><td>10:00 AM</td>'
    + '<td data-detail-text="' + esc(FULL) + '" title="' + esc(FULL) + '">' + SHORT + "</td></tr>"
    + '<tr class="act-row"><td>10:05 AM</td>'
    + '<td data-detail-text="' + esc(FULL2) + '" title="' + esc(FULL2) + '">' + SHORT2 + "</td></tr>"
    + "</tbody></table></div></section></body></html>";
  const dom = new JSDOM(html, { url: "http://localhost/", runScripts: "outside-only" });
  dom.window.eval(src);
  dom.window.document.dispatchEvent(new dom.window.Event("DOMContentLoaded", { bubbles: true }));
  return { w: dom.window, doc: dom.window.document };
}

(function () {
  const { w, doc } = makeDom();
  const row = doc.querySelector("section table tbody tr:not(.grid-detail-row)");
  assert.ok(row, "row exists");
  const judgeCell = row.querySelectorAll("td")[1];
  assert.equal(judgeCell.textContent.trim(), SHORT, "closed row Judge cell is the short summary");

  row.querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  const detail = doc.querySelector("section table tbody tr.grid-detail-row");
  assert.ok(detail, "detail row exists");
  assert.equal(detail.hidden, false, "detail row opened on tap");
  const lines = Array.prototype.slice.call(detail.querySelectorAll(".grid-detail-line"));
  const judgeLine = lines.find((l) => l.querySelector(".grid-detail-label")
    && l.querySelector(".grid-detail-label").textContent === "Judge: ");
  assert.ok(judgeLine, "detail has a Judge: line, got: " + lines.map((l) => l.textContent).join(" | "));
  const value = judgeLine.textContent.slice("Judge: ".length);
  assert.equal(value, FULL, "detail Judge value is the full data-detail-text, untruncated");
  assert.ok(value.endsWith("(transport error)"), "full chain ending kept");
})();

function setSearch(w, doc, value) {
  const el = doc.querySelector("[data-grid-search]");
  assert.ok(el, "search input exists");
  el.value = value;
  el.dispatchEvent(new w.Event("input", { bubbles: true }));
}
function visibleJudges(doc) {
  return Array.prototype.slice.call(doc.querySelectorAll("section table tbody tr"))
    .filter((tr) => !tr.classList.contains("grid-detail-row") && !tr.hidden)
    .map((tr) => tr.querySelectorAll("td")[1].textContent.trim());
}

// Search must match the full judge note (data-detail-text), not only the
// short cell summary.
(function () {
  const { w, doc } = makeDom();
  setSearch(w, doc, "429");
  assert.deepEqual(visibleJudges(doc), [SHORT],
    "search for 429 matches the full detail text, got: " + visibleJudges(doc).join(" | "));
  setSearch(w, doc, "transport error");
  assert.deepEqual(visibleJudges(doc), [SHORT],
    "search for transport error matches the full detail text, got: " + visibleJudges(doc).join(" | "));
  setSearch(w, doc, "pplx-decider-latest");
  assert.deepEqual(visibleJudges(doc), [SHORT],
    "search for the short summary still matches, got: " + visibleJudges(doc).join(" | "));
  setSearch(w, doc, "torchcast-decision-4b-v1.3 · 120");
  assert.deepEqual(visibleJudges(doc), [SHORT2],
    "search for the second row keeps only it, got: " + visibleJudges(doc).join(" | "));
  setSearch(w, doc, "");
  assert.deepEqual(visibleJudges(doc), [SHORT, SHORT2], "clearing search restores both rows");
})();

console.log("activity-judge.test.cjs: all assertions passed");
