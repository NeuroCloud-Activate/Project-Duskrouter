# DuskRouter theme: usage rules

Tokens live in `theme.css`. Components use semantic tokens, never raw palette, `--tint-*` or `--shade-*` variables. Planning spec only.

**Look:** warm charcoal cards, each named by a solid sand "folder tab"; tiers read like signal bars. Flat fills only: no gradients, glow or drop shadows.

## Where each token goes

| Token | Use |
|---|---|
| `--bg-page` | Page behind everything |
| `--bg-bar` | App header, bottom nav |
| `--surface-1` | Section card |
| `--surface-2` | Row or tile inside a card |
| `--surface-3` | Hover, popover, menu |
| `--field-bg` | Text inputs, selects |
| `--section-tab-bg`, `--section-tab-text` | Section title tab |
| `--border-strong` | Edges of cards, tiles, popovers, inputs |
| `--border-subtle` | Dividers inside one surface; never the only boundary |
| `--text-primary` | Body, titles, values |
| `--text-secondary` | Labels, descriptions |
| `--text-muted` | Hints, timestamps, placeholders |
| `--accent` | Links (underlined), current nav item (also bold with a 4px bar, plus `aria-current`) |
| `--focus-ring` | `:focus-visible` outline, `--focus-width` wide, `--focus-offset` out |

## Keeping sections separate

Neighbouring surface fills differ only slightly in brightness, so fill is never the only separator. Every section uses all of:

1. `--section-gap` of `--bg-page` between cards.
2. `--border-width` solid `--border-strong` around each card (3:1 or better).
3. A sand title tab (`--section-tab-bg`) at the card's top left, `--radius-md` on top corners.

Nested tiles (`--surface-2`, and `--surface-3` popovers) also take the `--border-strong` edge. Header and bottom nav take it on the side facing content. Maximum depth: page → card → tile.

## Buttons

| Button | Fill / hover / press | Text | Use |
|---|---|---|---|
| Primary | `--btn-primary-bg` / `--btn-primary-bg-hover` / `--btn-primary-bg-press` | `--btn-primary-text` | One per view |
| Secondary | `--btn-secondary-bg` / `--btn-secondary-bg-hover` / `--btn-secondary-bg-press`, edge `--btn-secondary-border` | `--btn-secondary-text` | Other actions |
| Danger | `--btn-danger-bg` / `--btn-danger-bg-hover` / `--btn-danger-bg-press` | `--btn-danger-text` | Delete, stop; verb label |
| Quiet | none | `--btn-quiet-text` | Low-priority actions |
| Disabled | `--btn-disabled-bg` | `--btn-disabled-text` | Also set `disabled` |

All targets are at least `--touch-min` square, including quiet buttons and clickable chips.

## Tiers (never colour alone)

Each tier shows its **name** plus a 4-bar icon with N bars filled. Chips are `--radius-pill`.

| Tier | Icon | Text/icon on surfaces | Chip fill | Chip text | Hue |
|---|---|---|---|---|---|
| SIMPLE | 1 of 4 bars | `--tier-simple-color` | `--tier-simple-fill` | `--tier-simple-on` | Sage |
| MEDIUM | 2 of 4 bars | `--tier-medium-color` | `--tier-medium-fill` | `--tier-medium-on` | Honey |
| COMPLEX | 3 of 4 bars | `--tier-complex-color` | `--tier-complex-fill` | `--tier-complex-on` | Coral |
| REASONING | 4 of 4 bars | `--tier-reasoning-color` | `--tier-reasoning-fill` (edge `--tier-reasoning-border`) | `--tier-reasoning-on` | Slate |

## Status (never colour alone)

| Status | Token | Icon | Word |
|---|---|---|---|
| ok | `--status-ok` | check in circle | "OK" |
| warn | `--status-warn` | triangle | "Warning" |
| error | `--status-error` | cross in octagon | "Error" |
| info | `--status-info` | "i" in circle | "Info" |
| idle | `--status-idle` | hollow circle | "Idle" |

- Status is icon + word as plain text on a surface; tiers are filled pills with bars. This keeps the shared hues unambiguous.
- Banners: `--surface-2` with a 6px left stripe in the status colour.
- Use inline SVG icons (`currentColor`); some Unicode symbols render as emoji on iOS.

