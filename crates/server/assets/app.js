/* DuskRouter GUI enhancement. JS-off plain forms always work;
   this file only adds combobox search, DOM reordering, two-step
   inline arming, and API-form JSON submits. No blocking dialogs. */
(function () {
  "use strict";
  var isNode = typeof module !== "undefined" && typeof module.exports === "object";
  var bootEl = isNode ? null : document.getElementById("boot-data");
  var boot = {};
  try { boot = bootEl ? JSON.parse(bootEl.textContent || "{}") : {}; } catch (e) { boot = {}; }
  var csrf = "";
  var meta = isNode ? null : document.querySelector('meta[name="csrf-token"]');
  if (meta) csrf = meta.getAttribute("content") || "";
  if (!csrf && boot && boot.csrf) csrf = boot.csrf;
  var live = isNode ? null : document.getElementById("live-region");

  function announce(msg) {
    if (live) { live.textContent = ""; live.textContent = msg; }
  }

  /* Local ACP one-click connect: "Connect" buttons (data-acp-connect =
     "antigravity" | "claude") POST /api/acp/connect with
     {"harness": "<kind>"}; status comes from GET /api/acp/harnesses.
     The wizard Claude card uses the browser sidecar flow below instead
     (data-acp-connect stays for local harnesses such as Antigravity). */
  function acpConnect(kind) {
    return fetch("/api/acp/connect", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", "Accept": "application/json", "X-CSRF-Token": csrf },
      body: JSON.stringify({ harness: kind })
    }).then(function (r) {
      return r.json().catch(function () { return {}; }).then(function (data) {
        if (!r.ok) throw new Error((data && data.error) || ("Connect failed (HTTP " + r.status + ")"));
        return data;
      });
    });
  }
  function acpRefreshStatus() {
    return fetch("/api/acp/harnesses", { credentials: "same-origin", headers: { "Accept": "application/json" } })
      .then(function (r) { return r.ok ? r.json() : null; })
      .then(function (data) {
        if (!data || !data.harnesses) return null;
        document.querySelectorAll("[data-acp-connect]").forEach(function (btn) {
          var kind = btn.getAttribute("data-acp-connect");
          var row = (data.harnesses || []).find(function (h) { return h && h.kind === kind; });
          if (!row) return;
          btn.textContent = row.available ? "Connect again" : ("Connect local " + (kind === "claude" ? "Claude Code" : "Antigravity"));
          var detail = btn.parentElement && btn.parentElement.querySelector("[data-acp-detail]");
          if (detail && row.detail) detail.textContent = row.detail;
        });
        return data;
      });
  }
  /* #18 browser Claude sign-in via the internal claude-sidecar service:
     start -> show https link + code row -> finish posts the pasted code.
     Status text is always written with textContent (never innerHTML). */
  function sidecarPost(path, body) {
    return fetch(path, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", "Accept": "application/json", "X-CSRF-Token": csrf },
      body: JSON.stringify(body || {})
    }).then(function (r) {
      return r.json().catch(function () { return {}; }).then(function (data) {
        if (!r.ok) throw new Error((data && data.error) || ("Request failed (HTTP " + r.status + ")"));
        return data;
      });
    });
  }
  function wireClaudeSidecar(scope) {
    var root = scope || (typeof document !== "undefined" ? document : null);
    if (!root || !root.querySelectorAll) return;
    var boxes = [];
    if (root.matches && root.matches("[data-claude-sidecar]")) boxes.push(root);
    root.querySelectorAll("[data-claude-sidecar]").forEach(function (b) { boxes.push(b); });
    boxes.forEach(function (box) {
      if (!box || (box.dataset && box.dataset.sidecarWired)) return;
      if (box.dataset) box.dataset.sidecarWired = "1";
      var statusEl = box.querySelector("[data-sidecar-status]");
      var startBtn = box.querySelector("[data-sidecar-start]");
      var openLink = box.querySelector("[data-sidecar-open]");
      var codeRow = box.querySelector("[data-sidecar-code-row]");
      var codeInput = box.querySelector("[data-sidecar-code]");
      var finishBtn = box.querySelector("[data-sidecar-finish]");
      var abandonBtn = box.querySelector("[data-sidecar-abandon]");
      function setStatus(text) { if (statusEl) statusEl.textContent = text; }
      function setBusy(busy) {
        [startBtn, finishBtn, abandonBtn].forEach(function (b) { if (b) b.disabled = busy; });
      }
      function resetFlow() {
        if (codeRow) codeRow.hidden = true;
        if (openLink) { openLink.hidden = true; openLink.setAttribute("href", "#"); }
        if (codeInput) codeInput.value = "";
        if (startBtn) startBtn.textContent = "Connect Claude in browser";
      }
      function renderStatus(data) {
        if (data && data.logged_in === true) {
          setStatus("Claude sidecar connected - ready to use.");
          if (startBtn) startBtn.textContent = "Reconnect Claude";
        } else {
          setStatus("Not connected. Tap Connect Claude in browser.");
        }
      }
      function refresh() {
        return fetch("/gui/claude-sidecar/status", { credentials: "same-origin", headers: { "Accept": "application/json" } })
          .then(function (r) {
            return r.json().catch(function () { return {}; }).then(function (d) {
              if (!r.ok) throw new Error((d && d.error) || ("Status failed (HTTP " + r.status + ")"));
              return d;
            });
          })
          .then(renderStatus)
          .catch(function (e) { setStatus((e && e.message) || "Claude sidecar unavailable."); });
      }
      if (startBtn) startBtn.addEventListener("click", function () {
        setBusy(true);
        setStatus("Starting Claude sign-in...");
        sidecarPost("/gui/claude-sidecar/login/start", {}).then(function (data) {
          var url = data && data.url;
          if (!url) throw new Error("No sign-in link returned.");
          if (openLink) { openLink.setAttribute("href", url); openLink.hidden = false; }
          if (codeRow) codeRow.hidden = false;
          setStatus("Tap Open Claude sign-in, then paste the code below.");
        }).catch(function (e) {
          setStatus((e && e.message) || "Could not start Claude sign-in.");
        }).then(function () { setBusy(false); });
      });
      if (finishBtn) finishBtn.addEventListener("click", function () {
        var code = ((codeInput && codeInput.value) || "").trim();
        if (!code) { setStatus("Paste the sign-in code first."); return; }
        setBusy(true);
        setStatus("Finishing Claude sign-in...");
        sidecarPost("/gui/claude-sidecar/login/code", { code: code }).then(function (data) {
          if (!data || data.logged_in !== true) throw new Error((data && data.error) || "Claude sign-in not confirmed.");
          resetFlow();
          setStatus("Claude connected and saved as a provider.");
          if (startBtn) startBtn.textContent = "Reconnect Claude";
        }).catch(function (e) {
          setStatus((e && e.message) || "Claude sign-in failed.");
        }).then(function () { setBusy(false); });
      });
      if (abandonBtn) abandonBtn.addEventListener("click", function () {
        setBusy(true);
        sidecarPost("/gui/claude-sidecar/login/abandon", {}).then(function () {
          resetFlow();
          setStatus("Claude sign-in cancelled.");
        }).catch(function (e) {
          setStatus((e && e.message) || "Could not cancel Claude sign-in.");
        }).then(function () { setBusy(false); });
      });
      refresh();
    });
  }
  if (isNode) { Object.assign(module.exports, { wireClaudeSidecar: wireClaudeSidecar }); }
  function wireAcpConnect(scope) {
    var root = scope || (typeof document !== "undefined" ? document : null);
    if (!root || !root.querySelectorAll) return;
    root.querySelectorAll("[data-acp-connect]").forEach(function (btn) {
      if (btn.dataset && btn.dataset.acpWired) return;
      if (btn.dataset) btn.dataset.acpWired = "1";
      btn.addEventListener("click", function () {
        var kind = btn.getAttribute("data-acp-connect");
        btn.disabled = true;
        acpConnect(kind).then(function (data) {
          announce("Connected: " + ((data && data.connection) || kind));
          return acpRefreshStatus();
        }).catch(function (e) {
          announce("Connect failed: " + (e && e.message ? e.message : "unknown error"));
        }).then(function () { btn.disabled = false; });
      });
    });
    wireClaudeSidecar(root);
  }

  /* Providers status poll: while the Providers page stays open, refresh
     only the row ready labels from /gui/providers/status (stored
     evidence only — no provider calls). Visible tab only, 30s cadence,
     and never touches forms/details state, so an open row and typed
     input survive. Pure applier exported for rowopen.test.cjs. */
  function applyProviderStatus(doc, data) {
    if (!doc || !data || !data.providers) return 0;
    var changed = 0;
    data.providers.forEach(function (p) {
      if (!p || !p.id) return;
      var card = doc.getElementById("provider-" + p.id);
      if (!card) return;
      var statusEl = card.querySelector(".row-status");
      if (!statusEl) return;
      var next = (p.ready_label || "") + (p.summary_usage_label ? " · " + p.summary_usage_label : "");
      if (statusEl.textContent !== next) { statusEl.textContent = next; changed++; }
    });
    return changed;
  }

  function startProviderStatusPoll() {
    if (isNode) return;
    if (!document.querySelector("details.provider-details")) return;
    var timer = null;
    function tick() {
      if (document.visibilityState !== "visible") return;
      fetch("/gui/providers/status", { credentials: "same-origin", headers: { "Accept": "application/json" } })
        .then(function (r) { return r.ok ? r.json() : null; })
        .then(function (data) { if (data) applyProviderStatus(document, data); })
        .catch(function () { /* best-effort poll */ });
    }
    timer = setInterval(tick, 30000);
    document.addEventListener("visibilitychange", function () {
      if (document.visibilityState === "visible") tick();
    });
    // Stop polling if the page navigates away (SPA-style swaps keep the
    // same document; a full unload clears timers anyway).
    window.addEventListener("beforeunload", function () { if (timer) clearInterval(timer); });
  }

  function showProviderTestError(form, msg) {
    var card = form.closest ? form.closest("details.provider-details") : null;
    var out = card && card.querySelector("[data-test-result]");
    if (out) {
      out.className = "field-error";
      out.setAttribute("role", "alert");
      out.textContent = msg;
      out.hidden = false;
    }
    announce(msg);
  }

  /* #17: provider Test button posts via fetch and updates the tested card
     in place — no reload, no scroll reset, other cards untouched. */
  function wireProviderTest(scope) {
    var root = scope || document;
    if (!root.querySelectorAll) return;
    root.querySelectorAll("form.test-form").forEach(function (form) {
      if ((form.getAttribute("action") || "") !== "/gui/providers/test") return;
      if (form.dataset && form.dataset.testWired) return;
      if (form.dataset) form.dataset.testWired = "1";
      form.addEventListener("submit", function (e) {
        e.preventDefault();
        var btn = form.querySelector("button[type='submit']") || form.querySelector("button");
        if (btn && btn.disabled) return;
        if (btn) btn.disabled = true;
        var body = new URLSearchParams(new FormData(form)).toString();
        fetch(form.getAttribute("action") || "/gui/providers/test", {
          method: "POST",
          credentials: "same-origin",
          headers: {
            "Content-Type": "application/x-www-form-urlencoded",
            "Accept": "application/json",
            "X-CSRF-Token": csrf,
            "X-Requested-With": "XMLHttpRequest"
          },
          body: body
        }).then(function (r) {
          var status = r.status || 0;
          var httpOk = r.ok !== undefined ? r.ok : (status ? (status >= 200 && status < 300) : true);
          return r.json().then(function (data) {
            return { ok: httpOk, status: status, data: data, parseFailed: false };
          }, function () {
            return { ok: httpOk, status: status, data: null, parseFailed: true };
          });
        }).then(function (res) {
          var data = res.data;
          if (res.parseFailed) {
            showProviderTestError(form, res.ok ? "Test failed: invalid response from server" : ("Test failed (HTTP " + (res.status || 0) + ")"));
            return;
          }
          if (!data || (res.ok === false && !data.result)) {
            showProviderTestError(form, !data ? "Test failed: empty response" : ((data.error && data.error.message) || ("Test failed (HTTP " + (res.status || 0) + ")")));
            return;
          }
          var card = form.closest ? form.closest("details.provider-details") : null;
          var out = card && card.querySelector("[data-test-result]");
          if (out) {
            out.className = data.ok ? "test-ok" : "field-error";
            out.setAttribute("role", data.ok ? "status" : "alert");
            out.textContent = data.result || "";
            out.hidden = false;
          }
          if (card && data.ready_label !== undefined) {
            var st = card.querySelector(".row-status");
            if (st) st.textContent = (data.ready_label || "") + (data.summary_usage_label ? " · " + data.summary_usage_label : "");
          }
          announce((data.ok ? "Test passed: " : "Test failed: ") + (data.result || ""));
        }).catch(function (err) {
          showProviderTestError(form, "Test failed: " + (err && err.message ? err.message : "network error"));
        }).then(function () { if (btn) btn.disabled = false; });
      });
    });
  }
  if (!isNode) {
    document.addEventListener("DOMContentLoaded", function () { wireProviderTest(document); });
    document.addEventListener("htmx:afterSwap", function (ev) {
      wireProviderTest((ev.detail && ev.detail.target) || document);
    });
  }
  if (isNode) { Object.assign(module.exports, { wireProviderTest: wireProviderTest }); }

  // Task 12: refresh each tier's model-count summary in place from
  // autosave reply summaries; never reloads or collapses open cards.
  // Tier keys arrive from saved router config; validate before building
  // the selector so a stray key can never break out of the attribute value.
  function applyTierSummaries(root, summaries) {
    if (!root || !summaries || typeof summaries !== "object") return 0;
    var updated = 0;
    Object.keys(summaries).forEach(function (tier) {
      var value = summaries[tier];
      if (typeof value !== "string") return;
      if (!/^[A-Za-z0-9_-]+$/.test(tier)) return;
      var el = root.querySelector('.row-card[data-tier="' + tier + '"] .tier-model-list');
      if (!el) return;
      el.textContent = value;
      updated++;
    });
    return updated;
  }

  function setDirty(dirty) {
    var form = document.getElementById("router-form");
    if (form && form.hasAttribute("data-autosave")) return; // autosave owns the status line
    var el = document.getElementById("save-state");
    if (el) el.textContent = dirty ? "Unsaved changes" : "All saved";
  }

  // bfcache restore: a back/forward-restored page carries the
  // revision it loaded with, which another tab may have advanced
  // past — every save then 409s. Reload restored pages so the
  // rendered revision is current again.
  // wm2 (key-page loss): the wizard POST response (chat_key shown
  // once) must NEVER reload: a bfcache restore or a return-refresh
  // would re-POST the one-time-key form and the second response
  // re-renders with an empty key. Wizard pages carry no
  // config_revision, so there is no stale-revision reason to
  // reload them. Boot-data "page" is "wizard" there.
  if (!isNode) window.addEventListener("pageshow", function (ev) {
    if (!ev.persisted) return;
    if (boot && boot.page === "wizard") return;
    window.location.reload();
  });

  // Hash views: /gui#routers -> /gui/routers (canonical server pages).
  if (!isNode && window.location.hash && window.location.pathname === "/gui") {
    var h = window.location.hash.substring(1);
    var allowed = ["home", "routers", "models", "activity", "savings", "settings", "wizard"];
    if (allowed.indexOf(h) >= 0) window.location.replace("/gui/" + h + window.location.search);
  }

  /* Provider sections: native <details>/<summary>. Toggle state is
     persisted per connection in sessionStorage so it survives in-page
     reloads and htmx swaps; data-force-open sections (sign-in in
     progress, validation/test errors) are never restored closed. */
  function wireProviderDetails(scope) {
    var root = scope || document;
    var list = [];
    if (root.nodeType === 1 && root.classList && root.classList.contains("provider-details")) list.push(root);
    if (root.querySelectorAll) {
      root.querySelectorAll("details.provider-details").forEach(function (el) { list.push(el); });
    }
    list.forEach(function (el) {
      var conn = el.getAttribute("data-conn") || "";
      if (!el.getAttribute("data-provider-wired")) {
        el.setAttribute("data-provider-wired", "1");
        el.addEventListener("toggle", function () {
          if (el.getAttribute("data-restoring") === "1") return;
          if (conn) {
            try { window.sessionStorage.setItem("dr-provider-open:" + conn, el.open ? "1" : "0"); } catch (e) { /* storage unavailable: toggle still works */ }
          }
          announce(el.open ? "Provider details shown" : "Provider details hidden");
        });
      }
      if (el.hasAttribute("data-force-open")) {
        el.open = true;
        return;
      }
      var stored = null;
      if (conn) {
        try { stored = window.sessionStorage.getItem("dr-provider-open:" + conn); } catch (e) { stored = null; }
      }
      if (stored === "0" || stored === "1") {
        el.setAttribute("data-restoring", "1");
        el.open = stored === "1";
        el.removeAttribute("data-restoring");
      }
    });
  }

/* Keyed disclosures (sv-2026-12-28): a <details data-open-key="...">
     the user opened must stay open until they close it. Server renders
     them closed; htmx innerHTML polls (e.g. Savings every 60s) replace
     the DOM, so without this memory every poll closed them. Toggle
     state persists in sessionStorage per key, like provider sections;
     data-force-open sections are never restored closed. Pure helpers
     exported for rowopen.test.cjs. */
  function openKeyStorageKey(key) { return "dr-open-key:" + String(key == null ? "" : key); }
  function openKeyShouldOpen(o) {
    if (o && o.forceOpen) return true;
    return !!(o && o.stored === "1");
  }
  function wireOpenMemory(scope) {
    if (isNode) return;
    var root = scope || document;
    if (!root.querySelectorAll) return;
    var list = [];
    if (root.nodeType === 1 && root.hasAttribute && root.hasAttribute("data-open-key")) list.push(root);
    root.querySelectorAll("details[data-open-key]").forEach(function (el) { list.push(el); });
    list.forEach(function (el) {
      var key = el.getAttribute("data-open-key") || "";
      if (!key) return;
      if (!el.getAttribute("data-open-key-wired")) {
        el.setAttribute("data-open-key-wired", "1");
        el.addEventListener("toggle", function () {
          if (el.getAttribute("data-restoring") === "1") return;
          try { window.sessionStorage.setItem(openKeyStorageKey(key), el.open ? "1" : "0"); } catch (e) { /* storage unavailable: toggle still works */ }
        });
      }
      if (el.hasAttribute("data-force-open")) { el.open = true; return; }
      var stored = null;
      try { stored = window.sessionStorage.getItem(openKeyStorageKey(key)); } catch (e) { stored = null; }
      if (stored === "0" || stored === "1") {
        el.setAttribute("data-restoring", "1");
        el.open = openKeyShouldOpen({ forceOpen: false, stored: stored });
        el.removeAttribute("data-restoring");
      }
    });
  }

  /* Decision-models sections: collapsed by default; remember a section
   the reader opened (sessionStorage, like provider sections) so an
   autosave/page reload keeps it open. */
function wireDecisionDetails(scope) {
  if (isNode) return;
  var root = scope || document;
  if (!root.querySelectorAll) return;
  root.querySelectorAll("details[data-decision-open]").forEach(function (el) {
    var key = el.getAttribute("data-decision-open") || "";
    if (!el.getAttribute("data-decision-wired")) {
      el.setAttribute("data-decision-wired", "1");
      el.addEventListener("toggle", function () {
        if (el.getAttribute("data-restoring") === "1") return;
        try { window.sessionStorage.setItem("dr-decision-open:" + key, el.open ? "1" : "0"); } catch (e) { /* storage unavailable: toggle still works */ }
      });
    }
    try {
      if (window.sessionStorage.getItem("dr-decision-open:" + key) === "1") {
        el.setAttribute("data-restoring", "1");
        el.open = true;
        el.removeAttribute("data-restoring");
      }
    } catch (e) { /* storage unavailable: stay collapsed */ }
  });
}

/* Routers page rows: collapsed by default, remembered per router in
 * sessionStorage so a page action, autosave or preview re-render keeps
 * the rows the user had open open. A server-rendered row with a warning
 * or validation error carries data-force-open and opens by itself —
 * force-open beats any stored closed choice. Pure helpers are exported
 * for node tests (rowopen.test.cjs). */
function rowKeyOf(attrs) {
  if (!attrs) return "";
  if (attrs.rowOpen) return String(attrs.rowOpen);
  if (attrs.id) return String(attrs.id);
  if (attrs.tier) return "tier:" + String(attrs.tier);
  return "";
}
function rowOpenStorageKey(routerKey, key) {
  return "dr-row-open:" + String(routerKey || "") + ":" + String(key || "");
}
function rowShouldOpen(opts) {
  var o = opts || {};
  if (o.forceOpen) return true;
  return o.stored === "1";
}
function rowOpenState(open) {
  return open ? "1" : "0";
}
function currentRouterKey() {
  var form = document.getElementById("router-form");
  var rk = form && form.querySelector("input[name='router_key']");
  if (rk && rk.value) return rk.value;
  var bootRouter = boot && boot.selectedRouter;
  return bootRouter ? String(bootRouter) : "";
}
function wireRouterPicker() {
  if (isNode) return;
  var picker = document.getElementById("router-picker");
  if (!picker || picker.getAttribute("data-router-picker-wired") === "1") return;
  picker.setAttribute("data-router-picker-wired", "1");
  picker.addEventListener("change", function () {
    if (picker.value) window.location.assign(picker.value);
  });
}
function wireRouterRows(scope) {
  if (isNode) return;
  wireRouterPicker();
  var root = scope || document;
  if (!root.querySelectorAll) return;
  var routerKey = currentRouterKey();
  root.querySelectorAll("details[data-row-open]").forEach(function (el) {
    var key = el.getAttribute("data-row-open") || "";
    if (!el.getAttribute("data-row-wired")) {
      el.setAttribute("data-row-wired", "1");
      el.addEventListener("toggle", function () {
        if (el.getAttribute("data-restoring") === "1") return;
        try { window.sessionStorage.setItem(rowOpenStorageKey(routerKey, key), rowOpenState(el.open)); } catch (e) { /* storage unavailable: toggle still works */ }
      });
    }
    var stored = null;
    try { stored = window.sessionStorage.getItem(rowOpenStorageKey(routerKey, key)); } catch (e) { stored = null; }
    if (rowShouldOpen({ forceOpen: el.hasAttribute("data-force-open"), stored: stored })) {
      el.setAttribute("data-restoring", "1");
      el.open = true;
      el.removeAttribute("data-restoring");
    }
  });
}

