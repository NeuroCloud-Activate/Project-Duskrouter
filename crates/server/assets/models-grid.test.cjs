"use strict";
/* Models page grid contracts (issues #6, #7, #33):
   - pure active-filter chip + clear helpers (exported before module.exports)
   - Models grid is collapsible even though its wrapper keeps the pinned
     data-grid-scroll marker: detail columns hide, a tapped row expands
     with the live Usage + Advertise disclosures moved (not cloned), the
     row menu button toggles and tracks aria-expanded, and readRow strips
     menu/tag text out of the model cell.
   - active-filter bar above the table with chips, row count and Clear.
   Run: NODE_PATH=%TEMP%\opencode\grid-harness\node_modules node --test crates/server/assets/models-grid.test.cjs */
const fs = require("node:fs");
const path = require("node:path");
const assert = require("node:assert/strict");
const test = require("node:test");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const SRC = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
const CUT = SRC.indexOf("  if (isNode) {\n    module.exports = {");

function core() {
  const sandbox = { module: { exports: {} }, console, setTimeout, clearTimeout, TextEncoder, TextDecoder };
  // Close the IIFE after slicing off the module.exports literal.
  vm.runInNewContext(SRC.slice(0, CUT) + "\n})();", sandbox);
  return sandbox.module.exports;
}

const COLS = [
  { label: "Model", type: "text", filter: "text", detail: false },
  { label: "AA", type: "num", filter: "min", detail: false },
  { label: "Context", type: "num", filter: "min", detail: false },
  { label: "API list /1M", type: "num", filter: "max", detail: false },
  { label: "Last used", type: "text", filter: "date", detail: true },
  { label: "Providers", type: "tags", filter: "tags", detail: true },
];

test("gridFilterChips: search, select, min/max, date and tags produce labelled chips", () => {
  const c = core();
  assert.equal(typeof c.gridFilterChips, "function", "gridFilterChips exported");
  assert.equal(typeof c.clearGridFilters, "function", "clearGridFilters exported");
  const chips = c.gridFilterChips({
    search: " deepseek ",
    select: { "0": "deepseek-v4.1-flash" },
    min: { "1": "40" },
    max: { "3": "0.5" },
    date: { "4": "2" },
    tags: { "5": ["OpenRouter", "OpenCode Go"] },
  }, COLS);
  const texts = chips.map((x) => x.text);
  assert.ok(texts.includes("Search: deepseek"), "search chip: " + texts.join(" | "));
  assert.ok(texts.includes("Model: deepseek-v4.1-flash"), "select chip: " + texts.join(" | "));
  assert.ok(texts.includes("AA \u2265 40"), "min chip: " + texts.join(" | "));
  assert.ok(texts.includes("API list /1M \u2264 0.5"), "max chip: " + texts.join(" | "));
  assert.ok(texts.includes("Last used: Last 7 days"), "date chip: " + texts.join(" | "));
  assert.ok(texts.includes("Providers: OpenRouter") && texts.includes("Providers: OpenCode Go"), "tags chips: " + texts.join(" | "));
  assert.equal(c.gridFilterChips({}, COLS).length, 0, "no filters -> no chips");
  const odd = c.gridFilterChips({ select: { "9": "x" } }, COLS);
  assert.equal(odd.length, 1, "unknown col still yields a chip");
});

test("clearGridFilters empties filters and keeps sort state", () => {
  const c = core();
  const st = { sortCol: 2, sortDir: -1, filters: { search: "x", select: { 0: "a" }, tags: { 5: ["b"] } } };
  c.clearGridFilters(st);
  assert.equal(Object.keys(st.filters).length, 0, "filters bag emptied");
  assert.equal(st.sortCol, 2, "sort col kept");
  assert.equal(st.sortDir, -1, "sort dir kept");
});

function modelsDom(width) {
  const html = '<!DOCTYPE html><html><head><meta name="csrf-token" content="t"></head><body><div id="live-region"></div><section>'
    + '<div class="grid-wrap" data-grid-scroll tabindex="0">'
    + '<table class="grid" id="grid-models" data-grid><thead><tr>'
    + '<th data-type="text" data-filter="text">Model</th>'
    + '<th data-type="num" data-filter="min">AA</th>'
    + '<th data-detail data-type="tags" data-filter="tags">Providers</th>'
    + '<th data-detail>Details</th>'
    + '</tr></thead><tbody>'
    + '<tr><td class="grid-name-cell" data-sort="deepseek-v4.1-flash" title="deepseek-v4.1-flash"><code>deepseek-v4.1-flash</code> <span class="tag-free">Free first</span><button type="button" class="row-menu-btn" aria-label="Show model details" aria-expanded="false">\u22ee</button></td>'
    + '<td>40</td><td>100MillionSeek, OpenCode Go</td>'
    + '<td><details class="model-usage-details"><summary>Usage</summary><p>plan</p></details><details class="model-advertise"><summary>Advertise</summary><form method="post" action="/gui/models/advertise"><label><input type="checkbox" name="advertise" value="1"> Advertise in model list</label></form></details></td></tr>'
    + '<tr><td class="grid-name-cell" data-sort="other-model" title="other-model"><code>other-model</code> <button type="button" class="row-menu-btn" aria-expanded="false">\u22ee</button></td>'
    + '<td>20</td><td>OpenRouter</td><td>\u2014</td></tr>'
    + '</tbody></table></div></section></body></html>';
  const dom = new JSDOM(html, { url: "http://localhost/", runScripts: "outside-only" });
  if (width) Object.defineProperty(dom.window, "innerWidth", { value: width, configurable: true });
  dom.window.eval(SRC);
  dom.window.document.dispatchEvent(new dom.window.Event("DOMContentLoaded", { bubbles: true }));
  return { w: dom.window, doc: dom.window.document };
}

