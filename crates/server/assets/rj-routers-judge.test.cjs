"use strict";
/* Lane L-routers-judge: template + JS pins for #1, #4, #13, #14, #21, #23, #26, #27.
   Run: node --test crates/server/assets/rj-routers-judge.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const test = require("node:test");

const appJs = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
const routersTpl = fs.readFileSync(path.join(__dirname, "..", "templates", "routers.html"), "utf8");
const decisionsTpl = fs.readFileSync(path.join(__dirname, "..", "templates", "routers_decisions.html"), "utf8");
const audioTpl = fs.readFileSync(path.join(__dirname, "..", "templates", "routers_audio.html"), "utf8");
const homeTpl = fs.readFileSync(path.join(__dirname, "..", "templates", "home.html"), "utf8");
const enhanceCss = fs.readFileSync(path.join(__dirname, "enhance.css"), "utf8");

function vmCore() {
  const cut = appJs.indexOf("module.exports = {");
  assert.ok(cut > 0, "module.exports literal present");
  const sandbox = { module: { exports: {} }, console, setTimeout, clearTimeout, TextEncoder, TextDecoder };
  vm.runInNewContext(appJs.slice(0, cut) + "\n}\n})();", sandbox);
  return sandbox.module.exports;
}

test("#1 router ZDR checkbox is a named persisted checkbox with autosave no longer skipped", () => {
  assert.ok(routersTpl.includes('name="zdr_only"'), "router zdr_only checkbox named");
  assert.ok(routersTpl.includes('name="zdr_form_present"'), "router zdr form-present marker");
  assert.ok(routersTpl.includes('data-zdr-only'), "router zdr checkbox keeps data-zdr-only hook");
  assert.ok(/<input type="checkbox" name="zdr_only"[^>]*checked/.test(routersTpl), "router zdr renders checked from config");
  const changeStart = appJs.indexOf('form.addEventListener("change", function (ev) {\n        var t = ev.target;');
  assert.ok(changeStart >= 0, "autosave change listener located");
  const seg = appJs.slice(changeStart, changeStart + 900);
  assert.ok(seg.indexOf('hasAttribute("data-zdr-only")') < 0, "autosave no longer skips data-zdr-only checkboxes");
});

test("#4 judge ZDR persistence + provider dropdown removal", () => {
  assert.ok(decisionsTpl.includes('name="judge_zdr_only"'), "judge zdr checkbox named");
  assert.ok(/name="judge_zdr_only" value="0"/.test(decisionsTpl), "judge zdr hidden 0 sentinel");
  assert.ok(/name="judge_zdr_only" value="1"/.test(decisionsTpl), "judge zdr checkbox value 1");
  assert.ok(/name="judge_zdr_only" value="1"[^>]*checked/.test(decisionsTpl), "judge zdr checked from config");
  assert.ok(decisionsTpl.indexOf('name="judge_provider"') < 0, "judge provider dropdown removed");
  assert.ok(decisionsTpl.indexOf("judge-provider-sel") < 0, "judge-provider-sel removed");
  const at = appJs.indexOf("function wireJudgePick()");
  assert.ok(at >= 0, "wireJudgePick present");
  const end = appJs.indexOf("\n  function wireNewKeyDone", at);
  const src = appJs.slice(at, end > at ? end : at + 3000);
  assert.ok(src.indexOf("provSel") < 0, "wireJudgePick has no provider select listener");
  assert.ok(src.indexOf("judge-model-sel") >= 0 && src.indexOf("data-zdr-only") >= 0, "wireJudgePick keeps model+ZDR sync");
});

test("#13 callable model name uses the lighter selected-router highlight colour", () => {
  assert.ok(routersTpl.includes('Call this router as model <code>{{ router_slug_key }}</code>'), "callable code keeps exact markup");
  assert.ok(/\.router-mode-line \+ p\.muted code\s*\{[^}]*color:\s*var\(--text-primary\)/.test(enhanceCss), "callable code highlight rule");
  assert.equal(audioTpl.match(/Call this router as <code class="router-call-model">\{\{ card\.router_key \}\}<\/code>/g).length, 3, "transcription, speech and repair slug codes highlighted");
  assert.ok(decisionsTpl.includes('Call this router as <code class="router-call-model">{{ card.key }}</code>'), "decision slug code highlighted");
  assert.ok(/\.router-call-model\s*\{[^}]*color:\s*var\(--text-primary\)/.test(enhanceCss), "shared highlight rule matches Selected router name colour");
});

test("#14 router picker select outside form, new router at top, Shadow/Live text at bottom", () => {
  const pickerAt = routersTpl.indexOf('id="router-picker"');
  const formAt = routersTpl.indexOf('id="router-form"');
  assert.ok(pickerAt >= 0, "router-picker select present");
  assert.ok(formAt >= 0 && pickerAt < formAt, "router-picker sits outside/before #router-form");
  assert.ok(/<select[^>]*id="router-picker"/.test(routersTpl), "router picker is a select");
  assert.ok(routersTpl.indexOf("{{ t.href }}") >= 0 && routersTpl.indexOf("selected") >= 0, "picker options from router_tabs");
  const newFormAt = routersTpl.indexOf('id="new-router-form"');
  assert.ok(newFormAt >= 0 && newFormAt < formAt, "new-router form moved above #router-form");
  const settingsAt = routersTpl.indexOf('aria-label="Router settings"');
  const shadowAt = routersTpl.indexOf("Shadow records this router's picks");
  assert.ok(settingsAt >= 0 && shadowAt > settingsAt, "Shadow/Live explanation moved into settings section");
  assert.ok(routersTpl.indexOf("Load balance: {{ load_profile_label }}") > settingsAt, "load balance line moved into settings section");
  assert.ok(appJs.indexOf("function wireRouterPicker") >= 0, "wireRouterPicker defined");
  assert.ok(appJs.indexOf("window.location.assign") >= 0, "router picker navigates via window.location.assign");
  assert.ok(!/<select[^>]*id="router-picker"[^>]*onchange=/.test(routersTpl), "no inline onchange (CSP)");
  assert.equal((routersTpl.match(/\{\% for t in router_tabs \%\}/g) || []).length, 2, "router_tabs used only by picker select and noscript links");
  assert.ok(/\.router-picker-row select\s*\{[^}]*min-width:\s*0[^}]*max-width:\s*100%/.test(enhanceCss), "picker narrow-screen overflow guard");
});

test("#25 homepage Live label sits immediately right of router name on one row", () => {
  assert.ok(homeTpl.includes('<div class="router-row-head"><h3>{{ r.name }}</h3><span class="mode-chip">{{ r.mode_label }}</span></div>'), "name and mode chip share one head row");
  assert.ok(/\.router-row-head\s*\{[^}]*justify-content:\s*flex-start/.test(enhanceCss), "mode chip sits next to name, not far right");
  assert.ok(/\.router-row-head\s*\{[^}]*flex-wrap:\s*wrap/.test(enhanceCss), "head row wraps on narrow screens");
});

test("#21 effort selects rendered and effort field renumber helper", () => {
  assert.ok(routersTpl.includes('name="effort_{{ card.tier_key }}_{{ line.row }}_{{ loop.index0 }}"'), "cell effort select");
  assert.ok(routersTpl.includes('name="effort_{{ card.tier_key }}_{{ line.row }}_-1"'), "blank cell effort select");
  const core = vmCore();
  assert.equal(typeof core.effortFieldName, "function", "effortFieldName exported");
  assert.equal(core.effortFieldName("SIMPLE", 2, 1), "effort_SIMPLE_2_1");
  assert.equal(core.effortFieldName("MEDIUM", 0, -1), "effort_MEDIUM_0_-1");
});

test("#23 custom model option removed from tier pickers", () => {
  assert.ok(routersTpl.indexOf("Add custom model") < 0, "templates have no Add custom model buttons");
  assert.ok(routersTpl.indexOf("cell-custom-input") < 0, "templates have no custom cell inputs");
  const core = require("./app.js");
  const opts = core.modelSelectOptionsFor("prov/current", ["prov/a"]);
  assert.ok(!opts.some((o) => o.value === "__custom__"), "modelSelectOptionsFor never emits __custom__");
  assert.ok(!appJs.includes('add("__custom__", "custom")'), "wire options never add custom sentinel");
  const w0 = appJs.indexOf("function wireModelSelects");
  const w1 = appJs.indexOf("function customModelVisible", w0);
  assert.ok(w0 >= 0 && w1 > w0, "wireModelSelects located");
  assert.ok(appJs.slice(w0, w1).indexOf("commitCustom") < 0, "wireModelSelects no longer commits custom models");
});

test("#27 judge fallback UI drops reasoning; 3-key fallback objects; function stays defined", () => {
  assert.ok(decisionsTpl.indexOf("data-fallback-reasoning") < 0, "decisions template has no reasoning select");
  assert.ok(decisionsTpl.indexOf(">Reasoning <") < 0, "decisions template has no Reasoning label");
  const core = require("./app.js");
  assert.equal(typeof core.judgeFallbackReasoning, "function", "judgeFallbackReasoning stays defined");
  assert.deepEqual(core.judgeFallbackFromOption("openrouter|org/model"), { provider: "openrouter", model: "org/model", name: "" }, "fromOption is 3-key");
  assert.deepEqual(
    core.judgeFallbackNormalize([{ provider: "openrouter", model: "org/model", name: "N", reasoning: "high" }]),
    [{ provider: "openrouter", model: "org/model", name: "N" }],
    "normalize drops reasoning key"
  );
  assert.ok(appJs.indexOf("Reasoning ") < 0 || !appJs.includes("function wireJudgeFallbacks") || appJs.slice(appJs.indexOf("function wireJudgeFallbacks"), appJs.indexOf("function wireEmbeddings")).indexOf("Reasoning ") < 0, "wireJudgeFallbacks renders no reasoning control");
  const fb = appJs.slice(appJs.indexOf("function wireJudgeFallbacks"), appJs.indexOf("function wireEmbeddings"));
  assert.ok(fb.indexOf("judge-fallback-reasoning") < 0, "no reasoning select built in JS");
  assert.ok(fb.indexOf("reasoningChange") < 0, "no reasoning change handler");
});

test("judge fallback rows: actions wrapper, per-row status with ice crystal", () => {
  assert.ok(decisionsTpl.includes('class="judge-fallback-actions"'), "template row wraps buttons in judge-fallback-actions");
  const rowAt = decisionsTpl.indexOf('class="judge-fallback-row"');
  const actionsAt = decisionsTpl.indexOf("judge-fallback-actions", rowAt);
  const testAt = decisionsTpl.indexOf("data-judge-test", rowAt);
  assert.ok(actionsAt > rowAt && testAt > actionsAt, "Test button sits inside the actions wrapper");
  assert.ok(decisionsTpl.includes('class="judge-fallback-status'), "template row has a per-row status span");
  assert.ok(!decisionsTpl.includes("judge-fallback-free"), "template row shows no free marker");
  assert.ok(decisionsTpl.includes('<svg class="cool-icon"'), "resting status uses the ice-crystal svg");
  assert.ok(decisionsTpl.includes("f.status_text") && !decisionsTpl.includes("f.free"), "template renders row status field only");
  assert.ok(/\.judge-fallback-row\s*\{[^}]*display:\s*flex[^}]*flex-wrap:\s*wrap/.test(enhanceCss), "fallback row is flex-wrap");
  assert.ok(/\.judge-fallback-actions\s*\{[^}]*flex:\s*1 0 100%/.test(enhanceCss), "actions take their own full-width line");
  assert.ok(/\.judge-fallback-model\s*\{[^}]*overflow-wrap:\s*anywhere/.test(enhanceCss), "model text wraps on the first line");
  const fb = appJs.slice(appJs.indexOf("function wireJudgeFallbacks"), appJs.indexOf("function wireEmbeddings"));
  assert.ok(fb.includes("judge-fallback-actions"), "JS rebuild wraps buttons in judge-fallback-actions");
  assert.ok(fb.includes("judge-fallback-status"), "JS rebuild preserves the status span");
  assert.ok(fb.includes("cloneNode"), "JS rebuild clones the server-rendered status markup");
});
