# Adaptive Index Context Packets Design

**Status:** Approved in conversation; pending written-spec review
**Date:** 2026-08-25
**Scope:** Primary sessions, router-managed children, OpenChamber index integration

## Objective

Reduce repository-context tokens delivered to primary and managed child sessions by at least 30% without increasing actionable review/rework rates by more than five percentage points or causing unresolved missing-context failures.

The design extends the existing index-first workflow with revision-bound context packets. OpenChamber remains responsible for repository evidence. The model router remains responsible for role-aware budgets, read permissions, durable accounting, and fail-closed mutation safety. Superpowers remains a separate workflow component.

## Current Baseline

The current router already provides:

- bounded `codebase_context` use before broad reads;
- exact indexed segment identity, ranges, fingerprints, and relationships;
- a 300-line maximum for managed text/code reads;
- broad-read and unbounded-shell prevention;
- session-level index/read counters and estimated line reduction.

The latest scorecard reported 92.4% index-first reads and 55.8% estimated line reduction. Remaining waste comes primarily from repeated evidence delivery, uniform line caps, redundant child discovery after indexed segment injection, and source reads that include more than the task's relevant symbol or seam.

## Design Principles

1. **Index owns evidence.** Packet construction belongs to the OpenChamber index wrapper or upstream index plugin, not the model router.
2. **Router owns enforcement.** The router records packet permits, applies role-aware read limits, and accounts for tokens without storing source text.
3. **Packets are revision-bound.** Branch, index revision, file fingerprint, and segment ownership determine validity.
4. **Context expands deliberately.** A task requests small, measured expansions instead of receiving a large initial dump.
5. **Primary is soft-constrained; children are hard-constrained.** Primaries retain a justified bounded escape hatch. Managed children must remain within packet or registered ownership ranges.
6. **No background AI or source telemetry.** Packet creation, invalidation, enforcement, and metrics are local mechanical operations.

## Component Architecture

### OpenChamber packet provider

Extend the existing OpenChamber index wrapper with a `codebase_packet` tool. The wrapper may initially compose existing index APIs, but packet identity and evidence selection must remain independent of router state.

Inputs:

- semantic query and optional exact symbol;
- optional file or directory scope;
- optional integration-group and segment identity;
- optional requested packet expansion ID;
- router-attested session identity, public role, and policy-derived token budget.

The router overwrites role and budget metadata immediately before tool execution. Managed callers cannot raise their budget or claim another role; missing attestation fails closed for managed sessions. An unmanaged primary is attested as `primary`. The packet provider never trusts caller-supplied role or budget fields.

Outputs:

- packet ID;
- index revision, branch, and creation time;
- evidence confidence and ambiguity candidates;
- exact symbols and indexed ranges;
- compact signatures and relevant interfaces/types;
- direct caller/callee relationships as metadata;
- source bodies only where role and budget require them;
- file and segment fingerprints;
- permitted fallback file ranges;
- estimated repository-context tokens delivered;
- newly delivered evidence IDs for session deduplication.

### Router packet ledger

The router stores only:

- session and child identity;
- packet ID and role;
- index revision and branch;
- permitted files/ranges and ownership identity;
- delivered and avoided token estimates;
- expansion count and override reason;
- expiry/invalidation metadata.

It must not persist packet source text. Packet records are bounded and cleaned with the existing durable retention mechanisms.

### Superpowers workflow

Superpowers continues to define planning, delegation, and review stages. The existing compatibility bridge adds packet-first handoff guidance but does not alter Superpowers files or share component state.

## Packet Composition

Evidence is allocated in this order:

1. exact symbol signature and indexed identity;
2. registered ownership, expected outcome, exclusions, and interface assumptions;
3. relevant type/interface signatures;
4. direct caller/callee metadata and dependency seams;
5. exact source body when implementation or behavioral verification requires it;
6. bounded adjacent source only when the symbol cannot be understood independently.

Read-only roles receive signatures and relationships before source bodies. Implementers receive the complete owned symbol body when it fits; oversized symbols are split into stable indexed ranges. Reviewers prioritize changed ranges, contract boundaries, and direct callers. Segment prompt evidence acts as an initial packet and eliminates the redundant first discovery call when it is current and complete.

Packet evidence IDs are stable within an index revision. Repeated requests in one session return the packet ID and only newly discovered evidence. A different session receives the evidence it needs; deduplication never assumes that another context has seen a packet.

Packet IDs hash the normalized query/symbol, file scope, role, budget tier, branch, index revision, and ordered evidence IDs. An expansion references its parent packet and receives a distinct ID; it never mutates previously delivered packet content.

## Initial Budgets

| Role | Initial packet tokens | Default source fallback |
| --- | ---: | ---: |
| Explorer / researcher | 600 | 80 lines |
| Task reviewer | 800 | 120 lines |
| Implementer | 1,100 | 160 owned-range lines |
| Re-reviewer / final reviewer | 1,100 | 120 lines |
| Primary | 1,200 | 120 lines |

Controlled packet expansions add 400 tokens. The primary may provide a non-empty override reason to widen a direct read to at most 240 lines. Larger needs must use another packet expansion or a more specific indexed query.

