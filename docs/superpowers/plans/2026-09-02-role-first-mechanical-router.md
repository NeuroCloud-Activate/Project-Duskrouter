# Role-First Mechanical Router Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace profile routing and manual implementation registration with a 10K role-first scheduler, automatic index-derived ownership leases, and agent-requested federated context packets that reduce delivered repository-context tokens.

**Architecture:** Public roles select one ordered candidate route, with candidate safety and capacity applied mechanically. Implementers consume current metadata-only ownership contexts and default to isolated overlays; reviewers are intrinsically read-only. An explicit `codebase_packet` request mechanically federates the semantic index and Codebase Memory, deduplicates stable evidence IDs, and returns a session delta under the existing role budget. Canonical ownership evidence remains the sole edit authority, while one primary action validates, applies, records, and retires each overlay.

**Tech Stack:** TypeScript OpenCode plugin, JavaScript modules, Node test runner, SQLite index metadata, `@modelcontextprotocol/sdk` persistent stdio client, Codebase Memory MCP server, durable JSON coordination ledger, native Task worktrees.

**Spec:** `docs/superpowers/specs/2026-09-02-role-first-mechanical-router-design.md`

## Global Constraints

- Hard Task handoff ceiling: 10,000 estimated tokens.
- Candidate ordering is role-owned; callers never select a model, candidate, or routing tier.
- Every implementer must bind current index-derived ownership before model execution.
- Default implementer mode is `overlay-edit`; canonical read-only mode is `read`.
- Review roles are read-only and do not receive implementation worktrees.
- Only the primary may accept and integrate implementation output.
- Reviewer findings are advisory ledger evidence and never authorize, apply,
  reject, or retire implementation ownership.
- A same-workspace primary may request abandonment of proven-stale,
  non-terminal work; only the controller's durable heartbeat evidence decides
  whether reclamation is allowed.
- Preserve candidate priority, capacity, cooldown, health, watchdog, packet, and audit behavior.
- Context packets are agent-requested; Task dispatch never creates one automatically.
- Packet provider selection, ranking, deduplication, and allocation are deterministic and perform no model calls.
- The agent-facing packet call has one required field: `codebase_packet({query})`.
  Optional exact `symbol` and `paths` narrow work; agents never select a mode.
- The router adds no repository index, embeddings, graph cache, source cache, or file watcher.
- Only current semantic-index evidence may authorize source reads; Codebase Memory evidence never authorizes reads or edits.
- Packet state stores metadata and evidence IDs only, never source or graph text.
- Delta reuse derives at most 64 IDs from 30 minutes of existing packet records;
  packet metadata remains below 12 KiB per session.
- Semantic-only packets start no Codebase Memory process. The first graph
  fallback lazily starts one persistent server per OpenCode process; all primary
  and child sessions reuse it, with one in-flight request, at most eight queued,
  bounded transport/stderr buffers, a five-second read-call timeout, and a
  120-second idle shutdown.
- Treat semantic/graph p95 and RSS thresholds as advisory benchmark warnings;
  deterministic process, queue, buffer, timeout, watcher, indexing, and ledger
  limits are hard acceptance gates.
- Existing direct semantic-index tools remain available for bounded fallback;
  model-facing Codebase Memory tools are replaced by brokered packet access.
- Do not give the packet MCP client mutation tools or merge it with Project Plan
  Memory's infrequent trusted CLI refresh path.
- For packet composition, this plan takes precedence over the semantic-only
  packet flow and separate packet-then-graph flow in the 2026-08-25 and
  2026-08-31 designs; their safety and budget requirements remain, while their
  direct Codebase Memory tool surface is superseded.
- Median delivered repository-context tokens must fall at least 30% across 20 representative packet-assisted tasks, with zero unresolved missing-context failures and no more than a five-point increase in actionable rework.
- Do not commit, stage, push, or edit consumer projects. The explicitly listed
  global OpenCode adapter/config files are installation wiring, not consumer
  project source.

---

### Task 1: Role-first policy and candidate selection

**Files:**
- Modify: `.opencode/skills/model-selection/router-policy.json`
- Modify: `.opencode/plugins/model-selection-router/router-core.mjs`
- Modify: `.opencode/plugins/model-selection-router/router-core.test.mjs`

