# Design: Custom callable model name for transcription

**Status:** Proposed (Approach A chosen 2027-01-01)

## Intent
Let the Transcription card's callable model name be set explicitly instead of always being the bare model tail of the first chain ref. A client calling `POST /v1/audio/transcriptions` with `model=<custom>` reaches that chain and its normal failover order.

## Goals
- Optional custom name persisted in config, editable on the Transcription card.
- Shown in the card's "Call this chain ..." line and recognized at runtime.
- Unset/null keeps today's behavior; a blank form field clears the override (first chain ref's model tail), so saved configs are untouched.

## Non-goals / anti-goals
- Speech and repair cards; named audio routers (already callable by their slug); `/v1/models` listing.
- Do not add a second chain or change pinned `connection/model` precedence.

## Constraints
- Config change is additive: `duskrouter.audio.transcription` stays an array of refs.
- No new dependencies; no JS changes expected (autosave serializes named form fields).

## Approaches
- **A (chosen):** optional `duskrouter.audio.transcriptionName` string plus an input on the legacy Transcription card. One chain, stable advertised name, existing callers unaffected.
- **B (rejected):** use a named transcription router. Already works via its slug, but it is a separate chain seeded once from legacy and diverges; the legacy card still advertises the first model's name.
- **C (rejected):** rename or reorder the first chain ref. Unstable and changes which upstream model is tried first.

## Implementation sketch
- `crates/server/src/audio.rs`: shared `transcription_callable_name(config)` returns the configured override when non-empty, else the first ref's tail. `resolve_candidates` recognizes the custom name explicitly for `transcription` after pinned `conn/model` and named-router checks.
- `crates/server/src/config_store.rs`: validate optional `duskrouter.audio.transcriptionName` (non-empty string, no `/` or whitespace, not reserved, not an existing named router key).
- `crates/server/src/gui.rs`: legacy card's `callable_name` uses the shared helper; `routers_audio_chains_post` saves `transcription_name` for legacy transcription saves and removes the key when blank.
- `crates/server/templates/routers_audio.html`: labeled text input `name="transcription_name"` on the legacy Transcription card form.
- Tests: validation, runtime resolution of custom name → chain, GUI render + save/clear roundtrip; default behavior unchanged when unset.
