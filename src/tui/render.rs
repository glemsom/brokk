//! Drawing for one TUI frame: the top rail, main window, overlays, and
//! composer chrome. Split out of [`super`] so the event loop and input wiring
//! stay free of widget code. Functions here draw; they do not route input or
//! transition shell state.

use super::{skill_picker_area, *};

pub(super) fn workspace_chip(app: &App, branch: &str) -> Option<String> {
    let workspace = app.deps.workspace.file_name()?.to_string_lossy();
    if workspace.is_empty() {
        return None;
    }
    let branch = branch.trim();
    Some(if branch.is_empty() {
        format!("⌂ {workspace}")
    } else {
        format!("⌂ {workspace} · {branch}")
    })
}

pub(super) fn render_top_rail(
    frame: &mut Frame<'_>,
    out: &mut FrameOutput,
    app: &mut App,
    pixel_mode: effects::PixelMode,
    rail_info: &TrustInfo,
) {
    let area = out.layout.top_rail;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let pixel_chrome = pixel_mode.is_active();
    let rail = Block::default().style(theme::elevated());
    frame.render_widget(rail, area);

    let inner_left = area.x.saturating_add(1);
    let inner_right = area.right().saturating_sub(1);

    // Pixel chrome supplies the pill surface, so text-only mode keeps its own
    // one-row tinted pill. Both modes show the tab name plus its status marker;
    // the role lives in the hover tooltip instead of a second rail row.
    struct TabPill {
        id: TabId,
        label: Line<'static>,
        width: u16,
    }
    let pills: Vec<TabPill> = app
        .tabs
        .iter()
        .enumerate()
        .map(|(index, tab)| {
            let active = index == app.active_tab();
            let hovered = app.hover_tab_index == Some(index);
            let snapshot = tab.transcript_snapshot();
            let name = if active {
                format!("▸ {}", snapshot.name)
            } else {
                snapshot.name.to_string()
            };
            let label_style = if active && pixel_chrome {
                theme::accent_bold()
            } else if active {
                theme::tab_active()
            } else if hovered {
                theme::body()
            } else {
                theme::faint()
            };
            let status = tab.transcript_snapshot().status;
            let mut spans = vec![Span::styled(name, label_style)];
            if let Some(glyph) = status.marker() {
                let style = if status != TabStatus::Idle {
                    status.style()
                } else {
                    label_style
                };
                spans.push(Span::styled(format!(" {glyph}"), style));
            }
            let label = Line::from(spans);
            TabPill {
                id: tab.id,
                width: (label.width() + 2) as u16,
                label,
            }
        })
        .collect();

    // Decide the chip before laying out the tabs: the chip is only drawn when
    // every tab still fits beside it. Otherwise it is omitted rather than
    // truncating the tab list. The chip is part of the pixel-chrome rail
    // model; text-only terminals keep their unchanged flush layout.
    let mut tabs_right = inner_right;
    let mut chip = None;
    if pixel_chrome {
        if let Some(text) = workspace_chip(app, &rail_info.git_branch) {
            let chip_width = text.width() as u16;
            let tabs_width = pills
                .iter()
                .map(|pill| u32::from(pill.width) + 1)
                .sum::<u32>()
                .saturating_sub(1);
            if chip_width > 0
                && u32::from(inner_left) + tabs_width + 2 + u32::from(chip_width)
                    <= u32::from(inner_right)
            {
                tabs_right = inner_right.saturating_sub(chip_width.saturating_add(2));
                chip = Some((text, chip_width));
            }
        }
    }

    let mut x = inner_left;
    let mut hitboxes = Vec::new();
    for (index, pill) in pills.iter().enumerate() {
        let remaining = tabs_right.saturating_sub(x);
        if remaining < 3 {
            break;
        }
        // A tab that runs past the rail is clipped to the edge, and its
        // hitbox uses the same clipped width.
        let width = pill.width.min(remaining);
        let active = index == app.active_tab();
        let hovered = app.hover_tab_index == Some(index);
        let hitbox = Rect::new(x, area.y, width, area.height);
        // Text mode supplies its own pill surface; pixel chrome draws the
        // rounded fill behind the cells and the text stays foreground-only.
        if !pixel_chrome && (active || hovered) {
            let style = if active {
                theme::tab_active()
            } else {
                theme::tab_hover()
            };
            frame.render_widget(Block::default().style(style), hitbox);
        }

        let text_width = width.saturating_sub(2);
        if text_width > 0 {
            frame.render_widget(
                Paragraph::new(pill.label.clone()),
                Rect::new(x.saturating_add(1), area.y, text_width, 1),
            );
        }
        hitboxes.push((hitbox, pill.id));
        x = x.saturating_add(width + 1);
    }

    if let Some((text, chip_width)) = chip {
        let row = area.y.saturating_add(area.height.saturating_sub(1));
        let x = inner_right.saturating_sub(chip_width);
        frame.render_widget(
            Paragraph::new(Span::styled(text, theme::faint())),
            Rect::new(x, row, chip_width, 1),
        );
    }

    out.tab_hitboxes = hitboxes;
}

