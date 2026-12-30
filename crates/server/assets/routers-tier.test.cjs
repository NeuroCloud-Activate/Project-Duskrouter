"use strict";
/* Node tests for router tier renumber helpers in app.js (no DOM needed).
Run: node crates/server/assets/routers-tier.test.cjs */
const assert = require("node:assert/strict");
const core = require("./app.js");
const fs = require("node:fs");
const path = require("node:path");

assert.equal(typeof core.tierKeyFromAttrs, "function", "tierKeyFromAttrs exported");
assert.equal(typeof core.tierKeyFromLineName, "function", "tierKeyFromLineName exported");
assert.equal(typeof core.tierOpValue, "function", "tierOpValue exported");
assert.equal(typeof core.cellCustomInputName, "function", "cellCustomInputName exported");
assert.equal(typeof core.customcellOpValue, "function", "customcellOpValue exported");
assert.equal(typeof core.tierLineInputName, "function", "tierLineInputName exported");

assert.equal(core.tierKeyFromAttrs("SIMPLE", ""), "SIMPLE", "data-tier wins");
assert.equal(core.tierKeyFromAttrs("", "tier:SIMPLE"), "SIMPLE", "data-row-open tier: fallback");
assert.equal(core.tierKeyFromAttrs("MEDIUM", "tier:SIMPLE"), "MEDIUM", "data-tier preferred over data-row-open");
assert.equal(core.tierKeyFromAttrs("", "rules-thresholds"), "", "non-tier row-open gives empty");
assert.equal(core.tierKeyFromAttrs("", ""), "", "empty attrs give empty");

assert.equal(core.tierKeyFromLineName("line.SIMPLE.0"), "SIMPLE", "line.SIMPLE.0 fallback");
assert.equal(core.tierKeyFromLineName("line.REASONING.12"), "REASONING", "line.REASONING.12 fallback");
assert.equal(core.tierKeyFromLineName(""), "", "empty line name gives empty");

assert.equal(core.tierLineInputName("SIMPLE", 1), "line.SIMPLE.1", "line name at row 1");
assert.equal(core.tierOpValue("up", "SIMPLE", 1), "up:SIMPLE:1", "up op value");
assert.equal(core.tierOpValue("down", "SIMPLE", 1), "down:SIMPLE:1", "down op value");
assert.equal(core.tierOpValue("remove", "SIMPLE", 1), "remove:SIMPLE:1", "remove op value");
assert.equal(core.tierOpValue("removecell", "SIMPLE", 1, 0), "removecell:SIMPLE:1:0", "removecell op value");
assert.equal(core.cellCustomInputName("SIMPLE", 1, 0), "cell_custom_SIMPLE_1_0", "custom cell input name");
assert.equal(core.customcellOpValue("SIMPLE", 1, 0), "customcell:SIMPLE:1:0", "customcell op value");

for (const v of [
  core.tierLineInputName("SIMPLE", 1),
  core.tierOpValue("up", "SIMPLE", 1),
  core.tierOpValue("remove", "SIMPLE", 1),
  core.tierOpValue("removecell", "SIMPLE", 1, 0),
  core.cellCustomInputName("SIMPLE", 1, 0),
  core.customcellOpValue("SIMPLE", 1, 0),
]) {
  assert.ok(v.indexOf("..") < 0 && v.indexOf("::") < 0, "never empty-tier value: " + v);
}

const appJs = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
assert.ok(appJs.indexOf('[data-row-open^="tier:"]') >= 0, "tierNameOf uses data-row-open fallback");
assert.ok(appJs.indexOf("tierKeyFromLineName") >= 0, "tierNameOf uses line-name fallback");
assert.ok(appJs.indexOf("cell_custom_") >= 0, "renumber touches cell_custom inputs");
assert.ok(appJs.indexOf("customcell:") >= 0, "renumber touches customcell buttons");
assert.ok(appJs.indexOf('[data-grid-scroll]') >= 0, "wireGrid detects scroll mode");
assert.ok(appJs.indexOf("isScrollGrid") >= 0, "scroll-mode flag present");

const routersTpl = fs.readFileSync(path.join(__dirname, "..", "templates", "routers.html"), "utf8");
assert.ok(routersTpl.indexOf('data-tier="{{ card.tier_key }}"') >= 0, "tier details carries data-tier");
assert.ok(routersTpl.indexOf('data-row-open="tier:{{ card.tier_key }}"') >= 0, "tier details keeps data-row-open");

const modelsTpl = fs.readFileSync(path.join(__dirname, "..", "templates", "models.html"), "utf8");
assert.equal((modelsTpl.match(/data-grid-scroll/g) || []).length, 1, "exactly one scroll wrapper on Models (catalog grid)");
assert.equal((modelsTpl.match(/class="grid-wrap"/g) || []).length, 1, "grid-wrap count kept");
const decisionsTpl = fs.readFileSync(path.join(__dirname, "..", "templates", "routers_decisions.html"), "utf8");
assert.equal((decisionsTpl.match(/data-grid-scroll/g) || []).length, 1, "judge-models grid keeps its scroll wrapper on Decisions");

const css = fs.readFileSync(path.join(__dirname, "enhance.css"), "utf8");
assert.ok(/\.grid-wrap\[data-grid-scroll\][^{]*\{[^}]*overflow-x:\s*auto/.test(css), "scroll-mode overflow-x:auto rule");
assert.ok(/\.app-shell\.frame-390 \.grid-wrap\[data-grid-scroll\]/.test(css), "frame-390 scroll mirror");

console.log("routers-tier.test.cjs: all assertions passed");
