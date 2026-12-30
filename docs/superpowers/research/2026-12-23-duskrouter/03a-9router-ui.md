# 9router UI research — for DuskRouter planning

Source: local clone at `C:/Users/<user>/AppData/Local/Temp/opencode/9router-research` (github.com/decolua/9router, `package.json` v0.6.5). Code read only; nothing was run, so visual claims are from class/token inspection, not screenshots. Licence: **MIT** (`LICENSE`, © 2024–2026 decolua and contributors) — copying UI patterns is fine; copy code only with the notice kept. For DuskRouter, treat this as pattern evidence, not a dependency.

## 1. Screen map

Public: `/` redirects to `/dashboard` (`src/app/page.js`); `/landing` marketing page (Hero, Get Started, How It Works, Features, Footer in `src/app/landing/`); `/login` (password + OIDC/SAML SSO, forced password change on first run, `src/app/login/page.js`); `/callback` OAuth return.

Dashboard shell (`src/app/(dashboard)/layout.js` → `src/shared/components/layouts/DashboardLayout.js`: glass sidebar + header + scrolling content, `max-w-7xl` centred column, full-height exception for chat).

| Page (route) | What it does |
|---|---|
| Dashboard home `/dashboard` | Same as Endpoint page: `EndpointPageClient` with `machineId` (`dashboard/page.js`). |
| Endpoint & Key `/dashboard/endpoint` | The front door: local/tunnel/Tailscale base URLs with copy buttons, API-key list + Create Key, key limits/access controls, security warnings (`endpoint/EndpointPageClient.js`, `endpoint/components/*`). |
| Providers `/dashboard/providers` (+`/new`, `/[id]`) | Catalogue grouped Custom / OAuth / Free Tier, search+filter, “Test All” connection checks-card grid; detail page = connections, models, custom model/config, many auth/import modals. |
| Combos `/dashboard/combos` | Virtual models: ordered drag-to-reorder model pools, strategy picker (Fallback / Round Robin / Smart / Fusion), per-modality capacity fallbacks; empty state “No combos yet”. |
| Usage `/dashboard/usage` | Overview cards, charts, provider topology graph, token table, Request Details tab; period switching (`usage/page.js`, `usage/components/*`). |
| Quota Tracker `/dashboard/quota` | Thin wrapper reusing `ProviderLimits` (progress bars/tables per provider) with skeleton fallback. |
| Token Saver `/dashboard/token-saver` | Compression/cache savings toggles (`TokenSaverClient.js`). |
| CLI Tools `/dashboard/cli-tools` (+`/[toolId]`) | One setup card per client tool (Claude Code, Codex, OpenCode, Cline, Copilot, … ~20 components in `cli-tools/components/`), base-URL/key pickers, MITM cards. |
| Media Providers `/dashboard/media-providers/...` | Accordion kinds: Embedding, Text-to-Image, Image-Text, TTS, STT, Web Search, Web Fetch, Video, Music, System One (`src/shared/constants/providers.js`); list, `[kind]/[id]` detail with example/curl cards, media combo builder, combined Web page. |
| Proxy Pools `/dashboard/proxy-pools` | Outbound proxy pools CRUD (own 1,217-line page). |
| Translator `/dashboard/translator` | Format-translation debugging (“Translator Debug”, 312 lines). |
| Skills `/dashboard/skills` | Agent-skill list linking out to GitHub. |
| Console Log `/dashboard/console-log` | Live server console stream (`force-dynamic`). |
| MITM `/dashboard/mitm`, PXPIPE `/dashboard/pxpipe`, Basic Chat `/dashboard/basic-chat` | Interception/image-pipe pages; Basic Chat is a simple in-browser chat tester — all thin wrappers over `*Client.js`. |
| Pricing `/dashboard/settings/pricing` | Local price overrides (“How Pricing Works” explains override-then-model-price). |
| Profile `/dashboard/profile` | Account/server settings incl. Local Mode password-only/both auth (1,699-line page — the settings sink). |

## 2. Information architecture

- **Nav:** fixed left sidebar (`src/shared/components/Sidebar.js`, ~480 lines, `w-72`, rounded glass pane) with icon+label rows, active-state fill, an accordion for Media Providers, and footer links (Profile, external promo). Header (`Header.js`) carries per-route title/breadcrumbs, global search store, language switcher, theme toggle, menu. On mobile the sidebar becomes an off-canvas drawer with scrim + Escape close (`DashboardLayout.js`).
- **Main flows:** everything orbits Endpoint: get/create a key → add a provider (Providers → New/detail modals) → optionally build a Combo → point a CLI tool at the endpoint (CLI Tools cards) → watch Usage/Quota. “Test All” on Providers is the health ritual.
- **Empty states:** consistent card-style pattern, e.g. Endpoint “No API keys yet — Create your first API key to get started” + button (`EndpointPageClient.js:1087`), Combos “No combos yet” (`combos/page.js:480`), plus search-no-match variants and skeleton loaders (`CardSkeleton`).
- **Onboarding:** no wizard. First-run password `123456` is shown on the login card; forced change; then the Endpoint page is home. Landing page does the selling, dashboard does not teach. Copyable install command on the sidebar logo.

