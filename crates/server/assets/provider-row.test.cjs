"use strict";
/* Behaviour test: delayed provider-row autosave + 409 conflict reload
   across multiple provider rows, using the real providers-page markup
   (details rows). Executes app.js in jsdom, stubs fetch, counts requests.
   Run: node crates/server/assets/provider-row.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require(path.join(process.env.TEMP, "opencode", "grid-harness", "node_modules", "jsdom"));
const SRC = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function providerRow(id, vals, rev) {
  const plan = vals.planOptions
    ? '<label>Plan<select name="plan">' + vals.planOptions.map(function (o) {
        return '<option value="' + o + '"' + (o === vals.plan ? " selected" : "") + ">" + o + "</option>";
      }).join("") + "</select></label>"
    : "";
  return '<details class="row-card provider-details" id="provider-' + id + '" data-conn="' + id + '">' +
    "<summary>" + vals.name + "</summary>" +
    '<details class="disclosure" open><summary>Settings</summary>' +
    '<form method="post" action="/gui/providers/update" class="provider-settings-form" data-autosave data-autosave-delayed="true" data-config-revision="' + rev + '" id="provider-settings-' + id + '">' +
    '<input type="hidden" name="config_revision" value="' + rev + '">' +
    '<input type="hidden" name="_csrf" value="t">' +
    '<input type="hidden" name="id" value="' + id + '">' +
    '<p class="autosave-status"><span data-autosave-status>All saved</span></p>' +
    '<label>Display name<input name="name" type="text" value="' + vals.name + '"></label>' +
    '<label>Address<input name="baseUrl" type="text" value="' + vals.baseUrl + '"></label>' +
    '<input type="hidden" name="type" value="' + vals.type + '">' +
    plan +
    '<button type="submit" class="btn-primary">Save connection</button></form>' +
    "</details></details>";
}

function makePage(htmlBody, fetchImpl) {
  const dom = new JSDOM(
    '<!DOCTYPE html><html><head><meta name="csrf-token" content="t"></head><body><div id="live-region"></div>' + htmlBody + "</body></html>",
    { url: "http://127.0.0.1/gui/providers", runScripts: "outside-only" }
  );
  const w = dom.window;
  w.fetch = fetchImpl;
  w.eval(SRC);
  w.document.dispatchEvent(new w.Event("DOMContentLoaded", { bubbles: true }));
  return { w: w, doc: w.document };
}
function fire(w, el, type, props) {
  const Ctor = type === "keydown" ? w.KeyboardEvent : w.Event;
  el.dispatchEvent(new Ctor(type, Object.assign({ bubbles: true, cancelable: true }, props || {})));
}
function okFetch(counter) {
  return async function (url, opts) {
    if (opts && opts.method === "POST") counter.posts++;
    return { status: 200, text: async () => '{"ok":true,"msg":"Saved","rev":"r2"}' };
  };
}

(async () => {
  // T1: delayed form — typing + 600ms pause must NOT save; blur saves once.
  {
    const c = { posts: 0 };
    const { w, doc } = makePage(
      providerRow("fake-a", { name: "Fake A", baseUrl: "http://127.0.0.1:9/v1", type: "openai-compat" }, "r1"),
      okFetch(c)
    );
    const inp = doc.querySelector("#provider-settings-fake-a input[name='name']");
    inp.value = "Half Typed Name";
    fire(w, inp, "input");
    await sleep(850);
    assert.equal(c.posts, 0, "T1 delayed: no request after 600ms pause while still typing");
    fire(w, inp, "focusout");
    await sleep(400);
    assert.equal(c.posts, 1, "T1 delayed: blur commits exactly one request");
    console.log("T1 ok (pause no-save, blur saves)");
  }

  // T2: delayed form — Enter commits.
  {
    const c = { posts: 0 };
    const { w, doc } = makePage(
      providerRow("fake-a", { name: "Fake A", baseUrl: "http://x/v1", type: "openai-compat" }, "r1"),
      okFetch(c)
    );
    const inp = doc.querySelector("#provider-settings-fake-a input[name='name']");
    inp.value = "Entered Name";
    fire(w, inp, "input");
    fire(w, inp, "keydown", { key: "Enter" });
    await sleep(400);
    assert.equal(c.posts, 1, "T2 delayed: Enter commits");
    console.log("T2 ok (Enter saves)");
  }

  // T3: delayed form — select still saves at once.
  {
    const c = { posts: 0 };
    const { w, doc } = makePage(
      providerRow("fake-c", { name: "Fake C", baseUrl: "https://x/v1", type: "opencode-go", plan: "go", planOptions: ["", "go", "go-plus"] }, "r1"),
      okFetch(c)
    );
    const sel = doc.querySelector("#provider-settings-fake-c select[name='plan']");
    sel.value = "go-plus";
    fire(w, sel, "change");
    await sleep(300);
    assert.equal(c.posts, 1, "T3 delayed: select saves immediately");
    console.log("T3 ok (select saves at once)");
  }

  // T4: non-delayed form unchanged — text input saves after the pause.
  {
    const c = { posts: 0 };
    const plain =
      '<form method="post" action="/gui/x" id="plain-form" data-autosave data-config-revision="r1">' +
      '<input type="hidden" name="config_revision" value="r1">' +
      '<p><span data-autosave-status>All saved</span></p>' +
      '<input name="title" type="text" value="old">' +
      '<button type="submit">Save</button></form>';
    const { w, doc } = makePage(plain, okFetch(c));
    const inp = doc.querySelector("#plain-form input[name='title']");
    inp.value = "typed value";
    fire(w, inp, "input");
    await sleep(850);
    assert.equal(c.posts, 1, "T4 non-delayed: pause still saves (unchanged behaviour)");
    console.log("T4 ok (non-delayed unchanged)");
  }

  // T1b: delayed form — leaving the page flushes a typed-but-unblurred edit.
  {
    const c = { posts: 0 };
    const { w, doc } = makePage(
      providerRow("fake-a", { name: "Fake A", baseUrl: "http://x/v1", type: "openai-compat" }, "r1"),
      okFetch(c)
    );
    const inp = doc.querySelector("#provider-settings-fake-a input[name='name']");
    inp.value = "Leaving Now";
    fire(w, inp, "input");
    w.dispatchEvent(new w.Event("pagehide"));
    await sleep(400);
    assert.equal(c.posts, 1, "T1b delayed: leaving page flushes typed edit");
    console.log("T1b ok (leave flushes)");
  }

  // T5: stale-tab 409 with THREE provider rows — latest form for THIS row
  // must load, show current saved values, no blind overwrite, others intact.
  {
    let posts = 0;
    const latestPage =
      providerRow("fake-a", { name: "Fake A", baseUrl: "http://a/v1", type: "openai-compat" }, "rev2") +
      providerRow("fake-b", { name: "Fake B", baseUrl: "http://b/v1", type: "openai-compat" }, "rev2") +
      providerRow("fake-c", { name: "Latest Name", baseUrl: "https://example.test/v1", type: "opencode-go", plan: "go-plus", planOptions: ["", "go", "go-plus"] }, "rev2");
    const stalePage =
      providerRow("fake-a", { name: "Fake A", baseUrl: "http://a/v1", type: "openai-compat" }, "rev1") +
      providerRow("fake-b", { name: "Fake B", baseUrl: "http://b/v1", type: "openai-compat" }, "rev1") +
      providerRow("fake-c", { name: "Old Name", baseUrl: "https://example.test/v1", type: "opencode-go", plan: "go", planOptions: ["", "go", "go-plus"] }, "rev1");
    const fetchImpl = async (url, opts) => {
      if (opts && opts.method === "POST") {
        posts++;
        return { status: 409, text: async () => '{"ok":false,"msg":"Changed elsewhere","rev":"rev2"}' };
      }
      return { status: 200, text: async () => latestPage };
    };
    const { w, doc } = makePage(stalePage, fetchImpl);
    const inp = doc.querySelector("#provider-settings-fake-c input[name='name']");
    inp.value = "Stale Attempt";
    fire(w, inp, "input");
    fire(w, inp, "keydown", { key: "Enter" });
    await sleep(1500);
    assert.equal(posts, 1, "T5: stale edit got 409 and was never blindly resent (no silent overwrite)");
    const cForms = doc.querySelectorAll("#provider-settings-fake-c");
    assert.equal(cForms.length, 1, "T5: exactly one form for the stale row after reload");
    assert.equal(doc.querySelectorAll("form.provider-settings-form").length, 3, "T5: all three provider rows still present");
    const cForm = doc.getElementById("provider-settings-fake-c");
    assert.equal(cForm.querySelector("input[name='name']").value, "Latest Name", "T5: stale row shows current saved name");
    assert.equal(cForm.querySelector("select[name='plan']").value, "go-plus", "T5: stale row shows current saved plan");
    assert.equal(doc.querySelector("#provider-settings-fake-a input[name='name']").value, "Fake A", "T5: other row A untouched");
    assert.equal(doc.querySelector("#provider-settings-fake-b input[name='name']").value, "Fake B", "T5: other row B untouched");
    const st = cForm.querySelector("[data-autosave-status]").textContent;
    assert.ok(!/could not load/i.test(st), "T5: latest form loaded (status: " + st + ")");
    console.log("T5 ok (conflict reload, status: " + st + ")");
  }

  // T6: a successful provider save refreshes the affected card in place
  // (status/config update without a manual page reload).
  {
    let gets = 0, posts = 0;
    function rowHtml(id, statusText) {
      return '<details class="row-card provider-details" id="provider-' + id + '" data-conn="' + id + '">' +
        '<summary class="row-summary"><span class="row-title">Local</span><span class="row-status">' + statusText + "</span></summary>" +
        '<details class="disclosure" open><summary>Settings</summary>' +
        '<form method="post" action="/gui/providers/update" class="provider-settings-form" data-autosave data-autosave-delayed="true" data-config-revision="r1" id="provider-settings-' + id + '">' +
        '<input type="hidden" name="config_revision" value="r1">' +
        '<p class="autosave-status"><span data-autosave-status>All saved</span></p>' +
        '<label>Display name<input name="name" type="text" value="Local"></label>' +
        '<input type="hidden" name="id" value="' + id + '"></form></details></details>';
    }
    const oldPage = rowHtml("local", "Test to check");
    const freshPage = rowHtml("local", "Ready");
    const fetchImpl = async (url, opts) => {
      if (opts && opts.method === "POST") {
        posts++;
        return { status: 200, text: async () => '{"ok":true,"msg":"Saved","rev":"r2"}' };
      }
      gets++;
      return { status: 200, text: async () => (posts > 0 ? freshPage : oldPage) };
    };
    const { w, doc } = makePage(oldPage, fetchImpl);
    await sleep(150); // let jsdom's initial pageshow refresh settle before the save
    gets = 0;
    const cardBefore = doc.getElementById("provider-local");
    assert.ok(cardBefore, "T6: provider card present before save");
    assert.equal(cardBefore.querySelector(".row-status").textContent, "Test to check", "T6: status before save");
    const inp = doc.querySelector("#provider-settings-local input[name='name']");
    inp.value = "Local Renamed";
    fire(w, inp, "input");
    fire(w, inp, "focusout");
    await sleep(1100);
    assert.equal(posts, 1, "T6: save posted once");
    assert.ok(gets >= 1, "T6: successful save re-fetched the providers page");
    const cardAfter = doc.getElementById("provider-local");
    assert.equal(cardAfter.querySelector(".row-status").textContent, "Ready", "T6: card status updated in place without reload");
    assert.equal(cardAfter.querySelector("input[name='name']").value, "Local", "T6: card shows saved config from fresh render");
    assert.ok(cardAfter.querySelector("details.disclosure").open, "T6: card stays open after refresh");
    console.log("T6 ok (provider card refreshes in place after save)");
  }

  console.log("provider-row.test.cjs: all checks passed");
  // The fake page keeps app.js's status poll running; end the run.
  process.exit(0);
})().catch(function (e) {
  console.error(e && e.stack ? e.stack : e);
  process.exit(1);
});
