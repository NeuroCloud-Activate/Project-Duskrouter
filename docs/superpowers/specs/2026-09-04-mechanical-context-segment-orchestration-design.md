# Mechanical Context and Segment Orchestration Design

## Goal

Reduce primary-session coordination to semantic decisions while the plugin
mechanically performs context routing, ownership capture, mode selection,
segment registration, Task binding, proposal validation, queue organization,
and recoverable lifecycle bookkeeping.

The normal implementation path becomes:

```text
packet permit -> edit ownership -> implementation lease -> integration handle
```

The primary still decides what work to request, resolves genuine ambiguity,
dispatches agents, evaluates advisory reviews, and performs the final source
integration. The plugin never performs an AI call, guesses an ambiguous seam,
refreshes an index, retries a failed Task, or integrates source autonomously.

## Scope and supersession

This design supersedes the context, ownership, segment, and primary-workflow
decisions in `2026-09-02-role-first-mechanical-router-design.md`. It preserves
that design's public roles, candidate policy, 10,000-token handoff ceiling,
provider capacity and cooldown behavior, project isolation, reviewer diversity,
watchdog behavior, and primary-only integration boundary.

It also preserves these security boundaries:

- only current semantic-index evidence may authorize source reads or edits;
- Codebase Memory evidence is project-scoped and advisory;
- packet evidence does not itself grant edit authority;
- reviewer output cannot mutate ownership or integration state;
- source integration requires an owning-primary, single-use handle;
- unindexed ordinary files do not receive delegated edit authority;
- no context or coordination path stores source text in durable state.

## Evidence motivating the change

The observed workflow has correct fail-closed controls but exposes their state
machine to the primary through instructions and trial-and-error errors.

One release session produced five registration failures in sequence:

1. `overlay-edit` combined with `whole_file`;
2. an invented block name and non-indexed bounds;
3. oversized-file attestation for a normally indexed file;
4. complete JSON text used as an exact block identity; and
5. status requested for an integration group whose atomic registration failed.

It then dispatched three implementers without ownership and received three
`zero ownership contexts` failures. An adversarial review confirmed that the
same rules are repeated in instruction text even though the plugin already has
the index, role, file grouping, fingerprints, and mode information needed to
derive most of them.

The review also exposed a concrete canonicalization defect: a segment
registered with `expected_role: adversarial-reviewer`, `action: review`, and
`mode: read` was persisted and injected into its child prompt as
`mode: direct-edit`. The implementation currently treats every action except
`inspect` as mutable. Reviewer tools remain denied elsewhere, but the ledger
and prompt contradict the safety contract.

Context routing has a parallel gap. Relationship intent advertises
`trace_path`, while execution uses only an optional `semanticGraph` dependency
that defaults to `null`. The configured Codebase Memory provider is used for
coverage and impact but not this relationship branch. Generic semantic-tool
footers then recommend grep even when authoritative definition and call-graph
tools can answer the next question.

## Design principles

1. **Derive, do not instruct.** If the plugin has sufficient trusted state to
   choose a safe mode or next operation, it makes the choice mechanically.
2. **Ambiguity remains explicit.** Multiple valid ownership seams, unclear Task
   decomposition, and review judgment return bounded choices to the primary.
3. **One source of authority per decision.** The semantic index authorizes
   source access; the local call graph supplies authoritative indexed
   relationships; Codebase Memory adds advisory coverage, impact, and
   architecture evidence.
4. **Safe defaults require fewer fields.** Implementers default to isolated
   overlays; non-implementers are read-only; indexed bounds and fingerprints
   are never copied by hand.
5. **State transitions are durable and idempotent.** Every reservation,
   validation, return, integration, abandonment, and release is coordinated in
   the project ledger.
6. **Context remains pull-based and bounded.** A session requests one packet;
   the plugin resolves the intent internally without injecting unsolicited
   repository text into the primary context.

## Three mechanical primitives

### Packet permit

A packet permit records the current workspace, branch, semantic revision,
session, evidence IDs, permitted indexed ranges, and bounded omission metadata.
It authorizes bounded reads only. It cannot be promoted to edit authority.

