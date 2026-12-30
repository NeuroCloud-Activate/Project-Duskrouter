# DR5 — Environment facts (2026-12-23)

DuskRouter: single-user Rust router in a Docker container on this Windows PC, fronted by
OpenChamber/OpenCode as a plain custom AI provider, with its own web GUI also reached from
iPhone/iPad. All facts below are read-only probes (no containers started/stopped, nothing
installed, no secret values printed). Times are US Eastern (America/New_York).

## Host and network (this PC)

- Windows 11 Pro 10.0.26300, micro-PC (`MotherBoard Series`, PCSystemType 1), 61.7 GB RAM, 32 logical CPUs.
- LAN address **192.168.1.20/22 via DHCP on interface `vEthernet (HA-LAN)`**; network profile = Private, IPv4 Internet connectivity.
- Peers on the same /22 (ARP + DNS): **192.168.1.10 = "UNRAID"** (MAC 74:56:3c:49:b6:d5), **192.168.2.12 = "Athena.local"** (MAC 74:56:3c:33:0b:08). Both ping true; TCP connect ~5–16 ms.
- Sleep states available: S3 Standby, Hibernate, Fast Startup (no S0 Modern Standby) — the PC can sleep/hibernate, so a local container is not a 24/7 service unless sleep is disabled/power-capped and "keep awake" style settings hold. OpenChamber already sets `desktopKeepAwakeEnabled: true` while it runs.
- Firewall: inbound Allow rules exist for OpenChamber.exe, cloudflared.exe, Docker Desktop Backend (existing rules; this run did not add any). Profile is Private, so LAN exposure is the intended posture; `OpenChamber Server.exe` has Block rules for the Public profile.

## Docker on this Windows PC

- **Docker Desktop 4.90.0 (build 238679), engine 29.7.2, API 1.55, context `desktop-linux`, WSL2 backend** (`WslEngineEnabled: true`, AutoStart true). Kernel 6.18.33.2-microsoft-standard-WSL2 (WSL 2.7.12.0, WSLg 1.0.73.2).
- Engine is up now: 32 CPUs, **MemTotal 32,438,435,840 B = 30.2 GiB cap** assigned by Docker Desktop (≈half the host RAM; no `.wslconfig`, so Docker Desktop settings own the cap — settings-store keys present: AutoStart, WslEngineEnabled, OpenUIOnStartupDisabled, SettingsVersion; no Cpus/MemoryMiB/DiskSizeMiB override keys were returned, i.e. defaults/dynamic).
- Buildx v0.36.1 (BuildKit v0.32.2, multi-arch: amd64 default, arm64/arm/ppc64le/s390x builders present) and Compose v5.5.1 — cross-building a linux image from this host is directly supported.
- Current containers (all exited, none running): `Ninfer-Local` (image id `d891b481`) exited 2 weeks ago; `momoe-tiel` (momoe:sm86) 6 weeks; `polystrata-tiel` (polystrata:sm86) 8 weeks. Do **not** plan on them; disk holds 43 images (80.17 GB, 49.75 GB reclaimable), 3 containers (1.7 MB), 39 volumes (11.86 GB, all reclaimable), build cache 43.84 GB. Docker data VHDX is 104.5 GB on disk.
- WSL distros: `Ubuntu` (Stopped, default) and `docker-desktop` (Running, v2).
- No `cloudflared`/tailscale Docker proxy env; no HTTP(S)_PROXY env names in User/Machine scope.

**Implication for DuskRouter:** a single `docker run`/`compose` container on this host is viable, but Docker Desktop + WSL2 is a desktop-grade runtime (VM boot time, host sleep, Windows updates/reboots, VHDX growth). Container memory budget inside Docker ≈ 30 GiB; the router itself should stay small (native binary, no JVM-style heap) and bind loopback for the OpenCode-facing provider port.

## Rust / Node toolchains

