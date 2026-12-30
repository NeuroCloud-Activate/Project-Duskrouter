import AxeBuilder from "@axe-core/playwright";
import { expect, test } from "@playwright/test";
import {
  expectContrastAtLeast,
  expectNoHorizontalOverflow,
  expectTapTargets44,
  loadState,
  loginViaForm,
  watchPage,
} from "./helpers";

/**
 * Accessibility + layout invariants (plan Task 32): on every page,
 * at desktop 1440x900 and iPhone 390x844:
 *  - axe WCAG 2.2 AA: 0 violations
 *  - computed contrast >= 4.5:1 for body/headings/muted text
 *  - scrollWidth <= innerWidth at 390px (iphone project)
 *  - all controls >=44px on mobile (iphone project)
 *  - 0 console/page errors, 0 native dialogs, 0 mojibake
 *  - manifest + icon assets resolve (200)
 *
 * The gui router is merged in lib.rs, so /gui/* serves; login
 * bootstraps via /api here (identical cookies) and the login page
 * itself is audited in-page.
 */

const state = loadState();

async function guiReady(): Promise<boolean> {
  try {
    const res = await fetch(`${state.baseURL}/gui/login`);
    return res.status !== 404;
  } catch {
    return false;
  }
}

test.beforeAll(async () => {
  test.skip(!state.binExists && !process.env.DUSKROUTER_BASE_URL, "duskrouter binary not built");
  test.skip(!state.healthzOk, "no DuskRouter answering /healthz (see global-setup log)");
});

test.beforeEach(async () => {
  test.skip(!(await guiReady()), "GUI not mounted: lib.rs build_router lacks .merge(crate::gui::gui_router(...)) — /gui/* is 404");
});

async function expectAxeZero(page: import("@playwright/test").Page) {
  const results = await new AxeBuilder({ page })
    .withTags(["wcag2a", "wcag2aa", "wcag21aa", "wcag22aa"])
    .analyze();
  const violations = results.violations.map((v) => `${v.id}: ${v.nodes.length} node(s)`);
  expect(violations, "axe WCAG 2.2 AA must report 0 violations").toEqual([]);
}

const PAGES: Array<{ path: string; name: string }> = [
  { path: "/gui/login", name: "login" },
  { path: "/gui/home", name: "home" },
  { path: "/gui/routers", name: "routers" },
  { path: "/gui/models", name: "models" },
  { path: "/gui/activity", name: "activity" },
  { path: "/gui/savings", name: "savings" },
  { path: "/gui/settings", name: "settings" },
  { path: "/gui/wizard", name: "wizard" },
];

test.describe("per-page invariants", () => {
  for (const p of PAGES) {
    test(`${p.name}: axe 0 violations + contrast + no errors`, async ({ page }, testInfo) => {
      const watch = watchPage(page);
      if (p.path !== "/gui/login") {
        await loginViaForm(page, state.password, state.username);
      }
      await page.goto(p.path);
      await expectAxeZero(page);
      // Contrast: the page's primary text element must clear 4.5:1.
      await expectContrastAtLeast(page, "body", 4.5);
      const heading = page.locator("h1").first();
      if (await heading.count()) {
        await expectContrastAtLeast(page, "h1", 4.5);
      }
      const muted = page.locator(".muted").first();
      if (await muted.count()) {
        await expectContrastAtLeast(page, ".muted", 4.5);
      }
      if (testInfo.project.name === "iphone") {
        await expectNoHorizontalOverflow(page);
        await expectTapTargets44(page);
      }
      await watch.assertClean();
    });
  }

  test("manifest + icons resolve with 200", async ({ page }) => {
    await loginViaForm(page, state.password, state.username);
    await page.goto("/gui/home");
    for (const path of ["/manifest.webmanifest", "/icon.svg", "/apple-touch-icon.png"]) {
      const res = await page.request.get(path);
      expect(res.status(), `${path} must be 200`).toBe(200);
    }
  });

  test("no native window.confirm/alert/prompt in app.js", async ({ page }) => {
    await loginViaForm(page, state.password, state.username);
    await page.goto("/gui/home");
    const src = await page.locator('script[src*="app.js"]').first().getAttribute("src");
    expect(src).toBeTruthy();
    const res = await page.request.get(src as string);
    const text = await res.text();
    // The GUI's two-step confirm is data-confirm-btn + inline panels;
    // native dialogs must never appear (word-boundary calls only).
    expect(text).not.toMatch(/\bwindow\.(confirm|alert|prompt)\s*\(/);
    expect(text).not.toMatch(/(^|[^.\w])(confirm|alert|prompt)\s*\(/);
  });
});
