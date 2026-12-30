# Role-First Mechanical Router Design

## Goal

Replace profile-based Task routing and manual segment bookkeeping with a
role-first candidate scheduler, automatic index-derived ownership leases, and
an agent-requested federated context broker. The design must make concurrent
implementation routine, reduce delivered repository-context tokens without a
third index, and retain a primary-only integration gate.

## Routing model

The routing pipeline is:

```text
public role -> role candidate order -> safety/capacity/cooldown filters -> lease
```

`compact`, `focused`, `full`, and `adversarial` profiles are removed. Every
fresh Task has a hard 10,000 estimated-token ceiling. A larger handoff fails
closed with split guidance; it is never promoted or rerouted by size.

Role candidate order is explicit:

- `explorer`: `zen-nemotron`, `zen-muse`, `go-muse`, `luna`, `go-deepseek`.
- `researcher`: `zen-nemotron`, `zen-muse`, `go-muse`, `luna`, `go-deepseek`.
- `implementer`: `zen-nemotron`, `zen-muse`, `go-muse`, `luna`, `go-deepseek`.
- `task-reviewer`: `zen-nemotron`, `zen-muse`, `go-muse`, `luna`, `go-deepseek`,
  after excluding the implementing candidate when another candidate is
  available.
- `re-reviewer`, `final-reviewer`: `zen-nemotron`, `zen-muse`, `go-muse`,
  `luna`, `go-deepseek`.
- `adversarial-reviewer`: `go-qwen`, `zen-nemotron`, `zen-muse`, `go-muse`,
  `luna`, `go-deepseek`.

Candidate availability, concurrency, health, provider cooldown, and free-quota
cooldown remain mechanical filters. The 10K global ceiling bounds every handoff;
no candidate carries a per-candidate token cap. Free OpenCode candidates
(`zen-nemotron`, `zen-muse`) allow one concurrent child each; `go-qwen` is
reserved to the `adversarial-reviewer` route ahead of `zen-nemotron`.

Hidden aliases become `model-router--<role>--<candidate>`. The only mode suffix
is `--read` for a read-only implementer. Historical profile aliases remain
input-compatible: recover the public role, discard every old profile/model
suffix, and route through current role policy.

## Current context baseline

The installed `codebase_packet` provider currently calls only
`codebase_context`, truncates the returned string to the attested character
budget, and extracts ranges with text parsing. The router records packet/range
metadata but has no cross-provider evidence identity or session delta.
Codebase Memory is exposed separately through direct MCP permissions, while the
loaded `cbm-augment` hook may spawn another process and append graph output
after grep/glob. Both providers maintain their own project representation; this
design avoids a third representation but does not attempt an upstream storage
or watcher merger.

This section supersedes only the packet-composition and semantic-only workflow
decisions in `2026-08-25-adaptive-index-context-packets-design.md` and the
packet-then-separate-graph workflow in
`2026-08-31-routed-codebase-memory-access-design.md`. It preserves their role
budgets, read enforcement, mutation safety, and no-source-text ledger rule. It
replaces direct model-facing Codebase Memory tools with brokered packet access.
The broker executes provider-side inside the
OpenCode index wrapper, as the existing packet provider does; the router plugin
remains the integration point by supplying trusted attestation and prior
evidence IDs, then validating and recording the result. The router hook does
not call either repository provider directly.

## Agent-requested federated context broker

`codebase_packet` remains the one explicit, agent-facing request for bounded
repository context. Task dispatch does not create or inject a packet
automatically. The router attests the caller's workspace, session, role, and
budget; a provider-side packet broker then queries the existing indexes through
bounded adapters.

The complete primary-agent instruction is:

> **Packet-first is the default.** Every new discovery task starts with
> `codebase_packet({query})` — add `symbol` only for an exact qualified name,
> or `paths` only to check specific files — then `codebase_peek` for "where is
> X" lookups and `codebase_edit_context` before editing. Raw windowed reads
> come only after index evidence names the range. All dynamic-model-selection
> plugin functions (packets, index tools, segment control, subagent control)
> are used first and by default instead of broad file reads or unindexed grep.

Project memory is project-scoped: knowledge bases (`add_knowledge_base`) and
index memory belong to the project that owns them and are never mixed across
projects; only in a rare, explicitly requested circumstance may a session
access another project's index context packet.

