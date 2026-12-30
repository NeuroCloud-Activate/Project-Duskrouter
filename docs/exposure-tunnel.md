# Exposing DuskRouter through a Cloudflare Tunnel — operational runbook

License: PolyForm Noncommercial 1.0.0. Live domain: `home.duskrouter.app`. Claude Code / Antigravity are local ACP harnesses now (see runbook) — tunnel exposure does not change that.

How to publish DuskRouter to the public Internet safely: one Cloudflare
Tunnel hostname in front of the loopback-published container, DuskRouter's
own GUI login + Bearer keys kept inside, and (live deployment) a
Canada-only Cloudflare WAF custom rule in front of the hostname — no
Cloudflare Access app. The generic Access-app shape below remains for
other deployments/hostnames. Full reasoning and citations:
[`docs/superpowers/research/2026-12-23-duskrouter/14-external-access-security.md`](superpowers/research/2026-12-23-duskrouter/14-external-access-security.md)
(§5 is the source of this runbook; §4 has the client config). All
hostnames below are placeholders — no real secrets anywhere in this file.

## Live deployment: `home.duskrouter.app` (Canada WAF, own login, no Access app)

Live since 2026-12-26: `home.duskrouter.app` is covered by the
zone-level Canada-only WAF custom rule ("Block outside Canada (web UI +
API hosts)", `http.host in {... "home.duskrouter.app"} and
ip.src.country ne "CA"` → block). There is **no** Cloudflare Access app
for this hostname; the GUI uses DuskRouter's own login and the API/MCP
paths use DuskRouter Bearer keys (manageable from the GUI API-keys page,
`/gui/api-keys`). Rollback: re-add the Access app first if
ever needed, then remove `home.duskrouter.app` from the WAF host
list last. DNS and tunnel ingress are unchanged by this.

## Generic shape (not the live deployment above): one hostname, Access on the GUI, Bearer-only on the API/MCP

```
Any MCP / OpenAI-compatible client ──HTTPS──▶ Cloudflare edge (TLS) ──▶ Tunnel ──▶ cloudflared ──▶ http://127.0.0.1:4141 DuskRouter
/auth: Authorization: Bearer sk-dkr-…  (GUI browser: Cloudflare Access login instead)
```

| Piece | Setting | Count |
|---|---|---|
| Tunnel | 1 published hostname `router.example.com` → `http://127.0.0.1:4141`; defaults elsewhere | 1 route |
| Access app (GUI) | destination `router.example.com/`; **Allow** policy: your email / IdP group (one-time PIN is enough for one user) | 1 app, 1 policy |
| Access app (API/MCP) | **omit** by default (see below); add a **Service Auth** policy only for harnesses that can send custom headers | 0 now, 1 optional |

DuskRouter must keep its own Bearer auth on `/v1` + `/mcp` regardless —
Access in front does not replace it. DuskRouter's per-key profiles and
permissions still apply, and this also preserves LAN-only operation
unchanged.

**Why not a service-token gate on `/v1` + `/mcp` by default:** Cloudflare
Access service tokens require at least one custom HTTP header
(`CF-Access-Client-Id` + `CF-Access-Client-Secret`, or the single-header
mode which stuffs JSON into `Authorization` and collides with DuskRouter's
Bearer channel). Most MCP clients, mobile apps and CLI harnesses cannot
send arbitrary custom headers, so an Access gate on the API path locks
them out. Bearer-only works everywhere `Authorization: Bearer` works,
which is every MCP and OpenAI-compatible client, and DuskRouter already
rate-limits bearer failures, scopes per-key permissions, and fails closed.
Optional hardening for capable harnesses: add the Service Auth app B and
send the `CF-Access-*` headers; DuskRouter's Bearer key stays authoritative
either way.

## Host-side publish: loopback only (tunnel-only deployments)

The compose default publish is `0.0.0.0:4141:4141` (LAN bind + login, so
a phone on the same Wi-Fi works). For tunnel-only deployments, replace
it with `127.0.0.1:4141:4141` on the host. Cloudflared runs on the host
and reaches `http://127.0.0.1:4141`. The default `0.0.0.0:4141:4141`
publish would let LAN clients reach DuskRouter directly and bypass
Cloudflare Access entirely (Access only guards the tunnel path), so
keep the loopback publish for any tunnel deployment.

`DUSKROUTER_LISTEN: 0.0.0.0:4141` inside the container stays unchanged —
the container must bind all interfaces for Docker's published port to
reach it. The host-side publish decides LAN vs loopback exposure; the
container-side listen does not.

## Cloudflare setup

