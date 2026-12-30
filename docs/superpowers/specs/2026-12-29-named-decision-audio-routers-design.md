# Named Decision / Transcription / Speech Routers — Design

## Intent
Allow adding multiple named routers under the Decision and Transcription & speech tabs, with each router having a clear callable model name. One decision router can be designated as DuskRouter's active judge; the remaining decision routers stay separately callable. Show a "Set as judge" button once more than one decision router exists.

## Ground
- Decision tab currently has one active judge from `duskrouter.jevProvider/jevModel/jevName/jevUrl/...` (`config_store.rs:122-136`, `decision_models.rs:402-414`) plus `jevFallbacks[]`; `GET /v1/models` advertises the judge via `systemone::judge_model_objects`.
- Transcription & speech tab has two fixed ordered chains `duskrouter.audio.{transcription,speech}` (`audio.rs:153-169`, `gui.rs:13881ff`); `app.js` audio wiring is already generic over `form[data-audio-chain]`.
- Agents named routers live in `auto.routers.<key>` and are advertised as chat model ids by `pipeline::picker_model_ids` — that namespace assumes chat `RouterCfg` tiers, so reusing it for decision/audio would advertise them as chat models (wrong API).

## Approach (chosen)
Unified named-router map `duskrouter.routers.<key>` with one slug namespace (reusing the existing `is_valid_router_key` + duplicate/reserved-slug check):
```
duskrouter.routers.<key> = {
  kind: "decision" | "transcription" | "speech",
  chain: ["conn/model", ...],          // ordered failover list
  judge: { provider, model, name, url? } // decision only
}
```
- **Creation:** per-tab "Add router" button → `POST /gui/routers/router-new` (slugify, validate kind/chain, reject duplicates/reserved slugs). Each router card shows its callable model name `<code>{{ key }}</code>` and an ordered model chain editor (reusing the existing per-card autosave form pattern).
- **Decision dispatch:** `POST /v1/systemone` with `model == <decision router key>` uses that router's judge target and fallback walk; alias/empty still uses the active judge. Named decision routers are appended to `GET /v1/models` as `api:"systemone"` objects so clients can pick them.
- **Audio dispatch:** `POST /v1/audio/transcriptions` and `/v1/audio/speech` with `model == <named slug>` resolve that router's chain before pinned `conn/model` or legacy `duskrouter.audio` fallback (legacy behavior unchanged).
- **"Set as judge":** shown only when >1 decision router exists and the row is not already the judge. Clicking `POST /gui/routers/router-set-judge` (CSRF + `config_revision` stale guard) stores `duskrouter.jevRouterKey` and copies that router's judge fields into the `jev*` singletons (materialize-on-set), then resets the JEV track. Active judge resolution and runtime discovery stay untouched; edits to the designated router write through to the `jev*` fields.

## Non-goals
- No changes to chat tier cost/exhaustion logic or `auto.routers` resolution.
- No new listing API for audio router slugs initially (callable by name; audio chains remain unlisted today).
- No new CSS; reuse `.disclosure`, `.muted`, and existing card/form classes.

## Verification
- Config validation: bad kind, duplicate/reserved slug, bad chain ref, >8 fallbacks rejected.
- Legacy-only config still renders one judge + two audio cards with unchanged runtime.
- `POST /v1/systemone` by decision slug hits named target; `/v1/models` lists it as `api:systemone`; aliases still active.
- `POST /v1/audio/*` by named slug walks its chain; pinned `conn/model` still wins; empty chain → no_capacity.
- "Set as judge" hidden at ≤1 decision routers, flips `active_judge`, stale-revision rejected.