## Type, shape, spacing

- `--font-display` for titles and headline numbers, `--font-body` for the rest, `--font-mono` for model names and IDs.
- Sizes `--text-xs` to `--text-2xl`; weights `--weight-regular`, `--weight-medium`, `--weight-bold`.
- Radius: controls `--radius-sm`, tiles `--radius-md`, cards `--radius-lg`.
- Spacing: `--space-1` to `--space-7` only.

## iOS Safari

- Outside `theme.css`: set `color-scheme: dark` and `<meta name="theme-color" content="#181716">`.
- Use `viewport-fit=cover` and pad bars with `--safe-top`, `--safe-bottom`, `--safe-left`, `--safe-right`.
- Inputs use `--text-md` (smaller text makes iOS zoom on focus). Do not disable pinch zoom.
- Wrap hover styles in `@media (hover: hover)` so they do not stick after a tap.
- Not yet tried on a real iPhone.

## Contrast (computed, WCAG 2.x)

Only the pairs below are allowed. All text is held to 4.5:1, whatever its size; edges, focus ring and chip outlines to 3:1. Disabled controls are exempt from WCAG but still listed.

<!-- contrast:start -->
| Kind | Foreground | Background and ratio | Minimum |
|---|---|---|---|
| text | `--text-primary` | `--bg-page` 14.59<br>`--surface-1` 12.07<br>`--surface-2` 9.99<br>`--surface-3` 8.42<br>`--bg-bar` 10.74<br>`--field-bg` 14.59 | 4.5:1 |
| text | `--text-secondary` | `--bg-page` 10.48<br>`--surface-1` 8.67<br>`--surface-2` 7.17<br>`--surface-3` 6.05<br>`--bg-bar` 7.71<br>`--field-bg` 10.48 | 4.5:1 |
| text | `--text-muted` | `--bg-page` 8.49<br>`--surface-1` 7.02<br>`--surface-2` 5.81<br>`--surface-3` 4.90<br>`--bg-bar` 6.25<br>`--field-bg` 8.49 | 4.5:1 |
| text | `--accent` | `--bg-page` 9.12<br>`--surface-1` 7.54<br>`--surface-2` 6.24<br>`--surface-3` 5.26<br>`--bg-bar` 6.71 | 4.5:1 |
| text | `--btn-quiet-text` | `--bg-page` 9.12<br>`--surface-1` 7.54<br>`--surface-2` 6.24<br>`--surface-3` 5.26<br>`--bg-bar` 6.71 | 4.5:1 |
| text | `--tier-simple-color` | `--bg-page` 6.57<br>`--surface-1` 5.43<br>`--surface-2` 4.50 | 4.5:1 |
| text | `--tier-medium-color` | `--bg-page` 9.12<br>`--surface-1` 7.54<br>`--surface-2` 6.24 | 4.5:1 |
| text | `--tier-complex-color` | `--bg-page` 6.97<br>`--surface-1` 5.77<br>`--surface-2` 4.77 | 4.5:1 |
| text | `--tier-reasoning-color` | `--bg-page` 8.06<br>`--surface-1` 6.67<br>`--surface-2` 5.52 | 4.5:1 |
| text | `--status-ok` | `--bg-page` 6.57<br>`--surface-1` 5.43<br>`--surface-2` 4.50 | 4.5:1 |
| text | `--status-warn` | `--bg-page` 9.12<br>`--surface-1` 7.54<br>`--surface-2` 6.24 | 4.5:1 |
| text | `--status-error` | `--bg-page` 6.97<br>`--surface-1` 5.77<br>`--surface-2` 4.77 | 4.5:1 |
| text | `--status-info` | `--bg-page` 8.06<br>`--surface-1` 6.67<br>`--surface-2` 5.52 | 4.5:1 |
| text | `--status-idle` | `--bg-page` 8.49<br>`--surface-1` 7.02<br>`--surface-2` 5.81 | 4.5:1 |
| chip | `--tier-simple-on` | `--tier-simple-fill` 6.57 | 4.5:1 |
| chip | `--tier-medium-on` | `--tier-medium-fill` 8.88 | 4.5:1 |
| chip | `--tier-complex-on` | `--tier-complex-fill` 6.79 | 4.5:1 |
| chip | `--tier-reasoning-on` | `--tier-reasoning-fill` 7.03 | 4.5:1 |
| tab | `--section-tab-text` | `--section-tab-bg` 10.20 | 4.5:1 |
| button | `--btn-primary-text` | `--btn-primary-bg` 8.88<br>`--btn-primary-bg-hover` 10.27<br>`--btn-primary-bg-press` 7.16 | 4.5:1 |
| button | `--btn-secondary-text` | `--btn-secondary-bg` 8.42<br>`--btn-secondary-bg-hover` 6.43<br>`--btn-secondary-bg-press` 9.99 | 4.5:1 |
| button | `--btn-danger-text` | `--btn-danger-bg` 6.79<br>`--btn-danger-bg-hover` 8.41<br>`--btn-danger-bg-press` 5.67 | 4.5:1 |
| button (disabled) | `--btn-disabled-text` | `--btn-disabled-bg` 5.81 | 4.5:1 |
| edge | `--border-strong` | `--bg-page` 5.76<br>`--surface-1` 4.76<br>`--surface-2` 3.94<br>`--surface-3` 3.32<br>`--bg-bar` 4.24<br>`--field-bg` 5.76 | 3:1 |
| edge | `--btn-secondary-border` | `--bg-page` 5.76<br>`--surface-1` 4.76<br>`--surface-2` 3.94<br>`--surface-3` 3.32<br>`--bg-bar` 4.24 | 3:1 |
| focus | `--focus-ring` | `--bg-page` 10.22<br>`--surface-1` 8.45<br>`--surface-2` 6.99<br>`--surface-3` 5.90<br>`--bg-bar` 7.52<br>`--field-bg` 10.22 | 3:1 |
| shape | `--btn-primary-bg` | `--bg-page` 9.12<br>`--surface-1` 7.54<br>`--surface-2` 6.24<br>`--surface-3` 5.26<br>`--bg-bar` 6.71 | 3:1 |
| shape | `--btn-danger-bg` | `--bg-page` 6.97<br>`--surface-1` 5.77<br>`--surface-2` 4.77<br>`--surface-3` 4.03<br>`--bg-bar` 5.14 | 3:1 |
| shape | `--tier-simple-fill` | `--bg-page` 6.57<br>`--surface-1` 5.43<br>`--surface-2` 4.50<br>`--surface-3` 3.79<br>`--bg-bar` 4.84 | 3:1 |
| shape | `--tier-medium-fill` | `--bg-page` 9.12<br>`--surface-1` 7.54<br>`--surface-2` 6.24<br>`--surface-3` 5.26<br>`--bg-bar` 6.71 | 3:1 |
| shape | `--tier-complex-fill` | `--bg-page` 6.97<br>`--surface-1` 5.77<br>`--surface-2` 4.77<br>`--surface-3` 4.03<br>`--bg-bar` 5.14 | 3:1 |
| shape | `--tier-reasoning-border` | `--bg-page` 8.06<br>`--surface-1` 6.67<br>`--surface-2` 5.52<br>`--surface-3` 4.65<br>`--bg-bar` 5.94 | 3:1 |
| shape | `--section-tab-bg` | `--bg-page` 10.48<br>`--surface-1` 8.67 | 3:1 |

119 allowed pairs checked. Weakest text: `--tier-simple-color on --surface-2` 4.50:1. Weakest edge/shape: `--border-strong on --surface-3` 3.33:1.

### Forbidden

Anything not listed above, in particular:

| Pair | Example ratio |
|---|---|
| Tier or status colour as text on `--surface-3` or `--bg-bar` | 4.03:1 |
| Raw coral as text | 3.68:1 |
| Raw driftwood or walnut taupe as text | 2.93:1 |
| Muted or coloured text on `--border-subtle` used as a fill | 3.74:1 |
| `--text-primary` or white-ish text on honey, sage or coral fills | 1.60:1 |
| `--border-subtle` as a control or section edge | 1.88:1 |
| Raw slate as text or icon on dark | 1.72:1 |
<!-- contrast:end -->