**Interfaces:**
- Consumes: public role, estimated Task tokens, availability, active counts, candidate/provider cooldowns, and optional implementing candidate.
- Produces: `selectRoleCandidate(policy, role, taskTokens, state): { key, candidate, candidateIndex }`.

- [ ] **Step 1: Write failing role-route tests**

Add tests for the exact role orders in the spec, a 10,000-token global
rejection, per-candidate token filtering, task-review candidate diversity, and
absence of profile promotion.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/router-core.test.mjs"
```

Expected: failures show `profileForTask` and profile-keyed candidate maps still
control selection.

- [ ] **Step 3: Replace profile policy with role policy**

Set policy version 3 with:

```json
{
  "maxTaskTokens": 10000,
  "roleCandidates": {
    "explorer": ["llama", "zen-muse", "go-muse", "luna", "go-deepseek"],
    "researcher": ["llama", "zen-muse", "go-muse", "luna", "go-deepseek"],
    "implementer": ["zen-muse", "go-muse", "luna", "go-deepseek"],
    "task-reviewer": ["llama", "zen-muse", "go-muse", "luna", "go-deepseek"],
    "re-reviewer": ["zen-muse", "go-muse", "luna", "go-deepseek"],
    "adversarial-reviewer": ["zen-muse", "go-muse", "luna", "go-deepseek"],
    "final-reviewer": ["zen-muse", "go-muse", "luna", "go-deepseek"]
  }
}
```

Remove `profiles`, `segmentedCandidates`, profile validation, and
`profileForTask`. Preserve candidate limits and review-diversity filtering in
`selectRoleCandidate`: the 10,000-token value is the global rejection ceiling,
while each existing candidate `maxTaskTokens` remains an earlier eligibility
filter, including `llama` at 2,000 and `zen-muse` at 8,000.

- [ ] **Step 4: Verify GREEN**

Run the Task 1 test command. Expected: all router-core tests pass.

### Task 2: Canonical ownership contexts

**Files:**
- Create: `.opencode/plugins/model-selection-router/ownership-context.mjs`
- Create: `.opencode/plugins/model-selection-router/ownership-context.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/index-integration.mjs`

**Interfaces:**
- Consumes: index packet/edit-context metadata or oversized attestation identity.
- Produces: `canonicalPath`, `canonicalRange`, `canonicalJson`, `hashCanonical`,
  `captureOwnershipContext`, `resolveOwnershipContext`,
  `canonicalOwnershipEvidence`, `migrateLegacyEvidence`, and
  `revalidateOwnershipEvidence`.

- [ ] **Step 1: Write failing ownership-context tests**

Cover metadata-only capture, exact workspace/branch/revision/path/range,
deterministic `evidenceId`, one-context automatic consumption, explicit
`ownership_ref`, ambiguity rejection, expiry, source mutation, range mutation,
oversized attestation, and absence of source text. Assert expiry after five
minutes or any semantic revision change. Add fixtures proving Windows path
case/slash normalization and inclusive `[start, end]` ranges are identical for
ownership and packet callers.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/ownership-context.test.mjs"
```

Expected: module-not-found or missing-export failure.

- [ ] **Step 3: Implement canonical evidence**

Use the exact spec object:

```js
{
  evidenceId,
  source: { kind, file, symbolId, range: [start, end] },
  freshness: { workspace, branch, indexRevision, sourceHash, rangeHash }
}
```

Hash canonical JSON for `evidenceId`; stream file hashing; persist no source
text. Export the same canonical path/range/JSON/hash helpers for Task 9; callers
must remove provider-local packet fields before hashing. Normal contexts must
resolve to one authoritative index row and synchronously rehash source/range at
dispatch and integration. Legacy flat evidence migrates only when every
required field is present.

- [ ] **Step 4: Verify GREEN**

Run the Task 2 test command. Expected: all ownership-context tests pass.

### Task 3: Simplified durable ownership lifecycle

**Files:**
- Modify: `.opencode/plugins/model-selection-router/coordination.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.test.mjs`

**Interfaces:**
- Consumes: canonical ownership evidence ID/object, role, mode, parent session, Task call ID, candidate, and worktree.
- Produces: atomic active leases and bounded terminal tombstones.

