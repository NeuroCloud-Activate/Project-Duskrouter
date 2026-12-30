import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, type Page } from "@playwright/test";

/**
 * Shared helpers for the DuskRouter e2e suite.
 *
 * Auth model (verified against crates/server/src/auth.rs + api.rs):
 *  - Bootstrap: one-time token at `<data>/setup-token` →
 *    `POST /api/auth/bootstrap {token, username, password}` sets the admin
 *    password and returns the master key once.
 *  - Login: `POST /api/auth/login {username, password}` → sets
 *    `duskrouter_session` + `duskrouter_csrf` cookies; the CSRF
 *    token is also readable from the cookie jar / `GET /api/keys`.
 *  - Rate limit: 5 failures per 60s per client id → 429 +
 *    `Retry-After`. XFF is trusted only behind the Cloudflare edge
 *    (`cf-ray` present) or at the configured publicHost; bare loopback
 *    falls back to the peer IP. Correct-password logins here use the
 *    isolated `LOGIN_HEADERS` bucket (see below).
 * Everything here reads `.auth-state.json` written by global-setup.
 */

export interface AuthState {
  baseURL: string;
  dataDir: string;
  binPath: string;
  binExists: boolean;
  username: string;
  password: string;
  masterKey: string | null;
  bootstrapped: boolean;
  needsSetup: boolean | null;
  healthzOk: boolean;
}

export function loadState(): AuthState {
  const p = join(__dirname, ".auth-state.json");
  if (!existsSync(p)) {
    // global-setup has not run yet (e.g. `playwright test --list`).
    // Return defaults so collection succeeds; specs skip cleanly.
    return {
      baseURL: process.env.DUSKROUTER_BASE_URL ?? "http://127.0.0.1:14141",
      dataDir: process.env.DUSKROUTER_DATA_DIR ?? "",
      binPath: "",
      binExists: false,
      username: process.env.DUSKROUTER_E2E_USERNAME ?? "admin",
      password: process.env.DUSKROUTER_E2E_PASSWORD ?? "duskrouter-e2e-admin-1",
      masterKey: null,
      bootstrapped: false,
      needsSetup: null,
      healthzOk: false,
    };
  }
  return JSON.parse(readFileSync(p, "utf8")) as AuthState;
}

/** Mojibake: replacement char, double-encoded UTF-8, stray escapes. */
export const MOJIBAKE = /�|Ã.|â€|Â.|ðŸ|\ufffd/;

/** Assert the page body text contains no mojibake. */
export async function expectNoMojibake(page: Page) {
  const text = await page.locator("body").innerText();
  expect(text, "page text must not contain mojibake").not.toMatch(MOJIBAKE);
}

/**
 * Attach the global invariants the plan requires on *every* page:
 * zero console/page errors, zero native dialogs (window.confirm /
 * alert / prompt are forbidden — the GUI uses two-step inline
 * confirms), and no mojibake in the rendered text.
 *
 * Returns a `getErrors()` accessor; call `expectNoErrors()` after
 * the flow, or use `assertClean()` which does both.
 */
export function watchPage(page: Page, opts?: { ignoreAuthStatus?: boolean }) {
  const errors: string[] = [];
  page.on("console", (msg) => {
    if (msg.type() !== "error") return;
    const text = msg.text();
    // Expected probes log resource errors in the browser console;
    // they are the behavior under test, not page breakage: auth
    // 401/429 (wrong-password tests) and the home mode-toggle 400
    // (seed config refuses enforce without tiers). Opt in per-test
    // via ignoreAuthStatus.
    if (opts?.ignoreAuthStatus && /status of (400|401|429) \(/.test(text)) return;
    errors.push(`console: ${text}`);
  });
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));
  page.on("dialog", (dialog) => {
    errors.push(
      `native dialog (${dialog.type()}) used — must be an inline two-step confirm`,
    );
    // Dismiss so the flow can continue and report the violation.
    void dialog.dismiss().catch(() => undefined);
  });
  return {
    errors,
    assertClean: async () => {
      expect(errors, "no console/page errors, no native dialogs").toEqual([]);
      await expectNoMojibake(page);
    },
  };
}

export async function json<T = Record<string, unknown>>(
  baseURL: string,
  path: string,
  init: { method?: string; body?: unknown; headers?: Record<string, string> } = {},
) {
  const res = await fetch(`${baseURL}${path}`, {
    method: init.method ?? "GET",
    headers: { "content-type": "application/json", ...(init.headers ?? {}) },
    body: init.body === undefined ? undefined : JSON.stringify(init.body),
  });
  const text = await res.text();
  let body: unknown = text;
  try {
    body = JSON.parse(text);
  } catch {
    /* keep raw text */
  }
  return { status: res.status, headers: res.headers, body: body as T };
}

