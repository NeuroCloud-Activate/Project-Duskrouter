"use strict";
/* Node source-slice tests for Routers tier structural actions (no DOM).
Run: node crates/server/assets/router-structural.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const appJs = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");

function slice(startMarker, endMarker) {
  const a = appJs.indexOf(startMarker);
  assert.ok(a >= 0, "slice start present: " + startMarker);
  const b = appJs.indexOf(endMarker, a);
  assert.ok(b > a, "slice end present after: " + startMarker);
  return appJs.slice(a, b);
}

// 1. renumberLineInputs also renumbers addcell buttons.
const renumber = slice("function renumberLineInputs", "\n  function autosaveFormNow");
assert.ok(renumber.indexOf("addcell:") >= 0, "renumber covers addcell buttons");
assert.ok(renumber.indexOf('tierOpValue("addcell", t2, idx)') >= 0, "addcell renumber uses tierOpValue");

// 2. Structural POST builds body via autosaveBody, posts op, ensures revision.
const wire = slice("function wireTierActions", "\n  function moveRow");
assert.ok(wire.indexOf("autosaveBody(liveForm)") >= 0, "runStructural uses autosaveBody");
assert.ok(wire.indexOf("new FormData(liveForm)") < 0, "runStructural does not use raw FormData");
assert.ok(wire.indexOf('body.set("op", v)') >= 0, "runStructural sets op on body");

// 3. JSON success reloads in revert mode + adopts j.rev.
assert.ok(wire.indexOf('drReloadForm(liveForm2, { mode: "revert" })') >= 0, "structural reload uses revert mode");
assert.ok(wire.indexOf("drSetRev(liveForm2, j.rev)") >= 0, "structural success adopts j.rev");

// 4. In-flight guard around structural/preview ops.
assert.ok(wire.indexOf("drTierInFlight") >= 0, "in-flight guard present in wireTierActions");
assert.ok(wire.indexOf("drTierInFlight = true") >= 0, "guard set on dispatch");
assert.ok(wire.indexOf("drTierInFlight = false") >= 0, "guard cleared on completion paths");

// 5. Inline tier error helper exists, uses field-error, no autosave-status attr.
assert.ok(appJs.indexOf("function showTierInlineError") >= 0, "showTierInlineError defined");
const helper = slice("function showTierInlineError", "\n  // autosave2: per-page revision");
assert.ok(helper.indexOf("field-error") >= 0, "inline error uses field-error class");
assert.ok(helper.indexOf("data-autosave-status") < 0, "inline error carries no data-autosave-status");
assert.ok(helper.indexOf("data-tier-inline-error") >= 0, "inline error tagged for clearing");
assert.ok(appJs.indexOf("function clearTierInlineError") >= 0, "clearTierInlineError defined");

// 6. runStructural validates first and aborts on validation error.
assert.ok(wire.indexOf("autosaveValidate(liveForm)") >= 0, "runStructural validates live form before POST");
assert.ok(wire.indexOf("showTierInlineError") >= 0, "structural validation failure shows inline error");

// 7. Failed folded saves never fire the pending structural action, and the
// fail callback fires via dropAfterFold so guards set before folding
// (drTierInFlight) are released on every failure path.
const run = slice("function autosaveRun", "\n  function wireAutosave");
const errAt = run.indexOf("var err = autosaveValidate(form);");
assert.ok(errAt >= 0, "autosaveRun validation present");
const failBranch = run.slice(errAt, run.indexOf("q.running = true;", errAt));
assert.ok(failBranch.indexOf("dropAfterFold(q)") >= 0, "validation failure drops fold via dropAfterFold");
assert.ok(failBranch.indexOf("cb0()") < 0, "validation failure does not invoke structural action");

const netAt = run.indexOf("}).catch(function () {", run.indexOf("res.status >= 200"));
assert.ok(netAt >= 0, "network catch present");
const netBranch = run.slice(netAt);
assert.ok(netBranch.indexOf("dropAfterFold(q)") >= 0, "network failure drops fold via dropAfterFold");
assert.ok(netBranch.indexOf("cb2()") < 0, "network failure does not invoke structural action");

const elseAt = run.indexOf("} else {", run.indexOf("res.status >= 200 && res.status < 300"));
const elseBranch = run.slice(elseAt, run.indexOf("if (saveOk && q.afterFold", elseAt));
assert.ok(elseBranch.indexOf("showTierInlineError") >= 0, "4xx/5xx autosave error shows inline tier error");
const dispatchAt = run.indexOf("cb1", elseAt);
const dispatchBranch = run.slice(Math.max(0, dispatchAt - 300), dispatchAt + 400);
assert.ok(dispatchBranch.indexOf("saveOk && q.afterFold") >= 0, "structural dispatch gated on save success");
assert.ok(dispatchBranch.indexOf("q.afterFoldFail = null") >= 0, "successful fold clears fail callback");

// 7b. Every autosaveRun failure path drops via dropAfterFold; the only bare
// `q.afterFold = null` left is the success dispatch clear.
assert.ok(run.indexOf("dropAfterFold(q)") >= 0, "autosaveRun uses dropAfterFold");
assert.equal(run.split("q.afterFold = null").length - 1, 1, "only success dispatch clears afterFold directly; failures use dropAfterFold");
assert.ok(run.indexOf("else if (!saveOk) dropAfterFold(q)") >= 0, "non-2xx failure drops fold via helper");
const retriedAt = run.indexOf("if (opts.retried)");
assert.ok(retriedAt >= 0 && run.slice(retriedAt, retriedAt + 140).indexOf("dropAfterFold(q)") >= 0, "retried 409 drops fold via helper");

// 9. drFoldPending accepts a fail callback and stores it alongside afterFold.
const fold = slice("function drFoldPending", "\n  function drReloadForm");
assert.ok(fold.indexOf("function drFoldPending(form, then, onFail)") >= 0, "drFoldPending signature takes onFail");
assert.ok(fold.indexOf("q.afterFoldFail = onFail || null") >= 0, "drFoldPending stores fail callback");
assert.ok(fold.indexOf("function dropAfterFold(q)") >= 0 || appJs.indexOf("function dropAfterFold(q)") >= 0, "dropAfterFold helper defined");
const dropSrc = slice("function dropAfterFold", "\n  function drFoldPending");
assert.ok(dropSrc.indexOf("q.afterFold = null") >= 0, "dropAfterFold clears afterFold");
assert.ok(dropSrc.indexOf("q.afterFoldFail") >= 0, "dropAfterFold invokes/clears fail callback");

// 10. Blocked "Group by model" must release the in-flight guard.
const blockedAt = wire.indexOf('groupBlockedReason(gRows, gTier)');
assert.ok(blockedAt >= 0, "group blocked check present");
const blockedBranch = wire.slice(blockedAt, blockedAt + 500);
assert.ok(blockedBranch.indexOf("drTierInFlight = false") >= 0, "group-blocked early return clears drTierInFlight");

// 11. Revert re-shows the inline error inside the fresh form.
const revert = slice("function drRevertForm", "\nfunction autosaveRun");
assert.ok(revert.indexOf("autosaveStatus(fresh, msg, true)") >= 0, "revert re-applies status");
const inlineAt = revert.indexOf("showTierInlineError(fresh, msg, document.activeElement)");
assert.ok(inlineAt > revert.indexOf("autosaveStatus(fresh, msg, true)"), "revert shows inline error after status");

// 8. drReloadForm fetches with cache no-store.
const reload = slice("function drReloadForm", "\n  function refreshAudioCardsInPlace");
assert.ok(reload.indexOf('cache: "no-store"') >= 0, "drReloadForm fetch uses cache no-store");

// 12. Regression (jsdom): in-flight autosave fails 400 while a structural
// tap is folded in. dropAfterFold must clear q.pending when it drops the
// fold, so the revert fires and the next structural tap can run instead
// of re-saving the rejected form forever.
(async function () {
  const { JSDOM } = require(path.join(process.env.TEMP, "opencode", "grid-harness", "node_modules", "jsdom"));
  const sleep = function (ms) { return new Promise(function (r) { setTimeout(r, ms); }); };
  function routerForm(selected, rev) {
    const sel = selected === "p/b"
      ? '<option value="p/a">p/a</option><option value="p/b" selected>p/b</option>'
      : '<option value="p/a" selected>p/a</option><option value="p/b">p/b</option>';
    return '<form id="router-form" method="post" action="/gui/routers/save" data-autosave data-autosave-op="save" data-config-revision="' + rev + '">' +
      '<input type="hidden" name="config_revision" value="' + rev + '">' +
      '<input type="hidden" name="_csrf" value="t">' +
      '<input type="hidden" name="router_key" value="lead-agent-router">' +
      '<details class="row-card" data-tier="SIMPLE" open><summary>SIMPLE</summary>' +
      '<div class="rank-line" data-row="0"><span class="cells"><span class="cell-chip"><select name="line.SIMPLE.0" class="model-select">' + sel + '</select></span></span>' +
      '<span class="line-actions"><button type="submit" name="op" value="remove:SIMPLE:0" formnovalidate>X</button></span></div></details>' +
      '<p class="autosave-status"><span id="save-state" data-autosave-status>All saved</span></p></form>';
  }
  function pageHtml(inner) {
    return '<!DOCTYPE html><html><head><meta name="csrf-token" content="t"></head><body><div id="live-region"></div>' + inner + "</body></html>";
  }
  const posts = [];
  let resolveFirst = null;
  let postCount = 0;
  async function fetchStub(url, opts) {
    const method = (opts && opts.method) || "GET";
    if (method === "POST") {
      postCount++;
      const body = String((opts && opts.body) || "");
      posts.push(body);
      if (postCount === 1) {
        return new Promise(function (res) { resolveFirst = res; });
      }
      return { status: 200, text: async function () { return '{"ok":true,"msg":"Saved","rev":"r2","summaries":{}}'; } };
    }
    // GET reload: fresh HTML (post-revert form still shows p/a; post-remove shows empty tier)
    const fresh = posts.some(function (b) { return b.indexOf("op=remove") >= 0; })
      ? pageHtml(routerForm("p/a", "r2")).replace('value="remove:SIMPLE:0"', 'value="remove:SIMPLE:0" data-removed="1"')
      : pageHtml(routerForm("p/a", "r1"));
    return { status: 200, text: async function () { return fresh; } };
  }
  const dom = new JSDOM(pageHtml(routerForm("p/a", "r1")), {
    url: "http://127.0.0.1/gui/routers", runScripts: "outside-only"
  });
  const w = dom.window;
  w.fetch = fetchStub;
  w.eval(appJs);
  w.document.dispatchEvent(new w.Event("DOMContentLoaded", { bubbles: true }));
  const doc = w.document;
  function fire(el, type) {
    el.dispatchEvent(new w.Event(type, { bubbles: true, cancelable: true }));
  }
  function liveSelect() { return doc.querySelector("#router-form select[name='line.SIMPLE.0']"); }
  function liveRemoveBtn() { return doc.querySelector("#router-form button[name='op'][value='remove:SIMPLE:0']"); }

  const sel = liveSelect();
  assert.ok(sel, "T12 fixture: router select present");
  sel.value = "p/b";
  fire(sel, "change");
  await sleep(150);
  assert.equal(postCount, 1, "T12 setup: duplicate-select autosave POST in flight (got " + postCount + ")");
  assert.ok(resolveFirst, "T12 setup: first POST held unresolved");

  const btn1 = liveRemoveBtn();
  assert.ok(btn1, "T12 fixture: remove button present");
  fire(btn1, "click");
  await sleep(50);

  resolveFirst({ status: 400, text: async function () { return '{"ok":false,"msg":"duplicate model ref \\"p/b\\" in one tier"}'; } });
  await sleep(600);

  assert.equal(postCount, 1, "T12: folded structural failure must not trigger a retry save (posts=" + postCount + ")");
  const reverted = liveSelect();
  assert.ok(reverted, "T12: select present after revert");
  assert.equal(reverted.value, "p/a", "T12: form reverted to last-saved p/a after 400 (no stuck pending)");

  const btn2 = liveRemoveBtn();
  assert.ok(btn2, "T12: remove button present after revert");
  fire(btn2, "click");
  await sleep(400);
  assert.equal(postCount, 2, "T12: second structural tap POSTs exactly once (posts=" + postCount + ")");
  const decoded2 = decodeURIComponent(posts[1] || "");
  assert.ok(decoded2.indexOf("op=remove:SIMPLE:0") >= 0, "T12: second POST is op=remove:SIMPLE:0 (body: " + decoded2.slice(0, 200) + ")");
  console.log("T12 ok (fold-drop clears pending; revert + next structural tap works)");

  // 13. Regression (jsdom): moving a row must clear the stale server-rendered
  // `disabled` on its ↑/↓ arrows. renumberLines() re-derives disabled from
  // position (first row up disabled, last row down disabled); before the fix
  // moved rows kept render-time disabled and could not move back until reload.
  (function () {
    function moveForm() {
      var optsA =
        '<option value="p/a" selected>p/a</option><option value="p/b">p/b</option>';
      var optsB =
        '<option value="p/a">p/a</option><option value="p/b" selected>p/b</option>';
      function row(idx, opts, upDis, downDis) {
        return (
          '<div class="rank-line" data-row="' +
          idx +
          '"><span class="rank-label"></span><span class="muted rank-meta"></span>' +
          '<span class="cells"><span class="cell-chip"><select name="line.SIMPLE.' +
          idx +
          '" class="model-select">' +
          opts +
          "</select></span></span>" +
          '<span class="line-actions">' +
          '<button type="submit" name="op" value="up:SIMPLE:' +
          idx +
          '" formnovalidate class="btn-icon btn-move-up" aria-label="Move line up"' +
          (upDis ? " disabled" : "") +
          ">↑</button>" +
          '<button type="submit" name="op" value="down:SIMPLE:' +
          idx +
          '" formnovalidate class="btn-icon btn-move-down" aria-label="Move line down"' +
          (downDis ? " disabled" : "") +
          ">↓</button>" +
          '<button type="submit" name="op" value="remove:SIMPLE:' +
          idx +
          '" formnovalidate class="btn-icon">×</button></span></div>'
        );
      }
      return (
        '<form id="router-form" method="post" action="/gui/routers/save" data-autosave data-autosave-op="save" data-config-revision="r1">' +
        '<input type="hidden" name="config_revision" value="r1">' +
        '<input type="hidden" name="_csrf" value="t">' +
        '<input type="hidden" name="router_key" value="lead-agent-router">' +
        '<details class="row-card" data-tier="SIMPLE" data-row-open="tier:SIMPLE" open><summary>SIMPLE</summary>' +
        '<div class="rank-lines">' +
        row(0, optsA, true, false) +
        row(1, optsB, false, true) +
        "</div></details>" +
        '<p class="autosave-status"><span id="save-state" data-autosave-status>All saved</span></p></form>'
      );
    }
    const mDom = new JSDOM(pageHtml(moveForm()), {
      url: "http://127.0.0.1/gui/routers",
      runScripts: "outside-only",
    });
    const mw = mDom.window;
    mw.fetch = async function () {
      return {
        status: 200,
        text: async function () {
          return '{"ok":true,"msg":"Saved","rev":"r2","summaries":{}}';
        },
      };
    };
    mw.eval(appJs);
    mw.document.dispatchEvent(new mw.Event("DOMContentLoaded", { bubbles: true }));
    const mdoc = mw.document;
    const rows0 = mdoc.querySelectorAll(".rank-line");
    assert.equal(rows0.length, 2, "T13 fixture: two rank lines");
    const rowA = rows0[0];
    const rowB = rows0[1];
    function upBtn(r) { return r.querySelector(".btn-move-up"); }
    function downBtn(r) { return r.querySelector(".btn-move-down"); }
    assert.equal(upBtn(rowA).disabled, true, "T13 fixture: A (first) up disabled");
    assert.equal(downBtn(rowB).disabled, true, "T13 fixture: B (last) down disabled");
    assert.equal(upBtn(rowB).disabled, false, "T13 fixture: B up enabled");
    assert.equal(downBtn(rowA).disabled, false, "T13 fixture: A down enabled");

    upBtn(rowB).dispatchEvent(new mw.Event("click", { bubbles: true, cancelable: true }));

    const rows1 = mdoc.querySelectorAll(".rank-line");
    assert.equal(rows1[0], rowB, "T13: B moved to first position");
    assert.equal(rows1[1], rowA, "T13: A moved to second position");
    assert.equal(downBtn(rowB).disabled, false, "T13: B down enabled after moving up (was last)");
    assert.equal(upBtn(rowB).disabled, true, "T13: B up disabled as first row");
    assert.equal(upBtn(rowA).disabled, false, "T13: A up enabled after B moved above it");
    assert.equal(downBtn(rowA).disabled, true, "T13: A down disabled as last row");
    console.log("T13 ok (moved rows recompute arrow disabled; no stale grey until reload)");
  })();

  console.log("router-structural.test.cjs: all assertions passed");
})().catch(function (e) {
  console.error(e && e.stack ? e.stack : e);
  process.exit(1);
});
