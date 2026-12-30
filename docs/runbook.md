# DuskRouter runbook

Deploy, configure, and operate DuskRouter. Decisions referenced throughout: [`docs/superpowers/specs/duskrouter-decisions.md`](superpowers/specs/duskrouter-decisions.md) (D = decision section). All displayed times are US Eastern (America/New_York, EST/EDT labelled).

## What it is

One Rust container (`duskrouter`) on port **4141** serving:

| Surface | URL | Auth |
|---|---|---|
| OpenAI-compatible proxy | `/v1/chat/completions`, `/v1/models` | Bearer master or virtual key (`401` without) |
| GUI | `/gui`, `/gui/home`, `/gui/routers`, `/gui/models`, `/gui/activity`, `/gui/settings` | GUI password login (bootstrap token first run) or master key |
| Admin REST | `/api/*` (providers, catalog, routers, keys, savings, OpenAPI) | GUI session + CSRF, or master key |
| MCP | `/mcp` (Streamable HTTP) and `duskrouter mcp-stdio` | `/mcp`: same Bearer key. stdio: implicit (local spawn only) |

The JEV judge on `192.168.1.10:8013` is **never reconfigured** by DuskRouter (DÂ§1, DÂ§5). DuskRouter serves providers directly.

## Prerequisites

- **Docker Desktop** (Windows, WSL2 backend) running â€” `docker --version` works.
- **Rust toolchain** (dev only): `cargo` on PATH. On this workstation, prepend `$env:USERPROFILE\.cargo\bin` to PATH in every shell call:
  ```powershell
  $env:PATH = "$env:USERPROFILE\.cargo\bin;" + $env:PATH
  ```
- **Node** only for the bench harness (`scripts/bench.ps1` runs a Node mock; it downloads nothing).
- Optional, for local ACP harnesses: host **`claude` CLI logged in** (Claude Code >= 2.1.327) plus the `claude-agent-acp` adapter on PATH, or host **`agy`** signed in (`agy acp --login`) for Antigravity — see below. Not needed for API-key providers.

## Local ACP harnesses (Claude Code / Antigravity, no sidecars)

Claude Code and Google Antigravity are **not** sidecar containers anymore. DuskRouter's built-in ACP client spawns each harness as a local child process over stdio (ACP v1):

- **Claude Code:** official adapter `claude-agent-acp` (or `npx @agentclientprotocol/claude-agent-acp@0.120.1`) with `CLAUDE_CODE_EXECUTABLE` pointing at the locally installed `claude` CLI (>= 2.1.327).
- **Antigravity:** `agy acp --disable-telemetry`; auth comes from your local `agy` credentials (run `agy acp --login` once if asked).

Setup is one click: on the **Providers** page (or in the wizard) click **Connect local Claude Code** / **Connect local Antigravity**. The GUI checks `GET /api/acp/harnesses` for detection status and posts to `POST /api/acp/connect` (`{"harness":"claude"}` / `{"harness":"antigravity"}`). If the harness is not detected, install/sign in locally first, then Connect again. Connection ids stay `claude-bridge` / `gemini-antigravity` in-process.

## Start DuskRouter

```powershell
docker compose up -d --build
```

The image is multi-stage: `cargo test --workspace --release` runs **inside the build** (235 core tests + server suite; the build stops if any fail), then a musl static binary lands in a distroless runtime. Health check:

```powershell
Invoke-WebRequest http://127.0.0.1:4141/healthz
# {"status":"ok",...}  -> healthy. /readyz additionally reports data-dir/module readiness.
```

Container state lives in the named volume `duskrouter-data:/data` (`config.json`, `secrets.json` 0600, `duskrouter.sqlite` + `-wal`/`-shm`, `setup-token` on first run). Named volume, not a bind mount â€” SQLite WAL is unsafe on Windows bind mounts (DÂ§9).

| Command | Result |
|---|---|
| `docker compose up -d --build` | build + start (detached) |
| `docker compose down` | stop + remove container (volume kept) |
| `docker compose restart` | restart in place |
| `docker logs duskrouter` | logs (redacted; never prompts or keys) |
| `docker stats duskrouter` | live memory (idle target â‰¤ 30 MB) |

Linux / docker (same commands, no PowerShell): `docker compose up -d --build`, then `curl http://127.0.0.1:4141/healthz`.

## First-run bootstrap

1. Get the one-time setup token: on first boot it is written to `/data/setup-token` (0600) in the `duskrouter-data` volume â€” it is **never** printed to the logs (`docker logs` shows only the file path). Read it once from the volume:
   ```powershell
   docker run --rm --volumes-from duskrouter alpine cat /data/setup-token
   ```
   Never copy it into a URL or a chat.
2. Open `http://127.0.0.1:4141/gui` (or `http://<your-PC-LAN-IP>:4141/gui` from another LAN device â€” the compose publish is LAN-bound by default, see GUI access). The login page shows the bootstrap form: paste the token, choose a **username** (1â€“64 characters; you sign in with it later) and an admin password (â‰¥ 10 characters; 12+ recommended), twice. The token is single-use and stops working once an admin exists. The API equivalent is `POST /api/auth/bootstrap` with `{token, username, password}`.
3. The bootstrap returns your **master key** (`sk-dkr-admin-â€¦`, shown once â€” store it in a password manager). Everything else (OpenCode provider block, MCP) uses this key or virtual keys derived from it.
4. `GET /api/setup/status` reports whether bootstrap is complete (`needs_setup: true/false`).