- [ ] **Step 1: Write failing lifecycle tests**

Test atomic candidate-plus-ownership reservation, disjoint overlays, overlap
rejection, non-exclusive review read leases, failure release, returned
implementation retention, integration/abandon retirement, TTL cleanup, and
legacy record migration.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/coordination.test.mjs"
```

Expected: failures show flat evidence fields and the longer manual segment
lifecycle remain.

- [ ] **Step 3: Implement the simplified records**

Active implementation records use:

```js
{ groupId, segmentId, role, mode, evidenceId, ownershipEvidence,
  parentSessionId, callId, candidateKey, worktree, state, createdAt, updatedAt }
```

Use `reserved`, `returned`, `integrated`, `failed`, and `abandoned`; terminal
records become bounded tombstones and no longer block overlap. Read leases are
non-exclusive and terminate with their reviewer.

- [ ] **Step 4: Verify GREEN**

Run the Task 3 test command. Expected: all coordination tests pass.

### Task 4: Role aliases and read-only review permissions

**Files:**
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Modify: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

**Interfaces:**
- Consumes: role-first selected candidate and canonical mode.
- Produces: `model-router--<role>--<candidate>` or implementer-only `--read` alias.

- [ ] **Step 1: Write failing alias and permission tests**

Assert no generated alias contains compact/focused/full/adversarial profile
segments; `proposal-only` input normalizes to `read`; implementer `--read` and
every review alias deny edits/writing shell/Task delegation; overlay/direct
implementers retain edit capability; historical aliases recover role only.
Also assert every managed child, including all review roles, is denied
`segment_control` and `integrate-overlay` regardless of prompt content or a
copied integration handle. Assert every primary and routed role may call
`codebase_packet`, while no routed role receives a raw
`codebase-memory-mcp_*` permission or generic MCP-call tool. Assert legacy
`codebase-memory`, `codebase-memory-scout`, and `codebase-memory-auditor`
profiles are disabled rather than dispatchable without route attestation.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: profile-bearing aliases and `--proposal` remain.

- [ ] **Step 3: Simplify alias generation**

Remove profile loops and profile prompts. Generate one hidden alias per
role/candidate and one `implementer--<candidate>--read` permission variant.
Review aliases always receive read-only permissions and never a worktree. Give
all primary and routed roles the same `codebase_packet` permission; remove the
model-facing Codebase Memory permission map because graph access is internal to
the broker. Disable the three installer-created direct-memory profiles in
effective config; map their use cases to researcher, explorer, and
final-reviewer guidance instead of rewriting generated files.

- [ ] **Step 4: Verify GREEN**

Run the Task 4 test command. Expected: all plugin integration tests pass.

### Task 5: Automatic implementer registration and overlay default

**Files:**
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Modify: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/ownership-context.mjs`

**Interfaces:**
- Consumes: fresh implementer Task, optional `ownership_ref`, current primary ownership contexts, optional explicit `mode`.
- Produces: an atomically registered/reserved implementation lease and optional unique overlay worktree.

- [ ] **Step 1: Write failing automatic-registration tests**

Test: unregistered implementer with one context auto-registers; zero contexts
fail; multiple contexts require `ownership_ref`; consumed/expired contexts
fail; default mode is overlay; explicit read is read-only; explicit direct
requires exclusivity; disjoint same-file contexts dispatch concurrently.

- [ ] **Step 2: Verify RED**

Run the Task 4 test command. Expected: current dispatch requires manual segment
registration and defaults exclusive work to direct-edit.

- [ ] **Step 3: Wire automatic registration**

Before candidate selection, consume ownership context and create IDs from
`parentSessionID + callID`. Perform overlap and candidate reservation in one
coordinator transaction. Set `args.worktree` only for overlay mode. Remove
manual fingerprint fields from Task and segment-control schemas.

- [ ] **Step 4: Verify GREEN**

Run the Task 4 test command. Expected: all automatic-registration cases pass.

### Task 6: One-step primary overlay integration

**Files:**
- Create: `.opencode/plugins/model-selection-router/overlay-diff.mjs`
- Create: `.opencode/plugins/model-selection-router/overlay-diff.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/index-integration.mjs`
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Modify: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

