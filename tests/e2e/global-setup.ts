import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

/**
 * Global setup (plan Task 32 harness):
 *
 * 1. Resolve the DuskRouter binary (`target/release/duskrouter.exe`
 *    under the repo root, or `$DUSKROUTER_BIN`). If it is missing the
 *    API specs cannot run — we still write the state file so the
 *    specs fail with a clear message instead of hanging.
 * 2. Wait for `/healthz`, then bootstrap the throwaway instance:
 *    read the one-time token from `<data>/setup-token` and POST it to
 *    `/api/auth/bootstrap` with the suite admin username + password. The master
 *    key returned once is stored in `.auth-state.json` (never logged).
 * 3. Record `{ baseURL, dataDir, username, password, masterKey, bootstrapped }`
 *    in `.auth-state.json` for the specs to authenticate with.
 *
 * The data dir is never wiped here: a warm instance that is already
 * bootstrapped is reused (bootstrap is one-time; a second POST with
 * the same token fails by design). To reset, delete the data dir and
 * restart the server.
 */

const REPO = join(__dirname, "..", "..");
const FALLBACK_REPO = "C:\\Users\\<user>\\Project-Duskrouter";
const DATA_DIR =
  process.env.DUSKROUTER_DATA_DIR ??
  "C:\\Users\\<user>\\AppData\\Local\\Temp\\opencode\\duskrouter-e2e-data";
const BASE_URL = process.env.DUSKROUTER_BASE_URL ?? "http://127.0.0.1:14141";
const USERNAME = process.env.DUSKROUTER_E2E_USERNAME ?? "admin";
const PASSWORD = process.env.DUSKROUTER_E2E_PASSWORD ?? "duskrouter-e2e-admin-1";
const STATE_PATH = join(__dirname, ".auth-state.json");

async function json(url: string, init?: RequestInit) {
  const res = await fetch(url, init);
  const text = await res.text();
  try {
    return { status: res.status, body: JSON.parse(text) as Record<string, unknown> };
  } catch {
    return { status: res.status, body: { raw: text } as Record<string, unknown> };
  }
}

async function waitHealthz(deadlineMs: number) {
  const end = Date.now() + deadlineMs;
  while (Date.now() < end) {
    try {
      const res = await fetch(`${BASE_URL}/healthz`);
      if (res.ok) return true;
    } catch {
      /* not up yet */
    }
    await new Promise((r) => setTimeout(r, 500));
  }
  return false;
}

export default async function globalSetup() {
  // Same resolution order as playwright.config.ts `serverBinary()`:
  // explicit env, else this checkout's release binary, else main repo.
  const bin =
    process.env.DUSKROUTER_BIN ??
    (existsSync(join(REPO, "target", "release", "duskrouter.exe"))
      ? join(REPO, "target", "release", "duskrouter.exe")
      : join(FALLBACK_REPO, "target", "release", "duskrouter.exe"));
  const binExists = existsSync(bin);
  mkdirSync(DATA_DIR, { recursive: true });

  const state: Record<string, unknown> = {
    baseURL: BASE_URL,
    dataDir: DATA_DIR,
    binPath: bin,
    binExists,
    username: USERNAME,
    password: PASSWORD,
    masterKey: null,
    bootstrapped: false,
    needsSetup: null,
    healthzOk: false,
  };

  if (!binExists && !process.env.DUSKROUTER_BASE_URL) {
    writeFileSync(STATE_PATH, JSON.stringify(state, null, 2));
    // eslint-disable-next-line no-console
    console.log(
      `[e2e] duskrouter binary not found at ${bin} — build it first: cargo build --release --bin duskrouter. API specs will report the blocker.`,
    );
    return;
  }

  const up = await waitHealthz(60_000);
  state.healthzOk = up;
  if (!up) {
    writeFileSync(STATE_PATH, JSON.stringify(state, null, 2));
    // eslint-disable-next-line no-console
    console.log(
      `[e2e] no DuskRouter answering at ${BASE_URL}/healthz within 60s. Start the instance (webServer in playwright.config.ts does this) or set DUSKROUTER_BASE_URL.`,
    );
    return;
  }

  const status = await json(`${BASE_URL}/api/setup/status`);
  state.needsSetup = status.body.needsSetup ?? null;

  const tokenPath = join(DATA_DIR, "setup-token");
  if (status.body.needsSetup === true && existsSync(tokenPath)) {
    const token = readFileSync(tokenPath, "utf8").trim();
    const boot = await json(`${BASE_URL}/api/auth/bootstrap`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ token, username: USERNAME, password: PASSWORD }),
    });
    if (boot.status >= 200 && boot.status < 300) {
      state.bootstrapped = true;
      if (typeof boot.body.masterKey === "string") {
        state.masterKey = boot.body.masterKey;
      }
      // eslint-disable-next-line no-console
      console.log("[e2e] bootstrapped throwaway instance via /api/auth/bootstrap");
    } else {
      // eslint-disable-next-line no-console
      console.log(
        `[e2e] bootstrap POST returned ${boot.status} (token already used or instance warm) — reusing existing session via login.`,
      );
    }
  } else if (status.body.needsSetup === true) {
    // eslint-disable-next-line no-console
    console.log(
      `[e2e] instance needs setup but no token file at ${tokenPath} (external instance?) — specs will surface this.`,
    );
  } else {
    // eslint-disable-next-line no-console
    console.log("[e2e] instance already bootstrapped — reusing it");
  }

  writeFileSync(STATE_PATH, JSON.stringify(state, null, 2));
}
