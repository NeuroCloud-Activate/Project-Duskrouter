"use strict";
/* Behaviour test: nameless audio UI pickers must not trigger autosave.
   The "Add model" select (select.model-select[data-audio-add]) carries no
   name and is never serialized in the form body; the hidden audio_chain
   input carries the value and must still save when its change fires
   (writeList path). Custom-ref audio control is gone (B-embedding slice).
   Run: node crates/server/assets/audio-wiring.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require(path.join(process.env.TEMP, "opencode", "grid-harness", "node_modules", "jsdom"));
const SRC = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function audioForm() {
  return '<form method="post" action="/gui/routers/audio-chains" id="transcription-audio-form" data-autosave data-config-revision="r1">' +
    '<input type="hidden" name="config_revision" value="r1">' +
    '<input type="hidden" name="_csrf" value="t">' +
    '<input type="hidden" name="audio_mode" value="transcription">' +
    '<input type="hidden" name="audio_chain" value="[]">' +
    '<p><span data-autosave-status>All saved</span></p>' +
    '<select class="model-select" data-audio-add><option value="">Add model</option><option value="prov/m1">M1</option></select>' +
    '<button type="button" data-audio-add-btn id="transcription-audio-add-btn">Add model</button>' +

    '<button type="submit">Save</button></form>';
}

function makePage(fetchImpl) {
  const dom = new JSDOM(
    '<!DOCTYPE html><html><head><meta name="csrf-token" content="t"></head><body><div id="live-region"></div>' + audioForm() + "</body></html>",
    { url: "http://127.0.0.1/gui/routers?tab=audio", runScripts: "outside-only" }
  );
  const w = dom.window;
  w.fetch = fetchImpl;
  w.eval(SRC);
  w.document.dispatchEvent(new w.Event("DOMContentLoaded", { bubbles: true }));
  return { w: w, doc: w.document };
}
function fire(w, el, type, props) {
  const Ctor = type === "keydown" ? w.KeyboardEvent : w.Event;
  const ev = new Ctor(type, Object.assign({ bubbles: true, cancelable: true }, props || {}));
  el.dispatchEvent(ev);
  return ev;
}

(async () => {
  const mkFetch = (c) => async function (url, opts) {
    if (opts && opts.method === "POST") c.posts++;
    return { status: 200, text: async () => '{"ok":true,"msg":"Saved","rev":"r2"}' };
  };

  // T1: nameless Add-model select change must not autosave.
  {
    const c = { posts: 0 };
    const { w, doc } = makePage(mkFetch(c));
    const sel = doc.querySelector("select[data-audio-add]");
    assert.ok(sel && !sel.name, "T1 setup: add-model select is nameless");
    sel.value = "prov/m1";
    fire(w, sel, "change");
    await sleep(400);
    assert.equal(c.posts, 0, "T1: picking in nameless add-model select fires no autosave POST");
    console.log("T1 ok (nameless select change: no save)");
  }

  // T2: Custom-ref audio control gone; nameless controls still never save.
  {
    const c = { posts: 0 };
    const { w, doc } = makePage(mkFetch(c));
    const inp = doc.querySelector("input[data-audio-custom]");
    assert.ok(!inp, "T2: no data-audio-custom control remains");
    assert.ok(SRC.indexOf("[data-audio-custom]") < 0, "T2: app.js has no custom-audio selector");
    const sel = doc.querySelector("select[data-audio-add]");
    sel.value = "prov/m1";
    fire(w, sel, "input");
    fire(w, sel, "keydown", { key: "Enter" });
    fire(w, sel, "focusout");
    await sleep(850);
    assert.equal(c.posts, 0, "T2: nameless add-model still fires no autosave POST");
    console.log("T2 ok (no custom control; nameless add: no save)");
  }

  // T3: hidden audio_chain (named) change still saves (writeList path).
  {
    const c = { posts: 0 };
    const { w, doc } = makePage(mkFetch(c));
    const hidden = doc.querySelector("input[name='audio_chain']");
    assert.ok(hidden && hidden.name === "audio_chain", "T3 setup: hidden audio_chain is named");
    hidden.value = '["prov/m1"]';
    fire(w, hidden, "change");
    await sleep(900);
    assert.equal(c.posts, 1, "T3: named audio_chain change still saves");
    console.log("T3 ok (named hidden saves)");
  }

  // T4: source guards present in all four wireAutosave listeners.
  {
    const w0 = SRC.indexOf("function wireAutosave");
    const seg = w0 >= 0 ? SRC.slice(w0, w0 + 9000) : "";
    const listeners = ["change", "input", "keydown", "focusout"];
    for (const ev of listeners) {
      assert.ok(seg.indexOf('form.addEventListener("' + ev + '"') >= 0, "T4: wireAutosave has " + ev + " listener");
    }
    const nameless = (seg.match(/!\s*t\.name\b/g) || []).length;
    assert.ok(nameless >= 4, "T4: nameless-control guard (!t.name) present in all four listeners, found " + nameless);
    console.log("T4 ok (source guards in all four listeners)");
  }

  // T5: repair quality-test form reveals its status section on click
  // and disables the submit button on submit (no navigation involved:
  // events are dispatched directly).
  {
    const qform =
      '<form method="post" action="/gui/routers/repair-quality-test" class="repair-quality-form">' +
      '<input type="hidden" name="_csrf" value="t">' +
      '<input type="hidden" name="repair_model" value="prov/m1">' +
      '<button type="submit" class="btn-secondary">Run repair quality test</button>' +
      '<p class="repair-quality-status" data-repair-quality-status hidden role="status"><span>Running repair quality test…</span></p></form>';
    const dom = new JSDOM(
      '<!DOCTYPE html><html><head><meta name="csrf-token" content="t"></head><body><div id="live-region"></div>' + qform + "</body></html>",
      { url: "http://127.0.0.1/gui/routers?tab=audio", runScripts: "outside-only" }
    );
    const w = dom.window;
    w.fetch = mkFetch({ posts: 0 });
    w.eval(SRC);
    w.document.dispatchEvent(new w.Event("DOMContentLoaded", { bubbles: true }));
    const doc = w.document;
    const status = doc.querySelector("[data-repair-quality-status]");
    const btn = doc.querySelector("form.repair-quality-form button[type='submit']");
    assert.ok(status && btn, "T5 setup: quality form, status section, and button present");
    assert.equal(status.hidden, true, "T5 setup: status starts hidden");
    fire(w, btn, "click");
    assert.equal(status.hidden, false, "T5: click reveals the status section");
    assert.equal(btn.disabled, false, "T5: click alone does not disable (submit still proceeds)");
    fire(w, doc.querySelector("form.repair-quality-form"), "submit");
    assert.equal(btn.disabled, true, "T5: submit disables the button (no double-clicks)");
    console.log("T5 ok (quality-test status reveals on click, button disables on submit)");
  }

  // T6: speech chain rows rendered with data-voice-conns get a per-row
  // voice input for elevenlabs refs, and row rebuilds preserve values.
  {
    const formHtml =
      '<form method="post" action="/gui/routers/audio-chains" id="speech-audio-form" data-autosave data-audio-chain data-voice-conns="elevenlabs" data-config-revision="r1">' +
      '<input type="hidden" name="config_revision" value="r1">' +
      '<input type="hidden" name="_csrf" value="t">' +
      '<input type="hidden" name="audio_mode" value="speech">' +
      '<input type="hidden" name="audio_chain" value=\'["elevenlabs/tts-1","openai/tts-1"]\'>' +
      '<p><span data-autosave-status>All saved</span></p>' +
      '<ol class="audio-chain-list">' +
      '<li class="audio-chain-row" data-audio-ref="elevenlabs/tts-1" data-audio-group=\'["elevenlabs/tts-1"]\'><span class="audio-chain-num">1.</span> <span class="audio-chain-label">elevenlabs/tts-1</span><label class="audio-chain-voice">Voice <input type="text" name="speech_voice:elevenlabs/tts-1" value="savedVoice"></label><span class="audio-chain-actions"><button type="button" class="btn-icon" data-audio-move="up" disabled>↑</button> <button type="button" class="btn-icon" data-audio-move="down">↓</button> <button type="button" class="btn-icon" data-audio-remove>×</button></span></li>' +
      '<li class="audio-chain-row" data-audio-ref="openai/tts-1" data-audio-group=\'["openai/tts-1"]\'><span class="audio-chain-num">2.</span> <span class="audio-chain-label">openai/tts-1</span><span class="audio-chain-actions"><button type="button" class="btn-icon" data-audio-move="up">↑</button> <button type="button" class="btn-icon" data-audio-move="down" disabled>↓</button> <button type="button" class="btn-icon" data-audio-remove>×</button></span></li>' +
      '</ol>' +
      '<select class="model-select" data-audio-add><option value="">Add model</option><option value="elevenlabs/new-tts">E</option><option value="openai/new-tts">O</option></select>' +
      '<button type="button" data-audio-add-btn>Add model</button></form>';
    const dom = new JSDOM(
      '<!DOCTYPE html><html><head><meta name="csrf-token" content="t"></head><body><div id="live-region"></div>' + formHtml + "</body></html>",
      { url: "http://127.0.0.1/gui/routers?tab=audio", runScripts: "outside-only" }
    );
    const w = dom.window;
    w.fetch = mkFetch({ posts: 0 });
    w.eval(SRC);
    w.document.dispatchEvent(new w.Event("DOMContentLoaded", { bubbles: true }));
    const doc = w.document;
    const form = doc.querySelector("#speech-audio-form");
    const sel = form.querySelector("select[data-audio-add]");
    const addBtn = form.querySelector("[data-audio-add-btn]");
    sel.value = "elevenlabs/new-tts";
    fire(w, addBtn, "click");
    await sleep(20);
    assert.ok(form.querySelector('input[name="speech_voice:elevenlabs/new-tts"]'), "T6: new elevenlabs row gets a voice input");
    assert.equal(form.querySelector('input[name="speech_voice:elevenlabs/tts-1"]').value, "savedVoice", "T6: existing voice value survives row rebuild");
    sel.value = "openai/new-tts";
    fire(w, addBtn, "click");
    await sleep(20);
    assert.equal(form.querySelector('input[name="speech_voice:openai/new-tts"]'), null, "T6: non-elevenlabs row gets no voice input");
    assert.equal(form.querySelector('input[name="speech_voice:elevenlabs/tts-1"]').value, "savedVoice", "T6: voice value preserved after second add");
    assert.ok(form.querySelector('input[name="speech_voice:elevenlabs/new-tts"]'), "T6: first added row keeps its voice input");
    await sleep(700);
    console.log("T6 ok (voice inputs created/preserved on rebuild)");
  }

  console.log("audio-wiring.test.cjs: all checks passed");
})().catch(function (e) {
  console.error(e && e.stack ? e.stack : e);
  process.exit(1);
});