**Interfaces:**
- Consumes: `{ action: "integrate-overlay", integration_handle, diff }`.
- Produces: applied primary-checkout change, after-evidence, retired active lease, and integration tombstone.

- [ ] **Step 1: Write failing diff and integration tests**

Cover empty/malformed/multi-file/renaming/binary/out-of-range diffs, stale source
or range hash, successful apply, after-hash recording, active claim retirement,
and stale marking of returned same-file overlays. Add explicit rejection cases
for the implementing child, each review role, a foreign primary, a replayed
single-use handle, and an expired handle; assert every rejection occurs before
file mutation or ownership retirement.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/overlay-diff.test.mjs" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: overlay-diff module/action is missing.

- [ ] **Step 3: Implement bounded apply**

Parse one textual unified diff, require the registered path and contained old
and new hunks, revalidate canonical evidence, apply to a temporary buffer,
atomically replace the primary file, rehash, record integration, retire the
claim, and mark stale returned overlays. Before parsing the diff, require the
calling session to equal the lease's owning primary and reject any caller known
as a managed child. Make the opaque handle workspace-bound, expiring, and
single-use. Reject renames, creates/deletes, binary patches, symlinks, and path
traversal.

- [ ] **Step 4: Verify GREEN**

Run the Task 6 test command. Expected: all overlay-diff and integration tests
pass.

### Task 7: Reviewer-assisted validation evidence

**Files:**
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Modify: `.opencode/plugins/model-selection-router/coordination.mjs`
- Modify: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.test.mjs`

**Interfaces:**
- Consumes: returned implementation handle, immutable ownership evidence,
  bounded diff, review role, and reviewer result.
- Produces: a non-exclusive read lease and bounded advisory review record linked
  to the implementation without changing implementation state.

- [ ] **Step 1: Write failing reviewer-assistance tests**

Test concurrent reviewers on identical and separate ranges, attachment of
ownership evidence and diff, candidate diversity, bounded verdict persistence,
and automatic review-lease release. Assert reviewer completion cannot validate,
integrate, abandon, retire, or otherwise mutate the implementation lease.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/coordination.test.mjs" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: no advisory review-evidence record exists and review completion is
not explicitly isolated from implementation lifecycle state.

- [ ] **Step 3: Implement advisory validation records**

Create non-exclusive read leases for review roles and store only:

```js
{ implementationHandle, reviewRole, reviewerCandidate, verdict,
  findingCount, completedAt }
```

Attach immutable evidence and diff to the reviewer prompt without granting a
worktree or mutating tool. Release the read lease on terminal completion. Keep
the implementation state unchanged until the owning primary invokes
`integrate-overlay` or abandon.

- [ ] **Step 4: Verify GREEN**

Run the Task 7 test command. Expected: reviewers assist validation while every
integration and lifecycle mutation remains primary-only.

### Task 8: Remove profile state and preserve operational controls

**Files:**
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Modify: `.opencode/plugins/model-selection-router/coordination.mjs`
- Modify: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.test.mjs`

**Interfaces:**
- Consumes: existing durable leases, waves, health observations, audit records, and historical aliases.
- Produces: role-first state without profile fields, preserving recovery and observability.

- [ ] **Step 1: Write failing migration and operational tests**

Assert legacy profile leases migrate by role/candidate, active capacity remains
correct, provider failures release ownership and candidate leases together,
watchdog status identifies ownership handle, and audit records use role/mode
without profile. Test primary-requested stale abandonment for: same-workspace
stale owner succeeds; live owner fails; active child fails; foreign workspace
fails; already integrated fails; already abandoned does not create a second
tombstone; managed child/reviewer fails. Verify successful reclamation retires
the ownership claim and records requester, former owner, reason, last activity,
and timestamp atomically.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/coordination.test.mjs" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: profile fields remain in leases, waves, routes, and audit output.

- [ ] **Step 3: Remove profile state**

Delete profile fields and timing labels from new records, retain candidate and
role, and migrate old records on load. Keep wave, health, cooldown, watchdog,
packet, status, queue, scorecard, and primary-requested stale-abandon behavior.
The stale-abandon action must consult durable primary and child heartbeats and
must never trust a caller-supplied stale flag.

