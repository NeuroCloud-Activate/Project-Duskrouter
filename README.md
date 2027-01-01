# DuskRouter

**License:** PolyForm Noncommercial 1.0.0. **Domain:** `home.duskrouter.app` (tunnel deployments; see [`docs/exposure-tunnel.md`](docs/exposure-tunnel.md)).

DuskRouter is a small local **autorouter** that sits between OpenCode / OpenChamber and your model providers. One Rust container on port **4141**, one **warm dark GUI**, and a plain custom provider you select in OpenCode — no OpenCode plugin, no OpenChamber extension.

For every user turn, DuskRouter asks the LAN JEV judge which tier fits (SIMPLE / MEDIUM / COMPLEX / Maximum), picks the model through a copied routing brain, and fails over invisibly before the first byte if an upstream fails. Tool-loop steps never re-ask the judge. Every decision is recorded so the GUI Activity feed can answer "why this model?" and the Savings screen can show honest paired-baseline savings.

DuskRouter replaces the previous gateway entirely — no external gateway connection is used.

## Quick start

Prerequisites: Docker Desktop running. Claude Code and Google Antigravity run locally through the built-in ACP client (one-click Connect in the GUI) — no sidecar containers: keep the local `claude` CLI (>= 2.1.327, logged in) plus the `claude-agent-acp` adapter on PATH for Claude, and the `agy` CLI (signed in via `agy acp --login`) for Antigravity. See `docs/runbook.md`.

```powershell
# 1. Build and start DuskRouter (fresh clone: no other step needed):
docker compose up -d --build

# 2. Health check:
Invoke-WebRequest http://127.0.0.1:4141/healthz

# Optional local ACP harnesses: on the Providers page (or the wizard)
# click "Connect local Claude Code" / "Connect local Antigravity".
# Sign in locally first if the harness asks (`agy acp --login`, or
# your local `claude` login), then Connect.
```

**Linux / docker (same commands, no PowerShell):**

```bash
docker compose up -d --build
curl http://127.0.0.1:4141/healthz   # {"status":"ok"} -> healthy
docker logs duskrouter               # logs; stop with `docker compose down`
```

The compose publish is `0.0.0.0:4141:4141` by default so a phone on the same Wi-Fi reaches it; password login still applies. Tunnel-only deployments change it to `"127.0.0.1:4141:4141"` (see [`docs/exposure-tunnel.md`](docs/exposure-tunnel.md)). Open the GUI at <http://127.0.0.1:4141/gui> (or `http://<your-PC-LAN-IP>:4141/gui` from your phone on the same Wi-Fi). First run walks you through: choose your admin **username + password** → add providers → create virtual keys. Sign-in is username + password from then on. Lost the password? `docker exec duskrouter /duskrouter reset-login` re-arms setup (provider keys and per-client keys are kept; finishing setup again issues a new master key, shown once) — see [`docs/runbook.md`](docs/runbook.md).

To point OpenCode / OpenChamber at DuskRouter:

```powershell
# dry-run preview (writes nothing):
.\scripts\connect-opencode.ps1

# apply (backs up opencode.jsonc first, idempotent):
.\scripts\connect-opencode.ps1 -Apply
```

Pass your **virtual key** (`sk-dkr-…`, created in Settings → API keys) with `-ApiKey` or `$env:DUSKROUTER_API_KEY` — the master admin key also works for chat but stays admin-only by convention. From another LAN device, point OpenCode at `http://<PC-LAN-IP>:4141/v1` instead of loopback (see the runbook).

Then restart OpenChamber fully and pick **DuskRouter / Auto** in a new chat.

## Key commands

| Task | Command |
|---|---|
| Start / stop | `docker compose up -d --build` / `docker compose down` |
| Build only | `docker build -t duskrouter:smoke .` |
| Run tests | `cargo test --workspace` (235 core tests + server suite) |
| Benchmark | `powershell -NoProfile -ExecutionPolicy Bypass -File scripts\bench.ps1` — `-SkipBuild` reuses `target\release\duskrouter.exe` |
| Connect OpenCode | `.\scripts\connect-opencode.ps1` (preview) / `.\scripts\connect-opencode.ps1 -Apply` |
| Local ACP harnesses (optional) | Providers page → "Connect local Claude Code" / "Connect local Antigravity" (runs locally via ACP; no sidecar) |
| Health check | `GET /healthz` (JSON status), container `HEALTHCHECK` runs `duskrouter healthcheck` |
| View logs | `docker logs duskrouter` |

## What you point at it

- **REST (OpenAI-compatible):** `http://127.0.0.1:4141/v1` on this PC, `http://<PC-LAN-IP>:4141/v1` from another LAN device. `POST /v1/chat/completions`, `GET /v1/models`. Bearer auth with a virtual key (`sk-dkr-…`) or your master key (`sk-dkr-admin-…`); no key → `401`.
- **MCP:** Streamable HTTP at `/mcp` with the same Bearer key, or the `duskrouter mcp-stdio` subcommand when spawned locally by an MCP client (`duskrouter mcp-stdio`).
- **Admin API:** `/api/*` (providers, routers, keys, backup, savings, OpenAPI at `GET /api/openapi.json`). GUI login or master key required; virtual keys are permission-scoped.

