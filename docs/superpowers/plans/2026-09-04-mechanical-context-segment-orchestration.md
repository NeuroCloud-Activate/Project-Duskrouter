# Mechanical Context and Segment Orchestration Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make context escalation, indexed edit ownership, segment modes, Task binding, proposal validation, and queue organization deterministic plugin behavior so the primary mainly supplies intent and performs final integration.

**Architecture:** Preserve the role-first scheduler and collapse repository work onto three durable primitives: packet permits, edit ownership records, and integration handles. The packet broker routes exact and graph intent internally; `codebase_edit_context` creates durable ownership; role-derived segment normalization selects read or isolated overlay execution; terminal child output is mechanically validated before an owning primary receives a single-use integration handle.

**Tech Stack:** TypeScript OpenCode plugin, JavaScript modules, Node test runner, SQLite semantic index and call edges, bounded Codebase Memory MCP client, lock-protected JSON coordinator, native Task worktrees.

**Spec:** `docs/superpowers/specs/2026-09-04-mechanical-context-segment-orchestration-design.md`

## Global Constraints

- Preserve the current public roles, candidate routes, 10,000-token handoff ceiling, concurrency, health, cooldown, watchdog, and review-diversity policies.
- Context remains packet-first, pull-based, role-budgeted, and delta-only.
- Semantic-index evidence is the only authority for source reads and edits; Codebase Memory remains project-scoped and advisory.
- Packet permits never become edit authority. Normal delegated ownership originates only from authoritative `codebase_edit_context` metadata.
- Durable state stores metadata, hashes, ranges, and counters only—never source, prompts, packet bodies, graph bodies, diffs, or review prose.
- Implementers default to isolated overlays. Review, research, and exploration roles are mechanically read-only.
- Only the owning primary may consume an integration handle and mutate the primary checkout.
- Never infer an ownership choice from Task order, prompt similarity, file size, or model output.
- Unindexed ordinary files remain ineligible for delegated edit ownership.
- The plugin never invokes a model, refreshes an index, retries a Task, accepts review findings, or integrates source automatically.
- Keep legacy manifests and explicit `validate-proposal` working through the compatibility window.
- Do not commit, amend, push, tag, or create a PR unless the user explicitly requests it during execution.
- Restart OpenCode after changing `.opencode` plugins, skills, agents, or policy before claiming live behavior.

---

### Task 1: Canonical role-derived segment execution

