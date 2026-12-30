# DR8 — Rust technology stack for DuskRouter (2026-12-23)

Scope: DuskRouter is a small single-user LLM router — Rust, one Docker container, OpenAI-compatible endpoint in, streaming passthrough to OpenAI-style / Anthropic Messages / (maybe) OpenAI Responses upstreams, a JEV classifier call picks the model, SQLite state, built-in dark warm GUI that must work in iOS Safari / Add-to-Home-Screen. This note fixes the stack (versions verified online 2026-12-23, US Eastern) for items 1–7 of the brief. No code was written; every number below is either cited or marked **unverified**.

**User decisions baked in:** (a) phone access default = **LAN bind + password login** (loopback-only remains a config option); (b) this report ~3,200 words, tables. Tailscale Serve is documented in §4 as the HTTPS alternative.

## Stack at a glance (recommended)

| Layer | Choice (current version, 2026-12-23) | Why |
|---|---|---|
| Runtime | Rust stable **1.100.1** (2026-11-25), tokio 1.55.0 | Current stable; musl static target |
| Server | axum 0.8.9 + hyper 1.13.1 + tower-http 0.7.1 | `Body::from_stream` pulls SSE with backpressure, no buffering |
| Client | reqwest 0.13.5 (`stream` feature), rustls 0.23.49 + aws-lc-rs 1.20.0 | Default TLS is rustls/platform-verifier in 0.13; `bytes_stream()` for chunk tap |
| JSON | serde 1.0.230 / serde_json 1.0.157 (Value-level passthrough) | Copy-once request rewrite; zero-copy chunk tap |
| Storage | rusqlite 0.44.0 (`bundled`), dedicated writer thread | Smallest/static; sqlx 0.9.1 rejected, see §3 |
| Config | TOML via toml 1.2.3 + toml_edit 0.25.22, polled reload, arc-swap 1.9.5 | Comment-preserving GUI edits; hot swap |
| Secrets | Mounted files (`/run/secrets/*`), argon2 0.6.0 for GUI password | No OS keyring exists inside a container |
| GUI | Server-rendered (askama 0.16.1) + htmx 2.0.11 + tiny vanilla JS, embedded with rust-embed 8.14.0 | ~18 KB gz JS, no Node build, works on old iOS |
| Live updates | One multiplexed SSE stream (`GET /api/events`) | HTTP/1.1 allows ~6 conns/origin; keep to 1 |
| Image | musl static + `distroless/static` (or scratch) + ca-certificates or webpki-roots 1.0.12 | Target ≤25 MB compressed (unverified until built) |
| Allocator | mimalloc 3.7.3 (global allocator) | musl's default malloc is slow under threads |

## 1. HTTP server/client and zero-buffer SSE passthrough