- Rustup present off-PATH (`~/.cargo/bin` exists with cargo/clippy/fmt/miri/rust-analyzer/rustdoc/rustup, but **`.cargo\bin` is not on PATH** in this shell nor in the persisted User PATH — resolved by full path).
- **cargo 1.100.1 (3acc79c0c 2026-11-05), rustc 1.100.1 (20ddd0171 2026-11-25), host `x86_64-pc-windows-msvc`, LLVM 23.1.5.** Single toolchain installed: `stable-x86_64-pc-windows-msvc (active, default)`.
- Installed targets: `x86_64-pc-windows-msvc`, `wasm32-unknown-unknown` only — no `x86_64-unknown-linux-gnu`/`musl` target yet, no `cross`, no `zig`. Cross-compiling a static Linux binary is possible via Docker (preferred here) or by adding the target + linker; the Docker path avoids host toolchain surgery.
- MSVC build tools present: **Visual Studio Build Tools 2026 18.9.12112.369** (`vswhere` found one instance), so native MSVC builds are available.
- Node: **v26.7.0**, npm **11.19.0** (`npm.cmd`; note `npm.ps1` is blocked by the Restricted execution policy — scripts must call `npm.cmd`), pnpm **11.22.0**, bun **1.4.0**. PowerShell execution policy = Restricted (relevant for any `.ps1` launcher; prefer `.cmd`/`.exe` or a signed/exempt script).

**Implication:** Rust host builds and `cargo test` work when cargo is invoked by full path; a Docker/Linux build is the cleanest artifact path and matches the "router in a container" brief. GUI assets can be built with node/bun and embedded into the Rust binary (no separate static server needed).

## OpenChamber and OpenCode (how the GUI is reached today)

- **OpenChamber 2.11.2** (Electron desktop app, `<LOCALAPPDATA>\Programs\@openchamberelectron\OpenChamber.exe`, ProductVersion 2.11.2.0), auto-launched at logon (`HKCU Run: dev.openchamber.desktop ... --background`).
- Desktop runtime serving HTTP: **`OpenChamber Server.exe` listening on `0.0.0.0:57123`** (loopback helper ports 127.0.0.1:59044/59045). Env proves it: `OPENCHAMBER_HOST=0.0.0.0`, `OPENCHAMBER_DESKTOP_LAN_ACCESS_ACTIVE=true`, `OPENCHAMBER_RUNTIME=desktop`. `GET http://192.168.1.20:57123/health` → 200 `{"status":"ok","openchamberVersion":"2.11.2","runtime":"desktop",...}` — i.e. the GUI is already LAN-reachable at the PC's LAN IP on port 57123, with a **UI password set** (`OPENCHAMBER_UI_PASSWORD` present; `desktopUiPassword` key in settings — values never read).
- Remote/tunnel access: **`tunnelMode: managed-remote`**, Cloudflare tunnel **service** `Cloudflared` (Running, Automatic) version **2026.10.7**, token-file based (`tunnel run --token-file ...\cloudflared\token`), metrics port 127.0.0.1:20241. Relay identity present; **APNS tokens registered for 30 sessions** (iPhone/iPad push is already wired through OpenChamber). Remote clients file shows **5 paired clients** (fields tokenHash/lastUsedAt/devicePlatform/deviceModel exist — values not read). **No Tailscale** (no exe, no service, no `C:\Program Files\Tailscale`).
- OpenChamber's own classifier is configured to a JEV model: `classifier-endpoint.json` → `http://192.168.1.10:4000/v1/systemone`, model `jev-decider` (key field present, hidden) — i.e. today the router's judge traffic flows through LiteLLM, not directly to a JEV box.
- **OpenCode is bundled inside OpenChamber** (no standalone `opencode` CLI on PATH; system prompt note: "OpenChamber's built-in OpenCode only runs the server"). Built-in server version = **`2.6.6`** (from `serve.mjs` version constant), launched as `OpenCode.exe ... serve --stdio --hostname 127.0.0.1 --port 55168`; also bound 127.0.0.1:4747 (another OpenChamber-managed instance). Its HTTP APIs require auth from a bare loopback call (401 on `/global/health` etc.), consistent with the managed `OPENCODE_PASSWORD`/`OPENCODE_SERVER_PASSWORD` env presence.
- OpenCode data dir `~/.local/share/opencode/` holds `auth.json`, `opencode.db` (SQLite), log dir, and `auth.json.openchamber.backup`.