There is no agent-facing mode selector. The broker uses a fixed, tested rule
table: `paths` means coverage; an exact `symbol` means structure; explicit
impact language means the active branch diff; caller/callee/dependency language
performs semantic symbol resolution and traces only a unique result; everything
else is semantic discovery/source lookup. Ambiguous intent or symbol resolution
returns semantic discovery plus bounded omission guidance, never an automatic
both-provider query.

The request keeps all existing packet arguments and adds only `paths`, limited
to 50 workspace-relative entries of at most 500 characters each. `query` is
required and limited to 2,000 characters; `symbol` and `directory` are limited
to 500; `fileType` is limited to 50. Invalid inputs fail with one correction
before either provider runs.

The broker first uses the semantic index's in-process `codebase_context` and
call-graph tools. It invokes Codebase Memory only for coverage, impact,
relationships unavailable from the semantic graph, or an explicitly requested
Codebase Memory-only fact. This keeps ordinary discovery/source packets at zero
additional work and avoids duplicating structural work already available from
the semantic index.

The adapters normalize provider results into bounded packet evidence:

```json
{
  "evidenceId": "sha256-of-canonical-packet-evidence",
  "kind": "source|signature|relationship|coverage|impact",
  "origins": [{ "provider": "semantic-index|codebase-memory", "project": "project-id", "revision": "revision", "symbolId": "provider-local-or-null" }],
  "subject": { "file": "src/file.ts", "symbol": "qualified-name-or-null", "range": [10, 20] },
  "relationship": { "type": "optional", "from": "optional", "to": "optional" },
  "confidence": 1,
  "contentHash": "sha256-or-null",
  "text": "optional bounded text"
}
```

`evidenceId` hashes canonical `kind`, workspace-relative `subject`,
`relationship`, and `contentHash`, excluding provider-local symbol IDs,
provider provenance, and `text`. Equivalent exact evidence from either provider
therefore receives one identity and merges its sorted `origins`. Exact
canonical workspace, file, range, qualified symbol,
relationship, and source-content keys provide conservative deduplication; the
broker never uses a model or fuzzy content judgment.

`contentHash` is required for source and signature evidence. It is `null` for
relationship, coverage, and impact evidence, whose complete normalized subject
and relationship fields provide identity.

Allocation uses numeric priorities: exact signature `0`, source matching an
ownership range `1`, requested relationship `2`, coverage warning `3`, impact
record `4`, requested source `5`, and adjacent source `6`. Ties sort by
canonical file, start/end range, qualified symbol, relationship, then evidence
ID. The broker removes duplicates, applies the existing role budget, and
returns only evidence IDs not previously delivered to that session. Metadata
may repeat IDs and permitted ranges at negligible cost, but source and
relationship text is delta-only. An empty delta returns the prior packet
reference and omitted-category counts instead of replaying evidence.

The packet ID hashes the normalized request, role, budget, provider revision
vector, ordered permitted evidence IDs, and ordered delivered delta IDs. The
router ledger stores only packet IDs, evidence IDs, provider revisions,
permitted semantic-index ranges, token counts, and omission reasons. It stores
no source text, embeddings, or copied graph bodies.

Delta reuse is derived from existing unexpired packet records rather than a new
session store. Only the newest 64 delivered evidence IDs from the last 30
minutes are considered, and packet metadata for one session may not exceed 12
KiB. Older IDs fall out deterministically; this bounds memory and disk while
retaining reuse for normal task bursts.

Semantic-index evidence is the only packet evidence that may authorize a
source read. Codebase Memory relationships and coverage findings guide
discovery but cannot create or widen a read or edit permit. Ownership contexts
and their source/range hashes remain the sole edit authority; packet evidence
does not replace or weaken ownership validation.

Provider failure is independent and fail-soft for read-only discovery. A
semantic-index failure may return bounded graph metadata with no source permit;
a Codebase Memory failure may return semantic evidence with a graph-unavailable
omission. The broker never starts indexing, refreshes a graph, or scans files as
a side effect. Stale provider revisions are reported and excluded from permits.

The semantic revision is the only freshness value used by read permits and
ownership. Codebase Memory revisions are informational and affect only graph
evidence IDs and omissions; they never stale, consume, or validate ownership.
Ownership contexts expire after five minutes or any semantic-index revision
change, whichever comes first, and are synchronously source/range-hash checked
at dispatch and integration.

### Resource and process bounds