- [ ] **Step 4: Verify GREEN**

Run the Task 8 test command. Expected: both suites pass.

### Task 9: Deterministic federated context broker

**Files:**
- Create: `.opencode/plugins/model-selection-router/context-broker.mjs`
- Create: `.opencode/plugins/model-selection-router/context-broker.test.mjs`
- Create: `.opencode/plugins/model-selection-router/codebase-memory-mcp-client.mjs`
- Create: `.opencode/plugins/model-selection-router/codebase-memory-mcp-client.test.mjs`
- Modify: `.opencode/package.json`
- Modify: `.opencode/package-lock.json`

**Interfaces:**
- Consumes: attested `{ workspace, branch, sessionId, role, budget }`, packet
  `{ query, symbol, directory, fileType, paths }`, in-process semantic context
  and call-graph providers, read-only Codebase Memory runner, and prior session
  evidence IDs.
- Produces: `planContextRequest`, `normalizePacketEvidence`,
  `createContextBroker`, and `getOrCreateCodebaseMemoryMcpClient`. The created
  broker exposes `execute({ request, attestation, seenEvidenceIds })`; the
  process-global graph client exposes
  `callReadTool({ name, arguments, workspace, branch })` and `close()`.

- [ ] **Step 1: Write failing broker and adapter tests**