**Implication for DuskRouter:** the "iPhone/iPad GUI" requirement is already solved by OpenChamber's own LAN bind + password + managed Cloudflare tunnel + APNS — DuskRouter does **not** need to re-solve remote access. It only needs (a) to be reached by OpenCode as a custom provider (loopback port, §ports) and (b) if it ships its own web GUI, to bind with a password on first run and inherit the existing tunnel/LAN pattern rather than inventing a new one. Caveat: OpenChamber binds `0.0.0.0`, so anything else on the PC should bind loopback by default.

## Custom providers in `~/.config/opencode/opencode.jsonc`

File: 523 lines, modified 2026-12-23 06:34:42 ET. Top-level keys: `$schema, disabled_providers, model, small_model, compaction, mcp, references, agents, providers, policies, plugins, experimental, websearch`. Read line-wise (no JSON parse of the file, no key/header values emitted).

- `disabled_providers: ["google", "inkling", "openrouter", "inferx"]` — note `inkling` is disabled despite being defined below.
- Defaults: `"model": "opencode-go/deepseek-v4.1-flash"`, `"small_model": "litellm-gateway/swift-qwen4-35b"`.
- Three custom OpenAI-compatible providers + one gateway alias + one canonical alias:

| Provider id | npm/package | baseURL | auth shape (names only) | timeout |
| --- | --- | --- | --- | --- |
| `litellm-gateway` | `aisdk:@ai-sdk/openai-compatible` | `http://192.168.1.10:4000/v1` | `settings.apiKey` | 300000 ms |
| `inkling` | (same package line 318) | `http://192.168.2.12:8090/v1` | none shown | 600000 ms |
| `Ninfer-Live` | `aisdk:@ai-sdk/openai-compatible` | `http://192.168.2.12:8090/v1` | `settings.apiKey` | 600000 ms |
| `autorouter` | `@opencode/ai/providers/openai-compatible` | `http://192.168.1.10:4000/v1` | (uses env/gateway) | 300000 ms |
| `opencode-go-a2` | (canonical alias) | — | `canonical: "opencode-go"`, `env: ["OPENCODE_GO_A2_API_KEY"]` (name only) | — |

- Models defined (ids as keys; `modelID` where present is the wire name):
  - `litellm-gateway` (8): `swift-qwen4-35b` (modelID `swift-qwen4-35b`), `opencode-go/deepseek-v4.1-flash`, `Agentic-Lead`, `Private-Lead`, `claude-opus-5-6`, `claude-sonnet-5-6`, `claude-haiku-5-5`, `claude-fable-5-1`, `claude-fable-5-2` (modelID = key for these).
  - `inkling` (2): `inkling-2-mini`, `inkling-2-mini-small` (both modelID `inkling-2-mini-gsq-iq2s`).
  - `Ninfer-Live` (1): `swift-qwen4-35b` (modelID `qwen4-35b-a3b-ud-iq3-xxs`).
  - `autorouter` (1): `Auto` (modelID `Agentic-Lead`).
  - `opencode-go-a2` (32 empty `{}` model entries: beam-contributor, claude-haiku-5-5, deepseek-v4-pro, deepseek-v4.1-flash, deepseek-v4.1-flash-fast, gemini-4-argon, glm-5.3, glm-5.3-fast, glm-5.3-flash, glm-5.4, gpt-5.6-luna, gpt-6-luna, grok-4.7, hy4, hy4-flash, iceman-contributor-free, kimi-k3, kimi-k3.1-pro, kimi-k3.1-pro-fast, kimi-k3.2-flash, longcat-2.5, mimo-v2.6-flash, mimo-v2.6-pro, minimax-m3, minimax-m3.1-flash, minimax-m4, muse-ember-1.1, qwen3.7-plus, qwen3.8-flash, qwen3.8-max, qwen4-max, step-5, subq-savant-1.4-free).
