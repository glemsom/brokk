# Kitty and Ghostty smoke checklist

Manual acceptance pass for the rich TUI feature set. Run in a real Kitty and a
real Ghostty window, and again under each degradation condition. Headless CI
cannot validate pixel compositing, font fallback, pointer shapes, or host
clipboard behavior, so attach real screenshots and a short design-review note
against the visual contract (`docs/architecture/visual-contract.md`).

## Preconditions

- A throwaway provider/model with a short streaming answer, plus a vision model
  (or a mocked provider) so turns finish quickly.
- One PNG, one JPEG, one animated GIF, and one unsupported file (e.g. `notes.txt`)
  on disk.
- `~/.config/brokk/config.toml` starts with `[terminal] notifications = true` and
  `[provider] vision = true`. Terminal colors, mouse capture, and pixel graphics
  are always managed by Brokk; legacy `manage_colors`, `graphics`, and
  `mouse_capture` keys are ignored. Save a config copy before the run; delete
  session state only after collecting evidence.

## Layout and baseline

- [ ] Launch at 120x40 and 80x24. Top rail is a one-row bar of tab pills; the
      trust rail is on the right at wide widths and hidden below 72 columns; the
      composer sits at the bottom. At 80x24 and larger the shell is inset by one
      cell on every side; at 60x20 or 120x20 it is flush.
- [ ] The desk is visibly darker than the panels; panels darker than the
      rail/composer. Every card shows a one-pixel steel top highlight; the
      composer keeps its accent rim. The active tab is an opaque accent-tinted
      pill with a soft cyan glow contained by the rail.
- [ ] Main window and trust rail share a bottom edge, with a one-row gutter above
      the composer and a two-column gutter between the cards. Shadows fade inside
      the desk margin and are not clipped flat at the terminal edge.
- [ ] Resize while idle and streaming, and trigger a full-screen clear without
      changing layout. No stale image, stretched card, duplicated tab, or clipped
      composer remains; every pixel surface is restored (rail micro-cards and face
      included) without new PNG transmissions when geometry survives the clear.
- [ ] Terminal title and progress indicator change only on turn-state changes, not
      per token. Title returns to `brokk · main` when idle.

## Streaming and transcript

- [ ] Send a prompt with fenced code, a diff, a table, inline links, and a bare
      URL. Text streams token-by-token without tearing. Code cards show language,
      filename, line count, and `[copy]`; copy yields exactly the source. Diff
      cards colorize and copy the original patch byte-for-byte. Tables wrap and
      keep alignment. Links are clickable with the expected pointer shape; unsafe
      schemes are not. Hover never starts a selection.
- [ ] Mouse-wheel scroll over the card, the rail, and with the palette open moves a
      few rows and stays pinned to the tail; a notch never selects text or activates
      a control. Drag-select copies exactly the visible plain rows via OSC 52;
      `Shift`+drag uses the terminal's native selection. Palette "Copy
      conversation"/"Copy all rows" behave as documented.

## Tool cards, retry, and errors

- [ ] Run a command with short output and one with >12 logical lines. The running
      timer updates in place; the long card collapses with an exact
      `… N lines hidden · expand` control and survives scroll, streaming, resize,
      and tab switch. Copy a tool command exactly; retry a failed call (it starts a
      normal visible turn, respects the busy queue, and does not run bash directly).
- [ ] Induce a provider/harness error: it renders as a distinct error block, the
      session stays alive, and the next turn works. Send Esc during a streaming turn
      and during a bash call: partial text is kept, the child process group is
      killed, progress clears, and the session remains usable.

## Command palette, mission control, and toasts

- [ ] `Ctrl+K` opens the palette; typing filters only the palette; Esc closes it.
      Palette actions match their direct shortcuts. `F3` opens mission control
      (one card per tab) with the documented Up/Down/Enter/click/Esc behavior.
- [ ] `Ctrl+W` and the palette "Close tab" close the active subagent tab but never
      main. Mission-control `x`/`Delete` closes the selected subagent; `X` closes
      every finished subagent tab. Main has no close affordance.