var htmxPendingSnapshot = null;
if (!isNode) document.addEventListener("htmx:afterSwap", function (ev) {
    var target = ev.detail && ev.detail.target ? ev.detail.target : document;
    // Restore typed-but-unsaved fields wiped by this swap (I3).
  // Document-wide: a swap whose target is the load-balance card
  // still re-renders the whole page (weights + router form), so
  // typed fields anywhere must be restored, not only in target.
    try { if (htmxPendingSnapshot) restoreDirtyFormFields(document, htmxPendingSnapshot); } catch (e) { /* best-effort */ }
    htmxPendingSnapshot = null;
    // A swap really happened (204/error/cancelled requests never reach
    // here). innerHTML keeps the target element, so wiring below already
    // exposes the fresh tbodies; outerHTML settles with the event detail
    // target unchanged, so it may be detached while the swap's elements
    // (htmx settles elts) live beside it -- wire document there.
    var wireRoot = target;
    if (target && target.nodeType === 1 && target.isConnected === false) wireRoot = document;
    // Mark already-wired tables whose tbody this swap replaced or changed
    // BEFORE wireGrids re-renders them, so rowsData() recaptures the fresh
    // server DOM instead of trusting the stale cache. Fresh tables wire
    // from scratch and need no mark.
    if (target && target !== document && typeof target.querySelectorAll === "function") {
      function markTbody(tb) {
        var tbl = tb && tb.closest ? tb.closest("table[data-grid]") : null;
        if (tbl && tbl.getAttribute("data-grid-wired") === "1" && tbl.__gridRecapture) {
          tbl.__gridRecapture();
        }
      }
      if (target.tagName === "TBODY") markTbody(target);
      target.querySelectorAll("table[data-grid] > tbody").forEach(markTbody);
    }
    wireProviderDetails(wireRoot);
    wireAcpConnect(wireRoot);
    wireOpenMemory(wireRoot);
    wireDecisionDetails(wireRoot);
    wireWizardModels(wireRoot);
    wireKeyModels(wireRoot);
    wireRouterRows(wireRoot);
    wireGrids(wireRoot);
    wireActivityRows(wireRoot);
    wireActivityRange(wireRoot);
    wireRefEchoes();
    // Restore typed values BEFORE rewiring: rewiring attaches
    // listeners that could fire a pending save built from the
    // just-swapped (server-fresh, pre-typing) DOM values.
    try { if (htmxPendingSnapshot) restoreDirtyFormFields(document, htmxPendingSnapshot); } catch (e) { /* best-effort */ }
    wireSettingsTabs(document);
    wireAutosave();
    wireTierActions();
    wireMoveButtons();
    wireComboButtons();
    wireAudioChains(wireRoot);
    wireRepairQualityTest(wireRoot);
    wireEmbeddings(wireRoot);
    wireModelComboboxes(wireRoot);
    wireJudgePick();
    wireJudgeFallbacks(wireRoot);
    captureInitialFields(wireRoot);
    // pending-focus record lives one swap cycle only.
    gridPendingFocus = null;
    // A swap replaces the form's elements (including the revision
    // input) with server-fresh ones. Adopting that fresh revision
    // is required: the typed values just restored over it already
    // include everything the server knows, so the next save in
    // this tab is current, not stale. Without this the next save
    // 409s forever after any refresh. Queues are keyed by form id,
    // so the running state carries over the element replacement.
    try {
      document.querySelectorAll("form[data-autosave]").forEach(function (f) {
        var r = f.querySelector("input[name='config_revision']");
        if (r && r.value) f.setAttribute("data-config-revision", r.value);
      });
    } catch (e) { /* best-effort */ }
  });

  // htmx:beforeSwap fires BEFORE the swap for every handled response --
  // including ones that never swap (vendored htmx 2.0.11:
  // 204 -> shouldSwap:false, 4xx/5xx -> shouldSwap:false+isError:true,
  // cancelled -> no swap at all). Nothing persistent may change here:
  // record ONLY the focused grid control (key + caret) for the swap that
  // follows, and only when a swap really follows (detail.shouldSwap,
  // !detail.isError) and the target contains the focused control. The
  // record is consumed by the matching afterSwap and dropped otherwise,
  // so it can never fire at a later unrelated swap. Recapture marks are
  // set in afterSwap above, never here: a leaked mark would make the next
  // client render recapture the FILTERED DOM as the whole list and every
  // filtered-out row would stay lost until reload. The caret is read at
  // this last moment before the swap, so typing while the request was
  // in flight is not rewound.
  if (!isNode) document.addEventListener("htmx:beforeSwap", function (ev) {
    // Snapshot typed-but-unsaved fields inside the swap target so
    // the afterSwap handler can restore them (I3).
    try {
      var d0 = ev.detail || {};
      var t0 = d0.target || d0.elt || document;
      // Snapshot across the whole document: swaps like outerHTML
      // replace the target element itself, so fields inside it
      // must be captured from the live document before the swap.
      htmxPendingSnapshot = snapshotDirtyFormFields(document);
    } catch (e) { /* restore is best-effort */ }
    var detail = ev.detail || {};
    var target = detail.target || detail.elt || document;
    var ae = document.activeElement;
    var gatePasses = !(detail.shouldSwap === false || detail.isError) && !!ae && !!target && target !== document &&
        typeof target.contains === "function" && target.contains(ae);
    gridPendingFocus = gatePasses ? gridFocusKeyOf(ae) : null;
  });

  if (!isNode) document.addEventListener("DOMContentLoaded", function () {
    wireProviderDetails();
    wireAcpConnect(document);
    wireOpenMemory(document);
    startProviderStatusPoll();
    wireDecisionDetails();
    wireRouterRows();
    wireGrids(document);
    wireActivityRows(document);
    wireActivityRange(document);
    wireSaveState();
    wireComboButtons();
    wireRefEchoes();
    wireJudgePick();
    wireJudgeFallbacks(document);
    wireAudioChains(document);
    wireRepairQualityTest(document);
    wireEmbeddings(document);
    wireModelComboboxes(document);
    wireWizardModels(document);
    wireKeyModels(document);
    wireJudgeTest();
    wireCopyButtons();
    wireToggleButtons();
    wireKindDefaults(document);
    wireTestModelCustom(document);
    wireDrySamples();
    wireCooldownPresets();
    wireMoveButtons();
    wireConfirmButtons();
    wireDataApiForms();
    wireCatalogForm();
    wireNewKeyDone();
    wireOwnerNew();
    wireBudgetExtra();
    wireDwProviders();
    wireLoadBalance();
    wireSettingsTabs(document);
    wireAutosave();
    wireTierActions();
    captureInitialFields(document);
  });

  var SETTINGS_TAB_NAMES = ["account", "advanced", "backup"];
  var SETTINGS_ANCHOR_TABS = {
    "password-card": "account", "qr-card": "account",
    "advanced-card": "advanced", "jev-settings-card": "advanced", "judge": "advanced",
    "backup-card": "backup", "reset-card": "backup",
  };
  function settingsTabFromHash(hash) {
    var h = String(hash || "").replace(/^#/, "");
    if (SETTINGS_ANCHOR_TABS[h]) h = SETTINGS_ANCHOR_TABS[h];
    return SETTINGS_TAB_NAMES.indexOf(h) >= 0 ? h : "account";
  }
  // Anchor/save-redirect aid (progressive enhancement): opens the tab
  // and the row the hash names. Server renders error/success rows open
  // already, so this only matters for plain anchor jumps; with JS off
  // every panel/row stays in its server-rendered state.
  function openSettingsRowFromHash(hash) {
    var h = String(hash || "").replace(/^#/, "");
    if (!h || SETTINGS_TAB_NAMES.indexOf(h) >= 0) return;
    var target = document.getElementById(h);
    if (!target) return;
    if (target.tagName === "DETAILS") target.open = true;
    target.querySelectorAll("details.row-card").forEach(function (d) { d.open = true; });
    if (target.classList && target.classList.contains("settings-anchor-advanced")) {
      document.querySelectorAll(".settings-anchor-advanced").forEach(function (d) { d.open = true; });
    }
  }
  function wireSettingsTabs(root) {
    var scope = root && root.querySelectorAll ? root : document;
    var tabs = Array.prototype.slice.call(scope.querySelectorAll("[data-settings-tabs] [role='tab']"));
    if (!tabs.length) return;
    var panels = SETTINGS_TAB_NAMES.map(function (n) { return document.getElementById("settings-panel-" + n); });
    function activate(name, focus) {
      var idx = SETTINGS_TAB_NAMES.indexOf(name);
      if (idx < 0) idx = 0;
      tabs.forEach(function (tab, i) {
        var on = i === idx;
        tab.setAttribute("aria-selected", on ? "true" : "false");
        tab.tabIndex = on ? 0 : -1;
        if (on && focus) tab.focus();
      });
      panels.forEach(function (panel, i) { if (panel) panel.hidden = i !== idx; });
      try { history.replaceState(null, "", "#" + SETTINGS_TAB_NAMES[idx]); } catch (e) { /* file:// guard */ }
    }
    tabs.forEach(function (tab, i) {
      if (tab.getAttribute("data-settings-wired") === "1") return;
      tab.setAttribute("data-settings-wired", "1");
      tab.addEventListener("click", function () { activate(tab.getAttribute("data-settings-tab"), false); });
      tab.addEventListener("keydown", function (ev) {
        var next = null;
        if (ev.key === "ArrowRight") next = (i + 1) % tabs.length;
        else if (ev.key === "ArrowLeft") next = (i + tabs.length - 1) % tabs.length;
        else if (ev.key === "Home") next = 0;
        else if (ev.key === "End") next = tabs.length - 1;
        if (next === null) return;
        ev.preventDefault();
        activate(tabs[next].getAttribute("data-settings-tab"), true);
      });
    });
    // Open the named row BEFORE activate() rewrites the hash to the tab.
    openSettingsRowFromHash(window.location.hash);
    activate(settingsTabFromHash(window.location.hash), false);
    if (!window.__settingsHashWired) {
      window.__settingsHashWired = true;
      window.addEventListener("hashchange", function () {
        openSettingsRowFromHash(window.location.hash);
        activate(settingsTabFromHash(window.location.hash), false);
      });
    }
  }

  // Dynamic Weighting provider boxes (dw-providers): while the
// master "Auto-group" box is off they are disabled (server
// renders them disabled with the stored ticks, so JS-off and
// reload agree); toggling the master here re-enables them in
// place — no reload — and the form's auto-save posts the whole
// form. Disabled boxes submit nothing, and the server keeps the
// stored list whenever the master is off, so off/on restores ticks.
function wireDwProviders() {
var form = document.getElementById("dw-providers");
if (!form) return;
var master = form.querySelector("input[name='autoGroup']");
if (!master) return;
var hint = form.querySelector("[data-dw-provider-hint]");
function sync() {
var on = !!master.checked;
form.querySelectorAll("input[name='autoGroupProvider']").forEach(function (cb) { cb.disabled = !on; });
// I7: last-resort box enabled only while its provider tick is on
// (and the master is on); unticking the provider disables it.
form.querySelectorAll("input[name='autoGroupLastResort']").forEach(function (cb) {
var tick = form.querySelector("input[name='autoGroupProvider'][value='" + cb.value + "']");
cb.disabled = !on || !(tick && tick.checked);
if (cb.disabled) cb.checked = false;
});
if (hint) hint.hidden = on;
}
master.addEventListener("change", sync);
sync();
}

function wireLoadBalance() {
    document.querySelectorAll("#load-balance-form, #dw-profiles-form").forEach(function (form) {
      var sel = form.querySelector("select[name='loadBalanceProfile']");
      if (!sel) return;
      function sync() {
        var failover = sel.value === "failover";
        form.querySelectorAll("[data-lb-failover]").forEach(function (el) {
          el.hidden = !failover;
        });
        form.querySelectorAll("[data-lb-hint]").forEach(function (el) {
          el.hidden = el.getAttribute("data-lb-hint") !== sel.value;
        });
      }
      sel.addEventListener("change", sync);
      sync();
    });
  }

  // Judge pick (Decision models): provider and model follow each
  // other. Choosing a provider filters the model list to that
  // provider's offered models (first offered stays selected);
  // choosing a model sets its provider. Pure helpers exported for
  // node tests; DOM wiring only in browser.
  function judgeProviderForModel(options, model) {
    var list = options || [];
    for (var i = 0; i < list.length; i++) {
      if (list[i] && list[i].value === model) return list[i].provider || "";
    }
    return "";
  }
  function judgeModelsForProvider(options, provider) {
    var out = [];
    (options || []).forEach(function (o) {
      if (o && o.provider === provider) out.push(o.value);
    });
    return out;
  }
  // Autosave error text: surface the server's JSON msg
  // (judge_pick_reject autosave shape) when present; anything else
  // falls back to the generic status text.
  function autosaveErrorText(status, txt) {
    try {
      var j = JSON.parse(txt || "");
      if (j && typeof j.msg === "string" && j.msg) return "Couldn't save: " + j.msg + " — your last good settings are still live";
    } catch (e) { /* non-JSON: generic below */ }
    return "Couldn't save: server said " + status + " — your last good settings are still live";
  }
  /* Wizard step 3 models: search filters rows; the closed
   summary count tracks ticked models. Pure helpers are
   exported for node tests. */
function wizardModelMatches(model, search) {
  var q = String(search || "").trim().toLowerCase();
  if (!q) return true;
  return String(model || "").toLowerCase().indexOf(q) >= 0;
}
function wizardChosenText(label, count) {
  var n = Math.max(0, Math.floor(Number(count) || 0));
  return "Models from " + String(label || "") + " (" + n + " chosen)";
}
/* wm2: rows ticked by the user move above unticked rows so the
chosen set stays visible while scrolling a long list. Pure
reorder helper (stable within each group); wireWizardModels
applies it on change. Unticked rows the user didn't touch keep
server order. */
function wizardTickedFirst(rows, isTicked) {
  var ticked = [], rest = [];
  (rows || []).forEach(function (r) {
    if (isTicked(r)) ticked.push(r); else rest.push(r);
  });
  return ticked.concat(rest);
}
function wireWizardModels(scope) {
  if (isNode) return;
  var root = scope || document;
  if (!root.querySelectorAll) return;
  root.querySelectorAll("[data-wizard-models]").forEach(function (box) {
    if (box.getAttribute("data-wizard-wired") === "1") return;
    box.setAttribute("data-wizard-wired", "1");
    var search = box.querySelector("[data-wizard-model-search]");
    var countEl = box.querySelector("[data-wizard-model-count]");
    var summarySpan = countEl ? countEl.textContent : "";
    var label = summarySpan.replace(/^Models from\s+/, "").replace(/\s*\(\d+ chosen\)\s*$/, "");
    function syncCount() {
      var n = 0;
      box.querySelectorAll("input[name='models']").forEach(function (cb) { if (cb.checked) n++; });
      if (countEl) countEl.textContent = wizardChosenText(label, n);
    }
    /* wm2: ticking a model lifts it (and the other ticked ones) to
    the top of the list so the chosen set stays visible. Server
    already renders pre-ticked first; this keeps USER ticks first
    too. Search filter (row.hidden) is unaffected by reparenting. */
    // data-wizard-ticked-first: list container marked in the template.
    function hoistTicked() {
      var list = box.querySelector(".wiz-models-list[data-wizard-ticked-first]") || box.querySelector(".wiz-models-list");
      if (!list) return;
      var rows = Array.prototype.slice.call(box.querySelectorAll("[data-wizard-model-row]"));
      var ordered = wizardTickedFirst(rows, function (row) {
        var cb = row.querySelector("input[name='models']");
        return !!(cb && cb.checked);
      });
      ordered.forEach(function (row) { list.appendChild(row); });
    }
    if (search) {
      search.addEventListener("input", function () {
        box.querySelectorAll("[data-wizard-model-row]").forEach(function (row) {
          row.hidden = !wizardModelMatches(row.getAttribute("data-model") || row.textContent, search.value);
        });
      });
    }
    box.querySelectorAll("input[name='models']").forEach(function (cb) {
      cb.addEventListener("change", function () { hoistTicked(); syncCount(); });
    });
    syncCount();
  });
}
/* Per-key model picker (12-28): searchable bounded list. Typing in
 * the search box only filters rows — it never triggers a save (the
 * input has no name, so it is excluded from the autosave body too).
 * Ticking a box updates the closed summary line; the existing
 * data-autosave path saves the change. */
function keyModelMatches(text, search) {
  var q = String(search || "").trim().toLowerCase();
  if (!q) return true;
  return String(text || "").toLowerCase().indexOf(q) !== -1;
}
function keyModelsSummaryText(n) {
  return n === 0 ? "Models: All" : "Models: " + n + " chosen";
}
function wireKeyModels(scope) {
  if (isNode) return;
  var root = scope || document;
  if (!root.querySelectorAll) return;
  root.querySelectorAll("[data-key-models]").forEach(function (box) {
    if (box.getAttribute("data-key-models-wired") === "1") return;
    box.setAttribute("data-key-models-wired", "1");
    var summary = box.querySelector("summary");
    var search = box.querySelector("[data-key-model-search]");
    function syncCount() {
      var n = 0;
      box.querySelectorAll("input[name='allowed_models']").forEach(function (cb) { if (cb.checked) n++; });
      if (summary) summary.textContent = keyModelsSummaryText(n);
    }
    if (search) {
      search.addEventListener("input", function () {
        box.querySelectorAll("[data-key-model-row]").forEach(function (row) {
          row.hidden = !keyModelMatches(row.textContent, search.value);
        });
      });
    }
    box.querySelectorAll("input[name='allowed_models']").forEach(function (cb) {
      cb.addEventListener("change", syncCount);
    });
    syncCount();
  });
}
function judgeFallbackReasoning(value) {
  var v = typeof value === "string" ? value : "";
  return v === "" || v === "low" || v === "medium" || v === "high" || v === "xhigh" || v === "max" ? v : "";
}
function judgeFallbackNormalize(list) {
  if (!Array.isArray(list)) return [];
  return list.filter(function (e) { return e && String(e.provider || "").trim() && String(e.model || "").trim(); }).map(function (e) {
    return { provider: String(e.provider), model: String(e.model), name: String(e.name || "") };
  });
}
function judgeFallbackLabel(entry) {
  if (!entry) return "";
  var n = String(entry.name || "").trim();
  if (n) return n;
  return String(entry.model || "");
}
function judgeFallbackCanAdd(entry, activeProvider, activeModel) {
  if (!entry) return false;
  var provider = String(entry.provider || "").trim();
  var model = String(entry.model || "").trim();
  if (!provider || !model) return false;
  if (provider === String(activeProvider || "").trim() && model === String(activeModel || "").trim()) return false;
  return true;
}
function judgeFallbackFromOption(value) {
  if (typeof value !== "string") return null;
  var at = value.indexOf("|");
  if (at < 0) return null;
  var provider = value.slice(0, at);
  var model = value.slice(at + 1);
  if (!provider.trim() || !model.trim()) return null;
  return { provider: provider, model: model, name: "" };
}
function judgeFallbackMove(list, index, dir) {
  var src = Array.isArray(list) ? list.slice() : [];
  if (index < 0 || index >= src.length) return src;
  var j = dir === "up" ? index - 1 : dir === "down" ? index + 1 : -1;
  if (j < 0 || j >= src.length) return src.slice();
  var t = src[index];
  src[index] = src[j];
  src[j] = t;
  return src;
}
function judgeFallbackRemove(list, index) {
  var src = Array.isArray(list) ? list.slice() : [];
  if (index < 0 || index >= src.length) return src;
  src.splice(index, 1);
  return src;
}
function audioChainAdd(list, ref) {
  var src = Array.isArray(list) ? list.slice() : [];
  var r = (ref == null ? "" : String(ref)).trim();
  if (!r || src.indexOf(r) >= 0) return src;
  src.push(r);
  return src;
}
function audioChainMove(list, index, dir) {
  var src = Array.isArray(list) ? list.slice() : [];
  if (index < 0 || index >= src.length) return src;
  var j = dir === "up" ? index - 1 : dir === "down" ? index + 1 : -1;
  if (j < 0 || j >= src.length) return src.slice();
  var t = src[index];
  src[index] = src[j];
  src[j] = t;
  return src;
}
function audioChainRemove(list, index) {
  var src = Array.isArray(list) ? list.slice() : [];
  if (index < 0 || index >= src.length) return src;
  src.splice(index, 1);
  return src;
}
// C1: a grouped-label row stands for a group of underlying saved refs.
// A group is either a plain refs array or a {label, refs} object (the
// wiring's shape); move/remove act on the whole group and preserve
// the group's shape. Flattening yields the hidden chain with curated
// member order/exclusions intact.
function audioChainGroupRefs(group) {
  if (Array.isArray(group)) return group;
  return group && Array.isArray(group.refs) ? group.refs : [];
}
function audioChainGroupWithRefs(group, refs) {
  if (Array.isArray(group)) return refs;
  var copy = {};
  if (group) for (var k in group) copy[k] = group[k];
  copy.refs = refs;
  return copy;
}
function audioChainGroupFlatten(groups) {
  var out = [];
  (Array.isArray(groups) ? groups : []).forEach(function (g) {
    audioChainGroupRefs(g).forEach(function (r) {
      var t = (r == null ? "" : String(r)).trim();
      if (t) out.push(t);
    });
  });
  return out;
}
function audioChainGroupMove(groups, index, dir) {
  var src = (Array.isArray(groups) ? groups : []).map(function (g) { return audioChainGroupWithRefs(g, audioChainGroupRefs(g).slice()); });
  if (index < 0 || index >= src.length) return src;
  var j = dir === "up" ? index - 1 : dir === "down" ? index + 1 : -1;
  if (j < 0 || j >= src.length) return src;
  var t = src[index];
  src[index] = src[j];
  src[j] = t;
  return src;
}
function audioChainGroupRemove(groups, index) {
  var src = (Array.isArray(groups) ? groups : []).map(function (g) { return audioChainGroupWithRefs(g, audioChainGroupRefs(g).slice()); });
  if (index < 0 || index >= src.length) return src;
  src.splice(index, 1);
  return src;
}
function audioChainValidCustom(text) {
  if (typeof text !== "string") return false;
  var t = text.trim();
  var at = t.indexOf("/");
  if (at < 0) return false;
  return !!t.slice(0, at).trim() && !!t.slice(at + 1).trim();
}
function wireJudgeFallbacks(scope) {
  var el = scope && scope.querySelector ? scope : null;
  var form = document.getElementById("judge-pick-form");
  if (!form) return;
  var root = el && el.querySelector ? el : form;
  var hidden = root.querySelector("#judge-fallbacks-json") || form.querySelector("#judge-fallbacks-json");
  if (!hidden || hidden.getAttribute("data-judge-fallbacks-wired") === "1") return;
  hidden.setAttribute("data-judge-fallbacks-wired", "1");
  var addSel = root.querySelector("#judge-fallback-add") || form.querySelector("#judge-fallback-add");
  var addBtn = root.querySelector("#judge-fallback-add-btn") || form.querySelector("#judge-fallback-add-btn");
  function readList() {
    try {
      var v = JSON.parse(hidden.value || "[]");
      if (!Array.isArray(v)) return [];
      return judgeFallbackNormalize(v);
    } catch (e) { return []; }
  }
  function activePair() {
    var modelSel = document.getElementById("judge-model-sel");
    var opt = modelSel && modelSel.options ? modelSel.options[modelSel.selectedIndex] : null;
    var dprov = opt && opt.getAttribute ? (opt.getAttribute("data-provider") || "") : "";
    var prov = dprov === "openrouter" ? "openrouter" : "local-judge";
    return { provider: prov, model: modelSel ? modelSel.value : "" };
  }
  // Server-rendered per-row markers (not-available / status incl.
  // the resting ice crystal) are not in the hidden JSON, so a JS rebuild
  // preserves them by cloning the live span keyed by provider|model.
  function cloneStatusNode(node) {
    if (!node) return null;
    if (typeof node.cloneNode === "function") return node.cloneNode(true);
    var c = document.createElement(node.tagName || "span");
    c.className = node.className || "";
    c.textContent = node.textContent || "";
    return c;
  }
  function captureRowStatus(lst) {
    var map = {};
    if (!lst || !lst.querySelectorAll) return map;
    Array.prototype.forEach.call(lst.querySelectorAll(".judge-fallback-row"), function (row) {
      var key = (row.getAttribute("data-fallback-provider") || "") + "|" + (row.getAttribute("data-fallback-model") || "");
      var keep = {};
      var unavEl = row.querySelector ? row.querySelector(".judge-fallback-unavailable") : null;
      var statusEl = row.querySelector ? row.querySelector(".judge-fallback-status") : null;
      if (unavEl) keep.unavailable = cloneStatusNode(unavEl);
      if (statusEl && ((statusEl.textContent || "").trim() || (statusEl.querySelector && statusEl.querySelector(".cool-mark")))) keep.status = cloneStatusNode(statusEl);
      if (keep.unavailable || keep.status) map[key] = keep;
    });
    return map;
  }
  function appendPreserved(li, entry, saved) {
    if (!saved) return;
    var keep = saved[entry.provider + "|" + entry.model];
    if (!keep) return;
    if (keep.unavailable) { li.appendChild(document.createTextNode(" ")); li.appendChild(keep.unavailable); }
    if (keep.status) { li.appendChild(document.createTextNode(" ")); li.appendChild(keep.status); }
  }
  // Mirror the template's Test button + result span (routers_decisions.html)
  // in every JS rebuild; wireJudgeTest handles clicks via [data-judge-test].
  function appendJudgeTest(actions, entry, label) {
    var testBtn = document.createElement("button");
    testBtn.type = "button";
    testBtn.className = "btn-secondary judge-test-btn";
    testBtn.setAttribute("data-judge-test", "");
    testBtn.setAttribute("data-provider", entry.provider);
    testBtn.setAttribute("data-model", entry.model);
    testBtn.setAttribute("aria-label", "Test fallback " + label);
    testBtn.textContent = "Test";
    actions.appendChild(document.createTextNode(" "));
    actions.appendChild(testBtn);
    var testResult = document.createElement("span");
    testResult.className = "judge-test-result";
    testResult.setAttribute("data-judge-test-result", "");
    testResult.setAttribute("role", "status");
    actions.appendChild(document.createTextNode(" "));
    actions.appendChild(testResult);
  }
  function writeList(list) {
    hidden.value = JSON.stringify(list);
    var lst = root.querySelector("#judge-fallback-list") || form.querySelector("#judge-fallback-list");
    if (lst) {
      var savedStatus = captureRowStatus(lst);
      lst.innerHTML = "";
      if (!list.length) {
        var empty = document.createElement("li");
        empty.className = "muted judge-fallback-empty";
        empty.textContent = "No fallback judges configured.";
        lst.appendChild(empty);
      }
      list.forEach(function (entry, i) {
        var li = document.createElement("li");
        li.className = "judge-fallback-row";
        li.setAttribute("data-fallback-provider", entry.provider);
        li.setAttribute("data-fallback-model", entry.model);
        var label = judgeFallbackLabel(entry);
        var num = document.createElement("span");
        num.className = "judge-fallback-num";
        num.textContent = (i + 1) + ".";
        var lab = document.createElement("span");
        lab.className = "judge-fallback-label";
        lab.textContent = label;
        var mod = document.createElement("span");
        mod.className = "judge-fallback-model";
        mod.textContent = entry.provider + " \u2014 " + entry.model;
        li.appendChild(num);
        li.appendChild(document.createTextNode(" "));
        li.appendChild(lab);
        li.appendChild(document.createTextNode(" "));
        li.appendChild(mod);
        appendPreserved(li, entry, savedStatus);
        var actions = document.createElement("span");
        actions.className = "judge-fallback-actions";
        li.appendChild(document.createTextNode(" "));
        li.appendChild(actions);
        var up = document.createElement("button");
        up.type = "button";
        up.className = "btn-icon";
        up.setAttribute("data-fallback-move", "up");
        up.setAttribute("aria-label", "Move fallback " + label + " up");
        up.textContent = "\u2191";
        if (i === 0) up.disabled = true;
        var down = document.createElement("button");
        down.type = "button";
        down.className = "btn-icon";
        down.setAttribute("data-fallback-move", "down");
        down.setAttribute("aria-label", "Move fallback " + label + " down");
        down.textContent = "\u2193";
        if (i === list.length - 1) down.disabled = true;
        var rm = document.createElement("button");
        rm.type = "button";
        rm.className = "btn-icon";
        rm.setAttribute("data-fallback-remove", "");
        rm.setAttribute("aria-label", "Remove fallback " + label);
        rm.textContent = "\u00d7";
        actions.appendChild(up);
        actions.appendChild(document.createTextNode(" "));
        actions.appendChild(down);
        actions.appendChild(document.createTextNode(" "));
        actions.appendChild(rm);
        appendJudgeTest(actions, entry, label);
        lst.appendChild(li);
      });
    }
    if (addSel) {
      var active = activePair();
      Array.prototype.forEach.call(addSel.options, function (o) {
        var e = judgeFallbackFromOption(o.value);
        if (!e) { o.disabled = false; return; }
        var dup = list.some(function (x) { return x.provider === e.provider && x.model === e.model; });
        var isActive = e.provider === active.provider && e.model === active.model;
        o.disabled = dup || isActive;
      });
    }
    hidden.dispatchEvent(new Event("change", { bubbles: true }));
  }
  if (addBtn) {
    addBtn.addEventListener("click", function (ev) {
      ev.preventDefault();
      if (!addSel) return;
      var entry = judgeFallbackFromOption(addSel.value);
      if (!entry) return;
      var list = readList();
      var active = activePair();
      if (!judgeFallbackCanAdd(entry, active.provider, active.model)) return;
      if (list.some(function (x) { return x.provider === entry.provider && x.model === entry.model; })) return;
      list.push(entry);
      writeList(list);
      addSel.value = "";
    });
  }
  // Delegated row clicks: guard on the (persistent) form so repeated
  // wiring cannot stack listeners; the handler reads the current
  // hidden input + list live from the DOM on each click, so it stays
  // correct after refreshJudgeCardsInPlace swaps the card contents.
  if (form.getAttribute("data-judge-fallbacks-rows") !== "1") {
    form.setAttribute("data-judge-fallbacks-rows", "1");
    form.addEventListener("click", function (ev) {
      var btn = ev.target && ev.target.closest ? ev.target.closest("[data-fallback-move], [data-fallback-remove]") : null;
      if (!btn) return;
      var lstEl = form.querySelector("#judge-fallback-list");
      if (!lstEl || !lstEl.contains(btn)) return;
      ev.preventDefault();
      var liveHidden = form.querySelector("#judge-fallbacks-json");
      if (!liveHidden) return;
      var rows = Array.prototype.slice.call(lstEl.querySelectorAll(".judge-fallback-row"));
      var idx = -1;
      var row = btn.closest ? btn.closest(".judge-fallback-row") : null;
      if (row) idx = rows.indexOf(row);
      if (idx < 0) return;
      var list;
      try {
        var v = JSON.parse(liveHidden.value || "[]");
        list = judgeFallbackNormalize(v);
      } catch (e) { list = []; }
      var next = btn.hasAttribute("data-fallback-remove")
        ? judgeFallbackRemove(list, idx)
        : judgeFallbackMove(list, idx, btn.getAttribute("data-fallback-move"));
      // Reuse the captured writer when it targets this form's current
      // nodes; after a card swap the hidden input is new, so write
      // through the live one (same DOM rebuild + change dispatch).
      var scopeHidden = hidden;
      var scopeRoot = root;
      if (scopeHidden === liveHidden) {
        writeList(next);
      } else {
        liveHidden.value = JSON.stringify(next);
        var liveList = lstEl;
        var savedStatusLive = captureRowStatus(liveList);
        liveList.innerHTML = "";
        if (!next.length) {
          var emptyEl = document.createElement("li");
          emptyEl.className = "muted judge-fallback-empty";
          emptyEl.textContent = "No fallback judges configured.";
          liveList.appendChild(emptyEl);
        }
        next.forEach(function (entry, i) {
          var li = document.createElement("li");
          li.className = "judge-fallback-row";
          li.setAttribute("data-fallback-provider", entry.provider);
          li.setAttribute("data-fallback-model", entry.model);
          var label = judgeFallbackLabel(entry);
          var numEl = document.createElement("span");
          numEl.className = "judge-fallback-num";
          numEl.textContent = (i + 1) + ".";
          var labEl = document.createElement("span");
          labEl.className = "judge-fallback-label";
          labEl.textContent = label;
          var modEl = document.createElement("span");
          modEl.className = "judge-fallback-model";
          modEl.textContent = entry.provider + " \u2014 " + entry.model;
          li.appendChild(numEl);
          li.appendChild(document.createTextNode(" "));
          li.appendChild(labEl);
          li.appendChild(document.createTextNode(" "));
          li.appendChild(modEl);
          appendPreserved(li, entry, savedStatusLive);
          var actionsEl = document.createElement("span");
          actionsEl.className = "judge-fallback-actions";
          li.appendChild(document.createTextNode(" "));
          li.appendChild(actionsEl);
          var upEl = document.createElement("button");
          upEl.type = "button"; upEl.className = "btn-icon";
          upEl.setAttribute("data-fallback-move", "up");
          upEl.setAttribute("aria-label", "Move fallback " + label + " up");
          upEl.textContent = "\u2191";
          if (i === 0) upEl.disabled = true;
          var downEl = document.createElement("button");
          downEl.type = "button"; downEl.className = "btn-icon";
          downEl.setAttribute("data-fallback-move", "down");
          downEl.setAttribute("aria-label", "Move fallback " + label + " down");
          downEl.textContent = "\u2193";
          if (i === next.length - 1) downEl.disabled = true;
          var rmEl = document.createElement("button");
          rmEl.type = "button"; rmEl.className = "btn-icon";
          rmEl.setAttribute("data-fallback-remove", "");
          rmEl.setAttribute("aria-label", "Remove fallback " + label);
          rmEl.textContent = "\u00d7";
          actionsEl.appendChild(upEl);
          actionsEl.appendChild(document.createTextNode(" "));
          actionsEl.appendChild(downEl);
          actionsEl.appendChild(document.createTextNode(" "));
          actionsEl.appendChild(rmEl);
          appendJudgeTest(actionsEl, entry, label);
          liveList.appendChild(li);
        });
        liveHidden.dispatchEvent(new Event("change", { bubbles: true }));
      }
    });
  }
}
function wireEmbeddings(scope) {
  try {
    var root = scope && scope.querySelector ? scope : (typeof document !== "undefined" ? document : null);
    if (!root || !root.querySelector) return;
    var form = root.querySelector("#embeddings-form") || (root.id === "embeddings-form" ? root : null);
    if (!form) return;
    var hidden = form.querySelector("[name='embeddings']");
    if (!hidden || hidden.getAttribute("data-embeddings-wired") === "1") return;
    hidden.setAttribute("data-embeddings-wired", "1");
    var addSel = form.querySelector("select[data-embeddings-add]");
    var addBtn = form.querySelector("[data-embeddings-add-btn]");
    function readList() { try { var v = JSON.parse(hidden.value || "[]"); return Array.isArray(v) ? v.filter(function (e) { return typeof e === "string" && e.trim(); }).map(function (e) { return e.trim(); }) : []; } catch (e) { return []; } }
    function writeList(list) { hidden.value = JSON.stringify(list); hidden.dispatchEvent(new Event("change", { bubbles: true })); }
    if (addBtn && addSel) addBtn.addEventListener("click", function (ev) { ev.preventDefault(); if (!addSel.value) return; var list = readList(); var next = audioChainAdd(list, addSel.value); if (next.length === list.length) return; addSel.value = ""; writeList(next); });
    form.addEventListener("click", function (ev) {
      var btn = ev.target && ev.target.closest ? ev.target.closest("[data-embeddings-remove]") : null;
      if (!btn) return;
      ev.preventDefault();
      var row = btn.closest ? btn.closest(".audio-chain-row") : null;
      var ref = row && row.getAttribute ? row.getAttribute("data-embeddings-ref") : "";
      if (!ref) return;
      writeList(readList().filter(function (x) { return x !== ref; }));
    });
  } catch (e) { /* best-effort: noscript Save still works */ }
}
function wireRepairQualityTest(scope) {
  try {
    var root = scope && scope.querySelector ? scope : null;
    var forms = [];
    if (root) {
      if (root.querySelectorAll) {
        try { forms = Array.prototype.slice.call(root.querySelectorAll("form.repair-quality-form")); } catch (e) { forms = []; }
      }
      if (root.tagName === "FORM" && root.classList && root.classList.contains("repair-quality-form")) forms.push(root);
    }
    if (!forms.length && typeof document !== "undefined" && document.querySelectorAll) {
      forms = Array.prototype.slice.call(document.querySelectorAll("form.repair-quality-form"));
    }
    forms.forEach(function (form) {
      if (!form || form.getAttribute("data-repair-quality-wired") === "1") return;
      form.setAttribute("data-repair-quality-wired", "1");
      var statusEl = form.querySelector("[data-repair-quality-status]");
      var btn = form.querySelector("button[type='submit']");
      function reveal() { if (statusEl) statusEl.hidden = false; }
      if (btn) btn.addEventListener("click", function () { reveal(); });
      form.addEventListener("submit", function () {
        reveal();
        if (btn) btn.disabled = true;
      });
    });
  } catch (e) { /* best-effort: plain POST + redirect still works */ }
}
function wireAudioChains(scope) {
  var root = scope && scope.querySelector ? scope : null;
  var forms = [];
  if (root) {
    if (root.querySelectorAll) {
      try { forms = Array.prototype.slice.call(root.querySelectorAll("form[data-audio-chain]")); } catch (e) { forms = []; }
    }
    if (root.tagName === "FORM" && root.hasAttribute && root.hasAttribute("data-audio-chain")) forms.push(root);
  }
  if (!forms.length && typeof document !== "undefined" && document.querySelectorAll) {
    forms = Array.prototype.slice.call(document.querySelectorAll("form[data-audio-chain]"));
  }
  forms.forEach(function (form) {
    var hidden = form.querySelector("[name='audio_chain']");
    if (!hidden || hidden.getAttribute("data-audio-chain-wired") === "1") return;
    hidden.setAttribute("data-audio-chain-wired", "1");
    var modeEl = form.querySelector("[name='audio_mode']");
    var mode = modeEl ? String(modeEl.value || "") : "";
    var prefix = mode === "speech" ? "speech" : "transcription";
    var voiceConnsAttr = form.getAttribute("data-voice-conns") || "";
    var voiceConns = voiceConnsAttr ? voiceConnsAttr.split(",") : [];
    function voiceSupported(ref) {
      if (!voiceConns.length) return false;
      var slash = ref.indexOf("/");
      return slash > 0 && voiceConns.indexOf(ref.slice(0, slash)) >= 0;
    }
    function currentVoices() {
      var map = {};
      var inputs = form.querySelectorAll('input[name^="speech_voice:"]');
      for (var i = 0; i < inputs.length; i++) {
        var nm = inputs[i].getAttribute("name") || "";
        if (nm.indexOf("speech_voice:") === 0) map[nm.slice("speech_voice:".length)] = inputs[i].value;
      }
      return map;
    }
    var addSel = form.querySelector("select[data-audio-add]");
    var addBtn = form.querySelector("[data-audio-add-btn]");
    var statusEl = form.querySelector("[data-audio-status]");
    function readList() {
      try {
        var v = JSON.parse(hidden.value || "[]");
        if (!Array.isArray(v)) return [];
        return v.filter(function (e) { return typeof e === "string" && e.trim(); }).map(function (e) { return e.trim(); });
      } catch (e) { return []; }
    }
    function setStatus(msg) {
      if (statusEl) statusEl.textContent = msg;
    }
    // Groups are derived from the rendered rows: each row's label is
    // its display ref, its data-audio-group the underlying saved refs
    // (fallback: the label itself). Flattening the groups is the
    // hidden chain state, so grouped rows move/remove as a unit
    // while curated per-provider refs stay intact (C1).
    function currentGroups() {
      var lst = form.querySelector(".audio-chain-list");
      var groups = [];
      if (lst && lst.querySelectorAll) {
        Array.prototype.slice.call(lst.querySelectorAll(".audio-chain-row")).forEach(function (row) {
          var label = row.getAttribute ? String(row.getAttribute("data-audio-ref") || "") : "";
          var refs = [];
          try {
            var raw = row.getAttribute ? row.getAttribute("data-audio-group") : null;
            var parsed = raw ? JSON.parse(raw) : null;
            if (Array.isArray(parsed)) refs = parsed.filter(function (e) { return typeof e === "string" && e.trim(); }).map(function (e) { return e.trim(); });
          } catch (e) { refs = []; }
          if (!refs.length && label) refs = [label];
          if (label && refs.length) groups.push({ label: label, refs: refs });
        });
      }
      if (!groups.length) {
        groups = readList().map(function (r) { return { label: r, refs: [r] }; });
      }
      return groups;
    }
    function flattenGroups(groups) {
      return audioChainGroupFlatten(groups);
    }
    function writeGroups(groups) {
      hidden.value = JSON.stringify(flattenGroups(groups));
      renderRows(groups);
      hidden.dispatchEvent(new Event("change", { bubbles: true }));
    }
    function rebuildRow(li, group, i, total, voices) {
      var ref = group.label;
      li.className = "audio-chain-row";
      li.setAttribute("data-audio-ref", ref);
      li.setAttribute("data-audio-group", JSON.stringify(group.refs));
      var num = document.createElement("span");
      num.className = "audio-chain-num";
      num.textContent = (i + 1) + ".";
      var lab = document.createElement("span");
      lab.className = "audio-chain-label";
      lab.textContent = ref;
      li.appendChild(num);
      li.appendChild(document.createTextNode(" "));
      li.appendChild(lab);
      if (voiceSupported(ref)) {
        var voiceWrap = document.createElement("label");
        voiceWrap.className = "audio-chain-voice";
        voiceWrap.appendChild(document.createTextNode("Voice "));
        var vin = document.createElement("input");
        vin.type = "text";
        vin.name = "speech_voice:" + ref;
        vin.value = (voices && voices[ref]) || "";
        vin.placeholder = "voice id";
        vin.setAttribute("autocomplete", "off");
        vin.setAttribute("spellcheck", "false");
        voiceWrap.appendChild(vin);
        li.appendChild(voiceWrap);
      }
      var actions = document.createElement("span");
      actions.className = "audio-chain-actions";
      var up = document.createElement("button");
      up.type = "button";
      up.className = "btn-icon";
      up.setAttribute("data-audio-move", "up");
      up.setAttribute("aria-label", "Move " + ref + " up");
      up.textContent = "\u2191";
      if (i === 0) up.disabled = true;
      var down = document.createElement("button");
      down.type = "button";
      down.className = "btn-icon";
      down.setAttribute("data-audio-move", "down");
      down.setAttribute("aria-label", "Move " + ref + " down");
      down.textContent = "\u2193";
      if (i === total - 1) down.disabled = true;
      var rm = document.createElement("button");
      rm.type = "button";
      rm.className = "btn-icon";
      rm.setAttribute("data-audio-remove", "");
      rm.setAttribute("aria-label", "Remove " + ref);
      rm.textContent = "\u00d7";
      actions.appendChild(up);
      actions.appendChild(document.createTextNode(" "));
      actions.appendChild(down);
      actions.appendChild(document.createTextNode(" "));
      actions.appendChild(rm);
      li.appendChild(actions);
    }
    function renderRows(groups) {
      var lst = form.querySelector(".audio-chain-list");
      if (!lst) return;
      var voices = currentVoices();
      lst.innerHTML = "";
      if (!groups.length) {
        var emptyEl = document.createElement("li");
        emptyEl.className = "muted audio-chain-empty";
        emptyEl.textContent = "Chain is empty. Add a model below to set the order this mode tries.";
        lst.appendChild(emptyEl);
        return;
      }
      groups.forEach(function (group, i) {
        var li = document.createElement("li");
        rebuildRow(li, group, i, groups.length, voices);
        lst.appendChild(li);
      });
    }
    function syncAddOptions(groups) {
      if (!addSel || !addSel.options) return;
      var flat = flattenGroups(groups);
      Array.prototype.forEach.call(addSel.options, function (o) {
        if (!o.value) { o.disabled = false; return; }
        o.disabled = flat.indexOf(o.value) >= 0 || groups.some(function (g) { return g.label === o.value; });
      });
    }
    if (addBtn) {
      addBtn.addEventListener("click", function (ev) {
        ev.preventDefault();
        if (!addSel || !addSel.value) return;
        var groups = currentGroups();
        var list = flattenGroups(groups);
        var value = addSel.value;
        var next = audioChainAdd(list, value);
        if (next.length === list.length) return;
        if (groups.some(function (g) { return g.label === value; })) return;
        addSel.value = "";
        setStatus("");
        groups.push({ label: value, refs: [value] });
        writeGroups(groups);
        syncAddOptions(groups);
      });
    }
    if (form.getAttribute("data-audio-chain-rows") !== "1") {
      form.setAttribute("data-audio-chain-rows", "1");
      form.addEventListener("click", function (ev) {
        var btn = ev.target && ev.target.closest ? ev.target.closest("[data-audio-move], [data-audio-remove]") : null;
        if (!btn) return;
        var lstEl = form.querySelector(".audio-chain-list");
        if (!lstEl || !lstEl.contains(btn)) return;
        ev.preventDefault();
        var liveHidden = form.querySelector("[name='audio_chain']");
        if (!liveHidden) return;
        var rows = Array.prototype.slice.call(lstEl.querySelectorAll(".audio-chain-row"));
        var row = btn.closest ? btn.closest(".audio-chain-row") : null;
        var idx = row ? rows.indexOf(row) : -1;
        if (idx < 0) return;
        var groups = currentGroups();
        if (idx >= groups.length) return;
        groups = btn.hasAttribute("data-audio-remove")
          ? audioChainGroupRemove(groups, idx)
          : audioChainGroupMove(groups, idx, btn.getAttribute("data-audio-move"));
        liveHidden.value = JSON.stringify(flattenGroups(groups));
        renderRows(groups);
        syncAddOptions(groups);
        liveHidden.dispatchEvent(new Event("change", { bubbles: true }));
      });
    }
    var _ = prefix;
  });
}
function wireJudgePick() {
    var form = document.getElementById("judge-pick-form");
    if (!form || form.getAttribute("data-judge-pick-wired") === "1") return;
    form.setAttribute("data-judge-pick-wired", "1");
    var modelSel = document.getElementById("judge-model-sel");
    if (!modelSel) return;
    var opts = [];
    try {
      var el = form.querySelector("[data-judge-options]");
      if (el) opts = JSON.parse(el.textContent || "[]");
    } catch (e) { opts = []; }
    var zdrMap = {};
    (opts || []).forEach(function (o) { if (o && o.value) zdrMap[o.value] = !!o.zdrPrivate; });
    var zdrOnlyCb = form.querySelector("[data-zdr-only]");
    function syncZdr() {
      var zdrOnly = zdrOnlyCb ? !!zdrOnlyCb.checked : false;
      Array.prototype.forEach.call(modelSel.options, function (o) {
        var domPrivate = o.getAttribute && o.getAttribute("data-zdr-private") === "1";
        var priv = domPrivate || !!zdrMap[o.value];
        o.hidden = zdrOnly && !priv && o.value !== modelSel.value;
      });
    }
    modelSel.addEventListener("change", syncZdr);
    if (zdrOnlyCb) zdrOnlyCb.addEventListener("change", syncZdr);
    syncZdr();
  }

  function wireNewKeyDone() {
    // #20: Done is a plain link to the keys list; only legacy buttons hide the box.
    var done = document.getElementById("new-key-done");
    if (!done || done.tagName === "A") return;
    done.addEventListener("click", function () {
      var box = document.querySelector(".new-key-box");
      if (box) box.remove();
    });
  }

  // #20: choosing an owner account presets the Profile picker to that
  // user's profile (data-profile on the option; empty = leave as is).
  function wireOwnerNew() {
    var sel = document.getElementById("owner-select");
    if (!sel) return;
    var prof = document.querySelector('#create-key-form select[name="profile"]');
    if (!prof) return;
    sel.addEventListener("change", function () {
      var opt = sel.options[sel.selectedIndex];
      var want = opt ? (opt.getAttribute("data-profile") || "") : "";
      if (!want) return;
      for (var i = 0; i < prof.options.length; i++) {
        if (String(prof.options[i].value).toLowerCase() === want.toLowerCase()) { prof.selectedIndex = i; return; }
      }
    });
  }
  if (isNode) { Object.assign(module.exports, { wireOwnerNew: wireOwnerNew, wireNewKeyDone: wireNewKeyDone }); }

  // Spend-cap period/basis matter only when a cap is chosen; no-JS
  // keeps both fields visible and submits the same defaults.
  function wireBudgetExtra() {
    var sel = document.querySelector('#create-key-form select[name="budget_amount"]');
    var wrap = document.getElementById("budget-extra");
    if (!sel || !wrap) return;
    function sync() { wrap.classList.toggle("is-hidden", !sel.value); }
    sel.addEventListener("change", sync);
    sync();
  }

  function wireSaveState() {
    var form = document.getElementById("router-form") || document.getElementById("roles-form");
    if (!form) return;
    // form[data-autosave] owns its status now; skip the dirty text.
    if (form.hasAttribute("data-autosave")) return;
    form.addEventListener("input", function () { setDirty(true); });
    form.addEventListener("change", function () { setDirty(true); });
  }

  /* --- Auto-save (2026-12-27): forms opt in with data-autosave.
     Selects/checkboxes save at once; typed fields save on change/
     blur or a short pause — never while typing a secret. Saves are
     serialized per form (dr-autosave-queue): one in flight, the
     newest pending value wins, so an older save can never overwrite
     a newer one. A small status line (dr-autosave-status) replaces
     the old Save/Discard bar. No-submit (JS-off) forms still work:
     the button is only hidden when this script wires the form.
     autosave2 (2026-12-27): ONE serialized queue per page, one
     request in flight; every save carries the last known revision
     and takes the new one from the reply. No separate beacon path:
     leaving pushes through the same queue with fetch keepalive, so
     the revision gate cannot be bypassed. Returning to the page
     refreshes the revision (pageshow + visibility-visible). On a
     conflict the latest form is reloaded and the pending change
     re-applied once — never stick; if it cannot be applied the user
     is told. A structural action first folds in the pending typed
     value before its own save runs. --- */
  var autosaveQueues = {};

  function autosaveStatus(form, msg, bad) {
    var el = form.querySelector("[data-autosave-status]") || document.getElementById("save-state");
    if (el) {
      el.textContent = msg;
      el.classList.toggle("autosave-error", !!bad);
    }
    announce(msg);
  }

  // Mid-tier errors must be visible where the user is tapping, not only in
  // the #save-state line at page top. One inline alert per router-form,
  // field-error class (existing CSS); never data-autosave-status, so
  // autosaveStatus keeps targeting the top line.
  function clearTierInlineError(form) {
    if (!form || !form.querySelectorAll) return;
    form.querySelectorAll("[data-tier-inline-error]").forEach(function (n) { if (n.remove) n.remove(); });
  }

  function showTierInlineError(form, msg, anchorEl) {
    if (!form || !msg || typeof document === "undefined") return;
    clearTierInlineError(form);
    var p = document.createElement("p");
    p.className = "field-error";
    p.setAttribute("role", "alert");
    p.setAttribute("data-tier-inline-error", "");
    p.textContent = msg;
    var host = anchorEl && anchorEl.closest ? anchorEl.closest(".line-actions, .tier-actions") : null;
    if (host && host.parentNode) { host.parentNode.insertBefore(p, host.nextSibling); return; }
    var open = form.querySelector ? form.querySelector("details[data-tier][open]") : null;
    var sum = open ? open.querySelector("summary") : null;
    if (sum && sum.parentNode) { sum.parentNode.insertBefore(p, sum.nextSibling); return; }
    if (form.insertBefore) form.insertBefore(p, form.firstChild);
  }

  // autosave2: per-page revision + serialized queue state.
  // autosave3: drBaselineFields is what THIS tab last successfully
  // saved (per field key). Only values changed since then may be
  // re-applied after a 409; everything else keeps the latest form's
  // value, so a stale tab can never revert a newer tab's save.
  var drBaselineFields = {};
  var drSavedWire = {}; // key -> values sent on the successful save
  // Cross-form guard: pending changes are scoped to ONE form. A field
  // belonging to another auto-save form on the same page (Decision tab:
  // per-router + global) is never pending for this form, so a save,
  // retry or reload can only ever carry fields of the form the user
  // changed. Keys are "<formId>|<name>[#idx]" (see fieldKey).
  function drFormScopeId(form) { return (form && (form.id || form.getAttribute("action"))) || ""; }
  function drKeyInForm(key, formId, pending) {
    if (!pending) return false;
    if (!formId) return true;
    return String(key || "").indexOf(formId + "|") === 0;
  }
  // Set of keys with an unsaved change in this tab (dirty marks), for
  // callers/tests that need the pending set without a DOM root.
  function drPendingChanges(marks) { var out = new Set(); Object.keys(marks || {}).forEach(function (k) { if (marks[k] && marks[k].dirty) out.add(k); }); return out; }
  function drSameFieldValue(a, b) {
    // Numeric-looking fields compare by value, not spelling:
    // "0.80" saved by this tab and "0.8" rendered by the server are
    // the same value, so neither counts as changed elsewhere.
    if (a === b) return true;
    var na = Number(String(a).trim()), nb = Number(String(b).trim());
    return String(a).trim() !== "" && String(b).trim() !== "" && !isNaN(na) && !isNaN(nb) && na === nb;
  }
  function drFieldLabel(key, el) {
    if (el) {
      var lm = el.getAttribute && (el.getAttribute("aria-label") || el.getAttribute("data-label"));
      if (lm) return lm;
    }
    var name = String(key || "").split("|")[1] || String(key || "");
    if (!name) return "a change";
    if (name.indexOf("line.") === 0) return "model line " + name.slice(5);
    return name;
  }
  function drCaptureFields(root) {
    var out = {};
    ((root && root.querySelectorAll) ? root.querySelectorAll("input, select, textarea") : []).forEach(function (el) {
      if (!el.name) return;
      out[fieldKey(el)] = { value: el.value, checked: !!el.checked, label: drFieldLabel(fieldKey(el), el) };
    });
    return out;
  }
  function clearSavedFieldMarks(marks, sent) {
    // Drop the dirty mark (and baseline entry) of every field whose
    // CURRENT live value equals what was just saved. A field edited
    // again while the save was in flight keeps its mark and its
    // newer value, so the queued follow-up save still sends it.
    var byKey = {};
    (sent || []).forEach(function (r) { byKey[r.key] = r; });
    Object.keys(marks || {}).forEach(function (k) {
      var hit = byKey[k];
      if (hit && drSameFieldValue(hit.value, marks[k].value) && (!!hit.checked) === (!!marks[k].checked)) delete marks[k];
    });
    return marks;
  }
  function planConflictReapply(opts) {
    // Pure: decide what a 409 retry may re-apply. A pending value
    // reapplies ONLY when the latest form still shows the baseline
    // (last-saved) value for that key — same field changed elsewhere,
    // or the row was structurally changed (key gone), never writes.
    var baseline = (opts && opts.baseline) || {};
    var latest = (opts && opts.latest) || {};
    var labels = (opts && opts.labels) || {};
    var formScope = (opts && opts.formScope) || "";
    var apply = [], drop = [];
    ((opts && opts.pending) || []).forEach(function (r) {
      var base = baseline[r.key];
      var lat = latest[r.key];
      var label = labels[r.key] || r.label || drFieldLabel(r.key, null);
      // Cross-form guard: a pending value from ANOTHER form is never
      // re-applied by this form's retry (and never reported as this
      // form's dropped change). Silent: it belongs to its own form.
      if (formScope && r.key.indexOf(formScope + "|") !== 0) { drop.push({ key: r.key, value: r.value, checked: r.checked, label: label, silent: true }); return; }
      // The revision field itself rides every save but is never a
      // user change: adopt the latest silently, never report it.
      if (r.key.indexOf("config_revision") >= 0) { drop.push({ key: r.key, value: r.value, checked: r.checked, label: label, silent: true }); return; }
      if (!base || !lat) { drop.push({ key: r.key, value: r.value, checked: r.checked, label: label }); return; }
      if (drSameFieldValue(base.value, lat.value) && (!!base.checked) === (!!lat.checked)) {
        apply.push({ key: r.key, value: r.value, checked: r.checked, label: label });
        return;
      }
      drop.push({ key: r.key, value: r.value, checked: r.checked, label: label });
    });
    var seenNames = {}, names = [];
    drop.filter(function (d) { return !d.silent; }).forEach(function (d) {
      if (!seenNames[d.label]) { seenNames[d.label] = 1; names.push(d.label); }
    });
    var message = names.length
      ? "Not saved: " + names.join(", ") + " changed elsewhere (or the lines changed) — the latest settings are shown; re-enter that change if still wanted."
      : "";
    return { apply: apply, drop: drop, message: message };
  }
  function groupBlockedReason(rows, tier) {
    // "Group by model" only merges lines sharing a model (server
    // rule); on different models it silently does nothing, so say
    // why on screen instead (autosave3).
    function baseOf(m) {
      var s = String(m || "");
      // c.model in unit rows is already "a/m1"; a full ref "conn/model"
      // groups by the part after the first slash. Strip it only when
      // the slash form is present in a ref-shaped value.
      var stripped = s.indexOf("/") >= 0 ? s.split("/").slice(1).join("/") : s;
      return stripped.split("#")[0].toLowerCase();
    }
    var rowModels = (rows || []).map(function (row) {
      var s = {};
      ((row && row.cells) || []).forEach(function (c) {
        var m = c && (c.model || c.value || c.ref);
        if (m) s[baseOf(m)] = 1;
      });
      return s;
    }).filter(function (s) { return Object.keys(s).length; });
    if (rowModels.length < 2) return "";
    // Blocked only when NO pair of rows shares a model.
    var models = {};
    rowModels.forEach(function (s) { Object.keys(s).forEach(function (k) { models[k] = 1; }); });
    if (Object.keys(models).length < 2) return "";
    for (var i = 0; i < rowModels.length; i++) {
      for (var j = i + 1; j < rowModels.length; j++) {
        var shared = Object.keys(rowModels[i]).some(function (k) { return rowModels[j][k]; });
        if (shared) return "";
      }
    }
    return "Group by model only groups lines that share the same model. These lines use different models, so nothing was grouped.";
  }
  function unsavedLeaveWarning(statusText) {
    // autosave3: while a save is in flight or has failed, leaving the
    // page can silently lose the last edit (WebKit keepalive is
    // best-effort). Warn before leaving instead.
    var s = String(statusText || "");
    if (/saved/i.test(s) && !/couldn|not saved|unsaved|saving/i.test(s)) return "";
    if (/saving|couldn|not saved|unsaved|changed elsewhere/i.test(s)) return "Your last change may not be saved yet — leaving now could lose it.";
    return "";
  }
  function drRevOf(form) {
    var r = form && form.querySelector("input[name='config_revision']");
    return (r && r.value) || (form && form.getAttribute("data-config-revision")) || "";
  }
  function drSetRev(form, rev) {
    if (!form || !rev) return;
    var r = form.querySelector("input[name='config_revision']");
    if (r) r.value = rev;
    form.setAttribute("data-config-revision", rev);
    drAdoptRevForSiblings(form, rev);
  }
  // Multi-form pages share one config revision: a save in form A
  // bumps it, so sibling forms must adopt the new value (revision
  // only, never their field values) or a later edit in form B would
  // post the stale page-load revision and 409. Same-tab only; other
  // tabs still 409 and retry as before.
  function drAdoptRevForSiblings(form, rev) {
    if (!form || !rev || typeof document === "undefined" || !document.querySelectorAll) return;
    document.querySelectorAll("form[data-autosave]").forEach(function (sib) {
      if (sib === form || !sib.isConnected) return;
      var sr = sib.querySelector("input[name='config_revision']");
      if (sr) sr.value = rev;
      sib.setAttribute("data-config-revision", rev);
    });
  }
  function drQueueKey(form) { return (form.id || form.getAttribute("action") || "form"); }
  function drQueueFor(form) {
    var k = drQueueKey(form);
    if (!autosaveQueues[k]) autosaveQueues[k] = { running: false, pending: false, timer: null, keepalive: false };
    return autosaveQueues[k];
  }
  // Drop a pending structural action after a failed fold: invoke its fail
  // callback (once) so guards set before folding (e.g. drTierInFlight)
  // release. Dropping a fold also clears q.pending: it was set only to
  // hold the fold while the save ran, so leaving it set would skip the
  // 400 revert and make every later tap re-save the rejected form.
  // (No fold = plain queued typing; pending stays for the retry path.)
  function dropAfterFold(q) {
    var fail = q.afterFoldFail;
    var hadFold = !!(q.afterFold || q.afterFoldFail);
    q.afterFold = null;
    q.afterFoldFail = null;
    if (hadFold) q.pending = false;
    if (fail) fail();
  }
  function drFoldPending(form, then, onFail) {
    // A structural action folds in any pending typed value FIRST and
    // only then runs its own save — serialized through the same queue
    // so the two POSTs can never race on the revision. Runs then()
    // once the fold completes (or immediately when nothing pending),
    // and onFail() if the fold save fails.
    if (!form) { if (then) then(); return; }
    var q = drQueueFor(form);
    var hadTimer = !!q.timer;
    if (q.timer) { clearTimeout(q.timer); q.timer = null; }
    if (q.afterFold) { var prev = q.afterFold; q.afterFold = then; q.afterFoldFail = onFail || null; if (prev) prev(); return; }
    if (!hadTimer && !q.running && !q.pending) { if (then) then(); return; }
    q.afterFold = then;
    q.afterFoldFail = onFail || null;
    if (q.running) { q.pending = true; return; }
    if (form.hasAttribute("data-autosave")) autosaveRun(form, q);
    else if (then) { q.afterFold = null; q.afterFoldFail = null; then(); }
  }
  function drReloadForm(form, opts) {
    // Reload the latest rendered form for this page (current URL) and
    // adopt its revision. autosave3: opts.mode "conflict" re-applies
    // ONLY pending values planConflictReapply allows (baseline still
    // shown by the latest form); dropped values are reported by name
    // and never written. Default mode (return-refresh / htmx) keeps
    // the typed-but-unsaved restore for typing still in this tab.
    var url = window.location.pathname + window.location.search;
    return fetch(url, { credentials: "same-origin", headers: { "Accept": "text/html" }, cache: "no-store" })
      .then(function (resp) { return resp.text(); })
      .then(function (html) {
        var tmp = document.createElement("div");
        tmp.innerHTML = html;
        // Find THIS row's latest form by id property (element lookup,
        // not a CSS selector): with several provider rows the first
        // match is the wrong row, and an id containing selector
        // metachars never matches. Only single-autosave-form pages
        // use the fallback.
        var fresh = null;
        var wantId = form.id || "";
        if (wantId) {
          var all = tmp.querySelectorAll("form[data-autosave]");
          for (var fi = 0; fi < all.length; fi++) { if (all[fi].id === wantId) { fresh = all[fi]; break; } }
          // Freshly parsed forms can report an empty id in some
          // contexts; the provider row's hidden id field is stable,
          // so match on it when the id lookup misses.
          if (!fresh) {
            var wantProv = "";
            var idInp = form.querySelector("input[name='id']");
            if (idInp && idInp.value) wantProv = idInp.value;
            if (wantProv) {
              for (var fj = 0; fj < all.length; fj++) {
                var candId = all[fj].querySelector("input[name='id']");
                if (candId && candId.value === wantProv && all[fj].getAttribute("action") === form.getAttribute("action")) { fresh = all[fj]; break; }
              }
            }
          }
          if (!fresh && all.length === 1) fresh = all[0];
        } else {
          fresh = tmp.querySelector("form[data-autosave]");
        }
        if (!fresh) return null;
        var snap = snapshotDirtyFormFields(form);
        var oldRev = drRevOf(form);
        var plan = null;
        var isRevert = !!(opts && opts.mode === "revert");
        if (isRevert) {
          // Rejected save (server 400 or duplicate validation) on
          // router-form: fresh form IS last-saved state. Clear this
          // form's dirty/initial marks + adopt fresh fields as baseline
          // (scoped by form-id prefix, as conflict mode) so the rejected
          // value can never be re-applied/resurrected by a later
          // snapshot, swap restore, or retry. Other forms untouched.
          var revertPrefix = (form.id || "") + "|";
          var freshFields = drCaptureFields(fresh);
          Object.keys(dirtyFieldValues).forEach(function (dk) { if (dk.indexOf(revertPrefix) === 0) delete dirtyFieldValues[dk]; });
          Object.keys(initialFieldValues).forEach(function (ik) { if (ik.indexOf(revertPrefix) === 0) delete initialFieldValues[ik]; });
          Object.keys(freshFields).forEach(function (fk) { drBaselineFields[fk] = freshFields[fk]; });
          Object.keys(drBaselineFields).forEach(function (bk) {
            if (bk.indexOf(revertPrefix) !== 0) return;
            if (!(bk in freshFields)) { delete drBaselineFields[bk]; delete dirtyFieldValues[bk]; delete initialFieldValues[bk]; }
          });
        }
        if (opts && opts.mode === "conflict") {
          var latestFields = drCaptureFields(fresh);
          var labels = {};
          Object.keys(latestFields).forEach(function (k) { labels[k] = latestFields[k].label; });
          snap.forEach(function (r) { if (!labels[r.key]) labels[r.key] = r.label || drFieldLabel(r.key, null); });
          plan = planConflictReapply({ baseline: drBaselineFields, pending: snap, latest: latestFields, labels: labels, formScope: drFormScopeId(form) });
          // Never re-apply a value equal to the baseline: it is not a
          // change this tab made since its last save (e.g. typed
          // "0.80" long ago, rendered "0.8" since). Applying it would
          // overwrite the newer tab's value with the stale spelling.
          plan.apply = plan.apply.filter(function (r) {
            var b = drBaselineFields[r.key];
            return !b || !drSameFieldValue(b.value, r.value) || (!!b.checked) !== (!!r.checked);
          });
          // Dropped values are gone for good in this tab: unmark them
          // so no later snapshot can resurrect them over the latest.
          // Same for filtered-out applies (value == baseline): already
          // saved, never a pending change to carry again.
          plan.drop.forEach(function (d) { delete dirtyFieldValues[d.key]; });
          snap.forEach(function (sr) {
            if (sr.key.indexOf("config_revision") >= 0) { delete dirtyFieldValues[sr.key]; return; }
            var bb = drBaselineFields[sr.key];
            var lat2 = latestFields[sr.key];
            // Value equal to the latest form's value is not a pending
            // change in this tab — unmark it so no later snapshot,
            // restore, or retry can carry it again.
            if (lat2 && drSameFieldValue(lat2.value, sr.value) && (!!lat2.checked) === (!!sr.checked)) delete dirtyFieldValues[sr.key];
            else if (bb && drSameFieldValue(bb.value, sr.value) && (!!bb.checked) === (!!sr.checked)) delete dirtyFieldValues[sr.key];
          });
          // The latest form IS the new saved state for this tab:
          // adopt its values as baseline now (not in
          // captureInitialFields, which must never reset a tab's own
          // just-saved baseline on a routine re-render).
          Object.keys(latestFields).forEach(function (lk) { drBaselineFields[lk] = latestFields[lk]; });
          // Keys the latest form no longer has are structurally gone
          // in this tab too: drop their baselines and marks so a
          // later snapshot/restore can never resurrect them. Scoped to
          // this form only: latestFields covers just this form, so
          // pruning page-wide deleted other forms' saved baselines
          // and made their just-saved values look pending (the
          // Decision-tab cross-form wipe).
          Object.keys(drBaselineFields).forEach(function (bk) {
            if (bk.indexOf((form.id || "") + "|") !== 0) return;
            if (!(bk in latestFields)) { delete drBaselineFields[bk]; delete dirtyFieldValues[bk]; delete initialFieldValues[bk]; }
          });
        }
        // Swap the whole row when the form lives in a provider row
        // (details.row-card): replacing only the form loses the row's
        // open state and can land on a detached node. Other forms
        // replace in place as before. Suppress saves briefly: the
        // swap itself synthesizes change events on the fresh form.
        window.__drSwapSuppress = true;
        setTimeout(function () { window.__drSwapSuppress = false; }, 50);
        var rowHost = form.closest("details.provider-details");
        var freshRow = fresh.closest("details.provider-details");
        if (rowHost && freshRow && rowHost.id && freshRow.id === rowHost.id) {
          freshRow.open = rowHost.open;
          rowHost.replaceWith(freshRow);
        } else {
          form.replaceWith(fresh);
        }
        if (plan) {
          // Only plan.apply values are re-applied; everything else in
          // the fresh form is the latest saved state and stands.
          try { if (plan.apply && plan.apply.length) restoreDirtyFormFields(fresh, plan.apply); } catch (e) {}
          fresh.__drConflictPlan = plan;
        } else if (isRevert) {
          // Rejected value discarded: fresh (last-saved) form stands as-is.
        } else {
          try { if (snap && snap.length) restoreDirtyFormFields(fresh, snap); } catch (e) {}
        }
        var nr = drRevOf(fresh);
        if (nr) drSetRev(fresh, nr);
        else if (oldRev) drSetRev(fresh, oldRev);
        wireAutosave(); wireTierActions(); wireMoveButtons(); wireComboButtons(); wireRefEchoes(); wireJudgePick(); wireJudgeFallbacks(fresh); wireAudioChains(fresh); wireModelComboboxes(fresh); wireRouterRows(fresh); wireDecisionDetails(fresh); wireOpenMemory(fresh);
        wireProviderTest(document); wireProviderDetails(document);
        captureInitialFields(fresh);
        return fresh;
      });
  }

  function refreshAudioCardsInPlace() {
  var url = window.location.pathname + window.location.search;
  return fetch(url, { credentials: "same-origin", headers: { "Accept": "text/html" } })
  .then(function (resp) { return resp.text(); })
  .then(function (html) {
    var tmp = document.createElement("div");
    tmp.innerHTML = html;
    var sx = window.scrollX, sy = window.scrollY;
    window.__drSwapSuppress = true;
    var detOpenById = {}, detOpenOrder = {};
    ["transcription-audio-card", "speech-audio-card"].forEach(function (cid) {
      var host = document.getElementById(cid);
      var order = [];
      detOpenOrder[cid] = order;
      if (!host) return;
      var hostDetails = [];
      if (host.tagName === "DETAILS") hostDetails.push(host);
      host.querySelectorAll("details").forEach(function (d) { hostDetails.push(d); });
      hostDetails.forEach(function (d) {
        if (d.id) detOpenById[d.id] = !!d.open;
        order.push(!!d.open);
      });
    });
    ["transcription-audio-card", "speech-audio-card"].forEach(function (cid) {
      var oldEl2 = document.getElementById(cid);
      if (!oldEl2) return;
      var newEl = tmp.querySelector("#" + cid);
      if (!newEl) return;
      var newDetails = [];
      if (newEl.tagName === "DETAILS") newDetails.push(newEl);
      newEl.querySelectorAll("details").forEach(function (d) { newDetails.push(d); });
      newDetails.forEach(function (d, di) {
        if (d.id && detOpenById[d.id] !== undefined) d.open = detOpenById[d.id];
        else if (detOpenOrder[cid] && detOpenOrder[cid][di] !== undefined) d.open = detOpenOrder[cid][di];
      });
      oldEl2.replaceWith(newEl);
      wireAudioChains(newEl);
      wireModelComboboxes(newEl);
      wireAutosave();
    });
    window.__drSwapSuppress = false;
    setTimeout(function () { window.__drSwapSuppress = false; }, 50);
    window.scrollTo(sx, sy);
  });
}

function refreshJudgeCardsInPlace() {
    var url = window.location.pathname + window.location.search;
    return fetch(url, { credentials: "same-origin", headers: { "Accept": "text/html" } })
      .then(function (resp) { return resp.text(); })
      .then(function (html) {
        var tmp = document.createElement("div");
        tmp.innerHTML = html;
        var sx = window.scrollX, sy = window.scrollY;
        window.__drSwapSuppress = true;
        var detOpenById = {}, detOpenOrder = {};
        ["judge-pick-card", "judge-models-card"].forEach(function (cid) {
          var host = document.getElementById(cid);
          var order = [];
          detOpenOrder[cid] = order;
          if (!host) return;
          var hostDetails = [];
          if (host.tagName === "DETAILS") hostDetails.push(host);
          host.querySelectorAll("details").forEach(function (d) { hostDetails.push(d); });
          hostDetails.forEach(function (d) {
            if (d.id) detOpenById[d.id] = !!d.open;
            order.push(!!d.open);
          });
        });
        ["judge-pick-card", "judge-models-card"].forEach(function (cid) {
          var oldEl = document.getElementById(cid);
          var newEl = tmp.querySelector("#" + cid);
          if (!oldEl || !newEl) return;
          var order = detOpenOrder[cid] || [];
          var newDetails = [];
          if (newEl.tagName === "DETAILS") newDetails.push(newEl);
          newEl.querySelectorAll("details").forEach(function (d) { newDetails.push(d); });
          newDetails.forEach(function (d, di) {
            if (d.id && (d.id in detOpenById)) d.open = detOpenById[d.id];
            else if (di < order.length) d.open = order[di];
          });
          oldEl.replaceWith(newEl);
          if (cid === "judge-models-card") window.__drFreshModels = newEl;
          if (cid === "judge-pick-card") {
            var freshForm = newEl.querySelector("form[data-autosave]") || newEl;
            var revInp = newEl.querySelector("input[name='config_revision']");
            drSetRev(freshForm, (revInp && revInp.value) || drRevOf(freshForm));
            try { wireJudgePick(); wireJudgeFallbacks(newEl); wireModelComboboxes(newEl); wireAutosave(); } catch (e3) {}
          }
        });
        var freshModels = window.__drFreshModels;
        window.__drFreshModels = null;
        if (freshModels) { try { wireGrids(freshModels); } catch (e4) {} }
        setTimeout(function () { window.__drSwapSuppress = false; }, 50);
        window.scrollTo(sx, sy);
        return true;
      })
      .catch(function () { return false; });
  }
  function autosaveValidate(form) {
    var bad = "";
    form.querySelectorAll("input, select, textarea").forEach(function (el) {
      if (bad) return;
      var v = (el.value || "").trim();
      if (el.getAttribute("data-autosave-invalid") === "1") return;
      if (el.tagName === "INPUT" && el.getAttribute("inputmode") === "numeric" && v !== "" && !/^\d+$/.test(v)) {
        bad = (el.getAttribute("aria-label") || el.name || "field") + ": must be a whole number";
      } else if (el.tagName === "INPUT" && el.getAttribute("inputmode") === "decimal" && v !== "" && isNaN(Number(v))) {
        bad = (el.getAttribute("aria-label") || el.name || "field") + ": must be a number";
      }
    });
    // Router form: an empty model line means "still typing" — keep
    // the last good config live and say what is wrong next to it.
    if (!bad && form.id === "router-form") {
      // Blank rows are "still typing": they never reach the server
      // (skipped below) but must not block saving the typed ones.
      var tierSeen = {};
      form.querySelectorAll(".rank-line").forEach(function (r) {
        if (bad) return;
        var cellsWrap = r.querySelector(".cells");
        var inputs = cellsWrap ? cellsWrap.querySelectorAll("input[name^='line.']") : [];
        var filled = 0;
        inputs.forEach(function (inp) {
          if (inp.value && inp.value.trim()) filled++;
        });
        if (inputs.length > 0 && filled === 0) return; // whole row blank: skip, keep typing
        inputs.forEach(function (inp) {
          if (bad) return;
          var v = (inp.value || "").trim();
          var tier = tierNameOf(inp.closest(".rank-line") || inp) || "";
          if (!v) { bad = "Model line is empty - finish it or remove the line; nothing was saved"; return; }
          var key2 = tier + "|" + v;
          if (tierSeen[key2]) bad = "Duplicate model " + v + " in one tier - nothing was saved";
          tierSeen[key2] = 1;
        });
      });
    }
    return bad;
  }

  // Fields that may ride an auto-save. Passwords NEVER: a typed
  // secret is stored only by its own explicit button, so it is
  // excluded even when a neighbouring field triggers the save.
  function autosaveFieldIncluded(el) {
    if (!el || !el.name || el.disabled) return false;
    if (el.type === "password") return false;
    if (el.tagName === "BUTTON") return false;
    if ((el.type === "checkbox" || el.type === "radio") && !el.checked) return false;
    return true;
  }

  function tierLineInputName(tier, idx) {
    return "line." + (tier || "") + "." + idx;
  }

  // htmx swap protection (I3): fields whose value differs from what
  // the server last rendered (dirty-tracked, or simply edited since
  // load) are snapshotted before a swap and restored over the
  // swapped-in server values, so a refresh can never wipe typing.
  // The initial server values are captured on wire-up so a field
  // counts as dirty only when its value actually changed.
  function fieldKey(el) {
    var f = el.closest("form");
    var fid = f ? (f.id || f.getAttribute("action") || "") : "";
    // Provider rows share one action URL; when the form id is
    // unreadable their keys would collide. The hidden provider id
    // input is stable, so fold it into the key for those forms.
    if (f && f.querySelector && f.querySelector("input[name='id']")) {
      var pidEl = f.querySelector("input[name='id']");
      if (pidEl && pidEl.value) fid = fid + "#" + pidEl.value;
    }
    var base = fid + "|" + (el.name || "");
    // Same-name fields (share-group cells, conn_include checkboxes)
    // must restore per-element, not first-match: append the index
    // among same-name siblings in the same form.
    if (f && el.name) {
      var sibs = Array.prototype.slice.call(f.querySelectorAll("[name='" + String(el.name).replace(/'/g, "\\'") + "']"));
      var idx = sibs.indexOf(el);
      if (idx > 0) base += "#" + idx;
    }
    return base;
  }
  function snapshotDirtyFields(list) {
    var out = [];
    (list || []).forEach(function (r) { if (r.dirty) out.push({ key: r.key, value: r.value, checked: r.checked }); });
    return out;
  }
  function restoreSnapshotFields(list, snap) {
    var byKey = {};
    (snap || []).forEach(function (r) { byKey[r.key] = r; });
    (list || []).forEach(function (r) {
      var hit = byKey[r.key];
      if (hit) { r.value = hit.value; r.checked = hit.checked; r.restored = true; }
    });
  }
  var dirtyFieldValues = {};
  var initialFieldValues = {};
  function captureInitialFields(root) {
    (root || document).querySelectorAll("input, select, textarea").forEach(function (el) {
      if (!el.name) return;
      initialFieldValues[fieldKey(el)] = { value: el.value, checked: !!el.checked };
    });
    // autosave3 baseline: only seed keys this tab has NEVER saved.
    // A re-render (return-refresh / conflict reload) must NOT reset
    // a saved baseline back to page-render values — that is exactly
    // what let a stale "0.80" look pending again after it saved.
    var base = drCaptureFields(root || document);
    Object.keys(base).forEach(function (k) {
      if (!(k in drBaselineFields)) drBaselineFields[k] = base[k];
    });
  }
  function markFieldDirty(el) {
    if (!el || !el.name) return;
    var k = fieldKey(el);
    // autosave3: typing the baseline value back (or a numeric
    // spelling of it, "0.80" for saved "0.8") is NOT a pending
    // change — never mark it, and clear any stale mark.
    var bs = drBaselineFields[k];
    if (bs && drSameFieldValue(bs.value, el.value) && (!!bs.checked) === (!!el.checked)) { delete dirtyFieldValues[k]; return; }
    dirtyFieldValues[k] = { key: k, value: el.value, checked: !!el.checked, dirty: true };
  }
  function snapshotDirtyFormFields(root) {
    // A field is dirty when typed-in since load OR when its live
    // value differs from the value the server rendered initially.
    // Reading live DOM values here (before the swap) catches edits
    // made by any path (fill/type/set), not only wired listeners.
    var list = [];
    // autosave3: marks whose live value already equals the last
    // save are stale — drop them before snapshotting, so a saved
    // spelling ("0.80") can never be restored over a newer value.
    Object.keys(dirtyFieldValues).forEach(function (k) {
      var mk = dirtyFieldValues[k];
      var bs = drBaselineFields[k];
      if (bs && drSameFieldValue(bs.value, mk.value) && (!!bs.checked) === (!!mk.checked)) { delete dirtyFieldValues[k]; return; }
      list.push(mk);
    });
    ((root && root.querySelectorAll) ? root.querySelectorAll("input, select, textarea") : []).forEach(function (el) {
      if (!el.name) return;
      // autosave3: compare against the last SAVED baseline, not the
      // page-load render — otherwise a value saved long ago (whose
      // typed form differs from the rendered form, e.g. "0.80" vs
      // "0.8") looks dirty forever and resurrects over newer saves
      // on every return-refresh.
      var base = drBaselineFields[fieldKey(el)] || initialFieldValues[fieldKey(el)];
      var key2 = fieldKey(el);
      if (base && (!drSameFieldValue(base.value, el.value) || (!!base.checked) !== (!!el.checked))) {
        markFieldDirty(el);
        list.push(dirtyFieldValues[key2]);
      } else if (base && dirtyFieldValues[key2] && drSameFieldValue(base.value, el.value) && (!!base.checked) === (!!el.checked)) {
        // Live value equals the last save: the mark is stale (typed
        // long ago, saved since). Drop it so it can never resurrect.
        delete dirtyFieldValues[key2];
      }
    });
    return snapshotDirtyFields(list);
  }
  function restoreDirtyFormFields(root, snap) {
    if (!snap || !snap.length) return;
    var list = [];
    var byKey = {};
    snap.forEach(function (r) { byKey[r.key] = r; });
    (root || document).querySelectorAll("input, select, textarea").forEach(function (el) {
      var hit = byKey[fieldKey(el)];
      if (hit) {
        el.value = hit.value;
        el.checked = hit.checked;
        list.push({ key: fieldKey(el), value: el.value, checked: el.checked, restored: true });
      }
    });
    restoreSnapshotFields(list, snap);
  }

  // Blank tier rows (still typing a new model) are left out of the
  // POST body entirely: the server pairs line.<TIER>.<row> by row
  // index, so a trailing blank must not shift or duplicate names.
  function autosaveBody(form) {
    var fd = new FormData(form);
    var drop = [];
    if (form.id === "router-form") {
      form.querySelectorAll(".rank-line").forEach(function (r) {
        var wrap = r.querySelector(".cells");
        if (!wrap) return;
        var inputs = wrap.querySelectorAll("input[name^='line.']");
        var anyFilled = false;
        inputs.forEach(function (inp) { if (inp.value && inp.value.trim()) anyFilled = true; });
        if (!anyFilled) inputs.forEach(function (inp) { drop.push(inp); });
      });
    }
    var body = new URLSearchParams();
    var dropSet = new Set(drop);
    Array.prototype.forEach.call(form.elements, function (el) {
      if (dropSet.has(el) || !autosaveFieldIncluded(el)) return;
      body.append(el.name, String(el.value == null ? "" : el.value));
    });
    return body;
  }

  function drRevertForm(form, msg) {
  // Rejected-change revert: replace a router-form showing an unsaved
  // (400 / duplicate) value with the freshly rendered last-saved form,
  // then re-apply the error status so the message stays visible over
  // the reverted picker (tier summary already shows saved state).
  var live = document.getElementById(form && form.id) || form;
  if (!live || !live.id) return Promise.resolve(null);
  return drReloadForm(live, { mode: "revert" }).then(function (fresh) {
    if (fresh && msg) { autosaveStatus(fresh, msg, true); showTierInlineError(fresh, msg, document.activeElement); }
    return fresh;
  }).catch(function () { return null; });
}
function autosaveRun(formArg, q, opts) {
    // A swap may have replaced the form element; always save
    // through the live one (same id) so typed values + the fresh
    // revision input are what actually get sent.
    opts = opts || {};
    var form = document.getElementById(formArg.id) || (formArg && formArg.isConnected ? formArg : null);
    if (!form) return; // detached stale form: never send its values
    q = q || drQueueFor(form);
    if (q.running) { q.pending = true; return; }
    if (q.timer) { clearTimeout(q.timer); q.timer = null; }
    var err = autosaveValidate(form);
    if (err) {
      autosaveStatus(form, "Couldn't save: " + err, true);
      if (form.id === "router-form") showTierInlineError(form, "Couldn't save: " + err, document.activeElement);
      setDirty(true);
      if (form.id === "router-form" && err.indexOf("Duplicate model") === 0) {
        // Hard duplicate: rejected selection can never save. Revert to
        // last-saved so picker matches tier summary; keep message visible.
        // Blank-cell / still-typing messages stay (no revert, typing kept).
        q._revertErrorMsg = "Couldn't save: " + err;
        q._revertWhenIdle = true;
        setTimeout(function () { var m2 = q._revertErrorMsg; q._revertErrorMsg = null; q._revertWhenIdle = false; drRevertForm(form, m2); }, 250);
      }
      // Folded save rejected: the pending structural action must NOT fire
      // against the rejected field; the revert/error above already handles it.
      dropAfterFold(q);
      return;
    }
    q.running = true;
    q.pending = false;
    var action = form.getAttribute("action") || "";
    // Stale-tab guard: echo the revision this page loaded with.
    var revEl = form.querySelector("input[name='config_revision']");
    if (form.hasAttribute("data-autosave") && !revEl) {
      revEl = document.createElement("input");
      revEl.type = "hidden"; revEl.name = "config_revision";
      revEl.value = form.getAttribute("data-config-revision") || "";
      form.appendChild(revEl);
    }
    if (form.hasAttribute("data-autosave-op")) {
      var opInp = document.createElement("input");
      opInp.type = "hidden"; opInp.name = "op"; opInp.value = form.getAttribute("data-autosave-op");
      form.appendChild(opInp);
      q._opEl = opInp;
    }
    var body = autosaveBody(form);
    var sentFields = drCaptureFields(form);
    q._sentKeys = Object.keys(sentFields);
    q._sentFields = sentFields;
    if (q._opEl) { q._opEl.remove(); q._opEl = null; }
    // Ensure the body carries the last known revision even when the
    // hidden input was swapped out from under us.
    if (!body.has("config_revision")) {
      var known = drRevOf(form);
      if (known) body.append("config_revision", known);
    }
    autosaveStatus(form, "Saving…", false);
    var fetchOpts = { method: "POST", credentials: "same-origin", headers: { "Content-Type": "application/x-www-form-urlencoded", "X-CSRF-Token": csrf, "X-Autosave": "1" }, body: body.toString(), redirect: "manual" };
    if (opts.keepalive) fetchOpts.keepalive = true;
    fetch(action, fetchOpts).then(function (resp) {
      return resp.text().then(function (txt) { return { status: resp.status, txt: txt }; });
    }).then(function (res) {
      q.running = false;
      if (res.status === 409) {
        var cmsg = "Changed elsewhere — this page's edits were not saved. Reloading the latest settings and retrying once (your typing here is kept).";
        var freshRev = "";
        try { var cj = JSON.parse(res.txt); if (cj && cj.msg) cmsg = cj.msg; if (cj && cj.rev) freshRev = cj.rev; } catch (e) { /* keep default */ }
        // Adopt the fresh revision FIRST (never stick on the old one),
        // then reload the latest form and re-apply pending once.
        if (freshRev) drSetRev(form, freshRev);
        // A queued follow-up from this same edit (Enter + blur both
        // schedule) must not fire with the fresh revision either.
        q.pending = false;
        autosaveStatus(form, "Couldn't save: " + cmsg, true);
        setDirty(true);
        if (opts.retried) { q.pending = false; dropAfterFold(q); return; }
        var retry = function () {
          var live = document.getElementById(form.id) || form;
          var q2 = drQueueFor(live);
          autosaveRun(live, q2, { retried: true, keepalive: opts.keepalive });
        };
        drReloadForm(form, { mode: "conflict" }).then(function (fresh) {
          if (!fresh) { autosaveStatus(form, "Couldn't save: " + (opts._conflictMsg || cmsg) + " — showing latest settings above; re-enter any change you still want.", true); q.pending = false; dropAfterFold(q); return; }
          var plan = fresh.__drConflictPlan;
          if (plan && plan.drop.length) {
            // plan.drop also holds this form's own re-applied values in
            // `apply`; only non-silent drops were refused overwrite.
            var visibleDrop = plan.drop.filter(function (d) { return !d.silent; });
            if (visibleDrop.length) {
              autosaveStatus(fresh, plan.message, true);
              announce(plan.message);
              // Remember it: the retry's plain "Saved" must not bury
              // the fact that part of this edit was not saved.
              q._conflictDropMsg = plan.message;
              // autosave3: the drop list names what was NOT saved.
              // Clear any remaining dirty marks for those keys so a
              // later save/restore cannot carry them again.
              visibleDrop.forEach(function (d) { delete dirtyFieldValues[d.key]; });
            }
          }
          if (!plan || !plan.apply.length) {
            // Nothing safe to re-apply: the latest form stands as-is.
            // Baseline now follows the latest form (captureInitialFields
            // in drReloadForm already adopted it).
            q.pending = false;
            dropAfterFold(q);
            return;
          }
          // Any visible drop means this tab's edit conflicted: never
          // retry a whole-form save, which would resend the stale
          // row's other fields over the newer tab's values.
          var anyDrop = plan.drop && plan.drop.some(function (d) { return !d.silent; });
          if (anyDrop) {
            q.pending = false;
            dropAfterFold(q);
            return;
          }
          retry();
        }).catch(function () {
          // Reload failed: never retry with the stale whole form.
          autosaveStatus(form, "Couldn't save: " + cmsg + " — could not load the latest settings, so nothing was overwritten. Re-enter your change if still wanted.", true);
          q.pending = false;
          dropAfterFold(q);
        });
        return;
      }
      var saveOk = false;
      if (res.status >= 200 && res.status < 300) {
        saveOk = true;
        if (q) q._netRetried = false;
        var msg = "Saved";
        var parsed = null; var j = null;
        try { parsed = JSON.parse(res.txt); j = parsed; if (j && j.msg) msg = j.msg; if (j && j.rev) drSetRev(form, j.rev); else if (j && j.rev && revEl) revEl.value = j.rev; } catch (e) { /* plain 200 */ }
        autosaveStatus(form, msg, false);
        if (q && q._conflictDropMsg) {
          var dm = q._conflictDropMsg; q._conflictDropMsg = null;
          autosaveStatus(form, dm, true);
          announce(dm);
        }
        // autosave3: fields just saved stop being dirty; only edits
        // made after this save keep their mark. Baseline follows
        // what was sent (re-read live so in-flight typing survives).
        try {
          var liveNow = document.getElementById(form.id) || form;
          var sentMap = (q && q._sentFields) || {};
          var nowFields2 = drCaptureFields(liveNow);
          Object.keys(dirtyFieldValues).forEach(function (dk) {
            var hit = sentMap[dk];
            if (!hit) return;
            var liveVal = nowFields2[dk] ? nowFields2[dk].value : dirtyFieldValues[dk].value;
            var liveChk = nowFields2[dk] ? nowFields2[dk].checked : dirtyFieldValues[dk].checked;
            if (drSameFieldValue(liveVal, hit.value) && (!!liveChk) === (!!hit.checked)) delete dirtyFieldValues[dk];
          });
          Object.keys(sentMap).forEach(function (sk) {
            var lv = nowFields2[sk];
            if (lv && drSameFieldValue(lv.value, sentMap[sk].value) && (!!lv.checked) === (!!sentMap[sk].checked)) drBaselineFields[sk] = sentMap[sk];
          });
        } catch (e2) { /* dirty marks survive on error */ }
        document.dispatchEvent(new CustomEvent("dr-autosave-done", { bubbles: true }));
        setDirty(false);
        if (form.id === "router-form") clearTierInlineError(form);
        if (form.id === "router-form" && parsed && parsed.summaries) applyTierSummaries(document, parsed.summaries);
        // Judge-pick card is server-rendered: reload once this save is
        // the last queued one, so banner/active judge/host/models show
        // the saved state. Never reload while an edit is pending.
        // Provider settings cards likewise refresh in place so status,
        // pills and config reflect the saved change without a manual reload.
        if (form.id === "judge-pick-form" || form.id === "transcription-audio-form" || form.id === "speech-audio-form" || (form.id && form.id.indexOf("provider-settings-") === 0)) q._reloadWhenIdle = true;
      } else {
        var errMsg = autosaveErrorText(res.status, res.txt);
        autosaveStatus(form, errMsg, true);
        if (form.id === "router-form") showTierInlineError(form, errMsg, document.activeElement);
        setDirty(true);
        if (form.id === "router-form" && res.status >= 400 && res.status < 500 && res.status !== 409) { q._revertErrorMsg = errMsg; q._revertWhenIdle = true; }
      }
      // Only a successful fold fires the pending structural action; on any
      // failure drop it here (already cleared on the early-return paths).
      if (saveOk && q.afterFold && !q.pending) { var cb1 = q.afterFold; q.afterFold = null; q.afterFoldFail = null; cb1(); }
      else if (!saveOk) dropAfterFold(q);
      else if (q.pending) autosaveRun(form, q);
      else if (q._reloadWhenIdle) {
        q._reloadWhenIdle = false;
        if (form.id === "judge-pick-form") {
          setTimeout(function () { refreshJudgeCardsInPlace(); }, 250);
        } else if (form.hasAttribute("data-audio-chain")) {
          setTimeout(function () { refreshAudioCardsInPlace(); }, 250);
        } else if (form.id && form.id.indexOf("provider-settings-") === 0) {
          setTimeout(function () {
            var live = document.getElementById(form.id) || form;
            if (!live || !live.isConnected) return;
            drReloadForm(live).then(function (fresh) {
              if (fresh) autosaveStatus(fresh, "Saved", false);
            }).catch(function () { /* best-effort refresh */ });
          }, 250);
        }
      }
      if (q._revertWhenIdle && !q.pending && !q._reloadWhenIdle) {
        q._revertWhenIdle = false;
        var rvMsg = q._revertErrorMsg; q._revertErrorMsg = null;
        setTimeout(function () { drRevertForm(form, rvMsg); }, 250);
      }
    }).catch(function () {
      q.running = false;
      // The POST reached the server (it saved) but the response was lost
      // (tunnel/connection drop). Adopt the server's current state and show
      // Saved instead of re-POSTing a stale revision, which 409s and flashes
      // Saving/Changed-elsewhere/Saved in a loop.
      var live = document.getElementById(form.id) || form;
      drReloadForm(live).then(function (fresh) {
        if (fresh) { autosaveStatus(fresh, "Saved", false); setDirty(false); }
      }).catch(function () {
        autosaveStatus(form, "Couldn't save: network — your last good settings are still live", true);
        if (form.id === "router-form") showTierInlineError(form, "Couldn't save: network — your last good settings are still live", document.activeElement);
        setDirty(true);
        dropAfterFold(q);
        if (q.pending) autosaveRun(form, q);
      });
    });
  }

  function wireAutosave() {
    document.querySelectorAll("form[data-autosave]").forEach(function (form) {
      if (form.getAttribute("data-autosave-wired") === "1") return;
      form.setAttribute("data-autosave-wired", "1");
      // Text commits on delay-flagged forms (provider row name/
      // address): a half-typed value never saves. Typing only
      // marks dirty; Enter, blur/change (focusout) or leaving
      // the page commits the whole form, same queue and status.
      // Selects still save at once. Other forms keep the pause.
      var delayedCommit = form.hasAttribute("data-autosave-delayed");
      // The submit button is a JS-off fallback only: hide it once
      // auto-save is wired (the status line replaces the bar).
      form.querySelectorAll("button[type='submit']").forEach(function (b) {
        // Non-op submit buttons on an auto-save form are redundant
        // with JS on (load-balance/go-share/advanced/profiles too);
        // hidden here so the no-JS fallback keeps working (I2).
        // Exceptions: tier op buttons (↑/↓/×/+ model/+ line/remove —
        // structural actions, not saves) and the explicit judge-key
        // button (a typed secret is stored only by its own button).
        if (b.name === "op") return;
        if (b.id === "jev-key-save-btn" || b.id === "judge-key-save-btn") return;
        if (b.name === "decision_reset") return;
        b.hidden = true;
      });
      var key = form.id || form.getAttribute("action") || "form";
      if (!autosaveQueues[key]) autosaveQueues[key] = { running: false, pending: false, timer: null };
      var q = autosaveQueues[key];
      function schedule(immediate) {
        if (window.__drSwapSuppress) return; // swap in flight: synthetic events must not save
        if (q.timer) { clearTimeout(q.timer); q.timer = null; }
        // Cross-form guard: never fire a timer for a DETACHED form.
        // After a swap this closure's form holds stale text; saving
        // those would replay them over the newer tab's values. The
        // live form's own wiring owns its queue now. Resolve by id
        // property, then by live lookup; if neither gives a
        // connected form, stay silent.
        if (!form.isConnected) return;
        var liveNow = document.getElementById(form.id) || form;
        if (!liveNow.isConnected) return;
        if (immediate) { autosaveRun(liveNow, q); }
        else { q.timer = setTimeout(function () { if (!form.isConnected) return; var lf = document.getElementById(form.id) || form; if (lf.isConnected) autosaveRun(lf, q); }, 600); }
      }
      // Remember typed-but-unsaved values so an htmx refresh can
      // restore them instead of wiping the field (I3).
      form.addEventListener("submit", function (ev) {
        var btn = ev.submitter;
        if (btn && btn.name === "decision_reset") {
          ev.preventDefault();
          if (q.timer) { clearTimeout(q.timer); q.timer = null; }
          autosaveStatus(form, "Resetting…", false);
          var body = autosaveBody(form);
          body.append("decision_reset", "1");
          var act = form.getAttribute("action") || "";
          fetch(act, { method: "POST", credentials: "same-origin", headers: { "Content-Type": "application/x-www-form-urlencoded", "X-CSRF-Token": csrf, "X-Autosave": "1" }, body: body.toString(), redirect: "manual" }).then(function () { var sx = window.scrollX, sy = window.scrollY; var lf = document.getElementById(form.id) || form; return drReloadForm(lf).then(function (fresh) { window.scrollTo(sx, sy); if (fresh) autosaveStatus(fresh, "Saved", false); }).catch(function () {}); }).catch(function () {});
        }
      });
      form.addEventListener("input", function (ev) {
        markFieldDirty(ev.target);
        // Model-ref fields save immediately (combo picks included):
        // navigating inside the 600ms debounce would lose the value.
        if (ev.target && ev.target.name && ev.target.name.indexOf("line.") === 0) schedule(true);
      });
      form.addEventListener("change", function (ev) { markFieldDirty(ev.target); });
      form.addEventListener("change", function (ev) {
        var t = ev.target;
        if (!t || !t.tagName) return;
        if (t.hasAttribute && t.hasAttribute("data-model-combo-search")) return;
        // shortcut: custom-model box commits once via commitCustom.
        if (t.hasAttribute && t.hasAttribute("data-custom-model-input")) return;
        if (!t.name) return;
        if (t.tagName === "SELECT" && t.value === "__custom__") return;
        if (t.type === "password") return; // never auto-save a secret while typing
        if (t.tagName === "SELECT" || t.type === "checkbox" || t.type === "radio") schedule(true);
        else if (delayedCommit) schedule(true); // change/blur alone commits
        else schedule(false);
      });
      form.addEventListener("input", function (ev) {
        var t = ev.target;
        if (!t || !t.tagName || t.type === "password") return;
        // shortcut: delayed forms (provider name/address) never save
        // on a typing pause — commit only on Enter, blur/change, leave.
        if (delayedCommit && (t.tagName === "INPUT" || t.tagName === "TEXTAREA")) return;
        // Per-key model search: typing only filters rows, never saves.
        if (t.hasAttribute && t.hasAttribute("data-key-model-search")) return;
        // Model-combo search: typing only filters the option list; the
        // select (and its save) changes only on an actual pick.
        if (t.hasAttribute && t.hasAttribute("data-model-combo-search")) return;
        // shortcut: custom-model box commits once via commitCustom.
        if (t.hasAttribute && t.hasAttribute("data-custom-model-input")) return;
        if (!t.name) return;
        schedule(false);
      });
      form.addEventListener("keydown", function (ev) {
        if (ev.key !== "Enter") return;
        var t = ev.target;
        if (!t || !t.tagName || t.type === "password" || t.tagName === "TEXTAREA") return;
        if (t.hasAttribute && t.hasAttribute("data-model-combo-search")) return;
        // shortcut: custom-model box commits once via commitCustom.
        if (t.hasAttribute && t.hasAttribute("data-custom-model-input")) return;
        if (!t.name) return;
        // Enter in a text field commits the edit in place
        // instead of submitting the fallback form.
        ev.preventDefault();
        schedule(true);
      });
      form.addEventListener("focusout", function (ev) {
        var t = ev.target;
        if (!t || !t.tagName || t.type === "password") return;
        if (t.tagName !== "INPUT" && t.tagName !== "SELECT" && t.tagName !== "TEXTAREA") return;
        if (t.hasAttribute && t.hasAttribute("data-key-model-search")) return;
        if (t.hasAttribute && t.hasAttribute("data-model-combo-search")) return;
        // shortcut: custom-model box commits once via commitCustom.
        if (t.hasAttribute && t.hasAttribute("data-custom-model-input")) return;
        if (!t.name) return;
        if (t.closest && t.closest(".model-combo")) return;
        if (delayedCommit) schedule(true);
        else schedule(false);
      });
      // autosave2: leaving pushes through the SAME queue with fetch
      // keepalive (no separate beacon path — a beacon cannot carry
      // the revision header and bypassed the stale-tab gate).
      // Resolve the LIVE form by id: after a swap this closure's
      // form is detached, and flushing its stale values would
      // silently overwrite newer saves (observed data loss).
      var flush = function (ev) {
        var liveForm = document.getElementById(form.id) || form;
        if (!liveForm.isConnected && form.id) return; // detached stale wiring: the live form's own flush owns this queue
        var qq = drQueueFor(liveForm);
        // Delayed forms set no timer while typing, so a typed-but-
        // uncommitted edit must still flush on leave. Scope check
        // keeps one form's flush from carrying another's typing.
        var hasDirty = drPendingChanges(dirtyFieldValues).size > 0;
        if (!qq.timer && !qq.pending && !qq.running && (!delayedCommit || !hasDirty)) return;
        if (qq.timer) { clearTimeout(qq.timer); qq.timer = null; }
        autosaveRun(liveForm, qq, { keepalive: true });
      };
      // Returning to the page refreshes the revision so a later edit
      // never sticks on "changed elsewhere" (app-switch round-trip).
      var refreshRevOnReturn = function () {
        // wm2: never reload a wizard page on return (same reason as
        // the bfcache guard at the top: the key page is a one-time
        // POST response; re-fetching/re-POSTing loses the key, and
        // following a login redirect hides the failure). Wizard
        // forms have no config_revision to refresh anyway.
        if (boot && boot.page === "wizard") return;
        var liveForm = document.getElementById(form.id) || form;
        if (!liveForm.isConnected && form.id) return;
        // Cross-form guard: ONE shared refresh per page return. Wiring
        // this per form made N forms fire N page reloads on every
        // pageshow; each reload seeded a pending timer that fired
        // together and replayed stale text into another form's save.
        if (typeof window !== "undefined" && window.__drReturnRefresh) return;
        if (typeof window !== "undefined") window.__drReturnRefresh = true;
        drReloadForm(liveForm).then(function (fresh) {
          if (fresh) autosaveStatus(fresh, "All saved", false);
        }).catch(function () { /* best-effort refresh */ });
      };
      // autosave3: a keepalive flush on hide/leave is best-effort
      // (WebKit can drop a slow save after unload). While the status
      // says saving / not saved, warn before leaving instead of
      // silently losing the last edit.
      window.addEventListener("beforeunload", function (ev) {
        var liveForm2 = document.getElementById(form.id) || form;
        var stEl = liveForm2.querySelector("[data-autosave-status]") || document.getElementById("save-state");
        var warning = unsavedLeaveWarning(stEl ? stEl.textContent : "");
        if (!warning) return;
        autosaveStatus(liveForm2, warning, true);
        ev.preventDefault();
        ev.returnValue = warning;
        return warning;
      });
      document.addEventListener("visibilitychange", function () {
        if (document.hidden) flush();
        else refreshRevOnReturn();
      });
      window.addEventListener("pagehide", function () { flush(); });
      window.addEventListener("pageshow", function (ev) {
        if (ev.persisted) { /* bfcache: handled by reload above */ return; }
        refreshRevOnReturn();
      });
    });
  }

  function apiFetch(pathAndQuery, isWrite) {
    var opts = { credentials: "same-origin", headers: { "Accept": "application/json" } };
    if (isWrite && csrf) opts.headers["x-csrf-token"] = csrf;
    opts.headers["X-CSRF-Token"] = opts.headers["x-csrf-token"] || "";
    if (isWrite && csrf) opts.headers["x-csrf-token"] = csrf;
    return window.fetch(pathAndQuery, opts);
  }

  function wireDataApiForms() {
    var forms = document.querySelectorAll("form[data-api-form]");
    forms.forEach(function (form) {
      form.addEventListener("submit", function (ev) {
        ev.preventDefault();
        var method = (form.getAttribute("method") || "POST").toUpperCase();
        var action = form.getAttribute("action") || "";
        var obj = formToObject(form);
        apiFetch(action, method !== "GET").then(function (resp) {
          return resp.json().then(function (data) { return { status: resp.status, data: data }; });
        }).then(function (res) {
          if (res.data && typeof res.data.key === "string" && res.data.key) {
            showNewKey(res.data.key, res.data.name || "key");
          } else if (res.status >= 200 && res.status < 300) {
            window.location.reload();
          } else {
            announce(apiError(res.data));
          }
        }).catch(function () { window.location.reload(); });
      });
    });
  }

  function formToObject(form) {
    var obj = {};
    var fd = new FormData(form);
    fd.forEach(function (value, key) {
      if (Object.prototype.hasOwnProperty.call(obj, key)) {
        if (!Array.isArray(obj[key])) obj[key] = [obj[key]];
        obj[key].push(value);
      } else {
        obj[key] = value;
      }
    });
    delete obj._csrf;
    return obj;
  }

  function apiError(data) {
    try {
      if (data && data.error && data.error.message) return data.error.message;
      if (data && data.message) return data.message;
    } catch (e) { /* fall through */ }
    return "Request failed";
  }

  function showNewKey(plaintext, label) {
    var box = document.createElement("div");
    box.className = "new-key-box";
    var h = document.createElement("h3");
    h.textContent = "New key — shown once";
    var p = document.createElement("p");
    p.textContent = "Copy it now for " + label + ". Only its SHA-256 hash is stored, so there is no reveal control anywhere.";
    var ta = document.createElement("textarea");
    ta.id = "new-key-value";
    ta.rows = 3;
    ta.readOnly = true;
    ta.value = plaintext;
    var btn = document.createElement("button");
    btn.type = "button";
    btn.className = "btn-secondary";
    btn.textContent = "Copy new key";
    btn.addEventListener("click", function () { copyValue(plaintext); });
    var done = document.createElement("button");
    done.type = "button";
    done.className = "btn-secondary";
    done.textContent = "Done";
    done.addEventListener("click", function () { box.remove(); });
    box.appendChild(h); box.appendChild(p); box.appendChild(ta);
    box.appendChild(btn); box.appendChild(done);
    var host = document.getElementById("keys-card");
    if (host) host.insertBefore(box, host.firstChild);
    announce("New key created. Copy it now.");
  }

  function copyValue(text) {
    function fallback() {
      var ta = document.createElement("textarea");
      ta.value = text;
      ta.style.position = "fixed";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      ta.select();
      try { document.execCommand("copy"); } catch (e) { /* user can select manually */ }
      document.body.removeChild(ta);
      announce("Copied. If the clipboard was blocked, select the text and copy manually.");
    }
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(function () { announce("Copied."); }, fallback);
    } else {
      fallback();
    }
  }

  // Copy from the visible <pre>; reveal the hidden textarea only if that
  // copy fails so the user can select it manually. Never unhide on success.
  function copyTextFromPre(btn) {
    var pre = document.querySelector(btn.getAttribute("data-copy-pre") || "");
    if (!pre) return false;
    try {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(pre.textContent || "").then(function () { announce("Copied."); }, function () {
          var fb = document.querySelector(btn.getAttribute("data-copy-fallback") || "");
          if (fb) { fb.classList.add("snippet-fallback-shown"); fb.select(); }
          announce("Copied. If clipboard was blocked, select text and copy manually.");
        });
        return true;
      }
    } catch (e) { /* fall through to reveal */ }
    var fb2 = document.querySelector(btn.getAttribute("data-copy-fallback") || "");
    if (fb2) { fb2.classList.add("snippet-fallback-shown"); fb2.select(); }
    return false;
  }

  function wireCopyButtons() {
    document.querySelectorAll("[data-copy-pre]").forEach(function (btn) {
      btn.addEventListener("click", function () { copyTextFromPre(btn); });
    });
    document.querySelectorAll("[data-copy-target]").forEach(function (btn) {
      btn.addEventListener("click", function () {
        var sel = btn.getAttribute("data-copy-target");
        var el = document.querySelector(sel);
        if (el && typeof el.select === "function") {
          el.select();
          copyValue(el.value || el.textContent || "");
        }
      });
    });
    document.querySelectorAll("[data-copy-text]").forEach(function (btn) {
      btn.addEventListener("click", function () {
        copyValue(btn.getAttribute("data-copy-text") || "");
      });
    });
  }

  function wireToggleButtons() {
    document.querySelectorAll("[data-toggle-password]").forEach(function (btn) {
      btn.addEventListener("click", function () {
        var sel = btn.getAttribute("data-toggle-password");
        var input = document.querySelector(sel);
        if (!input) return;
        input.type = input.type === "password" ? "text" : "password";
      });
    });
  }

  function wireKindDefaults(scope) {
    var forms = scope.querySelectorAll("form[data-url-defaults]");
    forms.forEach(function (form) {
      var defaults = {};
      try { defaults = JSON.parse(form.getAttribute("data-url-defaults") || "{}"); } catch (e) { defaults = {}; }
      var kindSel = form.querySelector("select[name='type']");
      var urlInput = form.querySelector("input[name='baseUrl']");
      if (!kindSel || !urlInput) return;
      // Wizard setup form (one control per field, server-rendered):
      // JS only syncs the single baseUrl input/select value when a
      // kind picker changes it; it never adds a second control.
      var addrKnown = form.querySelector("[data-wiz-address-known]");
      var addrCustom = form.querySelector("[data-wiz-address-custom]");
      var addrSel = addrKnown ? addrKnown.querySelector("select[name='baseUrl']") : null;
      var addrInput = addrCustom ? addrCustom.querySelector("input[name='baseUrl']") : null;
      function syncAddress() {
        var kind = kindSel.value;
        var known = !!defaults[kind];
        if (addrSel && addrInput) {
          if (known) {
            addrKnown.hidden = false;
            addrCustom.hidden = true;
            addrInput.disabled = true;
            addrSel.disabled = false;
            addrInput.required = false;
            addrInput.disabled = true;
            addrSel.disabled = false;
            if (!addrSel.querySelector("option[value='" + defaults[kind] + "']")) {
              var o = document.createElement("option");
              o.value = defaults[kind];
              o.textContent = defaults[kind];
              addrSel.appendChild(o);
            }
            addrSel.value = defaults[kind];
          } else {
            addrKnown.hidden = true;
            addrCustom.hidden = false;
            addrSel.disabled = true;
            addrInput.disabled = false;
            addrInput.required = true;
            addrInput.focus();
          }
        } else if (defaults[kind]) {
          urlInput.value = defaults[kind];
        }
      }
      kindSel.addEventListener("change", syncAddress);
      syncAddress();
      var customBox = form.querySelector("[data-custom-base-url]");
      if (customBox) customBox.addEventListener("change", syncAddress);
    });
  }

  function wireTestModelCustom(scope) {
    scope.querySelectorAll("select[name='test_model_pick']").forEach(function (sel) {
      var form = sel.closest("form");
      if (!form) return;
      var wrap = form.querySelector("[data-test-model-custom]");
      var flag = wrap ? wrap.querySelector("input[name='test_model_custom']") : null;
      function sync() {
        var custom = sel.value === "__custom__";
        if (wrap) wrap.hidden = !custom;
        if (flag) flag.value = custom ? "1" : "";
      }
      sel.addEventListener("change", sync);
      sync();
    });
  }

  function wireDrySamples() {
    document.querySelectorAll("[data-dry-sample]").forEach(function (btn) {
      btn.addEventListener("click", function () {
        var ta = document.getElementById("dry-text");
        if (ta) { ta.value = btn.getAttribute("data-dry-sample") || ""; setDirty(true); }
      });
    });
  }

  function wireCooldownPresets() {
    var radios = document.querySelectorAll("input[name='cooldown_preset']");
    radios.forEach(function (r) {
      r.addEventListener("change", function () {
        var field = document.querySelector("input[name='cooldown_ms']");
        if (field) field.value = r.value;
      });
    });
  }

  function wireConfirmButtons() {
    document.querySelectorAll("[data-confirm-btn]").forEach(function (btn) {
      btn.addEventListener("click", function (ev) {
        if (btn.getAttribute("data-armed") === "1") return;
        ev.preventDefault();
        btn.setAttribute("data-armed", "1");
        btn.textContent = "Click again to confirm";
        announce("Confirm needed. Click the button again to proceed.");
      });
    });
    document.querySelectorAll("[data-confirm-zone]").forEach(function (zone) {
      zone.addEventListener("click", function () {
        var inputs = zone.querySelectorAll("input[type='hidden'][name='confirm']");
        inputs.forEach(function (i) { i.value = "1"; });
      });
    });
  }

  function tierKeyFromAttrs(dataTier, dataRowOpen) {
    if (dataTier) return String(dataTier);
    var v = String(dataRowOpen || "");
    return v.indexOf("tier:") === 0 ? v.slice(5) : "";
  }

  function tierKeyFromLineName(name) {
    var m = String(name || "").match(/^line\.([^.]+)\./);
    return m ? m[1] : "";
  }

  function tierOpValue(kind, tier, idx, cellIdx) {
    var v = kind + ":" + tier + ":" + idx;
    return cellIdx === undefined || cellIdx === null ? v : v + ":" + cellIdx;
  }

  function cellCustomInputName(tier, idx, cellIdx) {
    return "cell_custom_" + tier + "_" + idx + "_" + cellIdx;
  }

  function customcellOpValue(tier, idx, cellIdx) {
    return tierOpValue("customcell", tier, idx, cellIdx);
  }

  function effortFieldName(tier, idx, cellIdx) {
    return "effort_" + tier + "_" + idx + "_" + cellIdx;
  }
  if (isNode) { Object.assign(module.exports, { effortFieldName: effortFieldName }); }

  function tierNameOf(row) {
    if (!row || !row.closest) return "";
    var card = row.closest("[data-tier]");
    var t = tierKeyFromAttrs(card ? card.getAttribute("data-tier") : "", "");
    if (t) return t;
    var ro = row.closest('[data-row-open^="tier:"]');
    t = tierKeyFromAttrs("", ro ? ro.getAttribute("data-row-open") : "");
    if (t) return t;
    if (row.querySelectorAll) {
      var fields = row.querySelectorAll("select[name^='line.'], input[name^='line.']");
      for (var i = 0; i < fields.length; i++) {
        t = tierKeyFromLineName(fields[i].name || fields[i].getAttribute("name"));
        if (t) return t;
      }
    }
    return "";
  }

  // Idempotent per-row wiring: wireMoveButtons runs on DOMContentLoaded,
  // htmx swap, and the manual in-place swap, so the same row can be
  // offered several times. Mark each row once (data-move-wired) — a
  // second listener would move the row twice per tap.
  // wireMoveButtonsOnce is the testable guard.
  function wireMoveButtonsOnce(row, bind) {
    if (!row || typeof row.getAttribute !== "function") return false;
    if (row.getAttribute("data-move-wired") === "1") return false;
    row.setAttribute("data-move-wired", "1");
    bind();
    return true;
  }

  function wireMoveButtons() {
    document.querySelectorAll(".rank-line").forEach(function (row) {
      wireMoveButtonsOnce(row, function () {
      var actions = row.querySelectorAll(".line-actions button");
      actions.forEach(function (btn) {
        btn.addEventListener("click", function (ev) {
          var v = btn.getAttribute("value") || "";
          if (v.indexOf("up:") === 0 || v.indexOf("down:") === 0) {
            ev.preventDefault();
            moveRow(row, v, btn);
          }
        });
      });
      });
    });
  }

  /* Tier structure actions (2026-12-27 live bug): + model, + line,
     × (remove cell/line) and Group by model are all submit buttons
     in the no-JS form, so tapping one used to reload the whole page
     and jump to the top — the new empty row appeared far below,
     looking like nothing happened. With JS, intercept them: POST
     the preview op, swap in the returned page in place, restore
     scroll + focus. The empty new row is never auto-saved (the
     autosave validator skips a lone blank row) and never wiped,
     because the saved tiers are untouched by preview ops. */
  var prevTierFocus = null;
  // Double-tap guard: one structural/preview POST at a time; a second tap
  // while the previous swap/reload is pending is ignored (cleared on every
  // completion path below, including fold-failure via drFoldPending's then).
  var drTierInFlight = false;

  function wireTierActions() {
    var form = document.getElementById("router-form");
    if (!form || form.getAttribute("data-tier-actions-wired") === "1") return;
    form.setAttribute("data-tier-actions-wired", "1");
    form.querySelectorAll("button[name='op']").forEach(function (btn) {
      btn.addEventListener("click", function (ev) {
        var v = btn.getAttribute("value") || "";
        var preview = v.indexOf("addcell:") === 0 || v.indexOf("addline:") === 0;
        // B1: "Add custom model" with a typed entry must persist at once
        // (same structural path as remove/group), or typed text is lost.
        var customcell = v.indexOf("customcell:") === 0;
        var structural = customcell || v.indexOf("removecell:") === 0 || v.indexOf("remove:") === 0 || v.indexOf("group:") === 0;
        if (!preview && !structural) return;
        ev.preventDefault();
        if (drTierInFlight) return;
        drTierInFlight = true;
        clearTierInlineError(form);
        // autosave3: "Group by model" on lines with different models
        // used to do nothing silently (server requires a shared
        // model). Say why on screen and don't POST a no-op.
        if (v.indexOf("group:") === 0) {
          var gTier = v.split(":")[1] || "";
          var gRows = [];
          document.querySelectorAll(".rank-line").forEach(function (row) {
            if (tierNameOf(row) !== gTier && String(tierNameOf(row)).toUpperCase() !== String(gTier).toUpperCase()) return;
            var cells = [];
            row.querySelectorAll("select[name^='line.']").forEach(function (inp) {
              var val = (inp.value || "").trim();
              if (val && val !== "__custom__" && val !== "__none__") cells.push({ model: val.split("/").slice(1).join("/") || val });
            });
            gRows.push({ cells: cells });
          });
          var blocked = groupBlockedReason(gRows, gTier);
          if (blocked) {
            drTierInFlight = false;
            autosaveStatus(form, blocked, true);
            announce(blocked);
            return;
          }
        }
        prevTierFocus = document.activeElement;
        // autosave2: fold in any pending typed value FIRST, serialized
        // through the same queue, then run the structural POST with the
        // freshly adopted revision (never race, never 409-stick).
        var runStructural = function () {
          var liveForm = document.getElementById("router-form") || form;
          var verr = autosaveValidate(liveForm);
          if (verr) {
            drTierInFlight = false;
            var vmsg = "Couldn't save: " + verr;
            autosaveStatus(liveForm, vmsg, true);
            showTierInlineError(liveForm, vmsg, btn);
            setDirty(true);
            return;
          }
          clearTierInlineError(liveForm);
          var body = autosaveBody(liveForm);
          body.set("op", v);
          if (!body.has("config_revision")) {
            var rv = drRevOf(liveForm);
            if (rv) body.append("config_revision", rv);
          }
          // Removals/grouping persist at once (X-Autosave); add ops
          // stay preview-only (the blank new row is still typed).
          var hdrs = { "Content-Type": "application/x-www-form-urlencoded", "X-CSRF-Token": csrf };
          if (structural) hdrs["X-Autosave"] = "1";
          fetch(liveForm.getAttribute("action") || "", {
            method: "POST", credentials: "same-origin",
            headers: hdrs,
            body: body.toString()
          }).then(function (resp) { return resp.text(); }).then(function (html) {
          if (structural) {
            // Server answered JSON (saved) or an error page: reload
            // in place so the persisted ladder is what shows.
            if (html.trim().charAt(0) === "{") {
              try {
                var j = JSON.parse(html);
                if (j && j.ok) { var tsx = window.scrollX, tsy = window.scrollY; var liveForm2 = document.getElementById("router-form") || form; if (j.rev) drSetRev(liveForm2, j.rev); drReloadForm(liveForm2, { mode: "revert" }).then(function (fresh) { window.scrollTo(tsx, tsy); drTierInFlight = false; if (fresh) autosaveStatus(fresh, "Saved", false); announce("Saved"); setDirty(false); }).catch(function () { drTierInFlight = false; announce("Saved"); setDirty(false); }); return; }
                var errMsg2 = "Couldn't save: " + ((j && j.msg) || "last good settings are still live");
                autosaveStatus(form, errMsg2, true);
                showTierInlineError(form, errMsg2, btn);
                drTierInFlight = false;
                announce(errMsg2);
                // Rejected structural op: reload persisted ladder so UI cannot
                // diverge from saved state; keep the error status visible.
                drRevertForm(document.getElementById("router-form") || form, errMsg2);
                return;
              } catch (e) { /* fall through to swap */ }
            }
          }
          var tmp = document.createElement("div");
          tmp.innerHTML = html;
          var fresh = tmp.querySelector("#router-form");
          if (!fresh) { drTierInFlight = false; return; }
          // Snapshot typed-but-unsaved values from the outgoing
          // form before replacing it (a pending autosave may fire
          // right after the swap and would otherwise save the
          // server-fresh DOM without what was just typed).
          var preSwapSnap = snapshotDirtyFormFields(form);
          form.replaceWith(fresh);
          if ("scrollRestoration" in history) history.scrollRestoration = "manual";
          window.scrollTo(window.scrollX, window.scrollY);
          try { if (preSwapSnap && preSwapSnap.length) restoreDirtyFormFields(fresh, preSwapSnap); } catch (e) { /* best-effort */ }
          wireMoveButtons(); wireComboButtons(); wireRefEchoes(); wireAutosave(); wireTierActions(); wireModelComboboxes(fresh); wireRouterRows(fresh);
          // The swap brought a server-fresh form (fresh revision
          // input); carry that revision so the next save in this
          // tab is not falsely stale (same rule as htmx swaps).
          try {
            var rr = fresh.querySelector("input[name='config_revision']");
            if (!fresh.getAttribute("data-config-revision") && rr && rr.value) fresh.setAttribute("data-config-revision", rr.value);
          } catch (e) { /* best-effort */ }
          captureInitialFields(fresh);
          if (prevTierFocus && prevTierFocus.value === v) {
            var again = document.querySelector("button[name='op'][value='" + v.replace(/'/g, "") + "']");
            if (again) { again.focus({ preventScroll: true }); }
          }
          setDirty(true);
          drTierInFlight = false;
          announce("Line updated");
          }).catch(function () { drTierInFlight = false; showTierInlineError(form, "Couldn't update the line — reload the page", btn); announce("Couldn't update the line — reload the page"); });
        };
        drFoldPending(form, runStructural, function () { drTierInFlight = false; });
      });
    });
  }

  function moveRow(row, value, btn) {
    var tier = tierNameOf(row);
    var label = row.querySelector(".rank-label");
    var name = label ? label.textContent : "line";
    if (value.indexOf("up:") === 0) {
      var prev = row.previousElementSibling;
      if (prev) {
        row.parentNode.insertBefore(row, prev);
        renumberLines(row.parentNode);
        renumberLineInputs(row.parentNode);
        announce("Moved " + name + " line up in " + tier);
        autosaveFormNow(document.getElementById("router-form"));
      }
    } else {
      var next = row.nextElementSibling;
      if (next) {
        row.parentNode.insertBefore(next, row);
        renumberLines(row.parentNode);
        renumberLineInputs(row.parentNode);
        announce("Moved " + name + " line down in " + tier);
        autosaveFormNow(document.getElementById("router-form"));
      }
    }
    setDirty(true);
  }

  function renumberLineInputs(container) {
    if (!container || !container.querySelectorAll) return;
    var tier = tierNameOf(container.querySelector(".rank-line") || container);
    container.querySelectorAll(".rank-line").forEach(function (r, idx) {
      var t2 = tierNameOf(r) || tier;
      // Cells are model <select>s (routers-ux) + any remaining text
      // inputs: renumber both, or a client-side move posts stale row
      // names and the server saves the old order.
      r.querySelectorAll("select[name^='line.'], input[name^='line.']").forEach(function (inp) {
        inp.name = tierLineInputName(t2, idx);
      });
      var btns = r.querySelectorAll(".line-actions button[name='op']");
      btns.forEach(function (b) {
        var v = b.getAttribute("value") || "";
        var kind = v.split(":")[0];
        if (kind === "up" || kind === "down" || kind === "remove") b.setAttribute("value", tierOpValue(kind, t2, idx));
      });
      var rem = r.querySelectorAll("button[name='op'][value^='removecell:']");
      rem.forEach(function (b, ci) {
        b.setAttribute("value", tierOpValue("removecell", t2, idx, ci));
      });
      r.querySelectorAll("select[name^='effort_'], input[name^='effort_']").forEach(function (f) {
        var m = String(f.name || "").match(/^effort_[A-Z]+_\d+_(-?\d+)$/);
        if (m) f.name = effortFieldName(t2, idx, m[1]);
      });
      r.querySelectorAll("button[name='op'][value^='addcell:']").forEach(function (b) {
        b.setAttribute("value", tierOpValue("addcell", t2, idx));
      });
    });
  }

  function autosaveFormNow(form) {
    if (!form || !form.hasAttribute("data-autosave")) return;
    var key = form.id || form.getAttribute("action") || "form";
    var q = autosaveQueues[key];
    if (!q) return;
    autosaveRun(form, q);
  }

  function renumberLines(container) {
    var rows = container.querySelectorAll(".rank-line");
    rows.forEach(function (r, idx) {
      var lbl = r.querySelector(".rank-label");
      if (lbl) lbl.textContent = idx === 0 ? "Primary" : "Fallback " + idx;
      var meta = r.querySelector(".rank-meta");
      if (meta) meta.textContent = (idx + 1) + " of " + rows.length;
      var upBtn = r.querySelector(".line-actions button[name='op'][value^='up:']");
      if (upBtn) upBtn.disabled = idx === 0;
      var downBtn = r.querySelector(".line-actions button[name='op'][value^='down:']");
      if (downBtn) downBtn.disabled = idx === rows.length - 1;
    });
  }

  function wireComboButtons() {
    document.querySelectorAll(".combo-btn").forEach(function (btn) {
      btn.addEventListener("click", function () {
        var name = btn.getAttribute("data-combo-for") || "";
        var input = btn.closest(".cell-chip") ? btn.closest(".cell-chip").querySelector("input[name='" + name + "']") : document.querySelector("input[name='" + name + "']");
        if (input) openCombo(btn, input);
      });
    });
    document.querySelectorAll("input[name^='line.']").forEach(function (input) {
      input.addEventListener("focus", function () {
        if (!input.getAttribute("data-combo-wired")) {
          input.setAttribute("data-combo-wired", "1");
          input.addEventListener("input", function () { debounceCombo(input); });
        }
      });
    });
    wireModelSelects();
  }

  // Model <select> controls (tier cells, trial, baseline, pick-add): choosing
  // a catalog ref autosaves; the "__custom__" sentinel reveals the adjacent
  // custom-model text input (the one typed entry). Pure helpers below are
  // node-tested via grid.test.cjs.
  function wireModelSelects() {
    document.querySelectorAll("select.model-select").forEach(function (sel) {
      if (sel.getAttribute("data-model-wired")) return;
      sel.setAttribute("data-model-wired", "1");
    });
  }

  /* Model-picker combobox (2026-12-28): every model <select> gains a
     typeable search input + toggle button over a dropdown list, while
     the native select stays in the DOM as the source of truth and the
     submitted field (visually hidden, never disabled). Picks set
     sel.value and dispatch a bubbling change so autosave, the
     "__custom__" reveal, judge wiring and wizard wiring run unchanged.
     Options are read live from sel.options on every open/type, so the
     judge provider-change repopulation is picked up immediately. Pure
     helpers below are node-tested via combobox.test.cjs. */
  function modelComboPointerIsTap(downX, downY, upX, upY) {
    var dx = Math.abs((upX || 0) - (downX || 0));
    var dy = Math.abs((upY || 0) - (downY || 0));
    return dx <= 10 && dy <= 10;
  }
  function modelOptionMatches(opt, query) {
    var q = String(query || "").trim().toLowerCase();
    if (!q) return true;
    var label = String((opt && opt.label) || "").toLowerCase();
    var value = String((opt && opt.value) || "").toLowerCase();
    return label.indexOf(q) >= 0 || value.indexOf(q) >= 0;
  }
  function filterModelOptions(options, query) {
    var out = [];
    (options || []).forEach(function (o) {
      if (!o || o.hidden || o.disabled) return;
      if (modelOptionMatches(o, query)) out.push(o);
    });
    return out;
  }
  // I6 pure filter: with `zdrOnly` on, only private options pass — except
  // the currently selected value, which always stays visible.
  function zdrVisible(options, zdrOnly, currentValue) {
    if (!zdrOnly) return (options || []).slice();
    return (options || []).filter(function (o) {
      return !!o.zdrPrivate || (o && o.value === currentValue);
    });
  }
  function modelOptionLabel(options, value) {
    var list = options || [];
    for (var i = 0; i < list.length; i++) {
      if (list[i] && list[i].value === value) return list[i].label || list[i].value || "";
    }
    return value == null ? "" : String(value);
  }
  function modelSelectPick(options, value) {
    var list = options || [];
    for (var i = 0; i < list.length; i++) {
      if (list[i] && list[i].value === value && !list[i].hidden && !list[i].disabled) {
        return { value: list[i].value, label: list[i].label || list[i].value || "" };
      }
    }
    return null;
  }
  function modelEnterPick(options, query) {
    var q = String(query == null ? "" : query).trim();
    if (!q) return null;
    var list = filterModelOptions(options, q);
    for (var i = 0; i < list.length; i++) {
      var v = list[i] && list[i].value;
      if (v && v !== "__none__" && v !== "__custom__") return { value: v, label: list[i].label || v };
    }
    return null;
  }
  function modelSelectOptions(sel) {
    var out = [];
    Array.prototype.forEach.call(sel.options || [], function (o) {
      out.push({ value: o.value, label: o.textContent || o.value || "", hidden: !!o.hidden, disabled: !!o.disabled, zdrPrivate: o.getAttribute && o.getAttribute("data-zdr-private") === "1" });
    });
    return out;
  }

  var modelCombos = [];
  function wireModelComboboxes(scope) {
    var root = scope && scope.querySelectorAll ? scope : document;
    var sels = [];
    root.querySelectorAll("select.model-select, #judge-model-sel, select[name='test_model_pick']").forEach(function (s) { sels.push(s); });
    for (var ci = modelCombos.length - 1; ci >= 0; ci--) {
      if (!modelCombos[ci] || !modelCombos[ci].input || !modelCombos[ci].input.isConnected) modelCombos.splice(ci, 1);
    }
    sels.forEach(function (sel) {
      if (sel.getAttribute("data-combobox") === "1") return;
      sel.setAttribute("data-combobox", "1");
      // I6: view-only "ZDR/private only" checkbox (form-scoped first,
      // else current page one); never autosaved.
      var zdrOnly = document.querySelector("[data-zdr-only]");
      var zdrForm = sel.closest ? sel.closest("form") : null;
      if (zdrForm) {
        var scoped = zdrForm.querySelector("[data-zdr-only]");
        if (scoped) zdrOnly = scoped;
      }
      if (!zdrOnly) zdrOnly = { checked: false, addEventListener: function () {}, getAttribute: function () { return null; }, setAttribute: function () {} };
      if (zdrOnly && zdrOnly.addEventListener && !zdrOnly.getAttribute("data-zdr-wired")) {
        zdrOnly.setAttribute("data-zdr-wired", "1");
        zdrOnly.addEventListener("change", function () {
          modelCombos.forEach(function (c) {
            if (c.sel && c.sel.getAttribute("data-combobox") === "1" && !c.menu.hidden) {
              if (c.rerender) c.rerender();
            }
          });
        });
      }
      var wrap = document.createElement("span");
      wrap.className = "model-combo";
      var input = document.createElement("input");
      input.type = "search";
      input.className = "model-combo-input";
      input.setAttribute("role", "combobox");
      input.setAttribute("aria-autocomplete", "list");
      input.setAttribute("aria-haspopup", "listbox");
      input.setAttribute("autocomplete", "off");
      var lbl = sel.getAttribute("aria-label") || sel.getAttribute("title") || "";
      input.setAttribute("aria-label", lbl || "Search model");
      input.setAttribute("data-model-combo-search", "1");
      input.placeholder = "Type to search models";
      input.value = modelOptionLabel(modelSelectOptions(sel), sel.value);
      var toggle = document.createElement("button");
      toggle.type = "button";
      toggle.className = "model-combo-toggle";
      toggle.setAttribute("aria-label", "Show all models");
      toggle.setAttribute("aria-haspopup", "listbox");
      toggle.textContent = "▾";
      var menu = document.createElement("div");
      menu.className = "model-combo-menu";
      menu.setAttribute("role", "listbox");
      menu.hidden = true;
      wrap.appendChild(input);
      wrap.appendChild(toggle);
      wrap.appendChild(menu);
      sel.parentNode.insertBefore(wrap, sel);
      sel.classList.add("model-select-native");
      wrap.appendChild(sel);
      wireModelComboboxes._uid = (wireModelComboboxes._uid || 0) + 1;
      var uid = "mc" + wireModelComboboxes._uid;
      input.id = uid + "-input";
      menu.id = uid + "-menu";
      input.setAttribute("aria-controls", menu.id);
      var active = -1;
      var blurSeq = 0;
      var menuSeq = 0;
      function comboOptions() { return modelSelectOptions(sel); }
      function closeMenu() {
        menu.hidden = true;
        menu.innerHTML = "";
        active = -1;
        menu.style.maxHeight = "";
        input.removeAttribute("aria-activedescendant");
        toggle.setAttribute("aria-expanded", "false");
        if (typeof touched !== "undefined" && touched) {
          var lblNow = modelOptionLabel(comboOptions(), sel.value);
          if (input.value !== lblNow) input.value = lblNow;
          touched = false;
        }
      }
      function fitMenu() {
        if (menu.hidden) return;
        var vv = window.visualViewport;
        var vh = vv ? vv.height : window.innerHeight;
        var vTop = vv ? vv.offsetTop : 0;
        var rect = menu.getBoundingClientRect();
        var avail = (vTop + vh) - rect.top - 8;
        var mh = Math.min(300, Math.max(80, Math.floor(avail)));
        menu.style.maxHeight = mh + "px";
      }
      function openMenu() {
        if (sel.disabled) return;
        renderMenu(input.value);
        if (!menu.hidden) input.focus();
      }
      function renderMenu(q) {
        menuSeq++;
        var list = filterModelOptions(zdrVisible(comboOptions(), zdrOnly.checked, sel.value), q);
        menu.innerHTML = "";
        if (!list.length) {
          var none = document.createElement("div");
          none.className = "model-combo-none";
          none.setAttribute("role", "presentation");
          none.textContent = "No matches — the current model stays";
          menu.appendChild(none);
          active = -1;
          input.removeAttribute("aria-activedescendant");
        } else {
          list.forEach(function (o, i) {
            var row = document.createElement("div");
            row.className = "model-combo-option";
            row.setAttribute("role", "option");
            row.id = uid + "-opt-" + i;
            row.setAttribute("aria-selected", o.value === sel.value ? "true" : "false");
            row.setAttribute("data-value", o.value);
            row.textContent = o.label || o.value || "";
            var pdown = null;
            row.addEventListener("pointerdown", function (ev) { pdown = { id: ev.pointerId, x: ev.clientX, y: ev.clientY }; });
            row.addEventListener("pointermove", function (ev) { if (!pdown || ev.pointerId !== pdown.id) return; if (!modelComboPointerIsTap(pdown.x, pdown.y, ev.clientX, ev.clientY)) pdown = null; });
            row.addEventListener("pointerup", function (ev) { if (!pdown || ev.pointerId !== pdown.id || !modelComboPointerIsTap(pdown.x, pdown.y, ev.clientX, ev.clientY)) { pdown = null; return; } pdown = null; pick(o.value, 300); });
            row.addEventListener("pointercancel", function () { pdown = null; });
            menu.appendChild(row);
          });
          active = -1;
        }
        menu.hidden = false;
        fitMenu();
        toggle.setAttribute("aria-expanded", "true");
      }
      function markActive(i) {
        var rows = menu.querySelectorAll("[role='option']");
        if (!rows.length) return;
        active = Math.max(0, Math.min(rows.length - 1, i));
        rows.forEach(function (r, j) { r.classList.toggle("is-active", j === active); });
        input.setAttribute("aria-activedescendant", rows[active].id);
      }
      function pick(value, deferCloseMs) {
        var got = modelSelectPick(comboOptions(), value);
        if (!got) return;
        sel.value = got.value;
        input.value = got.label;
        touched = false;
        if (deferCloseMs) {
          var seq = menuSeq;
          window.setTimeout(function () { if (seq !== menuSeq) return; closeMenu(); }, deferCloseMs);
        } else closeMenu();
        sel.dispatchEvent(new Event("change", { bubbles: true }));
      }
      var touched = false;
      input.addEventListener("input", function () { touched = true; openMenu(); });
      input.addEventListener("focus", function () {
        blurSeq++;
        if (!touched && input.value === modelOptionLabel(comboOptions(), sel.value)) input.select();
      });
      toggle.addEventListener("click", function (ev) {
        ev.preventDefault();
        if (menu.hidden) { input.value = ""; touched = false; openMenu(); input.focus(); }
        else closeMenu();
      });
      input.addEventListener("keydown", function (ev) {
        if (ev.key === "ArrowDown") { ev.preventDefault(); if (menu.hidden) { renderMenu(input.value); } markActive(active < 0 ? 0 : active + 1); }
        else if (ev.key === "ArrowUp") { ev.preventDefault(); if (menu.hidden) { renderMenu(input.value); } markActive(active < 0 ? 0 : active - 1); }
        else if (ev.key === "Enter") {
          ev.preventDefault();
          if (!menu.hidden && active >= 0) {
            var rows = menu.querySelectorAll("[role='option']");
            if (rows[active]) { pick(rows[active].getAttribute("data-value") || filterModelOptions(comboOptions(), input.value)[active].value); }
          } else {
            var q = String(input.value || "").trim();
            if (q && q !== modelOptionLabel(comboOptions(), sel.value)) {
              var hit = modelEnterPick(comboOptions(), q);
              if (hit) pick(hit.value);
            }
          }
        } else if (ev.key === "Escape") { closeMenu(); }
      });
      input.addEventListener("blur", function () {
        var seq = ++blurSeq;
        window.setTimeout(function () {
          if (seq !== blurSeq) return;
          var ae = document.activeElement;
          if (ae && ae !== document.body && !wrap.contains(ae)) {
            wrap.dispatchEvent(new FocusEvent("focusout", { bubbles: true, relatedTarget: ae }));
          } else if (!ae || ae === document.body) {
            // touch interaction: keep menu open for tap/scroll on rows
          }
        }, 150);
      });
      wrap.addEventListener("focusout", function (ev) {
        var rt = ev.relatedTarget;
        if (!rt || rt === document.body) return;
        if (!wrap.contains(rt)) closeMenu();
      });

      sel.addEventListener("change", function () {
        if (!touched) input.value = modelOptionLabel(comboOptions(), sel.value);
      });
      var combo = { sel: sel, input: input, close: closeMenu, fit: fitMenu, menu: menu, rerender: function () { renderMenu(input.value); } };
      modelCombos.push(combo);
    });
    if (!wireModelComboboxes._bound) {
      wireModelComboboxes._bound = true;
      function refitCombos() { modelCombos.forEach(function (c) { if (c.fit) c.fit(); }); }
      window.addEventListener("resize", refitCombos);
      if (window.visualViewport) {
        window.visualViewport.addEventListener("resize", refitCombos);
        window.visualViewport.addEventListener("scroll", refitCombos);
      }
      document.addEventListener("pointerdown", function (ev) {
        modelCombos.forEach(function (c) {
          var w = c.input.closest(".model-combo");
          if (w && !w.contains(ev.target)) c.close();
        });
      });
    }
  }

  function customModelVisible(value) { return value === "__custom__"; }

  function modelSelectOptionsFor(current, catalogRefs) {
    var out = [];
    var seen = {};
    function add(v, kind) {
      if (!v || seen[v]) return;
      seen[v] = 1;
      out.push({ value: v, kind: kind, selected: v === current });
    }
    if (!current) add("__none__", "blank");
    add(current, "current");
    (catalogRefs || []).forEach(function (r) { add(r, "catalog"); });
    if (!current) out.forEach(function (o) { o.selected = o.value === "__none__"; });
    else if (!out.some(function (o) { return o.selected; }) && out.length) {
      var first = out.filter(function (o) { return o.kind !== "custom"; })[0];
      if (first) first.selected = true;
    }
    return out;
  }

  var comboTimer = null;
  function debounceCombo(input) {
    if (comboTimer) window.clearTimeout(comboTimer);
    comboTimer = window.setTimeout(function () { fetchOptions(input, input.value || ""); }, 220);
  }

  function closeMenus(except) {
    document.querySelectorAll(".combo-menu").forEach(function (m) {
      if (m !== except) m.remove();
    });
  }

  function openCombo(anchor, input) {
    fetchOptions(input, input.value || "");
    input.focus();
  }

  function fetchOptions(input, q) {
    var parts = q.split("/");
    var conn = "conn=";
    var query = q;
    if (parts.length > 1 && parts[0]) {
      conn = "conn=" + encodeURIComponent(parts[0]);
      query = parts.slice(1).join("/");
    }
    var url = "/api/catalog?q=" + encodeURIComponent(query) + "&" + conn + "&limit=50";
    apiFetch(url, false).then(function (resp) {
      return resp.json().then(function (data) { return data; });
    }).then(function (data) {
      var list = (data && data.models) ? data.models : [];
      // fixes7: the primary picker must not offer catalog-ineligible
      // rows. /api/catalog rows carry no `eligible` flag today, so
      // this only bites when the API starts sending one; the
      // already-assigned ref (the input's current value) stays
      // visible. The /gui/catalog/options fallback already filters
      // server-side in picker_suggestions. Identity is (conn, full
      // model id): ref = conn + "/" + model, split on first slash.
      var current = (input.value || "").trim();
      var refs = list.filter(function (m) {
        if (m.eligible === false) {
          var ref = (m.conn ? m.conn + "/" : "") + (m.model || "");
          return ref && ref === current;
        }
        return true;
      }).map(function (m) { return (m.conn ? m.conn + "/" : "") + (m.model || ""); }).filter(Boolean);
      showMenu(input, refs);
    }).catch(function () {
      // Fallback to the server-rendered fragment endpoint.
      var url2 = "/gui/catalog/options?q=" + encodeURIComponent(query);
      apiFetch(url2, false).then(function (resp) { return resp.text(); }).then(function (html) {
        var tmp = document.createElement("div");
        tmp.innerHTML = html;
        var refs = [];
        tmp.querySelectorAll("[data-ref]").forEach(function (li) { refs.push(li.getAttribute("data-ref")); });
        showMenu(input, refs);
      }).catch(function () { /* offline: typing still works */ });
    });
  }

  function showMenu(input, refs) {
    closeMenus(null);
    if (!refs.length) return;
    var menu = document.createElement("div");
    menu.className = "combo-menu";
    menu.setAttribute("role", "listbox");
    var active = -1;
    refs.slice(0, 12).forEach(function (ref, i) {
      var opt = document.createElement("div");
      opt.setAttribute("role", "option");
      opt.setAttribute("tabindex", "-1");
      opt.setAttribute("aria-selected", "false");
      opt.textContent = ref;
      opt.addEventListener("click", function (ev) {
        ev.preventDefault();
        pickRef(input, ref);
        menu.remove();
      });
      opt.addEventListener("touchend", function (ev) {
        ev.preventDefault();
        pickRef(input, ref);
        menu.remove();
      }, { passive: false });
      menu.appendChild(opt);
    });
    document.body.appendChild(menu);
    var rect = input.getBoundingClientRect();
    menu.style.left = (window.scrollX + rect.left) + "px";
    menu.style.top = (window.scrollY + rect.bottom + 4) + "px";
    function moveActive(delta) {
      var opts = menu.querySelectorAll("[role='option']");
      opts.forEach(function (o) { o.setAttribute("aria-selected", "false"); });
      active = Math.max(0, Math.min(opts.length - 1, active + delta));
      if (opts[active]) {
        opts[active].setAttribute("aria-selected", "true");
        opts[active].scrollIntoView({ block: "nearest" });
      }
    }
    function onKey(ev) {
      if (ev.key === "ArrowDown") { ev.preventDefault(); moveActive(1); }
      else if (ev.key === "ArrowUp") { ev.preventDefault(); moveActive(-1); }
      else if (ev.key === "Enter" || ev.key === " ") {
        var opts = menu.querySelectorAll("[role='option']");
        if (active >= 0 && opts[active]) { ev.preventDefault(); pickRef(input, opts[active].textContent); menu.remove(); }
      } else if (ev.key === "Escape") {
        menu.remove();
        input.focus();
      }
    }
    input.addEventListener("keydown", onKey);
    menu.addEventListener("mouseleave", function () { window.setTimeout(function () { input.removeEventListener("keydown", onKey); }, 50); });
    // Longer blur grace: on iOS a tap blurs the input before the
    // option's click/touchend fires, so removing the menu at 150 ms
    // occasionally swallowed the pick. 800 ms covers the tap.
    input.addEventListener("blur", function () { window.setTimeout(function () { if (document.contains(menu)) menu.remove(); }, 800); });
  }

  function pickRef(input, ref) {
    input.value = ref;
    input.dispatchEvent(new Event("input", { bubbles: true }));
    setDirty(true);
    // Force an immediate save while the value is fresh: the debounced
    // save fires 600ms later, by which time a navigation would lose it.
    var f = input.closest("form[data-autosave]");
    if (f) autosaveFormNow(f);
    announce("Selected " + ref);
  }

  // Full-ref echo under a tier field shows ONLY when the input
  // actually clips the value (scrollWidth > clientWidth). Pure
  // predicate is node-tested; sync re-checks on every input.
  function refEchoClips(input) {
    if (!input || !input.value) return false;
    try {
      var sw = input.scrollWidth || 0;
      var cw = input.clientWidth || 0;
      if (cw > 0) return sw > cw + 1;
      return input.value.length > 0 && input.scrollLeft > 0;
    } catch (e) { return false; }
  }

  function syncRefEcho(input) {
    var chip = input.closest(".cell-chip");
    var echo = chip && chip.querySelector("[data-ref-echo]");
    if (!echo) return;
    echo.textContent = input.value || "";
    echo.hidden = !refEchoClips(input);
  }

  function syncAllRefEchoes() {
    document.querySelectorAll(".cell-chip input[type=\"text\"]").forEach(function (input) {
      syncRefEcho(input);
    });
  }

  function wireRefEchoes() {
    document.querySelectorAll(".cell-chip input[type=\"text\"]").forEach(function (input) {
      syncRefEcho(input);
      if (input.getAttribute("data-ref-echo-wired")) return;
      input.setAttribute("data-ref-echo-wired", "1");
      input.addEventListener("input", function () { syncRefEcho(input); });
      input.addEventListener("change", function () { syncRefEcho(input); });
    });
    if (!wireRefEchoes._bound) {
      wireRefEchoes._bound = true;
      window.addEventListener("resize", syncAllRefEchoes);
      if (document.fonts && document.fonts.ready && document.fonts.ready.then) {
        document.fonts.ready.then(syncAllRefEchoes);
      }
      document.addEventListener("dr-autosave-done", syncAllRefEchoes);
      document.addEventListener("htmx:afterSwap", function () {
        requestAnimationFrame(syncAllRefEchoes);
      });
    }
  }

  /* ------------------------------------------------------------------
   * Phone tables ("grid" contract, 2026-12-26-phone-tables).
   * Server emits plain table.grid[data-grid] in div.grid-wrap; without
   * JS every column shows and scrolls. With JS: sort by tapping a
   * heading, per-column filters + search in a toolbar, tap a row to
   * reveal data-detail columns. Sort, filters, search and the open
   * row are kept per table id in memory so an htmx refresh of the
   * same table re-applies them instead of resetting (review focus 1).
   * The parsing/comparison/filter helpers are pure and exported so
   * node (grid.test.cjs) can test them without a DOM.
   * ------------------------------------------------------------------ */

  // The one phone rule every grid shares (fc): narrow viewports keep
  // the first four non-detail columns in the row; every other column
  // (non-detail extras AND data-detail) rides the tapped row instead.
  // Pure so grid.test.cjs can pin it without a DOM.
  function phoneKeepIndices(cols) {
    var keep = [];
    (cols || []).forEach(function (col, i) {
      if (!col.detail && !col.action && keep.length < 4) keep.push(i);
    });
    return keep;
  }

  function parseNum(text) {
    if (text == null) return null;
    var s = String(text).trim();
    if (!s || s === "—") return null;
    var m = s.match(/-?\$?\d[\d,]*(?:\.\d+)?/);
    if (!m) return null;
    var n = parseFloat(m[0].replace(/,/g, "").replace("$", ""));
    if (isNaN(n)) return null;
    var rest = s.slice(m.index + m[0].length).trim();
    if (rest.charAt(0) === "K" || rest.charAt(0) === "k") n *= 1e3;
    else if (rest.charAt(0) === "M" && (rest.length === 1 || !/[A-Za-z]/.test(rest.charAt(1)))) n *= 1e6;
    return n;
  }

  // --- Auto-populated filter helpers (pure, node-tested) ---
  // Numeric thresholds derived from a column's rows: every distinct
  // value when few, else quartile picks (min drops the max so no
  // option matches nothing, max drops the min symmetrically).
  function thresholdsFor(values, kind) {
    var seen = {}, nums = [];
    (values || []).forEach(function (v) {
      var n = parseNum(v);
      if (n == null) return;
      var lab = formatNumThreshold(n);
      if (seen[lab]) return;
      seen[lab] = 1; seen[n] = 1; nums.push(n);
    });
    nums.sort(function (a, b) { return a - b; });
    if (nums.length <= 6) return nums;
    var picks = [0.25, 0.5, 0.75].map(function (q) { return nums[Math.min(nums.length - 1, Math.floor(q * nums.length))]; });
    if (kind === "min") picks.push(nums[nums.length - 2]);
    else picks.unshift(nums[1]);
    var seenLabel = {};
    return picks.filter(function (v) {
      var lab = formatNumThreshold(v);
      if (seenLabel[lab]) return false;
      seenLabel[lab] = 1;
      return picks.indexOf(v) === picks.indexOf(v);
    }).sort(function (a, b) { return a - b; });
  }
  // No-price sentinel: numeric data-sort "-1" while display is "—".
  // Counts as missing for min/max filters only; sort keeps raw value.
  function missingForFilter(value, display, colIdx, columns) {
    var col = columns && columns[colIdx] ? columns[colIdx] : null;
    if (!col || col.type !== "num") return false;
    var v = value == null ? "" : String(value).trim();
    var d = display == null ? "" : String(display).trim();
    if (v === "-1" && (d === "—" || d === "-")) return true;
    return false;
  }
  // Stale selections: keep a selected value listed after refresh even
  // when no current row has it, so control never reads All while filtering.
  function mergeStaleValues(selected, present, kind) {
    var out = (present || []).slice();
    var have = {};
    out.forEach(function (v) { have[String(v).toLowerCase()] = 1; });
    (selected || []).forEach(function (v) {
      var s = String(v);
      if (!s) return; // blank is the All/Any option, never a stale value
      if (kind === "tags") {
        if (have[s.toLowerCase()]) return;
        out.push(s.charAt(0).toUpperCase() + s.slice(1));
      } else if (!have[s.toLowerCase()]) out.push(s);
    });
    return out.sort(function (a, b) {
      var la = String(a).toLowerCase(), lb = String(b).toLowerCase();
      return la < lb ? -1 : la > lb ? 1 : 0;
    });
  }
  // Tag options from display text (proper capitalisation preserved).
  // Splits on comma (Providers) and middot (Modalities joined forms).
  function tagOptionsFor(cells, splitMiddot) {
    var seen = {}, out = [];
    (cells || []).forEach(function (cell) {
      var parts = parseTagsRaw(cell, splitMiddot);
      parts.forEach(function (t) {
        var k = t.toLowerCase();
        if (!t || !seen[k]) { seen[k] = 1; out.push(t); }
      });
    });
    return out.sort(function (a, b) {
      var la = a.toLowerCase(), lb = b.toLowerCase();
      return la < lb ? -1 : la > lb ? 1 : 0;
    });
  }
  // Raw tag split without lowercasing (for option labels).
  function parseTagsRaw(text, splitMiddot) {
    if (text == null) return [];
    var s = String(text).trim();
    if (!s || s === "—" || s === "·") return [];
    var parts = splitMiddot ? s.split(/[,·]/) : s.split(",");
    return parts.map(function (t) { return t.trim(); })
      .filter(function (t) { return t !== "" && t !== "—" && t !== "·"; });
  }
  // Distinct trimmed cell values for text/select dropdowns: blanks and
// dashes dropped, deduped case-insensitively (first spelling wins), sorted.
function distinctValues(values) {
  var seen = {}, out = [];
  (values || []).forEach(function (v) {
    var s = v == null ? "" : String(v).trim();
    if (!s || s === "\u2014" || s === "-") return;
    var k = s.toLowerCase();
    if (seen[k]) return;
    seen[k] = 1; out.push(s);
  });
  out.sort(function (a, b) { var la = a.toLowerCase(), lb = b.toLowerCase(); return la < lb ? -1 : la > lb ? 1 : 0; });
  return out;
}
// Tags matching: Modalities requires every picked tag; Providers (and
// any other tags column) matches any picked tag. Unknown label = OR,
// which preserves the pre-existing Providers behaviour.
function tagMatchMode(label) {
  return String(label == null ? "" : label).trim().toLowerCase() === "modalities" ? "and" : "or";
}
function tagsPass(have, wanted, mode) {
  if (!wanted || !wanted.length) return true;
  var norm = wanted.map(function (t) { return String(t).trim().toLowerCase(); });
  var i;
  if (mode === "and") {
    for (i = 0; i < norm.length; i++) if (have.indexOf(norm[i]) === -1) return false;
    return true;
  }
  for (i = 0; i < norm.length; i++) if (have.indexOf(norm[i]) !== -1) return true;
  return false;
}
function formatNumThreshold(n) {
    var a = Math.abs(n);
    if (a >= 1e6) return trimNum(n / 1e6) + "M";
    if (a >= 1e3) return trimNum(n / 1e3) + "K";
    return trimNum(n);
  }
  function trimNum(n) {
    var s = String(Math.round(n * 1000) / 1000);
    return s;
  }
  // US Eastern calendar windows. etStartOfDay: ET midnight as epoch
  // ms. Uses the runtime's America/New_York offset so DST is right.
  function etMidnightOf(ms) {
    var parts = new Intl.DateTimeFormat("en-CA", { timeZone: "America/New_York", year: "numeric", month: "2-digit", day: "2-digit" }).formatToParts(new Date(ms));
    var y = 0, mo = 1, d = 1;
    parts.forEach(function (p) {
      if (p.type === "year") y = +p.value; else if (p.type === "month") mo = +p.value; else if (p.type === "day") d = +p.value;
    });
    var guess = Date.UTC(y, mo - 1, d, 5, 0, 0);
    var off = new Intl.DateTimeFormat("en-US", { timeZone: "America/New_York", timeZoneName: "longOffset" }).formatToParts(new Date(guess)).filter(function (p) { return p.type === "timeZoneName"; })[0];
    var m = off && /GMT([+-])(\d{1,2}):(\d{2})/.exec(off.value);
    var offH = m ? (+m[2] + +m[3] / 60) * (m[1] === "-" ? -1 : 1) : -5;
    return Date.UTC(y, mo - 1, d, 0, 0, 0) - Math.round(offH * 3600000);
  }
  function etStartOfDay(nowMs) { return etMidnightOf(nowMs); }
  // kind: "0" Any, "1" Today, "2" Last 7, "3" Last 30, "4" Last 90,
  // "5" Never. Returns {start,end} epoch ms (end exclusive), the
  // string "never", or null for Any.
  // ET calendar-day arithmetic: shift the ET date, then take its midnight.
  function etAddCalendarDays(ms, days) {
    var parts = new Intl.DateTimeFormat("en-CA", { timeZone: "America/New_York", year: "numeric", month: "2-digit", day: "2-digit" }).formatToParts(new Date(ms));
    var y = 0, mo = 1, d = 1;
    parts.forEach(function (p) {
      if (p.type === "year") y = +p.value; else if (p.type === "month") mo = +p.value; else if (p.type === "day") d = +p.value;
    });
    var shifted = new Date(Date.UTC(y, mo - 1, d + days, 12, 0, 0));
    return etMidnightOf(shifted.getTime());
  }
  function dateWindow(kind, nowMs) {
    var k = String(kind == null ? "0" : kind);
    if (k === "0" || k === "") return null;
    if (k === "5") return "never";
    var startOfToday = etMidnightOf(nowMs);
    var days = k === "1" ? 1 : k === "2" ? 7 : k === "3" ? 30 : 90;
    return { start: etAddCalendarDays(nowMs, -(days - 1)), end: etAddCalendarDays(nowMs, 1) };
  }
  var DATE_KIND_LABELS = ["Any", "Today", "Last 7 days", "Last 30 days", "Last 90 days", "Never"];

  function parseTags(text) {
    if (text == null) return [];
    var s = String(text).trim();
    if (!s || s === "—") return [];
    return s.split(/[,·]/).map(function (t) { return t.trim().toLowerCase(); })
      .filter(function (t) { return t !== "" && t !== "—" && t !== "·"; });
  }

  // dir: 1 ascending, -1 descending. Missing ("—"/blank/unparseable)
  // values sort last in both directions.
  function compareValues(a, b, type, dir) {
    var d = dir < 0 ? -1 : 1;
    if (type === "num") {
      var na = parseNum(a), nb = parseNum(b);
      if (na == null && nb == null) return 0;
      if (na == null) return 1;
      if (nb == null) return -1;
      if (na === nb) return 0;
      return (na < nb ? -1 : 1) * d;
    }
    var sa = (a == null ? "" : String(a)).trim();
    var sb = (b == null ? "" : String(b)).trim();
    var am = sa === "" || sa === "—" || sa === "-", bm = sb === "" || sb === "—" || sb === "-";
    if (am && bm) return 0;
    if (am) return 1;
    if (bm) return -1;
    var la = sa.toLowerCase(), lb = sb.toLowerCase();
    if (la === lb) return 0;
    return (la < lb ? -1 : 1) * d;
  }

  // values: per-column search values (data-sort or cell text).
  // filters: {search, min:{col:"n"}, max:{col:"n"}, select:{col:"v"}, tags:{col:["t"]}}
  function rowPasses(values, displayValues, filters, columns) {
    var f = filters || {};
    if (f.search) {
      var q = String(f.search).toLowerCase();
      // Strip the "est." mark so searching "est" cannot match every
      // estimated row just because of the mark (M2).
      var stripEst = function (v) { return String(v == null ? "" : v).replace(/\best\./gi, " "); };
      var hay = (values || []).map(stripEst).concat((displayValues || []).map(stripEst)).join(" ").toLowerCase();
      if (hay.indexOf(q) === -1) return false;
    }
    if (f.min) {
      for (var k in f.min) {
        if (!Object.prototype.hasOwnProperty.call(f.min, k)) continue;
        var bound = parseNum(f.min[k]);
        if (bound == null) continue;
        var v = parseNum(values[+k]);
        if (v == null || missingForFilter(values[+k], displayValues && displayValues[+k], +k, columns) || v < bound) return false;
      }
    }
    if (f.max) {
      for (var k2 in f.max) {
        if (!Object.prototype.hasOwnProperty.call(f.max, k2)) continue;
        var bound2 = parseNum(f.max[k2]);
        if (bound2 == null) continue;
        var v2 = parseNum(values[+k2]);
        if (v2 == null || missingForFilter(values[+k2], displayValues && displayValues[+k2], +k2, columns) || v2 > bound2) return false;
      }
    }
    if (f.select) {
      for (var k3 in f.select) {
        if (!Object.prototype.hasOwnProperty.call(f.select, k3)) continue;
        var sel = f.select[k3];
        if (!sel) continue;
        var col3 = columns && columns[+k3] ? columns[+k3] : null;
        var src3 = (col3 && col3.type === "num") ? values[+k3] : (displayValues && displayValues[+k3] != null ? displayValues[+k3] : values[+k3]);
        if (String(src3 == null ? "" : src3).trim().toLowerCase() !== String(sel).trim().toLowerCase()) return false;
      }
    }
    if (f.text) {
      for (var k5 in f.text) {
        if (!Object.prototype.hasOwnProperty.call(f.text, k5)) continue;
        var needle = String(f.text[k5]).toLowerCase();
        if (!needle) continue;
        // Strip "est." mark here too (same as global search, M2), so
        // filtering "est" cannot match every estimated row.
        var stripEst5 = function (v) { return String(v == null ? "" : v).replace(/\best\./gi, " "); };
        var hay5 = stripEst5(values[+k5]) + " " +
          stripEst5(displayValues && displayValues[+k5] != null ? displayValues[+k5] : "");
        if (hay5.toLowerCase().indexOf(needle) === -1) return false;
      }
    }
    if (f.tags) {
      for (var k4 in f.tags) {
        if (!Object.prototype.hasOwnProperty.call(f.tags, k4)) continue;
        var wanted = f.tags[k4] || [];
        if (!wanted.length) continue;
        var have = parseTags(values[+k4]);
        // Providers = OR (any picked provider); Modalities (and any
        // other tags column) = AND (every picked tag present).
        var mode = tagMatchMode(columns && columns[+k4] ? columns[+k4].label : "");
        if (!tagsPass(have, wanted, mode)) return false;
      }
    }
    if (f.date) {
      for (var k6 in f.date) {
        if (!Object.prototype.hasOwnProperty.call(f.date, k6)) continue;
        var win = dateWindow(f.date[k6], f._dateNow != null ? f._dateNow : Date.now());
        if (win == null) continue;
        var raw = String(values[+k6] == null ? "" : values[+k6]).trim();
        var ms = raw === "" || raw === "—" ? 0 : parseFloat(raw);
        if (isNaN(ms)) ms = parseNum(raw) || 0;
        if (win === "never") { if (ms !== 0) return false; }
        else if (ms === 0 || ms < win.start || ms >= win.end) return false;
      }
    }
    return true;
  }

  // columns: [{type, filter, detail, label}]
  // state: {sortCol, sortDir, filters, openKey}
  function applyGridState(rows, columns, state) {
    var visible = [];
    rows.forEach(function (r) {
      if (rowPasses(r.values, r.display, state.filters, columns)) visible.push(r);
      else state.openKey = state.openKey === r.key ? null : state.openKey;
    });
    if (typeof state.sortCol === "number" && state.sortCol >= 0) {
      var col = columns[state.sortCol] || {};
      var type = col.type || "text";
      var idx = state.sortCol;
      var dir = state.sortDir < 0 ? -1 : 1;
      visible = visible.slice().sort(function (a, b) {
        var c = compareValues(a.values[idx], b.values[idx], type, dir);
        if (c !== 0) return c;
        return a.order - b.order; // stable: keep server order within ties
      });
    }
    return visible;
  }

  // D1: identity keys are assigned ONCE over the FULL server-ordered
  // list (first cell + occurrence among equal values). Filtering or
  // sorting afterwards must not renumber them, or the open row would
  // jump to a different row while filtered.
  function assignRowKeys(rows) {
    var seen = {};
    rows.forEach(function (r) {
      var first = "";
      if (r.values) { for (var vi = 0; vi < r.values.length; vi++) { if (r.values[vi]) { first = String(r.values[vi]); break; } } }
      var occ = seen[first] || 0;
      seen[first] = occ + 1;
      r.key = first + "\u0000" + occ;
    });
    return rows;
  }

  // D1: visible subset of the FULL row list. render() always filters
  // this full list, never the (already filtered) DOM, so clearing a
  // search/filter brings every row back.
  function filterRows(rows, filters, columns) {
    var f = filters || {};
    return rows.filter(function (r) { return rowPasses(r.values, r.display, f, columns); });
  }

  // --- #7 active-filter chips (pure, node-tested) ---------------------
  // One chip per active filter: search box, select/text, min/max
  // threshold, date window or each picked tag. Unknown columns keep a
  // stable fallback label so an active filter is never hidden.
  function gridFilterChips(filters, columns) {
    var f = filters || {};
    var cols = columns || [];
    var out = [];
    function labelOf(i) {
      var c = cols[i];
      return (c && c.label) || ("Column " + i);
    }
    var q = (f.search == null ? "" : String(f.search)).trim();
    if (q) out.push({ kind: "search", col: -1, text: "Search: " + q });
    Object.keys(f.select || {}).forEach(function (k) {
      var v = f.select[k];
      if (v == null || v === "") return;
      out.push({ kind: "select", col: Number(k), text: labelOf(Number(k)) + ": " + v });
    });
    Object.keys(f.min || {}).forEach(function (k) {
      var n = parseNum(f.min[k]);
      if (n == null) return;
      out.push({ kind: "min", col: Number(k), text: labelOf(Number(k)) + " \u2265 " + formatNumThreshold(n) });
    });
    Object.keys(f.max || {}).forEach(function (k) {
      var n = parseNum(f.max[k]);
      if (n == null) return;
      out.push({ kind: "max", col: Number(k), text: labelOf(Number(k)) + " \u2264 " + formatNumThreshold(n) });
    });
    Object.keys(f.date || {}).forEach(function (k) {
      var raw = f.date[k];
      if (raw == null || raw === "" || raw === "0") return;
      var lab = DATE_KIND_LABELS[Number(raw)] || String(raw);
      out.push({ kind: "date", col: Number(k), text: labelOf(Number(k)) + ": " + lab });
    });
    Object.keys(f.tags || {}).forEach(function (k) {
      (f.tags[k] || []).forEach(function (v) {
        if (v == null || String(v).trim() === "") return;
        out.push({ kind: "tags", col: Number(k), text: labelOf(Number(k)) + ": " + v });
      });
    });
    return out;
  }

  // Pure: clearing filters resets the filters bag and leaves sort/open
  // state to the caller (sort stays as chosen).
  function clearGridFilters(state) {
    if (state) state.filters = {};
    return state ? state.filters : {};
  }

  // Node tests (models-grid.test.cjs) load the pure helpers via a vm
  // slice before the module.exports literal at the bottom.
  if (isNode) {
    Object.assign(module.exports, {
      gridFilterChips: gridFilterChips,
      clearGridFilters: clearGridFilters,
    });
  }

  var gridStates = {}; // per table id: {sortCol, sortDir, filters, openKey}

  function gridState(id) {
    if (!gridStates[id]) gridStates[id] = { sortCol: -1, sortDir: 1, filters: {}, openKey: null, filtersOpen: false };
    return gridStates[id];
  }

  // Focus record for a swap that is about to destroy the toolbar
  // (e.g. Savings innerHTML poll): {id, kind, caret} where kind is
  // "search" or "col:filterkind". Set on htmx:beforeSwap ONLY when that
  // swap will really happen (detail.shouldSwap, !detail.isError) and the
  // target contains the focused control; consumed by the matching
  // afterSwap's wireGrid and cleared there, so a no-swap request (204,
  // 4xx/5xx, cancelled) leaves it untouched and it can never fire at a
  // later unrelated swap. Null when the user was elsewhere -- focus is
  // then never stolen.
  var gridPendingFocus = null;
  function gridFocusKeyOf(el) {
    if (!el || typeof el.hasAttribute !== "function") return null;
    // Filter inputs carry no data-grid-for; take the table id from the
    // enclosing toolbar (search/sort controls carry it directly).
    var tb = el.closest ? el.closest("[data-grid-toolbar]") : null;
    var id = el.getAttribute("data-grid-for") || (tb ? tb.getAttribute("data-grid-for") : "") || "";
    if (!id) return null;
    var caret = null;
    try { caret = el.selectionStart; } catch (e) { caret = null; }
    if (el.hasAttribute("data-grid-search")) return { id: id, kind: "search", caret: caret };
    if (el.hasAttribute("data-grid-filter")) {
      return {
        id: id,
        kind: (el.getAttribute("data-grid-col") || "") + ":" + (el.getAttribute("data-grid-filter") || ""),
        caret: caret
      };
    }
    if (el.hasAttribute("data-grid-tag")) {
      var holder = el.closest ? el.closest("[data-grid-filter]") : null;
      if (holder) return { id: id, kind: (holder.getAttribute("data-grid-col") || "") + ":" + (holder.getAttribute("data-grid-filter") || "") + ":" + (el.getAttribute("data-grid-tag") || ""), caret: caret };
    }
    return null;
  }
  // Refocus matching control in a toolbar after render() rebuilt
  // filter options (focusKey from gridFocusKeyOf); checkbox targets
  // include the tag name so the ticked box keeps focus.
  function restoreGridFocus(root, focusKey) {
    if (!root || !root.querySelectorAll || !focusKey) return;
    var target = null;
    if (focusKey.kind === "search") target = root.querySelector("[data-grid-search]");
    else root.querySelectorAll("[data-grid-filter], [data-grid-tag]").forEach(function (inp) {
      var k = null;
      if (inp.hasAttribute("data-grid-tag")) {
        var h = inp.closest ? inp.closest("[data-grid-filter]") : null;
        if (h) k = (h.getAttribute("data-grid-col") || "") + ":" + (h.getAttribute("data-grid-filter") || "") + ":" + (inp.getAttribute("data-grid-tag") || "");
      } else k = (inp.getAttribute("data-grid-col") || "") + ":" + (inp.getAttribute("data-grid-filter") || "");
      if (k === focusKey.kind) target = inp;
    });
    if (target && target.focus) target.focus();
  }

  function readRow(row) {
    var cells = Array.prototype.slice.call(row.querySelectorAll(":scope > td"));
    // #6: the model cell carries the disclosure button and badges, not
    // part of the model name — strip them so filter options and search
    // values read the plain model name.
    var nameIdx = 0;
    cells.forEach(function (td, i) { if (td.classList && td.classList.contains("grid-name-cell")) nameIdx = i; });
    var display = cells.map(function (td, i) {
      if (i !== 0 && i !== nameIdx) return td.textContent.trim();
      var clone = td.cloneNode(true);
      clone.querySelectorAll("details, form, button, summary, .tag-free").forEach(function (n) {
        if (n.parentNode) n.parentNode.removeChild(n);
      });
      return clone.textContent.trim();
    });
    var values = cells.map(function (td, i) {
      var ds = td.getAttribute("data-sort");
      return ds != null ? ds : (td.getAttribute("data-detail-text") || display[i]);
    });
    // D4: the pinned first column is capped with ellipsis; keep the
    // full text reachable via title (the detail row also carries it).
    if (cells.length && display[nameIdx]) cells[nameIdx].setAttribute("title", display[nameIdx]);
    return { values: values, display: display };
  }

  function buildToolbar(table, wrap, cols, stateKey, onChange) {
    var tb = document.createElement("div");
    tb.className = "grid-toolbar";
    tb.setAttribute("data-grid-toolbar", "");
    tb.setAttribute("data-grid-for", stateKey);

    var search = document.createElement("input");
    search.type = "search";
    search.className = "grid-search";
    search.setAttribute("aria-label", "Search");
    search.placeholder = "Search";
    search.setAttribute("data-grid-search", "");
    search.setAttribute("data-grid-for", stateKey);
    tb.appendChild(search);

    var hasFilters = cols.some(function (c) { return c.filter; });
    var panel = null;
    var filterBtn = null;
    if (hasFilters) {
      filterBtn = document.createElement("button");
      filterBtn.type = "button";
      filterBtn.className = "btn-secondary grid-filters-btn";
      filterBtn.textContent = "Filters";
      filterBtn.setAttribute("aria-expanded", "false");
      tb.appendChild(filterBtn);

      panel = document.createElement("div");
      panel.className = "grid-filters-panel";
      panel.hidden = true;
      panel.setAttribute("data-grid-filters", "");
      panel.setAttribute("data-grid-for", stateKey);

      var st = gridState(stateKey);
      cols.forEach(function (col, i) {
        if (!col.filter) return;
        var field = document.createElement("div");
        field.className = "grid-filter-field";
        var lab = document.createElement("label");
        lab.textContent = col.label;
        lab.setAttribute("for", "gf-" + stateKey + "-" + i);
        field.appendChild(lab);
        var input = null;
        if (col.filter === "text") {
          // Auto-populated dropdown of distinct values; nothing typed
          // in the panel (global Search box outside panel stays).
          input = document.createElement("select");
        } else if (col.filter === "min" || col.filter === "max") {
          input = document.createElement("select");
        } else if (col.filter === "date") {
          input = document.createElement("select");
        } else if (col.filter === "select") {
          input = document.createElement("select");
        } else if (col.filter === "tags") {
          // Visible checkbox list, not a native multi-select (iOS
          // shows it as "0 Items"); options filled from the rows.
          input = document.createElement("div");
          input.className = "grid-tags-checks";
        }
        if (input) {
          input.id = "gf-" + stateKey + "-" + i;
          input.setAttribute("data-grid-filter", col.filter);
          input.setAttribute("data-grid-col", String(i));
          field.appendChild(input);
        }
        panel.appendChild(field);
      });
      tb.appendChild(panel);
      filterBtn.addEventListener("click", function () {
        panel.hidden = !panel.hidden;
        filterBtn.setAttribute("aria-expanded", panel.hidden ? "false" : "true");
        gridState(stateKey).filtersOpen = !panel.hidden;
      });
    }

    var sortWrap = document.createElement("label");
    sortWrap.className = "grid-sort-label";
    var sortLab = document.createElement("span");
    sortLab.className = "sort-by-text";
    sortLab.textContent = "Sort by";
    sortWrap.appendChild(sortLab);
    var sortSel = document.createElement("select");
    sortSel.className = "grid-sort";
    sortSel.setAttribute("aria-label", "Sort by");
    sortSel.setAttribute("data-grid-sort", "");
    sortSel.setAttribute("data-grid-for", stateKey);
    cols.forEach(function (col, i) {
      if (col.action) return;
      var opt = document.createElement("option");
      opt.value = String(i);
      opt.textContent = col.label;
      sortSel.appendChild(opt);
    });
    sortWrap.appendChild(sortSel);
    tb.appendChild(sortWrap);

    search.addEventListener("input", onChange);
    if (panel) {
      panel.addEventListener("input", function (ev) {
        var el = ev.target;
        if (!el || typeof el.getAttribute !== "function") return;
        var holder = el.closest ? el.closest("[data-grid-filter]") : null;
        var kind = holder ? holder.getAttribute("data-grid-filter") : el.getAttribute("data-grid-filter");
        if (!kind) return;
        var colIdx = parseInt(holder ? holder.getAttribute("data-grid-col") || "0" : el.getAttribute("data-grid-col") || "0", 10);
        var filters = gridState(stateKey).filters;
        filters.min = filters.min || {};
        filters.max = filters.max || {};
        filters.select = filters.select || {};
        filters.tags = filters.tags || {};
        if (kind === "text" || kind === "select") {
          filters.select = filters.select || {};
          if (el.value) filters.select[String(colIdx)] = el.value;
          else delete filters.select[String(colIdx)];
          if (filters.text) delete filters.text[String(colIdx)];
        } else if (kind === "date") {
          filters.date = filters.date || {};
          if (el.value && el.value !== "0") filters.date[String(colIdx)] = el.value; else delete filters.date[String(colIdx)];
        } else if (kind === "min" || kind === "max") {
          // Apply on input too (not only change): a half-typed number
          // would otherwise be lost when the 60s refresh swaps the grid.
          if (kind === "min") {
            if (el.value.trim()) filters.min[String(colIdx)] = el.value.trim();
            else delete filters.min[String(colIdx)];
          } else {
            if (el.value.trim()) filters.max[String(colIdx)] = el.value.trim();
            else delete filters.max[String(colIdx)];
          }
          gridState(stateKey).filters._typed = gridState(stateKey).filters._typed || {};
          if (el.value) gridState(stateKey).filters._typed[String(colIdx) + ":" + kind] = el.value;
          else delete gridState(stateKey).filters._typed[String(colIdx) + ":" + kind];
        } else if (kind === "tags") {
          var pickedI = [];
          var boxI = holder || el;
          var checksI = boxI.querySelectorAll ? boxI.querySelectorAll("input[type='checkbox'][data-grid-tag]") : [];
          for (var ii = 0; ii < checksI.length; ii++) if (checksI[ii].checked) pickedI.push(checksI[ii].getAttribute("data-grid-tag"));
          if (pickedI.length) filters.tags[String(colIdx)] = pickedI;
          else delete filters.tags[String(colIdx)];
        }
        onChange();
      });
      panel.addEventListener("change", function (ev) {
        var el = ev.target;
        if (!el || typeof el.getAttribute !== "function") return;
        var holder = el.closest ? el.closest("[data-grid-filter]") : null;
        var kind = holder ? holder.getAttribute("data-grid-filter") : el.getAttribute("data-grid-filter");
        if (!kind) return;
        var colIdx = parseInt(holder ? holder.getAttribute("data-grid-col") || "0" : el.getAttribute("data-grid-col") || "0", 10);
        var filters = gridState(stateKey).filters;
        filters.min = filters.min || {};
        filters.max = filters.max || {};
        filters.select = filters.select || {};
        filters.tags = filters.tags || {};
        if (kind === "min") { if (el.value.trim()) filters.min[String(colIdx)] = el.value.trim(); else delete filters.min[String(colIdx)]; }
        else if (kind === "max") { if (el.value.trim()) filters.max[String(colIdx)] = el.value.trim(); else delete filters.max[String(colIdx)]; }
        else if (kind === "select") { if (el.value) filters.select[String(colIdx)] = el.value; else delete filters.select[String(colIdx)]; }
        else if (kind === "tags") {
          var picked = [];
          var box = holder || el;
          var tagChecks = box.querySelectorAll ? box.querySelectorAll("input[type='checkbox'][data-grid-tag]") : [];
          for (var i = 0; i < tagChecks.length; i++) if (tagChecks[i].checked) picked.push(tagChecks[i].getAttribute("data-grid-tag"));
          if (picked.length) filters.tags[String(colIdx)] = picked; else delete filters.tags[String(colIdx)];
        } else if (kind === "date") {
          filters.date = filters.date || {};
          if (el.value && el.value !== "0") filters.date[String(colIdx)] = el.value; else delete filters.date[String(colIdx)];
        } else if (kind === "text") {
          // text columns are dropdowns now: exact match like select
          filters.select = filters.select || {};
          if (el.value) filters.select[String(colIdx)] = el.value; else delete filters.select[String(colIdx)];
          if (filters.text) delete filters.text[String(colIdx)];
        }
        // keep typed values in state so a rebuilt toolbar can restore them
        if (kind === "min" || kind === "max") {
          gridState(stateKey).filters._typed = gridState(stateKey).filters._typed || {};
          if (el.value) gridState(stateKey).filters._typed[String(colIdx) + ":" + kind] = el.value;
          else delete gridState(stateKey).filters._typed[String(colIdx) + ":" + kind];
        }
        onChange();
      });
    }
    sortSel.addEventListener("change", function () {
      var st2 = gridState(stateKey);
      st2.sortCol = parseInt(sortSel.value, 10);
      st2.sortDir = 1;
      syncSortButtons(table, st2);
      onChange();
    });
    return tb;
  }

  function syncSortButtons(table, state) {
    var ths = table.querySelectorAll(":scope > thead > tr > th");
    ths.forEach(function (th, i) {
      var btn = th.querySelector("button.grid-sort-btn");
      if (!btn) return;
      var active = state.sortCol === i;
      th.setAttribute("aria-sort", active ? (state.sortDir < 0 ? "descending" : "ascending") : "none");
      btn.classList.toggle("is-sorted", active);
      btn.classList.toggle("is-desc", active && state.sortDir < 0);
    });
  }

  function populateFilterOptions(table, panel, cols, rows) {
    if (!panel) return;
    cols.forEach(function (col, i) {
      if (!col.filter) return;
      var sel = panel.querySelector('[data-grid-col="' + i + '"]');
      if (!sel) return;
      if (col.filter === "date") {
        var curDate = sel.value || "0";
        if (curDate === "0") {
          var stD = gridState(table.id);
          if (stD.filters.date && stD.filters.date[String(i)]) curDate = stD.filters.date[String(i)];
        }
        while (sel.firstChild) sel.removeChild(sel.firstChild);
        DATE_KIND_LABELS.forEach(function (lab, di) {
          var o = document.createElement("option");
          o.value = String(di); o.textContent = lab;
          if (String(di) === String(curDate)) o.selected = true;
          sel.appendChild(o);
        });
        return;
      }
      if (col.filter === "min" || col.filter === "max") {
        var vals = rows.map(function (r) { return r.values[i]; });
        var ths2 = thresholdsFor(vals, col.filter);
        var curNum = sel.value || "";
        if (!curNum) {
          var stN = gridState(table.id);
          var bag = col.filter === "min" ? stN.filters.min : stN.filters.max;
          if (bag && bag[String(i)]) curNum = bag[String(i)];
        }
        var numPresent = ths2.map(function (v) { return String(v); });
        if (curNum && parseNum(curNum) != null && numPresent.indexOf(String(parseNum(curNum))) === -1 && formatNumThreshold(parseNum(curNum)) !== "") {
          // Stale numeric selection: keep it listed so control never reads Any while filtering.
          numPresent.push(String(curNum));
        }
        numPresent.sort(function (a, b) { return parseNum(a) - parseNum(b); });
        while (sel.firstChild) sel.removeChild(sel.firstChild);
        var anyO = document.createElement("option");
        anyO.value = ""; anyO.textContent = "Any";
        if (!curNum) anyO.selected = true;
        sel.appendChild(anyO);
        numPresent.forEach(function (vs) {
          var v = parseNum(vs);
          var o = document.createElement("option");
          o.value = vs;
          o.textContent = col.filter === "min" ? ">= " + formatNumThreshold(v) : "<= " + formatNumThreshold(v);
          if (curNum && parseNum(curNum) === v) o.selected = true;
          sel.appendChild(o);
        });
        return;
      }
      var isTags = col.filter === "tags";
      var isMiddot = isTags && String(col.label || "").trim().toLowerCase() === "modalities";
      var seen = {};
      var opts = [];
      if (isTags) {
        opts = tagOptionsFor(rows.map(function (r) { return r.display[i]; }), isMiddot);
        opts.forEach(function (t) { seen[t.toLowerCase()] = 1; });
      } else {
        opts = distinctValues(rows.map(function (r) { return r.display[i]; }));
      }
      // keep current selection if the table was rebuilt by htmx;
      // fall back to grid state so a fresh toolbar (no options yet)
      // still shows the applied select/tags filter, not blank.
      var keep = [];
      if (col.filter === "tags") {
        var oldChecks = sel.querySelectorAll ? sel.querySelectorAll("input[type='checkbox'][data-grid-tag]") : [];
        for (var cj = 0; cj < oldChecks.length; cj++) if (oldChecks[cj].checked) keep.push(oldChecks[cj].getAttribute("data-grid-tag"));
      } else {
        for (var j = 0; j < sel.options.length; j++) if (sel.options[j].selected) keep.push(sel.options[j].value);
      }
      if (!keep.length) {
        var stF = gridState(table.id);
        var colK = String(i);
        if ((col.filter === "select" || col.filter === "text") && stF.filters.select && stF.filters.select[colK]) {
          keep.push(stF.filters.select[colK]);
        } else if (col.filter === "tags" && stF.filters.tags && stF.filters.tags[colK]) {
          stF.filters.tags[colK].forEach(function (t) { keep.push(t); });
        }
      }
      // Stale selection: keep vanished picked values listed + selected.
      opts = mergeStaleValues(keep, opts, col.filter === "tags" ? "tags" : "select");
      var keepLower = {};
      keep.forEach(function (kv) { keepLower[String(kv).toLowerCase()] = 1; });
      while (sel.firstChild) sel.removeChild(sel.firstChild);
      if (col.filter === "select" || col.filter === "text") {
        var all = document.createElement("option");
        all.value = "";
        all.textContent = "All";
        sel.appendChild(all);
      }
      if (col.filter === "tags") {
        opts.forEach(function (v) {
          var lab2 = document.createElement("label");
          lab2.className = "grid-tag-check";
          var cb = document.createElement("input");
          cb.type = "checkbox";
          cb.setAttribute("data-grid-tag", v);
          if (keep.indexOf(v) !== -1 || keepLower[String(v).toLowerCase()]) cb.checked = true;
          lab2.appendChild(cb);
          var tagText = document.createElement("span");
          tagText.className = "grid-tag-text";
          tagText.textContent = v;
          lab2.appendChild(tagText);
          sel.appendChild(lab2);
        });
      } else {
        opts.forEach(function (v) {
          var o = document.createElement("option");
          o.value = v;
          o.textContent = v;
          if (keep.indexOf(v) !== -1 || keepLower[String(v).toLowerCase()]) o.selected = true;
          sel.appendChild(o);
        });
      }
    });
  }

  function wireGrid(table) {
    if (!table || table.getAttribute("data-grid-wired") === "1") return;
    table.setAttribute("data-grid-wired", "1");
    table.classList.add("is-grid");
    var wrap = table.closest(".grid-wrap") || table.parentElement;
    var id = table.id || "";
    // #6: Models behaves as a normal collapsible grid even though its
    // wrapper keeps the pinned data-grid-scroll marker; the wrapper gets
    // a class so CSS drops the phone scroll-grid rules for this table.
    var collapsibleGrid = id === "grid-models";
    var activityGrid = id === "grid-activity";
    var isScrollGrid = !collapsibleGrid && !!(table.closest && table.closest("[data-grid-scroll]"));
    if (collapsibleGrid && wrap && wrap.classList) wrap.classList.add("grid-wrap-collapsible");
    if (activityGrid && wrap && wrap.classList) wrap.classList.add("grid-wrap-activity");
    if (!id) { id = "grid-" + Math.random().toString(36).slice(2, 8); table.id = id; }

    // ":scope >" everywhere below: a row's nested <table class="mini">
    // (Usage details) must never contribute headers/rows/cells to this grid.
    var ths = Array.prototype.slice.call(table.querySelectorAll(":scope > thead > tr > th"));
    var cols = ths.map(function (th) {
      return {
        type: (th.getAttribute("data-type") || "text").toLowerCase(),
        filter: (th.getAttribute("data-filter") || "").toLowerCase() || null,
        detail: th.hasAttribute("data-detail"),
        action: th.hasAttribute("data-grid-action"),
        label: th.textContent.trim()
      };
    });

    // #6/#33: live per-row disclosures (Usage, Advertise) are MOVED into
    // the expanded row instead of cloned, so their autosave listeners and
    // open state survive; restored to their home cell when the row
    // closes. Any other grid's nested <details> uses the same move path.
    var movedDetails = [];
    // Open state remembered per (row key, column, details index) so a
    // server swap that replaces the row HTML still restores a panel the
    // user left open while the row stayed expanded.
    var nestedOpen = {};
    function restoreMovedDetails() {
      movedDetails.forEach(function (m) {
        if (m.marker && m.marker.parentNode) m.marker.parentNode.replaceChild(m.node, m.marker);
        else if (m.home && m.node.parentNode !== m.home) m.home.appendChild(m.node);
      });
      movedDetails = [];
    }
    function hideDetailCols() {
      if (isScrollGrid) return;
      cols.forEach(function (col, i) {
        if (!col.detail) return;
        var th = ths[i];
        if (th) th.hidden = true;
        var tb = table.querySelector(":scope > tbody");
        if (!tb) return;
        tb.querySelectorAll(":scope > tr").forEach(function (tr) {
          if (tr.classList && (tr.classList.contains("grid-detail-row") || tr.classList.contains("act-detail"))) return;
          var td = tr.querySelectorAll(":scope > td")[i];
          if (td) td.hidden = true;
        });
      });
    }
    // Phones (2026-12-28): narrow viewports keep only the first four
    // non-detail columns in the row; every column not visible at the
    // current width (non-detail extras AND data-detail columns) rides
    // the tapped row instead, labelled. Generic for every grid (no
    // per-table column numbers): the first keepCount non-detail
    // columns stay, the rest hide on narrow widths and come back on
    // desktop. showDetail includes a column exactly when it is not
    // visible in the row now, measured live (see columnVisibleInRow).
    // Re-runnable: a resize across the breakpoint restores the record
    // and re-renders any open detail row.
    var phoneMq = null;
    function phoneNarrow() {
      return window.innerWidth < 760 || !!document.querySelector(".app-shell.frame-390");
    }
    function phoneKeepIdx() {
      // Phones that show a card row deliberately pick the key columns;
      // everything else rides the tapped row (with labels).
      if (activityGrid) return [0, 2, 4, 6, 7, 8]; // Time, Model, Result, Tokens, API list, Actual cost
      if (id === "grid-models") return cols.map(function (_, i) { return i; });
      return phoneKeepIndices(cols);
    }
    function visibleHeaderCount() {
      var n = 0;
      ths.forEach(function (th) { if (th && !th.hidden) n += 1; });
      return n || cols.length;
    }
    function hidePhoneExtraCols() {
      // Scroll grids never shed columns (server renders none hidden);
      // Activity is the exception: on phones it shows a card row.
      if (isScrollGrid && !activityGrid) return;
      var phone = phoneNarrow();
      var keep = phoneKeepIdx();
      if (activityGrid || id === "grid-models") {
        var cardMode = phone;
        if (table.classList) table.classList.toggle("grid-card", cardMode);
        if (wrap && wrap.classList) wrap.classList.toggle("grid-wrap-card", cardMode);
      }
      cols.forEach(function (col, i) {
        if (!activityGrid && (col.detail || col.action)) return;
        var hide = phone && keep.indexOf(i) < 0;
        var th = ths[i];
        if (th) th.hidden = hide;
        var tb = table.querySelector(":scope > tbody");
        if (!tb) return;
        tb.querySelectorAll(":scope > tr").forEach(function (tr) {
          if (tr.classList && (tr.classList.contains("grid-detail-row") || tr.classList.contains("act-detail"))) return;
          var td = tr.querySelectorAll(":scope > td")[i];
          if (td) td.hidden = hide;
        });
      });
      if (activityGrid) {
        var vis = String(visibleHeaderCount());
        table.querySelectorAll(":scope > tbody > tr.act-detail > td").forEach(function (td) {
          if (td.setAttribute) td.setAttribute("colspan", vis);
        });
      }
    }
    hidePhoneExtraCols();
    if (window.matchMedia) {
      phoneMq = window.matchMedia("(max-width: 759px)");
      var onPhoneMq = function () { hidePhoneExtraCols(); render(); };
      if (phoneMq.addEventListener) phoneMq.addEventListener("change", onPhoneMq);
      else if (phoneMq.addListener) phoneMq.addListener(onPhoneMq);
    }
    hideDetailCols();

    // "Sort by" includes detail columns.
    var state = gridState(id);
    // Phones never scroll sideways (fc): hidePhoneExtraCols above sheds
    // every grid's 5th+ non-detail column into the tapped row, so no
    // scroll cue or hint is ever shown. Wrapper stays overflow-x:hidden.

    var tbody = table.querySelector(":scope > tbody");
    if (!tbody) return;
    // D4: fixed table layout needs a colgroup to pin the first
    // column's width; CSS width on td alone is sized from the header
    // row in fixed layout. First col = pinned label column.
    if (!table.querySelector(":scope > colgroup")) {
      var cg = document.createElement("colgroup");
      // D4: fixed layout distributes widths over colgroup entries.
      // Hidden detail columns get NO entry (or fixed layout still
      // sizes them and steals the first column's share); visible
      // columns get header-derived widths so AA/TB/Context stay
      // readable beside the pinned 140px first column.
      cols.forEach(function (c, ci) {
        if (c.detail && !isScrollGrid) return;
        var colEl = document.createElement("col");
        if (ci === 0) colEl.className = "grid-col-first";
        cg.appendChild(colEl);
      });
      var theadEl = table.querySelector(":scope > thead");
      if (theadEl) table.insertBefore(cg, theadEl);
    }
    (function sizeCols() {
      var colEls = table.querySelectorAll(":scope > colgroup col");
      // Activity is fixed-layout (see #grid-activity in app.css): every
      // column needs a real width or fixed layout shares equally and
      // clips. Shares sum to 100%; the template colgroup carries the
      // same widths so first paint aligns before this runs.
      var activityWidths = id === "grid-activity"
        ? ["5.6%", "4.6%", "8.9%", "4.4%", "4%", "5.8%", "4.5%", "5.4%", "5.4%", "4%", "7.1%", "3.3%", "11.6%", "7.1%", "6.3%", "12%"]
        : null;
      var vi = 0;
      cols.forEach(function (c, ci) {
        if (c.detail && !isScrollGrid) return;
        var colEl = colEls[vi++];
        if (!colEl) return;
        if (activityWidths && activityWidths[ci]) colEl.style.width = activityWidths[ci];
        // First column: no pinned width, auto-fit sizes it to content.
        if (ci === 0) {
          colEl.className = (c.label === "Time") ? "grid-col-first grid-col-time" : "grid-col-first";
          return;
        }
        // No pinned widths: CSS auto layout fits the longest cell.
      });
    })();
    var detailRow = document.createElement("tr");
    detailRow.className = "grid-detail-row";
    detailRow.hidden = true;
    var detailCell = document.createElement("td");
    detailCell.setAttribute("colspan", String(Math.max(1, cols.filter(function (c) { return !c.detail; }).length)));
    detailRow.appendChild(detailCell);
    tbody.appendChild(detailRow);

    // D1: the FULL row list, captured once from the server-ordered
    // DOM and kept for this table's life. render() filters/sorts this
    // list and re-inserts row elements; filtered-out rows stay in the
    // list (detached from the DOM), so clearing a search/filter brings
    // them back. Rebuilt ONLY on a known server swap: htmx:afterSwap
    // marks the affected tables (see the handler by wireGrids) and
    // rowsData() here recaptures from the server's fresh DOM. Client
    // renders never recapture, so a filtered DOM is never mistaken for
    // the full list. Guessing staleness from the DOM was wrong both
    // ways: a tbody-only swap to zero rows resurrected the old rows,
    // and an append-only swap kept the cache and deleted the new row.
    var cachedRows = null;
    var cachedTbody = null;
    var recapturePending = false;
    function rowsData() {
      var liveTbodyNow = table.querySelector(":scope > tbody") || tbody;
      if (cachedRows && cachedTbody === liveTbodyNow && !recapturePending) {
        return cachedRows;
      }
      recapturePending = false;
      tbody = liveTbodyNow;
      var list = [];
      var trs = tbody.querySelectorAll(":scope > tr");
      var n = 0;
      trs.forEach(function (tr) {
        if (tr === detailRow) return;
        // Server-rendered activity detail rows ride along with their
        // compact row; they are not sortable/filterable data rows.
        if (tr.classList && tr.classList.contains("act-detail")) return;
        var r = readRow(tr);
        r.el = tr;
        if (id === "grid-models" || id === "grid-activity") {
          tr.querySelectorAll(":scope > td").forEach(function (td, ti) {
            if (cols[ti] && !td.hasAttribute("data-label")) td.setAttribute("data-label", cols[ti].label);
          });
        }
        var nx = tr.nextElementSibling;
        while (nx && nx.classList && nx.classList.contains("grid-detail-row")) nx = nx.nextElementSibling;
        r.detailEl = (nx && nx.classList && nx.classList.contains("act-detail")) ? nx : null;
        r.order = n;
        tr.__gridRowId = "r" + n;
        list.push(r);
        n++;
      });
      assignRowKeys(list);
      cachedRows = list;
      cachedTbody = tbody;
      return list;
    }
    // htmx:afterSwap calls this for every wired table whose tbody the
    // swap replaced or changed, so the next render recaptures from the
    // server's DOM instead of trusting the stale cache. Nothing calls
    // it before a swap: a mark set by a request that never swapped
    // would recapture the filtered DOM as the whole list.
    table.__gridRecapture = function () { recapturePending = true; };

    function render() {
      // A tbody-only swap (I4) may have dropped the detail row and
      // re-exposed detail cells; restore both before re-rendering.
      // Re-read the live tbody: a whole-table htmx swap replaces
      // the table, but this closure's tbody may be stale if the
      // table element itself was replaced under us.
      restoreMovedDetails();
      var liveTbody = table.querySelector(":scope > tbody") || tbody;
      if (liveTbody !== tbody) {
        tbody = liveTbody;
        if (!tbody.contains(detailRow)) tbody.appendChild(detailRow);
      }
      if (!tbody.contains(detailRow)) tbody.appendChild(detailRow);
      hidePhoneExtraCols();
      hideDetailCols();
      var all = rowsData();
      var visible = applyGridState(all, cols, state);
      var frag = document.createDocumentFragment();
      visible.forEach(function (r) { frag.appendChild(r.el); if (r.detailEl) frag.appendChild(r.detailEl); });
      if (isScrollGrid || id === "grid-activity") {
        // Reset BEFORE detaching rows, clearing via the full row list so
        // an open row filtered out of `visible` also loses its state.
        all.forEach(function (r) {
          if (r.el && r.el.classList && r.el.classList.contains("act-row-open")) {
            r.el.classList.remove("act-row-open");
            r.el.setAttribute("aria-expanded", "false");
          }
        });
        liveTbody.__actOpenRow = null;
      }
      Array.prototype.slice.call(tbody.childNodes).forEach(function (n) { if (n !== detailRow) tbody.removeChild(n); });
      tbody.insertBefore(frag, detailRow);

      var empty = wrap && wrap.parentNode ? wrap.parentNode.querySelector(':scope > [data-grid-empty="' + id + '"]') : null;
      if (!empty) {
        empty = document.createElement("p");
        empty.className = "grid-empty";
        empty.setAttribute("data-grid-empty", id);
        empty.textContent = "No rows match.";
        empty.hidden = true;
        if (wrap && wrap.nextSibling) wrap.parentNode.insertBefore(empty, wrap.nextSibling);
        else if (wrap && wrap.parentNode) wrap.parentNode.appendChild(empty);
      }
      empty.hidden = visible.length !== 0;

      if (!isScrollGrid && state.openKey) {
        var open = null;
        visible.forEach(function (r) { if (r.key === state.openKey) open = r; });
        if (open) showDetail(open);
        else detailRow.hidden = true;
      } else {
        detailRow.hidden = true;
      }
      all.forEach(function (r) {
        if (!r.el || !r.el.querySelector) return;
        var btn = r.el.querySelector(".row-menu-btn");
        if (!btn) return;
        var shown = !detailRow.hidden && state.openKey === r.key && visible.indexOf(r) >= 0;
        btn.setAttribute("aria-expanded", shown ? "true" : "false");
      });
      renderActiveFilters(visible.length, all.length);
      var panel = wrap && wrap.parentNode ? wrap.parentNode.querySelector(':scope > [data-grid-toolbar][data-grid-for="' + id + '"] [data-grid-filters]') : null;
      var focusBeforeRebuild = gridFocusKeyOf(document.activeElement);
      // Activity renders the whole range (10k+ rows): rebuilding every
      // distinct-value dropdown on every render is O(rows x filter
      // cols). Build them lazily when Filters opens (listener below);
      // a restored-open panel still populates here.
      if (id !== "grid-activity" || !panel || !panel.hidden) {
        populateFilterOptions(table, panel, cols, all);
      }
      restoreGridFocus(wrap && wrap.parentNode, focusBeforeRebuild && focusBeforeRebuild.id === id ? focusBeforeRebuild : null);
      syncSortButtons(table, state);
    }

    // #7: chips + row count + Clear filters above the grid table. The
    // bar is a sibling right before .grid-wrap and is re-populated from
    // gridState on every render (safe across htmx swaps).
    function clearAllGridFilters() {
      clearGridFilters(state);
      var se = document.querySelector('[data-grid-search][data-grid-for="' + id + '"]');
      if (se) se.value = "";
      var pn = wrap && wrap.parentNode ? wrap.parentNode.querySelector(':scope > [data-grid-toolbar][data-grid-for="' + id + '"] [data-grid-filters]') : null;
      if (pn) {
        pn.querySelectorAll("select").forEach(function (s) { s.value = ""; });
        pn.querySelectorAll("input[type='checkbox'][data-grid-tag]").forEach(function (c) { c.checked = false; });
      }
      render();
      if (se && se.focus) { try { se.focus(); } catch (e) {} }
    }
    function renderActiveFilters(visibleCount, totalCount) {
      if (!wrap || !wrap.parentNode) return;
      var bar = wrap.parentNode.querySelector(':scope > [data-grid-active-filters="' + id + '"]');
      if (!bar) {
        bar = document.createElement("div");
        bar.className = "grid-active-filters";
        bar.setAttribute("data-grid-active-filters", id);
        bar.setAttribute("role", "status");
        bar.hidden = true;
        var clearBtn = document.createElement("button");
        clearBtn.type = "button";
        clearBtn.className = "btn-secondary grid-clear-filters";
        clearBtn.textContent = "Clear filters";
        clearBtn.addEventListener("click", clearAllGridFilters);
        bar.__gridClearBtn = clearBtn;
        wrap.parentNode.insertBefore(bar, wrap);
      }
      var chips = gridFilterChips(state.filters, cols);
      if (!chips.length) {
        bar.hidden = true;
        bar.textContent = "";
        return;
      }
      bar.textContent = "";
      chips.forEach(function (c) {
        var chip = document.createElement("span");
        chip.className = "grid-filter-chip";
        chip.textContent = c.text;
        bar.appendChild(chip);
      });
      var cnt = document.createElement("span");
      cnt.className = "grid-filter-count";
      cnt.textContent = "Showing " + visibleCount + " of " + totalCount + " rows";
      bar.appendChild(cnt);
      if (bar.__gridClearBtn) bar.appendChild(bar.__gridClearBtn);
      bar.hidden = false;
    }

    function columnVisibleInRow(r, i) {
      // Actual visibility at the current size, not a per-grid rule:
      // the column counts as visible only when its header is not
      // hidden and this row's cell renders with a real width and the
      // cell text is not clipped mid-word behind overflow:hidden.
      // The header row itself can be display:none in the phone card
      // layouts (models/activity); the row cell still carries it.
      var th = ths[i];
      if (!th || th.hidden) return false;
      var td = r.el.querySelectorAll(":scope > td")[i];
      if (!td || td.hidden || getComputedStyle(td).display === "none") return false;
      if (td.getBoundingClientRect().width < 2) return false;
      var txt = (td.textContent || "").trim();
      if (txt && td.scrollWidth > td.clientWidth + 1 && getComputedStyle(td).overflow === "hidden") return false;
      return true;
    }

    function showDetail(r) {
      restoreMovedDetails();
      var parts = [];
      var rich = [];
      // Every column not visible in the row at the current width
      // appears, labelled, here (blank values read "—").
      cols.forEach(function (col, i) {
        var tds = r.el.querySelectorAll(":scope > td");
        var nestedList = tds[i] ? Array.prototype.slice.call(tds[i].querySelectorAll("details")) : [];
        var include = !col.action && (col.detail || !columnVisibleInRow(r, i));
        // #6: interactive per-row disclosures (model Usage, Advertise)
        // live inside hidden detail columns: MOVE the live elements into
        // the expanded row (never clone) so their listeners/open state
        // survive; restoreMovedDetails puts them back on close.
        if (nestedList.length && include) {
          nestedList.forEach(function (node, j) {
            rich.push({ label: col.label, node: node, col: i, j: j, showLabel: j === 0 });
          });
        } else if (include) {
          var fullVal = tds[i] ? tds[i].getAttribute("data-detail-text") : null;
          parts.push({ label: col.label, value: fullVal || r.display[i] || "—" });
        }
      });
      detailCell.textContent = "";
      // One "Label: value" per line (sv-2026-12-28): a single joined
      // line reads fine at desktop widths but buries cost figures in
      // a long wrapped paragraph on phones. Stacked lines keep every
      // value readable at 402px.
      parts.forEach(function (p) {
        var line = document.createElement("div");
        line.className = "grid-detail-line";
        var lab = document.createElement("span");
        lab.className = "grid-detail-label";
        lab.textContent = p.label + ": ";
        line.appendChild(lab);
        line.appendChild(document.createTextNode(p.value));
        detailCell.appendChild(line);
      });
      rich.forEach(function (item) {
        var blk = document.createElement("div");
        blk.className = "grid-detail-block";
        if (item.showLabel) {
          var lbl = document.createElement("span");
          lbl.className = "grid-detail-label";
          lbl.textContent = item.label + ": ";
          blk.appendChild(lbl);
        }
        var node = item.node;
        var home = node.parentNode;
        var nk = r.key + "|c" + item.col + "|" + item.j;
        // Keep the user's nested-panel state across renders/swaps: the
        // remembered open state wins when present.
        if (nestedOpen[nk] != null) node.open = !!nestedOpen[nk];
        if (!node.__gridNestedWired) {
          node.__gridNestedWired = true;
          node.addEventListener("toggle", function () {
            if (node.__gridNestedKey) nestedOpen[node.__gridNestedKey] = node.open;
          });
        }
        node.__gridNestedKey = nk;
        if (home) {
          var marker = document.createComment("grid-detail-home");
          home.insertBefore(marker, node);
          movedDetails.push({ node: node, home: home, marker: marker });
        }
        node.hidden = false;
        blk.appendChild(node);
        detailCell.appendChild(blk);
      });
      detailRow.hidden = parts.length === 0 && rich.length === 0;
      detailRow.classList.toggle("is-open", parts.length > 0 || rich.length > 0);
      if (parts.length || rich.length) {
        var idx = Array.prototype.indexOf.call(tbody.children, r.el);
        if (idx >= 0 && tbody.children[idx + 1] !== detailRow) {
          tbody.insertBefore(detailRow, tbody.children[idx + 1] || null);
        }
      }
    }

    ths.forEach(function (th, i) {
      if (cols[i].action) return;
      var btn = document.createElement("button");
      btn.type = "button";
      btn.className = "grid-sort-btn";
      btn.textContent = cols[i].label;
      th.setAttribute("aria-sort", "none");
      btn.addEventListener("click", function () {
        if (state.sortCol === i) state.sortDir = state.sortDir < 0 ? 1 : -1;
        else { state.sortCol = i; state.sortDir = 1; }
        var sel = document.querySelector('[data-grid-sort][data-grid-for="' + id + '"]');
        if (sel) sel.value = String(i);
        render();
      });
      th.textContent = "";
      th.appendChild(btn);
    });

    tbody.addEventListener("click", function (ev) {
      if (isScrollGrid) return;
      var tr = ev.target.closest ? ev.target.closest("tr") : null;
      if (!tr || tr === detailRow) return;
      // Same identity+occurrence key rowsData() assigns (server order).
      var clicked = null;
      rowsData().forEach(function (rr) { if (rr.el === tr) clicked = rr; });
      if (!clicked) return;
      var key = clicked.key;
      if (state.openKey === key) state.openKey = null;
      else state.openKey = key;
      render();
    });

    var onChange = function () {
      var searchEl = document.querySelector('[data-grid-search][data-grid-for="' + id + '"]');
      state.filters.search = searchEl && searchEl.value ? searchEl.value : "";
      render();
    };

    // An htmx rebuild of this table can leave the previous toolbar
    // behind if the container kept it; reuse only THIS table's
    // toolbar (matched by table id), never a sibling grid's (C1).
    // A rebuilt toolbar gets fresh listeners bound to this table
    // (C2); there is never more than one toolbar per table id.
    var existing = null;
    if (wrap && wrap.parentNode) {
      var sib = wrap.previousElementSibling;
      while (sib) {
        if (sib.hasAttribute && sib.hasAttribute("data-grid-toolbar") &&
            sib.getAttribute("data-grid-for") === id) { existing = sib; break; }
        sib = sib.previousElementSibling;
      }
    }
    // Remember whether a reused toolbar's panel was open / typed
    // values, so state survives even if nobody toggled recently.
    // Remember the focused control (search OR any filter) and its
    // caret, so focus returns to the same kind of control after the
    // swap replaces it (C2). When the swap destroys the toolbar
    // outright (Savings: innerHTML on #savings-live) `existing` is
    // null; the key recorded on htmx:beforeSwap (gridPendingFocus)
    // is the fallback -- only when this table's id matches.
    var wasFocused = null;
    var wasCaret = null;
    var wasKey = gridFocusKeyOf(document.activeElement);
    if (wasKey && wasKey.id === id) {
      wasCaret = wasKey.caret;
    }
    if (existing) {
      var oldPanel = existing.querySelector("[data-grid-filters]");
      if (oldPanel) state.filtersOpen = !oldPanel.hidden;
      var oldSearch = existing.querySelector("[data-grid-search]");
      if (oldSearch && oldSearch.value) state.filters.search = oldSearch.value;
      if (document.activeElement && existing.contains(document.activeElement)) {
        wasFocused = document.activeElement;
        try { wasCaret = wasFocused.selectionStart; } catch (e) { wasCaret = null; }
      }
    }
    var toolbar = buildToolbar(table, wrap, cols, id, onChange);
    if (existing && existing.parentNode) existing.parentNode.replaceChild(toolbar, existing);
    else if (wrap && wrap.parentNode) wrap.parentNode.insertBefore(toolbar, wrap);
    else if (existing) existing = null;

    // Restore search text / sort select / filter values + panel
    // open state after an htmx rebuild, and put focus back if the
    // swap replaced the element that had it (C2).
    var searchEl2 = toolbar.querySelector("[data-grid-search]");
    if (searchEl2 && state.filters.search) searchEl2.value = state.filters.search;
    var sortSel2 = toolbar.querySelector("[data-grid-sort]");
    if (sortSel2 && typeof state.sortCol === "number" && state.sortCol >= 0) sortSel2.value = String(state.sortCol);
    var newPanel = toolbar.querySelector("[data-grid-filters]");
    if (newPanel) {
      newPanel.hidden = !state.filtersOpen;
      var fbtn = toolbar.querySelector(".grid-filters-btn");
      if (fbtn) fbtn.setAttribute("aria-expanded", state.filtersOpen ? "true" : "false");
      // Lazy Activity filter options (see render()): build on open.
      // Registered after buildToolbar's toggle, so panel.hidden is
      // already updated when this runs.
      if (id === "grid-activity" && fbtn) {
        fbtn.addEventListener("click", function () {
          var pn = toolbar.querySelector("[data-grid-filters]");
          if (pn && !pn.hidden) populateFilterOptions(table, pn, cols, rowsData());
        });
      }
      toolbar.querySelectorAll("[data-grid-filter]").forEach(function (inp) {
        var k = inp.getAttribute("data-grid-col") + ":" + inp.getAttribute("data-grid-filter");
        var typed = state.filters._typed && state.filters._typed[k];
        if (typed != null && "value" in inp) inp.value = typed;
        else {
          var kind = inp.getAttribute("data-grid-filter");
          if ((kind === "text" || kind === "select") && state.filters.select && state.filters.select[inp.getAttribute("data-grid-col")]) {
            inp.value = state.filters.select[inp.getAttribute("data-grid-col")];
          } else if (kind === "min" && state.filters.min && state.filters.min[inp.getAttribute("data-grid-col")]) {
            inp.value = state.filters.min[inp.getAttribute("data-grid-col")];
          } else if (kind === "max" && state.filters.max && state.filters.max[inp.getAttribute("data-grid-col")]) {
            inp.value = state.filters.max[inp.getAttribute("data-grid-col")];
          } else if (kind === "date" && state.filters.date && state.filters.date[inp.getAttribute("data-grid-col")]) {
            inp.value = state.filters.date[inp.getAttribute("data-grid-col")];
          }
        }
      });
    }
    // Remembered for a tbody-only htmx swap (I4): wireGrids calls
    // this on the already-wired table to re-apply the render.
    table.__gridRefresh = function () {
      if (isScrollGrid) {
        // Refresh path for scroll grids: keep every column visible
        // and detail row shut; sort/filter/search still re-render.
        var liveTb = table.querySelector(":scope > tbody") || tbody;
        liveTb.querySelectorAll(":scope > tr").forEach(function (tr) {
          if (tr === detailRow) { tr.hidden = true; return; }
          if (tr.classList && tr.classList.contains("grid-detail-row")) { tr.hidden = true; return; }
          tr.querySelectorAll(":scope > td").forEach(function (td) { td.hidden = false; });
        });
        ths.forEach(function (th) { th.hidden = false; });
        detailRow.hidden = true;
        state.openKey = null;
      }
      render();
    };
    // Restore focus to the matching control in the fresh toolbar:
    // the search box, or the filter input with the same col+kind.
    // Keyed (data-grid-for + kind/col) so it works even when the swap
    // destroyed the old toolbar and there is no element to compare.
    // Never fires when the user was focused elsewhere (no key then).
    var pendingKey = gridPendingFocus;
    // Only the owning grid consumes the record (a swapped section may
    // wire several grids; the others must leave it for their owner).
    if (pendingKey && pendingKey.id === id) gridPendingFocus = null;
    var focusTarget = null;
    if (wasFocused && wasFocused.hasAttribute) {
      if (wasFocused.hasAttribute("data-grid-search")) {
        focusTarget = searchEl2;
      } else if (wasFocused.hasAttribute("data-grid-filter") || wasFocused.hasAttribute("data-grid-tag")) {
        // Same key gridFocusKeyOf computes (holder col:kind:tag for a
        // tag checkbox, which carries no col/filter of its own), so a
        // ticked Providers/Modalities box keeps focus across a swap.
        var fkKey = gridFocusKeyOf(wasFocused);
        if (fkKey && fkKey.id === id) {
          toolbar.querySelectorAll("[data-grid-filter], [data-grid-tag]").forEach(function (inp) {
            var ikKey = gridFocusKeyOf(inp);
            if (ikKey && ikKey.kind === fkKey.kind) focusTarget = inp;
          });
        }
      }
    } else if (pendingKey && pendingKey.id === id) {
      if (pendingKey.kind === "search") {
        focusTarget = searchEl2;
      } else if (pendingKey.kind) {
        toolbar.querySelectorAll("[data-grid-filter], [data-grid-tag]").forEach(function (inp) {
          var ikKey = gridFocusKeyOf(inp);
          if (ikKey && ikKey.kind === pendingKey.kind) focusTarget = inp;
        });
      }
      if (typeof wasCaret !== "number") wasCaret = pendingKey.caret;
    }
    if (focusTarget) {
      try {
        focusTarget.focus();
        var caret = (typeof wasCaret === "number" && wasCaret >= 0) ? wasCaret : focusTarget.value.length;
        if (focusTarget.setSelectionRange) focusTarget.setSelectionRange(caret, caret);
      } catch (e) {}
    }

    render();
  }

  // Judge model row Test button (Decisions table): posts provider+model to
  // /gui/routers/judge-test and shows active + response time inline.
  function wireJudgeTest() {
    if (isNode) return;
    if (document.__drJudgeTestWired) return;
    document.__drJudgeTestWired = true;
    document.addEventListener("click", function (ev) {
      var btn = ev.target && ev.target.closest ? ev.target.closest("[data-judge-test]") : null;
      if (!btn) return;
      ev.preventDefault();
      var provider = btn.getAttribute("data-provider") || "";
      var model = btn.getAttribute("data-model") || "";
      var cell = btn.closest("td") || btn.parentNode;
      var out = cell ? cell.querySelector("[data-judge-test-result]") : null;
      var body = new URLSearchParams();
      body.set("_csrf", csrf);
      body.set("provider", provider);
      body.set("model", model);
      btn.disabled = true;
      if (out) { out.textContent = "Testing…"; out.className = "judge-test-result"; }
      fetch("/gui/routers/judge-test", {
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/x-www-form-urlencoded", "Accept": "application/json", "X-CSRF-Token": csrf },
        body: body.toString()
      }).then(function (resp) {
        return resp.json().then(function (data) { return { status: resp.status, data: data }; });
      }).then(function (r) {
        var d = (r && r.data) || {};
        if (out) {
          var answered = r.status < 400 && d.active === true;
          var parts = [answered ? "Active" : "Not active"];
          if (answered) {
            if (d.ms != null) parts.push(d.ms + " ms");
            if (d.tier) parts.push(String(d.tier));
            if (d.isActive) parts.push("current judge");
          } else {
            parts.push(d.error ? String(d.error) : "No response");
          }
          out.textContent = parts.join(" · ");
          out.className = "judge-test-result " + (answered ? "judge-test-ok" : "judge-test-fail");
        }
      }).catch(function () {
        if (out) { out.textContent = "Test failed"; out.className = "judge-test-result judge-test-fail"; }
      }).then(function () {
        btn.disabled = false;
      });
    });
  }

  // Phone name cap: insert <wbr> after / - : in first-column text so long
// ids wrap at separators, never mid-word (CSS caps the column at 58vw).
function addBreakHints(root) {
  if (!root || !root.querySelectorAll) return;
  // Scroll grids keep cells nowrap at every width, so a <wbr> hint never
  // shows there; skipping them avoids rewriting 3 cells per row on the
  // whole-range Activity page.
  var tables = [];
  if (root.tagName === "TABLE" && root.classList && root.classList.contains("grid")) tables.push(root);
  else root.querySelectorAll("table.grid").forEach(function (t) { tables.push(t); });
  tables.forEach(function (t) {
    if (t.closest && t.closest("[data-grid-scroll]")) return;
    t.querySelectorAll(":scope > tbody > tr > td:first-child, :scope > tbody > tr > td:nth-child(3), :scope > tbody > tr > td:nth-child(6)").forEach(function (td) {
      if (td.querySelector("wbr")) return;
      var nodes = Array.prototype.slice.call(td.childNodes);
      nodes.forEach(function (n) {
        if (n.nodeType !== 3 || !n.nodeValue) return;
        var parts = n.nodeValue.split(/([\/:\-])/g);
        if (parts.length < 2) return;
        var frag = document.createDocumentFragment();
        parts.forEach(function (p) {
          if (p) frag.appendChild(document.createTextNode(p));
          if (p === "/" || p === "-" || p === ":") frag.appendChild(document.createElement("wbr"));
        });
        td.replaceChild(frag, n);
      });
    });
  });
}

function wireGrids(scope) {
  if (!isNode) addBreakHints(scope && scope.nodeType === 1 ? scope : document);
    var root = scope && scope.nodeType === 1 ? scope : document;
    var tables = [];
    if (root.nodeType === 1 && root.tagName === "TABLE" && root.hasAttribute("data-grid")) tables.push(root);
    else if (root.querySelectorAll) {
      root.querySelectorAll("table[data-grid]").forEach(function (t) { tables.push(t); });
    }
    tables.forEach(wireGrid);
    // tbody-only swap (I4): re-apply detail hiding + render on EVERY
    // already-wired table in the scope (a swapped section may hold
    // several grids; refreshing only the first left the rest stale).
    // The scope may be the tbody, a row, or a container.
    if (root.nodeType === 1) {
      var refreshed = {};
      function refreshFor(tbodyEl) {
        var tbl = tbodyEl && tbodyEl.closest ? tbodyEl.closest("table[data-grid]") : null;
        if (tbl && tbl.getAttribute("data-grid-wired") === "1" && !refreshed[tbl.id]) {
          refreshed[tbl.id] = true;
          if (tbl.__gridRefresh) tbl.__gridRefresh();
        }
      }
      if (root.tagName === "TBODY") refreshFor(root);
      else if (root.querySelectorAll) {
        root.querySelectorAll("table[data-grid] > tbody").forEach(refreshFor);
      }
    }
  }

  /* Activity rows: clicking/Enter on a tr.act-row toggles its following
     tr.act-detail (server-rendered, hidden by default). Interactive
     content inside the row (cooling disclosure, links, controls) keeps
     its own clicks. Detail cells span the table (colspan set here, the
     grid's column count). */
  function actDetailForRow(row) {
    var node = row && row.nextElementSibling;
    while (node) {
      if (node.classList && node.classList.contains("act-detail")) return node;
      if (node.classList && node.classList.contains("act-row")) return null;
      node = node.nextElementSibling;
    }
    return null;
  }
  function toggleActDetail(row) {
    if (!row) return false;
    var tbody = row.closest ? row.closest("tbody") : null;
    var href = row.getAttribute ? row.getAttribute("data-group-href") : null;
    var isGroup = !!(href && href.indexOf("/gui/activity/group?") === 0);
    if (!isGroup || !tbody) {
      // Legacy/plain rows: toggle an adjacent server-rendered detail.
      var detail = actDetailForRow(row);
      if (!detail) return false;
      detail.hidden = !detail.hidden;
      var open = !detail.hidden;
      if (row.setAttribute) row.setAttribute("aria-expanded", open ? "true" : "false");
      if (row.classList) row.classList.toggle("act-row-open", open);
      if (tbody) tbody.__actOpenRow = open ? row : null;
      return open;
    }
    // One reusable detail row per tbody, created lazily on first open.
    var detailTr = tbody.__actDetailTr || null;
    var detailTd = tbody.__actDetailTd || null;
    if (!detailTr || !detailTd) {
      detailTr = tbody.querySelector(":scope > tr.act-detail");
      if (!detailTr) {
        var table = tbody.closest ? tbody.closest("table") : null;
        var ncols = table ? (table.querySelectorAll(":scope > thead > tr > th:not([hidden])").length || 16) : 16;
        detailTr = document.createElement("tr");
        detailTr.className = "act-detail";
        detailTr.hidden = true;
        detailTd = document.createElement("td");
        detailTd.className = "act-detail-cell";
        detailTd.setAttribute("colspan", String(ncols));
        detailTd.style.whiteSpace = "normal";
        detailTr.appendChild(detailTd);
      } else {
        detailTd = detailTr.querySelector(":scope > td") || detailTr.firstElementChild;
      }
      tbody.__actDetailTr = detailTr;
      tbody.__actDetailTd = detailTd;
    }
    function closeSharedRow(r, tr) {
      r.__actError = false;
      if (r.classList) r.classList.remove("act-row-open");
      if (r.setAttribute) r.setAttribute("aria-expanded", "false");
      if (tbody.__actOpenRow === r) tbody.__actOpenRow = null;
      if (tr) {
        tr.hidden = true;
        if (tr.parentNode) tr.parentNode.removeChild(tr);
      }
    }
    if (tbody.__actOpenRow === row && row.getAttribute && row.getAttribute("aria-expanded") === "true") {
      if (row.__actError) {
        // Error state: tapping again retries the fetch instead of closing.
        row.__actError = false;
      } else {
        closeSharedRow(row, detailTr);
        return false;
      }
    }
    var prev = tbody.__actOpenRow;
    if (prev && prev !== row) {
      prev.__actError = false;
      if (prev.classList) prev.classList.remove("act-row-open");
      if (prev.setAttribute) prev.setAttribute("aria-expanded", "false");
    }
    if (row.classList) row.classList.add("act-row-open");
    if (row.setAttribute) row.setAttribute("aria-expanded", "true");
    tbody.__actOpenRow = row;
    if (row.parentNode) row.parentNode.insertBefore(detailTr, row.nextSibling);
    detailTr.hidden = false;
    if (typeof row.__actDetailHtml === "string") {
      row.__actError = false;
      detailTd.innerHTML = row.__actDetailHtml;
      return true;
    }
    detailTd.textContent = "Loading requests\u2026";
    if (row.__actLoading) return true;
    row.__actLoading = true;
    var fetchFn = (typeof window !== "undefined" && window.fetch)
      ? function (u, o) { return window.fetch(u, o); } : null;
    Promise.resolve()
      .then(function () {
        if (!fetchFn) throw new Error("fetch unavailable");
        return fetchFn(href, { credentials: "same-origin", redirect: "manual", headers: { "Accept": "text/html" } });
      })
      .then(function (resp) {
        if (!resp || !resp.ok) throw new Error("group detail load failed");
        if (typeof resp.url === "string" && resp.url) {
          var path;
          try { path = new URL(resp.url, window.location.href).pathname; }
          catch (e) { throw new Error("group detail load failed"); }
          if (path !== "/gui/activity/group") throw new Error("group detail load failed");
        }
        return resp.text();
      })
      .then(function (html) {
        row.__actLoading = false;
        row.__actError = false;
        row.__actDetailHtml = html;
        if (row.getAttribute && row.getAttribute("aria-expanded") === "true"
          && row.nextElementSibling === detailTr) {
          detailTd.innerHTML = html;
        }
      })
      .catch(function () {
        // No cache on failure; keep the row open showing the error so
        // the next tap (see __actError check above) retries the fetch.
        row.__actLoading = false;
        row.__actError = true;
        if (row.getAttribute && row.getAttribute("aria-expanded") === "true"
          && row.nextElementSibling === detailTr) {
          detailTd.textContent = "Could not load details. Tap the row again to retry.";
        }
      });
    return true;
  }
  function wireActivityRows(scope) {
    var root = scope || (typeof document !== "undefined" ? document : null);
    if (!root || !root.querySelectorAll) return;
    // ONE delegated click+keydown pair per tbody (guarded by
    // data-act-wired on the tbody): attaching listeners to every
    // tr.act-row cost ~22k listeners on a whole-range Activity page.
    // Delegation also covers rows swapped in by htmx under the same
    // tbody; a fresh tbody from a swap gets its own pair.
    var tbodys = [];
    if (root.tagName === "TBODY") tbodys.push(root);
    else if (root.classList && (root.classList.contains("act-row") || root.classList.contains("act-detail"))
      && root.closest) {
      var own = root.closest("tbody");
      if (own) tbodys.push(own);
    } else {
      root.querySelectorAll("tbody").forEach(function (tb) { tbodys.push(tb); });
    }
    tbodys.forEach(function (tbody) {
      if (!tbody.querySelector(":scope > tr.act-row")) return;
      // Column count computed once per table (was once per detail cell).
      var table = tbody.closest ? tbody.closest("table") : null;
      var n = table ? table.querySelectorAll(":scope > thead > tr > th:not([hidden])").length : 0;
      if (n) {
        tbody.querySelectorAll(":scope > tr.act-detail > td").forEach(function (td) {
          if (td.getAttribute && td.getAttribute("colspan") !== String(n) && td.setAttribute) {
            td.setAttribute("colspan", String(n));
          }
          // Scroll grids force nowrap cells; detail prose must wrap instead.
          if (td.style && td.style.whiteSpace !== "normal") td.style.whiteSpace = "normal";
        });
      }
      if (tbody.getAttribute && tbody.getAttribute("data-act-wired") === "1") return;
      if (tbody.setAttribute) tbody.setAttribute("data-act-wired", "1");
      tbody.addEventListener("click", function (ev) {
        var t = ev.target;
        if (t && t.closest && t.closest("a, button, summary, details, input, select, textarea, label")) return;
        var row = t && t.closest ? t.closest("tr.act-row") : null;
        if (!row || (row.closest && row.closest("tbody") !== tbody)) return;
        if (row.hasAttribute && !row.hasAttribute("tabindex")) row.setAttribute("tabindex", "0");
        if (row.hasAttribute && !row.hasAttribute("aria-expanded")) row.setAttribute("aria-expanded", "false");
        toggleActDetail(row);
      });
      tbody.addEventListener("keydown", function (ev) {
        if (ev.key !== "Enter" && ev.key !== " " && ev.key !== "Spacebar") return;
        if (ev.repeat) return;
        var row = ev.target;
        if (!row || !row.classList || !row.classList.contains("act-row")) return;
        ev.preventDefault();
        toggleActDetail(row);
      });
    });
  }

  // Activity range bar: the visible From/To inputs are auto-filled with
  // the preset's effective ET dates, but an unchanged auto-filled date
  // must not freeze a relative preset on Apply — disable it on submit so
  // the GET omits it. Edited or explicitly overridden dates (auto is ""
  // for those) always submit.
  function activityDateIsAuto(value, auto) {
    return !!auto && value === auto;
  }
  function wireActivityRange(scope) {
    var root = scope || (typeof document !== "undefined" ? document : null);
    if (!root || !root.querySelectorAll) return;
    var forms = [];
    if (root.getAttribute && root.getAttribute("id") === "activity-range-form") forms.push(root);
    root.querySelectorAll("#activity-range-form").forEach(function (f) { forms.push(f); });
    forms.forEach(function (form) {
      if (form.getAttribute && form.getAttribute("data-range-wired") === "1") return;
      if (form.setAttribute) form.setAttribute("data-range-wired", "1");
      var rangeSel = form.querySelector("select[name='range']");
      var fromIn = form.querySelector("input[name='from']");
      var toIn = form.querySelector("input[name='to']");
      if (!rangeSel || !fromIn || !toIn) return;
      rangeSel.addEventListener("change", function () {
        var key = rangeSel.value || "24h";
        var from = form.getAttribute("data-from-" + key) || "";
        var to = form.getAttribute("data-to-" + key) || "";
        // A prior submit may have disabled these (e.g. BFCache restore);
        // changing the preset re-enables them for an explicit override.
        fromIn.disabled = false;
        toIn.disabled = false;
        fromIn.value = from;
        toIn.value = to;
        // The new preset's dates are auto-filled: unchanged Apply stays relative.
        if (form.setAttribute) {
          form.setAttribute("data-auto-from", from);
          form.setAttribute("data-auto-to", to);
        }
        // Apply the new preset immediately. requestSubmit (not submit())
        // so the submit handler below still disables unchanged auto dates.
        if (form.requestSubmit) form.requestSubmit();
        else if (form.submit) form.submit();
      });
      form.addEventListener("submit", function () {
        if (activityDateIsAuto(fromIn.value, form.getAttribute("data-auto-from"))) fromIn.disabled = true;
        if (activityDateIsAuto(toIn.value, form.getAttribute("data-auto-to"))) toIn.disabled = true;
      });
      // BFCache (persisted) / Back restore keeps the submit-disabled
      // state; re-enable both inputs on any pageshow so an explicit
      // override stays possible (a fresh load starts enabled anyway).
      if (typeof window !== "undefined" && window.addEventListener) {
        window.addEventListener("pageshow", function () {
          fromIn.disabled = false;
          toIn.disabled = false;
        });
      }
    });
  }

  function wireCatalogForm() {
    var form = document.getElementById("catalog-filter-form");
    if (!form) return;
    var q = form.querySelector("input[name='q']");
    var conn = form.querySelector("select[name='conn']");
    if (!q) return;
    var timer = null;
    q.addEventListener("input", function () {
      if (timer) window.clearTimeout(timer);
      timer = window.setTimeout(function () {
        var url = "/gui/models?tab=catalog&q=" + encodeURIComponent(q.value) + "&conn=" + encodeURIComponent(conn ? conn.value : "");
        window.location.assign(url);
      }, 450);
    });
  }

  // Diagnostic handle for browser probes (read-only state snapshot;
  // values are exactly what the page renders). Harmless if kept.
  if (!isNode && typeof window !== "undefined") {
    window.__drCore = {
      state: function () {
        return {
          base: JSON.parse(JSON.stringify(drBaselineFields)),
          dirty: JSON.parse(JSON.stringify(dirtyFieldValues)),
          initial: JSON.parse(JSON.stringify(initialFieldValues)),
        };
      },
    };
  }
  // Node tests (grid.test.cjs) import the pure core; the browser
  // IIFE above is inert under node (all DOM wiring is guarded).
  if (isNode) {
    module.exports = {
      applyTierSummaries: applyTierSummaries,
      wizardModelMatches: wizardModelMatches,
      wizardChosenText: wizardChosenText,
      applyProviderStatus: applyProviderStatus,
      acpConnect: acpConnect,
      acpRefreshStatus: acpRefreshStatus,
      wireAcpConnect: wireAcpConnect,
      wizardTickedFirst: wizardTickedFirst,
      openKeyStorageKey: openKeyStorageKey,
      openKeyShouldOpen: openKeyShouldOpen,
      keyModelMatches: keyModelMatches,
      keyModelsSummaryText: keyModelsSummaryText,
      parseNum: parseNum,
      parseTags: parseTags,
      compareValues: compareValues,
      rowPasses: rowPasses,
      applyGridState: applyGridState,
      assignRowKeys: assignRowKeys,
      filterRows: filterRows,
      thresholdsFor: thresholdsFor,
      formatNumThreshold: formatNumThreshold,
      dateWindow: dateWindow,
      etStartOfDay: etStartOfDay,
      distinctValues: distinctValues,
      tagMatchMode: tagMatchMode,
      tagsPass: tagsPass,
      missingForFilter: missingForFilter,
      mergeStaleValues: mergeStaleValues,
      refEchoClips: refEchoClips,
      tagOptionsFor: tagOptionsFor,
      etAddCalendarDays: etAddCalendarDays,
      gridFocusKeyOf: gridFocusKeyOf,
      phoneKeepIndices: phoneKeepIndices,
    autosaveFieldIncluded: autosaveFieldIncluded,
    tierLineInputName: tierLineInputName,
    snapshotDirtyFields: snapshotDirtyFields,
    restoreSnapshotFields: restoreSnapshotFields,
    clearSavedFieldMarks: clearSavedFieldMarks,
    planConflictReapply: planConflictReapply,
    drFormScopeId: drFormScopeId,
    judgeFallbackLabel: judgeFallbackLabel,
    judgeFallbackNormalize: judgeFallbackNormalize,
    judgeFallbackReasoning: judgeFallbackReasoning,
    judgeFallbackCanAdd: judgeFallbackCanAdd,
    judgeFallbackFromOption: judgeFallbackFromOption,
    judgeFallbackMove: judgeFallbackMove,
    judgeFallbackRemove: judgeFallbackRemove,
    audioChainAdd: audioChainAdd,
    audioChainMove: audioChainMove,
    audioChainRemove: audioChainRemove,
    audioChainGroupMove: audioChainGroupMove,
    audioChainGroupRemove: audioChainGroupRemove,
    audioChainGroupFlatten: audioChainGroupFlatten,
    audioChainValidCustom: audioChainValidCustom,
    wireAudioChains: wireAudioChains,
    wireEmbeddings: wireEmbeddings,
    drAdoptRevForSiblings: drAdoptRevForSiblings,
    wireJudgeFallbacks: wireJudgeFallbacks,
    judgeProviderForModel: judgeProviderForModel,
    judgeModelsForProvider: judgeModelsForProvider,
    autosaveErrorText: autosaveErrorText,
    wireJudgePickOnce: function (form, bind) {
      if (!form || form.getAttribute("data-judge-pick-wired") === "1") return false;
      form.setAttribute("data-judge-pick-wired", "1");
      return true;
    },
    drPendingChanges: drPendingChanges,
    drKeyInForm: drKeyInForm,
    groupBlockedReason: groupBlockedReason,
    unsavedLeaveWarning: unsavedLeaveWarning,
    settingsTabFromHash: settingsTabFromHash,
    openSettingsRowFromHash: openSettingsRowFromHash,
    wireSettingsTabs: wireSettingsTabs,
    drSameFieldValue: drSameFieldValue,
    drBaselineFields: drBaselineFields,
      restoreGridFocus: restoreGridFocus,
      wireMoveButtonsOnce: wireMoveButtonsOnce,
      tierKeyFromAttrs: tierKeyFromAttrs,
      tierKeyFromLineName: tierKeyFromLineName,
      tierOpValue: tierOpValue,
      cellCustomInputName: cellCustomInputName,
      customcellOpValue: customcellOpValue,
    rowKeyOf: rowKeyOf,
    rowOpenStorageKey: rowOpenStorageKey,
    rowShouldOpen: rowShouldOpen,
    rowOpenState: rowOpenState,
    wireRouterRows: wireRouterRows,
      customModelVisible: customModelVisible,
      modelSelectOptionsFor: modelSelectOptionsFor,
      modelOptionMatches: modelOptionMatches,
      filterModelOptions: filterModelOptions,
      modelOptionLabel: modelOptionLabel,
      modelSelectPick: modelSelectPick,
    modelEnterPick: modelEnterPick,
    toggleActDetail: toggleActDetail,
    wireActivityRows: wireActivityRows,
    activityDateIsAuto: activityDateIsAuto,
    wireActivityRange: wireActivityRange,
      modelComboPointerIsTap: modelComboPointerIsTap,
      zdrVisible: zdrVisible
    };
  }
})();