- Metadata fields DuskRouter must be able to emit to match what OpenCode reads: per-model `modelID`, `name`; `capabilities.{tools, input[], output[], reasoning.supported}`; `limit.{context, output}`; `body` extras (e.g. `reasoning_effort`, `temperature`); `variants[]` as `{id, body:{reasoning_effort}}` (ids seen: none/low/medium/high/xhigh/max/minimal). Representative limits: swift-qwen4-35b 294912/32768, deepseek-v4.1-flash 400000/393216, claude-* 384000/128000, inkling 184320/16384.
- `timeout` fields are 300000 ms (litellm-gateway, autorouter) and 600000 ms (inkling, Ninfer-Live) — a slow local model is expected, so DuskRouter's provider client must not impose a short default timeout.

**Implication:** a DuskRouter custom provider needs only the standard OpenAI-compatible surface (`/v1/chat/completions` + `/v1/models` per the `aisdk:@ai-sdk/openai-compatible` package, or `/responses` per the `@opencode/ai/...` package) plus the metadata fields above in the provider config DuskRouter generates. No header injection is used by the current custom providers (no `headers` blocks were emitted by the line parser for litellm-gateway/inkling/Ninfer-Live/autorouter).

## Providers/accounts actually used (auth store — names and types only)

`~/.local/share/opencode/auth.json` (modified 2026-12-23 09:23:10 ET) — provider → type:

| Provider | Auth type |
| --- | --- |
| `openai` | oauth |
| `openrouter` | api |
| `llama-unraid` | api |
| `opencode-go` | api |
| `opencode-go-a2` | api |

User-scope env var **names** present (values never read): `CLAUDE_CODE_OAUTH_TOKEN`, `LITELLM_API_KEY`, `LITELLM_MEM_API_KEY`, `OPENROUTER_TTS_API_KEY`, `OPENCODE_GO_A2_API_KEY`.

Actual recent traffic (read-only count of `session_message` assistant rows in `opencode.db`, last 7 days, 44,201 messages):

| Provider (last use) | Messages | Models seen |
| --- | --- | --- |
| `opencode-go` (2026-12-23 09:43 ET) | 35,616 | muse-ember-1.1 (23,825), hy4-flash (11,662), deepseek-v4.1-flash (129) |
| `litellm-gateway` (2026-12-23 09:46 ET) | 5,561 | Agentic-Lead (5,534), swift-qwen4-35b (27) |
| `opencode` Zen free (2026-12-22 21:00 ET) | 1,643 | deepseek-v4.1-flash-free (882), muse-ember-1.1-free (704), subq-savant-1.4-free (57) |
| `claude-agent` (2026-12-23 09:41 ET) | 1,378 | sonnet (1,345), opus (27), haiku (6) — the spawned-Claude-Code harness |
| `autorouter` (2026-12-21 23:26 ET) | 3 | Auto (3) |

OpenChamber usage read (live, read-only) confirms configured accounts: Claude (Pro, 5h 35% used), DeepSeek (credits $3.05, no key shown), OpenRouter ($0.0106 spent this month), OpenCode Go (5h 0.45%, weekly 36%, monthly 17.7%), OpenCode Zen (monthly 18,941 requests), and `ext-opencode-go-a2` "OpenCode Go — A2". Not configured: a long list (cline-pass, codex, cursor, …). This matches the auth store: **the live set is Go (x2 accounts), Zen free, LiteLLM→Agentic-Lead, Claude (via harness/OAuth, not a raw API key), plus dormant OpenRouter/OpenAI-oauth/llama-unraid entries.** Note `openrouter` is in `disabled_providers` yet an account exists and shows spend.