pub(super) fn render_tab_tooltip(frame: &mut Frame<'_>, app: &App) {
    if app.input.settings.is_some()
        || app.input.palette.open
        || app.input.picker.open
        || app.input.autocomplete.is_open()
    {
        return;
    }
    let Some(index) = app.hover_tab_index else {
        return;
    };
    let Some(tab) = app.tabs.get(index) else {
        return;
    };
    let Some(anchor) = app.hover_tab_rect else {
        return;
    };
    let snapshot = tab.transcript_snapshot();
    let text = format!(
        "{} · {} · {}",
        snapshot.name,
        snapshot.role,
        snapshot.status.label()
    );
    let frame_area = frame.area();
    if frame_area.width < 8 || frame_area.height < 5 {
        return;
    }
    let width = (text.width() as u16 + 4).min(frame_area.width);
    if width == 0 {
        return;
    }
    let x = anchor.x.min(frame_area.right().saturating_sub(width));
    // The anchor is the full pill hitbox, so the tooltip starts below it
    // instead of covering the tab name.
    let below = anchor.y.saturating_add(anchor.height);
    let y = if below.saturating_add(3) <= frame_area.bottom() {
        below
    } else {
        anchor.y.saturating_sub(3)
    };
    let area = Rect::new(x, y, width, 3);
    frame.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::accent_dim())
        .style(theme::elevated());
    frame.render_widget(
        Paragraph::new(Span::styled(text, theme::text())).block(block),
        area,
    );
}

pub(super) fn render_main(
    frame: &mut Frame<'_>,
    out: &mut FrameOutput,
    app: &mut App,
    pixel_mode: effects::PixelMode,
    rail_info: &TrustInfo,
) {
    let area = out.layout.main;
    if area.width < 4 || area.height < 3 {
        return;
    }
    let pixel_chrome = pixel_mode.is_active();
    let inner = Block::bordered().inner(area);
    if pixel_chrome {
        // The pixel card owns the outline; keep the border cells blank so the
        // Kitty hairline and shadow are not drawn over by box glyphs.
        frame.render_widget(Block::default().style(theme::panel()), area);
        if area.height >= 20 {
            frame.render_widget(
                Paragraph::new(Span::styled(SCROLL_HINT, theme::muted())),
                Rect::new(
                    area.x.saturating_add(1),
                    area.y.saturating_add(area.height.saturating_sub(1)),
                    area.width.saturating_sub(2),
                    1,
                ),
            );
        }
    } else {
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border())
            .style(theme::panel());
        if area.height >= 20 {
            block = block.title_bottom(Line::from(Span::styled(SCROLL_HINT, theme::muted())));
        }
        frame.render_widget(block, area);
    }
    out.layout.main_inner = inner;

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let width = inner.width as usize;
    let now = Instant::now();
    let cell = app.cell_size();
    let tab_index = app.active_tab().min(app.tabs.len() - 1);
    let tab_busy = app.tabs[tab_index].is_busy();
    let snapshot = app.tabs[tab_index].transcript_snapshot();
    let elapsed_secs = snapshot
        .blocks
        .iter()
        .filter_map(|block| block.card())
        .filter(|card| card.is_running() && card.fixed_elapsed.is_none())
        .map(|card| now.saturating_duration_since(card.started).as_secs())
        .max()
        .unwrap_or(0);
    let key = TranscriptCacheKey {
        tab: tab_index,
        width,
        revision: snapshot.revision,
        blocks: snapshot.blocks.len(),
        streaming: snapshot.streaming.map_or(0, str::len),
        elapsed_secs,
        cell_width: cell.width,
        cell_height: cell.height,
        busy: tab_busy,
    };
    let welcome = snapshot.is_welcome();
    let artifact: &TranscriptArtifact = if welcome {
        // The empty state is a designed landing page, not a bare paragraph.
        // Mirror workspace_chip's derivation: snapshots must not embed the
        // machine-specific absolute path, so render the final path component.
        let workspace = app
            .deps
            .workspace
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| app.deps.workspace.display().to_string());
        let posture = rail_info.posture.clone();
        app.transcript_cache.artifact(key, now, || {
            transcript::welcome_rows(width, inner.height as usize, &workspace, &posture)
        })
    } else {
        app.transcript_cache.artifact(key, now, || {
            transcript::build_transcript_rows_from_snapshot_with_cell(
                &snapshot, tab_busy, width, now, cell,
            )
        })
    };
    let rows: &[TranscriptRow] = &artifact.rows;

    let max_scroll = rows.len().saturating_sub(inner.height as usize);
    out.max_scroll = max_scroll;
    if app.follow_tail {
        app.scroll = max_scroll;
    } else {
        if app.scroll > max_scroll {
            app.scroll = max_scroll;
        }
        if app.scroll >= max_scroll {
            app.follow_tail = true;
        }
    }

    let focus_targets = transcript_focus_targets(&app.frame.transcript_hitboxes);
    let focused = app
        .transcript_focus
        .and_then(|index| focus_targets.get(index).cloned());
    let hover_range = transcript_hover_range_for(
        app.hover_hitbox.as_ref(),
        focused.as_ref(),
        inner,
        app.scroll,
    );
    let mut lines: Vec<Line<'static>> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let hover = hover_range
                .and_then(|(hover_row, start, end)| (index == hover_row).then_some((start, end)));
            transcript::styled_transcript_row_with_hover(
                row,
                index,
                &app.selection,
                hover,
                pixel_chrome,
            )
        })
        .collect();
    if pixel_chrome {
        // The pixel image covers the reserved block; blank the text placeholder
        // so it never bleeds through transparent parts of the image.
        for image in &artifact.images {
            let start = image.top_row.min(lines.len());
            let end = image
                .top_row
                .saturating_add(image.reserved_rows as usize)
                .min(lines.len());
            for line in &mut lines[start..end] {
                *line = Line::from("");
            }
        }
    }
    out.rendered_rows = artifact.plain_rows();
    out.rendered_row_joins = artifact.row_joins();
    out.inline_images = artifact.images.clone();
    out.transcript_hitboxes = artifact.screen_hitboxes(inner, app.scroll);

    frame.render_widget(
        Paragraph::new(lines)
            .style(theme::panel())
            .scroll((app.scroll.min(u16::MAX as usize) as u16, 0)),
        inner,
    );
}

