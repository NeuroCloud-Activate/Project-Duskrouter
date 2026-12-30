import { expect, test } from "@playwright/test";
import { authHeaders, json, loadState, loginApi } from "./helpers";

/**
 * API-level coverage (plan Task 32 flows that exist today over
 * `/api/*`). These run against the release binary with a throwaway
 * data dir and prove the exact behaviors the GUI flows depend on:
 * bootstrap, wrong-password rate limiting, savings ranges, dry-run,
 * and the decisions SSE stream.
 *
 * GUI equivalents live in gui.spec.ts. The gui router is merged in
 * lib.rs build_router, so /gui/* serves (login-nav, tap-target and
 * rate-limit flows run green there too).
 */

const state = loadState();

test.beforeAll(async () => {
  test.skip(!state.binExists && !process.env.DUSKROUTER_BASE_URL, "duskrouter binary not built");
  test.skip(!state.healthzOk, "no DuskRouter answering /healthz (see global-setup log)");
});

test("bootstrap: setup status flips after one-time token bootstrap", async () => {
  const before = await json(state.baseURL, "/api/setup/status");
  expect(before.status).toBe(200);
  // global-setup already bootstrapped this instance.
  expect(before.body.needsSetup).toBe(false);
  expect(before.body.bootstrapped).toBe(true);
});

test("login: correct password sets session + csrf cookies", async () => {
  const { session, csrf, status } = await loginApi(state.baseURL, state.password, state.username);
  expect(status).toBe(200);
  expect(session).toBeTruthy();
  expect(csrf).toBeTruthy();
});

test("savings: range switch refetches /api/savings (today|7d|30d|all)", async () => {
  const { session, csrf } = await loginApi(state.baseURL, state.password, state.username);
  const headers = authHeaders(session, csrf);
  const seen: string[] = [];
  for (const range of ["today", "7d", "30d", "all"]) {
    const res = await json(state.baseURL, `/api/savings?range=${range}&basis=api`, { headers });
    seen.push(`${range}:${res.status}`);
    expect(res.status, `range=${range}`).toBe(200);
    const body = res.body as Record<string, unknown>;
    // Headline shape the GUI savings card renders (compute_savings,
    // snake_case on the wire: total_cost / baseline_cost / saved).
    expect(body).toHaveProperty("saved");
    expect(body).toHaveProperty("total_cost");
    expect(body).toHaveProperty("baseline_cost");
    expect(body).toHaveProperty("paired_requests");
  }
  expect(seen).toEqual(["today:200", "7d:200", "30d:200", "all:200"]);

  const bad = await json(state.baseURL, "/api/savings?range=bogus&basis=api", { headers });
  expect(bad.status).toBe(400);
});

test("dry-run: POST /api/dry-run returns a tier verdict", async () => {
  const { session, csrf } = await loginApi(state.baseURL, state.password, state.username);
  const res = await json(state.baseURL, "/api/dry-run", {
    method: "POST",
    headers: authHeaders(session, csrf),
    body: { routerKey: "Auto", text: "Fix a one-word typo in this sentence", liveJudge: false },
  });
  expect(res.status).toBe(200);
  const body = res.body as Record<string, unknown>;
  // Wire shape (api.rs dry_run): top-level `tier` is the ladder tier
  // when a router row matched; with no configured ladder it is null
  // and the verdict is only in `pick`/`targets`. Accept the honest
  // shapes, never an invented tier.
  const tier = body.tier;
  if (tier !== null && tier !== undefined) {
    // Internal keys stay upper-case; the top tier's display label is "Maximum".
    expect(["SIMPLE", "MEDIUM", "COMPLEX", "REASONING", "Maximum"]).toContain(tier);
  } else {
    expect(body).toHaveProperty("pick");
    expect(body).toHaveProperty("targets");
    expect(body.dryRun).toBe(true);
  }
});

test("SSE: GET /api/decisions/stream opens as text/event-stream without refresh", async () => {
  const { session, csrf } = await loginApi(state.baseURL, state.password, state.username);
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 4_000);
  try {
    const res = await fetch(`${state.baseURL}/api/decisions/stream`, {
      headers: { ...authHeaders(session, csrf), accept: "text/event-stream" },
      signal: controller.signal,
    });
    expect(res.headers.get("content-type") ?? "").toContain("text/event-stream");
    expect(res.status).toBe(200);
    // Read first bytes (may be just a heartbeat/comment) then cancel.
    const reader = res.body?.getReader();
    if (reader) {
      await reader.read().catch(() => undefined);
      await reader.cancel().catch(() => undefined);
    }
  } finally {
    clearTimeout(timer);
    controller.abort();
  }
});

test("openapi: GET /api/openapi.json is OpenAPI 3.1", async () => {
  const { session, csrf } = await loginApi(state.baseURL, state.password, state.username);
  const res = await json(state.baseURL, "/api/openapi.json", {
    headers: authHeaders(session, csrf),
  });
  expect(res.status).toBe(200);
  const body = res.body as Record<string, unknown>;
  expect(String(body.openapi ?? "")).toMatch(/^3\.1\./);
});

test("auth guard: /api/savings without a session is rejected", async () => {
  const res = await json(state.baseURL, "/api/savings?range=7d&basis=api");
  // 401 (no identity) — never a silent 200.
  expect([401, 403]).toContain(res.status);
});

// MUST run last in the file: five wrong attempts lock the per-client
// window for 60s (auth.rs rate limit, checked BEFORE verifying, so
// even the correct password gets 429 from that client). Running it
// last keeps the cascade out of every later correct login in the same
// run — savings/dry-run/openapi/GUI all stay logged in. The unique
// XFF client id additionally keeps this window off the default
// loopback bucket the other tests use.
test("login: wrong password -> 401, then 429 + Retry-After after 5 failures / 60s (last)", async () => {
  const client = `e2e-wrongpw-${Date.now()}`;
  // cf-ray marks the trusted Cloudflare edge shape the server trusts
  // for XFF bucketing (FIX-B2); bare loopback XFF alone is ignored.
  const headers = { "x-forwarded-for": client, "cf-ray": "e2e-test-ray" };
  let lastStatus = 0;
  let retryAfter: string | null = null;
  for (let i = 0; i < 6; i += 1) {
    const res = await json(state.baseURL, "/api/auth/login", {
      method: "POST",
      headers,
      body: { username: state.username, password: "definitely-wrong-password" },
    });
    lastStatus = res.status;
    retryAfter = res.headers.get("retry-after");
    if (res.status === 429) break;
    expect(res.status, `attempt ${i + 1} before lockout must be 401`).toBe(401);
  }
  expect(lastStatus, "6th wrong attempt must be rate-limited").toBe(429);
  expect(retryAfter, "429 must carry Retry-After").toBeTruthy();
  expect(Number(retryAfter)).toBeGreaterThan(0);

  // The correct password still works from a different client id
  // (loginApi uses the isolated LOGIN_HEADERS owner bucket).
  const ok = await loginApi(state.baseURL, state.password, state.username);
  expect(ok.status).toBe(200);
  expect(ok.session.length).toBeGreaterThan(0);
  expect(ok.csrf.length).toBeGreaterThan(0);
});
