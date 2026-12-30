# Routers tabs + automatic failover for Decisions and Audio

Date: 2026-12-28
Status: approved (builder-checked; includes table scroll + Models catalog additions)

## Intent

Make automatic failover for the decision judge and for transcription/speech
easy to see and edit in DuskRouter. All routing configuration should live on
the Routers page, not split between Models and Routers. When the active judge
or the first transcription/speech model is offline, requests should move to the
next configured model without waiting on the dead one every time, and return
to the preferred model automatically once it is healthy again.

## Goals

- Routers page becomes three top-level tabs: **Agents**, **Decisions**, and
  **Transcription & speech**.
- **Agents** keeps today's router tabs (Auto / named routers), tiers, settings,
  trial/baseline and new-router controls unchanged.
- **Decisions** becomes the single home for decision routing: the Judge card
  (active judge provider/model, custom model, wait limit, jobs at once,
  fallback tier), a new ordered automatic-failover list under it, the Judge
  models table and benchmark note, and the Judge questions / step-up / quality
  wording cards. This merges the old Models > Decision models tab content.
- **Transcription & speech** has two cards (Transcription, Speech), each an
  ordered list of models to try: primary at top, fallbacks below, add / reorder
  / remove controls, saved to the existing audio chains.
- Automatic failover:
  - Decision judge: try the active judge first, then the configured fallbacks
    in order. A target that fails is skipped for a short cooldown, then retried
    in normal order (automatic return to primary). If every target fails or is
    resting, the existing fallback-tier behaviour applies unchanged.
  - Transcription and speech: the existing ordered chains already try each
    model on failure. Add the same short cooldown so an offline/hung model is
    skipped instead of being paid for on every request; first success wins;
    automatic return once healthy; if every candidate is resting, fail fast.
- Saving any control on these tabs uses the page's existing autosave,
  in-place/no-reload and scroll-preserving behaviour. No jump to top, no full
  page refresh.
- Models page accuracy and cleanup:
  - Every listed model shows the providers you have attached and its real
    data (API list price, usage). Provider-prefixed model ids (OpenRouter) must
    resolve their provider names, prices and usage the same way bare ids do;
    a model only appears when at least one configured provider serves it.
  - Batch-only `:batch` variants (not usable for chat) are dropped from the
    catalog and the Models list so they stop adding dozens of duplicate rows.
  - The Providers column uses the same body font and size as the other text
    columns in the table (no monospace/code styling).

## Non-goals

- No automatic ranking or cost optimisation of fallbacks; order is manual.
- No per-router fallback lists: judge configuration stays global, as today.
- No configurable cooldown duration; fixed at 60 seconds.
- No change to judge wording defaults, tier thresholds, tier routing or
  fallback-tier semantics.
- No change to transcription/speech request/response formats, audio formats,
  speech voices, or audio connection types.
- No change to explicit model pinning for audio: a request whose `model` is a
  full `connection/model` naming an existing connection still pins that single
  candidate. Generic model names walk the chain. (Existing clients send plain
  names such as `dictation-local-cohere` or `dictation-local` and already walk
  the chain.)
- No new Models catalog columns or sources; Go decision entries remain
  excluded from decision sources. The Models fixes listed under Goals are in
  scope.
- No new user-configurable endpoint URLs in the fallback list (avoids a new
  SSRF surface and keeps credentials out of config).

## Approaches considered

### Decision judge failover

- **A — Ordered fallback list resolved to real judge targets (chosen).**
  Primary is the existing active judge; fallbacks are picked from the Judge
  models table (local judge, OpenRouter, OpenCode Zen when connected). Each
  fallback stores its provider kind + model; DuskRouter resolves endpoint and
  key at call time using the same rules as System One (local judge URL and
  `jevApiKey`, OpenRouter Decisions URL and OpenRouter key, Zen connection URL
  and key). One client tries targets in order with a shared 60 s cooldown per
  target. Works when the local judge server itself is down and supports a
  local → cloud → local chain.
- **B — One backup judge only.** Simpler, but no chain and every change needs
  another config edit. Rejected as not worth the saved effort.
- **C — Swap model id on the same endpoint.** Tiny, but useless when the local
  judge server is offline (the motivating case). Rejected.
- **D — Route judge failover through DuskRouter's own `/v1/systemone`.**
  Reuses provider routing but needs internal auth/loopback token plumbing and
  adds a self-request hop. More moving parts, rejected.

### Audio failover UI