**Implication:** DuskRouter v1 only needs to front Go, Zen, and the local LiteLLM/Unraid endpoints well; everything else is dormant config. Do not build UI for 20 providers — mirror the 4–5 that carry traffic.

## JEV judge endpoints (live probes, 2026-12-23 ~09:45–09:50 ET)

Request shape (from the shim source `deploy/jev-systemone/shim/server.py` + its tests): `POST /v1/systemone` with
`{"model": <ignored>, "state": <string|object|array>, "questions": {"<name>": {"type": "choice|noul|score", "instructions": "<text>", "criteria": <...>}}}`.
Response: `{"answers": {"<name>": {...}}, "usage": {"input_tokens": N, "output_tokens": 0}, "model": "<backend>", "latency_ms": int}` plus header `x-typesafe-request-id`. `choice` criteria = object `{label: description}` (or list), returns `{type:"choice", choice, probabilities, confidence}`; `noul` returns `{type:"noul", noul: P(true)}`; `score` criteria = ordered list of 2–10 levels, returns `{type:"score", score, confidence, legend, probabilities}`. Errors are `{"error":{"type":<kind>,"message":<str>}}` (400 invalid_request, 422 unsupported/invalid, 503 busy/backend_error). `GET /health` → `{"status":"ok|degraded","model":...,"upstream":"ok|down"}`; `GET /v1/models` → OpenAI-style list. One backend, serialized behind a lock (LOCK_TIMEOUT 10 s → 503 `busy`), socket timeout 30 s, max body 4 MiB, one request per connection.

Test body sent 5× to each (harmless): state "User asks: what is 2+2?", 3 questions (choice tier, noul code, score effort 3 levels).

| Endpoint | Up? | /health | /v1/models | Median client latency (5 calls) | Server `latency_ms` (5) | First response shape |
| --- | --- | --- | --- | --- | --- | --- |
| `http://192.168.1.10:8013/v1/systemone` (Unraid) | **Yes** | 200 `{"status":"ok","model":"torchcast-decision-4b-v1.3","upstream":"ok"}` | `torchcast-decision-4b-v1.3` owned_by `jev-systemone` | **206.2 ms** (194–235) | 204, 180, 210, 204, 177 | 200 with all three answer types; `usage.input_tokens=216`, `model="torchcast-decision-4b-v1.3"` |
| `http://192.168.2.12:8081/v1/systemone` (model glide) | **No — port closed/filtered** | TCP connect times out (3 s and 10 s tries); ping OK; HTTP never connects | — | n/a (all 5 calls timed out at ~21 s) | — | — |

- 192.168.2.12 port scan (2 s timeouts): **open: 22, 8090, 11434**; closed/filtered: 80, 443, 8000, 8080, 8081, 8082, 8091, 8100, 9000, 5000, 7000, 1234, 3389. So "Athena" is alive but nothing is listening on 8081 today — the glide endpoint is down/not started (or firewalled), it is not a wrong-path problem. OpenChamber's configured classifier does not use it (it uses LiteLLM, above).
- The 8013 endpoint is a Python stdlib shim (`BaseHTTP/0.6 Python/3.12.3`) in front of a llama.cpp backend; `/health` probes the upstream each call. Median judge latency ≈ **0.2 s** for a 3-question tiny request — cheap enough to call on every routing decision, but note the global lock: concurrent judges serialize.

**Implication:** DuskRouter should default its JEV wiring to `192.168.1.10:8013` (torchcast) with LiteLLM `jev-decider` as the documented fallback, and treat `192.168.2.12:8081` glide as currently-unavailable (needs the service started on Athena before it can be configured). Judge calls must tolerate 503 `busy` (single-flight backend) with a short retry/backoff, and must not block the chat path.

