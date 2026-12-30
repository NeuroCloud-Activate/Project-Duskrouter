# Custom Endpoint Model Names — Short Design

## Intent
Local models are custom endpoints on their own inference engine. The endpoint URL can stay fixed while the model it serves changes, so the user must be able to name the served model directly in DuskRouter and have it searchable/selectable like every other grouped model.

## What exists now
- `local` connection: `type=custom`, `baseUrl=http://192.168.2.11:8765/v1`, no model field.
- `catalog.rs` refresh calls `{baseUrl}/models`; that backend returns `/health` 200 (cohere-transcribe) but `/models` 404 → zero `local` rows in `catalog_models` → `grouped_catalog_rows` (strict + singleton pass) emits nothing → Routers combobox shows "No matches" for "Swift".
- Saved ref `local/swift-qwen4-35b#xhigh` is preserved verbatim by tier migration (non-groupable/dead refs kept), so serving config survives, but the model cannot be chosen from the picker.
- Providers settings form (`templates/providers.html:119-138`) persists `name`, `baseUrl`, `type`, `plan`; no model field.

## Approaches
1. **Point `local` at an OpenAI-compatible `/models` endpoint** (e.g. LiteLLM serving `swift-qwen4-35b`). Zero code, but no way to name a model when an endpoint does not expose `/models`, and changing the model requires the upstream server to change.
2. **Declare served model name(s) on the custom connection** (chosen). Optional field on Providers settings for custom connections, persisted on `duskrouter.connections.<id>`, seeded into the catalog with a valid `api` capability so `direct_row_ok` passes. Endpoint stays the same when the model changes; picker stays grouped-only (bare singleton key `swift-qwen4-35b`).

## Design (approach 2)
- **Config:** `duskrouter.connections.<id>.models: [string]` (optional, custom endpoints only; one or many, e.g. llama-swap serving several names). GUI field "Models served" (comma/newline separated) shown when adding a custom endpoint in the wizard (step 2) and in Providers settings; editing it leaves `baseUrl` and the API key untouched.
- **Catalog:** on refresh of a custom connection, seed one row per declared model; still try `/models` and merge discovered rows, so a 404 on `/models` never wipes declared models. Seed rows carry `api: "chat-completions"` and `eligible: true` in `caps_extra_json` so `direct_row_ok` accepts them and `provider_groupable` (private-IP custom defaults ticked) includes them.
- **Selection:** `grouped_catalog_rows` already emits a bare singleton row for a groupable catalog model → search for "Swift" finds `swift-qwen4-35b`, saves verbatim, and `proxy.rs` expands it to `local/swift-qwen4-35b` at serve time. No return of provider-qualified individual rows globally.
- **Non-goals:** no changes to canonical `/v1/models` shape, no new model-discovery protocol, no changes to serving/failover/cost logic.

## Tests
- Catalog: custom connection with declared `models` and 404 on `/models` keeps the declared row (`direct_row_ok` true); changing the list replaces rows while `baseUrl` is unchanged.
- Grouping/GUI: `grouped_catalog_rows` and picker options include bare `swift-qwen4-35b`; Providers settings form round-trips the field.