Existing chains (`duskrouter.audio.transcription` / `.speech`) and the
sequential attempt loop already implement ordered failover. We only add a GUI
editor plus cooldown/skip of recently failed candidates. Reusing the existing
chains keeps current config and live behaviour intact.

## Design

### Routers page and tabs

- `GET /gui/routers` keeps its URL and serves **Agents** by default. New query
  parameter selects the tab:
  - `?tab=agents` (default, also when absent)
  - `?tab=decisions`
  - `?tab=audio` — labelled **Transcription & speech**
- All three top-level tabs are links styled like the existing `.tablist`
  tabs, visible on the Routers page on phone and desktop. On the Agents tab the
  existing router tabs (Auto / named routers) remain as before inside the tab.
- Router selection links keep working: `/gui/routers?router=lead` opens
  Agents with that router selected. Router-only actions stay Agents-only.
- Other pages' links to judge settings/questions move to
  `/gui/routers?tab=decisions#judge-pick-card` and
  `/gui/routers?tab=decisions#decision-questions-card` (Home, Settings,
  Agents "Rules and thresholds" note).
- Models page becomes the single model catalog: remove its two-tab bar and the
  decision branch. `GET /gui/models?tab=decision` responds with a 303 redirect
  to `/gui/routers?tab=decisions` (carrying `msg` if present), so bookmarks and
  old links still work. `/gui/models?tab=catalog` and other unknown `tab`
  values still render the catalog as today.
- Existing form POST endpoints (`/gui/models/judge-pick`,
  `/gui/models/decision-questions`) stay in place with their validation and
  autosave semantics; their non-autosave redirect target becomes
  `/gui/routers?tab=decisions&msg=Saved`. New audio chains use a new POST
  route (for example `/gui/routers/audio-chains`) with the same CSRF, config
  revision, validation and autosave conventions.
- Decisions tab content is server-rendered only when that tab is selected
  (catalog/decision listings are not fetched for Agents or Audio). The
  existing in-place refresh after judge saves fetches the current URL and swaps
  the judge cards; it must work from the Routers Decisions URL and rewire the
  new fallback controls and comboboxes.

### Decisions tab

Top-to-bottom:

1. **Judge card** (`#judge-pick-card`, existing form):
   - Status line (reachable / not responding / answering via fallback), active
     judge summary (name, provider, model, endpoint host only), provider and
     model pickers, custom-model disclosure, wait limit, jobs at once, and
     fallback tier, as today.
   - **Automatic failover** subsection inside the same form:
     - Ordered fallback rows numbered 1..N under the primary judge. Each row
       shows provider and model, with move up, move down and remove buttons
       (existing button/icon styling and accessible labels). The first row is
       the active judge and is not reordered here; changing the active model
       uses the pickers above.
     - Add row: searchable model picker over callable judge models (provider +
       model, so same model id on different providers is distinguishable) and
       an **Add fallback** button. Do not offer duplicates of the active judge
       or of an existing fallback.
     - Only callable models are offered: local-judge rows (configured local
       judge endpoint), OpenRouter decision rows, and OpenCode Zen decision
       rows only when an OpenCode Zen connection is configured. Saved rows
       whose provider is no longer callable stay visible with a short
       unavailable note and are kept in config (never silently dropped).
     - Helper text explains: tried in order when the active judge fails or is
       unreachable; a failing judge rests 60 seconds; when all fail the
       fallback tier above is used.
2. **Judge models** (`#judge-models-card`, existing table and notes, unchanged
   content).
3. **Judge questions** (`#decision-questions-card`, existing per-router
   wording forms plus step-up and quality forms, unchanged behaviour).

Adding/removing/reordering fallbacks saves through the judge autosave form
without page reload and refreshes the Judge card in place, preserving scroll
and open/closed details state.

### Decision failover config

Add `duskrouter.jevFallbacks`: an ordered array of objects, default empty:

```json
[
  {"provider": "openrouter", "model": "perplexity/pplx-decider-v1.3-20261112", "name": "OpenRouter Decider"},
  {"provider": "local-judge", "model": "torchcast-decision-4b-v1.3", "name": "Local judge"}
]
```

- `provider` is one of `"local-judge"`, `"openrouter"`, `"opencode-zen"`.
- `model` is a non-empty model id (no `#`, bounded length).
- `name` is an optional display label (bounded, never a secret).
- Maximum 8 entries.
- Existing active-judge fields (`duskrouter.jevProvider`, `jevModel`, `jevUrl`,
  `jevName`) are unchanged and remain the primary; fallbacks are additive so
  existing config, APIs and tests keep working.