Semantic discovery, source lookup, and semantic call-graph results execute
in-process through the already loaded OpenCode index plugin and start no
Codebase Memory process. For Codebase Memory-only operations, the router-owned
integration uses `@modelcontextprotocol/sdk` `Client` and
`StdioClientTransport` to maintain one lazy, persistent stdio MCP connection to
the configured Codebase Memory executable. OpenCode's client SDK cannot invoke
the separately registered MCP connection, so the separate agent-facing
Codebase Memory registration is removed rather than retaining two servers.
`index.ts` and the later-loaded index wrapper import the same canonical
`codebase-memory-mcp-client.mjs` file. Its get-or-create function stores the
client directly in
`globalThis[Symbol.for("model-selection-router.codebase-memory-mcp-client.v1")]`
under a single creation promise. Either initialization order returns the same
object and cannot create a second transport.

The MCP client exposes only a fixed internal read-tool allowlist:
`list_projects`, `index_status`, `search_graph`, `trace_path`,
`detect_changes`, and `check_index_coverage`. It never exposes tools directly
to agents and rejects `index_repository`, `delete_project`, `ingest_traces`,
`manage_adr`, unknown tools, and mutation-shaped requests before transport.
Primary and child sessions share the connection but retain separate packet
attestation, budgets, evidence history, and read permits.

Every primary and every router-managed `explorer`, `researcher`, `implementer`,
`task-reviewer`, `re-reviewer`, `adversarial-reviewer`, and `final-reviewer`
receives permission to call `codebase_packet`. Models never receive the MCP
client object or a generic MCP-call tool. The router resolves the calling child
route before packet execution and attests its public role, parent/child session,
workspace, ownership evidence ID/range when present, and role budget.

Role changes evidence priority, not tool syntax. Explorers and researchers
receive identity and structural discovery first; implementers receive their
owned symbol, interfaces, and direct seams first; reviewers receive changed or
owned ranges, direct callers, coverage warnings, and impact first. These are
fixed broker tables. Evidence history is strictly session-local: evidence seen
by a primary, sibling, or prior reviewer is never treated as seen by the current
child. Sharing the MCP transport reuses compute, not model context.

Graph project resolution first uses an explicitly configured project or the
workspace's catalog ID. Otherwise one `list_projects` call must produce exactly
one canonical root-and-branch match; ambiguity returns
`graph-unavailable` instead of choosing by size, generation, or name. The
resolved project name may be cached for five minutes as one metadata-only entry
of at most 2 KiB per active workspace. The cache stores no evidence or graph
rows.

The client starts no process until the first graph request, coalesces concurrent
connect attempts, permits one in-flight request with at most eight queued, caps
the MCP transport buffer at 1 MiB and stderr ring at 8 KiB, and applies a
five-second read-call timeout.
After 120 seconds with no graph request, no active call, and an empty queue, it
closes the transport and child process. Every enqueue cancels the idle timer;
every completed dequeue resets it only when the queue and active slot are empty.
`close()` is idempotent and refuses idle closure while work exists. The single
connect promise remains authoritative until queued work drains. Transport
failure closes the client and fails the current packet softly; a later request may reconnect, but the client does not
retry or duplicate a call automatically. OpenCode process exit also closes the
transport. The broker adds no watcher and never invokes `index_repository`.

At most one router-owned Codebase Memory process exists per OpenCode process,
and the removed global MCP registration means the integration does not add a
second persistent server. Advisory benchmarks flag a semantic-only packet p95
increase above 20% over direct `codebase_context`, a graph packet p95 increase
above 20% over the same MCP call without broker formatting, router-process RSS
growth above 10 MiB, or combined router-plus-server RSS above 110% of the former
separately registered Codebase Memory baseline. Environment-sensitive latency
and RSS results are reported but do not replace the deterministic process,
queue, buffer, timeout, watcher, indexing, and ledger acceptance gates.

Project Plan Memory keeps its separate, infrequent CLI path because its trusted
refresh operation requires `index_repository`, which the packet client's
read-only allowlist must never gain. Plan-file changes and explicit plan-memory
actions remain the only triggers for that path; packet requests and subagent
delegation do not invoke it.

The attestation remains in the existing process-local WeakMap keyed by the exact
tool argument object; it is not sent as an MCP argument. Before using
it, the provider verifies canonical workspace and branch against the semantic
index root and verifies the budget against the role budget table. A mismatch
fails before provider execution. Packet attestation is never reused for edit
authority.