### Edit ownership

`codebase_edit_context` is the sole normal bridge from indexed discovery to
delegated edit authority. Its successful result must atomically produce one
metadata-only ownership record containing canonical file, indexed symbol or
chunk identity, range, revision, branch, source hash, range hash, primary
session, creation time, and expiry.

Ownership records are durable project-ledger entries rather than a
process-local `globalThis` map. Exactly one current unused ownership record may
auto-bind an implementer. Multiple records fail with bounded handles and
identities; zero records fail with one `codebase_edit_context` instruction.

### Integration handle

A returned overlay is mechanically parsed and revalidated against its current
ownership record. Success creates an opaque, workspace-bound, owning-primary,
single-use integration handle. Only `integrate-overlay` may consume it and
mutate the primary checkout atomically.

## Mechanical context resolver

`codebase_packet` remains the one required repository-orientation call. The
provider classifies intent and runs the bounded adapters itself:

| Intent | Mechanical provider path | Authority |
| --- | --- | --- |
| Conceptual discovery | semantic search with file diversity | semantic index |
| Exact symbol structure | authoritative definition lookup | semantic index |
| Direct callers/callees | unique symbol resolution, then local indexed call edges | semantic index |
| Dependency path | unique endpoint resolution, then local bounded graph path | semantic index |
| Specific-path coverage | local index coverage, then brokered Codebase Memory coverage if needed | local authority plus advisory graph |
| Branch impact | local changed-symbol/caller evidence plus bounded Codebase Memory impact | local authority plus advisory graph |
| Architecture/community | bounded Codebase Memory graph evidence, cross-checked against indexed files | advisory graph |

The broker does not invoke Codebase Memory `trace_path` for a single-ended
"who calls X" request. Direct relationships come from current local
`call_edges`; Codebase Memory is used when it adds coverage, impact, community,
or a fully specified cross-symbol path that the local graph cannot supply.

The dead `semanticGraph` contract is replaced by an explicit local index-graph
adapter or removed. Provider selection remains a fixed table and is never a
model or primary choice.

### Structured completion and expansion

Packet metadata adds:

```ts
type PacketNextAction =
  | { kind: "complete" }
  | { kind: "expand"; packetId: string; expansionQuery: string; omittedKinds: string[] }
  | { kind: "choose-symbol"; candidates: Array<{ symbolId: string; file: string; range: [number, number] }> }
  | { kind: "coverage-gap"; paths: string[]; reason: string }
  | { kind: "primary-exact-fallback"; pattern: string; paths: string[]; reason: string }
```

The returned text remains delta-only and role-budgeted. Exact intent may make
bounded internal adapter calls within the same packet budget; it does not
silently expand the delivered token budget. Additional source evidence uses the
existing `packetId` plus `expansionQuery` path.

`primary-exact-fallback` is emitted only when exhaustive lexical verification
is materially required and indexed coverage is absent or explicitly
incomplete. Managed children never receive that action. Primary grep remains a
post-packet fallback, not a default. A new lexical-index tool is deferred until
effectiveness metrics show residual demand that existing exact definition,
call-graph, context, and semantic-search tools cannot satisfy.

## Mechanical ownership and registration

### Edit-context bridge

The router verifies the live `codebase_edit_context` provider contract with an
integration test. If the provider does not already persist compatible
ownership, the router's tool after-hook normalizes its authoritative metadata,
rehashes through the existing ownership validator, and writes the durable
record. Text parsing is not ownership authority.

The bridge attaches only an opaque `ownershipRef` and bounded identity summary
to tool metadata. It never appends source text to the ledger or primary prompt.

### Minimal manifest

The canonical segment manifest requires only fields the primary must decide:

```json
{
  "segment_id": "unique-lane",
  "file": "src/file.ts",
  "scope": { "ownership_ref": "opaque-ref" },
  "expected_role": "implementer",
  "expected_outcome": "Observable result",
  "dependencies": []
}
```

`scope` may alternatively be `{ "whole_file": true }` or
`{ "owned_symbol": "ExactIndexedName" }`. Arbitrary block labels and copied
fingerprints are not canonical inputs. An exact bounded block is supplied by an
`ownership_ref` returned from indexed edit context or by exact indexed identity,
never by prose guessing.

