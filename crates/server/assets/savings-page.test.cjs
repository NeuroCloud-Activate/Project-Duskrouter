"use strict";
/* L-usage-savings (#16, #15): Savings page markup contract.
   - #16: #savings-live-section is a real <section> tag (never a stray
     `id="savings-live-section">` text node inside #savings-live), and a
     partial sliced at the <section> tag swaps cleanly into #savings-live
     (hx-target/hx-swap contract kept for app.js).
   - #15: By provider table shows At API list prices, Really paid and
     Saved side by side, with captions saying saved = API list - paid and
     that pay-per-use and credits are counted.
   Run: NODE_PATH=<grid-harness>/node_modules node --test crates/server/assets/savings-page.test.cjs */
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const assert = require("node:assert/strict");
const { JSDOM } = require("jsdom");

const TPL = fs.readFileSync(path.join(__dirname, "..", "templates", "savings.html"), "utf8");

// Render Tera tags away so jsdom sees the HTML shape a browser gets.
function rendered() {
  return TPL
    .replace(/\{#[\s\S]*?#\}/g, "")
    .replace(/\{%[\s\S]*?%\}/g, "")
    .replace(/\{\{[\s\S]*?\}\}/g, "X");
}

test("#16 savings-live holds a real section, not stray id text", () => {
  const html = rendered();
  const dom = new JSDOM("<!DOCTYPE html><body>" + html + "</body>");
  const doc = dom.window.document;
  const live = doc.querySelector("#savings-live");
  assert.ok(live, "#savings-live target exists");
  assert.equal(live.getAttribute("hx-get"), "/gui/savings/partial?range=X", "htmx partial URL kept");
  assert.equal(live.getAttribute("hx-target"), "#savings-live", "htmx target contract kept (app.js swaps innerHTML)");
  assert.equal(live.getAttribute("hx-swap"), "innerHTML", "htmx swap mode kept");
  assert.equal(live.getAttribute("hx-trigger"), "every 60s", "60s partial poll kept");
  const first = live.firstElementChild;
  assert.ok(first, "#savings-live has content");
  assert.equal(first.tagName, "SECTION");
  assert.equal(first.id, "savings-live-section", "first element is the live section itself");
  // The reported stray text is `id="savings-live-section">` visible in the body.
  assert.ok(!live.textContent.includes('id="savings-live-section"'), "no stray id attribute text in #savings-live");
  assert.ok(!doc.body.textContent.includes('id="savings-live-section"'), "no stray id text anywhere on the page");
  for (const n of live.childNodes) {
    if (n.nodeType === 3) assert.equal(n.textContent.trim(), "", "only whitespace text before #savings-live-section");
    if (n.nodeType === 1) break;
  }
});

test("#16 partial slice starts at the <section> tag and swaps cleanly", () => {
  const html = rendered();
  const endTag = '<div id="savings-live-end"></div>';
  const idPos = html.indexOf('id="savings-live-section"');
  const tagStart = html.lastIndexOf("<section", idPos);
  assert.ok(idPos > 0 && tagStart >= 0, "savings-live-section section present");
  const end = html.indexOf(endTag) + endTag.length;
  // The old buggy cut (at the id) reproduces the stray text report.
  const buggy = html.slice(idPos, end);
  assert.ok(buggy.startsWith('id="savings-live-section">'), "old cut would leak stray text");
  // The fixed cut at the <section tag start.
  const partial = html.slice(tagStart, end);
  assert.ok(partial.startsWith('<section class="card savings-page" id="savings-live-section">'), "partial starts at the opening section tag");
  const dom = new JSDOM('<!DOCTYPE html><body><div id="savings-live"></div></body>');
  const live = dom.window.document.querySelector("#savings-live");
  live.innerHTML = partial;
  assert.equal(live.firstElementChild.tagName, "SECTION", "swapped partial starts with a section element");
  assert.equal(live.firstElementChild.id, "savings-live-section");
  assert.ok(!live.textContent.includes('id="savings-live-section"'), "swapped partial has no stray id text");
  assert.ok(dom.window.document.querySelector("#savings-live-end"), "live-end marker survives");
  assert.ok(dom.window.document.querySelector("#savings-by-provider"), "by-provider section survives");
  assert.ok(dom.window.document.querySelector("#savings-headline"), "headline section survives");
});

test("#15 By provider table shows API list prices, really paid and saved with honest captions", () => {
  const html = rendered();
  const dom = new JSDOM("<!DOCTYPE html><body>" + html + "</body>");
  const doc = dom.window.document;
  const table = doc.querySelector("#grid-savings-providers");
  assert.ok(table, "providers grid present");
  const headers = Array.from(table.querySelectorAll("thead th")).map((th) => th.textContent.trim());
  for (const h of ["At API list prices", "Really paid", "Saved"]) {
    assert.ok(headers.includes(h), `providers table header ${h}: ${headers.join(", ")}`);
  }
  const legend = table.closest("section").querySelector(".savings-legend").textContent;
  assert.ok(/Saved = API list prices minus really paid/.test(legend), "legend states saved = API list minus really paid");
  assert.ok(/trailing \+/.test(legend), "legend explains the + partial marker");
  const text = doc.body.textContent;
  assert.ok(text.includes("Billed pay-per-use included"), "headline note counts pay-per-use");
  assert.ok(text.includes("credits"), "headline note mentions credits");
  assert.ok(!html.toLowerCase().includes("shop price"), "no shop wording");
});