/// Draws the centered zoom overlay and records the inner rect for pixel
/// placement. The overlay owns only this frame; scroll, selection, and tab
/// state are untouched.
pub(super) fn render_zoom(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut App,
    out: &mut FrameOutput,
    pixel_mode: effects::PixelMode,
) {
    let Some(zoom) = app.input.zoom.as_ref() else {
        return;
    };
    if area.width < 8 || area.height < 5 {
        return;
    }
    let cell = app.cell_size();
    let outer = inline_images::zoom_rect(&zoom.attachment, area, cell);
    if outer.width < 4 || outer.height < 3 {
        return;
    }
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::accent_dim())
        .style(Style::default().bg(theme::PANEL))
        .title(Span::styled(" image ", theme::accent_bold()))
        .title_bottom(Line::from(Span::styled(
            " Esc or click to close ",
            theme::muted(),
        )));
    let inner = block.inner(outer);
    frame.render_widget(Clear, outer);
    frame.render_widget(block, outer);
    if inner.width > 0 && inner.height > 0 {
        if pixel_mode.is_active() {
            out.zoom_rect = Some(inner);
        } else {
            let lines = vec![
                Line::from(Span::styled(
                    inline_images::display_name(&zoom.attachment),
                    theme::text(),
                )),
                Line::from(Span::styled(
                    inline_images::metadata_label(&zoom.attachment),
                    theme::muted(),
                )),
            ];
            frame.render_widget(
                Paragraph::new(lines)
                    .alignment(Alignment::Center)
                    .style(Style::default().bg(theme::PANEL)),
                inner,
            );
            out.zoom_rect = None;
        }
    }
}

pub(super) fn status_style(text: &str) -> Style {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("error") || lower.contains("failed") || lower.contains("could not") {
        theme::error().add_modifier(Modifier::BOLD)
    } else if lower.contains("thinking")
        || lower.contains("working")
        || lower.contains("interrupt")
        || lower.contains("running")
    {
        theme::accent_bold()
    } else {
        theme::healthy().add_modifier(Modifier::BOLD)
    }
}