An optional `execution: "direct-edit"` is the sole canonical advanced override.
It is accepted only for an implementer with one exclusive indexed file claim.
Omitting `execution` always selects the safer isolated overlay. An optional
`stage: "fix"` remains a semantic primary declaration when the lane responds to
an earlier review finding; all other stages derive from role.

Legacy manifest fields remain accepted for compatibility. The plugin rejects a
legacy stage, action, mode, anchor, or fingerprint that conflicts with the
derived canonical result and returns the canonical fragment. It never silently
honors a weaker mode.

### Role-derived execution

| Expected role | Derived stage | Derived action | Derived mode |
| --- | --- | --- | --- |
| `implementer` | `implementation` or registered `fix` | `change` | `overlay-edit` |
| `explorer`, `researcher` | `discovery` | `inspect` | `read` |
| `task-reviewer` | `task review` | `review` | `read` |
| `adversarial-reviewer` | `adversarial review` | `review` | `read` |
| `re-reviewer` | `re-review` | `review` | `read` |
| `final-reviewer` | `final validation` | `review` | `read` |

Reviewer and research roles are immutable regardless of supplied action or
mode. `direct-edit` is an explicit advanced override for one exclusively owned
file and is never inferred from omission of `mode`.

### Whole-file overlays

An indexed whole file may use the same isolated overlay workflow as a bounded
symbol. Whole-file validation is path-based rather than frozen-new-range based:

- exactly one existing regular file is changed;
- no rename, create, delete, binary patch, symlink, or path traversal appears;
- every old-side hunk begins within the base file;
- new-side line growth or shrinkage is allowed because the whole file is owned;
- the current base file hash must still match registration evidence;
- application occurs in a temporary buffer followed by atomic replacement.

Bounded symbol/block overlays retain strict old- and new-side anchor
containment. Whole-file ownership cannot coexist with another active claim on
the same file. Distinct whole-file overlays may run concurrently in isolated
Task worktrees.

### Unindexed files

An ordinary unindexed file remains ineligible for delegated edit ownership.
The plugin returns exactly two safe choices: refresh the project index, or have
the primary edit the file directly. Fingerprinted-block attestation remains
restricted to controller-proven deliberately oversized omitted files.

## Task binding and lifecycle

For a single ready ownership record matching the role, Task dispatch binds it
atomically without a prompt protocol line. For a single ready registered lane,
the same automatic binding applies. Multiple eligible records or lanes return
bounded identifiers and require an explicit `ownership_ref` or portable
`Segment binding:` line; dispatch order is never used as an ownership guess.

The lifecycle is:

```text
prepared -> reserved -> active -> returned -> validated -> integration-ready
                                               |                 |
                                               v                 v
                                            rejected          integrated -> completed

Any non-terminal state may become failed, stalled, stale, or abandoned through
the existing controller-owned recovery paths.
```

Proposal validation runs automatically on the terminal child result and calls
the same fail-closed validator exposed by `segment_control validate-proposal`.
The explicit action remains for compatibility and diagnostics. Validation
never applies the patch; it only records evidence and issues an integration
handle.

Reviewer returns record advisory findings and review completion. They never
advance an implementation from validated to integrated, retire ownership, or
receive an integration handle.

## Mechanical queue, errors, and recovery

`segment_control register` remains atomic. Success returns canonical segments,
their derived modes, ready/blocked state, and any required binding references.
Failure states explicitly that no group was created.

Resolution errors include at most five current legal alternatives:

- exact symbol ID, file, and indexed bounds;
- exact chunk ID and bounds;
- indexed whole-file ownership when available; or
- the unindexed-file refresh/primary-edit blocker.

No error recommends arbitrary anchors, copied source text, or
fingerprinted-block attestation for a normally indexed file.

`segment_control queue` accepts an optional group. With a group it returns that
group's ready and blocked lanes. Without a group it returns a workspace-filtered
project view, matching `status`. Foreign workspaces and foreign-primary
mutation remain rejected.