/**
 * Log in over the REST API and return the session + CSRF tokens from
 * the Set-Cookie headers. Through the GUI this is POST /gui/login;
 * the cookie jar is identical either way (the gui router is merged
 * in lib.rs, so both paths serve).
 */
/**
 * Per-run login identity for correct-password traffic.
 *
 * Every correct login in the suite goes through the shared bare
 * loopback bucket ("127.0.0.1"). The server's B54 global cap throttles
 * any client with a failure in-window once 30 failures/60s accumulate
 * across clients, and a full per-client window (5/60s) returns 429 even
 * for the right password — so one probe that lands in the loopback
 * bucket (e.g. a stale binary whose XFF trust differs) cascades into
 * every later login. Give correct logins their own cf-ray/XFF bucket
 * (the trusted-edge shape `client_id_for_peer` accepts): probe buckets
 * and the owner bucket stay disjoint, and a successful login clears its
 * own window. Wrong-password probes keep their own unique ids.
 */
export const LOGIN_CLIENT = "e2e-login-owner";

export const LOGIN_HEADERS: Record<string, string> = {
  "x-forwarded-for": LOGIN_CLIENT,
  "cf-ray": "e2e-test-ray",
};

export async function loginApi(
  baseURL: string,
  password: string,
  username = "admin",
): Promise<{ session: string; csrf: string; status: number }> {
  const res = await fetch(`${baseURL}/api/auth/login`, {
    method: "POST",
    headers: { "content-type": "application/json", ...LOGIN_HEADERS },
    body: JSON.stringify({ username, password }),
  });
  const setCookies = res.headers.getSetCookie();
  let session = "";
  let csrf = "";
  for (const c of setCookies) {
    if (c.startsWith("duskrouter_session=")) {
      session = c.split(";")[0].split("=")[1] ?? "";
    }
    if (c.startsWith("duskrouter_csrf=")) {
      csrf = c.split(";")[0].split("=")[1] ?? "";
    }
  }
  return { session, csrf, status: res.status };
}

export function authHeaders(session: string, csrf: string) {
  return {
    cookie: `duskrouter_session=${session}; duskrouter_csrf=${csrf}`,
    "x-csrf-token": csrf,
  };
}

/**
 * Contrast ratio between two computed colors (WCAG 2.x relative
 * luminance). Accepts `rgb(r, g, b)` / `rgba(r, g, b, a)` strings as
 * returned by getComputedStyle; fully transparent background is
 * treated as black (the GUI is dark-only, so this is the page bg).
 */
export function contrastRatio(fg: string, bg: string): number {
  const parse = (c: string) => {
    const m = c.match(/rgba?\(([^)]+)\)/);
    if (!m) return [0, 0, 0, 0];
    const parts = m[1].split(",").map((s) => parseFloat(s.trim()));
    return [parts[0] ?? 0, parts[1] ?? 0, parts[2] ?? 0, parts[3] ?? 1];
  };
  const lum = ([r, g, b]: number[]) => {
    const f = (v: number) => {
      const s = v / 255;
      return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
    };
    return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
  };
  const [fr, fg2, fb, fa] = parse(fg);
  const [br, bg2, bb] = parse(bg);
  // Composite translucent foreground over the background.
  const r = fr * fa + br * (1 - fa);
  const g = fg2 * fa + bg2 * (1 - fa);
  const b = fb * fa + bb * (1 - fa);
  const l1 = lum([r, g, b]);
  const l2 = lum([br, bg2, bb]);
  const hi = Math.max(l1, l2);
  const lo = Math.min(l1, l2);
  return (hi + 0.05) / (lo + 0.05);
}

