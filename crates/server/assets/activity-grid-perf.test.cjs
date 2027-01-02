"use strict";
/* Activity grid perf/layout: one delegated tbody listener pair (no
   per-row listeners over ~11k rows), a colgroup with a width for every
   column (Time ~7.5rem via the % share of the min-width table), ONE
   fixed layout scoped to #grid-activity, lazy filter options on
   scroll grids, and a short-circuited hidePhoneExtraCols. Group rows
   carry a lazy data-group-href; member detail is fetched once per
   group, cached, and shown in a single shared tr.act-detail row.
   Scratch jsdom harness (jsdom is NOT a project dependency):
     NODE_PATH=%TEMP%\opencode\grid-harness\node_modules node crates/server/assets/activity-grid-perf.test.cjs
*/
const fs = require("node:fs");
const path = require("node:path");
const assert = require("node:assert/strict");
const { JSDOM } = require("jsdom");

const src = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
const css = fs.readFileSync(path.join(__dirname, "app.css"), "utf8")
  + "\n" + fs.readFileSync(path.join(__dirname, "enhance.css"), "utf8");

const HEADS = [
  ["Time", 'data-type="num"'],
  ["Caller", 'data-type="text" data-filter="select"'],
  ["Model", 'data-type="text" data-filter="text"'],
  ["Level", 'data-type="text" data-filter="select"'],
  ["Result", 'data-type="text" data-filter="select"'],
  ["Provider", 'data-type="text" data-filter="select"'],
  ["Tokens", 'data-type="num" data-filter="min"'],
  ["API list", 'data-type="num" data-filter="max"'],
  ["Actual cost", 'data-type="num" data-filter="max"'],
  ["Saved", 'data-type="num" data-filter="max"'],
  ["Routing", 'data-type="text" data-filter="text"'],
  ["Overhead", 'data-type="num"'],
  ["What was tried", 'data-detail data-type="text" data-filter="text"'],
  ["Time to first reply", 'data-detail data-type="text" data-filter="text"'],
  ["Router", 'data-detail data-type="text" data-filter="select"'],
  ["Tokens in/out", 'data-detail data-type="text" data-filter="text"']
];
const ROWS = [
  ["10:00 AM", "opencode", "org/model-a", "SIMPLE", "ok", "local", "12", "$1", "$1", "$0", "rule a", "1ms", "tried a", "10ms", "auto", "5/7"],
  ["10:05 AM", "opencode", "org/model-b", "COMPLEX", "ok", "local", "34", "$2", "$2", "$0", "rule b", "2ms", "tried b", "20ms", "auto", "9/25"],
  ["10:10 AM", "agent", "org/model-c", "SIMPLE", "error", "zen", "56", "$3", "$3", "$0", "rule c", "3ms", "tried c", "30ms", "deep", "1/2"]
];

function flush() {
  return new Promise((r) => setTimeout(r, 10));
}

