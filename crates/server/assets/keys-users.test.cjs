"use strict";
/* API Keys / Users wiring (#11, #20): choosing an owner account presets the
 * Profile picker from data-profile; Done is a plain link to the keys list.
 * Run: node crates/server/assets/keys-users.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const src = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
const emptyDoc = { getElementById: () => null, querySelector: () => null, querySelectorAll: () => [] };
// Keep the helper exports made inside the IIFE; the final
// `module.exports = {...}` literal merges into the same object instead of
// replacing it.
const mod = {};
let exportsObj = {};
Object.defineProperty(mod, "exports", {
  get: () => exportsObj,
  set: (v) => { exportsObj = Object.assign(exportsObj, v); },
});
const sandbox = { module: mod, console, setTimeout, clearTimeout, TextEncoder, TextDecoder, document: emptyDoc };
vm.runInNewContext(src, sandbox);
const core = mod.exports;

assert.equal(typeof core.wireOwnerNew, "function", "wireOwnerNew exported");
assert.equal(typeof core.wireNewKeyDone, "function", "wireNewKeyDone exported");

function makeOption(value, profile, selected) {
  return { value, getAttribute: (n) => (n === "data-profile" ? profile : null), selected: !!selected };
}
const listeners = {};
const ownerOpts = [makeOption("admin", "", true), makeOption("sam", "Viewer", false)];
const owner = {
  value: "admin",
  selectedIndex: 0,
  options: ownerOpts,
  addEventListener: function (ev, fn) { listeners["owner:" + ev] = fn; },
};
const profOpts = [{ value: "Chat" }, { value: "Viewer" }, { value: "Admin" }];
const profile = { options: profOpts, selectedIndex: 0 };
const done = { tagName: "A", addEventListener: function () { throw new Error("Done is a link; no click override"); } };
sandbox.document = {
  getElementById: function (id) {
    if (id === "owner-select") return owner;
    if (id === "new-key-done") return done;
    return null;
  },
  querySelector: function (sel) {
    return sel.indexOf('select[name="profile"]') >= 0 ? profile : null;
  },
  querySelectorAll: function () { return []; },
};

core.wireOwnerNew();
core.wireNewKeyDone();
assert.equal(typeof listeners["owner:change"], "function", "wireOwnerNew binds change on #owner-select");

owner.selectedIndex = 1;
listeners["owner:change"]();
assert.equal(profile.selectedIndex, 1, "choosing sam selects the Viewer profile");

profile.selectedIndex = 0;
owner.selectedIndex = 0;
listeners["owner:change"]();
assert.equal(profile.selectedIndex, 0, "admin owner (no profile) keeps the current profile");

sandbox.document = emptyDoc;
core.wireOwnerNew();
core.wireNewKeyDone();

const keysTpl = fs.readFileSync(path.join(__dirname, "../templates/keys_partial.html"), "utf8");
assert.ok(keysTpl.indexOf('<a class="btn-secondary" id="new-key-done" href="/gui/api-keys"') >= 0, "Done links to the keys list");
assert.ok(keysTpl.indexOf('name="owner_new"') < 0, "free-text new-owner box removed");
assert.ok(keysTpl.indexOf('<option value="" selected>(none)</option>') >= 0, "no-account fallback option only");

console.log("keys-users.test.cjs: all checks passed");
