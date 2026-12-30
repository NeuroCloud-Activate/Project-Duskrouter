# DuskRouter addendum — direct model picks + headless Claude token

Date: 2026-12-24. Status: approved spec addendum (implementation not started).

This addendum adds two user-requested features on top of the 2026-12-23 design
(`2026-12-23-duskrouter-design.md`) and the decisions in `duskrouter-decisions.md`:

1. **Direct model picks** — the user can select a concrete model (`<conn>/<model>`)
   directly, not only `Auto` / named routers / role ids. In the user's words:
   "access all populated model groups", not only autorouters.
2. **Headless Claude via a long-term service token** — a connection type
   `claude-token` that authenticates to Anthropic with a one-year OAuth
   setup-token, for headless servers where no browser-interactive Claude Code
   login exists. In the user's words: "super lightweight and efficient, while
   enabling super easy Claude updates. We're just trying [to] hook into it
   reliably."

All file:line citations below were verified against the current tree on
2026-12-24. Anything marked **not evidenced** is an open question for the
implementer/parent, not a fact.

---

## 1. Feature 1 — direct model picks

### 1.1 Today (verified)

- `GET /v1/models` returns `Auto` + named-router slugs + enabled role ids, in
  that order, de-duplicated (`pipeline.rs:320-338`, `picker_model_ids`;
  `proxy.rs:2853-2860`, `get_models` → `model_object` at `proxy.rs:808-815`).
- `POST`ing a raw ref such as `litellm/claude-sonnet-5-6` resolves only as an
  router/slug/role id; otherwise resolution fails and the chat handler returns
  `400 duskrouter_no_capacity` / "unknown or unavailable model"
  (`pipeline.rs:345-388`, `resolve_router`; `proxy.rs:931-959`).
- Two candidate builders exist, with different safety properties:
  - `candidate_from_config` (`pipeline.rs:647-684`) builds config-only
    candidates with **empty `meta`** and `context_window` from
    `duskrouter.contextLimit` (default 256 000), `max_output_tokens` from
    `duskrouter.outputLimit` (default 32 768). These are **not** suitable for
    direct picks (see §1.4).
  - `CatalogService::candidate(conn, model)` (`catalog.rs:525-581`) builds a
    catalog-backed candidate **with meta stamped** (`api`, `apiSource`,
    `apiUnknown`, `eligible`, `shareWeight`, `contextAssumed`, …) plus the
    live share weight. This is the builder the direct branch must use.
- Eligibility is enforced by `failover::candidate_eligible`
  (`failover.rs:229-241`): rejects `meta.eligible == false`,
  `meta.apiUnknown == true`, and catalog-built candidates with `api == None`.
  A catalog row is ineligible when its native API is unknown or unrecognized
  (`catalog.rs:886-893`: known `api` ⇒ eligible; Go rows without a known
  `api` ⇒ `eligible=false`; other kinds fall back to the connection dialect).
- Catalog import skips any row whose id contains `#`
  (`catalog.rs:798-800`, R11). Caps carry `contextAssumed` (`catalog.rs:933`):
  an unknown context window is stored as 128 000 with
  `contextAssumed=true` (`catalog.rs:803-815`). Hidden/deprecated rows are
  recognized by `catalog_hidden_reason` (`gui.rs:1096-1113`) and surfaced
  with `hiddenReason` in the picker view (`gui.rs:1172-1191`).
- `Picker` ids are **static config, not discovery**, in OpenCode 2.6.6:
  the design states "`/api/model` discovery returned empty on 2.6.6 — static
  entries are the only supported picker mechanism"
  (`2026-12-23-duskrouter-design.md:637`). The connect script currently emits
  a single `Auto` model entry with a fixed `limit`
  (`scripts/connect-opencode.ps1:333-363`, `New-DuskrouterBlock`).
- Direct picks must **not** go through the judge/brain. Today the live-engine
  block (`proxy.rs:1057-1370`) runs: analyze → JEV classify when
  `needs_judge_with_pin` says so → adapter `step` (pin/struggle/trial) →
  first pick / aux reorder. Simply returning `role_refs` from
  `resolve_router` does **not** skip any of that (JEV call at
  `proxy.rs:1111-1136`, step at `proxy.rs:1160+`, trial-append in
  `pipeline.rs:552-575`).

### 1.2 Listing (`GET /v1/models`)

After `Auto`, router slugs, and role ids, append **direct ids**:

- Shape: `<conn>/<model>` — **per connection, no dedup by model**. The same
  model on two connections is two distinct ids, because entitlement/plan
  differ per connection (per-connection Go share weights already exist:
  `go_share_weights`, `connections.rs:411-455`). De-duplicate identical
  strings only.
- **v1 scope (reduced for simplicity): config-referenced models only** —
  every model referenced by any router tier, any root `routes` role, or any
  `shareGroups` entry, across the default router and all named routers
  (`RouterCfg.tiers` / `share_groups`, `config.rs:73-79`; `TIER_NAMES` =
  `["SIMPLE","MEDIUM","COMPLEX","REASONING"]`, `config.rs:9`).
  "All catalogued LiteLLM models" is **not** v1: it moves behind the
  `duskrouter.exposeDirectModels` setting — when that setting is enabled
  (see §1.5), catalog models for the **LiteLLM** connection(s) are also
  listed; otherwise not. (Dropping it from v1 entirely is acceptable if the
  parent prefers; either way it must not silently ship as default-on.)
