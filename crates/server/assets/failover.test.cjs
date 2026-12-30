"use strict";
/* Node tests for Task 8 judge fallback UI (pure helpers + static source).
Run: node crates/server/assets/failover.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const core = require("./app.js");

const appJs = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");

// --- Pure helpers (exported in the node branch) ---
for (const name of ["judgeFallbackLabel", "judgeFallbackCanAdd", "judgeFallbackFromOption", "judgeFallbackMove", "judgeFallbackRemove"]) {
  assert.equal(typeof core[name], "function", name + " exported");
}

assert.equal(core.judgeFallbackLabel({ provider: "openrouter", model: "org/m", name: "Fallback Judge" }), "Fallback Judge", "label prefers name");
assert.equal(core.judgeFallbackLabel({ provider: "openrouter", model: "org/m", name: "" }), "org/m", "label falls back to model");
assert.equal(core.judgeFallbackLabel({ provider: "local-judge", model: "my-model" }), "my-model", "label falls back to model without name");
assert.equal(core.judgeFallbackLabel(null), "", "label null -> empty (no throw)");
assert.equal(core.judgeFallbackLabel(undefined), "", "label undefined -> empty (no throw)");

assert.equal(core.judgeFallbackCanAdd({ provider: "openrouter", model: "org/a", name: "" }, "shim", "fixture-active-model"), true, "canAdd fresh entry");
assert.equal(core.judgeFallbackCanAdd({ provider: "openrouter", model: "org/a", name: "" }, "openrouter", "org/a"), false, "canAdd active judge itself");
assert.equal(core.judgeFallbackCanAdd({ provider: "openrouter", model: "org/b", name: "" }, "openrouter", "org/a"), true, "canAdd different model on active provider");
assert.equal(core.judgeFallbackCanAdd({ provider: "local-judge", model: "org/a", name: "" }, "openrouter", "org/a"), true, "canAdd same model different provider");
assert.equal(core.judgeFallbackCanAdd(null, "shim", "m"), false, "canAdd null entry");
assert.equal(core.judgeFallbackCanAdd({ provider: "", model: "m", name: "" }, "shim", "x"), false, "canAdd blank provider");
assert.equal(core.judgeFallbackCanAdd({ provider: "openrouter", model: "", name: "" }, "shim", "x"), false, "canAdd blank model");
assert.equal(core.judgeFallbackCanAdd({ provider: "openrouter", model: "  ", name: "" }, "", ""), false, "canAdd blank model spaces");

assert.deepEqual(core.judgeFallbackFromOption("openrouter|org/model"), { provider: "openrouter", model: "org/model", name: "", reasoning: "" }, "fromOption openrouter");
assert.deepEqual(core.judgeFallbackFromOption("local-judge|my-model"), { provider: "local-judge", model: "my-model", name: "", reasoning: "" }, "fromOption local");
assert.deepEqual(core.judgeFallbackFromOption("opencode-zen|some/model"), { provider: "opencode-zen", model: "some/model", name: "", reasoning: "" }, "fromOption zen");
assert.deepEqual(core.judgeFallbackFromOption("openrouter|a|b"), { provider: "openrouter", model: "a|b", name: "", reasoning: "" }, "fromOption keeps pipes in model after first");
assert.equal(core.judgeFallbackFromOption(""), null, "fromOption blank -> null");
assert.equal(core.judgeFallbackFromOption(null), null, "fromOption null -> null");
assert.equal(core.judgeFallbackFromOption(undefined), null, "fromOption undefined -> null");
assert.equal(core.judgeFallbackFromOption("no-pipe"), null, "fromOption no pipe -> null");
assert.equal(core.judgeFallbackFromOption("|model"), null, "fromOption blank provider -> null");
assert.equal(core.judgeFallbackFromOption("openrouter|"), null, "fromOption blank model -> null");

const list3 = [
  { provider: "openrouter", model: "org/a", name: "" },
  { provider: "local-judge", model: "local-1", name: "" },
  { provider: "opencode-zen", model: "zen-1", name: "Zen One" },
];
assert.deepEqual(core.judgeFallbackMove(list3, 0, "down"), [list3[1], list3[0], list3[2]], "move down swaps with next");
assert.deepEqual(core.judgeFallbackMove(list3, 1, "up"), [list3[1], list3[0], list3[2]], "move up swaps with prev");
assert.deepEqual(core.judgeFallbackMove(list3, 2, "up"), [list3[0], list3[2], list3[1]], "move last up");
assert.deepEqual(core.judgeFallbackMove(list3, 0, "up"), list3, "move first up is no-op");
assert.deepEqual(core.judgeFallbackMove(list3, 2, "down"), list3, "move last down is no-op");
assert.deepEqual(core.judgeFallbackMove(list3, 9, "up"), list3, "move out of range is no-op");
assert.deepEqual(core.judgeFallbackMove(list3, -1, "down"), list3, "move negative is no-op");
assert.deepEqual(core.judgeFallbackMove(list3, 1, "sideways"), list3, "move bad dir is no-op");
// Reasoning preservation: normalize keeps allowlisted values, blanks others.
for (const name of ["judgeFallbackNormalize"]) {
  assert.equal(typeof core[name], "function", name + " exported");
}
for (const bad of ["bogus", "MAX", " high", null, undefined, 5]) {
  const src = [{ provider: "openrouter", model: "org/a", name: "", reasoning: bad }];
  assert.deepEqual(core.judgeFallbackNormalize(src), [{ provider: "openrouter", model: "org/a", name: "", reasoning: "" }], `normalize blanks bad reasoning ${String(bad)}`);
}
for (const good of ["", "low", "medium", "high", "xhigh", "max"]) {
  const src = [{ provider: "openrouter", model: "org/a", name: "", reasoning: good }];
  assert.deepEqual(core.judgeFallbackNormalize(src), src, `normalize keeps reasoning ${JSON.stringify(good)}`);
}
assert.deepEqual(core.judgeFallbackNormalize([{ provider: "openrouter", model: "org/a", name: "n" }]), [{ provider: "openrouter", model: "org/a", name: "n", reasoning: "" }], "normalize adds empty reasoning");
assert.deepEqual(core.judgeFallbackNormalize(null), [], "normalize null -> empty");
assert.deepEqual(core.judgeFallbackNormalize([{ provider: " ", model: "m", reasoning: "high" }]), [], "normalize drops blank provider");
assert.deepEqual(core.judgeFallbackMove(null, 0, "up"), [], "move null list -> empty");
assert.deepEqual(core.judgeFallbackMove([], 0, "up"), [], "move empty list");
{
  const src = [{ provider: "openrouter", model: "org/a", name: "" }, { provider: "local-judge", model: "l1", name: "" }];
  const moved = core.judgeFallbackMove(src, 0, "down");
  assert.deepEqual(moved, [src[1], src[0]], "move returns reordered copy");
  assert.deepEqual(src, [{ provider: "openrouter", model: "org/a", name: "" }, { provider: "local-judge", model: "l1", name: "" }], "move does not mutate input");
  assert.notEqual(moved, src, "move returns a new array when it swaps");
}

assert.deepEqual(core.judgeFallbackRemove(list3, 1), [list3[0], list3[2]], "remove middle");
assert.deepEqual(core.judgeFallbackRemove(list3, 0), [list3[1], list3[2]], "remove first");
assert.deepEqual(core.judgeFallbackRemove(list3, 2), [list3[0], list3[1]], "remove last");
assert.deepEqual(core.judgeFallbackRemove(list3, 9), list3, "remove out of range is no-op");
assert.deepEqual(core.judgeFallbackRemove(list3, -1), list3, "remove negative is no-op");
assert.deepEqual(core.judgeFallbackRemove(null, 0), [], "remove null -> empty");
assert.deepEqual(core.judgeFallbackRemove([], 0), [], "remove empty");
{
  const src2 = [{ provider: "openrouter", model: "org/a", name: "" }];
  const out2 = core.judgeFallbackRemove(src2, 0);
  assert.deepEqual(out2, [], "remove only entry -> empty");
  assert.deepEqual(src2.length, 1, "remove does not mutate input");
}

// --- Static source assertions for wireJudgeFallbacks ---
assert.ok(appJs.indexOf("function wireJudgeFallbacks") >= 0, "wireJudgeFallbacks defined");
assert.ok(/wireJudgeFallbacks\(document\)/.test(appJs), "wireJudgeFallbacks called at boot on document");
assert.ok(appJs.indexOf("wireJudgeFallbacks(newEl)") >= 0, "wireJudgeFallbacks called after judge refresh with newEl");
assert.ok(appJs.indexOf("judgeFallbackLabel: judgeFallbackLabel") >= 0, "judgeFallbackLabel exported");
assert.ok(appJs.indexOf("judgeFallbackCanAdd: judgeFallbackCanAdd") >= 0, "judgeFallbackCanAdd exported");
assert.ok(appJs.indexOf("judgeFallbackFromOption: judgeFallbackFromOption") >= 0, "judgeFallbackFromOption exported");
assert.ok(appJs.indexOf("judgeFallbackMove: judgeFallbackMove") >= 0, "judgeFallbackMove exported");
assert.ok(appJs.indexOf("judgeFallbackRemove: judgeFallbackRemove") >= 0, "judgeFallbackRemove exported");

const fbAt = appJs.indexOf("function wireJudgeFallbacks");
assert.ok(fbAt >= 0, "wireJudgeFallbacks present for slicing");
const fbEnd = appJs.indexOf("\nfunction ", fbAt + 1);
const fbSrc = appJs.slice(fbAt, fbEnd > fbAt ? fbEnd : fbAt + 20000);
assert.ok(fbSrc.indexOf("judge-fallbacks-json") >= 0, "fallback wiring reads hidden input");
assert.ok(fbSrc.indexOf("new Event(\"change\", { bubbles: true })") >= 0 || fbSrc.indexOf("new Event('change', {bubbles: true})") >= 0, "fallback wiring dispatches bubbling change");
assert.ok(fbSrc.indexOf(".dispatchEvent(") >= 0, "fallback wiring dispatches on hidden input");
assert.ok(fbSrc.indexOf("preventDefault()") >= 0, "fallback wiring prevents default on button clicks");
assert.ok(fbSrc.indexOf("data-fallback-move") >= 0 || fbSrc.indexOf("judge-fallback") >= 0, "fallback wiring handles row buttons");

const refreshAt = appJs.indexOf("function refreshJudgeCardsInPlace");
assert.ok(refreshAt >= 0, "refreshJudgeCardsInPlace present");
const refreshEnd = appJs.indexOf("\nfunction autosaveValidate", refreshAt + 1);
const refreshSrc = appJs.slice(refreshAt, refreshEnd > refreshAt ? refreshEnd : refreshAt + 20000);
assert.ok(refreshSrc.indexOf("wireJudgeFallbacks(newEl)") >= 0, "refresh wires fallback after swap");
assert.ok(!/location\.reload\s*\(/.test(refreshSrc), "no location.reload in refreshJudgeCardsInPlace");
assert.ok(!/location\.reload\s*\(/.test(fbSrc), "no location.reload in wireJudgeFallbacks");
assert.ok(fbSrc.indexOf("data-judge-fallbacks-rows") >= 0 && fbSrc.indexOf("rowClickWired") < 0, "delegation guarded on form, no stale closure boolean");
assert.ok(fbSrc.indexOf("#judge-fallback-list") >= 0 && fbSrc.indexOf("lstEl.contains(btn)") >= 0, "click scoped to fallback list");

// --- Pure audio-chain helpers (Task 9) ---
for (const name of ["audioChainAdd", "audioChainMove", "audioChainRemove", "audioChainValidCustom"]) {
  assert.equal(typeof core[name], "function", name + " exported");
}
assert.deepEqual(core.audioChainAdd([], "openrouter/microsoft/mai-transcribe-2.5"), ["openrouter/microsoft/mai-transcribe-2.5"], "add to empty");
assert.deepEqual(core.audioChainAdd(["a/b"], " c/d "), ["a/b", "c/d"], "add trims and appends");
assert.deepEqual(core.audioChainAdd(["a/b"], "a/b"), ["a/b"], "add duplicate is no-op");
assert.deepEqual(core.audioChainAdd(["a/b"], ""), ["a/b"], "add blank is no-op");
assert.deepEqual(core.audioChainAdd(null, "a/b"), ["a/b"], "add null list -> [ref]");
const achain = ["conn/one", "conn/two", "conn/three"];
assert.deepEqual(core.audioChainMove(achain, 0, "down"), ["conn/two", "conn/one", "conn/three"], "audio move down");
assert.deepEqual(core.audioChainMove(achain, 2, "up"), ["conn/one", "conn/three", "conn/two"], "audio move last up");
assert.deepEqual(core.audioChainMove(achain, 0, "up"), achain, "first up no-op");
assert.deepEqual(core.audioChainMove(achain, 2, "down"), achain, "last down no-op");
assert.deepEqual(core.audioChainMove(achain, 9, "up"), achain, "out of range no-op");
assert.deepEqual(core.audioChainMove(null, 0, "up"), [], "null list -> empty");
assert.deepEqual(core.audioChainRemove(achain, 1), ["conn/one", "conn/three"], "audio remove middle");
assert.deepEqual(core.audioChainRemove(achain, 0), ["conn/two", "conn/three"], "audio remove first");
assert.deepEqual(core.audioChainRemove(achain, 9), achain, "audio remove out of range no-op");
assert.deepEqual(core.audioChainRemove(null, 0), [], "audio remove null -> empty");
assert.equal(core.audioChainValidCustom("openrouter/microsoft/mai-transcribe-2.5"), true, "valid full ref");
assert.equal(core.audioChainValidCustom(" a/b "), true, "valid trimmed ref");
assert.equal(core.audioChainValidCustom("noconn"), false, "no slash invalid");
assert.equal(core.audioChainValidCustom("/model"), false, "blank conn invalid");
assert.equal(core.audioChainValidCustom("a/"), false, "blank model invalid");
assert.equal(core.audioChainValidCustom("  "), false, "blank invalid");
assert.equal(core.audioChainValidCustom(""), false, "empty invalid");
assert.equal(core.audioChainValidCustom(null), false, "null invalid");

assert.ok(appJs.indexOf("function wireAudioChains") >= 0, "wireAudioChains present");
assert.ok(/wireAudioChains\(document\)/.test(appJs), "wireAudioChains called at boot on document");
assert.ok(appJs.indexOf("wireAudioChains(newEl)") >= 0, "wireAudioChains called after audio refresh with newEl");
assert.ok(appJs.indexOf("audioChainAdd: audioChainAdd") >= 0, "audioChainAdd exported");
assert.ok(appJs.indexOf("audioChainMove: audioChainMove") >= 0, "audioChainMove exported");
assert.ok(appJs.indexOf("audioChainRemove: audioChainRemove") >= 0, "audioChainRemove exported");
assert.ok(appJs.indexOf("audioChainValidCustom: audioChainValidCustom") >= 0, "audioChainValidCustom exported");
const acAt = appJs.indexOf("function wireAudioChains");
assert.ok(acAt >= 0, "wireAudioChains for slicing");
const acEnd = appJs.indexOf("\nfunction ", acAt + 1);
const acSrc = appJs.slice(acAt, acEnd > acAt ? acEnd : acAt + 20000);
assert.ok(acSrc.indexOf("audio_chain") >= 0, "audio wiring reads hidden audio_chain");
assert.ok(acSrc.indexOf('new Event("change", { bubbles: true })') >= 0, "audio wiring dispatches bubbling change");
assert.ok(acSrc.indexOf(".dispatchEvent(") >= 0, "audio wiring dispatches on hidden input");
assert.ok(acSrc.indexOf("preventDefault()") >= 0, "audio wiring prevents default on buttons");
assert.ok(!/location\.reload\s*\(/.test(acSrc), "no location.reload in audio wiring");
assert.ok(acSrc.indexOf("data-audio-move") >= 0, "audio wiring handles move buttons");
assert.ok(acSrc.indexOf("data-audio-remove") >= 0, "audio wiring handles remove buttons");
const aRefreshAt = appJs.indexOf("function refreshAudioCardsInPlace");
assert.ok(aRefreshAt >= 0, "refreshAudioCardsInPlace present");
const aRefreshEnd = appJs.indexOf("\nfunction ", aRefreshAt + 1);
const aRefreshSrc = appJs.slice(aRefreshAt, aRefreshEnd > aRefreshAt ? aRefreshEnd : aRefreshAt + 20000);
assert.ok(aRefreshSrc.indexOf("wireAudioChains(newEl)") >= 0, "audio refresh rewires chains");
assert.ok(aRefreshSrc.indexOf("wireModelComboboxes(newEl)") >= 0, "audio refresh rewires searchable comboboxes");
assert.ok(!/location\.reload\s*\(/.test(aRefreshSrc), "no location.reload in audio refresh");

// Buttons may sit under an actions wrapper (audio-chain-actions in rebuilt
// rows); collect across the whole row subtree.
function collectButtons(root) {
  const out = [];
  (function walkEl(n) {
    (n.children || []).forEach(function (c) {
      if (c.tagName === "BUTTON") out.push(c);
      walkEl(c);
    });
  })(root);
  return out;
}

// --- Fake-DOM regression: row move/remove must work on first wiring ---
// Minimal element: attrs, children, className, textContent, listeners,
// closest/querySelector(/All) over ".judge-fallback-row" and ids,
// dispatchEvent capturing bubbling change on hidden.
function mkEl(tag, cls) {
  const el = {
    tagName: (tag || "div").toUpperCase(),
    children: [],
    attrs: {},
    listeners: {},
    className: cls || "",
    textContent: "",
    value: "",
    disabled: false,
    parentNode: null,
  };
  Object.defineProperty(el, "innerHTML", {
    get() { return ""; },
    set(v) { el.children = []; },
  });
  el.getAttribute = function (k) { return Object.prototype.hasOwnProperty.call(el.attrs, k) ? el.attrs[k] : null; };
  el.setAttribute = function (k, v) { el.attrs[k] = String(v); };
  el.hasAttribute = function (k) { return Object.prototype.hasOwnProperty.call(el.attrs, k); };
  el.appendChild = function (child) { child.parentNode = el; el.children.push(child); return child; };
  el.contains = function (other) {
    let node = other;
    while (node) { if (node === el) return true; node = node.parentNode; }
    return false;
  };
  el.addEventListener = function (type, fn) { (el.listeners[type] = el.listeners[type] || []).push(fn); };
  el.dispatchEvent = function (ev) {
    ev.target = el;
    (el.listeners[ev.type] || []).slice().forEach(function (fn) { fn(ev); });
    return true;
  };
  el.closest = function (sel) {
    let node = el;
    const classes = sel.replace(/^\./, "").split(",").map(function (s) { return s.trim().replace(/^\./, ""); });
    while (node) {
      const own = (node.className || "").split(/\s+/).filter(Boolean);
      if (classes.some(function (c) { return own.indexOf(c) >= 0; })) return node;
      if (sel.indexOf("data-fallback-move") >= 0 || sel.indexOf("data-fallback-remove") >= 0) {
        if (node.attrs && ("data-fallback-move" in node.attrs || "data-fallback-remove" in node.attrs)) return node;
      }
      node = node.parentNode;
    }
    return null;
  };
  el.querySelector = function (sel) {
    const all = el.querySelectorAll(sel);
    return all.length ? all[0] : null;
  };
  el.querySelectorAll = function (sel) {
    const out = [];
    const walk = function (n) {
      n.children.forEach(function (c) {
        let hit = false;
        if (sel.charAt(0) === "#") hit = c.attrs && c.attrs.id === sel.slice(1);
        else if (sel.charAt(0) === ".") hit = (c.className || "").split(/\s+/).indexOf(sel.slice(1)) >= 0;
        if (hit) out.push(c);
        walk(c);
      });
    };
    walk(el);
    return out;
  };
  el.bubbleClick = function () {
    const ev = { type: "click", target: el, preventDefault: function () { this.defaultPrevented = true; } };
    let node = el;
    while (node) {
      (node.listeners.click || []).slice().forEach(function (fn) { fn(ev); });
      node = node.parentNode;
    }
    return ev;
  };
  return el;
}
function fbRow(provider, model, name) {
  const li = mkEl("li", "judge-fallback-row");
  li.attrs["data-fallback-provider"] = provider;
  li.attrs["data-fallback-model"] = model;
  const lab = mkEl("span", "judge-fallback-label");
  lab.textContent = name || model;
  li.appendChild(lab);
  const mkBtn = function (kind, val) {
    const b = mkEl("button", "btn-icon");
    b.attrs[kind] = val;
    return b;
  };
  const up = mkBtn("data-fallback-move", "up");
  const down = mkBtn("data-fallback-move", "down");
  const rm = mkBtn("data-fallback-remove", "");
  li.appendChild(up);
  li.appendChild(down);
  li.appendChild(rm);
  li._up = up; li._down = down; li._remove = rm;
  return li;
}
function wireFakeFallbacks() {
  const form = mkEl("form");
  form.attrs.id = "judge-pick-form";
  const hidden = mkEl("input");
  hidden.attrs.id = "judge-fallbacks-json";
  hidden.value = JSON.stringify([
    { provider: "openrouter", model: "org/a", name: "" },
    { provider: "local-judge", model: "local-1", name: "" },
    { provider: "opencode-zen", model: "zen-1", name: "Zen One" },
  ]);
  const list = mkEl("ol");
  list.attrs.id = "judge-fallback-list";
  const r1 = fbRow("openrouter", "org/a", "");
  const r2 = fbRow("local-judge", "local-1", "");
  const r3 = fbRow("opencode-zen", "zen-1", "Zen One");
  list.appendChild(r1); list.appendChild(r2); list.appendChild(r3);
  const addSel = mkEl("select");
  addSel.attrs.id = "judge-fallback-add";
  addSel.options = [{ value: "" }, { value: "openrouter|org/a" }, { value: "local-judge|local-1" }, { value: "opencode-zen|zen-1" }];
  addSel.options.forEach(function (o) { o.disabled = false; });
  addSel.value = "";
  const addBtn = mkEl("button");
  addBtn.attrs.id = "judge-fallback-add-btn";
  form.appendChild(hidden);
  form.appendChild(list);
  form.appendChild(addSel);
  form.appendChild(addBtn);
  const doc = mkEl("document");
  doc.appendChild(form);
  doc.createElement = function (tag) { return mkEl(tag); };
  doc.createTextNode = function (text) { const n = mkEl("#text"); n.textContent = text; return n; };
  doc.getElementById = function (id) {
    if (id === "judge-pick-form") return form;
    if (id === "judge-provider-sel" || id === "judge-model-sel") return null;
    return null;
  };
  return { form: form, hidden: hidden, list: list, rows: [r1, r2, r3], doc: doc };
}
assert.equal(typeof core.wireJudgeFallbacks, "function", "wireJudgeFallbacks exported for DOM test");
{
  global.document = wireFakeFallbacks().doc;
  const fx = wireFakeFallbacks();
  global.document = fx.doc;
  global.Event = function (type, opts) { return { type: type, bubbles: !!(opts && opts.bubbles) }; };
  core.wireJudgeFallbacks(fx.doc);
  // Move row 2 up: hidden JSON must reorder, change dispatched, DOM rebuilt.
  let changes = 0;
  fx.hidden.addEventListener("change", function () { changes++; });
  const before = fx.hidden.value;
  fx.rows[1]._up.bubbleClick();
  assert.notEqual(fx.hidden.value, before, "move up rewrites hidden JSON");
  const afterMove = JSON.parse(fx.hidden.value);
  assert.deepEqual(afterMove.map(function (e) { return e.model; }), ["local-1", "org/a", "zen-1"], "move up reorders list");
  assert.ok(changes >= 1, "move up dispatches bubbling change");
  const domRows = fx.list.querySelectorAll(".judge-fallback-row");
  assert.equal(domRows.length, 3, "DOM rows rebuilt after move");
  // Remove first row (now local-1).
  const domFirst = fx.list.querySelectorAll(".judge-fallback-row")[0];
  assert.equal(domFirst.attrs["data-fallback-model"], "local-1", "first DOM row after move is local-1");
  const rmBtn = collectButtons(domFirst).filter(function (c) { return c.hasAttribute && c.hasAttribute("data-fallback-remove"); })[0];
  assert.ok(rmBtn, "remove button present in rebuilt row");
  rmBtn.bubbleClick();
  const afterRemove = JSON.parse(fx.hidden.value);
  assert.deepEqual(afterRemove.map(function (e) { return e.model; }), ["org/a", "zen-1"], "remove drops row from hidden JSON");
  assert.ok(changes >= 2, "remove dispatches change");
  assert.equal(fx.list.querySelectorAll(".judge-fallback-row").length, 2, "DOM rows rebuilt after remove");
  // Re-wiring the same form must not stack duplicate handlers.
  core.wireJudgeFallbacks(fx.doc);
  const clicksBefore = changes;
  const rowsNow = fx.list.querySelectorAll(".judge-fallback-row");
  const lastRow = rowsNow[rowsNow.length - 1];
  const lastDown = collectButtons(lastRow).filter(function (c) { return c.getAttribute && c.getAttribute("data-fallback-move") === "down"; })[0];
  assert.ok(lastDown, "down button present on last row");
  lastDown.bubbleClick();
  assert.equal(changes, clicksBefore + 1, "second wiring does not double-fire delegation");
  delete global.document;
  delete global.Event;
}

// --- Fake-DOM: audio chain add/move/remove updates hidden JSON + change ---
(function () {
  function aEl(tag, cls) {
    const el = {
      tagName: (tag || "div").toUpperCase(),
      children: [],
      attrs: {},
      listeners: {},
      className: cls || "",
      textContent: "",
      value: "",
      disabled: false,
      parentNode: null,
    };
    Object.defineProperty(el, "innerHTML", {
      get() { return ""; },
      set(v) { el.children = []; },
    });
    el.getAttribute = function (k) { return Object.prototype.hasOwnProperty.call(el.attrs, k) ? el.attrs[k] : null; };
    el.setAttribute = function (k, v) { el.attrs[k] = String(v); };
    el.hasAttribute = function (k) { return Object.prototype.hasOwnProperty.call(el.attrs, k); };
    el.appendChild = function (child) { child.parentNode = el; el.children.push(child); return child; };
    el.contains = function (other) {
      let node = other;
      while (node) { if (node === el) return true; node = node.parentNode; }
      return false;
    };
    el.addEventListener = function (type, fn) { (el.listeners[type] = el.listeners[type] || []).push(fn); };
    el.dispatchEvent = function (ev) {
      ev.target = el;
      (el.listeners[ev.type] || []).slice().forEach(function (fn) { fn(ev); });
      return true;
    };
    el.closest = function (sel) {
      let node = el;
      const wanted = sel.split(",").map(function (s) { return s.trim(); });
      while (node) {
        const own = (node.className || "").split(/\s+/).filter(Boolean);
        for (const w of wanted) {
          if (w.charAt(0) === "." && own.indexOf(w.slice(1)) >= 0) return node;
          const m = w.match(/^\[([^\]=~]+)/);
          if (m && node.attrs && (m[1] in node.attrs)) return node;
        }
        node = node.parentNode;
      }
      return null;
    };
    el.querySelector = function (sel) {
      const all = el.querySelectorAll(sel);
      return all.length ? all[0] : null;
    };
    el.querySelectorAll = function (sel) {
      const out = [];
      const matchesOne = function (c, s) {
        s = s.trim();
        if (s.charAt(0) === "#") return !!(c.attrs && c.attrs.id === s.slice(1));
        if (s.charAt(0) === ".") return (c.className || "").split(/\s+/).indexOf(s.slice(1)) >= 0;
        if (s.charAt(0) === "[") {
          const m = s.match(/^\[([^\]=~]+)(?:~=(?:"([^"]*)"|'([^']*)')|=(?:"([^"]*)"|'([^']*)'))?\]/);
          if (!m || !c.attrs) return false;
          const key = m[1];
          const contains = m[2] !== undefined ? m[2] : m[3];
          const equals = m[4] !== undefined ? m[4] : m[5];
          if (!(key in c.attrs)) return false;
          if (contains === undefined && equals === undefined) return true;
          if (contains !== undefined) return String(c.attrs[key]).indexOf(contains) >= 0;
          return String(c.attrs[key]) === equals;
        }
        // tag[attr] form, e.g. form[data-audio-chain]
        const tm = s.match(/^([a-zA-Z][a-zA-Z0-9-]*)(.*)$/);
        if (tm) {
          if (c.tagName !== tm[1].toUpperCase()) return false;
          const rest = (tm[2] || "").trim();
          return rest === "" ? true : matchesOne(c, rest);
        }
        return false;
      };
      const walk = function (n) {
        n.children.forEach(function (c) {
          const parts = sel.split(",").map(function (x) { return x.trim(); });
          if (parts.some(function (p) { return matchesOne(c, p); })) out.push(c);
          walk(c);
        });
      };
      walk(el);
      return out;
    };
    el.bubbleClick = function () {
      const ev = { target: el, defaultPrevented: false, preventDefault: function () { this.defaultPrevented = true; } };
      let node = el;
      while (node) {
        (node.listeners.click || []).slice().forEach(function (fn) { fn(ev); });
        node = node.parentNode;
      }
      return ev;
    };
    return el;
  }
  function aRow(ref) {
    const li = aEl("li", "audio-chain-row");
    li.attrs["data-audio-ref"] = ref;
    const lab = aEl("span", "audio-chain-label");
    lab.textContent = ref;
    li.appendChild(lab);
    const mkBtn = function (kind, val) {
      const b = aEl("button", "btn-icon");
      b.attrs[kind] = val;
      return b;
    };
    const up = mkBtn("data-audio-move", "up");
    const down = mkBtn("data-audio-move", "down");
    const rm = mkBtn("data-audio-remove", "");
    li.appendChild(up);
    li.appendChild(down);
    li.appendChild(rm);
    li._up = up; li._down = down; li._remove = rm;
    return li;
  }
  function wireFakeAudio() {
    const doc = aEl("#document");
    const form = aEl("form");
    form.attrs.id = "transcription-audio-form";
    form.attrs["data-audio-chain"] = "";
    const hidden = aEl("input");
    hidden.attrs.id = "transcription-audio-chain-json";
    hidden.attrs.name = "audio_chain";
    hidden.value = JSON.stringify(["openrouter/microsoft/mai-transcribe-2.5", "elevenlabs/scribe_v3"]);
    const list = aEl("ol", "audio-chain-list");
    list.attrs.id = "transcription-audio-list";
    const r1 = aRow("openrouter/microsoft/mai-transcribe-2.5");
    const r2 = aRow("elevenlabs/scribe_v3");
    list.appendChild(r1); list.appendChild(r2);
    const addSel = aEl("select");
    addSel.attrs.id = "transcription-audio-add";
    addSel.attrs["data-audio-add"] = "";
    addSel.options = [{ value: "" }, { value: "openrouter/microsoft/mai-transcribe-2.5" }, { value: "elevenlabs/scribe_v3" }, { value: "elevenlabs/tts-1" }];
    addSel.value = "";
    const addBtn = aEl("button", "btn-secondary");
    addBtn.attrs.id = "transcription-audio-add-btn";
    addBtn.attrs["data-audio-add-btn"] = "";
    const custom = null;
    const customBtn = null;
    const status = aEl("p", "audio-chain-status");
    status.attrs.id = "transcription-audio-status";
    status.attrs["data-audio-status"] = "";
    form.appendChild(hidden);
    form.appendChild(list);
    form.appendChild(addSel);
    form.appendChild(addBtn);
    form.appendChild(status);
    doc.appendChild(form);
    doc.createElement = function (t) { return aEl(t); };
    doc.createTextNode = function (t) { const n = aEl("#text"); n.textContent = t; return n; };
    doc.querySelectorAll = function (sel) {
      // Delegate to the element walker over the document subtree.
      const out = [];
      const walk = function (n) {
        (n.children || []).forEach(function (c) {
          const parts = sel.split(",").map(function (x) { return x.trim(); });
          // Reuse element matching by probing with a temp query via form element logic:
          // simplest: check via the same rules inline.
          let hit = false;
          for (const p of parts) {
            if (p.charAt(0) === "#") hit = hit || !!(c.attrs && c.attrs.id === p.slice(1));
            else if (p.charAt(0) === ".") hit = hit || (c.className || "").split(/\s+/).indexOf(p.slice(1)) >= 0;
            else if (p.charAt(0) === "[") {
              const m = p.match(/^\[([^\]=~]+)(?:~=(?:"([^"]*)"|'([^']*)')|=(?:"([^"]*)"|'([^']*)'))?\]/);
              if (m && c.attrs && (m[1] in c.attrs)) {
                const contains = m[2] !== undefined ? m[2] : m[3];
                const equals = m[4] !== undefined ? m[4] : m[5];
                if (contains === undefined && equals === undefined) hit = true;
                else if (contains !== undefined) hit = hit || String(c.attrs[m[1]]).indexOf(contains) >= 0;
                else hit = hit || String(c.attrs[m[1]]) === equals;
              }
            } else {
              const tm = p.match(/^([a-zA-Z][a-zA-Z0-9-]*)(.*)$/);
              if (tm && c.tagName === tm[1].toUpperCase()) {
                const rest = (tm[2] || "").trim();
                if (rest === "") hit = true;
                else {
                  const m2 = rest.match(/^\[([^\]=~]+)\]/);
                  if (m2 && c.attrs && (m2[1] in c.attrs)) hit = true;
                }
              }
            }
          }
          if (hit) out.push(c);
          walk(c);
        });
      };
      walk(doc);
      return out;
    };
    doc.querySelector = function (sel) {
      const all = doc.querySelectorAll(sel);
      return all.length ? all[0] : null;
    };
    doc.getElementById = function (id) {
      let found = null;
      const walk = function (n) {
        if (found) return;
        if (n.attrs && n.attrs.id === id) { found = n; return; }
        (n.children || []).forEach(walk);
      };
      walk(doc);
      return found;
    };
    return { doc, form, hidden, list, rows: [r1, r2], addSel, addBtn, custom, customBtn, status };
  }

  assert.equal(typeof core.wireAudioChains, "function", "wireAudioChains exported for DOM wiring");
  const fx = wireFakeAudio();
  global.document = fx.doc;
  global.Event = function (type, opts) { this.type = type; this.bubbles = !!(opts && opts.bubbles); };
  core.wireAudioChains(fx.doc);
  let changes = 0;
  fx.hidden.addEventListener("change", function (ev) {
    changes++;
    assert.ok(ev.bubbles, "audio change event bubbles");
  });
  // Add from picker.
  fx.addSel.value = "elevenlabs/tts-1";
  fx.addBtn.bubbleClick();
  assert.deepEqual(JSON.parse(fx.hidden.value), ["openrouter/microsoft/mai-transcribe-2.5", "elevenlabs/scribe_v3", "elevenlabs/tts-1"], "add from select appends ref");
  assert.ok(changes >= 1, "add dispatches change");
  assert.equal(fx.list.querySelectorAll(".audio-chain-row").length, 3, "rows rebuilt after add");
  // No custom-ref control in audio wiring (removed in B slice).
  assert.ok(!fx.custom, "fake audio has no custom input");
  assert.ok(appJs.indexOf("[data-audio-custom]") < 0, "app.js has no audio custom selector");
  // Move second row up.
  const rowsNow = fx.list.querySelectorAll(".audio-chain-row");
  const row1Up = collectButtons(rowsNow[1]).filter(function (c) { return c.getAttribute && c.getAttribute("data-audio-move") === "up"; })[0];
  assert.ok(row1Up, "up button present on second rebuilt row");
  row1Up.bubbleClick();
  const afterMove = JSON.parse(fx.hidden.value);
  assert.equal(afterMove[0], "elevenlabs/scribe_v3", "move up reorders hidden JSON");
  assert.equal(fx.list.querySelectorAll(".audio-chain-row").length, 3, "rows rebuilt after move");
  // Remove first row.
  const domRows = fx.list.querySelectorAll(".audio-chain-row");
  const firstRemove = collectButtons(domRows[0]).filter(function (c) { return c.hasAttribute && c.hasAttribute("data-audio-remove"); })[0];
  assert.ok(firstRemove, "remove button present in rebuilt row");
  firstRemove.bubbleClick();
  assert.equal(JSON.parse(fx.hidden.value).length, 2, "remove drops row from hidden JSON");
  assert.ok(changes >= 3, "move/remove dispatch change");
  // Re-wiring must not stack duplicate handlers.
  core.wireAudioChains(fx.doc);
  const lastRows = fx.list.querySelectorAll(".audio-chain-row");
  const lastDown = collectButtons(lastRows[lastRows.length - 1]).filter(function (c) { return c.getAttribute && c.getAttribute("data-audio-move") === "down"; })[0];
  assert.ok(lastDown, "down button present on last row");
  const beforeRewire = changes;
  lastDown.bubbleClick();
  assert.equal(changes, beforeRewire + 1, "second wiring does not double-fire delegation");
  delete global.document;
  delete global.Event;
})();

// Regression: wireAutosave hides button[type='submit'] in data-autosave forms
// (app.js), so audio Add/Add-custom controls must be type="button", while the
// noscript Save buttons stay type="submit" for JS-off save.
{
  const audioTpl = fs.readFileSync(path.join(__dirname, "../templates/routers_audio.html"), "utf8");
  const addBtns = audioTpl.match(/<button[^>]*data-audio-(?:add|custom)-btn[^>]*>/g) || [];
  // 2 legacy cards + 2 named-router loop cards (Slice N2); still no custom buttons.
  assert.equal(addBtns.length, 4, "audio template has 4 add buttons (no custom buttons)");
  for (const btn of addBtns) {
    assert.ok(btn.indexOf('type="button"') >= 0, "audio add button is type=button: " + btn);
    assert.ok(btn.indexOf('type="submit"') < 0, "audio add button is not type=submit: " + btn);
  }
  const noScriptSaves = audioTpl.match(/<noscript>.*?<\/noscript>/g) || [];
  assert.equal(noScriptSaves.length, 4, "audio template has 4 noscript blocks");
  for (const block of noScriptSaves) {
    assert.ok(block.indexOf('type="submit"') >= 0, "noscript Save remains type=submit: " + block);
  }
  assert.ok(appJs.indexOf("button[type='submit']") >= 0, "wireAutosave hides only submit buttons");
}

console.log("failover.test.cjs: all assertions passed");