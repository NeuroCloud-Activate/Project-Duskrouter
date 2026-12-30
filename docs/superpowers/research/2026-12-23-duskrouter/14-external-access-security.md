# 14 — Exposing DuskRouter safely through a Cloudflare Tunnel

Date: 2026-12-23. Read-only research; no Cloudflare account was touched.
DuskRouter today (project docs): Rust router on port 4141, `/v1/*` and
`/mcp` behind `Authorization: Bearer sk-dkr-…`, admin GUI/API behind a
login session cookie, planned LAN bind.

**Bottom line:** the smallest secure setup is **one Tunnel hostname +
Cloudflare Access with one service token for `/v1`+`/mcp` and one
browser (Allow) policy for the GUI**, with DuskRouter keeping its own
Bearer key inside. No OAuth server is built in DuskRouter. Full
reasoning, citations, and unverified items below.

---

## 1. MCP Streamable HTTP security requirements (spec 2025-11-25)

### Origin validation — MUST

| Requirement | Source |
|---|---|
| Servers **MUST** validate the `Origin` header on all incoming connections to prevent DNS-rebinding attacks; if `Origin` is present and invalid, respond `403 Forbidden` | https://modelcontextprotocol.io/specification/2025-11-25/basic/transports |
| When running locally, servers **SHOULD** bind only `localhost`/`127.0.0.1`, not `0.0.0.0` | https://modelcontextprotocol.io/specification/2025-11-25/basic/transports |
| Servers **SHOULD** implement proper authentication on all connections | https://modelcontextprotocol.io/specification/2025-11-25/basic/transports |

For DuskRouter behind a Tunnel this means: keep `rmcp`
`with_allowed_hosts` (already planned in the DuskRouter plan) and add
the tunnel hostname (e.g. `router.example.com`) to that list, otherwise
rebinding/host checks will 403 legitimate tunnel traffic. Never use
`disable_allowed_hosts()` in the production path.

### Authorization / OAuth 2.1 — OPTIONAL overall, strict *if* implemented

| Requirement | Source |
|---|---|
| "Authorization is **OPTIONAL** for MCP implementations. When supported: HTTP-based transports **SHOULD** conform to this specification" | https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization |
| Authorization servers **MUST** implement OAuth 2.1 (confidential + public clients) | https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization |
| MCP servers **MUST** implement OAuth 2.0 Protected Resource Metadata (RFC 9728); the document **MUST** include `authorization_servers` with ≥1 authorization server | https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization |
| Discovery: server **MUST** advertise metadata via `WWW-Authenticate: Bearer resource_metadata="…"` on 401 **or** serve `/.well-known/oauth-protected-resource` (root or endpoint-path form); clients **MUST** support both, header first | https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization |
| Authorization servers **MUST** provide OAuth 2.0 Authorization Server Metadata (RFC 8414) or OpenID Connect Discovery | https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization |
| Clients **MUST** send RFC 8707 `resource` parameter in authorization + token requests; servers **MUST** validate tokens were issued for them (audience) | https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization |
| Access tokens: client **MUST** use `Authorization: Bearer <token>` on **every** request, **MUST NOT** put tokens in the query string; server **MUST** validate per OAuth 2.1 §5.2/RFC 8707 §2, invalid/expired ⇒ `401`; insufficient scope ⇒ `403` with `WWW-Authenticate` | https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization |
| Servers **MUST NOT** accept tokens intended for other resources and **MUST NOT** pass client tokens through to downstream APIs ("token passthrough" is an explicit anti-pattern); the token DuskRouter presents upstream must be a separate credential | https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization and https://modelcontextprotocol.io/specification/2025-11-25/basic/security_best_practices |
| Session IDs are **not** authentication: servers implementing authorization **MUST** verify every inbound request and **MUST NOT** use sessions as auth; session IDs **SHOULD** be non-deterministic/secure | https://modelcontextprotocol.io/specification/2025-11-25/basic/security_best_practices |
| All authorization-server endpoints **MUST** be HTTPS; redirect URIs **MUST** be `localhost` or HTTPS; PKCE `S256` **MUST** (client) | https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization |

