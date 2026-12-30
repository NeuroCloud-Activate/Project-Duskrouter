# Design: Enforced Task Model Router

**Status:** Approved and authoritative in Dynamic Model Selection. Implements the 2026-08-25 throughput and segmented delegation plan (Nemotron removal, local-first compact, proposal-only same-file safety, model-diverse review).

## Purpose

Native OpenCode Task calls normally select a role, not a model. This router
prevents fresh managed children from inheriting the parent model by changing
the role to a hidden clone that has an explicit policy model. For concurrent
work on the same file, it prevents save races: the primary retains integration
ownership while delegates contribute only bounded proposals.

## Design

- `.opencode/plugins/model-selection-router/index.ts` is the canonical router
  entrypoint, with its core and tests in the same folder.
- The global OpenCode configuration also loads that canonical entrypoint with
  this repository's policy path, making the same enforcement available to every
  OpenChamber project without making the former repository authoritative.
- It assigns `compact`, `focused`, or `full` mechanically from handoff size,
  except that `adversarial-reviewer` always uses the dedicated `adversarial`
  profile. It then selects the first safe, available candidate in that
  profile's ordered policy list, including role-specific compact overrides.
- The contiguous handoff boundaries are compact at 0–500 estimated tokens,
  focused at 501–2,000, and full at 2,001–24,000.
- It clones the managed role with the policy provider, model, and variant. It
  preserves the original role's instructions and permissions. Hidden aliases
  are generated only for combinations reachable through the profile's route,
  including role-specific overrides and dedicated-role profiles. Proposal-only
  hidden implementer aliases are generated only for reachable segmented compact
  routes and deny file edits and writing shell access while injecting segment
  identity and a bounded-result contract.
- `general` maps to `researcher`; `explore` maps to `explorer`. Other fresh
  roles fail closed. Resumes (`task_id`) are untouched and retain their child
  model.
- A stale existing-session picker may emit a historical internal alias. If its
  role is still managed, only that role is recovered; every obsolete profile or
  model suffix is discarded and current policy selection runs normally. The
  recovery is audited. Malformed aliases and unmanaged roles fail closed.
  Historical aliases mentioning Nemotron recover only their public role.
- Native Task still owns child creation, permissions, and result handling. The
  router neither substitutes its own Task tool nor retries work. A constrained
  primary-only `subagent_control` tool may inspect router-managed children and
  invoke OpenCode's native session-abort API with an explicit recorded reason;
  it never deletes history or launches a replacement. A constrained primary-only
  `segment_control` tool atomically registers the full segmented manifest before
  dispatch, validates proposals, records integration, and closes or abandons
  groups; managed children cannot call either control tool.
- Watchdog escalation covers both bound children and reservations still waiting
  for child creation. It emits a mechanical application log/toast notification
  at five, ten, and fifteen minutes. It never invokes a model or starts a
  primary turn; no alert directly aborts work. Failed native Task tool events
  report pre-spawn provider errors immediately, apply supplied reset windows,
  audit `task.spawn-error`, and release the unbound lease. The primary performs
  the live status check and reconciliation when it handles a notification.
- Public managed and compatibility roles are disabled, model-free routing
  stubs. Before dispatch, the hook rewrites a stub to the first safe, available
  hidden model-pinned role in exact policy order. A missed rewrite fails closed
  instead of inheriting Terra, Sol, or any primary-session model.

## Policy and guardrails

The JSON policy is authoritative.

- **Standard remote route (no Nemotron):** compact, focused, full, and the
  dedicated `adversarial` profile all use **Zen Muse Spark 1.2 Contributor Free
  → OpenCode Go Muse Spark 1.2 Contributor → OpenAI GPT-5.6 Luna → OpenCode Go
  DeepSeek V4 Flash** (Zen Muse skipped above 8,000 tokens, Go Muse above
  16,000, Luna/Go DeepSeek up to 24,000). Nemotron has been removed from every
  active route and from newly generated hidden aliases. The dedicated
  adversarial profile accepts handoffs through 24,000 tokens without
  full-context justification and never uses Llama/Gemma.

- **Local-first compact support route:** `explorer`, `researcher` (compact),
  and valid proposal-only segmented `implementer` plus eligible segmented
  `task-reviewer` use **Unraid local Gemma → second local Gemma → Zen Muse
  Free → Go Muse → Luna → Go DeepSeek** (each local candidate concurrency 1;
  two local children at once; further wave members spill to remote). Local
  models are never used for unsegmented/focused/full implementation,
  `re-reviewer`, `adversarial-reviewer`, `final-reviewer`, or review of a
  locally-implemented segment; an ordinary compact `implementer` uses the
  standard remote route.