**Files:**
- Modify: `.opencode/plugins/model-selection-router/router-core.mjs`
- Modify: `.opencode/plugins/model-selection-router/router-core.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Test: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

**Interfaces:**
- Consumes: expected public role, optional requested stage/action/mode, same-file lane count, and explicit direct-edit override.
- Produces: `deriveSegmentExecution(input): { stage, action, mode, proposalOnly, mutable }`.

- [ ] **Step 1: Write failing role-canonicalization tests**

Add table-driven tests covering every public role. Include the observed defect:

```js
assert.deepEqual(
  deriveSegmentExecution({
    expectedRole: "adversarial-reviewer",
    requestedStage: "adversarial review",
    requestedAction: "review",
    requestedMode: "read",
    sameFileCount: 1,
  }),
  {
    stage: "adversarial review",
    action: "review",
    mode: "read",
    proposalOnly: true,
    mutable: false,
  },
)
```

Assert that all reviewer, researcher, and explorer roles remain read-only even
when a legacy manifest requests `direct-edit`. Assert implementers default to
`overlay-edit`; `direct-edit` is accepted only with an explicit override and one
exclusive file claim.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/router-core.test.mjs" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: the adversarial-review segment is normalized to `direct-edit`, or the
new helper is missing.

- [ ] **Step 3: Implement one execution derivation function**

Export and use this interface from `router-core.mjs`:

```js
export function deriveSegmentExecution({
  expectedRole,
  requestedStage,
  requestedAction,
  requestedMode,
  sameFileCount,
  explicitDirectEdit = false,
}) {
  const role = normalizeRole(expectedRole)
  const reviewStages = {
    "task-reviewer": "task review",
    "adversarial-reviewer": "adversarial review",
    "re-reviewer": "re-review",
    "final-reviewer": "final validation",
  }
  if (role in reviewStages) {
    return { stage: reviewStages[role], action: "review", mode: "read", proposalOnly: true, mutable: false }
  }
  if (role === "explorer" || role === "researcher") {
    return { stage: "discovery", action: "inspect", mode: "read", proposalOnly: true, mutable: false }
  }
  if (explicitDirectEdit) {
    if (sameFileCount !== 1) throw new Error("direct-edit requires one exclusive file claim")
    return { stage: requestedStage === "fix" ? "fix" : "implementation", action: "change", mode: "direct-edit", proposalOnly: false, mutable: true }
  }
  return { stage: requestedStage === "fix" ? "fix" : "implementation", action: "change", mode: "overlay-edit", proposalOnly: false, mutable: true }
}
```

Replace the independent `isMutableRaw !== "inspect"` and mode branches in
`segment_control register` with this helper. Build generated prompts and
coordinator records only from the canonical result. Reject conflicting legacy
fields with the canonical tuple in the error. Map canonical
`execution: "direct-edit"` to `explicitDirectEdit: true`; omission always
selects the isolated overlay. Accept `stage: "fix"` only for implementers.

- [ ] **Step 4: Verify GREEN and inspect the persisted record**

Run the Step 2 command. Expected: all tests pass, and a registered
`task-reviewer`, `adversarial-reviewer`, `re-reviewer`, or `final-reviewer`
records `mode: read`, `action: review`, and `proposalOnly: true`.

### Task 2: Durable ownership record storage

**Files:**
- Modify: `.opencode/plugins/model-selection-router/ownership-context.mjs`
- Modify: `.opencode/plugins/model-selection-router/ownership-context.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.test.mjs`

**Interfaces:**
- Consumes: canonical ownership evidence plus controller-only metadata.
- Produces: `recordOwnershipContext`, `claimOwnershipContext`, `releaseOwnershipContext`, and `listOwnershipContexts` coordinator methods.

- [ ] **Step 1: Write failing durable-store tests**

Cover one record created by coordinator instance A and claimed by instance B
using the same `statePath`. Assert isolation and expiry:

```js
const ref = await a.recordOwnershipContext({
  evidence,
  primarySessionId: "primary-a",
  originalWorkspace: workspace,
  originalFsPath: "src/a.ts",
  createdAt: now,
  expiresAt: now + 300_000,
})

const claimed = await b.claimOwnershipContext({
  primarySessionId: "primary-a",
  ownershipRef: ref,
  workspace,
  branch: "main",
  indexRevision: revision,
  now: now + 1,
})
assert.equal(claimed.evidence.evidenceId, evidence.evidenceId)
```

Add rejection tests for cross-primary, cross-workspace, wrong branch, wrong
revision, expired, consumed, replayed, and missing records. Assert serialized
state contains no source-like key or value.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/ownership-context.test.mjs" ".opencode/plugins/model-selection-router/coordination.test.mjs"
```

Expected: durable ownership methods are missing and process-local records do
not cross coordinator instances.

- [ ] **Step 3: Separate evidence construction from persistence**

Refactor `ownership-context.mjs` to expose:

```js
export async function buildOwnershipRecord(input) {
  const evidence = canonicalOwnershipEvidence({
    source: { kind, file: fileCanonical, symbolId: authoritativeSymbolId, range },
    freshness: { workspace: workspaceCanonical, branch, indexRevision, sourceHash, rangeHash },
  })
  return {
    evidence,
    privateMetadata: {
      primarySessionId,
      originalWorkspace,
      originalFsPath,
      databasePath,
      createdAt,
      expiresAt: createdAt + EXPIRY_MS,
    },
  }
}
```

Keep canonical DB-row validation, branch/revision checks, file/range hashing,
five-minute expiry, and oversized-file attestation unchanged. Make the current
`captureOwnershipContext` a compatibility wrapper; new production calls persist
through the coordinator rather than relying on `globalThis`.