Existing direct semantic-index tools remain available for explicit fallback.
Agent-facing Codebase Memory tools and their schemas are removed; graph fallback
flows only through `codebase_packet`, reducing both tool-choice errors and
static prompt context. The generated `cbm-augment` grep/glob hook is not loaded
because it starts another process and appends unbudgeted duplicate context.
Index-owned routing hints are also disabled; the router emits the single short
broker instruction above instead of repeating competing discovery prompts.
The installer-owned `codebase-memory` skill remains unchanged on disk. When it
is invoked, the router's existing skill after-hook replaces its direct-tool
workflow with the same short packet instruction, preventing unavailable tool
calls and avoiding a second long instruction block. Matching uses a normalized
skill name beginning with `codebase-memory`, not one exact filename. A broker
omission returns a bounded `{ reason, query, symbol?, paths? }` next-call
suggestion and never names a raw MCP tool. Human operators retain the external
CLI for debugging; it is not granted to models.
Installer-created `codebase-memory`, `codebase-memory-scout`, and
`codebase-memory-auditor` agent profiles are disabled in effective router
configuration because their raw MCP permissions no longer exist. Their work is
covered by router-managed `researcher`, `explorer`, and `final-reviewer` roles,
which all receive brokered packet access and normal route attestation.

## Modes and permissions

The canonical modes are:

- `read`: no edits, writing shell commands, or Task delegation.
- `overlay-edit`: edit only a unique native Task worktree and return a bounded
  unified diff. This is the default for implementation.
- `direct-edit`: explicit opt-in for one exclusive writer.

`proposal-only` is accepted only as a migration alias for `read` and is never
written to new state.

All review roles are intrinsically read-only. They do not use implementation
modes or worktrees. Reviewers may concurrently inspect identical files or
separate ranges. Optional review evidence is recorded as a non-exclusive read
lease and never blocks implementation ownership.

## Automatic ownership contexts

Index tools publish metadata-only ownership contexts for the primary session.
An ownership context contains an opaque ID, workspace, branch, index revision,
canonical file, indexed symbol or block identity, exact range, and freshness
timestamp. It contains no source text.

Before routing an `implementer`, the controller must bind one current ownership
context:

1. If the Task supplies `ownership_ref`, resolve that exact unused context.
2. Otherwise, if exactly one current unused edit-capable context exists for the
   primary, consume it automatically.
3. Otherwise fail closed: zero contexts require bounded index/edit discovery;
   multiple contexts require `ownership_ref` to disambiguate.

This permits the common sequence `codebase_edit_context -> Task` with no manual
manifest. Parallel waves prepare several contexts and pass their opaque
`ownership_ref` values to corresponding Tasks.

For normal indexed files, the controller resolves the referenced index row and
hashes the current file and owned range internally. Oversized omitted files
continue to use `attest-fingerprinted-block`; its returned identity is accepted
as an ownership context. Callers never calculate or supply fingerprints.

## Canonical ownership lease

One immutable object replaces duplicated flat fingerprint and index fields:

```json
{
  "evidenceId": "sha256-of-canonical-evidence",
  "source": {
    "kind": "indexed-symbol",
    "file": "src/file.ts",
    "symbolId": "symbol-id",
    "range": [10, 20]
  },
  "freshness": {
    "workspace": "canonical-workspace",
    "branch": "branch",
    "indexRevision": "revision",
    "sourceHash": "sha256",
    "rangeHash": "sha256"
  }
}
```

`evidenceId` hashes the complete canonical object. Runtime records reference
this ID instead of copying fingerprint fields. Existing records are migrated
by constructing this object from legacy fields; incomplete legacy evidence is
readable for status but cannot authorize a new edit.

Ownership evidence and packet evidence intentionally remain separate record
types. `ownership-context.mjs` exports the one canonical path, range, JSON, and
hash implementation used by both types; provider-local IDs are excluded only
by the packet-evidence caller before hashing. Packet evidence cannot be
promoted into ownership without the existing authoritative index-row lookup and
source/range hash validation. This avoids divergent normalization and keeps the
edit boundary fail-closed.

## Automatic registration and lifecycle

At implementer dispatch, the controller atomically:

1. validates role and 10K ceiling;
2. resolves current ownership evidence;
3. chooses `overlay-edit` unless `read` or exclusive `direct-edit` was explicit;
4. creates an automatic group and segment from parent session plus Task call ID;
5. checks project-wide overlap;
6. creates a unique overlay worktree when applicable;
7. reserves candidate and ownership in one ledger transaction.

Disjoint ranges in one file may run concurrently as overlays. Overlapping
ranges, whole-file containment, hierarchical ownership, or direct-edit sharing
fail closed.

Lifecycle is:

```text
reserved -> returned -> integrated -> retained tombstone
        \-> failed/abandoned -> retained tombstone
```

Read leases terminate with the child. Spawn/provider failures release all
active reservations immediately. Returned implementation ownership remains
active until the primary integrates or abandons it. Integration and abandon
remove the active claim automatically while retaining a bounded audit
tombstone. TTL cleanup handles dead owners and interrupted sessions.

Primary sessions retain explicit stale-work recovery. Any primary in the same
canonical workspace may request abandonment of a non-terminal implementation
whose owning primary and bound child have exceeded the configured stale
heartbeat threshold. The controller, not the requester, determines staleness
from durable activity records. A live owner, active child, foreign workspace,
already integrated lease, or already abandoned lease cannot be reclaimed.
Successful stale abandonment records the reclaiming primary, prior owner,
reason, last activity, and timestamp in the tombstone and retires the active
ownership claim atomically. Managed children and review roles cannot request
stale abandonment.

## Primary integration

An overlay Task result carries a controller-issued integration handle and a
bounded unified diff. The primary invokes one `integrate-overlay` action with
that handle and diff. `integrate-overlay` is a primary-only capability:

- The caller must be the primary session that owns the automatic group and
  implementation lease.
- Managed children, every review role, another primary, and a child attempting
  to replay its parent's handle are rejected before validation or file access.
- Integration handles are opaque, single-use, workspace-bound, and expire with
  their implementation lease.
- No subagent receives permission to invoke `segment_control`,
  `integrate-overlay`, or an equivalent integration path.

The controller mechanically:

1. checks primary ownership and current evidence;
2. checks one exact file and range-contained hunks;
3. checks the source and range hashes;
4. applies the diff to the primary checkout;
5. rehashes the result;
6. records before/after evidence and integration time;
7. retires the active ownership lease;
8. marks remaining same-file returned overlays stale when their source base no
   longer matches.

No child integrates another child's work. The primary remains the actor that
accepts each change, while validation, application, and ledger cleanup are one
mechanical operation.

## Reviewer-assisted validation

The owning primary may dispatch a read-only `task-reviewer`, `re-reviewer`, or
`adversarial-reviewer` against a returned overlay before deciding whether to
integrate it. The router attaches the immutable ownership evidence, bounded
diff, implementer identity, and validation request to a non-exclusive review
lease. The reviewer may inspect the registered range and return findings, but
cannot edit, apply, validate through controller state, retire ownership, or
change lifecycle state.

Reviewer output is advisory evidence, not authorization. The ledger records a
bounded review verdict and reviewer candidate against the implementation
handle. The primary remains responsible for the decision, and
`integrate-overlay` always performs its own mechanical path, range, freshness,
and fingerprint checks regardless of any clean reviewer verdict. A reviewer
finding never applies or rejects a patch automatically; the primary either
dispatches an implementer fix, abandons the lease, or explicitly integrates.

## Separation of responsibilities

- `router-core.mjs`: role normalization, 10K ceiling, candidate filtering.
- `context-broker.mjs`: deterministic in-process semantic selection, bounded
  Codebase Memory fallback, evidence normalization, ranking, deduplication, and
  token allocation.
- `codebase-memory-mcp-client.mjs`: lazy persistent stdio MCP lifecycle,
  read-tool allowlist, exact workspace/project resolution, bounded queue, idle
  shutdown, and structured failure results.
- `context-packet-provider.mjs`: router-attested packet execution and ToolResult
  metadata; it delegates evidence composition to the broker.
- `ownership-context.mjs`: index context capture, canonical evidence, automatic
  registration, migration, freshness checks, and shared canonical
  path/range/JSON hashing.
- `overlay-diff.mjs`: unified-diff parsing, range validation, and bounded apply.
- `coordination.mjs`: transactions, leases, overlap, lifecycle, tombstones,
  waves, health, and cooldowns.
