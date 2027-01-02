# Visual contract

The visual target: brand palette, layout, chrome, and degradation behavior.

## Degradation matrix

Every feature is usable without the optional terminal capabilities. Probed
capabilities decide the pixel path; colors and mouse capture are always owned.

| Condition | Behavior |
|---|---|
| Kitty or Ghostty with graphics detected | Pixel chrome behind text, inline transcript images with sliced scroll/zoom, face image; text, selection, and copy remain ordinary cells. |
| tmux or zellij | `multiplexer` is recorded, `is_graphics_usable()` is false; a startup warning toast announces text-only fallback/degraded visuals, and full text UI, links, palette, mission control, toasts, and image metadata all still work. |
| No Kitty graphics / unknown terminal | Probe degrades to `Capabilities::text_only()`; the same startup warning toast appears, no pixel escapes are emitted, and the same text surfaces remain. |
| `terminal.notifications = false` | Completion/failure OSC notifications are suppressed; in-app status and toasts are unchanged. |
| Terminal unfocused unknown | Notifications stay silent until focus reporting explicitly reports `FocusLost`. |
| Clipboard paste unsupported | Kitty `OSC 5522` images are not available; ordinary bracketed-text paste and drag/drop path detection still work. |
| `provider.vision = false` | An attachment-bearing turn is rejected before it starts with a composer/status message; attached chips are never silently dropped. |
| No background HTML/image compositing | Inline/zoom image blocks keep readable placeholder rows (filename, MIME, size, dimensions, actions); copy text never includes image metadata. |
| Panic or clean exit | Idempotent effects cleanup restores colors and mouse capture, clears progress/focus reporting, and deletes graphics only when the probed capabilities allowed them. |

## Brand palette and chrome

The palette is a fixed brand set defined in `tui/theme.rs` and used by every
surface: a near-black desk (`BG`), a lifted panel (`PANEL`), an elevated chrome
surface (`ELEVATED`), cyan/blue accent, violet for context, green for
healthy/sandbox, amber for warnings, red for errors. The layout is
a top rail with tabs, main window as a quiet floating card,
right trust rail roughly a quarter of the terminal width (clamped to 30–48
columns and hidden below 72 columns), composer as the slightly stronger card
with an accent rim, and a footer hint line. The main window and the trust rail
share the full body height and end on the same row, with a quiet one-row gutter
between the cards and the composer and a two-column gutter between the main
window and the trust rail. Emojis and box drawing must render cleanly in
Ghostty/kitty.

At 80x24 and larger, pixel chrome insets the whole shell by one cell so the
desk surrounds the cards and the backdrop covers the entire viewport. The
margin disappears on narrow or short terminals, and text-only terminals always
keep the flush composition. Every card carries the steel `ChromePalette::rim`
one-pixel top highlight; the accent rim is reserved for the composer.

Every brand gradient goes through `theme::lerp_color` / `theme::ramp`, so the
wordmark, gauge fills, and pixel chrome share one ramp primitive. The wide
wordmark is a five-row cyan→violet ramp; gauge fills brighten toward their
leading edge (`theme::lighten`); text-mode composer borders use the accent on
focus and return to neutral steel while an overlay owns input. The top rail is
a one-row tab bar with a workspace/branch chip on the right when it fits; the
chip is part of the pixel-chrome model only. Without pixel chrome the active tab
is a `theme::TAB_ACTIVE` tinted one-row pill (accent foreground on a cool lifted
surface) and hover uses the next surface step; with graphics the active/hover
surfaces move to the pixel pill behind
fill-free text, clipped to the rail so no light leaks into the transcript.

With Kitty graphics usable, the shell is planned by
`graphics::plan_shell_chrome_with` and the frame-derived
`ShellChromeHints`:

- `active_tab` adds a one-row pill behind the selected rail tab. Its fill is
  the elevated rail surface tinted toward the accent, with an accent border
  gradient, an accent rim, and a quiet glow at `z = -4` above the rail card;
- `hovered_tab` adds a second, weaker pill at the same z: the next neutral
  surface step (`CURSOR_LINE`, the same step text mode uses), with a faint
  accent rim but no glow. When the pointer rests on the active tab the hints
  match and no hover surface is emitted;
- `rail_cards` adds one clipped micro-card per trust-rail section at `z = -4`,
  with the elevated fill, a semantic accent hairline, a steel top rim, and a
  small contact shadow; the pixelless header row carries the accent dot and
  muted label;
- `composer_focused`/`composer_busy` drive the composer rim and an emitted
  accent glow (stronger and wider while a turn runs).

The rail model is text-free in the chrome plan. `LayoutAreas::top_rail` is a
single row in both modes; the text renderer falls back to the same tab data
with a `theme::TAB_ACTIVE` fill (or `theme::CURSOR_LINE` for hover). Each tab's
hitbox is the full pill rectangle, and the hover tooltip anchors below the pill
rather than over its label. Tabs are laid out left to right; a tab that would
overrun the rail is clipped at the rail edge and its hitbox is clipped to match,
so no hitbox ever extends outside the rail. Before laying out the tabs, the
renderer reserves the right-aligned workspace/branch chip only when every tab
still fits beside it. The rail card and its pills share one light box: the bar
plus the desk above it and the one-row gutter below it, stopping at the main
card's top edge. Their glow and shadow can therefore light the bar and fade
into the quiet gutter, but never streak into the transcript's top padding. Both
the active and hover keys are treated as content by the debounce, so moving the
selection or the pointer never invalidates the rest of the chrome cache.

`ChromeSurface` supports two declarative light effects: `shadow`/
`ambient_shadow` for cast darkness and `glow` (a new `Glow { color, blur }`)
for emitted colour. Glows are painted before shadows and use a squared falloff
outside the rounded body, so they read as light rather than a fill. When a
glow's blur is wider than the surface's bleed (for example the composer's halo
in the one-row gutter), the renderer fades it to nothing within the
canvas instead of letting it stop dead at the canvas edge as a flat band.
Cards carry a `fill` → `fill_deep` vertical gradient, every card (including
each rail micro-card) carries the steel top rim, overlay cards carry an accent
rim and glow, and the active-tab pill is treated as content by the debounce:
moving it on a tab switch never invalidates the rest of the chrome cache. The
main card paints below the rail, trust rail, and composer (`z = -6`) so its
shadow bleed is covered by adjacent opaque cards. `ChromeSurface::clip` keeps a
card's light out of the *body* of an adjacent opaque card, but lets it fade into
the desk margin and the one-row gutter: the composer's upward shadow reaches the
main card's bottom edge, the rail's downward shadow fades into the gutter above
it, and every card's canvas may expand on all four sides
inside `viewport`. `ChromeSurface::glow_clip` is a glow-only clip applied on top
of that canvas: the composer uses it to keep its accent halo inside its own top
edge while its black shadow still fades into the gutter. The main shadow
therefore stays visible on the left, right, top, and bottom,
including after the first prompt, when the composer switches to its stronger
busy glow.