- [ ] **Step 4: Add lock-protected coordinator methods**

Store bounded records under an `ownershipContexts` state key. Claim and consume
inside one transaction. Strip source-like keys using the same defensive policy
as `recordPacket`; cleanup removes expired and terminal records without
changing active implementation leases.

- [ ] **Step 5: Verify GREEN**

Run the Step 2 command. Expected: all ownership and coordinator tests pass,
including the two-instance cross-process simulation.

### Task 3: Edit-context ownership bridge and automatic Task binding

**Files:**
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Modify: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/ownership-context.mjs`
- Test: `.opencode/plugins/model-selection-router/ownership-context.test.mjs`

**Interfaces:**
- Consumes: authoritative metadata returned by `codebase_edit_context` and a fresh implementer Task.
- Produces: `extractEditContextOwnership(output)` and one durable `ownershipRef` attached to tool metadata.

- [ ] **Step 1: Write a failing live-contract integration test**

Create a fake bounded edit-context result with authoritative metadata:

```js
{
  output: "bounded source",
  metadata: {
    indexRevision: revision,
    branch: "main",
    ownership: {
      file: "src/a.ts",
      symbolId: "sym-a",
      kind: "indexed-symbol",
      range: [1, 20],
    },
  },
}
```

Invoke the router's `tool.execute.after` hook for `codebase_edit_context`, then
construct a second plugin instance over the same coordinator state and dispatch
one implementer without a protocol binding. Assert the Task receives the same
ownership, isolated overlay worktree, and no source text in durable state.

Also test zero contexts, multiple contexts, stale revision, and metadata that
lacks an authoritative indexed identity. Multiple candidates must list bounded
opaque refs, files, symbols, and ranges without consuming any record.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test --test-name-pattern "edit-context ownership|automatic ownership binding" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: the edit-context after-hook does not durably create ownership, or the
second plugin instance reports zero contexts.

- [ ] **Step 3: Implement the metadata-only bridge**

Add:

```ts
function extractEditContextOwnership(output: unknown): {
  file: string
  symbolId: string
  kind: string
  range: [number, number]
  indexRevision: string
  branch: string
} | null
```

The extractor accepts only structured metadata; it never parses rendered tool
text. The after-hook calls `buildOwnershipRecord`, persists it through the
coordinator, and attaches only `{ ownershipRef, file, symbolId, range }` to
result metadata.

- [ ] **Step 4: Bind unique ownership mechanically**

On fresh implementer dispatch, call `claimOwnershipContext` when no registered
segment binding exists. Bind exactly one current record. Keep explicit
`ownership_ref` and registered segment binding higher priority. Return one
actionable error for zero or multiple records.

- [ ] **Step 5: Verify GREEN**

Run the Step 2 command and the complete ownership-context suite. Expected: all
tests pass and the live contract proves creation, durability, uniqueness, and
consumption.

### Task 4: Canonical manifests, actionable errors, and project queue

**Files:**
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Modify: `.opencode/plugins/model-selection-router/index-integration.mjs`
- Modify: `.opencode/plugins/model-selection-router/index-integration.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.test.mjs`
- Test: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

**Interfaces:**
- Consumes: minimal segment manifest and current index rows.
- Produces: `normalizeSegmentManifest`, `listIndexedOwnershipAlternatives`, canonical segment records, and optional-group queue output.

- [ ] **Step 1: Write failing minimal-manifest tests**

Register three distinct indexed files without stage, action, mode, anchors, or
fingerprints:

```json
[
  {"segment_id":"manifest","file":"manifest.json","scope":{"whole_file":true},"expected_role":"implementer","expected_outcome":"Bump manifest version","dependencies":[]},
  {"segment_id":"versions","file":"versions.json","scope":{"whole_file":true},"expected_role":"implementer","expected_outcome":"Add version map entry","dependencies":[]},
  {"segment_id":"changelog","file":"CHANGELOG.md","scope":{"whole_file":true},"expected_role":"implementer","expected_outcome":"Add release notes","dependencies":[]}
]
```

Assert first-call success, derived overlay modes, indexed anchors/fingerprints,
ready states, and returned binding references. Add legacy-field conflict tests.

Add failure tests proving an invalid block response contains at most five exact
indexed alternatives and says `no integration group was created`. A subsequent
status request may still report unknown group, but the registration response
must make that state explicit.

- [ ] **Step 2: Write failing queue tests**

Create ready and blocked groups in two workspaces. Assert:

```js
const projectQueue = await coordinator.segmentQueue({ workspace: "/ws-a" })
assert.deepEqual(projectQueue.groups.map(g => g.groupId).sort(), ["g-a", "g-b"])
assert.ok(projectQueue.groups.every(g => g.workspace === "/ws-a"))
```

The tool action `queue` must accept omitted `integration_group` and must never
return foreign-workspace groups.

- [ ] **Step 3: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/index-integration.test.mjs" ".opencode/plugins/model-selection-router/coordination.test.mjs" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: minimal manifests fail shape validation, ownership alternatives are
absent, or queue requires a group.

- [ ] **Step 4: Implement canonical normalization and alternatives**

Normalize `scope.ownership_ref`, `scope.whole_file`, and
`scope.owned_symbol`. Resolve index identity before deriving mode. Add:

```js
export function listIndexedOwnershipAlternatives(database, relativePath, limit = 5) {
  const symbols = database.all(
    "SELECT id, name, file_path, start_line, end_line FROM symbols WHERE lower(replace(file_path,char(92),'/'))=lower(?) ORDER BY start_line, end_line, name LIMIT ?",
    normalize(relativePath),
    limit,
  )
  const chunks = database.all(
    "SELECT chunk_id, file_path, start_line, end_line FROM chunks WHERE lower(replace(file_path,char(92),'/'))=lower(?) ORDER BY start_line, end_line LIMIT ?",
    normalize(relativePath),
    limit,
  )
  const wholeFile = chunks.length
    ? { file: relativePath, wholeFile: true, start: 1, end: Math.max(...chunks.map(row => Number(row.end_line))) }
    : null
  return { symbols, chunks, wholeFile }
}
```

Populate each result with ID, canonical file, exact range, and kind. Never
suggest arbitrary ranges or oversized attestation for normally indexed files.
Legacy fields remain accepted only when they match canonical derivation.

- [ ] **Step 5: Auto-bind only a unique ready registered lane**

When a fresh Task has no explicit segment binding, atomically query ready lanes
owned by the same primary and matching the requested public role. Bind one
result; return bounded group/segment choices for multiple results; leave every
candidate unconsumed on ambiguity. Keep the portable `Segment binding:` line as
the explicit parallel-wave path until the native Task API exposes segment
fields.

- [ ] **Step 6: Implement optional-group queue and verify GREEN**

Make `segment_control queue` call the workspace-filtered aggregate when no
group is supplied. Run the Step 3 command. Expected: all tests pass.

### Task 5: Isolated whole-file overlays

**Files:**
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Modify: `.opencode/plugins/model-selection-router/overlay-diff.mjs`
- Modify: `.opencode/plugins/model-selection-router/overlay-diff.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