/// The user-visible body for a text message plus attachment chips.
///
/// The transcript never embeds image bytes; the visible block names each
/// attachment and its stored origin.
pub(super) fn render_composer(
    frame: &mut Frame<'_>,
    areas: &LayoutAreas,
    app: &mut App,
    pixel_mode: effects::PixelMode,
) {
    let area = areas.composer_input;
    if area.width < 8 || area.height < 2 {
        return;
    }
    let attachment_rows = if app.attachments.is_empty() { 0 } else { 1 };
    if attachment_rows > 0 {
        render_attachment_chip(
            frame,
            Rect::new(
                areas.queue_chip.x,
                areas.queue_chip.y,
                areas.queue_chip.width,
                attachment_rows,
            ),
            app,
        );
    }
    render_queue_chip(
        frame,
        Rect::new(
            areas.queue_chip.x,
            areas.queue_chip.y.saturating_add(attachment_rows),
            areas.queue_chip.width,
            areas.queue_chip.height.saturating_sub(attachment_rows),
        ),
        app,
    );

    let pixel_chrome = pixel_mode.is_active();
    let inner = Block::bordered().inner(area);
    if pixel_chrome {
        // The pixel card is the composer's only border; the cell border would
        // otherwise sit on top of its accent rim and shadow.
        frame.render_widget(Block::default().style(theme::panel()), area);
    } else {
        // Text mode mirrors the pixel rim: an idle composer keeps the neutral
        // steel border, focus moves it to the accent, and a running turn makes
        // it brighter still.
        let focused = app.input.composer_focused();
        let border_style = if focused && app.active().is_busy() {
            theme::accent_bold()
        } else if focused {
            theme::accent_dim()
        } else {
            theme::border()
        };
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .style(theme::panel());
        frame.render_widget(block, area);
    }

    if inner.width > 0 && inner.height > 0 {
        frame.render_widget(app.composer.textarea(), inner);
    }

    let footer = areas.footer;
    if footer.width == 0 || footer.height == 0 {
        return;
    }
    let busy = app.active().is_busy();
    if let Some(status) = &app.status {
        let line = Line::from(vec![
            Span::styled(" ● ", status_style(&status.text)),
            Span::styled(status.text.clone(), status_style(&status.text)),
        ]);
        frame.render_widget(Paragraph::new(line).alignment(Alignment::Right), footer);
        return;
    }

    let mut left = if busy {
        const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        Line::from(vec![
            Span::styled(
                format!(" {} ", FRAMES[app.spinner % FRAMES.len()]),
                theme::accent_bold(),
            ),
            Span::styled("working", theme::accent()),
            Span::styled("  ·  Esc interrupts", theme::muted()),
        ])
    } else if footer.width >= 140 {
        Line::from(vec![
            Span::styled("Enter", theme::accent()),
            Span::styled(" send   ", theme::muted()),
            Span::styled("Shift+Enter", theme::accent()),
            Span::styled(" newline   ", theme::muted()),
            Span::styled("@", theme::accent()),
            Span::styled(" files   ", theme::muted()),
            Span::styled("/", theme::accent()),
            Span::styled(" skills   ", theme::muted()),
            Span::styled("·", theme::border()),
            Span::styled("  busy → queued", theme::muted()),
        ])
    } else if footer.width >= 96 {
        Line::from(vec![
            Span::styled("Enter", theme::accent()),
            Span::styled(" send   ", theme::muted()),
            Span::styled("Shift+Enter", theme::accent()),
            Span::styled(" newline   ", theme::muted()),
            Span::styled("@", theme::accent()),
            Span::styled(" files   ", theme::muted()),
            Span::styled("/", theme::accent()),
            Span::styled(" skills", theme::muted()),
        ])
    } else {
        Line::from(vec![
            Span::styled("Enter", theme::accent()),
            Span::styled(" send  ", theme::muted()),
            Span::styled("⇧Enter", theme::accent()),
            Span::styled(" newline  ", theme::muted()),
            Span::styled("@", theme::accent()),
            Span::styled(" files", theme::muted()),
        ])
    };

    if !app.active().is_main() {
        left.spans.push(Span::styled(
            if footer.width >= 90 {
                "  ·  Ctrl+W close tab"
            } else {
                "  ·  ^W close"
            },
            theme::muted(),
        ));
    }

    let right = if footer.width >= 140 {
        "Esc interrupt · Ctrl+C quit · Ctrl+K commands · Ctrl+S settings · F6 copy "
    } else if footer.width >= 90 {
        "Esc · ^C · ^K commands · Ctrl+S · F6 "
    } else {
        "Esc · ^C · ^K "
    };
    let right_width = right.width() as u16;
    if footer.width > right_width + 8 {
        let left_area = Rect::new(
            footer.x.saturating_add(1),
            footer.y,
            footer.width.saturating_sub(right_width + 3),
            1,
        );
        frame.render_widget(Paragraph::new(left), left_area);
        frame.render_widget(
            Paragraph::new(Span::styled(right, theme::muted())).alignment(Alignment::Right),
            Rect::new(footer.x, footer.y, footer.width.saturating_sub(1), 1),
        );
    } else {
        frame.render_widget(
            Paragraph::new(left),
            Rect::new(
                footer.x.saturating_add(1),
                footer.y,
                footer.width.saturating_sub(1),
                1,
            ),
        );
    }
}