**Crates.** Server: axum 0.8.9 / hyper 1.13.1 / hyper-util 0.1.22 / tower 0.5.3 / tower-http 0.7.1 / tokio 1.55.0. Client: reqwest 0.13.5 with the `stream` feature, or hyper-util legacy client + hyper-rustls 0.27.11 if you want direct `http_body` plumbing. reqwest 0.13 made rustls the default TLS backend (crypto provider aws-lc-rs) and uses `rustls-platform-verifier` for roots by default — per its CHANGELOG, the old `rustls-tls`/`webpki-roots` features were removed in favour of `tls_certs_only(...)`. (https://github.com/seanmonstar/reqwest/blob/master/CHANGELOG.md)

**The pattern (streaming, passthrough):**

1. Buffer the *request* body with a hard cap (e.g. 32 MiB, same constant agentgateway uses) and parse it as `serde_json::Value` once — needed to rewrite `model`, set `stream:true`, and inject `"stream_options":{"include_usage":true}` for OpenAI-chat upstreams (usage otherwise never appears in the stream). Re-serialize; this is one copy of the request, acceptable for a single user.
2. Send upstream with reqwest. No total timeout (streams run long); `connect_timeout` ~5 s; `read_timeout` ~60–120 s as a per-read stall detector (reset on every chunk). Do **not** enable reqwest gzip/brotli features for the passthrough client — decompression would buffer; send `Accept-Encoding: identity` if the upstream insists (features are opt-in in 0.13, so just don't enable them).
3. **Pre-first-byte failover:** don't return the response to the client yet. Peek the first chunk(s) of the upstream body stream: commit (return `Body::from_stream(...)` with 200 + headers, then forward the peeked chunk first) only after the first meaningful content chunk arrives, or the stream ends cleanly. If the upstream returns non-2xx, resets, or errors before any content chunk, discard and try the next candidate — the client has seen nothing, so the switch is invisible. Trade-off: waiting for the first token adds the upstream's TTFT to *commit* time but nothing to perceived latency, since the client would wait for the first token anyway. Non-streaming requests: buffer the whole body (bounded), check status, then return — failover is trivially safe.
4. **Zero-copy tap:** wrap `response.bytes_stream()` with `StreamExt::map_ok(|chunk| { tap.on_chunk(&chunk); chunk })` and hand it to axum `Body::from_stream` (docs.rs axum 0.8.9 lists `from_stream` / `into_data_stream`). `Bytes` is refcounted, so the tap reads the same allocation the client receives — no copy, no buffer. Hyper pulls chunk-by-chunk, giving natural backpressure: a slow client stops the upstream read, nothing accumulates in RAM. Do not put tower-http `CompressionLayer` on these routes — it buffers.
5. **Tap parsing:** chunks split SSE events arbitrarily, so keep a small leftover buffer and only scan complete lines for `data:` payloads containing `"usage"`. Three dialects to recognize:
   - OpenAI chat (with `include_usage` injected): final chunk with `"usage":{...}` and empty `choices`.
   - Anthropic Messages: `message_start` carries `input_tokens`; `message_delta` carries cumulative `output_tokens` — take the last pair, don't extend the Anthropic compat layer for this.
   - OpenAI Responses: usage rides on the `response.completed` event (https://developers.openai.com/api/docs/guides/streaming-responses).
   Hand-roll this (~100 lines) rather than depending on eventsource-stream 0.2.3 (last release 2022) or sse-stream 0.3.0 — the tap only needs substring checks, not a full SSE parser.
6. **Client disconnect:** dropping the response body drops the mapped stream, which drops the reqwest body and closes the upstream connection. Keep last-seen usage in a small guard struct; on drop, `try_send` the partial record to the SQLite writer channel (never block, never await in `Drop`) with `interrupted=true`.
7. **TCP_NODELAY:** reqwest enables it by default on its sockets (verified in docs.rs 0.13.5 `ClientBuilder::tcp_nodelay`, "Default is true"). For the axum server side, set it explicitly on the listener at build time and verify — Nagle + delayed-ACK can add up to ~40 ms stalls on tiny SSE chunks (standard TCP behaviour; **unverified** for hyper specifically).

## 2. Protocol translation vs pure passthrough

| Inbound ↓ / Upstream → | OpenAI-style | Anthropic Messages | OpenAI Responses |
|---|---|---|---|
| OpenAI chat | **Pure passthrough** | Translate (chat→Messages) | Translate (chat→Responses) or avoid |
| Anthropic Messages | Translate (Messages→chat) | **Pure passthrough** | Translate (or avoid) |
| OpenAI Responses | Translate (Responses→chat) | Translate (or avoid) | **Pure passthrough** |

Pure passthrough still touches two fields: `model` rewrite, and `include_usage` injection (chat) — plus auth header swap. Everything else is forwarded as-is. The user's existing LiteLLM on Unraid already exposes all three dialects, so in the common case DuskRouter never translates at all.

**Language options for when translation is needed:**

| Option | What it is | Verdict |
|---|---|---|
| Own thin translators (serde_json + `#[serde(flatten)] rest` for unknown fields) | Pattern taken from agentgateway's `crates/agentgateway/src/llm/` (Apache-2.0): parse known fields, carry the rest untouched | **Recommended.** Keeps unknown/future fields intact instead of dropping them — the failure mode of typed SDK mappers |
| `anyllm_translate` 0.17.0 (crates.io) | Pure Anthropic↔OpenAI-chat translation layer (same author as anyllm-proxy) | Viable shortcut for the two main dialects; single-maintainer, check test coverage before trusting |
| `llm-bridge-core` 0.5.0 | Anthropic↔OpenAI transform library | Same caution; tiny ecosystem |
| `async-openai` 0.43.0 / `anthropic` 0.5.0 | Typed client SDKs | Wrong shape: they own the request lifecycle; DuskRouter needs surgical field edits, not SDK calls |
| `genai` 0.7.7 / `rig-core` 0.47.2 | Multi-provider normalization frameworks | Rewrites everything into their own types — destroys passthrough fidelity; also heavy |
| Plano's `hermesllm` (in-tree, not on crates.io) | Full translator incl. Responses/Bedrock (Apache-2.0) | Best reference implementation; vendoring drags in a large tree |

Two hard facts shaping this: Anthropic's OpenAI-compatibility endpoint is explicitly "not production-ready", ignores many fields (strict tool schemas, `reasoning_effort`, prompt caching unsupported, **no Responses endpoint**) — verified on platform.claude.com/docs (https://platform.claude.com/docs/en/api/openai-sdk). So routing chat→Anthropic-*native* via a translator beats chat→Anthropic-compat-endpoint passthrough. And Responses↔anything translation is the messy corner (item trees, `previous_response_id` chaining): **v1 does not translate Responses** — pass Responses through natively or don't route that upstream from a chat client. (Streaming usage per dialect is in §1 step 5.)

## 3. Storage, config, secrets

| Concern | Choice | Rejected alternatives |
|---|---|---|
| Usage/state store | **rusqlite 0.44.0** with `bundled` (libsqlite3-sys 0.41.0 compiles SQLite in — static, musl-friendly), WAL mode, `busy_timeout`, `synchronous=NORMAL`, behind a dedicated writer thread fed by an mpsc channel (or tokio-rusqlite 0.11.0) | sqlx 0.9.1: compile-time-checked queries need `DATABASE_URL` at build time, much bigger dep tree — pointless for one embedded DB. Flat JSONL: fine for a log, painful for rollups/debug |
| Schema (sketch) | `requests(id, ts, client_model, served_model, upstream, in_tokens, out_tokens, cached_tokens, ttfb_ms, total_ms, status, error)` + `router_state` kv | — |
| Config format | **TOML** file in the data volume; `toml_edit` 0.25.22 so GUI saves preserve comments/order | YAML: serde_yaml is deprecated (0.9.34+deprecated); JSON: no comments, hostile to hand-edits |
| Hot reload | Poll mtime+size every 1–2 s (or notify 9.0.1 with its polling backend), parse+validate, swap via arc-swap `ArcSwap<AppConfig>`; on validation error keep serving the old config and surface the error in the GUI | notify/inotify alone: file-change events do **not** propagate from a Windows filesystem into a Docker Desktop container (Docker docs) — polling is the portable answer for a bind-mounted config |
| Secrets at rest | Provider keys as **mounted files** (`/run/secrets/openai_key` etc., compose `secrets:`), read at startup; GUI password stored as argon2 0.6.0 hash in SQLite | `keyring` 4.2.0 needs a desktop secret service (D-Bus) that doesn't exist in a container. Env vars work but leak via `docker inspect`. Encrypting keys in SQLite (chacha20poly1305 0.11.0 / age 0.13.0) with the master key also inside the same volume only protects against a copied DB file — offer it later if the GUI must manage keys, with that caveat stated |

Data directory must live on a **named Docker volume**, not a Windows bind mount: SQLite WAL mode uses shared-memory (`-shm`) coordination and sqlite.org states WAL does not work over network filesystems (https://www.sqlite.org/wal.html). A bind mount from Windows through Docker Desktop's file sharing is exactly that risk class (**unverified** that it actually breaks on current Docker Desktop — named volume simply removes the question, and is much faster).

## 4. GUI: five options compared

| Option | JS/WASM payload | Build complexity | iOS Safari floor | Verdict |
|---|---|---|---|---|
| **Server-rendered + htmx 2.0.11** (+ htmx-ext-sse 2.2.4) | htmx ≈18 KB gz (bundlephobia 61.6 KB min / 18.2 KB gz); htmx.org ships 4.0.2 betas in the npm `next` tag — stay on 2.x stable | None for JS (one script tag); templates via askama 0.16.1 (compile-time) or maud 0.28.0 | Works in very old Safari/WebKit (no modern syntax required) | **Recommended.** Forms and tables are server HTML; only live counters need JS |
| Vanilla JS (own code) | ~0 KB deps; typically 2–5 KB for an SSE dashboard | None — ES modules served as-is | Same as htmx | Fallback/complement: hand-rolled EventSource + DOM patching is ~50 lines and removes the htmx dependency entirely if preferred |
| Preact 11.3.0 (+ @preact/signals 2.12.0) | 5.0 KB gz + 4.3 KB gz signals (bundlephobia) | Needs Vite 8.4.5 + preset-vite, JSX transform, Node toolchain in the Docker build | Vite 8's default target `baseline-widely-available` = Safari/iOS **16.4+** (vite.dev) | Fine, but pays a Node build for a config GUI that is mostly forms |
| Svelte 5.63.0 | Small runtime; exact gz **unverified** (bundlephobia timed out twice) | Vite + compiler; runes/`$effect` model | Modern browsers; compiled output targets ES2020-ish (verify at pin time) | Capable, but same Node-build cost as Preact with a steeper API |
| Leptos 0.8.23 (CSR/WASM) | WASM bundle typically hundreds of KB–MB+ (**unverified** — not measured) | wasm-bindgen + Trunk/wasm-pack, separate wasm32 compile, hydration modes | WebAssembly support is broad but older iPads/iPhones lag | Rejected: largest payload + build complexity for zero user benefit here |

**Recommendation:** server-rendered HTML fragments (askama) + htmx for forms/navigation + a small vanilla-JS module for the one live SSE dashboard (and maybe uPlot 1.6.32, 22 KB gz, only if charts earn their weight). No-JS fallback comes free for every form. This also sidesteps the iOS-version lottery: a server-rendered page works on iOS 14-era phones, while every JS-framework option silently drops them.

**Embedding assets:** rust-embed 8.14.0 (`#[derive(RustEmbed)] #[folder="ui/"]` — embedded in release builds, read from disk in debug) or include_dir 0.7.4 / `include_str!` for a single file. Serve with explicit `Content-Type`, long-cache only for fingerprinted assets, `ETag`/`Cache-Control: no-cache` for HTML. Precompress at build (brotli) if you want it — keep it simple first.

**Live updates:** one `GET /api/events` SSE endpoint (axum `Sse` + `tokio::sync::broadcast`), events named (`usage`, `health`, `config`) or a single JSON envelope. Browsers cap HTTP/1.1 at ~6 connections per origin, so exactly one long-lived EventSource. Reconnect handling: native EventSource retries automatically; add `visibilitychange` → close/reopen to drop zombie sockets after the phone sleeps, and tolerate Last-Event-ID resume if you stamp IDs.

**iOS / Add-to-Home-Screen and the LAN decision.** Since iOS 26, *every* site added to the Home Screen opens as a web app by default (WebKit blog, https://webkit.org/blog/17333/webkit-features-in-safari-26-0/) — so a manifest is no longer required for standalone mode, but still ship one plus `apple-touch-icon`, `theme-color`, and `viewport-fit=cover` with safe-area padding for looks. Backgrounded web apps suspend timers and may drop the SSE socket; the reconnect-on-foreground pattern above covers it.

What plain HTTP on a LAN IP costs (secure-context APIs per MDN's Secure Contexts page, https://developer.mozilla.org/en-US/docs/Web/Security/Secure_Contexts — 127.0.0.1/localhost and HTTPS origins are trusted; a LAN IP over HTTP is not): **service workers** (no offline cache, no PWA installability quirks beyond the home-screen shortcut), **Web Push/Notifications**, **`navigator.clipboard.writeText`** (copy buttons break — fall back to select-and-copy), getUserMedia, WebAuthn. Pages, forms, fetch, and EventSource all work fine over HTTP. The password also travels in cleartext on Wi-Fi. That's the accepted v1 trade-off under **LAN bind + auth**: bind the container port explicitly to the PC's LAN IP in compose (`"192.168.2.x:8080:8080"`), require the GUI password before any admin capability, HttpOnly+SameSite=Strict session cookie (no `Secure` flag possible over HTTP), and validate `Host`/`Origin` on mutating requests (DNS-rebinding/CSRF hygiene for a LAN-exposed admin UI). **Tailscale Serve** (or any HTTPS terminator) in front of the same container restores all secure-context features with a valid cert — document it as the upgrade path, don't build it in.

## 5. Docker: base image, size, healthcheck, Windows notes

| Option | Compressed size (measured 2026-12-23 unless noted) | Notes |
|---|---|---|
| scratch / distroless-static + musl static binary | Base ~2 MB (typical; **unverified** — Docker Hub rate-limited distroless pulls during research, HTTP 401) | Needs roots: copy `ca-certificates.crt` in, or use webpki-roots with reqwest `tls_certs_only`. No shell → binary-subcommand healthcheck |
| alpine:latest (3.7 MiB, registry-verified) | + binary | Has a shell and ca-certificates; musl comes free; slightly larger attack surface than scratch |
| debian:trixie-slim (28.5 MiB, registry-verified) | + binary | Only needed if a dep refuses musl — none of the chosen crates do |
| Reference images: GoModel 19.9 MiB · Helicone ai-gateway 41.9 MiB · Bifrost 126.0 MiB · Plano 139.4 MiB (all amd64, registry-verified) | — | DuskRouter target: **≤25 MB total** with strip + LTO + `panic=abort` + opt-level "z"/"s" (**unverified** until first build) |

Build: two-stage with cargo-chef 0.1.79 for layer caching (cook deps once, build app fast), `--target x86_64-unknown-linux-musl`, mimalloc as global allocator (musl malloc is notably slow multithreaded). Run as non-root (uid 65532) with the data volume writable by that uid.

**Healthcheck:** distroless/scratch has no shell or curl, so `HEALTHCHECK CMD ["/duskrouter", "healthcheck"]` where the binary itself GETs loopback `/healthz` and exits 0/1 (30 s interval, 3 s timeout, 3 retries, 5 s start-period gives a sane default).

**Docker Desktop on Windows (the user's host):**

| Topic | Fact | Action |
|---|---|---|
| Reaching LAN hosts from the container (classifier 192.168.2.12:8081, LiteLLM on Unraid 192.168.2.11) | Default bridge NAT allows outbound to LAN IPs; `host.docker.internal` resolves to the host gateway (Docker docs) | Use LAN IPs directly; don't rely on `.local` mDNS names inside the container (WSL2 DNS generally doesn't resolve them — **unverified** on the user's exact setup) |
| Reaching the container from the phone | Published ports are bound on the host; Docker Desktop's internal publishing has changed across versions | Don't trust defaults: pin the bind explicitly in compose to the LAN IP (or 127.0.0.1 for loopback-only mode) and verify from the phone once |
| Host networking | Supported on Docker Desktop ≥4.34, opt-in (Settings → Resources → Network), Linux containers only, layer-4 only, incompatible with Enhanced Container Isolation (https://docs.docker.com/engine/network/drivers/host/) | Not needed for DuskRouter; publishing ports is simpler |
| File events | inotify events do not cross from the Windows filesystem (Docker WSL best-practices docs) | Named volume for data + polling config reload (§3) |
| Autostart | Docker Desktop has a "Start Docker Desktop when you sign in" setting (https://docs.docker.com/desktop/settings-and-maintenance/settings/); containers use `restart: unless-stopped` | Both on → router returns after reboot+login. If the PC reboots without anyone logging in, Docker Desktop won't run — true of any Desktop-based setup, noted not solved |
| Idle RAM honesty | WSL2's VM reserves ~1–2 GB regardless of container size | Container RSS targets (§7) are about the container; the VM overhead is a Docker Desktop constant outside DuskRouter's control |

## 6. Existing Rust (and notable Go/Python) gateways — fork or learn?

Verified against GitHub/registry APIs on 2026-12-23.

| Project | Language / licence | Status (2026-12-23) | Verdict |
|---|---|---|---|
| **TensorZero** (tensorzero/tensorzero) | Rust, Apache-2.0 | **Archived June 2026** after the company wound down; last release 2026.6.0 (2026-06-04), repo read-only | Learn only. Was the category leader; dead code, no security fixes |
| **Helicone ai-gateway** | Rust, **GPL-3.0** (relicensed from Apache-2.0, Nov 2025) | Last push 2025-11-21, beta releases Jul 2025; Helicone acquired by Mintlify (2026-03-03) and put in maintenance mode | Learn only — GPL-3.0 contaminates a permissively-licensed fork; also stale |
| **Plano** (katanemo/plano, ex-archgw) | Rust, Apache-2.0 | Active (0.4.40, 2026-11-30); Katanemo acquired by DigitalOcean (2026-04-02, PR). Envoy-based, 139 MB image | Learn: its in-tree `hermesllm` translator is the best cross-dialect reference. Don't fork — enormous surface (Envoy, orchestration, guardrails) |
| **agentgateway** (agentgateway/agentgateway) | Rust, Apache-2.0 | Very active (v1.8.1 2026-12-01; pushed 2026-12-23). LLM+MCP+A2A gateway | Learn/borrow patterns: `crates/agentgateway/src/llm/mod.rs` passthrough-with-`rest` parsing and `model_transform.rs` are directly reusable ideas. Don't fork (XDS, mTLS, policy engine…) |
| **crabllm** (crabtalk/crabllm) | Rust, MIT | Small/young (v0.0.12, 2026-04-01; ★10). Publishes competitive benchmarks | Closest spiritual sibling — study its route/auth shape and bench harness. Too immature/small to adopt as foundation |
| **GoModel** (ENTERPILOT/GoModel) | Go, MIT | Active (v0.2.14, 2026-12-16), 19.9 MiB image | Learn (dashboard UX, packaging). Wrong language — and the whole point is a Rust binary |
| **Bifrost** (maximhq/bifrost) | Go, Apache-2.0 | Active; claims 11 µs added latency @5k RPS; 126 MiB image | Learn (perf discipline, provider matrix). Not Rust |
| **LiteLLM** (BerriAI/litellm) | Python (Rust core in progress), MIT | Active; claims 8 ms p95 @1k RPS. User's existing Unraid deployment — stays in place | Learn (dialect coverage, provider quirks). Not the deliverable |
| traceloop/hub, Noveum/ai-gateway, labiium/routiium, whit3rabbit/anyllm-proxy | Rust, Apache-2.0 / MIT | Small, various activity levels (★9–236), last pushes 2026-09→12 | Skim for ideas only; anyllm-proxy is interesting chiefly as the home of `anyllm_translate` |

**Bottom line:** no existing gateway fits "tiny, single-user, JEV-classifier routing, SQLite, built-in GUI, iOS-friendly" — forking buys a huge dependency surface maintained by someone else's roadmap (or a dead one). Build the thin gateway per §1; steal patterns from agentgateway + hermesllm; benchmark against crabllm's published harness.

## 7. Performance targets and how to benchmark them

Targets are budgets to verify, not measurements (**unverified** — nothing built yet). Anchors: crabllm publishes ≤0.23 ms streaming p50 overhead at 5,000 RPS against a local mock upstream, 37 MB peak RSS (https://github.com/crabtalk/crabllm#benchmarks); Bifrost claims 11 µs added latency at 5k RPS (Go); LiteLLM claims 8 ms p95 at 1k RPS (Python).

| Metric | Target (gateway-added only, excludes classifier + upstream) |
|---|---|
| Added latency to first chunk, streaming | p50 ≤ 0.5 ms · p99 ≤ 3 ms |
| Added per-chunk delay mid-stream | p99 ≤ 1 ms (no buffering — delay must not grow with response length) |
| Idle RSS | ≤ 20 MB |
| RSS under 10 concurrent streams | ≤ 50 MB |
| Image (compressed, amd64) | ≤ 25 MB |

The classifier call is a separate latency bucket (JEV/glide endpoint on 192.168.2.12:8081): measure it, don't hide it inside gateway overhead; consider a timeout→default-model fallback so a slow judge can't stall a request indefinitely.

**Benchmark method:** (1) a mock upstream in axum that emits SSE tokens at a fixed cadence (e.g. 20 chunks × 50 ms); (2) a Rust harness (reqwest) measuring time-to-first-chunk and inter-chunk gaps *direct vs via DuskRouter*, 3 reps, report p50/p95/p99 of the delta; (3) RSS from `/proc/<pid>/status` VmRSS at idle and at 1/10/50 streams (oha 1.17.0 or goose 0.19.3 for load shape; criterion 0.8.2 for the tap parser in isolation); (4) classifier latency: 100 fixed prompts, p50/p95. Run on Linux/WSL2 loopback — Docker Desktop's Windows file sharing and VM scheduling add noise that has nothing to do with the router. Re-run the same harness against crabllm if a sanity anchor is wanted.

## Assumptions, uncertainties, open items

- **Phone access default is LAN bind + auth** per the user (overrides the brief's "on localhost"); loopback-only stays one compose line away. Plain-HTTP costs are listed in §4; Tailscale Serve is the documented HTTPS upgrade.
- Image ≤25 MB and RSS ≤20 MB idle are **targets, unverified** until a first musl build exists. distroless/scratch base sizes are **unverified** (Docker Hub returned 401 during research); alpine 3.7 MiB and debian-slim 28.5 MiB are registry-verified.
- Svelte/Preact exact gz for current majors and Leptos WASM size: **unverified** (bundlephobia timeouts; no builds permitted in this research slice).
- Whether SQLite WAL misbehaves on the user's Docker Desktop bind mounts: **unverified** — named volume sidesteps it.
- hyper/axum server-side TCP_NODELAY default, and Docker Desktop's exact published-port bind behaviour on the user's version: **verify at build/first-run**.
- Rust stable 1.100.1, all crate/npm versions, gateway statuses/licences/acquisitions were queried live from crates.io, npm, GitHub, and Docker Hub registry APIs on 2026-12-23 (US Eastern); they will drift — pin versions in Cargo.lock and re-check before implementation.