- Validation runs with the other `duskrouter` settings on config load and on
  save; a bad value is rejected with an error naming
  `duskrouter.jevFallbacks` and nothing is written. Unknown sibling keys stay
  preserved.
- Saved fallback entries contain no URLs or keys. Save validation is
  shape-only (provider enum, non-blank model, bounds); it never rejects a
  well-formed saved fallback because a provider is currently offline or
  unlisted, so edits during an outage never drop or fail to save rows. Each
  target is resolved at call time:
  - `local-judge`: the configured local judge endpoint, using the same URL
    derivation as the local judge listing source (default local judge endpoint
    when the active judge is OpenRouter; the configured endpoint for
    shim/custom), with explicit `jevApiKey` if present. Unavailable when no
    endpoint can be derived.
  - `openrouter`: OpenRouter Decisions endpoint, using the first configured
    OpenRouter connection (sorted by id) and that connection's key. Only when
    no OpenRouter connection key exists and the active provider is OpenRouter
    does the explicit `jevApiKey` apply (existing active-judge rule); a
    `jevApiKey` stored for a local/custom judge is never sent to OpenRouter.
  - `opencode-zen`: the first configured OpenCode Zen connection (sorted by
    id) base URL shaped like System One's Zen judge URL, using that
    connection's saved key.
  - A target with no resolvable endpoint/key/connection is unavailable and
    skipped immediately without resting it or calling another provider.

### Decision failover behaviour

- Effective targets = active judge first, then saved fallbacks in order,
  de-duplicated by resolved provider + endpoint + model.