- A direct id is listed only when **all** of these hold for its catalog row:
  the row exists; the connection still exists in current config (the stored
  catalog is not joined against deleted connections — a stale row for a
  removed connection must not be listed); the row is **eligible**
  (`eligible != false`, `apiUnknown != true`, known `api` — same rule as
  `failover::candidate_eligible`); **`opencode_only` is false**
  (`store.rs:209`, set at `catalog.rs:895-899`); the row is **not hidden** /
  disabled / deprecated (`catalog_hidden_reason`, `gui.rs:1096-1113`);
  and the row is **not context-assumed** (`contextAssumed` in caps —
  128 000-assumed rows must not be advertised as real, §1.3).
- Skip any direct id that equals an existing picker id (`Auto`, a slug, a
  role id) or **slugify-collides** with one (`slugify_router_id`,
  `config.rs:136-151`): e.g. a connection literally named `auto` or a slug
  `litellm-claude` must not shadow / be shadowed. The existing dedup keeps
  the first occurrence; Auto/slugs/roles always win.
- **Variants:** the direct id is the bare `<conn>/<model>` (no `#variant`),
  because catalog model ids never contain `#` (`catalog.rs:798-800`) and
  the bare id is the catalog key. A request that includes a `#variant` is
  parsed by the strict parser (§1.4) and the variant is **ignored** for
  direct serving (default effort) — this is specified behavior, not an
  accident. Per-variant ids (`<conn>/<model>#<variant>`) are out of scope
  for v1.
- `GET /v1/models/{id}` must answer the same id set: `get_model_by_id`
  (`proxy.rs:2862-2878`) currently 404s anything that is not a picker id;
  direct ids are added to that check (after URL-decode). With bare ids there
  is no `#` in the path segment, so no new decode risk.

### 1.3 `model_object` (proxy.rs:808-815)

Today: `{id, object, created, owned_by}` — no `name`, no `limit`.
For **direct** entries only, extend the object:

- `name`: the catalog display name when the row carries one, else the model
  id itself. Never invent a name.
- `limit.context` / `limit.output`: the catalog row's **real** values only,
  and only when the row is **not** context-assumed. If `contextAssumed` is
  true, or the output limit is unknown, omit that field (or omit `limit`
  entirely) — the 128 000 default must never be advertised as a real window.
  This is what lets generic OpenAI clients and the connect-script snippet
  (§1.6) show an honest window instead of an assumed one.

`Auto`, slugs, and roles keep today's object unchanged.

### 1.4 Chat resolution

Resolution order in `resolve_router` (`pipeline.rs:345-388`): `Auto` →
named-router slug → root role → **direct branch last**, before the final
`Err`. The direct branch:

1. Parse the requested model with the strict parser
   (`parse_ref`, `lib.rs:83-111`: first `/`, at most one `#`, non-empty
   provider/model; `#default` canonicalises to `None`). A variant, if
   present, is dropped (default effort, §1.2).
2. Look the `(conn, model)` up in the catalog. The connection must exist in
   current config and the row must pass the §1.2 listing predicates
   (eligible, known api, not `opencode_only`, not hidden, **not
   context-assumed**) — re-checked at POST time, because a row can go stale
   between listing and request.
3. On a hit, build candidates **via `CatalogService::candidate(conn, model)`**
   (`catalog.rs:525-581`) for **every** connection serving that exact model,
   each re-checked with `failover::candidate_eligible`
   (`failover.rs:229-241`) before the walk. `candidate_from_config` must
   **not** be used here: its empty meta would resurrect `apiUnknown` rows
   (`pipeline.rs:682`, `meta: Default::default()`).
4. Serve the requested connection **first**. Failover across the other
   connections serving the same model follows the same share-weight order
   the router already uses — gated by the **effective** Go-split switch:
   `effective_share_go_accounts(configured, go_count, serves_same_model)`
   (`connections.rs:312-321`), i.e. configured `duskrouter.shareGoAccounts`
   when present, else on iff ≥2 Go connections serve the model. The core
   expand default is the same direction (absent ⇒ on, `expand.rs:53-70`) —
   so this branch must **honor the effective switch, not hardcode it off**.
   (Note `auto.shareGoAccounts` in the core doc vs `duskrouter.shareGoAccounts`
   in the merged server config, `weight_view.rs:180-194` — read the server
   config location, which is what `effective_share_go_accounts` reads.)
5. **No judge.** `ResolvedRouter` gains an explicit **`is_direct: bool`**
   flag (`pipeline.rs:220-226`). When it is set, the live-engine block in
   `proxy.rs` short-circuits: skip JEV (`needs_judge_with_pin` / classify,
   `proxy.rs:1078-1136`), skip the adapter step/pin/struggle/trial, skip the
   aux/title/compaction reorder (`proxy.rs:1269-1370`), and walk the direct
   candidates in the order above. Title/compaction detection also does not
   apply: a direct pick is an explicit user choice on every turn.
   `role_refs` alone is **not** sufficient for this (see §1.1) — the flag is
   mandatory.
6. Unknown ref (parse failure, no catalog row, ineligible, assumed-context,
   `opencode_only`, hidden) → **today's behavior unchanged**: `400`
   `duskrouter_no_capacity` / "unknown or unavailable model"
   (`proxy.rs:953-959`). No partial success, no fallback to `Auto`.

The per-client budget gate stays where it is (`proxy.rs:861-872`,
`runtime.budget.check_budget`); there is no separate direct handler and no
budget bypass.

