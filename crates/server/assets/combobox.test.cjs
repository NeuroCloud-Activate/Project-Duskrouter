"use strict";
/* Node tests for the model <select> combobox pure helpers in app.js.
   Run: node crates/server/assets/combobox.test.cjs */
const assert = require("node:assert/strict");
const core = require("./app.js");
const { modelOptionMatches, filterModelOptions, modelOptionLabel, modelSelectPick, modelEnterPick, modelComboPointerIsTap, zdrVisible } = core;

assert.equal(typeof modelOptionMatches, "function", "modelOptionMatches exported");
assert.equal(typeof filterModelOptions, "function", "filterModelOptions exported");
assert.equal(typeof modelOptionLabel, "function", "modelOptionLabel exported");
assert.equal(typeof modelSelectPick, "function", "modelSelectPick exported");

const opts = [
  { value: "prov/gpt-5", label: "GPT-5 (prov)" },
  { value: "prov/claude-sonnet", label: "Claude Sonnet" },
  { value: "__custom__", label: "Add custom model…" },
  { value: "", label: "Quick check" },
  { value: "hidden/x", label: "Hidden model", hidden: true },
  { value: "off/y", label: "Off model", disabled: true },
];

// empty query returns all offered options (hidden/disabled excluded)
assert.deepEqual(filterModelOptions(opts, "").map((o) => o.value),
  ["prov/gpt-5", "prov/claude-sonnet", "__custom__", ""], "empty query shows all offered options");
assert.deepEqual(filterModelOptions(opts, "   ").map((o) => o.value),
  ["prov/gpt-5", "prov/claude-sonnet", "__custom__", ""], "blank query shows all offered options");

// case-insensitive substring on label AND value
assert.deepEqual(filterModelOptions(opts, "gpt").map((o) => o.value), ["prov/gpt-5"], "substring matches value");
assert.deepEqual(filterModelOptions(opts, "GPT-5").map((o) => o.value), ["prov/gpt-5"], "case-insensitive label match");
assert.deepEqual(filterModelOptions(opts, "PROV/CLAUDE").map((o) => o.value), ["prov/claude-sonnet"], "case-insensitive value match");
assert.deepEqual(filterModelOptions(opts, "custom model").map((o) => o.value), ["__custom__"], "label substring match");
assert.equal(modelOptionMatches(opts[0], "GPT"), true, "matches label ci");
assert.equal(modelOptionMatches(opts[0], "prov/g"), true, "matches value ci");
assert.equal(modelOptionMatches(opts[0], "zzz"), false, "no match");
assert.equal(modelOptionMatches(opts[0], ""), true, "empty query matches");

// hidden/disabled never offered even when matching (judge provider filter)
assert.deepEqual(filterModelOptions(opts, "hidden"), [], "hidden option excluded");
assert.deepEqual(filterModelOptions(opts, "off"), [], "disabled option excluded");

// no match -> empty list (menu shows its no-matches hint)
assert.deepEqual(filterModelOptions(opts, "zzz-nope"), [], "no-match query returns empty");

// initial display text = selected option label; unknown falls back to value
assert.equal(modelOptionLabel(opts, "prov/gpt-5"), "GPT-5 (prov)", "display text is selected label");
assert.equal(modelOptionLabel(opts, ""), "Quick check", "empty-value option label shown");
assert.equal(modelOptionLabel(opts, "prov/mystery"), "prov/mystery", "unknown value falls back to value");
assert.equal(modelOptionLabel(null, null), "", "no options/value -> empty text");

// pick sync: the {value,label} pair the DOM helper applies to sel.value + input
assert.deepEqual(modelSelectPick(opts, "prov/claude-sonnet"),
  { value: "prov/claude-sonnet", label: "Claude Sonnet" }, "pick resolves value+label");
assert.equal(modelSelectPick(opts, "nope"), null, "pick of unknown value refused (select untouched)");
assert.equal(modelSelectPick(opts, "__custom__").label, "Add custom model…",
  "__custom__ pick keeps sentinel value for the reveal handler");

