"use strict";
/* #18: browser Claude OAuth through the claude-sidecar service. The wizard
   Claude card must start a browser sign-in, show a tappable https link and
   code paste row, post the code with the CSRF header, and surface errors as
   plain text (never HTML). Runs with jsdom from the harness node_modules:
     NODE_PATH=... node --test crates/server/assets/claude-sidecar.test.cjs */
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const assert = require("node:assert/strict");
const { test } = require("node:test");
const { JSDOM } = require("jsdom");

const src = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
const TEMPLATE = fs.readFileSync(path.join(__dirname, "../templates/wizard.html"), "utf8");

const BODY = '<meta name="csrf-token" content="tok123">'
  + '<div id="live-region"></div>'
  + '<div class="claude-sidecar-box" data-claude-sidecar>'
  + '<p class="bridge-status" role="status" data-sidecar-status>Connect Claude in your browser to sign in.</p>'
  + '<div class="claude-sidecar-actions">'
  + '<button type="button" class="btn-primary" data-sidecar-start>Connect Claude in browser</button>'
  + '<a href="#" target="_blank" rel="noopener noreferrer" class="btn-secondary" data-sidecar-open hidden>Open Claude sign-in</a>'
  + '</div>'
  + '<div data-sidecar-code-row hidden>'
  + '<label><span class="wiz-field-label">Sign-in code</span>'
  + '<input type="text" data-sidecar-code autocomplete="off" inputmode="text" placeholder="Paste code from Claude" maxlength="512"></label>'
  + '<button type="button" class="btn-primary" data-sidecar-finish>Finish sign-in</button>'
  + '<button type="button" class="btn-quiet" data-sidecar-abandon>Cancel</button>'
  + '</div></div>'
  + '<div><button type="button" data-acp-connect="antigravity" data-conn="antigravity">Connect local Antigravity</button>'
  + '<p class="muted" data-acp-detail>Needs the local agy CLI.</p></div>';

function makeWorld() {
  const calls = [];
  const dom = new JSDOM('<!DOCTYPE html><html><head></head><body>' + BODY + "</body></html>", {
    url: "http://localhost/gui/wizard?step=2&kind=claude-bridge",
    runScripts: "outside-only",
  });
  const w = dom.window;
  w.fetch = function (url, opts) {
    const method = (opts && opts.method) || "GET";
    const body = (opts && opts.body) || "";
    calls.push({ url: String(url), method: method, headers: (opts && opts.headers) || {}, body: body, credentials: opts && opts.credentials });
    function reply(status, obj) {
      return Promise.resolve({ ok: status >= 200 && status < 300, status: status, json: function () { return Promise.resolve(obj); } });
    }
    if (url === "/gui/claude-sidecar/status") return reply(200, { ok: true, logged_in: false });
    if (url === "/gui/claude-sidecar/login/start") return reply(200, { ok: true, url: "https://claude.ai/oauth/authorize?state=x" });
    if (url === "/gui/claude-sidecar/login/abandon") return reply(200, { ok: true });
    if (url === "/gui/claude-sidecar/login/code") {
      const code = JSON.parse(body || "{}").code;
      if (code === "good-code") return reply(200, { ok: true, logged_in: true });
      return reply(400, { ok: false, error: "bad <img src=x onerror=window.pwn=1> code" });
    }
    if (url === "/api/acp/connect") return reply(200, { connection: "antigravity" });
    if (url === "/api/acp/harnesses") return reply(200, { harnesses: [{ kind: "antigravity", available: false, detail: "Needs the local agy CLI" }] });
    return reply(404, { error: "not found" });
  };
  w.eval(src);
  w.document.dispatchEvent(new w.Event("DOMContentLoaded", { bubbles: true }));
  return { w: w, doc: w.document, calls: calls };
}
const flush = function () { return new Promise(function (r) { setTimeout(r, 15); }); };
function lastCall(calls, url) {
  for (let i = calls.length - 1; i >= 0; i--) if (calls[i].url === url) return calls[i];
  return null;
}