Binary/media files, generated review packages, task briefs, report artifacts, and newly created files covered by registered ownership are exempt from packet gating. Their existing safety limits remain in force.

## Read Enforcement

### Managed children

- Repository text/code reads require a current packet or registered segment ownership.
- The requested file must be present in the permit.
- The requested range must intersect and be clamped to an allowed indexed range.
- Role-specific line limits apply after range clamping.
- Proposal-only restrictions continue to deny editing, writing shell access, and Task delegation.
- Missing, ambiguous, stale, or exhausted evidence returns deterministic refresh or expansion guidance.

### Primary sessions

- Repository reads default to the nearest packet-authorized indexed range and the 120-line limit.
- Reads without a packet remain allowed but are bounded and produce packet-first guidance.
- A non-empty override reason permits up to 240 lines and is audit-recorded.
- Mutation based on stale indexed evidence remains fail-closed even when a read override was allowed.

## Invalidation and Failure Handling

A packet becomes invalid when any of these changes:

- current branch;
- index revision;
- indexed symbol identity or range;
- file or segment fingerprint;
- registered ownership or mode;
- integration-group lifecycle state.

Failure behavior:

- **Missing index:** permit only bounded read-only fallback; reject indexed mutations.
- **Stale index:** request refresh; read-only primary fallback may continue with a warning.
- **Ambiguous symbol:** return bounded candidates without source bodies.
- **Budget exhausted:** offer a 400-token expansion describing omitted evidence categories.
- **Range mismatch:** reject child read and return the nearest valid indexed range.
- **New owned file:** allow bounded access through registered segment ownership until indexed.

## Token Accounting and Scorecard

Repository-context tokens use the router's existing conservative provider-neutral estimate: `ceil(normalized text characters / 3)`. Packet source, signatures, relationship metadata, and fallback read content count toward delivered tokens; tool framing, packet IDs, and audit metadata do not. Requested and delivered values use the same estimator and baseline rules so the 30% comparison remains stable even when child providers differ.

Add bounded counters for:

- repository-context tokens requested, delivered, and avoided;
- packets created, reused, and expanded;
- duplicate evidence suppressed;
- packet-authorized, overridden, clamped, and blocked reads;
- stale-packet refreshes;
- per-role packet and fallback usage;
- missing-context failures;
- actionable review findings and rework rounds associated with packet-constrained tasks.

The scorecard remains on demand. It does not parse source content or audit logs continuously and does not invoke a model.

## Acceptance Criteria

Evaluate at least 20 representative fresh tasks spanning primary discovery, exploration, research, implementation, task review, and final review.

The first enforced iteration passes when:

1. median repository-context tokens per task fall by at least 30% from the pre-packet baseline;
2. actionable review/rework rate increases by no more than five percentage points;
3. no task remains failed because packet gating withheld necessary context;
4. fewer than 25% of tasks require more than one packet expansion;
5. proposal-only, ownership, index freshness, and model-routing tests remain green;
6. packet creation and read enforcement perform no AI calls.

## Rollout

1. **Shadow mode:** build packets and record hypothetical permits without changing reads.
2. **Child enforcement:** enforce packet/range limits for managed children while primaries remain unchanged.
3. **Primary soft defaults:** clamp primary reads to packet ranges while retaining justified bounded overrides.
4. **Budget tuning:** adjust only from scorecard evidence after the representative-task threshold.

Each stage requires passing regression tests and a live smoke test before advancing. A configuration flag must allow rollback to the current 300-line child behavior without discarding packet metrics.

## Testing

### Packet provider

- deterministic evidence ordering and token allocation;
- exact-symbol, ambiguous-symbol, oversized-symbol, and no-result behavior;
- caller/callee and interface deduplication;
- stable packet IDs within one revision;
- branch, revision, and fingerprint invalidation;
- session-local delta delivery.

### Router

- role-specific budgets and expansions;
- child hard enforcement and primary soft override;
- indexed range clamping;
- segment prompt pre-seeding;
- new owned-file and artifact exemptions;
- stale packet mutation rejection;
- bounded durable counters and cleanup;
- no source text persisted in router state.

### Integration

- packet tool metadata reaches router permits;
- primary and child reuse one packet without duplicate evidence;
- proposal-only and owner-only controls cannot be bypassed;
- index unavailability degrades read-only behavior safely;
- scorecard reports requested/delivered/avoided tokens by role;
- Superpowers role mapping and packet guidance coexist without package modification.

## Non-Goals

- Summarizing arbitrary conversation history.
- Replacing OpenChamber semantic search or call graphs.
- Allowing children to choose their own token budgets or models.
- Persisting source snippets in the router ledger.
- Eliminating all direct reads.
- Using an AI model to summarize packets or tune budgets.

## Approved Decisions

- Use index-owned adaptive packets rather than router-only database logic.
- Apply soft constraints to primaries and hard constraints to managed children.
- Start with the tighter role-specific budgets in this document.
- Measure repository-context tokens directly and target a 30% reduction.
- Roll out through shadow mode, child enforcement, then primary soft defaults.
