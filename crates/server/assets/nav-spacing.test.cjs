"use strict";
/* Node tests for Task 13 nav spacing (iPad top-bar fix), pure CSS text:
   reads enhance.css/app.css next to this file, no DOM needed.
   Run: node crates/server/assets/nav-spacing.test.cjs */
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const enhance = fs.readFileSync(path.join(__dirname, "enhance.css"), "utf8");
const app = fs.readFileSync(path.join(__dirname, "app.css"), "utf8");

function idx(css, needle) {
  const i = css.indexOf(needle);
  assert.ok(i >= 0, "missing string: " + needle);
  return i;
}
function blockOf(css, needle) {
  const i = idx(css, needle);
  const open = css.indexOf("{", i);
  const close = css.indexOf("}", open);
  assert.ok(open >= 0 && close > open, "unclosed block after: " + needle);
  return { at: i, body: css.slice(open + 1, close) };
}

// (1) Top nav links never shrink: non-shrinking rule exists with flex: 0 0 auto
//     and appears after the old equal-width rule (specificity 0,3,0 over 0,2,0).
const OLD_EQUAL = ".tablist .sand-tab, .savings-ranges .sand-tab, .top-nav .nav-link, .bottom-nav .bn-item { flex: 1 1 0;";
const navLink = blockOf(enhance, ".top-bar .top-nav .nav-link {");
assert.ok(navLink.at > idx(enhance, OLD_EQUAL), "non-shrinking rule after equal-width rule");
for (const decl of [
  "flex: 0 0 auto;",
  "min-width: max-content;",
  "justify-content: center;",
  "padding: 0 var(--space-2);",
  "gap: var(--space-2);",
  "white-space: nowrap;",
]) {
  assert.ok(navLink.body.includes(decl), "nav-link rule has: " + decl);
}

// (2) Nav row keeps a nonzero gap: new gap wins, never overridden by gap: 0.
const navRow = blockOf(enhance, ".top-bar .top-nav {");
assert.ok(navRow.body.includes("gap: var(--space-1);"), "top-nav gap on space scale");
assert.ok(navRow.body.includes("min-width: 0;"), "top-nav can scroll inside bar");
assert.ok(navRow.body.includes("overflow-x: auto;"), "top-nav scrolls only as fallback");
assert.ok(navRow.body.includes("overscroll-behavior-x: contain;"), "top-nav overscroll contained");
assert.ok(navRow.body.includes("-webkit-overflow-scrolling: touch;"), "top-nav touch scrolling");
assert.equal(
  enhance.indexOf(".top-bar .top-nav { gap: 0", navRow.at),
  -1,
  "no later .top-bar .top-nav gap: 0 override",
);

// (3) Tagline hides earlier so it never crowds links on iPad landscape.
idx(enhance, "@media (max-width: 1280px) { .brand-sub { display: none; } }");

// (4) Header gap scale + aligned gutter: 0 side padding inside .app-shell,
//     phone gaps keep winning in 759/480 order after earlier rules.
const topBar = blockOf(enhance, ".top-bar { gap: var(--space-3); padding-left: 0; padding-right: 0; }");
assert.ok(topBar.at > idx(enhance, ".top-bar { gap: var(--space-1); padding-left: var(--space-1); width: 100%; box-sizing: border-box; }"), "gutter override after 480 rule");
assert.ok(topBar.body.includes("gap: var(--space-3);"), "top-bar desktop gap");
assert.ok(topBar.body.includes("padding-left: 0;"), "top-bar left padding 0 (app-shell gutter)");
assert.ok(topBar.body.includes("padding-right: 0;"), "top-bar right padding 0 (app-shell gutter)");
const bp759 = idx(enhance, "@media (max-width: 759px) { .top-bar { gap: var(--space-2); } }");
const bp480 = idx(enhance, "@media (max-width: 480px) { .top-bar { gap: var(--space-1); } }");
assert.ok(bp759 > topBar.at, "759 top-bar gap after base override");
assert.ok(bp480 > bp759, "480 top-bar gap after 759 override");

// (5) Consistent page/title/tab rhythm on the same space scale.
idx(enhance, ".content { padding-top: var(--space-4); }");
idx(enhance, ".content > .page-title, .content > h1 { margin-bottom: var(--space-3); }");
idx(enhance, ".tablist, .settings-tabs { gap: var(--space-2); margin-bottom: var(--space-4); }");

// (6) Existing asserted rules remain byte-intact (gui.rs string tests).
idx(enhance, ".nav-link { box-sizing: border-box; height: var(--nav-size); min-height: var(--nav-size); max-height: var(--nav-size); padding-top: 0; padding-bottom: 0; }");
idx(enhance, OLD_EQUAL + " min-width: 0; justify-content: center; white-space: nowrap; }");
idx(enhance, ".top-bar { gap: var(--space-1); padding-left: var(--space-1); width: 100%; box-sizing: border-box; }");
idx(enhance, ".brand svg { width: 120px; }");
idx(enhance, ".top-bar .btn-quiet { padding: 0 var(--space-1); }");
idx(enhance, ".nav-link svg { display: none; }");
idx(enhance, ".bn-item { box-sizing: border-box; height: var(--nav-size); min-height: var(--nav-size); max-height: var(--nav-size); padding-top: 2px; padding-bottom: 2px; }");
idx(enhance, ".app-shell.frame-390 .bottom-nav .bn-item { flex: 1 1 0; min-width: 0; overflow: visible; }");
idx(app, ".app-shell { max-width: 1200px; margin: 0 auto; padding: 0 var(--space-4); }");

console.log("nav-spacing.test.cjs: all assertions passed");