1. **Tunnel route:** publish `router.example.com` → `http://127.0.0.1:4141`.
   Turn **Protect Access** on for the tunnel (team name + the GUI app AUD
   tag) so `cloudflared` validates the Access JWT before proxying.
2. **Access app (GUI):** destination `router.example.com/` (or
   `/api/*` + `/`); **Allow** policy for your identity (email / IdP group).
3. **API/MCP app:** omit by default — Bearer-only on `/v1/*` and `/mcp`
   works on every MCP/OpenAI-compatible client. Only add a **Service Auth**
   app for `router.example.com/v1/*` and `router.example.com/mcp` if your
   harnesses can send custom headers, backed by one service token
   (`duskrouter-clients`) sent as `CF-Access-Client-Id` /
   `CF-Access-Client-Secret` on every request.
4. Create the Access application **before** (or together with) the
   tunnel route — a published hostname with no Access app is briefly
   open to anyone.

No Bypass / public-path overrides in the minimal setup, except a
deliberate `/health` if you specifically want one.

## Client configuration

Env vars on every API/MCP client (OpenCode, OpenChamber, scripts):

| Env var | Value |
|---|---|
| `DUSKROUTER_API_KEY` | DuskRouter master or virtual key (`sk-dkr-…`) — required |
| `CF_ACCESS_CLIENT_ID` | service token Client ID — only if you enabled the Service Auth app |
| `CF_ACCESS_CLIENT_SECRET` | service token Client Secret (shown once — store it in a password manager) — only if you enabled the Service Auth app |

### OpenCode provider (OpenAI-compatible API, `/v1`)

Bearer-only works everywhere `Authorization: Bearer` works. `{env:…}`
interpolation reads the env var below. The `CF-Access-*` headers are
optional — add them only if you enabled the Service Auth app and the
harness can send custom headers:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "providers": {
    "duskrouter": {
      "name": "DuskRouter",
      "env": ["DUSKROUTER_API_KEY"],
      "package": "@opencode/ai/providers/openai-compatible",
      "settings": { "baseURL": "https://router.example.com/v1" },
      "headers": {
        "Authorization": "Bearer {env:DUSKROUTER_API_KEY}"
        // optional, only with the Service Auth app:
        // "CF-Access-Client-Id": "{env:CF_ACCESS_CLIENT_ID}",
        // "CF-Access-Client-Secret": "{env:CF_ACCESS_CLIENT_SECRET}"
      },
      "models": { "<model-id>": { "name": "<Model name>" } }
    }
  }
}
```

### OpenCode / OpenChamber remote MCP (`/mcp`)

Remote MCP server with `oauth: false` (header-credential servers) —
`headers` on the server object carry both the Cloudflare pair and
DuskRouter's Bearer key:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "duskrouter": {
        "type": "remote",
        "url": "https://router.example.com/mcp",
        "oauth": false,
        "headers": {
          "Authorization": "Bearer {env:DUSKROUTER_API_KEY}"
          // optional, only with the Service Auth app:
          // "CF-Access-Client-Id": "{env:CF_ACCESS_CLIENT_ID}",
          // "CF-Access-Client-Secret": "{env:CF_ACCESS_CLIENT_SECRET}"
        }
      }
    }
  }
}
```

**OpenChamber:** add a **Custom provider** (Settings → Providers: provider
ID, base URL, API key or `{env:VAR}`, ≥1 model, plus the two
`CF-Access-*` request headers) and add the MCP server as type
**remote** with the URL and the same three headers (Settings → MCP).
OpenChamber: choose **remote** MCP, give the URL and
`Authorization: Bearer {env:DUSKROUTER_API_KEY}` (Settings → MCP). Add
the `CF-Access-*` headers only if you enabled the Service Auth app.
OpenChamber writes OpenCode config, so the expected persisted shape is
the blocks above. The exact JSON OpenChamber persists (and whether it
preserves `oauth: false` semantics for a header-authed remote MCP
server) is documented only as UI fields — verify once in the UI.

## DuskRouter-side settings for the tunnel hostname

- **Set `duskrouter.publicHost`** to the tunnel hostname. This is what
  makes GUI session cookies `Secure` and enables HSTS for that hostname
  (`auth.rs:754-798`). LAN-IP requests stay plain non-Secure HTTP.
- **Restart after changing `publicHost` for `/mcp`:** the MCP
  `allowed_hosts` list is snapshotted when the router is built
  (`mcp.rs:435-439`), so a `publicHost` change needs
  `docker compose restart` before `/mcp` accepts the new hostname.
  `/gui` and `/v1` read `publicHost` fresh and need no restart.