// Enter-pick: first real match for the typed query (no arrow nav needed)
assert.equal(typeof modelEnterPick, "function", "modelEnterPick exported");
assert.deepEqual(modelEnterPick(opts, "gpt"), { value: "prov/gpt-5", label: "GPT-5 (prov)" }, "Enter picks first gpt match");
assert.deepEqual(modelEnterPick(opts, "claude"), { value: "prov/claude-sonnet", label: "Claude Sonnet" }, "Enter picks first claude match");
assert.deepEqual(modelEnterPick(opts, "  GPT-5  "), { value: "prov/gpt-5", label: "GPT-5 (prov)" }, "Enter query trimmed + case-insensitive");
assert.equal(modelEnterPick(opts, ""), null, "blank Enter query -> null");
assert.equal(modelEnterPick(opts, "   "), null, "whitespace Enter query -> null");
assert.equal(modelEnterPick(opts, null), null, "null Enter query -> null");
assert.equal(modelEnterPick(opts, "zzz-nope"), null, "no-match Enter query -> null");
assert.equal(modelEnterPick(opts, "custom model"), null, "sentinel-only match (__custom__) -> null");
assert.equal(modelEnterPick([{ value: "__none__", label: "None" }, { value: "prov/gpt-5", label: "GPT-5 (prov)" }], "__none__"), null, "sentinel-only match (__none__) -> null");
assert.equal(modelEnterPick(opts, "hidden"), null, "hidden/disabled-only match -> null");
assert.equal(modelEnterPick(opts, "off model"), null, "hidden/disabled-only match -> null");

// wiring: combobox covers exactly the model selects; native select stays the field
const fs = require("node:fs");
const path = require("node:path");
const appJs = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
const w0 = appJs.indexOf("function wireModelComboboxes");
assert.ok(w0 >= 0, "wireModelComboboxes defined");
const seg = appJs.slice(w0, w0 + 400);
assert.ok(seg.indexOf("select.model-select") >= 0, "covers router model-selects");
assert.ok(seg.indexOf("judge-model-sel") >= 0, "covers judge model select");
assert.ok(seg.indexOf("test_model_pick") >= 0, "covers wizard test model select");
assert.ok(seg.indexOf("judge-provider-sel") < 0, "non-model selects stay native");
assert.ok(appJs.indexOf("data-combobox") >= 0, "idempotent guard attribute used");
assert.ok(appJs.indexOf('dispatchEvent(new Event("change", { bubbles: true }))') >= 0,
  "pick dispatches bubbling change on the select");