Test the fixed argument/intent table with no caller mode: paths route to
coverage; an exact symbol routes to structure; explicit impact text routes to
the active branch diff; caller/callee/dependency text uses semantic resolution
and traces only a unique result; every other query uses semantic discovery.
Assert ordinary discovery/source and successful semantic-graph paths start no
Codebase Memory process. Assert ambiguous intent or symbols return semantic
evidence plus one omission rather than querying both providers.
Test canonical path/range/relationship normalization, deterministic ordering,
cross-provider exact deduplication, role-budget allocation, session delta
delivery, empty-delta output, exact-root-and-branch graph-project resolution,
ambiguous-project rejection, five-second tool timeout, lazy connection, shared
connect promise, one in-flight/eight queued requests, queue overflow, 1 MiB
transport buffer, 8 KiB stderr ring, 120-second idle close, enqueue-at-119s
preventing idle close, idempotent close, transport failure without same-call
retry, later reconnect, `structuredContent` preference with bounded text-content
fallback, internal allowlist rejection, and independent provider failure.
Assert both plugin entry points import the same canonical MCP-client file in
opposite initialization orders, return one identical object, and start zero
transports before the first graph request. Test that omissions contain one
bounded `{ reason, query, symbol?, paths? }` next-call suggestion and no raw MCP
tool name.
Assert no test path invokes an index or reads source from the filesystem.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/context-broker.test.mjs" ".opencode/plugins/model-selection-router/codebase-memory-mcp-client.test.mjs"
```

Expected: module-not-found or missing-export failures.

- [ ] **Step 3: Implement packet evidence and deterministic planning**

Export these public contracts:

```js
export function planContextRequest({ query, symbol, paths })
export function normalizePacketEvidence(item, { workspace, provider, project, revision })
export function createContextBroker({ semanticContext, semanticGraph, graphProvider, hash, estimateTokens })
export function getOrCreateCodebaseMemoryMcpClient({ command, Client, StdioClientTransport, clock, timers })
```

Use this canonical packet evidence shape:

```js
{
  evidenceId,
  kind, // source | signature | relationship | coverage | impact
  origins: [{ provider, project, revision, symbolId }],
  subject: { file, symbol, range: [start, end] },
  relationship: relationship ? { type, from, to } : undefined,
  confidence,
  contentHash,
  text,
}
```

Hash canonical `kind`, workspace-relative `subject`, `relationship`, and
`contentHash`, excluding provider-local symbol IDs, `origins`, and `text`;
source and signature identity must include `contentHash`; relationship,
coverage, and impact identity uses normalized subject/relationship with null
content hash. Import Task 2's canonical path/range/JSON/hash helpers. Assign
numeric priority `0` exact signature, `1` ownership-range source, `2` requested
relationship, `3` coverage warning, `4` impact record, `5` requested source,
and `6` adjacent source. Break ties by canonical file, range, symbol,
relationship, then evidence ID. Deduplicate exact canonical keys only and merge
sorted origins. Allocate whole evidence items until the attested budget is
exhausted; never slice through a structured relationship.
Return permitted IDs, delivered delta IDs, provider revisions, semantic source
ranges, omitted counts by kind, estimated delivered tokens, and bounded text.

Add exact dependency `@modelcontextprotocol/sdk@1.30.0` (the installed verified
version, Node >=18). Build one lazy
`Client` plus `StdioClientTransport` for the configured executable with
`maxBufferSize: 1_048_576` and an 8 KiB ring for piped stderr. Coalesce concurrent
connects, execute one request at a time, reject above eight queued, apply a
five-second read-call timeout, and close after 120 seconds with no request,
active call, or queued call. Store the singleton directly in
`globalThis[Symbol.for("model-selection-router.codebase-memory-mcp-client.v1")]`
from the one canonical client module; guard creation with one shared promise.
Cancel the idle timer on every enqueue, reset it only after work drains, keep
the connect promise authoritative through queue drain, and make `close()`
idempotent and a no-op for idle shutdown while work exists. A transport
failure closes the client and fails that call; the next call may reconnect, but
the failed call is not retried automatically.

Install the direct dependency with:

```powershell
npm install --save-exact "@modelcontextprotocol/sdk@1.30.0" --prefix ".opencode"
```

Allow only `list_projects`, `index_status`, `search_graph`, `trace_path`,
`detect_changes`, and `check_index_coverage`; reject all mutation and unknown
tool names before `callTool`. Resolve an explicit/catalog-derived project
first; otherwise require exactly one canonical root-and-branch match from
`list_projects`. Ambiguity returns `graph-unavailable`; never choose by node
count, generation, or name. Cache only the project name for five minutes, one
entry of at most 2 KiB per workspace. Never call `index_repository`, add a
watcher, or retain graph/source bodies.

- [ ] **Step 4: Verify GREEN**

Run the Task 9 test command. Expected: all broker and MCP-client tests pass.

### Task 10: Packet provider, router ledger, and installation wiring

**Files:**
- Modify: `.opencode/plugins/model-selection-router/context-packet-provider.mjs`
- Modify: `.opencode/plugins/model-selection-router/context-packet-provider.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/context-budget.mjs`
- Modify: `.opencode/plugins/model-selection-router/context-budget.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Modify: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`
- Modify: `C:\Users\<user>\.config\opencode\open-codebase-index-windows.ts`
- Modify: `C:\Users\<user>\.config\opencode\codebase-index.json`
- Modify: `C:\Users\<user>\.config\opencode\opencode.jsonc`

**Interfaces:**
- Consumes: Task 9 broker/MCP client, existing packet attestation WeakMap,
  current semantic-index revision, role packet budgets, ownership context, and
  durable packet records.
- Produces: backward-compatible agent-requested `codebase_packet`, delta-aware
  packet permits, bounded metrics, and nonduplicating global plugin wiring.

- [ ] **Step 1: Write failing integration and ledger tests**

Assert `query` is the only required packet field and all old packet arguments
remain valid. Enforce query/symbol/directory/fileType/path bounds from the spec.
Test that the before-hook resolves every primary and routed role and attests
role, parent/child session, workspace, ownership evidence/range when present,
and at most 64 prior evidence IDs from existing records without source text.
Test repeated unchanged calls return no repeated body; another primary, child,
sibling, or reviewer always receives its own required body; no parent, child,
sibling, reviewer, or Task handoff evidence ID seeds another session's seen set;
packet metadata separates all permitted IDs from delivered delta IDs; and only
current semantic ranges become read permits.
Assert graph-only packets grant no read range, stale semantic revisions fail
closed, malformed graph output degrades to semantic-only output, and semantic
failure yields graph metadata without a permit. Verify bounded ledger retention
and metrics for provider calls, evidence considered/deduplicated/delivered,
tokens delivered/avoided, empty deltas, omissions, failures, MCP connections
started/active/closed, queue high-water, timeouts, per-provider latency samples,
packet-ledger bytes, and zero index/model/watcher calls. Keep samples and
counters bounded; do not persist per-request text or traces. Add a config
fixture asserting the generated grep/glob augmentation plugin and duplicate
index routing hints, separate Codebase Memory MCP registration, and raw
`codebase-memory-mcp_*` permissions are absent while `codebase_packet` is
allowed for every primary and routed alias. Assert loading any normalized skill
name beginning with `codebase-memory` returns only the short broker contract and
no direct tool instruction, without editing the skill file on disk. Assert
broker omissions provide bounded packet arguments rather than raw MCP tool
names. Assert the three
legacy direct-memory profiles are disabled in effective config.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/context-packet-provider.test.mjs" ".opencode/plugins/model-selection-router/context-budget.test.mjs" ".opencode/plugins/model-selection-router/coordination.test.mjs" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: current packets contain one sliced semantic string, have no provider
revision vector or delivered evidence IDs, and cannot perform graph fusion.

- [ ] **Step 3: Wire the broker without adding a store or watcher**

In `index.ts`, import Task 9's one canonical client module and call its
get-or-create function during plugin setup; this stores or retrieves the lazy
client from the exact process-global symbol in Task 9 and must not start the
transport. Change `createContextPacketProvider` to accept the existing
semantic tools and that shared MCP client, create the broker, and pass the router-attested
session evidence set into `broker.execute`. Preserve the existing process-local
WeakMap and ToolResult boundary; do not serialize attestation into MCP
arguments. Return metadata with this minimum shape:

```js
{
  packetId,
  workspace,
  branch,
  role,
  budget,
  providerRevisions,
  permittedEvidenceIds,
  deliveredEvidenceIds,
  evidenceRanges, // current semantic-index ranges only
  omitted,
  estimatedTokens,
  avoidedTokens,
  createdAt,
}
```

Extend `recordPacket` and session lookup to derive, not separately store, the
newest 64 delivered IDs from packet records created in the last 30 minutes.
Keep total packet metadata below 12 KiB per session. Persist only the fields
above plus expiry/parent references; strip `output`, `text`, snippets, source,
graph rows, and embeddings before the coordinator transaction. Keep existing
read classification and enforce that every permitted range came from the
current semantic revision. Codebase Memory revisions remain informational and
must never stale ownership.

In `open-codebase-index-windows.ts`, call the same version-controlled
get-or-create function beside `createContextPacketProvider`; retrieve the
already-created client regardless of plugin initialization order and pass the
executable from `CODEBASE_MEMORY_MCP_BIN` with the current installed path as
fallback. Add
only a `paths` string array capped at 50 entries and 500 characters per entry
to `codebase_packet`. Bound existing query/symbol/directory/fileType schemas as
specified. Do not patch the upstream `open-codebase-index` package. In
`codebase-index.json`, set
`search.routingHints` and `search.routingGraphHandoffHints` to `false`. In
`opencode.jsonc`, remove the `cbm-augment.ts` plugin and separate
`codebase-memory-mcp` registration; retain the plan-memory plugin and unrelated
MCP services. Remove `CODEBASE_MEMORY_READ_ONLY_TOOL_PERMISSIONS` from router
aliases and grant `codebase_packet` instead. This leaves one lazy Codebase
Memory server owned by the router integration rather than two persistent
servers. Extend the existing skill after-hook so a normalized
`input.args.name.startsWith("codebase-memory")` replaces, rather than appends
to, its output with the short packet instruction; leave the installer-owned
skill file untouched.

- [ ] **Step 4: Verify GREEN**

Run the Task 10 test command. Expected: all packet, budget, coordination, and
plugin integration tests pass.

### Task 11: Guidance, catalog, and complete validation

**Files:**
- Modify: `AGENTS.md`
- Modify: `.opencode/skills/model-selection/SKILL.md`
- Modify: `C:\Users\<user>\.config\opencode\AGENTS.md`
- Modify: `README.md`
- Modify: `docs/superpowers/plan-catalog.json`
- Test: `.opencode/plugins/model-selection-router/*.test.mjs`

**Interfaces:**
- Consumes: finalized role-first, ownership, and federated packet APIs.
- Produces: consistent instructions for all primary sessions and an implemented catalog record.

- [ ] **Step 1: Replace profile-era guidance**

Document the 10K ceiling, exact role routes, mandatory implementer ownership,
automatic one-context binding, `ownership_ref` ambiguity handling, canonical
`read` mode, overlay default, read-only reviewer assistance, and one-step
owning-primary integration. State explicitly that reviewers provide advisory
findings only and cannot invoke integration or lifecycle mutation. Remove
compact/focused/full and manual-fingerprint instructions. Document that a
same-workspace primary may request abandonment of controller-proven stale work,
but cannot reclaim live or already terminal leases. Replace the separate
packet-first and hybrid-memory prompts with one short instruction: call
`codebase_packet({query})`; add `symbol` only when an exact qualified name is
already known or `paths` only for specific-file coverage; use
`codebase_edit_context` separately before editing. Document that packets are
delta-only per session, perform no AI calls, and never turn Codebase Memory
findings into read or edit authority. Do not instruct agents to choose a mode,
provider, MCP tool, project name, budget, or refresh operation.
When implementation lands, set the catalog status for
`adaptive-index-context-packets` and `routed-codebase-memory-access` to
`superseded` and `role-first-mechanical-router` to `implemented`; the new spec
contains the preserved safety and budget requirements.

- [ ] **Step 2: Check for stale terminology**

Run:

```powershell
rg -n "compact|focused|full_context_justification|proposal-only|--proposal|profileForTask|segmentedCandidates|PACKET_FIRST_PROMPT|HYBRID_DISCOVERY_PROMPT|cbm-augment|CODEBASE_MEMORY_READ_ONLY_TOOL_PERMISSIONS|codebase-memory-mcp\"" ".opencode/plugins/model-selection-router" ".opencode/skills/model-selection" "AGENTS.md" "README.md" "C:\Users\<user>\.config\opencode\opencode.jsonc"
```

Expected: profile terms exist only in migration tests and explicit historical
compatibility documentation; duplicate prompt constants, loaded `cbm-augment`,
separate Codebase Memory MCP registration, and raw Codebase Memory permission
map have no active-code or global-config matches.

- [ ] **Step 3: Run the full router suite**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/*.test.mjs"
```

Expected: zero failures.

- [ ] **Step 4: Run the packet efficiency smoke matrix**

Run 20 representative packet-assisted tasks using only query-only, exact-symbol,
and exact-path calls across primary, explorer, researcher, implementer,
task-reviewer, re-reviewer, adversarial-reviewer, and final-reviewer sessions.
Capture the mechanical packet scorecard before and after the broker. Expected:
median delivered repository context falls by at least 30%; no unresolved
missing-context failure occurs; actionable rework rises by no more than five
percentage points; unchanged same-session repetitions return empty deltas;
session histories do not leak across parent/child/sibling/reviewer boundaries;
and provider calls match the fixed argument/intent table.

- [ ] **Step 5: Verify MCP and resource bounds**

Start from no graph client, run one semantic-only packet, two concurrent graph
packets, one additional graph packet, then wait 120 seconds. Read the router's
mechanical scorecard. Expected: semantic-only starts zero MCP processes; the
concurrent graph calls coalesce to one connection and serialize with queue
high-water at most one; the later graph call reuses the same server; active
server count never exceeds one; queued calls never exceed eight; packet
metadata stays below 12 KiB/session; and the server closes after idle timeout.
Compare p95 latency and RSS to the direct-provider baselines captured before
the change and report advisory warnings when latency increase exceeds 20%,
router RSS increase exceeds 10 MiB, or combined router-plus-server RSS exceeds
110% of the former separately registered MCP baseline. Do not make host timing
or RSS a deterministic pass/fail gate. Confirm the hard scorecard gates report
zero broker index calls, zero added watchers, zero model calls, one server
maximum, one active request maximum, eight queued maximum, bounded buffers, and
the specified timeout and idle-close behavior.

- [ ] **Step 6: Validate formatting and catalog**

Run:

```powershell
git diff --check
```

Then call `plan_memory refresh`. Expected: no diff errors and catalog state
`present` with `role-first-mechanical-router` implemented.

- [ ] **Step 7: Restart gate**

Report the exact changed plugin/config files and instruct the user to restart
OpenCode. Do not claim the running process loaded the new architecture before
that restart.