- **First-boot setup token:** read it once from `/data/setup-token`
  (0600) in the data volume (`docker run --rm -v duskrouter-data:/data
  alpine cat /data/setup-token`); it is never printed to the logs.
- **Never log** `Authorization` or `CF-Access-Client-Secret` values.
- **Do not** build an OAuth authorization server or RFC 9728 metadata
  into DuskRouter for this setup — spec-optional; clients run
  `oauth: false` + headers as above.

## Backup secrets are encrypted (public endpoint)

`GET/POST /api/backup?includeSecrets=true` is reachable over the tunnel
to anyone who holds a key, so the exported `secrets` blob is encrypted
rather than plaintext `secrets.json`:

```json
{"format": "duskrouter-backup-secrets", "version": 1,
 "kdf": {"algo": "argon2id", "m": 65536, "t": 3, "p": 2, "salt": "<base64, 16 random bytes>"},
 "cipher": {"algo": "aes-256-gcm", "nonce": "<base64, 12 random bytes>", "ciphertext": "<base64, ciphertext||tag>"}}
```

Key = Argon2id(`confirmPassword`, salt) → 32 bytes; AES-256-GCM encrypts
the serialized secrets object with the format string as additional
data (`crate::jev::backup_secrets` in `crates/server/src/jev.rs`). A
stolen backup file is not offline-crackable without the admin
password. Restore detects the `format` marker and decrypts with the
password given at restore time; a wrong password or tampering fails
and imports nothing. Legacy plaintext exports still restore. The
master-key export path is unchanged — it supplies `confirmPassword`
in the body as the encryption password. Full operator detail:
[`docs/runbook.md`](runbook.md) § Backup / restore.

## Streaming limits that matter (Cloudflare)

| Limit | Value | Why it matters |
|---|---|---|
| Proxy Read Timeout (edge → origin) | **125 s** default; raising it (up to 6000 s) is Enterprise-only | The origin must send HTTP headers (and ideally the first SSE event) well inside 125 s. A reasoning model that thinks silently for 3 minutes before its first token returns a 524 unless DuskRouter emits something first (immediate headers + priming event, `: ping` keepalive every 15–30 s, flush per chunk). Error 524 also covers the non-configurable 30 s header-write case. |
| Proxy Write Timeout | **30 s, non-configurable** | A fixed ceiling on writing headers/request to the origin — another reason to respond immediately. |
| Upload limit (Free) | **100 MB** | Above DuskRouter's own **32 MiB** pre-auth body cap, so Cloudflare is not the binding limit for request bodies (413s come from DuskRouter). |

Practical rules: respond with headers immediately, flush an initial
SSE comment/event, keep a `: ping` keepalive every 15–30 s while
waiting on the upstream, flush every token chunk, and send
`Cache-Control: no-store` on API/SSE responses. Test a deliberately
slow upstream before promising arbitrary-length generations on the
Free plan.

## Unverified / test live before relying on it

1. Free-plan Access seat count and exact WAF/rate-limit quotas.
2. Whether the 125 s Proxy Read Timeout resets per SSE chunk, and
   chunk-delay/buffering behaviour through the tunnel — test with a
   deliberately slow upstream.
3. `{env:…}` interpolation of the `Authorization` and `CF-Access-*`
   headers end-to-end in the installed OpenCode version, and
   OpenChamber UI persistence of the provider/MCP header fields.
4. MCP 2026-07-28 revision auth/session changes (the research in §1 is
   based on the 2025-11-25 specification text).

## Not in the minimal setup

- **Managed OAuth** for Access apps — replaces the 401 behaviour with
  an OAuth flow; not needed while clients use static service-token
  headers, and it must not fight DuskRouter's own auth responses.
- **Single-header service-token mode** (`Authorization` JSON) —
  collides with DuskRouter's Bearer channel.
- **Exposing the origin port directly / `0.0.0.0` host publish** for
  tunnel use — the tunnel path must be the only way in; the LAN bind
  remains a conscious LAN-trust decision, and Protect Access does not
  protect a direct LAN path.
- **Origin-side JWT validation** inside DuskRouter
  (`Cf-Access-Jwt-Assertion` JWKS checks) — a defence-in-depth
  follow-up, needed only if the origin port ever becomes reachable by
  anything other than `cloudflared` and trusted LAN clients. Protect
  Access is the v1 boundary.
- **Cloudflare WAF / rate-limiting rules** — optional defence-in-depth
  (e.g. one IP rate-limit rule on `/v1/*`); real per-key limits live
  in DuskRouter.