- [ ] Spawn two or three subagents: completion/failure raises at most three toasts,
      oldest first; hovering pauses dismissal, a click focuses the target tab.
      Toasts never cover the composer. With `notifications = false` no desktop
      notification appears; with it true they appear only when the terminal was
      explicitly unfocused, at most once per three seconds.

## Images

- [ ] Paste a screenshot with the Kitty clipboard: a chip appears with MIME, size,
      and remove hint; `Ctrl+X` removes the most recent image. Send it and confirm
      the provider receives it and the transcript records metadata/path.
- [ ] Drag a local PNG or `file://` URL onto the terminal; it attaches through
      validation. Attach four images then a fifth: the fifth is rejected with the
      documented count/byte/dimension hint. Try an unsupported file, an oversized
      image, and an animated GIF; confirm actionable statuses and the first-frame note.
- [ ] Send an assistant message containing `![alt](local.png)`; it renders inline.
      Remote, missing, and unsafe targets keep alt text and are never fetched.
- [ ] With graphics on, scroll a tall image partially off-screen and back: it is
      cropped while visible, culled off-screen, and re-placed without
      retransmission. Open zoom; the image appears above text, inline placements
      disappear, Esc/click closes and restores them.
- [ ] In tmux/zellij or an unsupported terminal, the same image shows a readable
      placeholder with `click to zoom · open · copy`; no pixel escape leaks. Startup
      surfaces the Kitty-graphics-not-detected warning toast.

## Settings and degradation passes

Repeat the flow, or the listed subset, under each condition:

- [ ] **Multiplexer**: inside tmux and zellij — startup warning toast, text-only
      path, correct resize, palette ownership of panes where allowed, no graphics
      query or placement escapes.
- [ ] **Notifications off** (`notifications = false`): no notification on an
      unfocused turn; in-app status/toast intact; persists across restart.
- [ ] **Vision off** (`vision = false`): attaching an image and sending is rejected
      with a clear composer status and the chip stays attached; persists across restart.
- [ ] **Unknown/text-only terminal**: startup warning toast, no pixel escapes,
      readable placeholders, session fully usable.
- [ ] **Legacy config**: `manage_colors`, `graphics`, `mouse_capture` present at
      startup are ignored cleanly; saving drops them while preserving `notifications`.

## Overlays, tabs, and focus precedence

- [ ] Open settings, palette, skill picker, `@` autocomplete, mission control, and
      zoom in turn. Each owns input while open, hides or dims shell chrome, and
      restores the previous state on close.
- [ ] Switch tabs while images, a zoom overlay, a tool card, and a queue chip are
      present. Placements and state are cleaned for the outgoing tab and rebuilt for
      the incoming one; no stale rows, images, chips, or hitboxes remain.
- [ ] Type while a turn is busy: the message queues with a chip; queues are isolated
      per tab. The chip, image chip row, status line, and toasts never overlap the
      composer input or each other.
- [ ] Click a tab, trust-rail copy affordance, link, tool expand/collapse, retry,
      mission card, toast, and zoom block. Clicks resolve at the correct precedence,
      and a stale hitbox after resize is harmless.
- [ ] With several subagent tabs, slash commands stay main-tab only; follow-up text
      on subagent tabs still sends normally.

## Exit and cleanup

- [ ] `Ctrl+C` from idle and from a running turn. The alternate screen, mouse
      capture, bracketed paste, keyboard enhancements, colors, selection, cursor,
      focus reporting, progress, and graphics are restored.
- [ ] Force a panic in a development build while graphics/colors are active: the
      panic hook performs the same cleanup and the shell prompt is usable, with no
      stale images or palette residue.
- [ ] Exit and relaunch. Settings persist; no stale graphics or palette values
      survive the previous process.

## Evidence for design review

- [ ] Capture Kitty and Ghostty screenshots for: idle shell, streaming answer with
      code/diff/table, tool cards collapsed/expanded, command palette, mission
      control with toasts, image chip/composer, inline images, and zoom. Plus one
      each for tmux/zellij and an unsupported text-only terminal.
- [ ] Write a short note comparing the captured frames to the visual contract: what
      matches, intentional deviations, and follow-up polish items.