**Interfaces:**
- Consumes: indexed whole-file ownership, base hash/line count, and one-file unified diff.
- Produces: `validateWholeFileOverlayDiff(diff, ownership)` plus existing atomic integration handle flow.

- [ ] **Step 1: Write failing whole-file overlay tests**

Cover a JSON one-line replacement, Markdown insertion at EOF, deletion that
shrinks the file, and simultaneous distinct-file overlays. Add rejection cases
for a second file, rename, create/delete headers, binary patch, symlink, path
traversal, old-side hunk beyond base EOF, and stale base hash.

Include an EOF insertion such as:

```diff
--- a/CHANGELOG.md
+++ b/CHANGELOG.md
@@ -20,0 +21,4 @@
+## 0.8.38
+
+- Mechanical orchestration.
+
```

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test --test-name-pattern "whole-file overlay" ".opencode/plugins/model-selection-router/overlay-diff.test.mjs"
```

Expected: preflight rejects `overlay-edit + whole_file` or new-side growth is
rejected by frozen anchors.

- [ ] **Step 3: Implement file-level overlay validation**

Keep bounded block validation unchanged. For `wholeFile === true`, validate the
single canonical path and require old-side hunks to fall within
`1..baseLineCount`, allowing zero-count insertion at `baseLineCount + 1`.
Permit new-side line-count changes. Reuse the existing temporary-buffer parse,
current base-hash check, and atomic replacement.

- [ ] **Step 4: Remove only the obsolete preflight prohibition**

Allow `overlay-edit` with indexed `whole_file`; continue rejecting
`whole_file` coexistence with any other active claim on the same file. Keep
direct-edit exclusive and opt-in.

- [ ] **Step 5: Verify GREEN**

Run the Step 2 command and all plugin integration tests. Expected: whole-file
growth/shrinkage passes, every unsafe diff case fails before mutation, and
distinct-file overlays remain independent.

### Task 6: Automatic terminal proposal validation

**Files:**
- Modify: `.opencode/plugins/model-selection-router/coordination.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Modify: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