- `index.ts`: OpenCode hooks, tool wiring, and process-global lazy MCP client
  ownership; provider/query logic remains outside it.

Context-packet budgets remain role-based and independent of model routing.
Their rollout modes are not routing tiers. The federated broker replaces the
old text-slice packet composition while preserving read enforcement, role
budgets, expansion size, and rollback behavior.

## Compatibility and removal

- Read legacy `proposal-only` as `read`.
- Recover old profile aliases by public role only.
- Read/migrate active legacy segment records without creating new flat
  fingerprint fields.
- Remove profile policy, profile prompts, `full_context_justification`,
  profile-specific candidate maps, profile-specific aliases, and
  profile-selection audit fields after migration tests pass.
- Keep `codebase_packet` and its existing arguments compatible; add only bounded
  `paths`. Historical semantic-only packet calls retain semantic-only behavior
  when their intent is not structurally clear.
- Stop loading `cbm-augment.ts`, remove the separate Codebase Memory MCP
  registration and model-facing permission map, and disable index-owned routing
  hints only after broker integration tests pass. Keep direct semantic-index
  tools enabled as fallback.
- Keep `segment_control` for status, queue, explicit advanced registration,
  oversized-file attestation, integration, and abandon. Normal implementation
  no longer requires manual registration.

## Acceptance criteria

- Every fresh Task above 10K fails with split guidance.
- Every implementer has current ownership evidence and a ledger lease before a
  model starts.
- Exactly one current ownership context binds automatically; ambiguity fails.
- Default implementation uses `overlay-edit`; explicit `read` and exclusive
  `direct-edit` work as specified.
- Review roles are read-only, need no implementation mode, and never receive a
  worktree.
- Review roles can attach advisory validation evidence but cannot invoke any
  integration, lifecycle-mutation, or ownership-retirement action.
- Same-file disjoint overlays can run concurrently; conflicts fail atomically.
- One primary action validates, applies, records, and retires an overlay.
- `integrate-overlay` accepts only the owning primary and rejects children,
  reviewers, foreign primaries, replayed handles, and expired handles.
- A same-workspace primary can explicitly abandon a proven-stale,
  non-terminal implementation; live, foreign, integrated, or already abandoned
  work remains protected.
- No new durable record duplicates ownership fingerprints outside its canonical
  evidence object.
- `codebase_packet` runs only when requested and performs no model call,
  background indexing, source scan, or Task dispatch.
- Every primary and routed role can call `codebase_packet`; no model-facing role
  receives the raw MCP client or a generic MCP-call capability.
- Effective agent tool definitions contain one packet schema and none of the
  eleven prior `codebase-memory-mcp_*` schemas, reducing static prompt context
  without removing brokered graph capability.
- Legacy direct-memory agent profiles are disabled; their explorer, research,
  and audit work routes through packet-enabled managed roles.
- Primary, parent, child, sibling, and reviewer evidence histories remain
  strictly session-isolated.
- A query-only packet needs no mode choice, and invalid optional inputs return
  one correction before any provider runs.
- Discovery/source requests and semantic-graph hits start no Codebase Memory
  process; graph fallback follows the fixed argument/intent table.
- Federated packets deduplicate exact source and relationship evidence and
  never persist returned text in router state.
- Repeating an unchanged request in one session returns delta-only evidence;
  another session receives its own required evidence.
- Delta lookup uses no new store, considers at most 64 IDs from 30 minutes of
  existing packet records, and keeps packet metadata below 12 KiB per session.
- Codebase Memory evidence never grants a source-read or edit permit, and a
  stale semantic revision grants no permit.
- Either provider can fail independently with bounded omission metadata and no
  silent broad-read fallback.
- No third repository index, embedding store, graph cache, or file watcher is
  introduced by the router.
- The first graph fallback lazily starts one MCP server; later calls reuse it,
  concurrency is one per OpenCode process, at most eight calls queue, buffers
  remain bounded, and five-second read-call and 120-second idle limits apply.
- Latency and RSS benchmarks report the advisory thresholds in the resource
  section; deterministic lifecycle/resource gates, not host timing, determine
  pass/fail.
- Median delivered repository-context tokens fall at least 30% across 20
  representative packet-assisted tasks, with no unresolved missing-context
  failure and no more than a five-point increase in actionable rework.
- Candidate priority, capacity, diversity, cooldown, watchdog, packet, and
  audit behavior remain covered.