test("template exposes the browser sidecar hooks and drops local-CLI Claude connect", function () {
  for (const needle of ["data-claude-sidecar", "data-sidecar-start", "data-sidecar-open", "data-sidecar-code", "data-sidecar-finish", "data-sidecar-abandon", "data-sidecar-status", "Open Claude sign-in", "Connect Claude in browser"]) {
    assert.ok(TEMPLATE.indexOf(needle) >= 0, "template has " + needle);
  }
  assert.ok(TEMPLATE.indexOf('data-acp-connect="antigravity"') >= 0, "antigravity local connect kept");
  assert.equal(TEMPLATE.indexOf('data-acp-connect="claude"'), -1, "no local-CLI Claude ACP button");
  assert.equal(TEMPLATE.indexOf("Connect local Claude Code"), -1, "no local-CLI Claude wording");
  assert.equal(/\sonclick=/.test(TEMPLATE), false, "CSP-safe: no inline onclick");
});

test("boot fetches sidecar status and renders not-connected text", async function () {
  const { doc, calls } = makeWorld();
  await flush();
  const status = lastCall(calls, "/gui/claude-sidecar/status");
  assert.ok(status, "status fetched on boot");
  assert.equal(status.method, "GET");
  assert.equal(status.credentials, "same-origin");
  const el = doc.querySelector("[data-sidecar-status]");
  assert.match(el.textContent, /not connected/i);
});

test("start posts login/start with CSRF and reveals safe https link and code row", async function () {
  const { doc, calls } = makeWorld();
  await flush();
  const start = doc.querySelector("[data-sidecar-start]");
  const link = doc.querySelector("[data-sidecar-open]");
  const codeRow = doc.querySelector("[data-sidecar-code-row]");
  start.dispatchEvent(new doc.defaultView.Event("click", { bubbles: true }));
  await flush();
  const call = lastCall(calls, "/gui/claude-sidecar/login/start");
  assert.ok(call, "login/start posted");
  assert.equal(call.method, "POST");
  assert.equal(call.headers["X-CSRF-Token"], "tok123");
  assert.equal(call.body, "{}");
  assert.equal(link.hidden, false, "link revealed");
  assert.equal(link.getAttribute("href"), "https://claude.ai/oauth/authorize?state=x");
  assert.equal(link.getAttribute("target"), "_blank");
  assert.equal(codeRow.hidden, false, "code row revealed");
  assert.match(doc.querySelector("[data-sidecar-status]").textContent, /paste/i);
  assert.equal(start.disabled, false, "start button re-enabled");
});

test("finish posts code with CSRF, saves connection and clears the code input", async function () {
  const { doc, calls } = makeWorld();
  await flush();
  doc.querySelector("[data-sidecar-start]").dispatchEvent(new doc.defaultView.Event("click", { bubbles: true }));
  await flush();
  const input = doc.querySelector("[data-sidecar-code]");
  input.value = "  good-code  ";
  doc.querySelector("[data-sidecar-finish]").dispatchEvent(new doc.defaultView.Event("click", { bubbles: true }));
  await flush();
  const call = lastCall(calls, "/gui/claude-sidecar/login/code");
  assert.ok(call, "login/code posted");
  assert.equal(call.headers["X-CSRF-Token"], "tok123");
  assert.deepEqual(JSON.parse(call.body), { code: "good-code" });
  assert.match(doc.querySelector("[data-sidecar-status]").textContent, /connected/i);
  assert.equal(input.value, "", "code cleared from DOM");
  assert.equal(doc.querySelector("[data-sidecar-code-row]").hidden, true, "code row hidden after success");
  assert.equal(doc.querySelector("[data-sidecar-finish]").disabled, false);
});