**Interfaces:**
- Consumes: terminal implementer result, bound lease/segment, and returned unified diff.
- Produces: `validateReturnedImplementation` and an integration-ready single-use handle.

- [ ] **Step 1: Write failing lifecycle tests**

Simulate child completion for valid, malformed, stale, out-of-range, wrong-file,
empty, and multi-file diffs. Assert the durable sequence:

```text
returned -> validated -> integration-ready
returned -> rejected
```

Assert no path mutates source, reviewer completion creates no integration
handle, and duplicate terminal events are idempotent.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test --test-name-pattern "automatic proposal validation|integration-ready" ".opencode/plugins/model-selection-router/coordination.test.mjs" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: returned children require separate primary `validate-proposal` and
`issue-integration-handle` actions.

- [ ] **Step 3: Implement automatic validation on terminal return**

Add:

```ts
async function validateReturnedImplementation(route: Route, resultText: string): Promise<{
  state: "integration-ready" | "rejected"
  integrationHandle?: string
  reason?: string
}> {
  const binding = await resolveReturnedBinding(route)
  if (binding.expectedRole !== "implementer") return { state: "rejected", reason: "review output is advisory" }
  const diff = extractSingleUnifiedDiff(resultText)
  await revalidateIndexedSegment({ workspace: binding.workspace, segment: binding.segment })
  assertOverlayDiff(binding.segment, diff)
  await coordinator.validateProposal({
    groupId: binding.groupId,
    segmentId: binding.segmentId,
    filePath: binding.filePath,
    baseFingerprint: binding.baseFingerprint,
    anchorFingerprint: binding.segmentFingerprint,
    proposalText: diff,
  })
  const integrationHandle = await issueIntegrationHandle(binding)
  return { state: "integration-ready", integrationHandle }
}
```

Resolve the bound lease or segment, extract exactly one textual unified diff,
revalidate current index identity/fingerprints, call the existing proposal and
overlay validators, then issue the handle atomically. Record no diff body.
Keep explicit `validate-proposal` and `issue-integration-handle` actions as
idempotent compatibility paths.

- [ ] **Step 4: Verify GREEN**

Run the Step 2 command. Expected: valid implementer output becomes
integration-ready automatically; invalid output becomes rejected with bounded
diagnostics; source remains unchanged until `integrate-overlay`.

### Task 7: Authoritative local relationship routing

**Files:**
- Modify: `.opencode/plugins/model-selection-router/context-broker.mjs`
- Modify: `.opencode/plugins/model-selection-router/context-broker.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/context-packet-provider.mjs`
- Modify: `.opencode/plugins/model-selection-router/context-packet-provider.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/index-integration.mjs`