Reading of the MUSTs: the RFC 9728 / OAuth 2.1 MUSTs bind a server
**that offers OAuth authorization**. A server that does not offer
OAuth is compliant with authorization left off — that is the explicit
"OPTIONAL" statement above. The genuinely unconditional transport
MUSTs are Origin validation (and, for any auth it does do, the
no-passthrough/audience rules).

### Is a static Bearer key acceptable?

**Yes, as a non-OAuth deployment mode — with conditions.**

- The spec makes authorization optional (above), and OpenCode's MCP
  client explicitly supports this mode: "`oauth: false` only when the
  server exclusively uses an API key or another header credential",
  e.g. `"Authorization": "Bearer {env:MCP_API_KEY}"` —
  https://opencode.ai/docs/mcp-servers/#remote
- Conditions: (a) do **not** advertise OAuth protected-resource
  metadata, or OAuth-expecting clients will try a PKCE flow against a
  key check and fail confusingly; (b) the key is a password-grade
  secret — constant-time compare, never in URLs/logs (DuskRouter
  already plans this for `sk-dkr-…`); (c) per-key profiles/permissions
  still apply — a static key that silently grants admin tools is the
  risk, not the transport.
- What a static key is **not**: it is not an OAuth 2.1 access token,
  has no audience/expiry/scopes, and every client holding it shares
  one identity in logs. That is acceptable for a single-user
  self-hosted router; it is the thing to revisit only if multiple
  humans/scripts need distinct MCP identities (then use §2 Managed
  OAuth or a real OAuth AS).
