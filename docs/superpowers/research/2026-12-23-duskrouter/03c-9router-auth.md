# 9Router authentication slice (DuskRouter research)

Source: `decolua/9router` clone `e6214d7` (v0.6.5), read-only. Issues read via GitHub 2026-12-23; **all cited issues are OPEN**. 154 providers in `open-sse/providers/registry/`; paths clone-relative. Main finding: "broken logins" stem mostly from post-login credential handling and client/TLS fingerprint gates, not token exchange.

## 1. Login mechanism per provider

Sources: registry `category`/`auth.type`, `src/lib/oauth/providers/*.js` `flowType`. Six OAuth providers (`claude`, `codex`, `github`, `antigravity`, `gemini-cli`, `kiro`) carry `RISK_NOTICE` ("not officially licensed for proxy/router use").

| Mechanism | Providers | Evidence / caveats |
|---|---|---|
| PKCE auth-code, loopback | `claude`, `codex`, `chatgpt`, `antigravity`, `gitlab`, `google-ai-plan`, `xai` | Binds `127.0.0.1` only (`src/lib/oauth/utils/server.js:81`). Fixed ports: Codex 1455 (`:269`), ChatGPT (`:1367`), xAI (`:411`), Zed (`:776`), Xiaomi (`:947`), Google AI Plan (`:1161`) → Docker bridge mapping fails (`#5568`). Fallback: paste callback URL (`OAuthModal.js`). |
| Plain auth-code | `gemini-cli`, `iflow`, `cline`, `clinepass`, `trae`, `windsurf`, `zed`, `codebuddy` | `zed` RSA-encrypted token; `windsurf` Firebase JWT query param (`src/lib/oauth/constants/oauth.js:190,223`). |
| Device flow | `github`, `kiro` (Builder ID/IDC + social, `src/lib/oauth/kiroExternalIdp.js`), `kimi`, `glm`, `kilocode`, `grok-cli`, `codebuddy-cn/-intl`, `muse`, `nous`, `qoder(-cn)`, `minimax-code(-global)`, `opencode-console`, `opendesign` | Code entered at verification URL; no inbound port → Docker-friendliest. |
| Key/token paste, import | `cursor` (`import_token`), `codex` (`import-token`/`bulk-import` `auth.json`), `grok-cli` (`bulk-import`), `kiro` (`import`, `import-cli-proxy`), `gitlab` (PAT), `zed` (`import`); ~80 `apikey` providers | Cursor auto-import reads host `state.vscdb` (`src/app/api/oauth/cursor/auto-import/route.js:28`), absent unmounted in containers. `iflow` exchanges `BXAuth=` cookie for API key (`src/app/api/oauth/iflow/cookie/route.js`). |
| ECDH / desktop lease | `xiaomi-mimo`/`mimo-free` (X25519 → AES-GCM callback, `src/lib/oauth/providers/xiaomi-mimo.js:1`); `minimax-code` socket lease | Needs host desktop socket; absent in Linux containers. |
| Web cookie (7) | `chatgpt-web`/`perplexity-web` (session-token cookie), `deepseek-web` (`userToken`), `gemini-web` (`1PSID`), `grok-web` (`sso`+`cf_clearance`), `muse-web`, `uc-web` | `authHint` in `open-sse/providers/registry/*-web.js`. Headed Playwright login (`headless: false`, `open-sse/services/webLogin.js:174`) fails headless Docker. Expires; rotations unsaved (`#5828`). |

**TLS / impersonation gates (post-login):**
- **Claude:** `open-sse/services/claudeTlsClient.js` replays Claude Code's macOS ClientHello (`wreq-js`) + header order + spoofed system prompt/tools (`open-sse/executors/default.js:138`). Other shapes still get `400 "Third-party apps now draw from extra usage"` or `429` (`#5999`, `#6099`, `#5756`).
- **OpenCode free:** `open-sse/services/opencodeTlsClient.js` gates on JA4 cipher-list hash (Node OpenSSL → `429 FreeUsageLimitError`, Bun list passes). `#5012` `403 "Detect Abuse Traffic"` is IP reputation.
- **Grok web:** `open-sse/services/grokTlsClient.js` — Cloudflare rejects Node TLS; requires `wreq-js` Chrome fingerprint + cookie's UA.
- **Curves/versions:** `open-sse/utils/proxyFetch.js:290` sets `ecdhCurve` `X25519:P-256:P-384` default. `open-sse/config/kiroClient.js` hard-codes Kiro IDE `1.4.154` (`1.0.0` rejected, `#5613`).

