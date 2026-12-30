# Phone tables and provider cards

Approved 2026-12-26 from a mockup ("Build it like this").

## Intent
The user runs DuskRouter from an iPhone. Models, Activity and Savings stack every table row into a tall label/value list, which is unusable. Provider cards are wordy and large.

## Design
- One compact table style on Models, Activity and Savings: first column pinned, header pinned, scrolls both ways, tap a row for the rest, tap a heading to sort, search plus one Filters panel with a control per column.
- Models collapsed row: Model, AA, TB 4.1, Context, Omni, Halluc., DeepSWE, Calls, Cost. Expanded: Providers, Can do, List price, Tokens, Last used.
- Activity collapsed row: Time, Model, Level, Result, Provider, Tokens, Cost, Saved. Expanded: why, what was tried, first reply, router. Sharing weights move to their own collapsed section. Server filters and export become one collapsed section.
- Savings: every table uses the same style; long explanations are folded away.
- Context reads "200K" or "1M" (1,000,000 and up), once. Safari must not turn numbers into phone links.
- Provider card: title and plan pill; one small muted line (status, "updated <time>" once, model count); meters "N% used · resets X"; forecast hidden when there is not enough history; one small stats line; Settings and Replace key collapsed by default and holding sign-in-again, test, key and remove.
- No Type field. Plan field only on OpenCode Go. No API key field where the user signs in instead.

## Added by the user after approval (2026-12-26)
- Cost columns show "API list" and "Actual cost" (Models, Activity, Savings). This replaces the single Cost column above.
- DeepSWE is removed from the screen (data loading untouched).
- "Omni accuracy" and "Hallucination" read "AA-Omni" and "AA-Halluc". A collapsed note gives each score's source and last-updated date.

- Activity has a "Caller" column next to Time: the assigned name of the API key that made the request, filterable.

- Savings top tiles read "Actual cost" and "API list cost" (not "Spent" / "Would cost"); "Saved" is the difference of those two. The list/actual price toggle goes, since both are shown. The older "if everything used the top Complex model" comparison applies only to auto-routed requests and lives in the Auto router section.
- Savings is split into two sections (user, 2026-12-26), in this order:
  1. "Subscription plans": the headline value, the per-provider breakdown, and savings by model, all against what the plans cost.
  2. "Auto router": only auto-routed requests, compared with sending them all to the top Complex model, plus the router's own detail (difficulty spread, which model does best per kind of work).
  Figures from one section are never mixed into the other. This replaces "moves into the folded detail" for router figures.
- The goal of the Savings tab is to show what each subscription is actually worth (user, 2026-12-26). That is the headline: total API list value delivered against total subscription cost for the period, then the per-provider breakdown, above everything else. Only traffic that went through DuskRouter counts, and the page says so.
- Savings has a per-provider breakdown at the top: API list, Actual cost, subscription cost for the period, and how the usage compares with the subscription (difference and multiple). Pay-per-token providers show "—" for subscription. Unknown is "—", never $0; say so when actual is known for only part of the requests.

## Non-goals
Bottom bar, Routers page, Home, data collection, pricing logic.

## Approaches considered
- Real table that scrolls sideways (chosen): matches the request, keeps columns comparable.
- Stacked cards with an accordion: tidier, but no side-by-side comparison, which is why the current pages fail.
