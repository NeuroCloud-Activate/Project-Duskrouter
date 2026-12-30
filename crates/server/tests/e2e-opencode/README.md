# B29 — DuskRouter Task 28: isolated OpenCode 2.6.6 E2E harness

Six condition-polled scenarios (mock request log + `GET /api/session/{id}` not
busy; **never** fixed sleeps) proving DuskRouter between real OpenCode 2.6.6
(bundled Electron-as-node `serve.mjs`) and fake upstreams. Node stdlib only —
no npm install needed.

## Files

| File | Role |
|---|---|
| `drive.js` | orchestrator: spawns fakes → DuskRouter → OpenCode, runs scenarios |
| `fake-upstream.js` | OpenAI-compatible mock provider (request log + scripted SSE) |
| `fake-jev.js` | loopback judge counting JEV calls (JSON `{answers:{tier,struggle}}`) |
| `package.json` | zero-dep scripts (`test`, `test:offline`) |

## Run

```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"   # cargo first
# build the unit under test (repo root C:\Users\<user>\Project-Duskrouter)
cargo build -p duskrouter-server --bin duskrouter
node crates\server\tests\e2e-opencode\drive.js ommand
```

Offline half only (DuskRouter + fakes, direct HTTP, no OpenCode):

```powershell
node crates\server\tests\e2e-opencode\drive.js --offline
```

Env overrides: `DR_OPENCODE_EXE`, `DR_OPENCODE_SURFACE`, `DR_DUSKROUTER_BIN`,
`DR_KEEP_WORK=1` (keep temp dirs), `DR_WORK_ROOT` (parent dir).

## Scenarios

| # | Plan assertion | Offline proof (direct) | Full proof (OpenCode) |
|---|---|---|---|
| 1 | prompt → rewritten real model id (never `Auto`), stable `x-opencode-session`, `prompt_cache_key` **present at mock** (proves `compatibility` at provider root, §14.1), stream intact | S1 direct | S1-O |
| 2 | pre-byte failure → invisible failover | S2 direct | S2-O |
| 3 | tool-loop follow-up → 0 JEV calls (+ U4 session-id header) | S3 direct | S3-O |
| 4 | title-shaped body → 0 JEV calls | S4 direct | S4-O |
| 5 | real compaction (small `limit`) → `<conversation-checkpoint>` → exactly one re-pick | S5 direct (checkpoint body) | S5-O (`POST /compact` + next prompt) |
| 6 | forced overflow → `400 x-should-retry:false` once, no 84 s retry loop | S6 direct | S6-O |

Isolation: per-run temp dirs; `XDG_*` / `OPENCODE_CONFIG_DIR` / `OPENCODE_DB`;
`ELECTRON_RUN_AS_NODE=1`, `OPENCODE_PASSWORD`, `OPENCODE_DISABLE_AUTOUPDATE=1`,
`OPENCODE_DISABLE_MODELS_FETCH=1`; Basic `opencode:<pw>`. The local OpenCode
2.6.6 binary only — never an npm OpenCode (host `opencode` CLI absent here).

Provider block injected per §14.1: single top-level `providers.duskrouter`
with `compatibility.supportsPromptCacheKey: true` at the provider **root**
(not inside `settings`), `models.Auto` entry (≥256k context; S5-O uses the
compact API rather than a tiny-limit model copy).

## Known seams (reported, not edited — outside B29 ownership)

1. **Boot config load (B26/lib.rs):** `duskrouter serve` does not load
   `config.json` from `DUSKROUTER_DATA_DIR` at startup — proxy config starts
   empty (`{}`), so the harness bootstraps (admin bootstrap -> master key -> Chat
   key → provider key) and `PUT /api/config` before probing. Once lib.rs
   loads disk config at boot, the PUT becomes redundant-but-harmless.
2. **Live engine defaults to remote JEV:** with no `jevUrl` configured the
   default is `192.168.1.10:8013`; the harness always sets a loopback
   `jevUrl` + `jevEnabled:true` (LAN/loopback passes `validate_jev_url`).
3. **Production upstream wiring (B26/lib.rs):** `with_upstream_dyn` is only
   called from tests — the live binary never installs a
   `ReqwestUpstreamClient`, so every `/v1/chat/completions` 503s with
   `duskrouter_all_models_unavailable / no upstream client configured`
   (`proxy.rs:722` guard, before JEV/failover). Harness setup passes
   (healthz, bootstrap, keys, provider, config PUT); all scenario bodies
   then fail at that guard. Fixed by wiring the client in `with_live_engine`
   (lib.rs) — outside B29 ownership.
4. **OpenCode session-create model shape (2.6.6):** `{providerID,modelID}`
   alone → 400 `Missing key at ["model"]["id"]`; `{id}` alone → 400
   `Missing key at ["model"]["providerID"]`; all three → create OK but the
   run resolves `duskrouter/duskrouter/Auto` (provider.no-route). The probe
   shape that works: create with **no** model and let config `model:
   duskrouter/Auto` select it. Harness uses that; plan text
   `POST /api/session {model:{providerID,modelID}}` needs this correction.
5. **S6 overflow→400 x-should-retry:false once:** `context_fit.rs` +
   `proxy.rs` map context overflow to `400 duskrouter_context_too_large`;
   the harness asserts 400 + bounded sends + fast settle rather than
   inspecting the header on the OpenCode surface (OpenCode retries depend
   on its own policy; see DR7 §5).