/// Draws one chip per attached image above the composer.
pub(super) fn render_attachment_chip(frame: &mut Frame<'_>, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 || app.attachments.is_empty() {
        return;
    }
    let mut spans = vec![Span::styled("  📎 ", theme::accent_bold())];
    for (index, attachment) in app.attachments.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ", theme::muted()));
        }
        let label = if attachment.animated {
            format!(" {} · first frame × ", attachment.chip_label())
        } else {
            format!(" {} × ", attachment.chip_label())
        };
        spans.push(Span::styled(label, theme::accent()));
    }
    spans.push(Span::styled(
        format!(
            "  ({}/{}) · Ctrl+X remove",
            app.attachments.len(),
            attachment::MAX_ATTACHMENTS
        ),
        theme::muted(),
    ));
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Draws the per-tab pending-message chip on the row above the composer.
pub(super) fn render_queue_chip(frame: &mut Frame<'_>, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let snapshot = app.active().transcript_snapshot();
    let Some(preview) = snapshot.queued_front() else {
        return;
    };
    let count = snapshot.queued_count();
    let images = preview.attachments.len();
    let suffix = if images > 0 {
        format!("  ·  {images} image(s)")
    } else {
        String::new()
    };
    let text = format!("  ⏳ {count} queued  ·  {}{suffix} ", preview.preview());
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("▌", theme::accent()),
            Span::styled(text, theme::muted().add_modifier(Modifier::BOLD)),
        ]))
        .style(theme::elevated()),
        area,
    );
}

pub(super) fn render_skill_picker(
    frame: &mut Frame<'_>,
    areas: &LayoutAreas,
    app: &App,
    highlight: Style,
) {
    let Some(area) = skill_picker_area(areas, &app.input.picker) else {
        return;
    };
    frame.render_widget(Clear, area);

    let picker = &app.input.picker;
    let mut items: Vec<ListItem> = picker
        .builtins
        .iter()
        .map(|row| {
            ListItem::new(Line::from(vec![
                Span::styled(format!("{:<20}", row.name), theme::accent_bold()),
                Span::styled(row.description, theme::muted()),
                Span::styled("  built-in", theme::warn()),
            ]))
        })
        .collect();
    if picker.matches.is_empty() && picker.builtins.is_empty() {
        items.push(ListItem::new(Line::from(Span::styled(
            "  no matching skills — Esc closes ",
            theme::muted(),
        ))));
    }
    items.extend(picker.matches.iter().map(|skill| {
        let mut spans = vec![
            Span::styled(format!("{:<20}", skill.name), theme::accent_bold()),
            Span::styled(skill.description.clone(), theme::muted()),
        ];
        if picker.is_shadowed(&skill.name) {
            spans.push(Span::styled("  override (W over U)", theme::warn()));
        }
        ListItem::new(Line::from(spans))
    }));
    let matches = picker.row_count();
    let meta = if app.input.picker.query.is_empty() {
        format!(
            "{matches} {} ",
            if matches == 1 { "match" } else { "matches" }
        )
    } else {
        format!(
            "{} · {matches} {} ",
            app.input.picker.query,
            if matches == 1 { "match" } else { "matches" }
        )
    };
    let list = List::new(items)
        .block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(theme::border())
                .style(theme::elevated())
                .title(Line::from(vec![
                    Span::styled(" / skills ", theme::accent_bold()),
                    Span::styled(meta, theme::muted()),
                ]))
                .title_bottom(Line::from(Span::styled(
                    " ↑↓ move · Tab/Enter select · Esc close ",
                    theme::muted(),
                ))),
        )
        .style(theme::elevated())
        .highlight_style(highlight)
        .highlight_symbol("▸ ");
    let mut state = ListState::default();
    if picker.row_count() > 0 {
        state.select(Some(picker.selected.min(picker.row_count() - 1)));
    }
    frame.render_stateful_widget(list, area, &mut state);
}
