# Kitty and Ghostty smoke checklist

This is the manual acceptance pass for the rich TUI feature set. Run it in a real
Kitty and a real Ghostty window, and again under each degradation condition.
Headless CI can verify the effects seam, layouts, and state machines, but it
cannot validate actual pixel compositing, terminal font fallback, pointer
shapes, or host clipboard behavior. No screenshots can be produced in the
headless build environment; attach real screenshots and a short design-review
note against the "Visual contract" section of `docs/architecture.md` when
performing this checklist.

## Preconditions

- Set up a throwaway provider/model with a short streaming answer and a vision
  model (or a locally mocked provider) so turns finish quickly.
- Have one PNG screenshot, one JPEG, one animated GIF, and one unsupported file
  (for example `notes.txt`) available on disk.
- Confirm `~/.config/brokk/config.toml` starts with:

  ```toml
  [terminal]
  manage_colors = true
  graphics = "auto"
  notifications = true
  mouse_capture = true

  [provider]
  vision = true
  ```

- Save a copy of the config before the run so settings persistence can be
  checked. Delete session state only after collecting evidence.

## Layout and baseline

- [ ] Launch Brokk at 120x40 and at 80x24. The top rail is a one-row bar of
      tab pills (name plus lifecycle status; the role is in the hover tooltip).
      Each tab pill is filled, rimmed, and softly glowing; a one-row gap
      separates the bar from the cards below. The active pill's glow may fade
      into that gap but stops at the main window's top edge, so the transcript's
      padding never picks up a cyan wash. The main window is bordered, the trust rail is
      on the right at wide widths and hidden below 72 columns, and the composer
      sits at the bottom with its footer hint. At 80x24 and larger the whole
      shell is inset by one cell on every side; at 60x20 or 120x20 it is flush.
- [ ] The desk is visibly darker than the panels, and the panels are visibly
      darker than the rail/composer. The desk surrounds the cards at 120x40 and
      180x50.
- [ ] The shell matches the visual contract: top rail, main window,
      trust rail, composer, layered chrome when graphics are supported.
- [ ] Every card shows a one-pixel steel highlight along its top edge,
      including each trust-rail micro-card; the composer keeps its accent rim.
- [ ] The active tab is an opaque, accent-tinted pill with a soft cyan glow
      contained by the rail, and switching tabs moves the pill without
      retransmitting the other cards. An inactive hovered tab lifts to the next
      neutral surface step (the same step text mode uses). A workspace/branch
      chip appears on the right when the tabs still fit; text-only terminals do
      not render it.
- [ ] The landing page shows a cyan→violet wordmark ramp over the plain main
      card; sending the first message leaves the card unchanged.
- [ ] The composer's top rim is bright accent while focused, stronger while a
      turn runs, and neutral steel while an overlay owns input. Its outer glow
      fades evenly into the shadow.
- [ ] The main window and trust rail share a bottom edge, with a one-row
      gutter above the composer and a two-column gutter between the cards. The
      main shadow fills the gutter on the landing page and after the first
      prompt when the composer turns busy; the composer shadow fades up into the
      gutter but stops at the main card's bottom edge, and the accent glow stays
      inside the composer instead of painting over the transcript.
- [ ] At 120x40, all four sides of the main, trust, rail, and composer cards
      show a shadow fade inside the desk margin; no shadow is clipped flat at
      the terminal edge.
- [ ] The active-tab glow is a quiet half-strength accent rather than a bright
      bloom.
- [ ] Gauge fills brighten toward their leading edge and every card keeps its
      rounded corners and vertical fill gradient at 120x40 and 80x24.
- [ ] The face portrait appears in the trust rail at wide heights and shrinks or
      gives way before core telemetry at short heights.
- [ ] Resize while idle and while streaming. No stale image, stretched card,
      duplicated tab, or clipped composer remains after the debounce settles.
      The shell cards return without new PNG transmissions when the plan's
      geometry survives the clear, and inline images re-slice to the new
      transcript rectangle. Every pixel surface is back on the screen when the
      resize settles: including the rail's micro-cards and the face, whose
      rectangles the resize may leave unchanged, so no re-placement is emitted
      for them and only the post-clear revalidation can restore them.
- [ ] Trigger a full-screen clear without changing the layout (for example a
      terminal-specific clear keybinding). The shell chrome and inline images
      reappear without flicker once the frame finishes; a second clear does not
      accumulate duplicate placements.