No account yet â†’ `/gui/login` shows first-time setup. Account set â†’ sign in with **username + password** (argon2id hash in `secrets.json`, 12 h idle session, login rate-limited 5/min per IP with backoff, DÂ§4). Wrong username and wrong password return the same generic error. Username and password can be changed later under **Settings â†’ Change admin username & password** (leave the username blank to keep it).

### Lost the admin password? (`reset-login`)

If you never received (or have lost) the admin password, re-arm first-run setup with the binary subcommand â€” the distroless image has no shell, so this runs the DuskRouter binary itself:

```powershell
docker exec duskrouter /duskrouter reset-login
```

That removes the stored username + password hash, kills all sign-in sessions, and writes a fresh one-time setup token to `/data/setup-token` (the value is never printed â€” only the path). Provider keys and per-client keys are kept; finishing setup again issues a new master key, shown once. Then restart the container (`docker compose restart`) and open the GUI sign-in page: paste the new setup token, choose a new username and password, and you are in. API equivalent: `POST /api/auth/bootstrap` with `{token, username, password}`.

Installs created before usernames existed have no stored username: they keep signing in with password only (no username needed) until you run `reset-login` once and create a username.

## Connect a provider

In the GUI: **Models** (or Settings) â†’ add connection. Each connection is a named upstream with its own API key, stored **only** in `secrets.json` (0600) â€” `config.json` never holds key values, and `/api/*` responses carry only `configured: true` + `keyHint` (last 4 chars) (DÂ§4).

Connection types (defaults filled for you):