## LiteLLM (`http://192.168.1.10:4000`)

- Reachable: TCP open (~16 ms), ping OK. `GET /health/liveliness` → 200 `"I'm alive!"`; `GET /health` → 401 `{"error":{"message":"Authentication Error, No api key passed in."...}}`; `GET /v1/models` → 401 (no key sent — correct behaviour, keys not printed).
- Version from unauthenticated `/openapi.json`: **`info.version = 1.116.0.dev1`** ("LiteLLM API", 832 paths). No `x-litellm-version` header returned on the probed routes.
- This is the user-configured gateway for `litellm-gateway` and `autorouter` providers and for OpenChamber's `jev-decider` classifier — it stays as-is per the brief.

## Candidate free ports on this PC

Checked by TCP connect on 127.0.0.1 (and re-checked on 0.0.0.0 + :: for the shortlist) — all read-only.

| Port | State | Note |
| --- | --- | --- |
| 4141 | **free** (v4+v6) | DuskRouter candidate |
| 4242 | **free** (v4+v6) | DuskRouter candidate |
| 8787 | **free** (v4+v6) | DuskRouter candidate |
| 8000, 8080, 8081, 9000, 10000, 12345, 3000, 5000, 9090 | free | spares |
| 4000 | IN USE on 127.0.0.1 | `svchost` (Windows service host) — do not use |
| 57123 | IN USE on 0.0.0.0 | OpenChamber Server |
| 4747, 55168 | IN USE on 127.0.0.1 | OpenCode instances |
| 12434 | IN USE on 127.0.0.1 | com.docker.backend (Docker API) |
| 20241 | IN USE on 127.0.0.1 | cloudflared metrics |

Full loopback listener list (for collision avoidance): 135, 139(SMBN), 445(SMB), 2179(vmms), 4000(svchost), 4747(OpenCode), 5040, 5357, 7680, 8267(Tdarr), 12375(ssh), 12434(docker), 20241(cloudflared), 27036(steam), 28385/28390, 35783(Epic), 42050(OneDrive), 47984–48010(sunshine), 49350/49351(esrv), 49664–49684(rpc svchost range), 54619/54620, 55168(OpenCode), 57123(OpenChamber, 0.0.0.0), 59044/59045(OpenChamber). No listener was found on 4141/4242/8787.

**Recommendation:** DuskRouter provider port `127.0.0.1:4141` (loopback only), GUI port `127.0.0.1:4242` behind OpenChamber's tunnel/LAN pattern if a standalone GUI is needed; 8787 as spare. Bind loopback by default — never `0.0.0.0` without an explicit "LAN access" toggle + password, matching how OpenChamber gates its 57123 bind.

## Validation / evidence log

Read-only commands run (no installs, no service/container state changes; `docker version/info/ps/system df/buildx ls` only observe):
docker version/info/stats/ps -a/buildx/context, wsl -l -v/status, rustc/cargo/rustup (full path), node/npm.cmd/pnpm/bun --version, processes/services/firewall rules, Test-Connection, TCP connect probes, ARP, port scans, GET /health /v1/models /openapi.json (LiteLLM, no key), POST /v1/systemone ×5 per JEV endpoint, OpenChamber health via 192.168.1.20:57123, OpenCode DB read-only SQLite counts (mode=ro), line-wise config extraction for `opencode.jsonc` (secret lines excluded), auth.json name/type extraction, `tools.openchamber_usage` read.

Known limits: `.11` Unraid was **not** SSH'd into (no ssh config on this PC; known_hosts has 6 entries) — Unraid host facts are from DNS/ARP/ping/HTTP probes only. The glide endpoint on .12 could not be distinguished as "service stopped" vs "firewalled" (both present as timeout); either way it is not usable today. Docker Desktop resource settings beyond the few exposed keys were not enumerated (no GUI/settings dump attempted).