- **UNVERIFIED:** behaviour of the newer MCP revision 2026-07-28
  (stateless requests; OpenCode probes for it and falls back to
  `legacy` — https://opencode.ai/docs/mcp-servers/#protocol-version).
  This section is based on the fetched 2025-11-25 specification text.

---

## 2. Cloudflare Access in front of the Tunnel

### Access application + policies

| Fact | Source |
|---|---|
| Access is an identity-aware proxy in front of a (self-hosted/public-hostname) origin; Tunnel publishes the origin, Access decides who reaches it. Create the Access application **before** the tunnel route, or the app is briefly open to anyone | https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/self-hosted-public-app/ |
| You do **not** need a paid Access plan to publish via Tunnel; paid seats are only required for identity-based policies | https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/routing-to-tunnel/ |
| Policy actions: Allow / Block / **Bypass** (disables Access entirely — avoid except deliberate public paths) / **Service Auth** (no IdP login; for service tokens and mTLS) | https://developers.cloudflare.com/cloudflare-one/access-controls/policies/#service-auth |
| Rule types: Include (OR) required, Require (AND), Exclude (NOT, but another Allow may still grant) | https://developers.cloudflare.com/cloudflare-one/access-controls/policies/ |
| Service-token selectors (`Service Token`, `Service Token Tag`, `Any Access Service Token`) require the **Service Auth** action; Service Auth policies are evaluated **first**, before Bypass/Block/Allow | https://developers.cloudflare.com/cloudflare-one/access-controls/policies/ |
| Access is deny-by-default; a Block policy only carves exceptions out of Allow policies | https://developers.cloudflare.com/cloudflare-one/access-controls/policies/ |
| Public-path overrides (e.g. `/health`) **skip all Access checks** and do not fall through to the catch-all app — only create for paths safe for anyone | https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/self-hosted-public-app/#make-specific-paths-public |

### Service tokens (API clients — the recommended machine path)

| Fact | Source |
|---|---|
| A service token = Client ID + Client Secret (secret shown **once**; lose it ⇒ regenerate). Send as headers `CF-Access-Client-Id: <ID>` and `CF-Access-Client-Secret: <SECRET>` on every request | https://developers.cloudflare.com/cloudflare-one/access-controls/service-credentials/service-tokens/#connect-your-service-to-access |
| Single-header alternative: set `read_service_tokens_from_header: "Authorization"` and send `Authorization: {"cf-access-client-id":"…","cf-access-client-secret":"…"}` — for clients that can only send one custom header. **Not usable for DuskRouter**: `Authorization` is already DuskRouter's Bearer channel | https://developers.cloudflare.com/cloudflare-one/access-controls/service-credentials/service-tokens/#connect-your-service-to-access |
| Tokens can be tagged (`environment: production`, ≤5 tags) and authorized by tag under a Service Auth policy; rotate (grace period 1h–30d), disable, renew (resets expiry, keeps ID/secret), or delete/revoke; leaked-secret recovery requires immediate rotation | https://developers.cloudflare.com/cloudflare-one/access-controls/service-credentials/service-tokens/ |
| With strict service-token auth on, failed service-token auth returns `401`/`403` (no login redirect) and only Service Auth policies can authorize — good for API clients | https://developers.cloudflare.com/cloudflare-one/access-controls/service-credentials/service-tokens/#connect-your-service-to-access |
| **UNVERIFIED (Free seat count):** secondary sources claim Zero Trust is free up to 50 users; the primary limits page could not be fetched in this session. The fetched primary statement is only that publishing via Tunnel needs no paid plan and identity policies need seats — verify the current seat count in the dashboard before relying on a number. | https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/routing-to-tunnel/ |

### Validating `Cf-Access-Jwt-Assertion` at the origin

| Fact | Source |
|---|---|
| Access sends the application token JWT in the `Cf-Access-Jwt-Assertion` header (browser flow also sets `CF_Authorization` cookie — prefer the header). "Your origin **must** validate the token… Checking that the header exists is not sufficient." | https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/authorization-cookie/application-token/ |
| Verify RS256 signature against keys at `https://<team>.cloudflareaccess.com/cdn-cgi/access/certs`, matched by `kid` (keys rotate ~every 6 weeks, previous key valid 7 days); also check `iss` = team domain, `aud` = your Application Audience tag, `exp` future / `nbf` not future | https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/authorization-cookie/validating-json/ |
| Service-token JWTs carry `common_name` = the service token Client ID and empty `sub` — that is the machine identity to log | https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/authorization-cookie/application-token/#service-token-authentication |
| Zero-code option: set Tunnel **Protect Access** (`access.required: true`, `teamName`, `audTag: […]`) and `cloudflared` validates the JWT before proxying to the origin. "Using a tunnel alone does not enable token validation" — this flag is what enables it | https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/configure-tunnels/origin-parameters/#access |

### Managed OAuth and MCP-specific Access support

| Fact | Source |
|---|---|
| **Managed OAuth** turns a self-hosted Access app into a standard OAuth 2.0 authorization server: non-browser clients get `401` + `WWW-Authenticate` (instead of a `302` login redirect), discover `/.well-known/oauth-authorization-server` (RFC 8414/9728), and complete a PKCE flow; prerequisite: an RFC 8707-capable client. Access token lifetime default 15 min, refresh re-evaluates policies | https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/managed-oauth/ |
| The token the client holds is **opaque** (`oauth:…`), not the JWT; the origin still sees the normal `Cf-Access-Jwt-Assertion` JWT, so no origin change beyond JWT validation. Do **not** enable Managed OAuth if DuskRouter serves its **own** OAuth/`WWW-Authenticate` — it replaces that 401 behaviour | https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/managed-oauth/ |
| Device Authorization Grant (RFC 8628) added 2026-12-18 for CLI-over-SSH/container sign-in without a callback port; policies still evaluate the approving browser's device/IP | https://developers.cloudflare.com/cloudflare-one/changelog/access/ and https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/managed-oauth/#device-authorization-grant |
| **MCP server apps:** Managed OAuth is available on MCP-server Access apps/portals; the MCP server **must validate the Access JWT**. Explicitly: do not enable it for third-party MCP code that already runs its own OAuth and cannot validate Access JWTs — use that server's own flow instead | https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/managed-oauth/#enable-managed-oauth-on-mcp-server-application and https://developers.cloudflare.com/cloudflare-one/access-controls/ai-controls/secure-mcp-servers/ |
| **MCP server portals** (beta, all plans, 2025-08-26): one Access-protected endpoint fanning out to many MCP servers, per-tool curation, per-tool-call logging; Access professional guidance positions OAuth-over-service-accounts for agent attribution/audit | https://developers.cloudflare.com/cloudflare-one/changelog/access/ , https://developers.cloudflare.com/cloudflare-one/access-controls/ai-controls/secure-mcp-servers/ , https://blog.cloudflare.com/managed-oauth-for-access/ |

Fit for DuskRouter: portals/Managed OAuth solve *many servers, many
humans*. For one self-hosted router they add a browser consent flow
and an origin JWT obligation while the `/v1` chat provider path still
needs static headers (§4) — more settings, not fewer. Defer.

### WAF / rate limiting on the zone (Free plan)

| Fact | Source |
|---|---|
| Rate-limiting rules exist on Free but are the smallest tier: IP-based counting only, 10 s counting period, 10 s mitigation (Pro/Business/Ent widen periods, characteristics, and rule counts) | https://developers.cloudflare.com/waf/rate-limiting-rules/ |
| Rate-limit counters are eventually consistent (seconds of lag, per-datacenter) — a backstop, not a precise quota; the real per-key limits must live in DuskRouter | https://developers.cloudflare.com/waf/rate-limiting-rules/ |
| Custom WAF rules (Block/Challenge/Skip by expression) are available on all plans in small quotas (Free is the lowest tier, no regex) | https://developers.cloudflare.com/waf/custom-rules/ |
| **UNVERIFIED:** exact Free rule counts (the availability tables fetched were partially garbled) — confirm in Security → WAF before scripting against a number. | https://developers.cloudflare.com/waf/rate-limiting-rules/ |

With Access + a service token in front, WAF/rate-limiting is optional
defense-in-depth (e.g. one IP rate-limit rule on `/v1/*`), not part of
the minimal setup.

---

## 3. Streaming (SSE) through Cloudflare

### Timeout layers — the shorter one wins

| Limit | Value | Source |
|---|---|---|
| Proxy Read Timeout (CDN edge → Tunnel/origin) | **125 s** default; raising it (up to 6000 s) is **Enterprise-only** (Cache Rule or zone API) | https://developers.cloudflare.com/fundamentals/reference/connection-limits/ and https://developers.cloudflare.com/support/troubleshooting/http-status-codes/cloudflare-5xx-errors/error-524/ |
| Error 524 semantics | Cloudflare connected to the origin but the origin "did not provide an HTTP response" within the Proxy Read Timeout; also used for the 30 s Proxy Write Timeout | https://developers.cloudflare.com/support/troubleshooting/http-status-codes/cloudflare-5xx-errors/error-524/ |
| Proxy Write Timeout | 30 s, **not configurable** | https://developers.cloudflare.com/fundamentals/reference/connection-limits/ |
| Proxy Idle Timeout (edge → origin) | 900 s listed separately from Proxy Read Timeout | https://developers.cloudflare.com/fundamentals/reference/connection-limits/ |
| Tunnel-layer origin params (cloudflared → origin) | `connectTimeout` 30 s, `tlsTimeout` 10 s, `tcpKeepAlive` 30 s, `keepAliveTimeout` 1m30s; for published apps **both** CDN and Tunnel layers apply and the shorter wins | https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/configure-tunnels/origin-parameters/ |
| TCP establishment / request-ack (edge → origin) | 19 s / 90 s (errors 522) | https://developers.cloudflare.com/fundamentals/reference/connection-limits/ |
| Request body (upload) size | Free/Pro 100 MB, Business 200 MB, Enterprise up to 5 GB — above DuskRouter's planned 32 MiB pre-auth cap, so Cloudflare is not the binding limit | https://developers.cloudflare.com/cache/concepts/default-cache-behavior/#upload-limits |

### What this means for DuskRouter's SSE

- **First byte ≤ 125 s, with margin.** The origin must send HTTP
  headers (and ideally a first SSE event) well inside 125 s on the
  Free plan — a reasoning model that thinks silently for 3 minutes
  before its first token will 524 unless DuskRouter emits something
  first. Recommended: respond headers immediately, flush an initial
  SSE comment/event, then a keepalive comment (`: ping\n\n`) every
  15–30 s while waiting for upstream, and flush every token chunk.
  (The 15–30 s cadence is engineering guidance, not a Cloudflare
  number — it stays inside every timeout above with margin.)
- **UNVERIFIED — per-chunk semantics:** the fetched primary docs do
  not state explicitly whether the 125 s Proxy Read Timeout resets on
  each chunk or only governs time-to-first-response; they list a
  separate 900 s Proxy Idle Timeout. The keepalive guidance above is
  safe under either reading, but the exact reset behaviour should be
  confirmed with a live >125 s-thinking test before promising
  arbitrary-length generations on Free.
- **Buffering/caching:** Cloudflare does not cache non-GET requests
  or HTML/JSON by default, and `text/event-stream` is not a default
  cached extension — POST `/v1/chat/completions` streaming is
  pass-through, not edge-cached
  (https://developers.cloudflare.com/cache/concepts/default-cache-behavior/).
  Set `Cache-Control: no-store` on API/SSE responses anyway.
  **UNVERIFIED:** whether Cloudflare ever buffers/compresses SSE
  bodies in a way that delays chunks, and whether it honours
  `X-Accel-Buffering: no` — no primary statement was fetched; test
  chunk arrival timing through the tunnel.
- **Tunnel config:** leave `disableChunkedEncoding: false` (default)
  so responses stay chunked/streamed; the only reason to change it is
  WSGI-style origins. Defaults for the other origin params are fine
  for a loopback origin
  (https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/configure-tunnels/origin-parameters/#disablechunkedencoding).
- MCP Streamable HTTP has the same shape: POST may answer with an SSE
  stream; the spec itself recommends an immediate priming SSE event
  with an event ID
  (https://modelcontextprotocol.io/specification/2025-11-25/basic/transports),
  which conveniently also satisfies the first-byte budget.

---

## 4. Can OpenCode / OpenChamber send the service-token headers?

**Yes — both, via configured custom headers. No plugin needed.**

### OpenCode (V2 config, 2.x)

Custom OpenAI-compatible provider — provider-level `headers` are
"string-valued HTTP headers added to requests", values support
`{env:NAME}` interpolation (the documented Kong example uses
`"Authorization": "Bearer {env:KONG_TOKEN}"` in `headers`)
(https://opencode.ai/docs/providers/#requests ,
https://opencode.ai/docs/providers/#kong-ai-gateway):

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
        "CF-Access-Client-Id": "{env:CF_ACCESS_CLIENT_ID}",
        "CF-Access-Client-Secret": "{env:CF_ACCESS_CLIENT_SECRET}"
      },
      "models": { "<model-id>": { "name": "<Model name>" } }
    }
  }
}
```

Remote MCP server — `headers` on the server object, `oauth: false`
for header-credential servers
(https://opencode.ai/docs/mcp-servers/#remote):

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
          "CF-Access-Client-Id": "{env:CF_ACCESS_CLIENT_ID}",
          "CF-Access-Client-Secret": "{env:CF_ACCESS_CLIENT_SECRET}",
          "Authorization": "Bearer {env:DUSKROUTER_API_KEY}"
        }
      }
    }
  }
}
```

Notes: `opencode mcp add … --header 'NAME={env:VAR}'` writes the same
shape (https://opencode.ai/docs/mcp-servers/#remote). **UNVERIFIED:**
`{env:…}` interpolation inside arbitrary `headers` values is
documented for provider headers via the Kong example; the identical
use on MCP `headers` follows the documented MCP example
(`"Authorization": "Bearer {env:MCP_API_KEY}"`). A live
`CF-Access-Client-Id` round-trip was not tested in this research.
Also unverified: whether the openai-compatible provider package
would drive an OAuth/Managed-OAuth flow for `/v1` (identity support
is documented per-provider for Azure/Kong/Bifrost/LiteLLM, not
generically) — another reason the recommendation uses static
service-token headers for `/v1`.

### OpenChamber

| Surface | Evidence | Source |
|---|---|---|
| Custom provider: choose **Custom provider**, enter provider ID, base URL, API key (or `{env:VAR}`), ≥1 model; "Optionally add request headers" | Settings → Providers flow | https://docs.openchamber.dev/providers/#custom--other-providers |
| Remote MCP: choose type **remote**, "give the URL and any headers it needs (for example an auth token)" | Settings → MCP flow | https://docs.openchamber.dev/mcp/#add-a-server |
| Provider sign-ins are stored by OpenCode, shared with the CLI — OpenChamber writes OpenCode config | — | https://docs.openchamber.dev/providers/#where-your-sign-ins-live |

**UNVERIFIED:** OpenChamber's docs describe UI fields only; the exact
JSON it persists (and whether it preserves `oauth: false` semantics
for a header-authed remote MCP server) was not documented in the
fetched pages. Verify once in the UI; expected shape is the OpenCode
config above.

---

## 5. Recommendation — smallest secure setup

### Shape (one hostname, two Access apps, one service token)

```
OpenCode/OpenChamber ──HTTPS──▶ Cloudflare edge ──Access──▶ Tunnel ──▶ cloudflared ──▶ http://127.0.0.1:4141 DuskRouter
   headers: CF-Access-* + Authorization: Bearer sk-dkr-…        (GUI browser: Access login instead)
```

| Piece | Setting | Count |
|---|---|---|
| Tunnel | 1 published hostname `router.example.com` → `http://127.0.0.1:4141`; defaults elsewhere; **Protect Access on** | 1 route |
| Access app A (GUI) | destination `router.example.com/` (or `/api/*` + `/`); Allow policy: your email / IdP group (one-time PIN is enough for one user) | 1 app, 1 policy |
| Access app B (API/MCP) | destinations `router.example.com/v1/*`, `router.example.com/mcp`; **Service Auth** policy: Include = the one service token | 1 app, 1 policy |
| Service token | 1 token (`duskrouter-clients`, long duration e.g. 8760h), Client ID/Secret → client env vars | 1 secret pair |
| Clients | env `CF_ACCESS_CLIENT_ID`, `CF_ACCESS_CLIENT_SECRET`, `DUSKROUTER_API_KEY`; headers per §4 | 3 env vars |
| Optional later | 1 zone rate-limit rule on `/v1/*`; Managed OAuth for `/mcp` if per-user MCP identity is ever needed | 0 now |

### What DuskRouter must implement (small, mostly already planned)

1. **Keep its own Bearer key** on `/v1`+`/mcp` with the planned
   per-key profiles/permissions (master/chat/viewer). Cloudflare is
   the outer gate, DuskRouter authorization stays authoritative —
   this also preserves LAN-only operation unchanged.
2. **MCP host/Origin checks:** add the tunnel hostname to the
   `rmcp` allowed-hosts list (one config value); keep the spec
   Origin→403 behaviour (§1).
3. **SSE discipline (§3):** immediate headers + priming event, flush
   per chunk, `: ping` keepalive every 15–30 s while upstream thinks,
   `Cache-Control: no-store`. Works for both `/v1` streaming and
   `/mcp` SSE.
4. **JWT handling — pick the zero-code layer:** rely on cloudflared
   **Protect Access** (§2) so DuskRouter needs *no* JWT code for
   v1. Record as a follow-up (defense in depth) an optional
   middleware validating `Cf-Access-Jwt-Assertion` (JWKS by `kid`,
   `iss`/`aud`/`exp` checks) enabled by two env vars
   (`CF_ACCESS_TEAM_DOMAIN`, `CF_ACCESS_AUD`) — necessary only if the
   origin port is ever reachable by anything except cloudflared and
   trusted LAN clients, because Protect Access does not cover direct
   LAN connections to the same port.
5. **Never log** `Authorization` or `CF-Access-Client-Secret`
   values; if JWT validation is added, log `common_name`/`sub` only.
6. **Do not** implement an OAuth authorization server or RFC 9728
   metadata in DuskRouter for this setup (spec-optional, §1);
   clients run with `oauth: false` + headers (§4).

### What is configured in Cloudflare (and only there)

1. Tunnel route (above) + Protect Access with team name + both app
   AUD tags.
2. Two Access applications + two policies (above); **no Bypass /
   public-path overrides** except a deliberate `/health` if wanted.
3. One service token; store the secret only in client env (it is
   shown once — losing it means rotating, per §2).
4. DNS stays proxied via the tunnel route (automatic in full setup).
5. Optional: one Free-tier WAF rate-limit rule on `/v1/*` as a
   backstop (origin per-key limits remain authoritative).

### Explicitly not recommended now

- **Managed OAuth / MCP portal as the primary path:** solves
  multi-human attribution, but adds browser-consent config and still
  leaves `/v1` needing static headers; revisit if several people
  share one DuskRouter (§2).
- **Single-header (`Authorization` JSON) service-token mode:**
  collides with DuskRouter's Bearer channel (§2).
- **Exposing the origin port directly / `0.0.0.0` bind for tunnel
  use:** tunnel to loopback; LAN bind only remains a conscious LAN
  trust decision, and Protect Access does not protect that path.

### Unverified / must test live before relying on it

1. Free-plan seat count and exact WAF/rate-limit quotas (§2).
2. Whether the 125 s Proxy Read Timeout resets per SSE chunk, and
   chunk-delay/buffering behaviour through the tunnel (§3) — test
   with a deliberately slow upstream.
3. `{env:…}` interpolation for `CF-Access-*` headers end-to-end in
   the installed OpenCode 2.6.x and OpenChamber UI persistence
   (§4).
4. MCP 2026-07-28 revision auth/session changes (§1).

---

## Sources

- MCP specification (transports, authorization, security best practices): https://modelcontextprotocol.io/specification/2025-11-25/basic/transports · https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization · https://modelcontextprotocol.io/specification/2025-11-25/basic/security_best_practices
- Cloudflare Access / Tunnel / WAF docs: https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/self-hosted-public-app/ · https://developers.cloudflare.com/cloudflare-one/access-controls/policies/ · https://developers.cloudflare.com/cloudflare-one/access-controls/service-credentials/service-tokens/ · https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/authorization-cookie/validating-json/ · https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/authorization-cookie/application-token/ · https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/managed-oauth/ · https://developers.cloudflare.com/cloudflare-one/access-controls/ai-controls/secure-mcp-servers/ · https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/configure-tunnels/origin-parameters/ · https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/routing-to-tunnel/ · https://developers.cloudflare.com/cloudflare-one/changelog/access/
- Cloudflare limits/streaming: https://developers.cloudflare.com/fundamentals/reference/connection-limits/ · https://developers.cloudflare.com/support/troubleshooting/http-status-codes/cloudflare-5xx-errors/error-524/ · https://developers.cloudflare.com/cache/concepts/default-cache-behavior/ · https://developers.cloudflare.com/waf/rate-limiting-rules/ · https://developers.cloudflare.com/waf/custom-rules/
- OpenCode / OpenChamber client config: https://opencode.ai/docs/providers/ · https://opencode.ai/docs/mcp-servers/ · https://docs.openchamber.dev/providers/ · https://docs.openchamber.dev/mcp/