## 3. Visual patterns — copy / avoid

**Copy for a small tool**
- Warm neutral tokens, not pure black/white: light bg `#FDFAF6`, dark bg `#1a1a1a`/`#262626` surfaces; single coral brand `#e56a4a` (hover `#c24a2f`) reserved for primary actions/active states (`src/app/globals.css`). That is already DuskRouter’s intended palette family.
- One card system: `Card`/`Card.Section`/`Card.Row` with icon-in-circle header, `p-3/p-4/p-6/p-8` steps, generous radii (brand 12px, large 22px, glass 26px, sidebar `[28px]`), hairline borders `white/9%` or `slate/9%`, soft warm shadows. Sections read at a glance.
- Pill buttons (`rounded-full`, `h-7/h-9/h-11`, `active:scale-[0.97]`) and tonal secondary surfaces (`white/10` dark) — friendly without bevels; comment in CSS: “slight tonal change, never lift or bevel”.
- System-first type: SF Pro on Apple, Inter elsewhere (`--font-sans`), mono for URLs/keys/numbers; small dense labels (12–14px) with `font-medium` muted text — scannable dashboard density that still feels calm.
- Inline feedback everywhere: copy buttons flip icon to check, toasts top-corner (`lg-toast`), status pills for latency/tokens, skeleton cards while loading.

**Avoid / don’t import**
- Glassmorphism stack: `--lg-blur-strong` backdrop blur + saturate on sidebar/cards — pretty, but costly on iOS Safari and low-end GPUs; DuskRouter wants flat. Borrow the tint/border discipline, skip blur.
- Icon font dependency: Material Symbols ligatures (149KB woff2 in `src/app/fonts/`, hidden until loaded) — delays icons and hurts a11y/SEO; inline SVGs are lighter for a tiny router.
- Modal sprawl: 50+ shared components and dozens of auth/import modals; one 1,699-line Profile page and 1,393-line Combos page. Fine at 9router’s scale, wrong for DuskRouter.
- Hidden nav items (Basic Chat, PXPIPE commented out in Sidebar) and promo links in chrome (9remote etc.) — clutter a small tool shouldn’t copy.

## 4. Stack and shipped weight

Next.js `^16.5.3` + React (`next build --webpack`, standalone output via `next.config.mjs`/postbuild asset copy; dev port 20127) with Tailwind CSS v4 (`@import "tailwindcss"`, `@tailwindcss/postcss`), zustand stores (`themeStore`, notifications, header search), `@dnd-kit/*` for combo/tool-card dragging, `@xyflow/react` for the Usage topology graph, `@monaco-editor/react`/`monaco-editor` somewhere in config editing, `recharts` for usage charts, `material-symbols` icon font, `marked`, `next/font` Inter.

29 production dependencies in `package.json` (plus `sql.js`, `better-sqlite3`, SAML/JOSE etc. on the server side). **No built bundle exists in the clone** (no `.next/`), so shipped weight could not be measured — only source static weight: 597 JS files under `src/`, ~9,900 lines across `page.js` files, 51 shared components, 149KB icon font, plus a 773KB provider PNG and ~700KB of i18n literal JSONs in `public/`. Treat “not fast” as plausible: Next SSR + Monaco + XYFlow + Recharts + blur is heavy for a local router GUI. DuskRouter’s tiny-Rust-server goal is the right contrast — ship one page, no framework tax, system fonts.

## 5. Routing explanation UI — does it show why?

Partially, and mostly as positive evidence only:

- **Combos explain intent:** strategy labels say it plainly — “Fallback — try in order; next on failure”, “Round Robin — rotate”, “Smart Router — System One”, “Fusion — panel + judge” (`combos/page.js:52–55, 407`), with the ordered pool visible via drag handles. That is the clearest “why” surface.
- **Usage shows outcomes, not reasons:** Request Details table (`usage/components/RequestDetailsTab.js`) lists Timestamp/Model/Provider/tokens/TTFT+Total latency; row click opens a modal with id, provider name, model, status (green/red text), latency, token breakdown. No attempt chain, no “fell back because…”, no rejected-provider reason found in the searched UI files. Provider Topology (`ProviderTopology.js`, React Flow) draws providers as nodes with glowing edges for active traffic — lively, but it shows *where*, not *why*.
- Console Log and Provider “Test All” give operational hints, not per-request routing reasons.

**DuskRouter opportunity:** copy the combo list + strategy sentence, then add the missing piece — per-request “tried A (429) → B OK in 1.2s” line in the request log. That single row answers the user complaint that 9router “hides its routing” while keeping the friendly card UI.

Uncertainty: server-side routing decisions may exist in APIs not inspected here; claim is limited to the dashboard UI files searched. Bundle weight is source-only (no build performed, per read-only brief).