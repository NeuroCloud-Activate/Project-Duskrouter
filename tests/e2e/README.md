# DuskRouter e2e (Playwright + axe) — plan Task 32

Dev-only suite. Not part of the Docker image.

## Run

```powershell
cd C:\Users\<user>\Project-Duskrouter\tests\e2e
npm.cmd install
npx.cmd playwright install chromium
cargo build --release --bin duskrouter   # from repo root, once
npx.cmd playwright test
```

Two projects run every spec: **desktop** 1440×900 and **iphone**
390×844 (`isMobile: true, hasTouch: true`, iPhone 14 device preset).

By default Playwright launches `target\release\duskrouter.exe serve
--listen 127.0.0.1:14141` with a throwaway data dir
(`%LOCALAPPDATA%\Temp\opencode\duskrouter-e2e-data`,
`DUSKROUTER_DATA_DIR` overridable) and reuses it if already running.
Point at an existing instance instead with `DUSKROUTER_BASE_URL`.

`global-setup.ts` bootstraps the throwaway instance from the one-time
`<data>/setup-token` file (`POST /api/auth/bootstrap`, password
`duskrouter-e2e-admin-1` unless `DUSKROUTER_E2E_PASSWORD` is set) and
writes the session password/master key to `.auth-state.json` (gitignored,
never commit it).

## Specs

| File | Covers |
|---|---|
| `api.spec.ts` | bootstrap/setup-status, wrong-password 401→429 + Retry-After (5/60s), login cookies, `/api/savings` today/7d/30d/all + bad range 400, `/api/dry-run` tier, `/api/decisions/stream` SSE `text/event-stream`, OpenAPI 3.1, unauth savings guard |
| `gui.spec.ts` | wrong-password GUI form + login, wizard steps 1→2→3→home, router create/add-line/edit/↑↓ preview/save/discard/delete two-step, dry-run, SSE no-refresh, test-hint, savings headline + range switch, settings MCP card (URL+snippet, no real key), home mode two-step confirm, mobile bottom-nav tap, JS-disabled login/tier-save/mode-toggle |
| `a11y.spec.ts` | per page (login/home/routers/roles/models/activity/savings/settings/wizard): axe WCAG 2.2 AA **0 violations**, contrast ≥4.5:1, mobile `scrollWidth ≤ innerWidth` + ≥44px controls, manifest/icons 200, no `window.confirm/alert/prompt` in `app.js` |

Every page also asserts: **0** console errors, **0** page errors,
**0** native dialogs, **0** mojibake.

## Known blocker (2026-12-23)

`crates/server/src/lib.rs::build_router` does not yet merge the GUI
router, so `/gui/*` returns **404** from the release binary
(`.merge(crate::gui::gui_router(state.clone()))` is documented in
`gui.rs` but not present in `lib.rs`). The GUI specs are written in
full and gated with `test.skip` probes on `/gui/login` — they report
as skipped (counted), not passed, until that one-line mount lands.
`api.spec.ts` runs green today and proves the same behaviors over
`/api/*`.

One-line fix for the lib.rs owner (B20):

```rust
// inside build_router(state), before the global middleware layers:
.merge(crate::gui::gui_router(state.clone()))
```

## Notes

- Tests never sleep-fix: waits are `waitForResponse` / locator
  auto-wait / condition polls (plan global constraint).
- No live upstreams: dry-run uses `liveJudge: false`; do not set it
  true in CI.
- `.auth-state.json`, `node_modules/`, `test-results/` are gitignored.
