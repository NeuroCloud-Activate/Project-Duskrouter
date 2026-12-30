import { existsSync } from "node:fs";
import { join } from "node:path";
import { defineConfig, devices } from "@playwright/test";

/** Release binary for this checkout, else the main-repo fallback. */
function serverBinary(): string {
  if (process.env.DUSKROUTER_BIN) return process.env.DUSKROUTER_BIN;
  const local = join(__dirname, "..", "..", "target", "release", "duskrouter.exe");
  if (existsSync(local)) return local;
  return "C:\\Users\\<user>\\Project-Duskrouter\\target\\release\\duskrouter.exe";
}

/**
 * DuskRouter Playwright + axe suite (plan Task 32).
 *
 * Two projects per plan: desktop 1440x900 and iPhone 390x844
 * (`isMobile: true, hasTouch: true`, iPhone UA via the
 * `devices["iPhone 14"]` preset, overridden to the plan's 390x844).
 *
 * The suite talks to a *running* DuskRouter instance. Two ways to
 * provide one:
 *
 *   1. `webServer` (default): launches the release binary with a
 *      throwaway `DUSKROUTER_DATA_DIR`, reuses an already-listening
 *      server on the same URL when one exists.
 *   2. External: set `DUSKROUTER_BASE_URL` to point at any instance
 *      (e.g. the Docker container on 4141) and the webServer block is
 *      skipped.
 *
 * Server lifecycle note: the globalSetup bootstrap is one-time (the
 * token is consumed on first use). If a previous run left a server on
 * 14141 with a different data dir, `reuseExistingServer: true` will
 * keep talking to it and bootstrap will be a no-op — kill any stale
 * `duskrouter.exe serve --listen 127.0.0.1:14141` before a cold run.
 *
 * Auth: the instance is bootstrapped on first run from the one-time
 * `<data>/setup-token` file (see `global-setup.ts`). Tests read the
 * token file path from `tests/e2e/.auth-state.json`.
 *
 * The gui router is merged in `lib.rs::build_router`, so `/gui/*`
 * serves and the GUI specs run; they still bootstrap + authenticate
 * over `/api/*` (identical cookies). The API-level coverage in
 * `api.spec.ts` (login rate-limit, bootstrap, savings ranges,
 * dry-run, SSE) runs against the same binary.
 */

const baseURL = process.env.DUSKROUTER_BASE_URL ?? "http://127.0.0.1:14141";

export default defineConfig({
  testDir: ".",
  testMatch: "**/*.spec.ts",
  timeout: 60_000,
  expect: { timeout: 10_000 },
  fullyParallel: false,
  workers: 1,
  retries: 0,
  reporter: [["list"]],
  globalSetup: "./global-setup.ts",
  use: {
    baseURL,
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
  },
  projects: [
    {
      name: "desktop",
      use: {
        viewport: { width: 1440, height: 900 },
      },
    },
    {
      name: "iphone",
      use: {
        ...devices["iPhone 14"],
        viewport: { width: 390, height: 844 },
        isMobile: true,
        hasTouch: true,
      },
    },
  ],
  // Only auto-launch when no external base URL was given. Prefer a
  // binary built from THIS checkout (`$DUSKROUTER_BIN`, else
  // `<repo>/target/release/duskrouter.exe` two levels up from
  // tests/e2e) so server fixes in the working copy are what the suite
  // exercises; fall back to the main-repo binary when this checkout
  // has none (e.g. spec-only copy). global-setup resolves the same
  // order — keep the two in sync.
  ...(process.env.DUSKROUTER_BASE_URL
    ? {}
    : {
        webServer: {
          command: `"${serverBinary()}" serve --listen 127.0.0.1:14141`,
          url: "http://127.0.0.1:14141/healthz",
          reuseExistingServer: true,
          timeout: 120_000,
          env: {
            DUSKROUTER_DATA_DIR:
              process.env.DUSKROUTER_DATA_DIR ??
              "C:\\Users\\<user>\\AppData\\Local\\Temp\\opencode\\duskrouter-e2e-data",
          },
        },
      }),
});