- [ ] The terminal title and progress indicator change only on turn state
      changes, not on every streamed token. Title returns to `brokk · main` when
      idle and progress clears on completion/interruption.

## Streaming and transcript

- [ ] Send a prompt with fenced code, a diff, a table, inline links, and a bare
      URL. Text streams token-by-token without tearing or flicker.
- [ ] Code cards show language, optional filename, line count, and `[copy]`.
      Copy yields exactly the source with no fence, header, gutters, or escapes.
- [ ] Diff cards color additions/removals and copy the original patch
      byte-for-byte. Tables wrap by width and keep alignment and row separation.
- [ ] Links are clickable with the expected pointer shape; unsafe schemes and
      malformed targets are not clickable. Hover never starts a selection.
- [ ] Scroll the transcript with the mouse wheel over the card, over the rail, and
      with the palette open. Every notch moves a few rows and the view stays pinned
      to the tail at the bottom; a notch never selects text or activates a control
      under the pointer.
- [ ] Drag-select across prose, code, a link, and a tool card. The copied text is
      exactly the visible plain rows via OSC 52, with no hidden URLs or escapes.
      Drag-select wins over link/card hitboxes.
- [ ] `Shift`+drag uses the terminal's native selection while Brokk owns the
      mouse. Palette "Copy conversation" on the welcome page reports nothing to
      copy, and after a turn copies logical text with soft wraps joined and
      outer blank padding trimmed. Palette "Copy all rows" copies the raw
      rendered rows with hard newlines.

## Tool cards, retry, and errors

- [ ] Run a command with short output and one with more than 12 logical lines.
      The running timer updates in place; the long card collapses with an exact
      `… N lines hidden · expand` control on its bottom border and
      expands/collapses without losing state across scroll, streaming, resize,
      or tab switch.
- [ ] Copy a tool command exactly; retry a failed call. Retry starts a normal
      visible turn with the command and compact failure summary, respects a busy
      queue, and does not execute bash directly.
- [ ] Induce a provider/harness error. It renders as a distinct error block, the
      session stays alive, progress switches to error, and the next turn works.
- [ ] Send Esc during a streaming turn and during a bash call. Partial text is
      kept, the child process group is killed, progress clears, and the session
      remains usable.

## Command palette, mission control, and toasts

- [ ] `Ctrl+K` opens the palette from ordinary input. Typing filters only the
      palette, never the composer/picker/transcript. Esc closes it. Run tab,
      copy, scroll, settings, mission-control, and quit actions and confirm they
      match their direct shortcuts.
- [ ] `F3` opens mission control with one card per tab. Up/Down, Enter, click,
      Esc, and a second `F3` behave as documented. With one tab the overlay still
      works. The palette's mission-control entry opens the same overlay.
- [ ] `Ctrl+W` and the palette's "Close tab" close the active subagent tab but
      never main. Closing a finished tab removes it at once; closing a running
      one cancels its turn and removes the tab when it settles. The nearest
      surviving tab (preferring the left neighbour) becomes active.
- [ ] In mission control, `x`/`Delete` closes the selected subagent and the
      card's `×` affordance does the same without focusing it. `X` closes every
      finished subagent tab and leaves running and main tabs alone. Main has no
      close affordance.
- [ ] Spawn two or three subagents. Completion/failure raises at most three
      toasts, oldest first; hovering pauses dismissal, leaving resumes it, and a
      click focuses the target tab and dismisses that toast. Toasts never cover
      the composer.
- [ ] With `terminal.notifications = false`, no desktop notification appears.
      With it true, notifications appear only when the terminal was explicitly
      unfocused and never more than once per three seconds.

## Images

- [ ] Paste a screenshot with the Kitty clipboard. A chip appears with MIME,
      size, and remove hint; `Ctrl+X` removes the most recent image. Send it and
      confirm the provider receives it and the transcript records metadata/path.
- [ ] Drag a local PNG or a `file://` URL onto the terminal. It attaches through
      validation; ordinary text paste still inserts text and a rejected drop
      never leaks the raw path.
- [ ] Attach four images, then a fifth. The fifth is rejected with the documented
      count/byte/dimension hint. Try an unsupported file, an oversized image, and
      an animated GIF; confirm actionable statuses and the first-frame note.
