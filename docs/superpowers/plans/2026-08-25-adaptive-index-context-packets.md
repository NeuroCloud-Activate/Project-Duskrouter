# Adaptive Index Context Packets Implementation Plan

> **Execution note:** Follow this plan with test-driven development and per-task review. The user did not request commits, so keep changes uncommitted.

**Goal:** Add index-owned, role-budgeted context packets that attest bounded repository evidence, authorize narrowly scoped follow-up reads, and measure token savings without weakening router, segment, or freshness guarantees.

**Architecture:** The OpenChamber wrapper exposes `codebase_packet` by adapting its existing `codebase_context` evidence-pack tool and attaching deterministic packet metadata. The model router independently supplies trusted role/budget attestation, records revision-bound read permits, applies configurable shadow/child-hard/primary-soft enforcement, and extends its durable scorecard. The initial policy remains `shadow`; promotion requires the approved representative-task acceptance gate.

**Tech stack:** TypeScript OpenCode plugins, JavaScript ESM modules, Node test runner, SQLite-backed OpenChamber index, durable JSON router ledger.

---

## Task 1: Build the index-owned packet provider

**Files:**
- Create: `.opencode/plugins/model-selection-router/context-packet-provider.mjs`
- Create: `.opencode/plugins/model-selection-router/context-packet-provider.test.mjs`
- Modify: `C:\Users\<user>\.config\opencode\open-codebase-index-windows.ts`

1. Write failing provider tests for:
   - rejecting execution without router attestation;
   - clamping requested budgets to the attested role budget;
   - calling the existing `codebase_context` tool rather than performing a second semantic search;
   - extracting normalized `file:line` evidence ranges from the returned evidence pack;
   - generating a deterministic packet ID from workspace, index revision, normalized request, budget, and evidence text;
   - returning packet metadata through `context.metadata` while returning only bounded evidence text to the model;
   - deterministic expansion packets that reference their parent packet and contain only newly requested evidence;
   - excluding source text from packet metadata and serialized durable records.
2. Run `node --test .opencode/plugins/model-selection-router/context-packet-provider.test.mjs` and confirm the new tests fail for the intended missing implementation.
3. Implement a pure provider factory that accepts the upstream `codebase_context` tool, revision lookup, clock, and hashing dependencies. Share only a `Symbol.for(...)` attestation contract with the router; do not import router selection or coordination code.
4. Update the Windows OpenChamber wrapper to preserve all upstream tools and add `codebase_packet` with the same discovery arguments plus optional `packetId` and `expansionQuery`. Its execution must delegate to the provider factory and upstream `codebase_context`.
5. Re-run the provider tests and the existing wrapper import smoke test.

## Task 2: Add role budgets and packet read authorization

**Files:**
- Create: `.opencode/plugins/model-selection-router/context-budget.mjs`
- Create: `.opencode/plugins/model-selection-router/context-budget.test.mjs`
- Modify: `.opencode/skills/model-selection/router-policy.json`

1. Write failing tests for the approved budgets, `ceil(normalizedCharacters / 3)` estimation, 400-token expansions, child hard limits, primary 120-line default, primary 240-line justified override, and stale/mismatched packet denial.
2. Add policy configuration under `contextPackets` with `mode: "shadow"`, role budgets, fallback line limits, expansion budget, estimator divisor, and acceptance thresholds. Reject invalid/noncontiguous configuration fail-closed.
3. Implement pure helpers to resolve effective roles, clamp packet budgets, validate packet metadata, compare normalized ranges, classify reads as permitted/override/denied, and estimate repository-context tokens.
4. Run `node --test .opencode/plugins/model-selection-router/context-budget.test.mjs` and confirm all budget tests pass.

## Task 3: Persist bounded permits and packet metrics

**Files:**
- Modify: `.opencode/plugins/model-selection-router/coordination.mjs`
- Modify: `.opencode/plugins/model-selection-router/coordination.test.mjs`