## 2. Reported failures and root causes

(`testUtils.js` = `src/app/api/providers/[id]/test/testUtils.js`; root causes code-verified unless marked reported)

| Issue(s) | Symptom | Root cause |
|---|---|---|
| `#5568` | Codex Docker login `localhost:1455` `ERR_CONNECTION_REFUSED` despite `-p`. | Container `127.0.0.1` bind (`server.js:269`) unreachable via bridge forwarding. |
| `#5281` | 12/20 Kiro rows `Token expired and refresh failed`, still "Active". | TLS resets (`#5643`); Test only checks expiry (`testUtils.js:96,444`), generic refresh error (`:440`); background tick swallows failures, never clears `isActive` (`src/sse/services/backgroundTokenRefresh.js:116`). |
| `#5643`, `#5833` | Kiro `fetch failed` at `requestDeviceCode` and on refresh. | Reported TLS curve resets to AWS OIDC (`#5643` comments); curve default changed v0.5.128 (`proxyFetch.js:288`). |
| `#5778` | Revoked Nous RT retried every 5 min, stays selectable. | `checkAndRefreshToken` ignores `isUnrecoverableRefreshError` (`open-sse/services/tokenRefresh.js:54`), persists only new tokens (`src/sse/services/tokenRefresh.js:270`); tick swallows errors. Only usage route handles it (`src/app/api/usage/[connectionId]/route.js:59`). |
| `#6120` | API-key 401/403 → 3× refresh retries (+3 s delay). | `chatCore.js:470` (`open-sse/handlers/`) runs `refreshWithRetry(..., 3)` on non-`noAuth` 401/403 without checking `refreshToken`; base returns `null` (`open-sse/executors/base.js:88`), still sleeps 1 s+2 s (`open-sse/services/tokenRefresh.js:277`). |
| `#1663`, `#1444` | Codex `Token invalid or revoked` after days; healthy RT labelled revoked. | `#1663` (reported): inconsistent rotated-RT persistence; 8-day `maxRefreshAgeMs` now added. `#1444`: 401→revoked label conflation (`testUtils.js:461,483`); RT persistence now fixed (`:1076`). |
| `#4000` | Proactive refresh silently off. | `parseTimeMs` (`open-sse/services/oauthCredentialManager.js:10`) runs `new Date(str)` → epoch string `NaN`→`null` (same as missing expiry); null expiry skips refresh. |
| `#2734`, `#2546` | `xai`/`grok-cli` die at 6 h / 40 min until re-auth. | Reported on old 0.5.x (open); current 5-min tick + default 5 m lead for `xai`, fix unconfirmed. |
| `#2679`, `#5999` | Cursor passes Test → `ERROR_NOT_LOGGED_IN`; Claude passes Test → `400`. | `tokenExists: true` (`testUtils.js:118,424`) string check; `checkExpiry` (`:42,444`) makes zero network calls. |
| `#1022`, `#1318`, `#5521` | OAuth add JSON parse error; Qoder `Login expired` loop. | Blind `response.json()` on gzip/text errors. Qoder `refreshable: false` + 403 gets 2-min cooldown (`#5521`). |

Extra code-verified Test/save bugs (`testUtils.js`):
- Private `refreshOAuthToken` (`:306`) omits `kimi`/`kimi-coding` though both are `refreshable: true` (`:116`) → Test on expired Kimi tokens always fails while runtime works.
- Test's `isTokenExpired` (`:414`) uses lead windows (Claude 4 h) → false "Token expired" hours early.
- Saves never probe: OAuth/import routes hard-code `testStatus: "active"` (`src/app/api/oauth/[provider]/[action]/route.js:84`, `codex/import-token`, `kiro/import`), 0 test calls; API-key modal saves failed checks as `"unknown"` (`AddApiKeyModal.js:205`).

## 3. Storage, refresh and expiry