assert.ok(appJs.indexOf("wireModelComboboxes(document)") >= 0, "wired on DOMContentLoaded");
assert.ok(appJs.indexOf("wireModelComboboxes(wireRoot)") >= 0, "re-wired after htmx swaps");
assert.ok(appJs.indexOf("wireModelComboboxes(fresh)") >= 0, "re-wired after autosave replaceFresh");
const css = fs.readFileSync(path.join(__dirname, "enhance.css"), "utf8");
assert.ok(/\.model-combo\s*\{[^}]*position:\s*relative/.test(css), "combo wrapper positioned for menu");
assert.ok(/\.model-combo-menu\s*\{[^}]*position:\s*absolute/.test(css), "menu drops under input");
assert.ok(/\.model-select-native\s*\{/.test(css), "native select hidden accessibly, kept in form");
assert.equal(typeof modelComboPointerIsTap, "function", "modelComboPointerIsTap exported");
assert.equal(modelComboPointerIsTap(100, 100, 100, 100), true, "tap: no-move tap true");
assert.equal(modelComboPointerIsTap(100, 100, 105, 108), true, "tap: small jitter true");
assert.equal(modelComboPointerIsTap(100, 100, 100, 111), false, "tap: >10px vertical false");
assert.equal(modelComboPointerIsTap(100, 100, 111, 100), false, "tap: >10px horizontal false");
assert.ok(!/addEventListener\("pointerdown"[^)]*pick\(o\.value\)/.test(appJs), "no pointerdown pick");
assert.ok(appJs.indexOf("pointerup") >= 0 && appJs.indexOf("modelComboPointerIsTap") >= 0 && appJs.indexOf("pointercancel") >= 0, "pointerup+helper+pointercancel used");
assert.ok(/\.model-combo-menu\s*\{[^}]*-webkit-overflow-scrolling:\s*touch/.test(css) && /\.model-combo-menu\s*\{[^}]*overscroll-behavior:\s*contain/.test(css) && /\.model-combo-menu\s*\{[^}]*touch-action:\s*pan-y/.test(css), "css menu touch scrolling");
assert.ok(/\.model-combo-option\s*\{[^}]*user-select:\s*none/.test(css) && /\.model-combo-option\s*\{[^}]*touch-action:\s*pan-y/.test(css), "css option touch rules");

assert.ok(appJs.indexOf("fit: fitMenu") >= 0, "fit hook stored on each combo");
assert.ok((appJs.match(/function refitCombos/g) || []).length === 1, "one shared refitCombos for viewport changes");
assert.ok(appJs.indexOf('addEventListener("resize", refitCombos)') >= 0, "shared window resize refit wired");
assert.ok(appJs.indexOf("addEventListener(\"scroll\", refitCombos)") >= 0, "shared visualViewport scroll refit wired");
assert.ok(appJs.indexOf('addEventListener("resize", onVpResize)') < 0 && appJs.indexOf("function onVpResize") < 0, "no per-combo resize listener leaks on swap");

// Review fixes: monotonic uid (no reuse after middle-combo prune),
// 80px menu floor, blur epoch guarding the deferred focusout.
assert.ok(appJs.indexOf("wireModelComboboxes._uid") >= 0 && appJs.indexOf('"mc" + modelCombos.length') < 0, "monotonic combo uid counter (no id reuse after prune)");
assert.ok(appJs.indexOf("Math.max(80, Math.floor(avail))") >= 0 && appJs.indexOf("Math.max(120, Math.floor(avail))") < 0, "fitMenu floor is 80px, not 120px");
assert.ok(/var blurSeq = 0;/.test(appJs) && /blurSeq\+\+/.test(appJs) && /if \(seq !== blurSeq\) return;/.test(appJs), "blur timer guarded by epoch token");
assert.ok(/ae === document\.body/.test(appJs) && /touch interaction: keep menu open/.test(appJs), "touch keep-open (activeElement body) intact");

// Touch/keyboard bug fixes: stale-value autosave + implicit submit + click-through.
// 1. Autosave change listener skips the combobox search input (right after null guard).
assert.ok(appJs.indexOf('if (!t || !t.tagName) return;\n        if (t.hasAttribute && t.hasAttribute("data-model-combo-search")) return;') >= 0 && appJs.indexOf('if (t.hasAttribute && t.hasAttribute("data-custom-model-input")) return;\n        if (!t.name) return;\n        if (t.tagName === "SELECT" && t.value === "__custom__") return;') >= 0 && appJs.indexOf('if (t.tagName === "SELECT" && t.value === "__custom__") return;\n        if (t.type === "password")') >= 0, "change listener returns early for combo search, custom input, and __custom__ sentinel");
// 2. Enter in combo search ALWAYS preventDefault (no implicit submit) and falls back to first match.
assert.ok(/ev\.key === "Enter"\) \{\s*ev\.preventDefault\(\);/.test(appJs), "Enter always preventDefault in combo search");
assert.ok(appJs.indexOf("modelEnterPick(comboOptions(), q)") >= 0, "Enter fallback uses modelEnterPick");
assert.ok(appJs.indexOf('modelOptionLabel(comboOptions(), sel.value)') >= 0, "Enter fallback compares against current label");
// 3. Touch pointerup pick defers close so the synthetic click lands on the row, epoch-guarded.
assert.ok(appJs.indexOf("pick(o.value, 300)") >= 0, "pointerup pick defers close by 300ms");
assert.ok(appJs.indexOf("function pick(value, deferCloseMs)") >= 0, "pick accepts deferCloseMs");
assert.ok(/window\.setTimeout\(function \(\) \{ if \(seq !== menuSeq\) return; closeMenu\(\); \}/.test(appJs), "delayed closeMenu via setTimeout guarded by menu epoch");
assert.ok(/var menuSeq = 0;/.test(appJs) && /menuSeq\+\+/.test(appJs), "menu epoch incremented on open/render");

// 4. Real-browser stale-value fixes: focusout/change guards + no duplicate save.
{
  const f0 = appJs.indexOf('form.addEventListener("focusout"');
  const f1 = f0 >= 0 ? appJs.indexOf("});", f0 + 300) : -1;
  const foc = f0 >= 0 && f1 > f0 ? appJs.slice(f0, f1) : "";
  assert.ok(foc.indexOf('t.tagName !== "INPUT"') >= 0 && foc.indexOf('t.tagName !== "SELECT"') >= 0 && foc.indexOf('t.tagName !== "TEXTAREA"') >= 0, "focusout restricts to INPUT/SELECT/TEXTAREA");
  assert.ok(foc.indexOf('t.closest(".model-combo")') >= 0, "focusout skips .model-combo (incl. synthetic SPAN wrapper target)");

  const c0 = appJs.indexOf('form.addEventListener("change", function (ev) {');
  const cseg = c0 >= 0 ? appJs.slice(c0, c0 + 1200) : "";
  assert.ok(cseg.indexOf('t.tagName === "SELECT" && t.value === "__custom__"') >= 0, "form change listener skips SELECT __custom__ sentinel (not __none__)");

  const m0 = appJs.indexOf("function wireModelSelects");
  const m1 = m0 >= 0 ? appJs.indexOf("function customModelVisible", m0) : -1;
  const mseg = m0 >= 0 && m1 > m0 ? appJs.slice(m0, m1) : "";
  const selChange0 = mseg.indexOf('sel.addEventListener("change"');
  const selChange1 = selChange0 >= 0 ? mseg.indexOf("});", selChange0) : -1;
  const firstChange = selChange0 >= 0 && selChange1 > selChange0 ? mseg.slice(selChange0, selChange1) : "";
  assert.ok(firstChange.indexOf('if (sel.value === "__custom__") return;') >= 0, "wireModelSelects first change listener keeps __custom__ early return");
  assert.ok(firstChange.indexOf("autosaveFormNow(f)") < 0, "wireModelSelects first change listener no longer calls autosaveFormNow(f) (form change listener saves)");
  const cc0 = mseg.indexOf("function commitCustom");
  const ccSeg = cc0 >= 0 ? mseg.slice(cc0, mseg.indexOf("inp.addEventListener(", cc0)) : "";
  assert.ok(ccSeg.indexOf("autosaveFormNow(f)") >= 0, "commitCustom still calls autosaveFormNow(f) directly (programmatic set, no change event)");
}

// 5. Reviewer defects: fresh-form audio wiring, custom-commit single
// save + combo label sync, cross-form revision adoption.
{
  // (1) drReloadForm replaces the form with a fresh copy; its wiring
  // list must wire audio chains before model comboboxes (same order as
  // DOMContentLoaded), or the replaced Transcription form loses its
  // add/move/remove wiring entirely.
  const r0 = appJs.indexOf("function drReloadForm");
  const rseg = r0 >= 0 ? appJs.slice(r0, r0 + 9000) : "";
  assert.ok(rseg.indexOf("wireAudioChains(fresh)") >= 0, "drReloadForm wires audio chains on the fresh form");
  assert.ok(rseg.indexOf("wireAudioChains(fresh)") >= 0 && rseg.indexOf("wireAudioChains(fresh)") < rseg.indexOf("wireModelComboboxes(fresh)"), "drReloadForm wires audio chains before model comboboxes");

  // (2) Custom input is marked and skipped by every form-level
  // autosave handler, so its blur/Enter commits exactly once via
  // commitCustom. Dedupe on last committed value; label sync to the
  // sibling combo search input after commit.
  assert.ok(appJs.indexOf('inp.setAttribute("data-custom-model-input", "1")') >= 0, "custom input marked data-custom-model-input");
  assert.ok(appJs.indexOf('t.hasAttribute && t.hasAttribute("data-custom-model-input")') >= 0, "form handlers skip the custom model input");
  const nav = appJs.match(/data-custom-model-input/g) || [];
  assert.ok(nav.length >= 4, "custom input skipped in change/input/keydown/focusout handlers");
  const m0b = appJs.indexOf("function wireModelSelects");
  const m1b = m0b >= 0 ? appJs.indexOf("function customModelVisible", m0b) : -1;
  const msegB = m0b >= 0 && m1b > m0b ? appJs.slice(m0b, m1b) : "";
  const cc0b = msegB.indexOf("function commitCustom");
  const ccSegB = cc0b >= 0 ? msegB.slice(cc0b, msegB.indexOf("inp.addEventListener(", cc0b)) : "";
  assert.ok(ccSegB.indexOf('inp.getAttribute("data-custom-last") === v') >= 0, "commitCustom dedupes on last committed value (Enter then blur saves once)");
  assert.ok(ccSegB.indexOf('.querySelector(".model-combo-input")') >= 0, "commitCustom finds sibling combo search input");
  assert.ok(/\.value\s*=\s*modelOptionLabel\(/.test(ccSegB), "commitCustom syncs combo label via modelOptionLabel");

  // (3) A successful autosave carrying a new revision adopts it for
  // sibling autosave forms in the same document (revision only,
  // never field values), so a later edit in another form on this
  // page does not post the stale page-load revision.
  const d0 = appJs.indexOf("function drSetRev");
  const dseg = d0 >= 0 ? appJs.slice(d0, d0 + 800) : "";
  assert.ok(dseg.indexOf("drAdoptRevForSiblings") >= 0, "drSetRev adopts the revision for sibling autosave forms");
  assert.ok(appJs.indexOf('document.querySelectorAll("form[data-autosave]")') >= 0, "sibling adoption iterates document autosave forms");
  assert.ok(appJs.indexOf("sib === form") >= 0, "sibling adoption skips the saved form itself");
}

// I6: pure ZDR/private filter — private options + current stay, rest go.
{
  assert.equal(typeof zdrVisible, "function", "zdrVisible exported");
  const zopts = [
    { value: "pub/a", label: "Pub A" },
    { value: "priv/b", label: "Priv B", zdrPrivate: true },
    { value: "pub/c", label: "Pub C" },
    { value: "priv/d", label: "Priv D", zdrPrivate: true },
  ];
  assert.deepEqual(zdrVisible(zopts, false, "pub/a").map((o) => o.value),
    ["pub/a", "priv/b", "pub/c", "priv/d"], "zdrOnly off keeps every option");
  assert.deepEqual(zdrVisible(zopts, true, "pub/a").map((o) => o.value),
    ["pub/a", "priv/b", "priv/d"], "zdrOnly on keeps private + current");
  assert.deepEqual(zdrVisible(zopts, true, "priv/b").map((o) => o.value),
    ["priv/b", "priv/d"], "zdrOnly on hides non-private non-current");
  assert.deepEqual(zdrVisible(zopts, true, "").map((o) => o.value),
    ["priv/b", "priv/d"], "zdrOnly on with no current keeps only private");
  assert.ok(appJs.indexOf("zdrVisible(comboOptions()") >= 0, "combobox render applies zdrVisible");
  assert.ok(appJs.indexOf('data-zdr-only') >= 0, "view-only checkbox wired");
  assert.ok(appJs.indexOf('hasAttribute("data-zdr-only")') >= 0, "autosave skips view-only checkbox");
}

console.log("combobox.test.cjs: all checks passed");
