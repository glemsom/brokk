//! Layout for one frame: the rectangles each surface occupies, plus the
//! anchors overlays hang off the composer. Split out of [`super`] so the
//! event loop stays free of geometry. Nothing here draws.

use super::*;

/// The layout computed for one frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayoutAreas {
    pub viewport: Rect,
    pub top_rail: Rect,
    pub main: Rect,
    pub main_inner: Rect,
    pub trust: Rect,
    pub composer_input: Rect,
    /// Composer body rows the layout was built for. `render` re-measures the
    /// composer at this layout's width and re-runs when the two disagree.
    pub composer_rows: u16,
    /// One-row pending-message chip above the composer (zero height when the
    /// queue is empty).
    pub queue_chip: Rect,
    /// Footer hint line below the composer.
    pub footer: Rect,
}

/// Which chrome language the shell is composing for.
///
/// The desk margin and the rail gap below the tab bar are both parts of the
/// pixel-chrome shell, so they travel together as one value instead of two
/// adjacent bools that could be transposed. Text-only layouts use
/// [`ShellMode::Flush`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellMode {
    /// Text-only composition: flush to the terminal edge, no rail gap.
    Flush,
    /// Pixel chrome: a desk margin at comfortable sizes and a quiet gap
    /// between the tab bar and the body cards.
    Chrome,
}

pub fn layout(area: Rect, composer_rows: u16) -> LayoutAreas {
    layout_with_chip(area, composer_rows, 0)
}

/// Computes the layout with an optional one-row pending chip above the
/// composer.
///
/// This is the text-only (flush) composition. Pixel chrome uses
/// [`layout_with_desk`] so a one-cell desk margin can surround the cards.
pub fn layout_with_chip(area: Rect, composer_rows: u16, chip_rows: u16) -> LayoutAreas {
    layout_with_desk(area, composer_rows, chip_rows, false)
}

pub const DESK_MARGIN_MIN_WIDTH: u16 = 80;
pub const DESK_MARGIN_MIN_HEIGHT: u16 = 24;

/// Computes the layout, optionally inset by one cell on the left and right.
///
/// `desk` asks for the pixel-chrome composition ([`ShellMode::Chrome`]);
/// `false` keeps the text-only flush composition. Pixel chrome also leaves a
/// one-row gap below the tab bar so the floating cards do not crowd it. The
/// desk margin is horizontal only: the rail hugs the top edge and the footer
/// hugs the bottom edge, so no rows are spent on empty space.
pub fn layout_with_desk(area: Rect, composer_rows: u16, chip_rows: u16, desk: bool) -> LayoutAreas {
    let mode = if desk {
        ShellMode::Chrome
    } else {
        ShellMode::Flush
    };
    layout_with_chrome(area, composer_rows, chip_rows, mode)
}