- [ ] Send an assistant message containing `![alt](local.png)`. It renders inline
      after the message. Remote, missing, and unsafe targets keep alt text and
      are never fetched.
- [ ] With graphics on, scroll a tall image partially off-screen and back. It is
      cropped while visible, culled off-screen, and re-placed without
      retransmission. Open zoom; the image appears above text, inline placements
      disappear, Esc/click closes and restores them.
- [ ] With graphics off (or in tmux/zellij), the same image shows a readable
      placeholder with `click to zoom · open · copy`, sized stably while text
      streams. Zoom shows the text placeholder; no pixel escape leaks.

## Settings and degradation passes

Repeat the whole flow, or the listed subset, under each condition:

- [ ] **Graphics off**: set `graphics = "off"` from Settings and save. Pixel
      chrome, face, inline images, and zoom turn off immediately without a
      restart; text layout and all interactions remain. Re-enable it and confirm
      chrome returns after the debounce. Restart and confirm the persisted value.
- [ ] **Multiplexer**: run inside tmux and inside zellij. Confirm the same
      text-only path, correct resize handling, palette ownership of tmux/zellij
      panes where allowed, and no graphics query or placement escapes.
- [ ] **Color management off**: set `manage_colors = false` and save. Existing
      brand colors are restored immediately, no new palette/cursor/selection/
      default-color sequences are written, and the terminal keeps its own colors.
      Re-enable and confirm brand colors return. Restart and confirm persistence.
- [ ] **Notifications off**: set `notifications = false`. Finish an unfocused
      turn and confirm no notification while the in-app status/toast is intact.
      Restart and confirm it persists.
- [ ] **Mouse capture off**: set `mouse_capture = false` and restart. Drag
      selection and wheel scrolling use the terminal's native behavior; Brokk
      does not emit mouse-capture setup/disable escapes and in-app clicks/drag
      copy/wheel do not fire. Keyboard and palette copy still work. Restore
      `true` afterward.
- [ ] **Vision off**: set `vision = false`. Attach an image and send. The turn is
      rejected with a clear composer status and the chip stays attached; no image
      is silently dropped. Restart and confirm it persists.
- [ ] **Unknown/text-only terminal**: run in a basic terminal or with a probe
      that does not answer. There are no pixel escapes, placeholders are
      readable, and the session stays fully usable.

## Overlays, tabs, and focus precedence

- [ ] Open settings, the command palette, the skill picker, `@` autocomplete,
      mission control, and zoom in turn. Each owns input while open, hides or
      dims shell chrome as designed, and restores the previous shell/chrome
      state on close.
- [ ] Switch tabs while images, a zoom overlay, a tool card, and a queue chip are
      present. Placements and state are cleaned for the outgoing tab and rebuilt
      for the incoming one; no stale rows, images, chips, or hitboxes remain.
- [ ] Type while a turn is busy. The message queues with a chip; sending on a
      different tab keeps queues isolated. The chip, image chip row, status
      line, and toasts never overlap the composer input or each other.
- [ ] Click a tab, trust-rail copy affordance, link, tool expand/collapse, retry,
      mission card, toast, and zoom block. Clicks resolve at the correct
      precedence, and a stale hitbox after resize is harmless.
- [ ] With several subagent tabs, slash commands stay main-tab only; follow-up
      text on subagent tabs still sends normally.

## Exit and cleanup

- [ ] `Ctrl+C` from idle and from a running turn. The alternate screen, mouse
      capture, bracketed paste, keyboard enhancements, colors, selection,
      cursor, focus reporting, progress, and graphics are restored.
- [ ] Force a panic in a development build (or use an injected panic path) while
      graphics/colors are active. The panic hook performs the same cleanup and
      the shell prompt is usable, with no stale images or palette residue.
- [ ] Exit and relaunch. Settings persist; no stale graphics or palette values
      survive the previous process.

## Evidence for design review

- [ ] Capture Kitty and Ghostty screenshots for: idle shell, streaming answer
      with code/diff/table, tool cards collapsed/expanded, command palette,
      mission control with toasts, image chip/composer, inline images, and zoom.
- [ ] Capture one screenshot each for graphics off, tmux/zellij, and
      manage-colors off.
- [ ] Write a short note comparing the captured frames to the visual contract:
      what matches, intentional deviations, and any follow-up polish items.