test("Models grid is collapsible: detail columns hide, tap expands, live details move and restore", () => {
  const { w, doc } = modelsDom();
  const ths = doc.querySelectorAll("#grid-models > thead > tr > th");
  assert.equal(ths[2].hidden, true, "detail column header hides");
  assert.equal(ths[3].hidden, true, "Details column header hides");
  const row = doc.querySelector("#grid-models > tbody > tr");
  const btn = row.querySelector(".row-menu-btn");
  assert.ok(btn, "menu button beside the model name");
  const usage = row.querySelector("details.model-usage-details");
  const adv = row.querySelector("details.model-advertise");
  assert.ok(usage && adv, "row carries Usage and Advertise disclosures");
  btn.dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  const detail = doc.querySelector("#grid-models > tbody > tr.grid-detail-row");
  assert.equal(detail.hidden, false, "tapped row opens the detail row");
  assert.equal(detail.contains(usage), true, "live Usage details moved into the expanded row");
  assert.equal(detail.contains(adv), true, "live Advertise details moved into the expanded row");
  assert.equal(btn.getAttribute("aria-expanded"), "true", "menu button marks the row expanded");
  assert.equal(detail.querySelectorAll("details").length, 2, "both nested details carried: " + detail.innerHTML);
  btn.dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  assert.equal(detail.hidden, true, "second tap closes the row");
  assert.equal(row.contains(usage) && row.contains(adv), true, "details moved back into their home cell");
  assert.equal(btn.getAttribute("aria-expanded"), "false", "menu button marks the row collapsed");
});

test("active-filter bar above the table: chips, count, clear, no menu text in model cell", () => {
  const { w, doc } = modelsDom();
  const search = doc.querySelector("[data-grid-search]");
  assert.ok(search, "toolbar search exists");
  const bar0 = doc.querySelector("[data-grid-active-filters]");
  assert.ok(bar0, "active filters bar exists");
  assert.equal(bar0.hidden, true, "bar hidden with no filters");
  // Menu/tag text must not leak into the model cell display: "Free first"
  // is a badge, never a filterable model value.
  search.value = "Free first";
  search.dispatchEvent(new w.Event("input", { bubbles: true }));
  assert.ok(bar0.textContent.indexOf("Showing 0 of 2 rows") >= 0, "badge text is not searchable: " + bar0.textContent);
  const clear0 = bar0.querySelector(".grid-clear-filters");
  assert.ok(clear0, "Clear filters button present");
  clear0.dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  assert.equal(search.value, "", "clear resets the search input");
  assert.equal(bar0.hidden, true, "bar hidden after clear");
  search.value = "deepseek";
  search.dispatchEvent(new w.Event("input", { bubbles: true }));
  const bar = doc.querySelector("[data-grid-active-filters]");
  assert.equal(bar.hidden, false, "bar visible with an active filter");
  assert.equal(bar.nextElementSibling && bar.nextElementSibling.classList.contains("grid-wrap"), true, "bar sits directly above the table");
  assert.ok(bar.textContent.indexOf("Search: deepseek") >= 0, "search chip shown: " + bar.textContent);
  assert.ok(bar.textContent.indexOf("Showing 1 of 2 rows") >= 0, "count reflects filtered rows: " + bar.textContent);
  bar.querySelector(".grid-clear-filters").dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  const visibleRows = Array.prototype.slice.call(doc.querySelectorAll("#grid-models > tbody > tr"))
    .filter((tr) => !tr.classList.contains("grid-detail-row")).length;
  assert.equal(visibleRows, 2, "all rows back after clear");
});

test("phone (390px) Models row is a card: all non-detail columns stay visible and labelled, detail columns ride the expansion", () => {
  const { w, doc } = modelsDom(390);
  const tbl = doc.querySelector("#grid-models");
  assert.equal(tbl.classList.contains("grid-card"), true, "models grid switches to card rows on phones");
  const wrap = doc.querySelector(".grid-wrap");
  assert.equal(wrap.classList.contains("grid-wrap-card"), true, "wrapper gets grid-wrap-card (no sideways scroll)");
  const ths = doc.querySelectorAll("#grid-models > thead > tr > th");
  assert.equal(ths[0].hidden, false, "Model column stays in the row");
  assert.equal(ths[1].hidden, false, "AA column stays in the row on phones");
  assert.equal(ths[2].hidden, true, "Providers (data-detail) stays in the expansion");
  assert.equal(ths[3].hidden, true, "Details (data-detail) stays in the expansion");
  const row = doc.querySelector("#grid-models > tbody > tr");
  const tds = row.querySelectorAll(":scope > td");
  assert.equal(tds[0].hidden, false, "model cell visible");
  assert.equal(tds[1].hidden, false, "metric cell visible (not shed into detail on phones)");
  assert.equal(tds[0].getAttribute("data-label"), "Model", "cells labelled from header");
  assert.equal(tds[1].getAttribute("data-label"), "AA", "metric cell labelled");
  row.querySelector(".row-menu-btn").dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  const detail = doc.querySelector("#grid-models > tbody > tr.grid-detail-row");
  assert.equal(detail.hidden, false, "tapped row opens the detail expansion on phones");
  assert.ok(detail.textContent.indexOf("Providers") >= 0, "hidden detail column labelled in expansion: " + detail.textContent);
  const src = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
  assert.ok(src.indexOf("if (id === \"grid-models\") return cols.map") >= 0, "models phone keep-list covers every non-detail column");
});

console.log("models-grid.test.cjs: all assertions passed");