/** Computed contrast of the given selector's text vs its effective background (walks up to find a non-transparent bg, defaults to body). */
export async function expectContrastAtLeast(page: Page, selector: string, min = 4.5) {
  const ratio = await page.locator(selector).first().evaluate((el) => {
    const parse = (c: string) => {
      const m = c.match(/rgba?\(([^)]+)\)/);
      if (!m) return [0, 0, 0, 0];
      const p = m[1].split(",").map((s) => parseFloat(s.trim()));
      return [p[0] ?? 0, p[1] ?? 0, p[2] ?? 0, p[3] ?? 1];
    };
    const lum = ([r, g, b]: number[]) => {
      const f = (v: number) => {
        const s = v / 255;
        return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
      };
      return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
    };
    const fg = getComputedStyle(el).color;
    let node: HTMLElement | null = el as HTMLElement;
    let bg = "rgba(0, 0, 0, 0)";
    while (node) {
      const c = getComputedStyle(node).backgroundColor;
      const [, , , a] = parse(c);
      if (a > 0) {
        bg = c;
        break;
      }
      node = node.parentElement;
    }
    if (bg === "rgba(0, 0, 0, 0)") bg = getComputedStyle(document.body).backgroundColor;
    const [fr, fg2, fb, fa] = parse(fg);
    const [br, bg2, bb] = parse(bg);
    const r = fr * fa + br * (1 - fa);
    const g = fg2 * fa + bg2 * (1 - fa);
    const b = fb * fa + bb * (1 - fa);
    const l1 = lum([r, g, b]);
    const l2 = lum([br, bg2, bb]);
    return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
  });
  expect(ratio, `contrast of ${selector} must be >= ${min}:1`).toBeGreaterThanOrEqual(min);
  return ratio;
}

/** Plan invariant: at 390px, scrollWidth <= innerWidth. */
export async function expectNoHorizontalOverflow(page: Page) {
  const { scrollWidth, innerWidth } = await page.evaluate(() => ({
    scrollWidth: document.documentElement.scrollWidth,
    innerWidth: window.innerWidth,
  }));
  expect(
    scrollWidth,
    `no horizontal overflow at 390px (scrollWidth ${scrollWidth} <= innerWidth ${innerWidth})`,
  ).toBeLessThanOrEqual(innerWidth);
}

/**
 * Plan invariant: every visible interactive control is >=44px tall
 * (and wide) on the mobile project. Chips/links/buttons/inputs.
 */
/**
 * Log in through the GUI form so the page carries its own session
 * cookie. Identity rides the isolated LOGIN_HEADERS bucket via route
 * injection (same trick the wrong-password GUI probe uses) — keeps
 * correct logins off the shared loopback bucket the probes poison.
 * A 429 (bucket still hot) retries once per second up to the window
 * so a transient lockout heals inside the test timeout instead of
 * cascading into every later page.
 */
export async function loginViaForm(page: Page, password: string, username = "admin"): Promise<void> {
  await page.route("**/gui/login", async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    const headers = { ...route.request().headers(), ...LOGIN_HEADERS };
    await route.continue({ headers });
  });
  try {
    await page.goto("/gui/login");
    for (let attempt = 0; attempt < 70; attempt += 1) {
      await page.locator("#login-user").fill(username);
      await page.locator("#login-pass").fill(password);
      await page.locator("#login-form button[type='submit']").click();
      try {
        await expect(page).toHaveURL(/\/gui\/(home|wizard)/, { timeout: 3_000 });
        return;
      } catch {
        const err = page.locator(".field-error");
        let text = "";
        if (await err.count()) text = (await err.first().innerText().catch(() => "")) ?? "";
        if (!/too many|try again/i.test(text)) {
          throw new Error(`GUI login failed: ${text || page.url()}`);
        }
        await page.waitForTimeout(1_000);
      }
    }
    throw new Error("GUI login still rate-limited after 70s");
  } finally {
    await page.unrouteAll({ behavior: "wait" }).catch(() => undefined);
  }
}

export async function expectTapTargets44(page: Page) {
  const bad = await page.evaluate(() => {
    const sel =
      "a, button, input, select, textarea, label, summary, [role='tab'], [role='button']";
    const out: Array<{ tag: string; text: string; w: number; h: number }> = [];
    document.querySelectorAll(sel).forEach((el) => {
      const r = (el as HTMLElement).getBoundingClientRect();
      const style = getComputedStyle(el as HTMLElement);
      if (r.width === 0 || r.height === 0) return;
      if (style.visibility === "hidden" || style.display === "none") return;
      // Radios/checkboxes inside labels are sized by their label.
      const type = (el as HTMLInputElement).type;
      if (type === "radio" || type === "checkbox") return;
      if (r.height < 43.5 || r.width < 43.5) {
        out.push({
          tag: el.tagName.toLowerCase(),
          text: (el.textContent ?? "").trim().slice(0, 40),
          w: Math.round(r.width),
          h: Math.round(r.height),
        });
      }
    });
    return out;
  });
  expect(
    bad,
    `all controls >=44px on mobile (violations: ${JSON.stringify(bad.slice(0, 10))})`,
  ).toEqual([]);
}