function makeDom(opts) {
  const failFirst = !!(opts && opts.failFirst);
  const heads = HEADS.map(([h, a]) => `<th ${a}>${h}</th>`).join("");
  const body = ROWS.map((r, i) =>
    '<tr class="act-row" tabindex="0" role="button" aria-expanded="false"'
    + ' data-group-href="/gui/activity/group?b=1700000000000&amp;i=' + i + '">'
    + r.map((c, j) => (j === 2 ? `<td><code>${c}</code><button type="button">nested</button></td>` : `<td>${c}</td>`)).join("")
    + '</tr>'
  ).join("");
  const html = '<!DOCTYPE html><html><head><meta name="csrf-token" content="t"></head><body>'
    + '<div id="live-region"></div><section><div class="card">'
    + '<div class="grid-wrap" data-grid-scroll tabindex="0">'
    + '<table class="grid" id="grid-activity" data-grid><thead><tr>' + heads + "</tr></thead>"
    + "<tbody>" + body + "</tbody></table></div></div></section></body></html>";
  const dom = new JSDOM(html, { url: "http://localhost/", runScripts: "outside-only" });
  const w = dom.window;
  if (opts && opts.width) Object.defineProperty(w, "innerWidth", { value: opts.width, configurable: true });
  // Count listeners attached directly to tr.act-row elements.
  const perRow = { click: 0, keydown: 0 };
  const orig = w.EventTarget.prototype.addEventListener;
  w.EventTarget.prototype.addEventListener = function (type, fn, o) {
    if (this && this.tagName === "TR" && this.classList && this.classList.contains("act-row")
      && (type === "click" || type === "keydown")) perRow[type] += 1;
    return orig.call(this, type, fn, o);
  };
  const fetchCalls = [];
  const fetchOpts = [];
  const fetchResolvers = [];
  const deferred = !!(opts && opts.deferred);
  w.fetch = function (url, fopts) {
    fetchCalls.push(url);
    fetchOpts.push(fopts || {});
    if (deferred) {
      return new Promise((resolve) => {
        fetchResolvers.push({
          url,
          resolve: (html) => resolve({ ok: true, text: () => Promise.resolve(html) })
        });
      });
    }
    if (failFirst && fetchCalls.length === 1) {
      return Promise.resolve({ ok: false, text: () => Promise.resolve("nope") });
    }
    return Promise.resolve({
      ok: true,
      text: () => Promise.resolve('<div class="act-member"><span>member detail</span></div>')
    });
  };
  w.eval(src);
  w.document.dispatchEvent(new w.Event("DOMContentLoaded", { bubbles: true }));
  w.EventTarget.prototype.addEventListener = orig;
  return { w, doc: w.document, perRow, fetchCalls, fetchOpts, fetchResolvers };
}

