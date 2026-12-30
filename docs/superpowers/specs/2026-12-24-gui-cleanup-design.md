# DuskRouter GUI cleanup: design (approved 2026-12-24, US Eastern)

## Intent
The phone GUI is hard to read and understand. Make it condensed, plain and simple.

## Goals
- Headline: `You're Live - routing smartly.` and `Routing smartly - Shadow is watching.`
- Pick cards (Home, Activity): the line under the model starts with `Why:`. Hidden when it would only repeat the difficulty level shown in the chip.
- Bottom bar: Home, Routers, Activity, Savings only.
- Header: a menu button replaces the Settings gear and holds Roles, Models, Wizard, Settings.
- Models catalog: numbered one-line rows, each opening for details. Refresh must not blank data that was already there. Fill remaining blanks from models.dev; if models.dev is down or bad, keep the last good data.
- Roles: plain explanation of what a role is and does; one closed row per role; searchable model dropdowns instead of free text; wait time as a dropdown.

## Non-goals
- No light mode work (the app is already dark only; the "sun" was the Settings gear).
- Desktop top menu stays as it is.
- Catalog still shows at most 50 per search.
- No deploy, commit or push.

## Removed
- Roles: Merge and Auto-group (both leave only one of the involved roles with a model list).
- Roles: the old OpenCode router snippet and the "inert today" copy (that router is gone; role routes are live through `pipeline.rs resolve_router`).

## Approaches
- Roles: explain plus dropdowns (picked: routes are live, so hiding the page would lose a working feature).
- Catalog blanks: fix the Refresh bug only, or fix it and add models.dev (picked: the provider alone leaves most fields blank).

## Constraints
- Rust/axum + Askama, plain CSS/JS. No new dependency unless unavoidable.
- Tests never touch the real network.
- Filled prices feed Savings, and filled catalog data feeds routing candidates (price, context size, abilities).
- models.dev prices are used only for the matching provider; no cross-provider guessing.

## Left to the builder
Exact markup and CSS, how the models.dev data is cached, and where the merge of blank fields lives.