1. Write failing coordination tests for recording packet metadata by session/workspace, deduplicating repeated packet IDs, replacing stale revision permits, bounding packet retention, tracking expansions and blocked/overridden reads, and exposing only aggregate packet counters through `getDelegationScorecard`.
2. Extend the durable state with bounded `contextPackets` records and aggregate counters. Migrate existing current-version state by filling missing fields without discarding leases, cooldowns, segments, waves, or tombstones.
3. Add coordinator methods to record packets, retrieve active permits, invalidate session/workspace permits, and record packet/read accounting. Never persist packet source text.
4. Run `node --test .opencode/plugins/model-selection-router/coordination.test.mjs` and verify legacy and new tests pass.

## Task 4: Enforce packet-first routing in the model router

**Files:**
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Modify: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

1. Write failing integration tests showing:
   - `codebase_packet` receives router-owned role, budget, workspace, session, mode, and revision attestation;
   - callers cannot spoof a larger role or budget;
   - packet metadata creates a revision-bound permit;
   - managed-child reads outside permits are observed in shadow mode and blocked in hard mode;
   - permitted owned-range reads retain their requested bounded range;
   - primary reads default to 120 lines and require a non-empty justification for a maximum 240-line override in soft-primary mode;
   - stale index revisions invalidate permits;
   - segment ownership pre-seeds only the claimed indexed range;
   - proposal-only and shell-source-dump protections remain stricter than packet permits;
   - scorecard output reports packet requests, reuse, expansions, estimated tokens, fallback reads, and prevented lines.
2. Replace the child index-first prompt with packet-first guidance while keeping metadata/definition/call-graph tools available for bounded follow-up discovery.
3. In `tool.execute.before`, attest `codebase_packet` arguments through the shared process-local symbol and enforce policy budgets. Extend Read handling to consult active packet and segment permits before applying configured shadow/hard/soft behavior.
4. In `tool.execute.after`, validate packet metadata, record its permit and token estimate, mark index use, and audit packet lifecycle events without logging source text.
5. Extend `subagent_control metrics` with packet aggregates and acceptance-gate status; do not run background analysis.
6. Run `node --test .opencode/plugins/model-selection-router/plugin-integration.test.mjs` and confirm all integration tests pass.

## Task 5: Documentation, regression validation, and rollout smoke test

**Files:**
- Modify: `.opencode/skills/model-selection/SKILL.md`
- Modify: `AGENTS.md`
- Modify: `README.md`
- Modify: `C:\Users\<user>\.config\opencode\agents\build.md`

1. Document `codebase_packet` as the preferred first repository tool, role budgets, expansions, shadow/hard/soft modes, primary override requirements, index freshness behavior, aggregate metrics, and the 20-task promotion gate.
2. Run focused tests:
   - `node --test .opencode/plugins/model-selection-router/context-packet-provider.test.mjs`
   - `node --test .opencode/plugins/model-selection-router/context-budget.test.mjs`
   - `node --test .opencode/plugins/model-selection-router/coordination.test.mjs`
   - `node --test .opencode/plugins/model-selection-router/plugin-integration.test.mjs`
   - `node --test .opencode/plugins/model-selection-router/router-core.test.mjs .opencode/plugins/model-selection-router/index-integration.test.mjs`
3. Run syntax/type checks used by the repository and inspect `git diff --check` plus the complete diff.
4. Request independent task review of provider/index separation and router enforcement. Address actionable findings test-first and use a re-review only for seams changed in response.
5. Request a whole-change final review covering correctness, security, migration safety, source-text non-persistence, compatibility, and rollout defaults.
6. Restart OpenCode because `.opencode` plugins, policy, skills, and global agents changed.
7. In the restarted application, invoke `codebase_packet`, confirm packet metadata/audit accounting, make one permitted bounded read, and verify `subagent_control metrics`. Keep policy in shadow mode until 20 representative fresh tasks satisfy the approved acceptance gate.
