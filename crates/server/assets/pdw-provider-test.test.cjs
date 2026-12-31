"use strict";
/* #17: provider Test button updates status inline via fetch JSON — no page
   reload, no scroll jump, no other card opening. Run:
   node --test crates/server/assets/pdw-provider-test.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require("jsdom");
const SRC = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");

function cardHtml(id, open) {
  return (
    '<details class="row-card provider-card provider-details" id="provider-' + id + '" data-conn="' + id + '"' + (open ? " open" : "") + ">" +
    '<summary class="row-summary provider-summary"><span class="row-title">' + id + "</span><span class=\"row-status\">Test to check</span></summary>" +
    '<div class="provider-body">' +
    '<form method="post" action="/gui/providers/test" class="inline-form test-form">' +
    '<input type="hidden" name="_csrf" value="tok123">' +
    '<input type="hidden" name="id" value="' + id + '">' +
    '<button type="submit" name="op" value="test">Test</button></form>' +
    '<span class="test-result" data-test-result role="status" hidden></span>' +
    "</div></details>"
  );
}

function makePage(html, fetchImpl) {
  const dom = new JSDOM(
    '<!DOCTYPE html><html><head><meta name="csrf-token" content="tok123"></head><body><div id="live-region"></div>' + html + "</body></html>",
    { url: "http://127.0.0.1/gui/providers", runScripts: "outside-only" }
  );
  const w = dom.window;
  w.fetch = fetchImpl;
  let scrolls = 0;
  let opens = 0;
  w.scrollTo = function () { scrolls++; };
  w.open = function () { opens++; return null; };
  w.eval(SRC);
  w.document.dispatchEvent(new w.Event("DOMContentLoaded", { bubbles: true }));
  return { w: w, doc: w.document, counts: function () { return { scrolls: scrolls, opens: opens }; } };
}

function submit(w, form) {
  const ev = new w.Event("submit", { bubbles: true, cancelable: true });
  form.dispatchEvent(ev);
  return ev;
}

(async () => {
  // 1. Submit intercepted: one JSON POST, inline result + status updated,
  //    other card (Claude) open state untouched, no scroll/open.
  {
    const calls = [];
    const claude = '<details class="row-card provider-card provider-details" id="provider-claude" data-conn="claude" open>' +
      '<summary class="row-summary provider-summary"><span class="row-title">Claude</span><span class="row-status">Ready</span></summary>' +
      '<div class="provider-body"></div></details>';
    const { w, doc, counts } = makePage(cardHtml("local", false) + claude, async function (url, opts) {
      calls.push({ url: url, opts: opts });
      return { ok: true, status: 200, json: async function () {
        return { id: "local", ok: true, result: "local /models replied in 12 ms", ready_label: "Ready", summary_usage_label: "5h 80% left" };
      } };
    });
    const form = doc.querySelector("#provider-local form.test-form");
    const ev = submit(w, form);
    assert.equal(ev.defaultPrevented, true, "provider test submit is intercepted (no reload)");
    await new Promise(function (r) { setTimeout(r, 30); });
    assert.equal(calls.length, 1, "exactly one POST");
    assert.equal(calls[0].url, "/gui/providers/test");
    assert.equal(calls[0].opts.method, "POST");
    const headers = calls[0].opts.headers || {};
    assert.match(String(headers["Accept"] || headers["accept"] || ""), /application\/json/, "asks for JSON response");
    assert.equal(headers["X-CSRF-Token"], "tok123", "sends CSRF token header");
    assert.ok(String(calls[0].opts.body).indexOf("id=local") >= 0, "posts the provider id");
    const out = doc.querySelector("#provider-local [data-test-result]");
    assert.equal(out.hidden, false, "inline result shown");
    assert.equal(out.textContent, "local /models replied in 12 ms");
    assert.equal(out.className, "test-ok");
    assert.equal(out.getAttribute("role"), "status");
    assert.equal(doc.querySelector("#provider-local .row-status").textContent, "Ready · 5h 80% left", "row status refreshed in place");
    assert.equal(doc.getElementById("provider-claude").open, true, "other (Claude) card open state unchanged");
    assert.equal(doc.getElementById("provider-local").open, false, "tested card open state unchanged too");
    assert.equal(counts().scrolls, 0, "no scrollTo");
    assert.equal(counts().opens, 0, "no window.open");
  }

  // 2. Failure shows alert styling, re-enables button, skips wizard forms.
  {
    const calls = [];
    const wizard = '<form method="post" action="/gui/wizard/setup" class="test-form wiz-form"><button type="submit">Save and test</button></form>';
    const { w, doc } = makePage(cardHtml("local", false) + wizard, async function (url, opts) {
      calls.push({ url: url, opts: opts });
      return { ok: true, status: 200, json: async function () {
        return { id: "local", ok: false, result: "401 unauthorized", ready_label: "Key rejected", summary_usage_label: "" };
      } };
    });
    const form = doc.querySelector("#provider-local form.test-form");
    submit(w, form);
    await new Promise(function (r) { setTimeout(r, 30); });
    const out = doc.querySelector("#provider-local [data-test-result]");
    assert.equal(out.className, "field-error");
    assert.equal(out.getAttribute("role"), "alert");
    assert.equal(out.textContent, "401 unauthorized");
    assert.equal(form.querySelector("button").disabled, false, "button re-enabled after response");
    const wform = doc.querySelector("form.wiz-form");
    assert.equal(wform.dataset.testWired, undefined, "wizard test forms are not wired as provider tests");
    assert.equal(calls.length, 1, "only provider test POSTed");
  }

  // 3. Non-JSON HTTP 403 must show a visible inline error, not only sr-only.
  {
    const claude = '<details class="row-card provider-card provider-details" id="provider-claude" data-conn="claude" open>' +
      '<summary class="row-summary provider-summary"><span class="row-title">Claude</span></summary>' +
      '<div class="provider-body"></div></details>';
    const { w, doc, counts } = makePage(cardHtml("local", false) + claude, async function () {
      return { ok: false, status: 403, json: function () { return Promise.reject(new Error("Unexpected token")); } };
    });
    const form = doc.querySelector("#provider-local form.test-form");
    submit(w, form);
    await new Promise(function (r) { setTimeout(r, 30); });
    const out = doc.querySelector("#provider-local [data-test-result]");
    assert.equal(out.hidden, false, "inline error shown for non-JSON 403");
    assert.equal(out.className, "field-error");
    assert.equal(out.getAttribute("role"), "alert");
    assert.match(out.textContent, /403|failed/i, "error text mentions failure/403");
    assert.equal(form.querySelector("button").disabled, false, "button re-enabled");
    assert.equal(doc.getElementById("provider-claude").open, true, "other card untouched");
    assert.equal(counts().scrolls, 0, "no scrollTo");
    assert.equal(counts().opens, 0, "no window.open");
  }

  // 4. Network failure (fetch rejects) must show a visible inline error.
  {
    const { w, doc } = makePage(cardHtml("local", false), async function () {
      throw new Error("network down");
    });
    const form = doc.querySelector("#provider-local form.test-form");
    submit(w, form);
    await new Promise(function (r) { setTimeout(r, 30); });
    const out = doc.querySelector("#provider-local [data-test-result]");
    assert.equal(out.hidden, false, "inline error shown for network failure");
    assert.equal(out.className, "field-error");
    assert.equal(out.getAttribute("role"), "alert");
    assert.match(out.textContent, /network down/, "error text includes the network error");
    assert.equal(form.querySelector("button").disabled, false, "button re-enabled");
  }

  console.log("pdw-provider-test.test.cjs: all assertions passed");
  process.exit(0);
})().catch(function (e) {
  console.error(e && e.stack ? e.stack : e);
  process.exit(1);
});