## Audio routing

DuskRouter proxies two OpenAI-compatible audio endpoints (`apiKey` bearer, same keys as chat):

- `POST /v1/audio/transcriptions` — speech-to-text (multipart audio upload; `model` required)
- `POST /v1/audio/speech` — text-to-speech (`model` and `input` required; `voice` required only for ElevenLabs candidates; `response_format` mp3|opus|pcm|wav)

**Model resolution.** A `model` of the form `<connectionId>/<modelId>` pins that one provider. Any other model name uses the configured chain in `duskrouter.audio` (`transcription` / `speech`: ordered arrays of `"<connectionId>/<modelId>"` entries, tried in order until one succeeds). Speech has **no default chain** — voice names differ by provider, so configure `duskrouter.audio.speech` explicitly (or always send `<connection>/<model>`).

**Example transcription chain** (local dictation server → ElevenLabs → OpenRouter):

```json
{
  "duskrouter": {
    "connections": {
      "dictation-local":      { "type": "custom",                  "baseUrl": "http://192.168.1.10:8765/v1" },
      "elevenlabs":           { "type": "elevenlabs",              "baseUrl": "https://api.elevenlabs.io/v1" },
      "openrouter-transcribe": { "type": "openrouter",             "baseUrl": "https://openrouter.ai/api/v1" }
    },
    "audio": {
      "transcription": [
        "dictation-local/dictation-local-cohere",
        "elevenlabs/scribe_v3",
        "openrouter-transcribe/microsoft/mai-transcribe-2.5"
      ]
    }
  }
}
```

Notes:

- The `custom` connection above is keyless (local endpoint) — leave its API key blank.
- ElevenLabs is a first-class connection type: add it in the GUI (Connections → Add, type **ElevenLabs (audio)**) or via `POST /api/providers` with `"type": "elevenlabs"`. Its key is sent as `xi-api-key` (never Bearer) and stored in the same secrets store as other providers. Model discovery lists its TTS models plus `scribe_v3` (not listed upstream) in the provider catalog; all are audio-only and never appear in `/v1/models` or router pickers.
- For ElevenLabs speech, `voice` is the ElevenLabs voice ID; formats mp3|opus|pcm|wav.
- The callable transcription name (`duskrouter.audio.transcriptionName`, or the tail of the first `duskrouter.audio.transcription` entry) is advertised in `/v1/models` as an `api: "audio"` row with `audioKind: "transcription"` and audio-input/transcription-output capabilities (`supportsAudio: true`) — this is the chain's callable name only; per above, ElevenLabs *catalog* models still never appear in `/v1/models` or router pickers.

## Honest limitations (Approach A)

DuskRouter is a plain HTTP proxy — it cannot see everything the old plugin could. These are by design, stated plainly:

1. OpenCode's picker stays **DuskRouter / Auto** (or the router name) — it never shows the real served model. The GUI Activity feed and `x-duskrouter-model` / `x-duskrouter-tier` response headers show what actually served.
2. OpenCode's compaction ceiling uses the virtual model's declared `limit` — DuskRouter sets a conservative per-router limit and enforces real per-target limits itself.
3. Title / compaction / auxiliary requests are detected from body shape and forwarded to the current pin **without** a JEV call — never counted as user turns.
4. `claude-agent/…` models are **not** fronted (Anthropic OAuth through a third-party router is prohibited). Use local Claude Code / Antigravity through the built-in ACP client (one-click Connect in the GUI), or an Anthropic API key connection. Native `claude-agent` chats in OpenCode keep working untouched.
5. Two OpenCode Go accounts for limit-splitting is a Terms risk — grouping is off by default and manual-selection only. Grouping your own paid accounts is your call.
6. Phone access is plain HTTP on your LAN — no port-forwarding. For HTTPS later, Tailscale or a local reverse proxy is the documented upgrade path. External access via Cloudflare Tunnel is documented in the runbook (Access in front, DuskRouter Bearer kept inside). Set `DUSKROUTER_SECURE_COOKIES=true` (or configure `duskrouter.publicHost`) when serving over HTTPS so session cookies are `Secure` and HSTS is emitted; LAN HTTP keeps working with the flag off.
7. Shadow mode forwards the configured baseline model and logs hypothetical choices; it cannot observe what OpenCode would have picked on its own.

## Docs

- [`docs/runbook.md`](docs/runbook.md) — deploy, configure, operate, backup/restore, troubleshooting.
- [`docs/cutover-rehearsal.md`](docs/cutover-rehearsal.md) - historical cutover rehearsal (superseded).
- [`docs/superpowers/specs/2026-12-23-duskrouter-design.md`](docs/superpowers/specs/2026-12-23-duskrouter-design.md) — the design spec.
- [`docs/superpowers/specs/duskrouter-decisions.md`](docs/superpowers/specs/duskrouter-decisions.md) — architecture decisions (§§1–40); §14 (live OpenCode 2.6.6 capture) overrides earlier sections (§§1–13), later sections (§§15–40) still apply.
- [`docs/benchmark-report.md`](docs/benchmark-report.md) — measured latency/RSS numbers against the §14.2 budgets, honest misses included.