test("bad code shows server text literally without injecting HTML and re-enables the button", async function () {
  const { doc } = makeWorld();
  await flush();
  doc.querySelector("[data-sidecar-start]").dispatchEvent(new doc.defaultView.Event("click", { bubbles: true }));
  await flush();
  doc.querySelector("[data-sidecar-code]").value = "bad-code";
  doc.querySelector("[data-sidecar-finish]").dispatchEvent(new doc.defaultView.Event("click", { bubbles: true }));
  await flush();
  const statusEl = doc.querySelector("[data-sidecar-status]");
  assert.ok(statusEl.textContent.indexOf("bad <img src=x onerror=window.pwn=1> code") >= 0, "error shown as text");
  assert.equal(statusEl.querySelector("img"), null, "no element injected from error text");
  assert.equal(statusEl.innerHTML.indexOf("<img"), -1, "innerHTML stays escaped");
  assert.equal(doc.querySelector("[data-sidecar-finish]").disabled, false, "finish re-enabled after error");
});

test("abandon posts with CSRF and resets the UI", async function () {
  const { doc, calls } = makeWorld();
  await flush();
  doc.querySelector("[data-sidecar-start]").dispatchEvent(new doc.defaultView.Event("click", { bubbles: true }));
  await flush();
  doc.querySelector("[data-sidecar-abandon]").dispatchEvent(new doc.defaultView.Event("click", { bubbles: true }));
  await flush();
  const call = lastCall(calls, "/gui/claude-sidecar/login/abandon");
  assert.ok(call, "abandon posted");
  assert.equal(call.headers["X-CSRF-Token"], "tok123");
  assert.equal(doc.querySelector("[data-sidecar-open]").hidden, true);
  assert.equal(doc.querySelector("[data-sidecar-code-row]").hidden, true);
  assert.match(doc.querySelector("[data-sidecar-status]").textContent, /cancelled/i);
});

test("antigravity ACP connect button is still wired", async function () {
  const { doc, calls } = makeWorld();
  await flush();
  doc.querySelector('[data-acp-connect="antigravity"]').dispatchEvent(new doc.defaultView.Event("click", { bubbles: true }));
  await flush();
  const call = lastCall(calls, "/api/acp/connect");
  assert.ok(call, "/api/acp/connect called");
  assert.deepEqual(JSON.parse(call.body), { harness: "antigravity" });
  assert.equal(call.headers["X-CSRF-Token"], "tok123");
  assert.equal(doc.querySelector("[data-acp-detail]").textContent, "Needs the local agy CLI");
});

test("wireClaudeSidecar is exported and safe on absent elements", function () {
  const cut = src.indexOf("module.exports = {");
  const sandbox = {
    module: { exports: {} }, console: console, setTimeout: setTimeout, clearTimeout: clearTimeout, TextEncoder: TextEncoder, TextDecoder: TextDecoder,
    fetch: function () { return Promise.resolve({ ok: true, status: 200, json: function () { return Promise.resolve({ logged_in: false }); } }); },
  };
  // cut lands inside `if (isNode) {` in the IIFE; close both to keep the slice valid.
  vm.runInNewContext(src.slice(0, cut) + "\n  }\n})();\n", sandbox);
  const core = sandbox.module.exports;
  assert.equal(typeof core.wireClaudeSidecar, "function", "wireClaudeSidecar exported");
  assert.ok(src.indexOf("function wireAcpConnect(scope)") >= 0, "wireAcpConnect kept");
  assert.ok(src.indexOf("function acpConnect(kind)") >= 0, "acpConnect kept");
  assert.ok(src.indexOf("function acpRefreshStatus()") >= 0, "acpRefreshStatus kept");
  const emptyRoot = { querySelectorAll: function () { return []; } };
  assert.doesNotThrow(function () { core.wireClaudeSidecar(emptyRoot); });
  assert.doesNotThrow(function () { core.wireClaudeSidecar(null); });
  assert.doesNotThrow(function () { core.wireClaudeSidecar({ querySelectorAll: function () { return [{ querySelector: function () { return null; }, dataset: {} }]; } }); });
});