const mainRun = (async function () {
  const { w, doc, perRow: counts, fetchCalls, fetchOpts } = makeDom();
  const tbody = doc.querySelector("#grid-activity > tbody");
  assert.ok(tbody, "activity tbody exists");
  // 1. Delegated wiring: guard on tbody, zero per-row listeners.
  assert.equal(tbody.getAttribute("data-act-wired"), "1", "tbody carries the act-wired guard");
  assert.deepEqual(counts, { click: 0, keydown: 0 },
    "no per-row click/keydown listeners, got " + JSON.stringify(counts));
  const rows = Array.prototype.slice.call(doc.querySelectorAll("tr.act-row"));
  assert.ok(rows.every((r) => r.getAttribute("data-act-wired") !== "1"), "rows are not individually stamped wired");

  // No server-rendered detail rows before any click; detail is lazy.
  assert.equal(doc.querySelectorAll("tr.act-detail").length, 0, "no detail rows before click");
  assert.equal(fetchCalls.length, 0, "no fetch before click");

  // Click opens the tapped row, fetches its exact href, shows members.
  rows[1].querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  const detailOf = (row) => row.nextElementSibling;
  assert.equal(fetchCalls.length, 1, "one fetch on first open");
  assert.equal(fetchCalls[0], rows[1].getAttribute("data-group-href"), "fetches the tapped row href");
  assert.equal(fetchOpts[0].redirect, "manual", "fetch uses redirect: manual (session-expired 303 not followed)");
  assert.equal(fetchOpts[0].credentials, "same-origin", "fetch uses credentials: same-origin");
  const detail1 = detailOf(rows[1]);
  assert.ok(detail1 && detail1.classList.contains("act-detail"), "shared detail row follows tapped row");
  assert.equal(detail1.hidden, false, "delegated click opens the tapped row detail");
  assert.equal(rows[1].getAttribute("aria-expanded"), "true", "aria-expanded follows toggle");
  assert.ok(detail1.textContent.indexOf("member detail") >= 0, "member detail rendered");
  // Detail colspan computed from the header count, prose wraps.
  const detailTd = detail1.querySelector(":scope > td");
  assert.equal(detailTd.getAttribute("colspan"), "16", "detail colspan == 16 headers");
  assert.equal(detailTd.style.whiteSpace, "normal", "detail cell wraps");

  // Nested button keeps its click and does not toggle or refetch.
  const nestedBtn = rows[1].querySelector("button");
  nestedBtn.dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(detailOf(rows[1]).hidden, false, "nested button click does not toggle");
  assert.equal(fetchCalls.length, 1, "nested button click does not fetch");

  // Enter on another row opens it, closes the first, one visible detail.
  rows[0].dispatchEvent(new w.KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  await flush();
  assert.equal(fetchCalls.length, 2, "second row fetches its own href");
  assert.equal(fetchCalls[1], rows[0].getAttribute("data-group-href"), "second fetch is row 0 href");
  assert.equal(detailOf(rows[0]).hidden, false, "Enter on row opens detail");
  assert.equal(rows[0].getAttribute("aria-expanded"), "true", "row 0 expanded");
  assert.equal(rows[1].getAttribute("aria-expanded"), "false", "opening row 0 closes row 1");
  assert.equal(doc.querySelectorAll("tbody > tr.act-detail:not([hidden])").length, 1,
    "at most one visible detail row");

  // Enter from a nested cell does not toggle.
  rows[0].querySelectorAll("td")[0].dispatchEvent(new w.KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  await flush();
  assert.equal(rows[0].getAttribute("aria-expanded"), "true", "Enter from nested cell does not toggle");
  assert.equal(fetchCalls.length, 2, "nested Enter does not fetch");

  // Collapse then re-expand the same row: cached HTML, no second fetch.
  rows[0].querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(rows[0].getAttribute("aria-expanded"), "false", "second click collapses row 0");
  assert.equal(doc.querySelectorAll("tbody > tr.act-detail:not([hidden])").length, 0, "no visible detail after collapse");
  rows[0].querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(rows[0].getAttribute("aria-expanded"), "true", "re-expand opens row 0 again");
  assert.equal(fetchCalls.length, 2, "cached detail reused without refetch");
  assert.ok(detailOf(rows[0]).textContent.indexOf("member detail") >= 0, "cached member detail rendered");

  // A grid render (search) resets the open group; rows still work after.
  const search = doc.querySelector("[data-grid-search]");
  assert.ok(search, "grid search input exists");
  search.value = "model-a";
  search.dispatchEvent(new w.Event("input", { bubbles: true }));
  await flush();
  assert.equal(rows[0].getAttribute("aria-expanded"), "false", "render resets open group aria");
  assert.ok(!rows[0].classList.contains("act-row-open"), "render clears act-row-open");
  assert.equal(doc.querySelectorAll("tbody > tr.act-detail:not([hidden])").length, 0,
    "no phantom detail row after render");
  search.value = "";
  search.dispatchEvent(new w.Event("input", { bubbles: true }));
  await flush();
  rows[0].querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(rows[0].getAttribute("aria-expanded"), "true", "row still opens after render reset");
  assert.equal(fetchCalls.length, 2, "post-render open still uses cache");

  // Space toggles the focused row; repeat keydown is ignored; a click
  // inside the open detail cell does not toggle.
  rows[0].dispatchEvent(new w.KeyboardEvent("keydown", { key: " ", bubbles: true }));
  await flush();
  assert.equal(rows[0].getAttribute("aria-expanded"), "false", "Space collapses the open row");
  rows[0].dispatchEvent(new w.KeyboardEvent("keydown", { key: " ", bubbles: true }));
  await flush();
  assert.equal(rows[0].getAttribute("aria-expanded"), "true", "Space re-opens the row (cached)");
  assert.equal(fetchCalls.length, 2, "Space reopen uses cache, no fetch");
  const evRepeat = new w.KeyboardEvent("keydown", { key: "Enter", bubbles: true, repeat: true });
  try { Object.defineProperty(evRepeat, "repeat", { value: true }); } catch (e) { /* init dict carries it */ }
  rows[0].dispatchEvent(evRepeat);
  await flush();
  assert.equal(rows[0].getAttribute("aria-expanded"), "true", "repeat keydown ignored");
  const openDetailTd = detailOf(rows[0]).querySelector(":scope > td");
  openDetailTd.dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(rows[0].getAttribute("aria-expanded"), "true", "click inside detail cell does not toggle");
  assert.equal(fetchCalls.length, 2, "detail-cell click does not fetch");

  // Negative href: a non-group href must not fetch.
  rows[2].setAttribute("data-group-href", "/evil/group?x=1");
  rows[2].querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(fetchCalls.length, 2, "evil href does not fetch");
  rows[2].setAttribute("data-group-href", "/gui/activity/groupXYZ?b=1");
  rows[2].querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(fetchCalls.length, 2, "groupXYZ href (no ? boundary) does not fetch");

  // Filtered-out open row: searching away the open row clears its state.
  search.value = "model-b";
  search.dispatchEvent(new w.Event("input", { bubbles: true }));
  await flush();
  assert.equal(rows[0].getAttribute("aria-expanded"), "false", "filtered-out open row loses aria-expanded");
  assert.ok(!rows[0].classList.contains("act-row-open"), "filtered-out open row loses act-row-open");
  search.value = "";
  search.dispatchEvent(new w.Event("input", { bubbles: true }));
  await flush();
  rows[0].querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(rows[0].getAttribute("aria-expanded"), "true", "row works after filtered-out reset");
  assert.equal(fetchCalls.length, 2, "post-filter open still uses cache");

  // 2. Colgroup: a width for every column, Time pinned via grid-col-time.
  const cols = doc.querySelectorAll("#grid-activity > colgroup col");
  assert.equal(cols.length, 16, "colgroup has 16 cols, got " + cols.length);
  cols.forEach((c, i) => assert.ok(c.style.width, "col " + i + " has a width"));
  assert.ok(cols[0].classList.contains("grid-col-time"), "Time col carries grid-col-time");
  assert.equal(cols[0].style.width, "5.6%", "Time col width share is 5.6%");

  // 3. Lazy filter options on scroll grids: empty until Filters opens.
  const levelSel = doc.querySelector('[data-grid-filter="select"][data-grid-col="3"]');
  assert.ok(levelSel, "Level filter select exists");
  assert.equal(levelSel.options.length, 0, "filter options not built before Filters opens");
  const fbtn = doc.querySelector(".grid-filters-btn");
  assert.ok(fbtn, "Filters button exists");
  fbtn.dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  const vals = Array.prototype.slice.call(levelSel.options).map((o) => o.value);
  assert.ok(vals.indexOf("SIMPLE") >= 0 && vals.indexOf("COMPLEX") >= 0,
    "opening Filters populates distinct Level values, got " + vals.join(","));
})();

// Deferred race (F1): reopening a row whose fetch is pending shows
// "Loading requests…" — never the previous row's members.
// Phone card mode (390px): Activity switches to a stacked card row that
// keeps Time/Model/Result/Tokens/API list/Actual cost and sheds the rest
// into the lazy detail; the wrapper never scrolls sideways.
const phoneRun = (async function () {
  const { w, doc } = makeDom({ width: 390 });
  const tbl = doc.querySelector("#grid-activity");
  assert.ok(tbl.classList.contains("grid-card"), "390px: activity grid switches to card rows");
  const wrap = doc.querySelector(".grid-wrap");
  assert.ok(wrap.classList.contains("grid-wrap-card"), "390px: wrapper gets grid-wrap-card");
  const ths = Array.prototype.slice.call(doc.querySelectorAll("#grid-activity > thead > tr > th"));
  const visible = ths.map((th, i) => (th.hidden ? -1 : i)).filter((i) => i >= 0);
  assert.deepEqual(visible, [0, 2, 4, 6, 7, 8],
    "phone keeps Time/Model/Result/Tokens/API list/Actual cost, got " + visible.join(","));
  const row = doc.querySelector("tr.act-row");
  const tds = row.querySelectorAll(":scope > td");
  assert.equal(tds[6].getAttribute("data-label"), "Tokens", "row cells carry header labels");
  assert.equal(tds[1].hidden, true, "Caller column rides the detail on phones");
  tds[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  const detail = row.nextElementSibling;
  assert.ok(detail && detail.classList.contains("act-detail"), "group detail opens on phones");
  assert.equal(detail.querySelector(":scope > td").getAttribute("colspan"), "6",
    "phone detail colspan matches visible columns");
  assert.ok(/table#grid-activity\.grid-card \{ display: block !important;/.test(css),
    "activity card CSS present");
  assert.ok(/\.grid-wrap\[data-grid-scroll\]\.grid-wrap-card \{ overflow-x: hidden !important;/.test(css),
    "card wrapper never scrolls sideways");
})();

const deferredRun = (async function () {
  const { w, doc, fetchCalls, fetchResolvers } = makeDom({ deferred: true });
  const rows = Array.prototype.slice.call(doc.querySelectorAll("tr.act-row"));
  rows[0].querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(fetchCalls.length, 1, "deferred: row A fetch pending");
  rows[1].querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(fetchCalls.length, 2, "deferred: row B fetch started");
  fetchResolvers[1].resolve('<div class="act-member"><span>B-MEMBERS</span></div>');
  await flush();
  assert.ok(rows[1].nextElementSibling.textContent.indexOf("B-MEMBERS") >= 0, "B members render under B");
  // Click A again while its fetch is still pending.
  rows[0].querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  const detailTdA = rows[0].nextElementSibling.querySelector(":scope > td");
  assert.equal(detailTdA.textContent, "Loading requests\u2026", "reopen while loading shows Loading text");
  assert.ok(detailTdA.textContent.indexOf("B-MEMBERS") < 0, "A does not show B's members while pending");
  assert.equal(fetchCalls.length, 2, "reopen while loading does not refetch");
  fetchResolvers[0].resolve('<div class="act-member"><span>A-MEMBERS</span></div>');
  await flush();
  assert.ok(rows[0].nextElementSibling.textContent.indexOf("A-MEMBERS") >= 0, "A members render after resolve");
})();

// Failure: row stays open showing the error, no cache poisoned, next
// tap on the same row retries instead of closing.
const failRun = (async function () {
  const { w, doc, fetchCalls } = makeDom({ failFirst: true });
  const row = doc.querySelectorAll("tr.act-row")[0];
  row.querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(fetchCalls.length, 1, "failing open fetches once");
  assert.equal(row.getAttribute("aria-expanded"), "true", "failed load keeps row open");
  assert.equal(typeof row.__actDetailHtml, "undefined", "failure does not poison cache");
  assert.equal(row.__actError, true, "failure marks __actError");
  const errDetail = row.nextElementSibling;
  assert.ok(errDetail && errDetail.classList.contains("act-detail") && errDetail.hidden === false,
    "error detail row stays visible");
  assert.ok(errDetail.textContent.indexOf("Could not load details") >= 0, "error text visible");
  row.querySelectorAll("td")[0].dispatchEvent(new w.MouseEvent("click", { bubbles: true }));
  await flush();
  assert.equal(fetchCalls.length, 2, "tap on error row retries the fetch");
  assert.equal(row.getAttribute("aria-expanded"), "true", "retry keeps/opens the row");
  assert.ok(row.nextElementSibling.textContent.indexOf("member detail") >= 0, "retry renders member detail");
})();

mainRun.then(() => phoneRun).then(() => deferredRun).then(() => failRun).then(() => {
  assert.ok(/max-width:\s*min\(42rem,\s*92vw\)/.test(css), "detail inner blocks capped at min(42rem, 92vw)");
  console.log("activity-grid-perf.test.cjs: all assertions passed");
}).catch((e) => { console.error(e); process.exit(1); });

// 4. CSS: one fixed layout scoped to #grid-activity + structural fixes.
assert.ok(/#grid-activity\s*\{[^}]*table-layout:\s*fixed/.test(css), "#grid-activity fixed layout in CSS");
assert.ok(/\.grid-col-time\s*\{[^}]*width:/.test(css), ".grid-col-time width rule exists");
assert.ok(/tr\.act-detail\s*>\s*td:first-child\s*\{[^}]*position:\s*static/.test(css),
  "act-detail first cell excluded from sticky first-col");
assert.ok(/\.act-row:not\(tr\)/.test(css), "legacy .act-row card rule scoped away from <tr>");
// (max-width cap assertion runs in the promise chain below so async
// failures are not masked by this synchronous throw.)

// 5. hidePhoneExtraCols short-circuits for scroll grids (no O(rows*cols) no-op loop),
// with Activity exempt (it sheds columns into its phone card / detail).
(function () {
  const at = src.indexOf("function hidePhoneExtraCols()");
  assert.ok(at >= 0, "hidePhoneExtraCols exists");
  const slice = src.slice(at, at + 260);
  assert.ok(/if\s*\(isScrollGrid && !activityGrid\)\s*return;/.test(slice),
    "hidePhoneExtraCols skips scroll grids except Activity, got: " + slice.split("\n").slice(0, 4).join(" | "));
})();