**Interfaces:**
- Consumes: unique semantic symbol identity and bounded relationship/dependency intent.
- Produces: `indexGraph.directRelationships(symbolId)` and `indexGraph.shortestPath(fromId, toId, maxDepth)` evidence.

- [ ] **Step 1: Write failing intent and graph-adapter tests**

Assert `who calls planContextRequest?` resolves one semantic symbol and returns
sorted local `call_edges` relationships under priority 2. Assert a two-endpoint
dependency request uses a bounded local shortest path. An ambiguous symbol must
return `choose-symbol`; it must not invoke Codebase Memory or guess.

Also assert ordinary discovery containing incidental words such as `changed`
or `diff` does not lose semantic evidence unless the request is explicitly
branch-impact intent.

- [ ] **Step 2: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/context-broker.test.mjs" ".opencode/plugins/model-selection-router/context-packet-provider.test.mjs"
```

Expected: relationship evidence is absent because `semanticGraph` is null, or
incidental keywords route to graph-only impact.

- [ ] **Step 3: Implement a bounded local index-graph adapter**

Expose an adapter backed by the current read-only semantic SQLite database:

```js
{
  directRelationships: async ({ symbolId, direction, limit }) => relationshipItems,
  shortestPath: async ({ fromSymbolId, toSymbolId, maxDepth }) => relationshipItems,
}
```

Require resolved indexed IDs, cap result count and traversal depth, sort
deterministically, and include the semantic revision. Replace the vestigial
`semanticGraph` branch with this adapter.

- [ ] **Step 4: Keep Codebase Memory advisory and selective**

Use the existing MCP client only for path coverage, branch impact,
architecture/community evidence, or a fully specified graph fact unavailable
locally. Do not call `trace_path` for a single-ended caller query. Preserve
fail-soft graph omissions and zero graph-derived read/edit permits.

- [ ] **Step 5: Verify GREEN**

Run the Step 2 command. Expected: local relationship evidence is present,
ambiguous symbols remain bounded choices, and semantic-only packets start no
Codebase Memory process.

### Task 8: Structured packet completion and grep-fallback metrics

**Files:**
- Modify: `.opencode/plugins/model-selection-router/context-broker.mjs`
- Modify: `.opencode/plugins/model-selection-router/context-broker.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/context-packet-provider.mjs`
- Modify: `.opencode/plugins/model-selection-router/context-packet-provider.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.test.mjs`
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Test: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

**Interfaces:**
- Consumes: normalized packet evidence, omitted kinds, coverage state, and managed/primary route identity.
- Produces: `PacketNextAction` metadata and privacy-safe effectiveness counters.

- [ ] **Step 1: Write failing next-action tests**

Cover `complete`, `expand`, `choose-symbol`, `coverage-gap`, and
`primary-exact-fallback`. Assert managed children never receive
`primary-exact-fallback`. A primary receives it only when the request requires
exhaustive lexical verification and relevant indexed coverage is incomplete.

Assert ordinary exact symbols resolve through definition/call graph before any
fallback. Repeated packet expansion must remain delta-only.

- [ ] **Step 2: Write failing metric tests**

Add aggregate-only counters:

```js
{
  packetIntentCounts: {},
  exactResolved: 0,
  relationshipResolved: 0,
  coverageGaps: 0,
  grepFallbackSuggested: 0,
  grepFallbackUsed: 0,
  grepBlocked: 0,
  ownershipCreated: 0,
  ownershipAutoBound: 0,
  ownershipAmbiguous: 0,
  registrationRejected: 0,
  automaticValidationPassed: 0,
  automaticValidationRejected: 0,
}
```

Persist only numeric aggregates and bounded enum keys.

- [ ] **Step 3: Verify RED**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/context-broker.test.mjs" ".opencode/plugins/model-selection-router/context-packet-provider.test.mjs" ".opencode/plugins/model-selection-router/coordination.test.mjs" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: packet metadata lacks structured completion and scorecard counters.

- [ ] **Step 4: Implement next-action composition and managed filtering**

Derive one next action after evidence allocation. Keep the rendered footer short
and secondary to structured metadata. Rewrite or remove generic grep handoffs;
managed children receive bounded index actions only. Primaries receive grep
fallback only from `coverage-gap` reasoning after a packet.

- [ ] **Step 5: Implement aggregate metrics and verify GREEN**

Record counters through the existing coordinator scorecard transaction. Run the
Step 3 command. Expected: all tests pass and state contains no query, path,
symbol, pattern, source, or result text.

### Task 9: Instructions, catalog, migration, and full validation

**Files:**
- Modify: `AGENTS.md`
- Modify: `.opencode/skills/model-selection/SKILL.md`
- Modify: `README.md`
- Modify: `docs/superpowers/plan-catalog.json`
- Modify: `C:\Users\<user>\.config\opencode\AGENTS.md`
- Test: `.opencode/plugins/model-selection-router/*.test.mjs`

**Interfaces:**
- Consumes: finalized packet, ownership, segment, queue, validation, and scorecard behavior.
- Produces: one concise cross-project operating contract and a refreshed project plan catalog.

- [ ] **Step 1: Replace instruction-driven state machines**

Document only the remaining primary actions:

```text
Request one packet for repository work.
Use codebase_edit_context before delegated edits.
State lane outcomes and dependencies; the plugin derives mode, stage, bounds, fingerprints, and lifecycle.
Resolve only reported ambiguity.
Integrate accepted output with the single-use handle.
```

Remove instructions that ask primaries to select normal modes, construct
anchors/fingerprints, retry manifest shapes, manually validate returned
overlays, or poll one group when the project queue is sufficient. Preserve
packet-first, project isolation, no child grep, no automatic retry, advisory
review, and primary-only integration.

- [ ] **Step 2: Add migration and compatibility tests**

Test legacy detailed manifests that agree with canonical derivation, reject
conflicting legacy modes, preserve existing active leases unchanged, and keep
manual validation/handle actions idempotent. Add rollback-flag tests disabling
automatic binding and whole-file overlay without bypassing ownership checks.

- [ ] **Step 3: Run focused suites**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/router-core.test.mjs" ".opencode/plugins/model-selection-router/ownership-context.test.mjs" ".opencode/plugins/model-selection-router/context-broker.test.mjs" ".opencode/plugins/model-selection-router/context-packet-provider.test.mjs" ".opencode/plugins/model-selection-router/overlay-diff.test.mjs" ".opencode/plugins/model-selection-router/coordination.test.mjs" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: zero failures.

- [ ] **Step 4: Run the complete suite and static checks**

Run:

```powershell
node.exe --test ".opencode/plugins/model-selection-router/*.test.mjs"
git diff --check
node.exe -e "JSON.parse(require('node:fs').readFileSync('docs/superpowers/plan-catalog.json','utf8')); console.log('catalog json ok')"
```

Expected: all tests pass, no whitespace errors, and the catalog parses.

- [ ] **Step 5: Restart and run the live smoke matrix**

After restarting OpenCode, verify:

1. one primary packet performs semantic discovery without grep;
2. one exact caller request returns local call-edge evidence;
3. one `codebase_edit_context` result auto-binds a single implementer across a
   fresh hook instance;
4. one three-file whole-file overlay group registers first try;
5. one reviewer segment remains read-only in ledger and injected prompt;
6. one valid returned overlay becomes integration-ready but leaves source
   unchanged;
7. one project-wide queue excludes a foreign workspace; and
8. one ambiguous ownership case returns choices without consuming them.

Expected: no trial registration loop, no managed grep call, no automatic source
mutation, and no source-like durable state.

- [ ] **Step 6: Refresh plan memory and report evidence**

Call `plan_memory refresh`. Expected: catalog state `present`, this plan visible
with its current status, and the supersession link from
`role-first-mechanical-router` resolved. Report exact test counts, smoke results,
changed files, and the required restart boundary without claiming unobserved
live behavior.