Provider failure release, capacity cooldown, watchdog escalation, stale-owner
detection, completion tombstones, and crash-safe pending integration remain
mechanical. The plugin does not automatically retry a Task because a retry is a
new model invocation and may duplicate partial work.

## Primary responsibilities

The primary retains only decisions that require semantic or mutation judgment:

1. decompose the user request into outcomes and genuine dependency seams;
2. select among multiple valid ownership candidates;
3. dispatch a replacement after inspecting a failed or stalled child;
4. evaluate advisory review findings and request rework;
5. decide whether to refresh an index or directly edit an unindexed file; and
6. invoke `integrate-overlay` for accepted validated output.

The primary does not choose providers, models, token budgets, graph tools,
normal execution modes, stages, actions, anchors, fingerprints, worktree names,
candidate order, retry timing, or lifecycle transitions.

## Durable state and privacy

Durable ownership records live in the existing lock-protected project ledger
and are bounded by workspace, branch, semantic revision, primary session,
evidence identity, and expiry. Migration accepts current process-local records
only during the originating process lifetime; new records are durable-only.

The ledger stores hashes, IDs, ranges, timestamps, modes, state, and bounded
errors. It stores no packet source, edit-context source, diff body, graph body,
prompt, or review prose. Integration handles remain opaque and single-use.

## Metrics

The on-demand scorecard adds privacy-safe counters for:

- packet intent and provider path;
- exact symbol and relationship resolution;
- packet expansions and coverage gaps;
- grep fallback suggested, used, and blocked;
- edit-context ownership records created, auto-bound, ambiguous, expired, and
  rejected;
- registration attempts and retries before success;
- role-derived mode corrections;
- automatic proposal validation outcomes;
- project-wide queue requests; and
- whole-file overlay validation and integration outcomes.

No metric retains query, path, symbol, prompt, source, diff, or review text.

## Compatibility and rollout

Rollout is staged and fail-closed:

1. correct reviewer immutability and queue semantics;
2. verify and make edit-context ownership durable;
3. add canonical manifest derivation and actionable alternatives;
4. support whole-file overlays and automatic proposal validation;
5. replace dead relationship routing with the local index-graph adapter;
6. add structured packet completion and fallback metrics; and
7. simplify instructions after deterministic integration tests pass.

Legacy manifests and manual `validate-proposal` remain available during one
compatibility window. Existing active leases retain their recorded mode and
lifecycle; they are not migrated in place. A rollback flag may disable new
automatic binding and whole-file overlays without weakening existing ownership
checks.

## Acceptance criteria

1. A review segment can never be persisted or prompted as mutable, regardless
   of supplied action or mode.
2. A successful `codebase_edit_context` call produces one durable,
   metadata-only ownership record usable across plugin hook instances.
3. One current ownership record auto-binds an implementer; zero and multiple
   records fail once with actionable bounded choices.
4. A distinct-file three-lane release manifest registers on its first valid
   call without primary-supplied modes, stages, anchors, or fingerprints.
5. Invalid registration reports legal indexed alternatives and explicitly
   reports that no group was created.
6. Indexed whole-file overlays safely support line growth and shrinkage, while
   bounded overlays remain range-contained.
7. Returned overlays are automatically validated but never automatically
   integrated.
8. Relationship packets return authoritative local call-edge evidence when a
   unique indexed symbol resolves.
9. Managed children make zero grep calls after bounded indexed handoff; primary
   grep fallback is suggested only for explicit coverage gaps.
10. `queue` without a group returns only active groups in the current workspace.
11. Cross-primary, cross-workspace, stale, replayed, malformed, and unindexed
    edit authority remain rejected before source mutation.
12. The complete router test suite and representative live packet/edit-context/
    overlay smoke matrix pass after an OpenCode restart.

## Non-goals

- Automatic Task decomposition or model-generated manifest construction.
- Automatic Task retry, review acceptance, source integration, or index refresh.
- Filesystem-only delegated ownership for ordinary unindexed files.
- A third repository index, embedding store, graph cache, or source cache.
- Agent-facing raw Codebase Memory tools.
- A new lexical exact-search tool before effectiveness evidence justifies it.