### 1.5 Setting: `duskrouter.exposeDirectModels`

- Location: `duskrouter.exposeDirectModels` in the merged config
  (same object as `duskrouter.shareGoAccounts`, `duskrouter.publicHost`, …).
- **Default: on** for config-referenced direct picks (§1.2 v1 scope).
  Setting it to `false` removes every direct id from `GET /v1/models` and
  makes the direct resolution branch refuse (the §1.4 branch is gated on the
  setting — a client that cached an id gets the same `400`, not a silent
  serve). Turning it off must therefore be a real off-switch, not only a
  listing filter.
- The "list all LiteLLM catalog models" expansion (§1.2) is gated by the
  same setting but is **default-off / post-v1**: shipping v1 means
  config-referenced models only.
- Unknown keys inside `duskrouter` are preserved verbatim by the config
  layer today (`config_store.rs:29`), so the key needs no schema migration;
  validation, if added, belongs in `validate_duskrouter_inner`
  (`config_store.rs:813+`) as a boolean-or-absent check.

### 1.6 OpenCode picker reality (BLOCKER — honest scope)

Listing ids in `GET /v1/models` does **not** by itself surface them in
OpenCode: the picker is static-config (`2026-12-23-duskrouter-design.md:637`,
verified §1.1), and `connect-opencode.ps1` writes only the `Auto` entry
(`New-DuskrouterBlock`, `scripts/connect-opencode.ps1:333-363`). Therefore
this feature is only complete in OpenCode when the connect script (and the
matching GUI snippet regeneration, if one exists) emits a per-model entry
for each direct id:

- key: the direct id (`<conn>/<model>`),
- `modelID`: the direct id,
- `name`: per §1.3,
- `limit.context`: `min(catalog context, duskrouter.contextLimit)` — the
  router's own cap wins when smaller; `limit.output`: the catalog output
  limit when known, else the existing 32 768 default the script already
  emits for `Auto`. Context-assumed rows are never emitted (§1.2), so no
  assumed number reaches the picker.
- `capabilities`: mirror the existing `Auto` block shape (tools true,
  text/image input, text output, reasoning supported only when the catalog
  row says so).

**Generic OpenAI-compatible clients** (anything that discovers via
`GET /v1/models`) get direct picks from the endpoint alone — no script
change needed. The acceptance criteria (§3) state this split explicitly so
"works in OpenCode" is never claimed from the endpoint alone.

### 1.7 Security re-verification (required before shipping)

Direct ids widen what any holder of a DuskRouter virtual key can address:
every populated model group becomes directly callable, including models the
user never put in a tier ladder (when the LiteLLM expansion is on). Before
this ships, re-verify, with tests, not by reading:

- **GUI terms / limits are not bypassed**: direct serving still respects
  per-connection and per-key limits the router already enforces (budget
  gate §1.4; per-target context fit). The README's honest-limitations list
  (item 5, `README.md:77` — "Two OpenCode Go accounts limit-splitting …
  Grouping [is] your call") must be re-read against the new direct surface:
  a direct id on a Go connection is a manual pick, the same posture as
  manual selection today; the share-weight failover (§1.4 step 4) must not
  silently become account-splitting when the effective switch is off.
- **LAN exposure unchanged**: direct ids are served only to authenticated
  `/v1/*` callers (existing bearer/key gate, `proxy.rs:861-872`); the
  `GET /v1/models` list itself is behind the same gate as today. No new
  port, no new unauthenticated route.
- **No secret leakage**: `model_object` and errors expose model ids and
  limits only — never keys, connection base URLs that are secret, or upstream
  error bodies verbatim (existing redaction paths stand).

---

## 2. Feature 2 — `claude-token` (headless Claude, one-year setup-token)

### 2.1 User intent and shape

On a headless server there is no interactive `claude` login. The user
creates a long-term token once, on a machine with a browser:

```
claude setup-token        # one-year OAuth token, printed once
```

and pastes it into the DuskRouter GUI. DuskRouter then talks to Anthropic
directly (no per-request process spawn), presenting the identity a real
Claude Code harness presents. "Super lightweight" = no CLI binary in the
router image, no child process per request. "Easy updates" = one pinned
version constant (§2.3), bumped deliberately.

Approach **A** (default): in-router, replicated identity.
Approach **B** (fallback, §2.5): a `claude-sidecar` compose profile running
the real Linux Claude Code CLI. This section is A; §2.5 is B; §2.6 lists the
flip criteria.

### 2.2 Connection kind `claude-token`

- New `ConnectionKind::ClaudeToken` (`connections.rs:16-40` enum;
  `as_str()`/`parse()` alongside `ClaudeBridge` at `connections.rs:57,76`),
  config `type: "claude-token"`. It is **not** an alias for `anthropic` or
  `claude-bridge`: those collapse today (`parse` maps `"anthropic"` →
  `Anthropic`, `"claude-bridge"` → `ClaudeBridge`; unknown → `OpenAiCompat`).
  `claude-token` must round-trip literally, exactly as `claude-bridge` does,
  so validation and the GUI form keep it distinct. (Config type strings are
  not allowlist-validated beyond URL SSRF checks —
  `validate_duskrouter_inner`, `config_store.rs:813-875` — so the new kind
  needs its parse/arm entries, not a validator change; the SSRF URL gate
  still applies to its `baseUrl`.)
- Defaults (`connection_defaults`, `connections.rs:117-179`): base URL
  `https://api.anthropic.com` (same as `Anthropic`, `connections.rs:122`),
  models URL `/v1/models` (same as Anthropic, `connections.rs:149`),
  native dialect `messages` (`default_api`, `connections.rs:92-98` — add the
  kind to the `Anthropic | ClaudeBridge` arm), credential header
  `authorization`. No meter endpoint.
- **Secret storage (only):** the setup-token is stored **only** in
  `secrets.json` under `providerKeys[<connection id>]`, through the existing
  write-only path (`auth.rs:876-904`, `provider_key` / `set_provider_key`;
  GUI never renders the value back, only a `keyHint`, `auth.rs:969-975…`,
  `gui.rs:1532-1542`). It is never written to `config.json`, never logged,
  never echoed in an error or the Activity feed. This matches how every
  other provider key is already handled (`api.rs:199-215`).
- One connection = one subscription token. The GUI form for this kind asks
  for the token in a password field with the guidance in §2.8, not a generic
  "API key" label alone.

### 2.3 Outbound identity (the pinned harness identity)

For `claude-token` targets the router sends, on the Anthropic Messages
request (`POST /v1/messages` on `https://api.anthropic.com`):

| Element | Value |
|---|---|
| Auth | `Authorization: Bearer <setup-token>` (from `secrets.json` only) |
| `anthropic-version` | `2023-06-01` (already forced for Anthropic-dialect targets, `upstream.rs:1130-1136`) |
| `anthropic-beta` | `oauth-2025-04-20,claude-code-20250219` — the **minimal** set; see the pairing gate §2.4 before adding more |
| `User-Agent` | `claude-cli/<pinned>` |
| `x-app` | `cli` — **not evidenced**: current value/mechanics not verified in this repo; implementer confirms against a real CLI capture or live smoke before shipping (open question, §2.9) |
| Billing/system block | `cc_version=<pinned>` as its **own first `system` array block** (constant text, §2.4 step 3) |
| `metadata.user_id` / account / device ids | **omitted entirely** (see §2.4) |

- **One pinned version constant** lives in `connections.rs` (next to
  `ClaudeBridge`'s defaults), e.g. `pub const CLAUDE_TOKEN_CLI_VERSION: &str
  = "<x.y.z>";` — the **only** place the version string appears. The UA, the
  `cc_version=` billing block, and the GUI label all read it. Updating the
  presented CLI version = bump that one constant + rebuild (§2.7).
- **GUI shows it plainly**: the connection form / provider row for a
  `claude-token` connection displays "Claude subscription token — identity
  pinned at `<pinned>`" (plain user-facing copy; no internal ids). This is
  the `keyHint`-style existing pattern (`gui.rs:2594-2612` "Saved (…)").
  A user must be able to see, without reading code, which CLI version
  DuskRouter is presenting.
- No per-request spawn, no CLI binary downloaded or exec'd by the router
  (approach A). The router image stays the distroless static binary
  (`Dockerfile:34-47`); the measured compressed image is ~28.6 MB today
  (`docs/benchmark-report.md:18`) against a ≤30 MB budget — **not** ~7 MB.
  (Brief said "~7 MB"; repo evidence says 28.6 MB compressed / 7.0 MB raw
  inspect size. The spec keeps the honest number: A adds one constant and
  header logic, so image size is unchanged — but nobody should promise
  7 MB.)

### 2.4 The deidentify conflict — required resolution (verified lines)

Today **every** Anthropic-path target is de-identified:

- `is_anthropic_path` (`upstream.rs:852-865`) is true for Anthropic-native
  targets and for `claude-bridge` connections.
- `session_headers(..., deidentify=true)` (`upstream.rs:979-999`) forces
  `ConnectionKind::Anthropic`, discarding the real connection kind — and
  `headers_for_connection` for Anthropic emits **only** our own UA,
  `duskrouter/1.0` (`connections.rs:266-296`, fallback arm).
- `deidentify_body` (`upstream.rs:873-910`) then strips `prompt_cache_key`
  and `x-duskrouter-*` / `x-opencode-*` body keys and scrubs system text
  (`deidentify_system_text`, `upstream.rs:915-929`; binary string-content
  form at `upstream.rs:896-903`).
- Order in `send`: headers first (`upstream.rs:1119-1120`,
  `session_headers` with `deidentify`), bridge secret, then the
  `x-api-key` insertion for Anthropic targets (`upstream.rs:1129-1149`),
  then `deidentify_body` on the body (`upstream.rs:1151-1154`).

For `claude-token` this is wrong in both directions: the forced
`duskrouter/1.0` UA would misidentify the request, and scrubbing is the
wrong tool for a billing block we deliberately insert. Required behavior:

1. **Exclude `claude-token` from the deidentify-forced header path.**
   `is_anthropic_path` (or the `deidentify` flag at `upstream.rs:1119`) must
   return false for `claude-token` **targets that are going out with the
   pinned identity** — i.e. identity handling for this kind is its own
   branch, not the Anthropic deidentify branch. `session_headers` must not
   rewrite a `claude-token` connection to `ConnectionKind::Anthropic`.
   (Step 2 still runs the body scrub — for the user's own system text, not
   for our headers.)
2. **Run `deidentify_body` first** (existing scrub of the caller's system
   text stands — harness self-identification lines and `ses_*` ids are
   still removed), **then insert the billing block** as its **own first
   element** of the `system` array. If `system` is a string, convert to an
   array of two blocks: billing block first, original string as the second
   block's text. If `system` is absent, create the array with just the
   billing block. Never merge/stringify into the first existing block:
   merging would put our constant inside user text (cache-key churn on
   every prompt change) and a later strip pass could drop the rest.
   Position matters: first block, because that is where a real harness
   puts it and where the prompt-cache key is computed from.
3. **The billing block template is a constant; its `cch` is recomputed.**
   The block text follows the shape
   `x-anthropic-billing-header: cc_version=<pinned>; cc_entrypoint=claude-code; cch=<hash>`.
   Only `<pinned>` (the §2.3 constant) and the recomputed `cch` vary; no
   per-request values (timestamps, session ids, request ids) ever enter it.
   `cch` must be **recomputed per request** from the canonical serialization
   by the algorithm in §2.4.1 — it is not itself a constant. Implementer
   must confirm the exact billing-header grammar and the `cch` algorithm
   against a current real CLI capture before shipping (open question §2.9 —
   **the reference implementation for this was not located in this repo
   during spec verification**; `scripts/claude-bridge.mjs` runs the real CLI
   as a child and never constructs these headers).
4. **Omit `metadata.user_id`, account_uuid, and device_id entirely.** No
   `metadata` object is sent for this kind (or only an empty one if the API
   requires the key — verify in the live smoke). Rationale, recorded:
   requests succeed without them; sending them adds cache churn (they vary
   per machine/session) and a small leak surface for zero benefit here.

#### 2.4.1 `cch` hash (implementer-verifiable, do not guess blind)

Acceptance requires the hash to match what Anthropic expects for the exact
bytes sent. The implementer must, before claiming this works: capture one
real CLI request (or use the sidecar/B path to observe one), derive the
canonical serialization (`cc_version`, `cc_entrypoint`, and the fields the
hash covers — model/system/messages as sent), and pin the algorithm (hash
function, field order, separators) in a code comment next to
`CLAUDE_TOKEN_CLI_VERSION`. If the hash cannot be reproduced, the billing
block is sent without `cch` **only if** the live smoke (§2.7) proves
Anthropic accepts it; otherwise A is not shippable and §2.6 applies. This
is a ship gate, not a detail to improvise.

### 2.5 Approach B — `claude-sidecar` compose profile (fallback)

- Optional Docker Compose profile `claude-sidecar` (`compose.yaml`):
  a small debian-based sidecar service running the **real Linux Claude
  Code CLI** plus the existing bridge protocol
  (`scripts/claude-bridge.mjs:1-27`: loopback HTTP, `/v1/messages` +
  `/v1/chat/completions`, `x-duskrouter-bridge-secret` header, per-request
  `claude -p --output-format stream-json` child). The bridge code is reused
  as-is; only its environment changes (Linux `claude` binary path,
  `CLAUDE_EXE`, state-file location).
- The setup-token is mounted into the sidecar as a **read-only secret file**
  (same pattern as the existing bridge secret:
  `compose.yaml:97-115`, `DUSKROUTER_CLAUDE_BRIDGE_SECRET_FILE` →
  `/run/secrets/claude-bridge.secret:ro`). The sidecar's CLI reads it via
  its own documented mechanism (`ANTHROPIC_API_KEY` env from the file, or
  the CLI's token file — implementer confirms; the token value never lands
  in `compose.yaml`, env in `docker inspect` output, or logs).
- **The router is unchanged**: `DUSKROUTER_CLAUDE_BRIDGE_URL` already
  exists (`upstream.rs:822-826`; compose `compose.yaml:87`). A
  `claude-token` connection in B-mode is just a `claude-bridge` connection
  pointed at the sidecar (`is_bridge_target`, `upstream.rs:831-836`).
  Deidentify behavior for bridge targets (`upstream.rs:852-865`) is exactly
  what the real CLI expects, because the real CLI does the upstream call.
- B is heavier (a second container, a real CLI to update) but is the
  ToS-closest form (§2.6 note): an unmodified CLI, the user's own token,
  a personal proxy. It ships as the documented fallback and is promoted to
  default when §2.6 fires.

### 2.6 Beta/body pairing gate (acceptance-critical)

Auth succeeding is not the same as the request being accepted. The router
forwards body fields that **pair with betas**, and Anthropic 400s when a
field is sent without its beta (or with a deprecated field on new models).
Verified in the translator (`anthropic.rs`):

- `thinking: {"type":"enabled","budget_tokens":N}` is produced by
  `thinking_budget` (`anthropic.rs:231-236`, helper at `:336+`) when the
  target does **not** support `output_config.effort`. The enabled form is
  **deprecated on 4.7+ models** — sending it there 400s regardless of beta.
- `output_config.effort` (`anthropic.rs:222-230`) replaces thinking on
  models that support it (`supports_output_config_effort` meta,
  `anthropic.rs:225`).
- Unknown non-OpenAI body keys pass through verbatim
  (`anthropic.rs:238-246`, the `rest` flatten at `:237-245` region) —
  including `context_management`, `strict`, `defer_loading`-style fields a
  client may send. Each such field may require its own beta.
- Extended thinking combined with a forced `tool_choice={"type":"any"}`
  (`anthropic.rs:499-521`, `map_tool_choice`) 400s regardless of beta.

Required behavior for the `claude-token` kind (a **per-field pairing gate**,
applied at send time in the Anthropic-target branch):

1. For each forwarded field that pairs with a beta, **either** add the
   paired beta to `anthropic-beta` for that request, **or strip the field**.
   Prefer **adaptive thinking** (`thinking: {"type":"adaptive"}`) on modern
   models over the deprecated enabled form; the deprecated
   `thinking:{enabled,budget_tokens}` path must be suppressed for
   `claude-token` targets on models where it is known to 400 (4.7+), in
   favor of `output_config.effort` where the model supports it, else no
   thinking field.
2. Unknown passthrough keys (`context_management`, `strict`,
   `defer_loading`, …): strip by default for this kind unless their paired
   beta is in the gated set (step 1). Never forward an unlisted unknown key
   to `claude-token` and hope.
3. The gated beta set starts as the minimal pair in §2.3
   (`oauth-2025-04-20,claude-code-20250219`). A beta is added to the set
   only by the pairing rule above (field present ⇒ paired beta), tested by
   §3.2. There is no "send every beta always" mode.
4. **Failure path (no silent loops):** if the live probe or a real request
   returns 400/401 attributable to this kind, the connection is marked
   **ineligible** (same mechanism as a failed catalog refresh / probe —
   candidates for this connection stop walking, other providers keep
   serving, as with a down bridge, `README.md:76` posture /
   decisions §31), and the GUI surfaces an error **naming the token and the
   pinned version** ("Claude subscription token rejected … identity pinned
   at `<ver>` …"). The router must not retry-loop the same failing shape.
   Whether a 400 cools the connection for a backoff window or until the
   next successful probe is the implementer's choice, but "ineligible +
   visible" is mandatory either way.

### 2.7 Ship gate, updates, and 401 copy

**Ship gate (mandatory).** Approach A is not presented as working until
**one redacted live smoke with a real token, run by the user**, passes:
a single minimal request through a `claude-token` connection that returns
a well-formed completion. Redacted = the token, account ids, and full
request/response bodies never appear in logs, screenshots shared for
debugging, or this repo; the smoke records only status, model, and that
the outbound header set matched §2.3 (mock tests, §3.2, prove the header
set — they do not prove Anthropic accepts it).

**Updates.** Updating the presented CLI version = bump
`CLAUDE_TOKEN_CLI_VERSION` in `connections.rs` + rebuild the image
(`docker compose up -d --build`). No runtime auto-fetch of CLI versions, no
background checker (§4 non-goals). The GUI label (§2.3) makes the pinned
version visible so a drift failure (§2.6 step 4) is diagnosable at a glance.

**401 copy (exact user-facing text for a rejected/expired token):**

> Claude subscription token rejected or expired — run `claude setup-token`
> [where a browser is available], paste the new token here.

(No internal error class names, endpoint paths, or beta strings in user
copy.)

### 2.8 Terms-of-service posture (recorded, no legal conclusions)

`README.md:76` currently states: *"`claude-agent/…` models are **not**
fronted (Anthropic OAuth through third-party router prohibited). Use the
bridge (Claude Max via host CLI, de-identified), an Anthropic API key
connection, or Claude models via your LiteLLM."*

Shipping approach A **consciously supersedes that line** for the
`claude-token` kind. The recorded distinction, which the README revision
must state in the same plain terms:

- The token is the **user's own** one-year setup-token, created by the user
  with `claude setup-token`, stored only in their own `secrets.json`, used
  only to reach Anthropic from their own DuskRouter instance (a personal,
  single-user proxy — not a service for third parties).
- Approach **B** (§2.5) is the ToS-closest form: an **unmodified** real
  Claude Code CLI in a sidecar makes the upstream call.
- Approach **A** replicates the CLI's identity headers in the router
  instead of running the CLI. That replication is the user's explicit
  decision for their own subscription.
- **No legal conclusions are drawn in this spec.** Whether A is permitted
  is the user's call, made consciously, with B available when A is not
  wanted. When A ships, the README line at `:76` must be revised in the
  same change (not silently contradicted by shipping code): e.g. carve out
  `claude-token` by name and point at this section, keeping the prohibition
  for everything else (notably `claude-agent/…` fronting).

### 2.9 Open questions (recorded, must be resolved by evidence, not guessing)

1. Does Anthropic accept an OAuth bearer on `GET /v1/models` (the catalog
   fetch, `connections.rs:149` models URL for Anthropic)? If not,
   `claude-token` uses a **stored/manual model list** (the user types/pastes
   model ids in the GUI, or DuskRouter seeds the well-known Claude ids) and
   catalog refresh for this kind is skipped rather than probed. This also
   decides whether Feature 1 direct picks can list `claude-token` models
   from the catalog at all.
2. Exact `x-app` header value/mechanics for a real CLI request (table §2.3
   marks it not evidenced).
3. The `cch` billing-hash algorithm and canonical serialization (§2.4.1).
4. Whether an empty `metadata` object may be omitted vs must be present
   (§2.4 step 4) — settle in the live smoke.

### 2.10 Flip criteria A → B

Promote **B** (§2.5) to the default form and disable/park kind A when **any**
of these occur:

- the live smoke (§2.7) or a later real request returns 400/401 that needs
  a beta **beyond the gated set** (§2.6) to fix;
- Anthropic demands fuller identity parity than §2.3/§2.4 provides
  (e.g. rejects requests missing fields we deliberately omit);
- **repeated version-drift failures** (§2.6 step 4 firings after a bump).

On flip: kind A connections become ineligible with the §2.7 copy pointing at
the sidecar setup; the substitute is operational, not a code rewrite
(§2.5: router unchanged).

---

## 3. Acceptance criteria

### 3.1 Feature 1 — direct models

Mock-upstream tests (wiremock, same style as `catalog.rs:1228+` /
`adapter.rs` catalog tests). New tests to add and pass:

| Test | Asserts |
|---|---|
| `direct_listing_appends_after_pickers` | `GET /v1/models` order is Auto, slugs, roles, **then** direct ids; identical-string dedup only; same model on two connections ⇒ two ids |
| `direct_listing_excludes_ineligible_rows` | rows with `eligible=false`, `apiUnknown=true`, no known `api`, `opencode_only=true`, hidden/disabled/deprecated, `contextAssumed=true`, or a deleted connection are absent from the list |
| `direct_listing_skips_picker_collisions` | a direct id equal to (or slugify-colliding with) `Auto`/a slug/a role id is skipped; the picker id wins |
| `direct_listed_only_when_exposed` | `duskrouter.exposeDirectModels=false` ⇒ no direct ids listed **and** POSTing a direct id returns today's `400 duskrouter_no_capacity` |
| `direct_serves_requested_connection_first` | POST `<connB>/<model>` is served by connB first; on pre-commit failure it fails over to other connections serving the same model in share-weight order |
| `direct_honors_effective_share_switch` | with `duskrouter.shareGoAccounts=false` there is no Go account-splitting on direct picks; absent ⇒ effective default (on iff ≥2 Go connections serve the model) via `effective_share_go_accounts` |
| `direct_unknown_api_not_resurrected` | a model whose catalog row is `apiUnknown` is not listed and POSTing it returns `400` — proves candidates come from `CatalogService::candidate` + `candidate_eligible`, not `candidate_from_config` |
| `direct_skips_judge_and_brain` | a direct POST makes **zero** JEV calls and zero adapter steps (assert on the mock judge/step counters), including warm-pin, title-shaped, and trial-enabled configs; budget gate still applies (`402` when over budget) |
| `direct_unknown_ref_keeps_400` | unknown/garbage direct-shaped ids (`nope/x`, `conn/`, `conn/x#y#z`) return today's `400` shape with no upstream send |
| `direct_variant_ignored` | POST `<conn>/<model>#max` serves `<conn>/<model>` at default effort (variant dropped, §1.2) |
| `model_object_real_limits_only` | direct entries carry real `limit.context`/`limit.output` and a `name`; assumed-context rows are not listed at all, so no 128 000-as-real value can appear; `Auto`/slug/role objects unchanged |
| `model_by_id_answers_direct` | `GET /v1/models/<conn>%2F<model>` (URL-encoded) returns the direct entry; unknown id still `404 duskrouter_model_not_found` |
| `connect_script_emits_direct_entries` | `connect-opencode.ps1` dry-run output contains a per-direct-id model block with `limit.context = min(catalog, contextLimit cap)` and per-model output (the OpenCode-picker requirement, §1.6); **honesty criterion:** without the script regen, OpenCode does not show direct picks — stated in the runbook, not implied fixed by the endpoint |

v1 lists **config-referenced** models only; the LiteLLM-wide listing is
covered by `direct_listing_includes_all_litellm_when_exposed` **only if** the
parent keeps that expansion in v1 (default-off, §1.5) — otherwise that test
is deleted and no criterion claims it.

### 3.2 Feature 2 — `claude-token`

| Test | Asserts |
|---|---|
| `claude_token_headers_pinned_identity` | outbound request carries `Authorization: Bearer …` (value from `secrets.json` only), `anthropic-version: 2023-06-01`, `anthropic-beta: oauth-2025-04-20,claude-code-20250219`, `User-Agent: claude-cli/<pinned>`, `x-app: cli`, and **no** `duskrouter/1.0` UA, no `x-api-key`, no relayed identity headers |
| `claude_token_billing_block_first_and_constant` | after deidentify scrub, `system[0]` is the billing block (`cc_version=<pinned>; cc_entrypoint=claude-code; cch=<recomputed>`), present as its own array block; caller's system text follows unchanged except scrubbed identity lines; string/absent `system` forms both handled (§2.4 step 2) |
| `claude_token_no_metadata_ids` | no `metadata.user_id`, account, or device id is sent |
| `claude_token_beta_pairing_gate` | (a) `output_config.effort`/`supports_output_config_effort` models send adaptive/effort form, never deprecated `thinking:{enabled}` on 4.7+; (b) a passthrough unknown key (`context_management`) is stripped unless its beta is gated in; (c) thinking + forced `tool_choice:any` does not produce the 400 shape (thinking dropped for that request) |
| `claude_token_400_401_marks_ineligible` | a mock 400/401 from upstream marks the connection ineligible, subsequent requests fail over to other providers, and the surfaced GUI error names the token + pinned version (§2.6 step 4) — no retry loop (bounded sends asserted) |
| `claude_token_secret_only_in_secrets_json` | saving the token writes `secrets.json` `providerKeys` only; `config.json` and every API/GUI read-back contain no token value (presence hint only) |
| `claude_token_gui_shows_pinned_version` | the GUI provider row/form for this kind renders "identity pinned at `<ver>`" (§2.3) |
| `claude_token_401_copy` | a 401 renders the exact §2.7 user copy |
| **Live smoke (manual, mandatory)** | §2.7: one redacted real-token request by the user returns a completion; header set re-verified against the capture. Mock tests prove headers only — **A is not "working" until this passes** |

Sidecar (B) acceptance, when built: `claude_sidecar_profile_serves_bridge`
— `docker compose --profile claude-sidecar up` brings a healthy sidecar;
a `claude-bridge` connection pointed at it completes a request, with the
token present only as the read-only mounted file.

---

## 4. Rollout order and non-goals

### 4.1 Rollout (security wave first)

1. **Security/exposure re-verification (§1.7, §2.6 failure path)** — tests
   for the budget gate on direct picks, LAN/auth surface unchanged, no
   secret in any new output; plus the `claude-token` ineligible-on-400/401
   behavior. Files: `crates/server/src/proxy.rs` (budget/list/resolve),
   `crates/server/src/failover.rs` (eligibility reuse),
   `docs/exposure-tunnel.md` + `docs/runbook.md` re-read.
2. **Feature 1 server**: `crates/server/src/pipeline.rs`
   (`picker_model_ids` §1.2 ordering, `resolve_router` direct branch +
   `is_direct`, §1.4), `crates/server/src/proxy.rs` (`model_object`
   real-limits §1.3, `get_models`/`get_model_by_id` §1.2, judge short-circuit
   §1.4 step 5), `crates/server/src/catalog.rs` (reuse
   `CatalogService::candidate:525-581`; no new builder).
3. **Feature 1 client surface**: `scripts/connect-opencode.ps1`
   (per-direct-id emission §1.6) + runbook honesty note.
4. **Feature 2 kind + identity**: `crates/server/src/connections.rs`
   (`ConnectionKind::ClaudeToken`, pinned-version constant, defaults §2.2/§2.3),
   `crates/server/src/upstream.rs` (deidentify exclusion + billing block
   §2.4, beta pairing gate §2.6 — note the translator fields live in
   `anthropic.rs:100-250,336+`), `crates/server/src/gui.rs` (pinned-version
   label, token field + §2.7 copy), `crates/server/src/config_store.rs`
   (boolean validation if `exposeDirectModels` is validated, §1.5).
5. **Docs in the same change**: `README.md:76` carve-out (§2.8),
   `docs/runbook.md` (direct picks + token setup/401 remedy),
   `docs/exposure-tunnel.md` unchanged unless §1.7 finds a gap.
6. **Feature 2 fallback** (only if §2.10 fires or parent chooses): optional
   `claude-sidecar` profile in `compose.yaml` (+ sidecar image definition),
   reusing `scripts/claude-bridge.mjs` (§2.5).
7. **Live smoke** (§2.7) by the user before A is called working. This gates
   the *claim*, not the merge of mock-tested code.

### 4.2 Non-goals

- No token-rotation advice beyond the §2.7 401 copy and manual re-paste.
  No expiry tracking, no scheduled re-auth, no browser automation.
- No extra automation: no auto-fetch of CLI versions, no background version
  checker, no self-updating pinned identity (§2.7 — bump + rebuild only).
- No per-request process spawn in approach A; no CLI binary in the router
  image.
- No `claude-agent/…` fronting (README prohibition stands for that surface,
  §2.8). No change to `claude-bridge` (host CLI) behavior.
- No variant-addressable direct ids (`<conn>/<model>#<variant>` listing) in
  v1 (§1.2). No Responses-dialect direct serving beyond what
  `native_api_matches` already allows.
- No LiteLLM-wide direct listing in v1 by default (§1.2/§3.1).

---

## 5. Citation corrections vs the original brief

Verified against the tree (2026-12-24); two brief claims needed correction:

- **Image size**: brief "~7 MB" → repo evidence is ~28.6 MB compressed
  (7.0 MB raw inspect size) against the ≤30 MB budget
  (`docs/benchmark-report.md:18`, `Dockerfile:5-6`). Spec §2.3 uses the
  honest figures and, more importantly, does not depend on the number.
- **`cch` hash / `x-app`**: the brief asserted specific values
  (`cc_version=<pinned>` system[0]; `x-app` pinned). These are **not
  evidenced in this repo** (`scripts/claude-bridge.mjs` delegates to the
  real CLI and constructs none of these headers). The spec therefore makes
  the exact grammar/algorithm a pre-ship verification task with a defined
  fallback (§2.4.1, §2.9), rather than stating the brief's values as fact.
  Everything else in the brief checked out: `picker_model_ids`
  (`pipeline.rs:322-338`), the `400` on raw refs (`proxy.rs:931-959`),
  `catalog.rs:798-800` `#` skip, assumed-context at `catalog.rs:803-815`,
  `is_anthropic_path`/`deidentify` (`upstream.rs:852-929`), forced UA
  (`connections.rs:266-296`, `upstream.rs:979-999`), header order
  (`upstream.rs:1119-1154`), `DUSKROUTER_CLAUDE_BRIDGE_URL`
  (`upstream.rs:822-826`, `compose.yaml:87`), and the README prohibition
  (`README.md:76`).

Reviewer citations verified and folded with two line-number notes:
the trial-append lives in `pipeline.rs:552-575` (inside `candidates_for`,
not the proxy judge block), and the `#`-decode in `get_model_by_id` is at
`proxy.rs:2862-2867` via `urldecode(&id)` with the picker check at
`:2868-2870` — bare direct ids (§1.2) make this moot for v1.
