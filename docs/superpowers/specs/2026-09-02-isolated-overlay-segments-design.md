# Isolated Overlay Segments Design

## Goal

Allow concurrent, disjoint edits to one source file without concurrent writes
to the primary checkout. The primary remains the only validator and integrator
of shared-workspace changes.

## Scope

This changes the Dynamic Model Selection router only. It does not change a
consumer plugin, its tests, or any live-validation asset.

## Mode

`overlay-edit` is a third durable segment mode alongside `proposal-only` and
`direct-edit`.

- It is allowed only for mutable `implementer` segments with exact indexed or
  fingerprinted-block ownership, numeric anchors, source and segment
  fingerprints, and a non-empty expected outcome.
- Multiple active `overlay-edit` segments may claim one normalized source path
  only when existing overlap, hierarchy, whole-file, anchor, dependency, and
  workspace checks prove the claims disjoint.
- `direct-edit` remains exclusive for its source file. `proposal-only` remains
  read-only. A direct-edit claim rejects a later same-file overlay claim, and
  an active overlay claim rejects a later direct-edit claim.
- The parent supplies no model/profile alias. The router selects the normal
  implementer route; overlay mode never uses a `--proposal` alias.

## Isolation and child contract

Each overlay task receives a unique native Task worktree name derived from the
integration group and segment ID. Its child may edit only that isolated
worktree. The prompt identifies the source path, exact owned anchors,
fingerprints, and worktree requirement. It requires the child to return a
bounded unified diff for its source file, its pre-edit base fingerprint, its
owned block fingerprint, and validation evidence. A child never calls
`segment_control`, writes the primary checkout, or integrates another lane.

## Primary integration

The primary validates a returned overlay result before integration:

1. Revalidate current indexed/fingerprinted ownership evidence.
2. Require the reported source path, base fingerprint, block fingerprint, and
   touched range to equal the registered record.
3. Reject an empty diff, a diff for another path, or a diff that extends beyond
   the registered anchors.
4. Apply one accepted diff to the primary checkout in deterministic manifest
   order.
5. Re-attest/revalidate the remaining lanes. A lane whose common base became
   stale is returned for a fresh overlay rather than merged heuristically.

The primary marks a segment integrated only after the apply and validation
steps succeed. An overlay worktree is evidence only; it never becomes the
shared checkout.

## Safety and observability

- Overlay paths are created only through the native Task worktree field and
  are unique per active segment.
- Durable state records `mode`, worktree name, source and block fingerprints,
  and the candidate used for the child.
- Audit logs distinguish `overlay-reserved`, `overlay-returned`,
  `overlay-validated`, `overlay-integrated`, and stale/conflict rejection.
- Existing proposal/direct modes and aliases retain their current behavior.

## Validation

Router tests must demonstrate: disjoint same-file overlay segments register and
route without `--proposal`; overlap and direct/overlay mixing fail closed;
proposal permissions remain read-only; primary validation rejects an out-of-
range, wrong-file, stale, or empty overlay diff; and sequential integration
revalidates the next lane.