- **Plaintext SQLite:** tokens/RTs/cookies sit as plain JSON in `providerConnections.data` (`$DATA_DIR/db/data.sqlite`, `src/lib/db/repos/connectionsRepo.js:118`); AES-GCM in `thinkingRepo.js` only covers thinking blocks.
- **Pre-request refresh:** `checkAndRefreshToken` (`src/sse/services/tokenRefresh.js:229`) runs on API handlers, adopts newer DB RT (`:243`), refreshes within lead (default 5 m) or `maxRefreshAgeMs` (Codex 8 d). Leads: `claude` **4 h**, `iflow` **24 h** (tokens ≤24 h permanently "due"), `codex`/minimax 10 m, rest 5 m.
- **Background loop:** 5-min tick (`backgroundTokenRefresh.js:10`), active OAuth rows within `max(lead, 30 min)`, `force:true`, 1.5 s stagger (12 s sensitive).
- **In-process lock only:** Map lock (`provider:connectionId||…||"default"`) + 10 s cache (`open-sse/services/tokenRefresh/dedup.js`), no cross-container safety. `imageGeneration.js:143` passes `providerSpecificData` (not `existingProviderSpecificData`), overwriting metadata on refresh.

## 4. Licence and reuse verdict

`LICENSE` is **MIT** (decolua and contributors); `package.json` `license` blank. 9Router JS is MIT-reusable with notice (Rust port reuses protocol ideas only). Embedded OAuth client IDs/secrets belong to vendors (Google, Anthropic, OpenAI, AWS), not decolua, and carry ban risk.

Verdict: clean-room protocol notes only; default to official API keys and official device flows; no copied client secrets or Claude Code/Kiro TLS/header spoofing.

## 5. Hygiene rules so DuskRouter logins do not break

1. **Real test-on-save:** upstream authenticated probe (`/models`/account or 1-token call) before `connected`; on failure keep entry editable as `status: error` with HTTP code + message, never `active` on save. One shared refresh module for Test and runtime; persist rotated RT on refresh success even if probe fails after.
2. **Separate expiry from health:** store `expires_at_ms`, `last_verified_at`, `last_error`; never report healthy from timestamps/tokens alone; Test uses real expiry/forced refresh, not lead windows.
3. **Honest errors:** check status/`Content-Type` before JSON; non-JSON → status + 200 sanitized chars. Distinguish network/TLS, `invalid_grant` (re-login), `403` plan/ban, `429` quota, policy rejection (≠ bad token), and client-version errors. Never refresh API-key 401/403s.
4. **Atomic refresh-before-expiry:** integer `expires_at_ms` (accept sec/ms/ISO/numeric strings; infer from `expires_in` if absent). Lead = `min(max(60s, 10% lifetime), 10 min)`. Serialize per connection in SQLite `BEGIN IMMEDIATE`: re-read row, skip if RT already rotated, write access token, RT (or old), expiry, merged metadata atomically. On `invalid_grant`/`refresh_token_reused`: stop auto-refresh permanently, set `status: reauth_required`, exclude from routing, show re-login. Transient errors: backoff 1 m → 5 m → 15 m, serve unexpired token, record `lastError`. Live 401: max 1 refresh + 1 retry (OAuth+RT only), else original error.
5. **Docker-safe OAuth:** device flow first; else paste-callback-URL (server verifies session `state`, exchanges `code` with exact `redirect_uri` — no container listener). Copy imported CLI `auth.json` into DB, never write back. Badge cookie logins "not renewable".
6. **No silent retries/failovers:** max 1 auth retry/request; display status, error code, refresh attempted, disabled state. Never mark `active` from refresh alone; log every failover's reason.
7. **Secrets:** AES-256-GCM at rest (key in `0600` file or Docker secret), `0600` DB, redact tokens/cookies/`Authorization` in logs/errors, return only `has_refresh_token` to GUI.

## Uncertainty

Static review + issues only, nothing run live. Release fixes for `#1663`, `#2734`, `#2546` unconfirmed (open). `#5643` comments blame X25519-only offers while v0.5.128 changelog blames PQ-hybrid `X25519MLKEM768` — either way nonstandard curves caused AWS OIDC resets; use standard rustls curves. Zed (`#4275`) and Antigravity MITM (`#760`) not root-caused.