- **Wave sizing:** Prefer 3–5 children for genuinely independent read-only or
  segmented proposal waves; keep ordinary direct-writing implementation waves at
  2–4 children unless each child owns a distinct file/isolated resource. Hard
  cap remains ten active children.

- **Segmented delegation and primary integration:** Segments use stable semantic
  boundaries (function/method, class/interface member, named config block, doc
  heading, test suite/case, or explicit integration seam such as imports/exports/
  fixtures). Before a parallel segmented wave, the primary registers the complete
  manifest atomically via `segment_control register` (integration-group ID,
  unique segment ID, stage, action, file, owned symbol/block, anchors, expected
  outcome, exclusions, dependencies, interface assumptions, proposal-only vs
  direct-edit mode, fingerprints, expected public role). Registration fails
  closed on overlap (same symbol/block, whole-file coexists with another claim
  on that file, hierarchical containment, overlapping anchors, duplicate IDs),
  direct-edit sharing a file with another mutable segment in the same wave, or
  missing/cyclic dependencies; paths are normalized case-insensitively on
  Windows. A child with exclusive file ownership may edit directly; children on
  distinct files may edit in parallel. Every concurrent implementation segment
  sharing a file must use **proposal-only mode** (bounded patch, no file/shell
  writes); the primary validates via `segment_control validate-proposal` and
  applies proposals sequentially. The durable segment ledger retains integration
  groups, segments, and lifecycle states (registered → reserved → returned →
  validated → integrated → reviewed → completed/abandoned) with implementing
  candidate, timestamps, and proposal fingerprint for model-diverse routing and
  diagnostics, with bounded retention.

- **OpenChamber index authority:** Registration reads the workspace's
  `.opencode/index/codebase.db` mechanically and resolves each symbol or indexed
  whole file before durable registration. Indexed IDs/ranges are authoritative;
  index revision, branch, resolved intra-manifest call edges, and current
  file/segment fingerprints are retained. Missing, ambiguous, incomplete, or
  stale evidence fails closed. Proposal validation repeats identity, bounds,
  and fingerprint checks. Primary and hidden routed agents receive equal index
  tool access, while proposal-only agents still deny edits, writes, shell use,
  and further Task delegation.

- **Model-diverse review:** The ledger records the implementing candidate; a
  locally implemented segment must receive a remote task review, a remotely
  implemented segment may receive a local review, review never reuses the
  implementing candidate when another approved candidate is available, and
  `re-reviewer`/`adversarial-reviewer`/`final-reviewer` always use the remote
  route. Parallel reviewers in the same stage own distinct segments/seams.

- **Re-review gate:** Every fresh `re-reviewer` Task requires a non-empty
  `re_review_reason` identifying the earlier finding, the fix, and the
  segment/seam rechecked; empty or too-short reasons are rejected.

- **Dispatch-wave accounting and health:** Near-simultaneous fresh reservations
  from the same parent/workspace are grouped into a durable dispatch wave
  (short policy window) with wave ID, parent/workspace, timestamps, group ID,
  member leases/segments, final size, and candidate distribution; child records
  reference the wave. Timing is split into `routingWaitMs`, `spawnWaitMs`,
  `runDurationMs`, and `totalElapsedMs`. Per-candidate health tracks success
  duration, EWMA baseline, empty outputs, provider failures, watchdog stalls,
  timeouts, and abnormal-duration events against that candidate's own baseline;
  repeated anomalies within the observation window trigger a temporary health
  cooldown for new Tasks only. Provider/rate-limit, quota, and four-minute
  free-model holds remain authoritative and separate; health cooldowns never
  cancel a live child.

Zen Muse permits two active children; Go Muse, Luna, and Go DeepSeek each permit
four; local Gemma candidates each permit one; the overall router limit remains
ten active children.
Active reservations and rate-limit/quota/provider-unavailable cooldowns are
coordinated through the lock-protected durable router ledger across isolated
Task executions. A cooldown causes a later fresh Task to choose the next
eligible candidate; it never silently falls back to the parent or mechanically
retries the failed work.

Restart OpenCode after editing `.opencode` plugins, agents, skills, or policy.

## Evidence

Task output receives requested role, normalized role, profile, provider, model,
variant, and route position metadata. The local spawn audit log records child
start/finish utilization, profile/model choice, distinct timing (routing, spawn,
run, total), wave identity and final size, segment ownership and lifecycle,
control status/rejection requests, abort requests and outcomes, preserved-history
completion, capacity release, candidate health events, and mechanical primary
notification requests. Notification outcomes are also recorded; they never
invoke a model. Waves, segments, and health observations are durably retained for
wave/model/lifecycle analysis.