/// Computes the layout for one [`ShellMode`].
///
/// In [`ShellMode::Chrome`] the shell is inset by one cell on the left and
/// right when the viewport is at least [`DESK_MARGIN_MIN_WIDTH`] by
/// [`DESK_MARGIN_MIN_HEIGHT`], and a one-row gap separates the tab bar from the
/// body cards. The rails stay flush with the top and bottom edges.
/// [`ShellMode::Flush`] keeps the text-only flush composition with the body
/// directly below the bar.
pub fn layout_with_chrome(
    area: Rect,
    composer_rows: u16,
    chip_rows: u16,
    mode: ShellMode,
) -> LayoutAreas {
    if area.width == 0 || area.height == 0 {
        return LayoutAreas::default();
    }
    let viewport = area;
    let chrome = mode == ShellMode::Chrome;
    let desk =
        chrome && area.width >= DESK_MARGIN_MIN_WIDTH && area.height >= DESK_MARGIN_MIN_HEIGHT;
    let area = if desk {
        Rect::new(
            area.x.saturating_add(1),
            area.y,
            area.width.saturating_sub(2),
            area.height,
        )
    } else {
        area
    };
    if area.width == 0 || area.height == 0 {
        return LayoutAreas {
            viewport,
            ..LayoutAreas::default()
        };
    }

    let composer_rows = composer_rows.clamp(2, 8);
    let chip_rows = chip_rows.min(1);
    let composer_height = composer_rows + 3 + chip_rows;
    // One row of tab pills; pixel chrome hangs a quiet gap below it so the
    // floating cards do not crowd the bar.
    let top_height = 1.min(area.height);
    let composer_height = composer_height.min(area.height.saturating_sub(top_height));
    let available_body = area.height.saturating_sub(top_height + composer_height);
    let rail_gap = if chrome {
        1.min(available_body.saturating_sub(2))
    } else {
        0
    };
    let available_body = available_body.saturating_sub(rail_gap);
    // Leave a quiet gutter between the floating cards and the composer so
    // their shadows have room to read. Tiny terminals keep at least one body
    // row instead of spending it on the gutter.
    let body_gap = 1.min(available_body.saturating_sub(1));
    let body_height = available_body.saturating_sub(body_gap);

    let top_rail = Rect::new(area.x, area.y, area.width, top_height);
    let body = Rect::new(
        area.x,
        area.y.saturating_add(top_height + rail_gap),
        area.width,
        body_height,
    );
    let composer = Rect::new(
        area.x,
        area.y
            .saturating_add(top_height + rail_gap + body_height + body_gap),
        area.width,
        composer_height,
    );
    let queue_chip = Rect::new(composer.x, composer.y, composer.width, chip_rows);
    let footer_height = composer_height.saturating_sub(chip_rows).min(1);
    let composer_input = Rect::new(
        composer.x,
        composer.y.saturating_add(chip_rows),
        composer.width,
        composer_height
            .saturating_sub(footer_height)
            .saturating_sub(chip_rows),
    );
    let footer = Rect::new(
        composer.x,
        composer.y.saturating_add(chip_rows + composer_input.height),
        composer.width,
        footer_height,
    );

    // The trust rail mirrors the mockup at roughly a quarter of the width and
    // needs room to be useful; below 72 columns the main window takes the full
    // width instead of squeezing into an unreadable strip.
    // The main window and the trust rail share the full body height so their
    // bottom edges line up over the composer. A two-column gutter keeps the
    // cards visually separate and gives their side shadows somewhere to fade.
    let card_height = body.height;
    let (main, trust) = if body.width >= 72 {
        let trust_width = (body.width / 4).clamp(30, 48).min(body.width / 2);
        let gap = 2u16;
        let main_width = body.width.saturating_sub(trust_width + gap);
        (
            Rect::new(body.x, body.y, main_width, card_height),
            Rect::new(
                body.x.saturating_add(main_width + gap),
                body.y,
                trust_width,
                card_height,
            ),
        )
    } else {
        (
            Rect::new(body.x, body.y, body.width, card_height),
            Rect::new(body.x, body.y, 0, 0),
        )
    };

    LayoutAreas {
        viewport,
        top_rail,
        main,
        main_inner: Rect::default(),
        trust,
        composer_input,
        queue_chip,
        footer,
        composer_rows,
    }
}

/// Text columns the composer gets at this layout: the panel between its
/// borders, or 1 when it is too narrow to render, so measurement stays finite.
pub(super) fn inner_width(areas: &LayoutAreas) -> u16 {
    Block::bordered().inner(areas.composer_input).width.max(1)
}

/// Anchor row for the `@` popup, just above the composer border.
pub(super) fn autocomplete_anchor(areas: &LayoutAreas) -> Rect {
    Rect::new(
        areas.main.x.saturating_add(1),
        areas
            .main
            .y
            .saturating_add(areas.main.height.saturating_sub(1)),
        areas.main.width.saturating_sub(2),
        1,
    )
}

pub(super) fn skill_picker_area(areas: &LayoutAreas, picker: &SkillPicker) -> Option<Rect> {
    if !picker.open || areas.main.width < 8 || areas.main.height < 4 {
        return None;
    }
    let visible = picker.matches.len().min(8) as u16;
    let height = (visible + 2).max(3).min(areas.main.height);
    let width = areas.main.width.min(96);
    Some(Rect::new(
        areas.main.x,
        areas.main.y + areas.main.height.saturating_sub(height),
        width,
        height,
    ))
}