| Type | Base URL default | Notes |
|---|---|---|
| `opencode-go` | `https://opencode.ai/inference/go` | Refreshes models from `/v1/models`; meter from `/v1/usage` |
| `opencode-zen` | `https://opencode.ai/inference` | No usage endpoint â€” metered from response usage fields |
| `custom` | (user-supplied base URL) | Generic OpenAI-compatible endpoint: models via `/models` on your base URL, no meter |
| `anthropic` | `https://api.anthropic.com` | Native Messages API, translated server-side |
| `deepseek` | `https://api.deepseek.com` | Chat at `{base}/chat/completions` (no `/v1` suffix) |
| `openrouter`, `openai`, `gemini`, `nvidia`, `cloudflare` | vendor defaults | API key (Gemini: Bearer key at Google's OpenAI-compat endpoint; Cloudflare: account token) |
| `openai-compat` | your URL | Generic OpenAI-compatible (e.g. Ninfer-Live, local llama.cpp) |

After creating a connection: **Test** the provider (live minimal completion â€” verifies tier models before you flip Live), then refresh its models into the catalog. The GUI catalog shows only models reachable through your configured connections.

**Base URL gotchas:**

- **Cloudflare:** the prefilled URL keeps the literal `{account_id}` placeholder â€” replace it with your real Cloudflare account ID before saving, or Test fails. The full URL is `https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1`.
- **Host-local OpenAI-compatible servers** (Ollama, llama.cpp, etc. listening on `127.0.0.1` on this PC): inside the DuskRouter container `127.0.0.1` is the container itself, so the connection is unreachable. Use `http://host.docker.internal:<port>/v1` instead (Linux Docker: add `--add-host=host.docker.internal:host-gateway`, or use the host's LAN IP). The wizard and Models screens also show this hint under the Base URL field.

**Reference the connection in tiers:** open **Routers** â†’ pick a router (`Auto` or a named router) â†’ add lines under SIMPLE / MEDIUM / COMPLEX / Maximum, each line `connectionId/model[#variant]` (split on first `/` and last `#`). Lines are Primary + Fallback 1â€“6; models on the same line form a share group. Use the â†‘ â†“ buttons to reorder (no drag-and-drop â€” HTML5 DnD is broken on iOS touch). Save with the sticky Save bar; the GUI validates before writing.

**Roles (subagents):** by default DuskRouter does **not** route subagent roles â€” OpenCode's separate task-router plugin keeps handling them, and the Roles screen says so in a banner. Opt in per role only when you deliberately want `duskrouter/<role>` model ids wired into your OpenCode agents (DÂ§10).

**Go multi-account note:** automatic rotation between OpenCode Go accounts to get past limits is **off by default** (OpenCode Terms forbid multiple accounts circumventing usage limits). A second account can be added as a separate connection for manual selection with a visible warning. Grouping your own paid accounts is your call (DÂ§3).

### Judge provider: OpenRouter / custom endpoint

The judge endpoint is chosen in **Settings â†’ Advanced â†’ Judge provider**:

| Choice | Meaning |
|---|---|
| **Local shim (current)** | The LAN JEV judge (`http://192.168.1.10:8013/v1/systemone`, `torchcast-decision-4b-v1.3`) â€” no API key needed. |
| **OpenRouter decision model** | Posts judge requests to OpenRouter using the configured decision model. |
| **Custom endpoint** | Your own decisions endpoint: set **Judge name**, **Judge endpoint URL**, and **Judge model** below the provider picker (only used when "Custom endpoint" is picked). |

For a custom judge, paste the API key **once** into **Judge API key** (write-only field â€” it is never shown again; leave blank to keep the saved key, type a new one to replace it). The key lives only in `secrets.json` (0600) and **never in `config.json`**. Backups exported without the "include secrets" option stay secret-free; a backup that includes secrets is a password vault â€” store it encrypted, never in git.

## Create virtual keys

Settings â†’ API keys â†’ create. Each key is `sk-dkr-â€¦` (256-bit random), shown once, stored as a SHA-256 hash. Keys are permission-scoped (read / edit-routing / run-tests / key-management); a virtual key can never touch the master key or the backup endpoints. Rotate/revoke from the same screen; the master key itself can be rotated at Settings (`POST /api/keys/rotate-master`).

Use virtual keys for OpenCode/OpenChamber, MCP clients, and any automation â€” the master key stays for admin. The OpenAI-compatible surface (`/v1/*`) accepts master or any active virtual key.

One thing to know about any virtual key: if the "let keys call any model" setting (its name starts with `exposeDirectModels`) is simply not written down, it counts as **on**. That means every existing virtual key can ask for any model listed in your routers and spend your main provider accounts' quota on it. The per-key spending limit still applies, and only an admin can open the management pages â€” this setting only widens which models a key may call directly. If you do not want that, set the setting to off for keys you do not fully trust (Settings â†’ API keys).

## GUI access

`http://127.0.0.1:4141/gui` on this PC, or `http://<your-PC-LAN-IP>:4141/gui` from the phone on the same Wi-Fi. The compose publish is LAN-bound (`0.0.0.0:4141:4141`) by default (USER decision, DÂ§9) so the phone path works out of the box; tunnel-only deployments switch it to `127.0.0.1:4141:4141` â€” see [`docs/exposure-tunnel.md`](exposure-tunnel.md). Plain HTTP on the LAN; never port-forward `:4141`.

- First visit with no admin â†’ bootstrap (above). With admin â†’ login.
- `:4141` is plain HTTP on your LAN. No port-forwarding, ever. For HTTPS later: Tailscale or a local reverse proxy (DÂ§9). The GUI works without clipboard API (copy buttons fall back gracefully on HTTP).
- **LAN access (phone / LAN IP):** the phone on the same Wi-Fi reaching `http://<your-PC-LAN-IP>:4141/gui` is the normal path â€” the compose publish is `0.0.0.0:4141:4141` by default so LAN devices work out of the box, and a private-IP-literal `Host` is allowed by default, so `duskrouter.publicHost` is **not** needed for LAN access. Set `publicHost` only when a tunnel hostname fronts DuskRouter (Secure cookies + HSTS then scope to that hostname's requests; LAN-IP requests stay plain non-Secure HTTP).
- **Restart after changing `publicHost` for `/mcp`:** the `/v1` + GUI host guard reads `publicHost` fresh on every request, but the Streamable HTTP `/mcp` transport captures its `allowed_hosts` list (loopback + `publicHost` at startup) once when the router is built. After changing `publicHost`, restart the container (`docker compose restart`) before relying on the new hostname for `/mcp`; `/gui` and `/v1` pick it up without a restart.
- **Bootstrap recovery:** if the one-time setup token file is lost before first setup completes, read or replace `<data>/setup-token` (`/data/setup-token` in the container) directly on the volume â€” that file is the credential. The `regenerate` endpoint can only mint a fresh token once setup has already completed (master/GUI-admin only), so it cannot rescue a never-bootstrapped install. If `secrets.json` is corrupt, the server now **refuses to start** with a clear error instead of silently resetting to setup mode (which would discard provider keys): restore the file from backup, or restore the whole volume. A *missing* `secrets.json` still means first-run setup.
- Pages: Home (status, JEV card, tiles, latest decisions), Routers (tier ladders, Try-it dry-run), Roles, Models (connections + catalog), Activity (live decision feed with "why?" traces, CSV/JSONL export), Savings (paired-baseline headline), Settings (password, keys, backup, network card with LAN URL).

## MCP access

Two transports, same 14 permission-filtered tools (reads/decisions/providers/savings/dry-run), same Bearer auth on HTTP (DÂ§16):

- **Streamable HTTP:** `POST http://127.0.0.1:4141/mcp` (or `http://<your-PC-LAN-IP>:4141/mcp`) with `Authorization: Bearer <key>`. `allowed_hosts` hardening stays on in production. The Settings MCP card shows the URL + a ready-to-paste snippet (key masked until reveal).
- **stdio:** spawn the binary locally â€” `duskrouter mcp-stdio` â€” from any MCP client that launches a subprocess. Auth is implicit (local spawn only; there is no key check on stdio, by design).

```jsonc
// example mcpServers entry for the stdio transport
{
  "mcpServers": {
    "duskrouter": { "command": "duskrouter", "args": ["mcp-stdio"] }
  }
}
```

REST equivalent: `GET /api/openapi.json` is a valid OpenAPI 3.1 document describing every `/api/*` route (`upstreams`, `savings`, `network`, `jev`, `decisions`, â€¦).

## OpenCode / OpenChamber connect

```powershell
# preview â€” writes nothing, prints only the block that would change:
.\scripts\connect-opencode.ps1

# apply â€” backs up first to <config>.bak-duskrouter-<yyyyMMdd-HHmmss> (America/New_York),
# idempotent (second run with the same key is a no-op), never prints the key in full:
$env:DUSKROUTER_API_KEY = "sk-dkr-..."   # virtual key (Settings â†’ API keys); or pass -ApiKey / answer the secure prompt
.\scripts\connect-opencode.ps1 -Apply
```

The script edits the top-level `providers` container (v2) in place â€” if your file uses the singular `provider` container it updates that instead; it never creates both (DÂ§14.1). It is JSONC-safe: comments, trailing commas, and a UTF-8 BOM elsewhere in the file survive byte-for-byte; only the `providers.duskrouter` block changes. Then **restart OpenChamber fully** (desktop main process + tray) and pick **DuskRouter / Auto** in a new chat.

Use a **virtual key** here (Settings â†’ API keys, `sk-dkr-â€¦`) â€” the master admin key also works for chat, but it stays admin-only by convention. From another LAN device, point OpenCode at `http://<PC-LAN-IP>:4141/v1` instead of loopback (the script's `-BaseUrl` knob on this PC defaults to `http://127.0.0.1:4141/v1`).

Rollback: restore the `.bak-duskrouter-<ts>` file the script created next to your config, or simply re-pick your previous provider in the OpenCode picker (the old `autorouter` plugin/provider stays installed and untouched â€” DuskRouter only adds; DÂ§10). When you disconnect, also revoke/rotate the key you gave OpenCode and remove the block (the script has no uninstall mode â€” edit the block out manually, or restore the backup).

### Using Google Gemini (API key) from OpenCode

Add the **Google Gemini (API key)** tile (Providers page) or wizard kind, paste a key from Google AI Studio, Test, refresh models, then add the model (e.g. `<connectionId>/gemini-...`) to a router tier (or use it directly). In OpenCode pick DuskRouter and that model/router; multi-turn tool use works over Google's OpenAI-compat chat endpoint (`/v1beta/openai/chat/completions`, Bearer auth). Thought signatures on tool calls are preserved verbatim through DuskRouter both streaming and non-streaming.

Privacy note: prompts sent to the free Gemini API are used for training unless Cloud Billing is enabled on the project — only send content you are comfortable sharing under Google's terms.

**Picker entries (I2):** `duskrouter/auto` router ids always appear in OpenCode after `connect-opencode.ps1`. Per-direct Gemini picks (`<connectionId>/gemini-...`) only appear when the connect script is given them — pass `-DirectModelsJson` (JSON array of `{"id":"<connectionId>/gemini-2.5-flash","name":"...","context":128000,"output":32768,"reasoning":false}`) and re-run with `-Apply`, then restart OpenChamber fully. Preview first: the same `-DirectModelsJson` without `-Apply` prints the block with model entries embedded, and the post-write read-back fails if the count does not match. Google's `/models` carries no context/prices, so the row uses the conservative 128k estimate and no invented price until models.dev fills known values; embedding/image/TTS/video ids are never offered for chat.

## Configuration

One file: `/data/config.json` (in the container; on the host the named volume `duskrouter-data`). It keeps the `model-selector.json` shape plus a small `duskrouter` namespace. Unknown keys are preserved verbatim on every save. Saves are atomic (`config.json.tmp` â†’ fsync â†’ `.bak-<ts>` â†’ rename; the live file is never partial) and the running server hot-swaps within ~2 s â€” no restart needed for config edits made through the GUI or API.

| Key | Meaning | Default |
|---|---|---|
| `duskrouter.connections` | Named upstream connections (base URL, type; keys in `secrets.json`, never here) | `{}` (wizard fills examples) |
| `duskrouter.loadBalanceProfile` | `balanced` \| `usage-first` \| `capacity-first` â€” how candidates within a tier are weighted against live allowance data (DÂ§34). Bogus values fall back to `balanced`. Note: live usage weights are **Go-account based** (`opencode-go` connections report allowance via `/v1/usage`); custom, bridge (Claude Max), and local connections have **no availability signal** and stay **rank-ordered** within their tier regardless of profile. | `balanced` |
| `auto.routers` | Per-router tier ladders (Primary + Fallback 1â€“6), mode (`shadow`/`enforce`), rules (`complexFloor`, `cumThreshold`, `struggleThreshold`, `escalationCap`, `defaultTtlMs`). `auto` seeded with `lead-agent-router` on first run (DÂ§33). | seeded tiers (shadow until you flip Live) |
| `auto.mode` | `shadow` = forward `shadowBaseline` + log hypotheticals; `enforce` = DuskRouter chooses | `shadow` (first-run wizard; flip to Live only after provider tests pass) |
| `duskrouter.jevUrl` / `jevModel` | JEV judge endpoint/model. Default `http://192.168.1.10:8013/v1/systemone` / `torchcast-decision-4b-v1.3`; LAN/private only unless `allowRemoteJev: true` (DÂ§4, DÂ§5) | as left |
| `duskrouter.jevTimeoutMs` | Shared deadline for the parallel tier+struggle calls; on timeout the core heuristic decides, never an error to the client (DÂ§5) | `2000` (cap 5000) |
| `duskrouter.maxFailoverAttempts` | Pre-commit failover walk length (never cools the last alive candidate) | `4` (range 1â€“7) |
| `duskrouter.shadowBaseline` | Model used in shadow mode for forwarding | first COMPLEX model |
| `duskrouter.contextLimit` | Per-router context ceiling override; the router enforces real per-target limits itself (DÂ§2) | smallest window in the router |
| `duskrouter.repickAfterCompaction` | Re-judge once after a compaction checkpoint | `true` |

Savings baseline: `baselineModel` defaults to the most expensive priced COMPLEX-tier model (never REASONING/Maximum) (DÂ§6, DÂ§16). Headline savings = sum(baseline âˆ’ actual) over **paired** requests only, deduped by request id.

### Sub-agent trials

Optional and **off by default**. When on for a router, about 1 in N (`every`, default 5, minimum 2) child-session (sub-agent) dispatches go to the configured `candidate` model instead of the brain pick, so its work can be compared against the router's usual choice. Lead sessions are never trialled. A trial never becomes the session pin, never breaks a warm prompt cache (a trial only draws on a session's first turn, with no warm pin), and never fires for REASONING picks, a cooling candidate, or when `duskrouter.maxFailoverAttempts` is 1. Trial serves record cause `trial` in Activity and are excluded from efficiency control stats.

Turn it on: GUI **Routers â†’ Sub-agent trial** â€” tick **Enable trial routing**, set the candidate (e.g. `opencode-go/deepseek-v4.1-flash#max`; the field is prefilled with `opencode-go/deepseek-v4.1-flash` when an `opencode-go` connection exists â€” prefill only, it does not enable) and **Every Nth dispatch**, then Save. In config: `auto.trial` (or `auto.routers.<key>.trial` for a named router â€” named routers never inherit Auto's trial block) as `{"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 5}`. The candidate's provider must be a configured connection (`duskrouter.connections`).

Turn it off: untick **Enable trial routing** and Save (candidate kept, nothing trialled), or blank the candidate field and Save to remove the trial block entirely. In config: set `"enabled": false`, or delete the `trial` object.

## Backup / restore

GUI: **Settings â†’ Backup** (Export) / **Restore**. API: `GET /api/backup` and `POST /api/restore` or `POST /api/backup/restore` (upload; GUI-admin/master only, never a virtual key). Auth: master key (`Authorization: Bearer <master>`), or a GUI session with CSRF - `GET /api/backup?includeSecrets=true` additionally needs the admin password (`confirmPassword` in the request body â€” never the query string, which lands in logs) when called as GUI; with the master key it exports directly. Without `includeSecrets=true` the bundle has no `secrets` key (config only). On restore, admin identity is never imported: `adminPasswordHash`/`masterKeyHash` in the bundle are reported as `stripped`, provider keys merge, config validates before any write, and virtual keys never import. Treat any backup file like a password vault: store it encrypted, never in git.

**Encrypted secrets in backups (FIX 2).** When `includeSecrets=true`, the `secrets` value is an encrypted blob, not plaintext:

```json
{"format": "duskrouter-backup-secrets", "version": 1,
 "kdf": {"algo": "argon2id", "m": 65536, "t": 3, "p": 2, "salt": "<base64, 16 random bytes>"},
 "cipher": {"algo": "aes-256-gcm", "nonce": "<base64, 12 random bytes>", "ciphertext": "<base64, ciphertext||tag>"}}
```

The key is Argon2id(`confirmPassword`, salt) â†’ 32 bytes (same OWASP params as the admin password hash); AES-256-GCM encrypts the serialized `secrets.json` object with the format string as additional data. A stolen backup file is therefore not offline-crackable without the admin password. On restore, the blob is detected by its `format` marker and decrypted with the password supplied at restore time; a wrong password or any tampering fails verification and imports nothing. Legacy plaintext `secrets` objects (pre-FIX-2 exports) still restore. The master-key path keeps working: a master-key export supplies `confirmPassword` in the body as the encryption password (the same password that was verified for GUI exports). Implementation: `crate::jev::backup_secrets` (`encrypt_backup_secrets`/`decrypt_backup_secrets`) in `crates/server/src/jev.rs`; the `api.rs` backup/restore handlers call it.

Full-volume alternative (offline, while the container is stopped):

```powershell
docker compose down
docker run --rm -v duskrouter-data:/data -v "${PWD}\backups":/backups alpine tar czf /backups/duskrouter-data-YYYYMMDD-HHmmss.tar.gz -C /data .
docker compose up -d
```

Restore is the reverse into a fresh volume, then `docker compose up -d --build` and `GET /healthz` must return 200 before you re-point clients (see the cutover rehearsal). Note: local ACP harness logins are **host-side** (your `claude` / `agy` credentials), not in the volume backup — sign in locally again after a restore.

### Migrating a native (host) data dir into the container volume

To move an existing native data dir (e.g. `wizard-data-w1\` holding `config.json`, `secrets.json`, `duskrouter.sqlite` + `-wal`/`-shm`) into the `duskrouter-data` volume â€” the cutover from running `duskrouter.exe serve` on the host to the Docker container. Done while the native process is idle, and the container proves itself on a spare port first (e.g. `4241`) before anything is re-pointed at `4141`:

1. **Quiesce check.** Confirm the source WAL is not changing â€” size + mtime frozen for 5 s (`Get-Item wizard-data-w1\duskrouter.sqlite-wal`). If it moves, the native server is mid-write; wait for it to settle (or stop it) before copying. Copy `config.json`, `secrets.json`, `duskrouter.sqlite`, `duskrouter.sqlite-wal`, `duskrouter.sqlite-shm` together â€” the WAL carries committed rows the main file may not yet.
2. **Seed a fresh volume at the right ownership.** `docker volume create duskrouter-data`, then copy the files in with a throwaway `alpine` as root and `chown -R 65532:65532 /data` (0600 on `secrets.json` + sqlite). Skipping the chown is the classic first-boot failure: the volume comes up root-owned, uid 65532 cannot create the sqlite, and the server fail-closes (see the DEFECT 1 comment in `compose.yaml`).
3. **Prove on a spare port.** Run the image with the volume on `127.0.0.1:4241:4141` (never host `4141` while the native process owns it). Require: `GET /healthz` 200, `GET /api/setup/status` â†’ `{"bootstrapped":true,"needsSetup":false}` (admin + master hashes migrated, no re-bootstrap), `/gui` 200, and `/v1/models` without a key â†’ 401. Then pull `config.json`/`secrets.json` back out of the volume and diff against the source, and compare sqlite table counts.
4. **Restart survival.** `docker rm -f` the container, recreate it on the **same** volume, and confirm `config.json`/`secrets.json` are byte-identical (md5) and setup status still bootstrapped. This is what makes the volume, not the container, the durable store.
5. **Cut over.** Stop the native process, then `docker compose up -d --build`; `/healthz` on 4141 must be 200 before clients are re-pointed (connect script + OpenChamber restart per the cutover rehearsal). Rollback: restart the native exe â€” the source dir was only read, never written.

Gotchas found in rehearsal: `docker run --health-cmd "/duskrouter healthcheck"` wraps the command in `/bin/sh`, which the distroless image lacks, so Docker reports `unhealthy` (OCI exec failed `/bin/sh`) even though the app serves â€” use the image's own `CMD ["/duskrouter","healthcheck"]` (omit `--health-cmd`, or pass the JSON array; `docker compose` already does this correctly). First-run bootstrap is `POST /api/auth/bootstrap` with `{token, username, password}` (setup-token from `/data/setup-token`), not `/api/setup`.

## Health check

```powershell
Invoke-RestMethod http://127.0.0.1:4141/healthz   # liveness (always 200 while serving)
Invoke-RestMethod http://127.0.0.1:4141/readyz    # readiness (200 ready / 503 not ready)
docker compose ps                                   # container + HEALTHCHECK status
```

The image `HEALTHCHECK` and the compose healthcheck both run the binary itself (`duskrouter healthcheck` â†’ `GET /healthz`), since distroless has no shell/curl. JEV reachability is separate: **Home â†’ JEV card** or `GET /api/jev/status`.

## Troubleshooting

| Symptom | Likely cause | Fix |
|---|---|---|
| `503 duskrouter_all_models_unavailable` ("no upstream client configured" / all candidates cooled) | No provider connected, or every candidate in the tier is cooled/exhausted/context-unfit. Health: check `x-should-retry` and `Retry-After` on the response â€” DuskRouter never returns 429 to clients. | Add/test a provider in Settings â†’ Models; check tier lines reference a real `connectionId/model`; wait out cooldowns (default 4 min, or the upstream's `Retry-After`) â€” the last alive candidate is never cooled, so one healthy model in the line recovers it. |
| `400 duskrouter_no_capacity` ("unknown or unavailable model") | The requested model id is not a router id, role id, or a `connectionId/model` ref in any tier, or the ref's connection was deleted. | Use `Auto`, a named router id, or a full `connection/model` ref from the catalog; check the Activity feed for the exact ref DuskRouter rejected. |
| `401 duskrouter_invalid_key` + `x-should-retry: false` | Missing/wrong Bearer key on `/v1/*` or `/mcp`. Loopback is **not** trusted â€” a keyless curl to 127.0.0.1 still 401s (DÂ§4). | Send `Authorization: Bearer <master-or-virtual-key>`. No `?key=` URLs anywhere. Rotate a leaked key in Settings. |
| GUI sign-in fails ("invalid username or password") | Wrong username, wrong password, or 5 failures/min hit the login limit. The message never says which. | Check caps lock / username spelling (case-insensitive), wait out the `Retry-After`, or recover with `docker exec duskrouter /duskrouter reset-login` (see "Lost the admin password?" above). |
| Bridge `429` / limit errors on Claude Max models | The host CLI hit Anthropic's usage limit for your plan/account. DuskRouter cools that candidate and fails over pre-commit to the next line; it never replays after the first byte. | Wait for the bridge's reset window (shown in the Activity trace) or route those tiers to an API-key connection. Planning note: this is your account's allocation, not a DuskRouter bug. |
| JEV unreachable / judge card red | `jevUrl` wrong, judge down, or timeout (`jevTimeoutMs` exceeded). Routing **degrades to the core heuristic** (keyword-based, MEDIUM default) â€” chats still complete, just judged locally. | `GET /api/jev/status`, then `POST /api/jev/test` from Settings. Confirm the LAN address (`192.168.1.10:8013`) and that `allowRemoteJev` is off for LAN judges. A red judge never blocks serving. |
| `413` on a chat request | Body over the 32 MiB cap (enforced **before** auth). | Reduce payload (e.g. fewer inline images). DuskRouter counts each image at `imageTokenEstimate` context tokens for fit purposes. |
| OpenCode picker doesn't show DuskRouter, or keeps using the old provider | Config not reloaded, or the provider block didn't land. | Restart OpenChamber fully (main process + tray). Preview the script (`.\scripts\connect-opencode.ps1` without `-Apply`) to see exactly what would change; confirm only `providers.duskrouter` differs from your backup. |
| GUI shows wrong served model in picker | By design (Approach A): the picker always shows `duskrouter/<router>`. | Trust the Activity feed + `x-duskrouter-model` header for what actually served (DÂ§2). |
| Claude / Antigravity show "Not set up" | The local harness was not detected on this host (`GET /api/acp/harnesses` reports it unavailable). | Install/sign in locally (`claude` CLI >= 2.1.327 + `claude-agent-acp` adapter, or `agy acp --login`), then click Connect on the Providers page. If you don't use them, do nothing — other providers keep serving. |
| Savings headline looks empty | No paired rows yet (both baseline and actual costs present, non-zero, deduped by request id). Shadow rows are labelled "Shadow estimates" and don't count. | Run a few live (enforce) requests through priced models, then check `GET /api/savings?range=7d`. |

## Public Internet exposure (Cloudflare Tunnel)

For Internet-facing use, put a Cloudflare Tunnel in front of DuskRouter (live `home.duskrouter.app`: no Access app — Canada-only WAF rule + DuskRouter's own GUI login + Bearer keys via `/gui/api-keys`; rollback = re-add Access first, then remove the WAF host last). Generic/Access deployments: â€” never port-forward `:4141`. Full operational detail: [`docs/exposure-tunnel.md`](exposure-tunnel.md). LAN-only use is unchanged (see GUI access above); the section below is the tunnel shape in brief.

- **Loopback-only publish (tunnel-only deployments):** replace the compose port `0.0.0.0:4141:4141` with `127.0.0.1:4141:4141` so LAN clients cannot bypass Cloudflare Access (Access guards only the tunnel path). `DUSKROUTER_LISTEN: 0.0.0.0:4141` inside the container stays either way â€” the container must bind all interfaces for the published port to reach it; the host-side publish decides exposure.
- **Set `duskrouter.publicHost`** to the tunnel hostname (e.g. `router.example.com`). This is what makes GUI session cookies `Secure` and enables HSTS for that hostname (`auth.rs:754-798`). LAN-IP requests stay plain non-Secure HTTP.
- **Restart after changing `publicHost` for `/mcp`:** the MCP `allowed_hosts` list is snapshotted when the router is built (`mcp.rs:435-439`), so a `publicHost` change needs `docker compose restart` before `/mcp` accepts the new hostname. `/gui` and `/v1` read `publicHost` fresh and need no restart. (Same note as the GUI-access bullet under "GUI access" above.)
- **First-boot setup token:** read it once from `/data/setup-token` (0600) in the data volume (`docker run --rm --volumes-from duskrouter alpine cat /data/setup-token`); it is never printed to `docker logs`.
- **Cloudflare Access (generic shape, not the live Canada-only setup):** one tunnel hostname â†’ http://127.0.0.1:4141 with **Protect Access** on for the tunnel. GUI app: an **Allow** policy for your email/IdP (browser does the redirect login). API+MCP (/v1/*, /mcp): **Bearer-only by default** â€” Authorization: Bearer sk-dkr-â€¦ from DUSKROUTER_API_KEY, which works on every MCP/OpenAI-compatible client. Add a **Service Auth** app with one service token (CF_ACCESS_CLIENT_ID / CF_ACCESS_CLIENT_SECRET headers) only for harnesses that can send custom headers. See docs/exposure-tunnel.md.
- **Cloudflare Access (generic shape, not the live Canada-only setup):** one tunnel hostname â€” http://127.0.0.1:4141 with **Protect Access** on for the tunnel. GUI app: an **Allow** policy for your email/IdP (browser does the redirect login). API+MCP (/v1/*, /mcp): **Bearer-only by default** â€” Authorization: Bearer sk-dkr-â€¦ from DUSKROUTER_API_KEY, which works on every MCP/OpenAI-compatible client. Add a **Service Auth** app with one service token (CF_ACCESS_CLIENT_ID / CF_ACCESS_CLIENT_SECRET headers) only for harnesses that can send custom headers. See docs/exposure-tunnel.md.

## External access via Cloudflare tunnel (generic Access shape — not the live Canada-only setup above)

For access from outside your LAN, put a Cloudflare Tunnel in front of DuskRouter â€” never port-forward `:4141` (full reasoning: [`docs/superpowers/research/2026-12-23-duskrouter/14-external-access-security.md`](superpowers/research/2026-12-23-duskrouter/14-external-access-security.md)).

**Shape:** one tunnel hostname â†’ `http://127.0.0.1:4141`, with Cloudflare Access in front and DuskRouter's own Bearer key kept inside.

1. **Tunnel route:** publish `router.example.com` â†’ `http://127.0.0.1:4141`. Turn **Protect Access** on for the tunnel (team name + app AUD tags) so `cloudflared` validates the Access JWT before proxying.
2. **Access app A (GUI):** destination `router.example.com/` (or `/api/*` + `/`); **Allow** policy for your identity (email / IdP group).
3. **Access app B (API/MCP):** destinations `router.example.com/v1/*` and `router.example.com/mcp`; **Service Auth** policy with **one** service token (`duskrouter-clients`, stored as `CF_ACCESS_CLIENT_ID` / `CF_ACCESS_CLIENT_SECRET`).
4. **Clients** send both layers on every request: `CF-Access-Client-Id: <ID>` + `CF-Access-Client-Secret: <SECRET>` **plus** `Authorization: Bearer <DuskRouter key>`. OpenCode provider/MCP `headers` support this directly (`{env:â€¦}` interpolation); DuskRouter authorization stays authoritative behind Access.

Notes:

- **125 s Proxy Read Timeout:** Cloudflare's edgeâ†’origin budget. DuskRouter must send headers/first SSE bytes well inside it, with `: ping` keepalives while the upstream thinks (SSE keepalive is handled by B46). A generation that thinks silently past ~125 s can still 524 on the Free plan â€” test deliberately slow upstreams before promising arbitrary-length generations.
- **Origin-side JWT validation is a follow-up, not now.** Protect Access is the v1 boundary; validating `Cf-Access-Jwt-Assertion` (JWKS, `iss`/`aud`/`exp`) inside DuskRouter is defense-in-depth for later, needed only if the origin port ever becomes reachable by anything other than `cloudflared` and trusted LAN clients.
- **Set `duskrouter.publicHost`** to the tunnel hostname (master/GUI only; validated as https URL or hostname) and set `DUSKROUTER_SECURE_COOKIES=true` so GUI session cookies are `Secure` and HSTS is emitted. With the flag off and no `publicHost`, plain LAN HTTP keeps working unchanged. Sessions also expire absolutely after 7 days even when active (12 h idle still applies).
- **Loopback bind:** for tunnel-only deployments from the host (not the container), switch the compose port line to `127.0.0.1:4141:4141`. The default `0.0.0.0:4141` stays for phone LAN access.

## Data-dir hardening

`/data` (named volume `duskrouter-data`) holds `secrets.json` (0600), `config.json`, `setup-token` (0600) and `duskrouter.sqlite` (+ `-wal`/`-shm`). The server applies 0600 to the SQLite files on Unix; on Windows the volume inherits the Docker Desktop VM's permissions â€” additionally restrict the volume/host data dir ACL to your account only, and never copy `config.json`/`secrets.json` into git or shared folders. Backups contain secrets: treat them like a password vault (encrypted at rest).

## Operations notes

- **Mode discipline:** stay in `shadow` until (a) each provider test passes live and (b) the S10 live acceptance is green, then flip routers to Live one at a time from the GUI. Never mass-flip.
- **Updates:** `docker compose up -d --build` rebuilds (tests run in-build) and recreates the container; the named volume persists. Config hot-swaps without restart; code changes need the rebuild.
- **Shutdown:** `docker compose down` drains in-flight requests (SIGTERM, â‰¤ 5 s) and flushes the SQLite writer; local ACP harness processes are owned by the server and stop with it.

## Retired: Claude/Gemini sidecars

The `claude-sidecar` / `gemini-sidecar` Docker services, their Dockerfiles, the host bridge scripts, and the usage-push flow are **removed**. There are no sidecar HTTP endpoints (`/healthz`, `/login/*` on 4142/4143) anymore. Local ACP (above) is the only path: the in-process ACP client spawns `agy acp --disable-telemetry` (Antigravity) or the `claude-agent-acp` adapter with `CLAUDE_CODE_EXECUTABLE` (Claude Code) as local child processes. Update the local CLIs directly on the host; nothing to rebuild or recreate in compose.
- **Benchmarks:** `scripts/bench.ps1 -SkipBuild` re-measures against Â§14.2 budgets and rewrites `bench-results.json`; methodology and honest misses live in [`docs/benchmark-report.md`](benchmark-report.md).