- A judge call walks the targets in order:
  - Skip any target currently resting (cooldown active). If a target is
    unavailable (no endpoint/connection/key), skip it without marking healthy
    or clearing its rest.
  - Attempt the next target with the existing judge request and existing
    per-attempt timeout (`jevTimeoutMs`) and concurrency limit. One
    concurrency-limit permit is held for the whole walk.
  - The internal judge caps the whole walk at twice its per-attempt timeout
    (each attempt is capped by the remaining budget); the `/v1/systemone`
    active-alias walk shares one 30 s budget across its attempts. If the
    budget runs out or a target is skipped/fails, remaining targets may not be
    reached on that request; the next request starts with failed targets
    resting and reaches the healthy one immediately.
  - A failure is any of: transport error, timeout, any non-2xx HTTP status
    (including 400/auth/rate limit), unreadable body, or missing/invalid
    answers. On failure, mark that target resting for 60 s (shared across
    concurrent requests and processes' judge paths) and try the next target.
  - On success, clear that target's rest and return its verdict exactly as
    today. A partial answer with a valid tier but a missing optional
    step-up/struggle part is still a success (existing behaviour: recorded
    struggle error, no rest, no walk).
  - If no target answers (all failed/resting/unavailable or budget spent),
    return the judge failure as today so the configured fallback tier applies.
    Nothing about fallback-tier handling changes.
- While the active judge is resting, requests try the first healthy fallback
  immediately (no waiting on the dead primary). After its 60 s rest ends the
  active judge is tried first again; a success resumes it automatically.
- Failed attempts are never cached; successful verdicts cache as today.
- Live config saves rebuild the judge client as today; in-memory rest state
  resets on rebuild/restart (acceptable, no persistence).
- Security posture stays as today for every target: SSRF/address checks and
  DNS pinning, no redirects, capped response body, redacted errors, keys never
  logged, echoed, or stored in config/HTML. Connection-backed targets
  (OpenRouter, a configured OpenCode Zen connection) are remote-allowed like
  the existing OpenRouter judge path; a local-judge target requires a
  local/loopback address unless `allowRemoteJev` is on.
- The same failover applies wherever the active judge is used: chat routing,
  dry-run live judge, `POST /api/jev/test`, and `POST /v1/systemone` calls that
  omit a model or use an active-judge alias. Explicit decision-model requests
  keep their existing System One routing. Quality grading stays local-only and
  excluded. The 60 s rest state is shared across these paths by resolved
  target.
- Status: the existing judge status line (Decisions tab and Home) shows which
  target answered last: normal when the active judge answered, or
  "Primary offline — using fallback <name>" when a fallback answered, or the
  existing not-responding text when all failed. `reachable` in
  `/api/jev/status` is true whenever any target answered (including a
  fallback); add `failedOver` and a small non-secret serving descriptor
  (provider, model, label) to the track/API/status line. `lastError` is set
  only when the whole walk fails. Measured latency (`medianMs`/`p95Ms`) is the
  full walk time, as calls are timed today. `POST /api/jev/test` and the
  dry-run live probe walk the same targets and report the serving target or
  primary failure. The descriptor resets with the judge track on judge save.
  No endpoints/keys beyond today's host-only display.

### Transcription & speech tab

Two cards, **Transcription** and **Speech**, each an autosave form editing
`duskrouter.audio.transcription` or `duskrouter.audio.speech`.

- Ordered rows: primary at top, fallbacks below, each showing connection +
  model with move up / move down / remove buttons.
- Add row: searchable picker over known audio-capable models — catalog rows
  marked audio, models already present in either chain (synthetic chain-only
  rows such as `local/dictation-local-cohere` and
  `openrouter/microsoft/mai-transcribe-2.5`), plus a custom
  `connection/model` input with an Add button for models not listed. Custom
  entries must parse as a ref and name an existing connection (from the
  connections config, so synthetic chain-only models work). The same audio set
  is offered on both cards because the catalog has no reliable
  input/output direction flag; helper text tells the user to pick
  transcription models for Transcription and speech models for Speech rather
  than guessing from model names.
- Empty chain shows a short explanation and the add controls; saving an empty
  chain is allowed only for speech? (No: both may be empty as today; config
  allows it and requests return no-capacity.)
- Draft changes (add/reorder/remove) update the form and autosave; a
  successful save refreshes the card in place without reload/scroll jump and
  without dropping focus/open details. Invalid refs show an inline error and
  are not saved.
- The card explains: used when a request does not pin a full
  `connection/model`; tried top to bottom; a failing model rests 60 seconds
  and the first healthy model answers; if all are resting the request fails
  immediately.

### Audio failover behaviour

- Keep existing chain resolution and explicit full-ref pinning unchanged.
- Per mode (transcription / speech), a candidate that fails an actual upstream
  attempt (connect error, timeout, non-2xx, unreadable/invalid body) is marked
  resting for 60 s, shared across requests in a process-global map. Later
  requests skip resting candidates and try the next; a success clears that
  candidate's rest; the order is always top-to-bottom among non-resting
  candidates; after rest expiry the primary is tried again and resumes
  automatically. Config/missing-connection errors are not rested, so fixing a
  connection or ref takes effect immediately.
- The rest state applies to explicit full-ref pinned requests too: a pinned
  candidate that is resting fails fast rather than repeating a dead upstream
  wait. A pinned candidate that is not resting attempts normally.
- If every candidate is resting, return immediately without upstream attempts:
  build the attempt error list from each rested candidate's stored last error
  class with the fixed message "candidate resting after recent failure" (no
  upstream body/secret), let the existing exhaustion response compute status,
  retry headers and never-429 convention, and record the decision row with
  zero upstream attempts and those error classes.
- Existing per-attempt 30 s ceiling remains as the last-resort timeout; the
  rest skip prevents paying that repeatedly for a dead server.
- Decision/attempt rows continue to record which candidate served, attempts and
  error classes unchanged in shape.

### Save/refresh UX

- All new/edited forms use the existing autosave pattern (CSRF, config
  revision, 409/conflict reload-in-place, "Saved" status, no reload) and
  existing searchable combobox enhancement for model selects.
- Structural controls (add/reorder/remove fallback or audio model) must not
  cause a full page load or scroll-to-top. The Judge card refresh path already
  exists; extend it to the new fallback controls and add the equivalent
  in-place refresh for the audio cards.
- Works on phone widths (~390 px) with no horizontal overflow; the three
  top-level tabs fit/wrap cleanly; touch targets match existing controls.
- With JavaScript off, forms still render current values and can be saved via
  normal submit; structural add/remove controls may be JS-only as with other
  dynamic editors, provided current values remain visible/editable.

### Models catalog data, batch variants and provider column

- **Data key mismatch (root cause found live):** `build_model_list_full` keys
  its provider set (`provs`) and lowest-price map (`prices`) by
  `normalized_model_key` (strips the `org/` prefix and `-free`/date suffix)
  but reads them back with the full lowercased model id. OpenRouter rows all
  carry `org/model` ids, so every one of them (all 466, including the 72
  `:batch` rows) loses its Providers cell and API list price (`—`) and shows
  no price sort. Usage summary matching has the same full-id vs stripped-id
  mismatch. Fix: attach provider labels, prices, usage and per-provider usage
  details on the same row identity the Models table uses. **Grouping is
  opt-in (user rule):** OpenRouter models do not get grouped with anything
  else by default; they combine only when the existing grouping rules group
  them (`grouping::grouped_keys`: autoGroup on, provider Auto-group ticked or
  includeProviders, not split, joinModels; >=2 members). Otherwise each
  distinct `(connection, full model id)` is its own row with its own providers,
  prices and exact-member usage (`by_model` key `conn/model` split at the first
  `/`, contributing only to that exact member or its group row) — never folded
  by normalized tail across orgs/connections. Grouped rows union provider
  labels, take the min price per slot across members and sum member usage.
  Rows with no live provider label are dropped (implied by the live-connection
  filter; assert it).
- **Batch variants:** `:batch` model ids are OpenRouter batch-API variants
  that cannot serve chat and only duplicate base rows in the Models list (72
  rows live). Skip `:batch` ids in catalog ingestion
  (`parse_models_payload_entries`) so refreshes prune them from stored rows,
  treat them as catalog-ineligible (`is_catalog_ineligible`) so stored rows
  cannot be routed/picked before the next refresh, force `eligible=false`
  for them in `catalog::candidate_for_row`, reject `:batch` candidates in
  `failover::candidate_eligible` (config-built candidates included), and
  filter them out of the Models list (`build_model_list_full`). One shared
  case-insensitive `is_batch_model` predicate is reused at all layers. Other
  ineligible rows (audio, embeddings surfaced for audio chains etc.) stay
  listed as today; `:tee` and `:free` variants are not batch-only and stay.
- **Providers column typography:** provider names render in the same body
  font family and size as the other text cells of the Models table (plain
  text, no `<code>`/monospace or chip styling). Verify the rendered cell at
  phone width; keep it plain `<td>` text and add a test asserting the cell
  markup carries no code wrapper.

### Horizontal scrolling for data tables

On phones, every data-grid table must scroll horizontally inside its own
wrapper instead of clipping text or hiding columns. This includes Activity,
all Savings grid tables, the Models catalog, the moved Decisions judge-models
table and any future `table.grid`: each `.grid-wrap` carrying a `table.grid`
gets `data-grid-scroll`, which already activates horizontal touch scrolling,
auto-width columns, nowrap cells and keeps all columns visible in the existing
CSS/JS grid enhancement (instead of overflowing clipped text as seen on
Activity). On phone widths a scroll grid's first column must not stay pinned
over the scrolled cells (the Models screenshot showed `Calls` clipped behind
the sticky `Model` column): `[data-grid-scroll]` grids release the sticky
first-column positioning at phone widths so the whole table scrolls cleanly.
The wrapper stays keyboard-focusable and the page itself never scrolls
sideways; desktop behavior is unchanged.

### Navigation spacing and layout gutters (iPad fix)

On an iPad landscape viewport the top navigation is compressed: the equal-width
rule `.top-nav .nav-link { flex: 1 1 0; min-width: 0 }` lets links shrink below
their icon+label width so text collides with neighbouring icons, and the
`<=1000px` rule zeroes the top-nav gap. Fix: top-nav links keep intrinsic width
(`flex: 0 0 auto; min-width: max-content`) and the nav scrolls only as a
fallback; the gap stays on the shared spacing scale (never 0); the tagline
hides at `<=1280px`; `.top-bar` horizontal padding is 0 inside `.app-shell` so
the brand edge matches the page content/card gutter at desktop/tablet (16px)
and phone (8px); page titles, tab rows (`.tablist`, `.settings-tabs`) and card
sections use the same `--space-*` scale for gaps and margins; 44px nav tap
targets, phone header fit and existing asserted rules stay intact.

## Activity logging for audio and decision (System One) calls

Observed live on the Activity tab: a succeeded transcription row showed result,
provider, model and router, but **How it was picked**, **What was tried** and
**Time to first reply** were all blank (—), and tokens showed `0 tok` /
`0 in · 0 out`. Causes today:

- audio and System One rows store attempt error classes inside an object
  shape the Activity row view does not parse as a candidate chain, so the
  chain reads as not recorded and retry status/filter never triggers;
- neither row type sets a selection rule, so "How it was picked" is blank;
- audio records no response latency; System One stores latency only in
  `jev_ms`, while the Activity field reads `ttft_ms`;
- these rows store zero token counts even though token usage does not apply.

Requirements:

- **What was tried:** for every transcription, speech and System One request,
  record each walked candidate in order with connection + model and a
  sanitized result/reason (e.g. connect, timeout, HTTP status class, invalid
  body; a resting skip is labelled as resting). Include the successful
  candidate. Upstream bodies, request content, keys and judge state/answers
  are never stored. Keep actual upstream send count separate from skipped
  candidates. Failed requests show all attempted candidates and reasons.
- **Retry/failover presentation:** a success after any failed or skipped
  earlier candidate shows "Succeeded after a retry" and counts as failover
  under the existing Result filter; first-try success stays "Succeeded".
  Existing stored rows with old shapes still render as today (no backfill).
- **How it was picked:** set a plain-language reason for these rows:
  - Audio: first in the chain; fallback after an earlier model failed;
    explicitly requested model (pinned full `connection/model`).
  - System One: active judge; named/requested decision model; fallback in the
    walk.
  Activity shows those words for audio/System One rows, never the chat
  "Judge's choice" default.
- **Time to first reply:** record and show latency for successful audio
  requests (request start to served reply ready; transcription includes the
  full transcript response, speech to response ready) and System One calls
  (total judge latency). Failed rows may leave it blank or show elapsed as
  today; no change to chat TTFT.
- **Tokens:** audio and System One rows with no token accounting show `—`
  instead of a misleading `0 tok` / `0 in · 0 out` (chat unchanged; if a row
  has real counts they are still shown).
- **Fail-fast rows:** when every audio candidate is resting, the recorded row
  shows the resting candidates/reasons, zero upstream sends and the resulting
  error class.
- **Activity view compatibility:** the row view/status/filter logic reads
  both old stored forms and the new candidate chain (including wrapper or
  bare-list forms used by chat rows). The API/export shapes stay compatible
  with existing fields.

## Verification

- Rust unit tests:
  - config parsing/validation of `jevFallbacks` (accept, reject unknown
    provider/blank model/over-limit/bad names, preserve siblings).
  - judge failover: tries primary then fallbacks in order; failing target sets
    rest and next target serves; resting primary is skipped on the next call;
    after rest expiry primary is tried first and resumes on success; all
    failing/resting returns failure so fallback tier applies; unavailable Zen
    target skipped without calling; status records serving target/fallback;
    no key or upstream body leakage.
  - audio: order preserved, failing candidate rested and next used, resting
    candidate skipped, success clears rest, all-resting fails fast without
    upstream call, explicit full-ref pinning still pins, error row shape and
    never-429 unchanged.
- GUI tests:
  - Routers tabs render Agents by default and Decisions/Audio when selected;
    Agents content/tabs preserved; Models page has catalog only;
    `/gui/models?tab=decision` redirects to Decisions; links updated.
  - Decisions tab contains judge card, fallback controls (ordered rows,
    callable-only options, unavailable note), Judge models table and Judge
    questions cards; save endpoints round-trip fallbacks, reject invalid and
    preserve on error; redirect goes to `/gui/routers?tab=decisions`.
  - Audio tab renders both cards with current chain refs, options list, add /
    reorder / remove save round-trip, invalid ref rejected, chains persist and
    other config untouched.
  - Existing judge/decision tests updated for new page location; live config
    load with existing chains unchanged.
  - Activity row views for new audio/System One rows: candidate chain with
    reasons, retry status and failover filter, selection reason, latency,
    tokens shown as — when absent; old stored shapes still render; failed and
    fail-fast rows record attempts correctly with no content/keys.
- Models page catalog: `org/model` (OpenRouter) rows show their attached
  provider names, lowest API price and usage summary; rows with only
  removed/unconfigured providers are absent; `:batch` variants are absent
  from DB refresh, list and routing; Providers cells use plain body markup
  (no code wrapper); all grids scroll horizontally on phones without sticky
  first-column overlap.
- JS asset tests: tabs/fallback/audio control wiring, no-reload refresh,
  combobox usage; all existing asset tests still pass.
- Full `cargo test --workspace --release` and node asset suites (excluding the
  pre-existing jsdom test) green.
- Live validation on a throwaway instance (never the production port/volume):
  render Routers at phone width, add fallback and audio models via UI flow,
  stop local judge → fallback answers, restore → returns after rest; stop local
  transcription → ElevenLabs answers and repeated requests do not wait on the
  dead local endpoint; confirm config round-trips with no secrets.
