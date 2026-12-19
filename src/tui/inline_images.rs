//! Inline transcript images and the zoom overlay.
//!
//! This module turns validated attachment metadata into two views:
//!
//! - a stable text placeholder that the transcript renderer reserves rows for
//!   (the readable fallback on terminals without graphics), and
//! - an [`InlineImageController`] that places only the visible slice of each
//!   image through the pixel [`GraphicsLayer`], reusing image ids and cached
//!   transmissions while scrolling.
//!
//! The controller is deliberately separate from [`super::graphics::ChromeController`]:
//! chrome is one debounced surface behind text, while inline images move every
//! frame as the transcript scrolls. Both drain through the same effects seam.

use std::collections::{BTreeMap, BTreeSet};

use ratatui::layout::Rect;

use super::effects::{CellSize, PixelMode};
use super::graphics::{
    GraphicKey, GraphicsLayer, ImageIdAllocator, PlacementMode, SourceRect, DEFAULT_BUDGET_BYTES,
    DEFAULT_CELL_SIZE,
};
use crate::attachment::{human_bytes, Attachment};

/// Widest an inline image may be, in terminal cells.
pub const MAX_INLINE_WIDTH_CELLS: u16 = 56;
/// Tallest an inline image may be, in terminal cells.
pub const MAX_INLINE_HEIGHT_CELLS: u16 = 16;
/// A text placeholder always reserves at least this many rows so its metadata
/// fits.
pub const MIN_PLACEHOLDER_ROWS: u16 = 4;
/// Memory bound for source bytes held by the inline controller.
pub const SOURCE_BUDGET_BYTES: usize = 24 * 1024 * 1024;

/// One image block as laid out inside the transcript artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    /// Attachment metadata recorded with the user message.
    pub attachment: Attachment,
    /// First transcript row reserved for this image (zero-based).
    pub top_row: usize,
    /// Display height in cells.
    pub rows: u16,
    /// Total rows reserved in the artifact (image plus metadata padding).
    pub reserved_rows: u16,
    /// Display width in cells.
    pub display_width: u16,
}

impl InlineImage {
    /// The row where the image itself starts if it is centered in a taller
    /// placeholder block.
    pub fn image_top_row(&self) -> usize {
        let padding = self.reserved_rows.saturating_sub(self.rows) / 2;
        self.top_row.saturating_add(padding as usize)
    }
}

/// The zoom overlay's source image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoomImage {
    pub attachment: Attachment,
}

impl ZoomImage {
    pub fn new(attachment: Attachment) -> Self {
        Self { attachment }
    }
}

/// Fits an image into `max_width` x `max_height` cells while preserving its
/// aspect ratio. This is the one aspect-fit algorithm used for inline images
/// and the zoom overlay.
pub fn fit_cells(
    pixel_width: u32,
    pixel_height: u32,
    max_width: u16,
    max_height: u16,
    cell: CellSize,
) -> (u16, u16) {
    if pixel_width == 0 || pixel_height == 0 || max_width == 0 || max_height == 0 {
        return (1, 1);
    }
    let cell_width = f64::from(cell.width.max(1));
    let cell_height = f64::from(cell.height.max(1));
    let aspect = f64::from(pixel_width) / f64::from(pixel_height);
    let mut width = f64::from(max_width);
    let mut height = (width * cell_width / aspect / cell_height).ceil();
    if height > f64::from(max_height) {
        height = f64::from(max_height);
        width = (height * cell_height * aspect / cell_width).floor();
    }
    (
        (width.round() as u16).max(1),
        (height.round() as u16).max(1),
    )
}

/// Width/height cells the transcript has available for an inline image.
pub fn inline_cells(
    attachment: &Attachment,
    transcript_width: usize,
    cell: CellSize,
) -> (u16, u16) {
    let available = transcript_width.saturating_sub(2).max(1);
    let max_width = available.min(MAX_INLINE_WIDTH_CELLS as usize) as u16;
    fit_cells(
        attachment.width,
        attachment.height,
        max_width,
        MAX_INLINE_HEIGHT_CELLS,
        cell,
    )
}

/// The stable graphic key for an attachment at one size class.
pub fn inline_key(attachment: &Attachment, width: u16, height: u16) -> GraphicKey {
    GraphicKey::new(format!("img:{}@{}x{}", attachment.id, width, height))
}

/// The stable graphic key for the zoom view of an attachment at one size
/// class.
pub fn zoom_key(attachment: &Attachment, width: u16, height: u16) -> GraphicKey {
    GraphicKey::new(format!("zoom:{}@{}x{}", attachment.id, width, height))
}

/// Owns the inline/zoom graphics layer, source-byte cache, and cell size.
#[derive(Debug)]
pub struct InlineImageController {
    layer: GraphicsLayer,
    sources: BTreeMap<String, Vec<u8>>,
    source_bytes: usize,
    cell: CellSize,
    visible_images: BTreeSet<GraphicKey>,
    zoom_key: Option<GraphicKey>,
}

impl Default for InlineImageController {
    fn default() -> Self {
        Self::new(DEFAULT_BUDGET_BYTES)
    }
}

impl InlineImageController {
    /// Creates a controller with a bounded image cache and its own id namespace.
    pub fn new(budget_bytes: usize) -> Self {
        Self::with_allocator(budget_bytes, ImageIdAllocator::new())
    }

    /// Creates a controller whose layer allocates from a shared id namespace.
    pub fn with_allocator(budget_bytes: usize, ids: ImageIdAllocator) -> Self {
        Self {
            layer: GraphicsLayer::with_allocator(budget_bytes, ids),
            sources: BTreeMap::new(),
            source_bytes: 0,
            cell: DEFAULT_CELL_SIZE,
            visible_images: BTreeSet::new(),
            zoom_key: None,
        }
    }

    /// The graphics layer, for diagnostics and tests.
    pub fn layer(&self) -> &GraphicsLayer {
        &self.layer
    }

    pub fn cell_size(&self) -> CellSize {
        self.cell
    }

    /// Updates the cell size. A change invalidates placements and cached
    /// source scaling, so everything is cleared and re-placed.
    pub fn set_cell_size(&mut self, cell: CellSize) {
        let cell = if cell.width == 0 || cell.height == 0 {
            DEFAULT_CELL_SIZE
        } else {
            cell
        };
        if self.cell != cell {
            self.cell = cell;
            self.clear();
        }
    }

    /// Places the visible slices of `images` for one frame.
    ///
    /// `scroll` is the transcript scroll offset and `area` the transcript's
    /// inner rectangle. Off-screen images lose only their placement; their
    /// image data stays cached so scrolling back never retransmits.
    pub fn update_inline(
        &mut self,
        images: &[InlineImage],
        scroll: usize,
        area: Rect,
        pixel_mode: PixelMode,
    ) {
        if !pixel_mode.is_active() || area.width == 0 || area.height == 0 {
            self.clear();
            return;
        }
        self.zoom_key = None;

        let mut specs = Vec::new();
        for image in images {
            if let Some((rect, source)) = visible_placement(image, scroll, area) {
                specs.push((image, rect, source));
            }
        }

        // Load only the sources that are actually visible this frame.
        for (image, _, _) in &specs {
            self.ensure_source(&image.attachment);
        }

        let mut visible = BTreeSet::new();
        for (image, rect, source) in specs {
            let key = inline_key(&image.attachment, image.display_width, image.rows);
            let Some(bytes) = self.sources.get(&image.attachment.id) else {
                continue;
            };
            if bytes.is_empty() {
                continue;
            }
            let mode = PlacementMode::Sliced {
                x: rect.x,
                y: rect.y,
                w: rect.width,
                h: rect.height,
                source,
            };
            self.layer.place(key.clone(), 0, mode, bytes);
            visible.insert(key);
        }
        self.layer.retain_keys(&visible);
        self.visible_images = visible;
    }

    /// Places the zoom image centered in `rect` at positive z, removing every
    /// inline placement so the transcript cannot show through.
    pub fn update_zoom(&mut self, zoom: &ZoomImage, rect: Rect, pixel_mode: PixelMode) {
        if !pixel_mode.is_active() || rect.width == 0 || rect.height == 0 {
            self.clear();
            return;
        }
        self.ensure_source(&zoom.attachment);
        let key = zoom_key(&zoom.attachment, rect.width, rect.height);
        let mut visible = BTreeSet::new();
        if let Some(bytes) = self.sources.get(&zoom.attachment.id) {
            if !bytes.is_empty() {
                let mode = PlacementMode::Absolute {
                    x: rect.x,
                    y: rect.y,
                    w: rect.width,
                    h: rect.height,
                };
                self.layer.place(key.clone(), 10, mode, bytes);
                visible.insert(key.clone());
            }
        }
        self.layer.retain_keys(&visible);
        self.visible_images.clear();
        self.zoom_key = Some(key);
    }

    /// Removes every placement and cached transmission.
    pub fn clear(&mut self) {
        self.layer.clear();
        self.sources.clear();
        self.source_bytes = 0;
        self.visible_images.clear();
        self.zoom_key = None;
    }

    /// Drops placements but keeps cached source bytes (used when an overlay
    /// hides the transcript for a frame).
    pub fn hide(&mut self) {
        self.layer.retain_keys(&BTreeSet::new());
        self.visible_images.clear();
        self.zoom_key = None;
    }

    /// Drains queued graphics effects.
    pub fn take_effects(&mut self) -> Vec<super::effects::Effect> {
        self.layer.take_effects()
    }

    /// Restores the inline images after the terminal cleared the screen.
    ///
    /// A full-screen clear frees the terminal's image data, so every
    /// placement is re-placed with a fresh id and its source PNG
    /// retransmitted from the source cache.
    pub fn revalidate(&mut self) {
        self.layer.revalidate_with(|key| {
            let attachment_id = key
                .0
                .strip_prefix("img:")
                .or_else(|| key.0.strip_prefix("zoom:"))?
                .split('@')
                .next()?;
            self.sources.get(attachment_id).cloned()
        });
    }

    pub fn placement_count(&self) -> usize {
        self.layer.placement_count()
    }

    pub fn is_visible(&self, key: &GraphicKey) -> bool {
        self.visible_images.contains(key) || self.zoom_key.as_ref() == Some(key)
    }

    fn ensure_source(&mut self, attachment: &Attachment) {
        if self.sources.contains_key(&attachment.id) {
            return;
        }
        let Ok(bytes) = std::fs::read(&attachment.path) else {
            return;
        };
        if bytes.is_empty() {
            return;
        }
        self.source_bytes = self.source_bytes.saturating_add(bytes.len());
        self.sources.insert(attachment.id.clone(), bytes);
        self.enforce_source_budget();
    }

    fn enforce_source_budget(&mut self) {
        while self.source_bytes > SOURCE_BUDGET_BYTES && !self.sources.is_empty() {
            let victim = self.sources.keys().next().cloned();
            let Some(victim) = victim else {
                break;
            };
            self.drop_source(&victim);
        }
    }

    fn drop_source(&mut self, id: &str) {
        if let Some(bytes) = self.sources.remove(id) {
            self.source_bytes = self.source_bytes.saturating_sub(bytes.len());
        }
    }
}

/// Computes the on-screen cell rectangle and source crop for one image.
pub fn visible_placement(
    image: &InlineImage,
    scroll: usize,
    area: Rect,
) -> Option<(Rect, SourceRect)> {
    let image_top = image.image_top_row() as isize - scroll as isize;
    let full_y = i64::from(area.y) + image_top as i64;
    let full_bottom = full_y + i64::from(image.rows);
    let area_top = i64::from(area.y);
    let area_bottom = i64::from(area.bottom());
    let visible_top = full_y.max(area_top);
    let visible_bottom = full_bottom.min(area_bottom);
    if visible_bottom <= visible_top {
        return None;
    }
    let height = (visible_bottom - visible_top) as u16;
    let width = image.display_width.min(area.width);
    if width == 0 || height == 0 {
        return None;
    }
    let visible = Rect::new(area.x, visible_top as u16, width, height);
    let source = crop_for(image, full_y, visible);
    Some((visible, source))
}

fn crop_for(image: &InlineImage, full_y: i64, visible: Rect) -> SourceRect {
    let width = image.attachment.width.max(1);
    let height = image.attachment.height.max(1);
    let top = (i64::from(visible.y) - full_y).max(0) as u32;
    let rows = u32::from(image.rows.max(1));
    let source_y = height.saturating_mul(top) / rows;
    let mut source_h = height.saturating_mul(u32::from(visible.height)) / rows;
    if source_h == 0 {
        source_h = 1;
    }
    let source_h = source_h.min(height.saturating_sub(source_y)).max(1);
    SourceRect {
        x: 0,
        y: source_y.min(height.saturating_sub(1)),
        w: width,
        h: source_h,
    }
}

/// Cells the zoom overlay can use inside `frame`.
pub fn zoom_rect(attachment: &Attachment, frame: Rect, cell: CellSize) -> Rect {
    let max_width = (frame.width.saturating_mul(4) / 5).max(8);
    let max_height = frame.height.saturating_sub(4).max(3);
    let (width, height) = fit_cells(
        attachment.width,
        attachment.height,
        max_width,
        max_height,
        cell,
    );
    let x = frame.x + (frame.width.saturating_sub(width)) / 2;
    let y = frame.y + (frame.height.saturating_sub(height)) / 2;
    Rect::new(x, y, width, height)
}

/// A plain-text label for the placeholder, e.g. `PNG · 12.3 KiB · 800×600`.
pub fn metadata_label(attachment: &Attachment) -> String {
    format!(
        "{} · {} · {}×{}",
        attachment.short_mime(),
        human_bytes(attachment.bytes as u64),
        attachment.width,
        attachment.height
    )
}

/// A short display filename for the placeholder.
pub fn display_name(attachment: &Attachment) -> String {
    attachment
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}.{}", attachment.id, attachment.extension()))
}

/// A readable, deliberately non-pixel path for terminals without graphics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceholderRows {
    pub top: String,
    /// First metadata line.
    pub name: String,
    /// Second metadata line.
    pub metadata: String,
    /// Normalization note (animated first frame, downscale), if any.
    pub note: Option<String>,
    /// Zoom/open/copy hint, if the block has room.
    pub hint: Option<String>,
    pub bottom: String,
    pub rows: u16,
}

impl PlaceholderRows {
    /// The placeholder lines in display order.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![self.top.clone()];
        if !self.name.is_empty() {
            lines.push(self.name.clone());
        }
        if !self.metadata.is_empty() {
            lines.push(self.metadata.clone());
        }
        if let Some(note) = &self.note {
            lines.push(note.clone());
        }
        if let Some(hint) = &self.hint {
            lines.push(hint.clone());
        }
        if !self.bottom.is_empty() {
            lines.push(self.bottom.clone());
        }
        lines
    }
}

/// Hint text for a block with room for actions.
pub const PLACEHOLDER_HINT: &str = "click to zoom · open · copy";

/// Builds the text placeholder for an attachment at `display_width` cells.
pub fn placeholder_rows(attachment: &Attachment, display_width: u16, rows: u16) -> PlaceholderRows {
    let width = display_width.max(8) as usize;
    let inner = width.saturating_sub(2);
    // Keep the animated note short enough for the narrowest placeholder and
    // explicit about what was lost.
    let note_text = if attachment.animated {
        Some("motion is not preserved (first frame)".to_string())
    } else {
        attachment.note.clone()
    };
    let simple = rows < MIN_PLACEHOLDER_ROWS || inner < 12;
    if simple {
        let name = format!("image: {}", display_name(attachment));
        return PlaceholderRows {
            top: truncate(&name, width),
            name: truncate(&metadata_label(attachment), width),
            metadata: String::new(),
            note: note_text.map(|note| truncate(&note, width)),
            hint: None,
            bottom: String::new(),
            rows: rows.max(1),
        };
    }
    let title = " image ";
    let top = format!(
        "┌{title}{}┐",
        "─".repeat(inner.saturating_sub(title.width()))
    );
    let bottom = format!("└{}┘", "─".repeat(inner));
    let name = boxed_line(&display_name(attachment), inner);
    let metadata = boxed_line(&metadata_label(attachment), inner);
    let note = note_text.map(|note| boxed_line(&note, inner));
    // Reserve the hint only when there is room for it plus its border.
    let hint = if rows > MIN_PLACEHOLDER_ROWS + u16::from(note.is_some()) {
        Some(boxed_line(PLACEHOLDER_HINT, inner))
    } else {
        None
    };
    PlaceholderRows {
        top,
        name,
        metadata,
        note,
        hint,
        bottom,
        rows: rows.max(MIN_PLACEHOLDER_ROWS),
    }
}

fn boxed_line(text: &str, inner: usize) -> String {
    let text = truncate(text, inner.saturating_sub(2));
    format!(
        "│ {text}{}│",
        " ".repeat(inner.saturating_sub(2 + text.width()))
    )
}

fn truncate(text: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if used + ch_width > width {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out
}

trait WidthExt {
    fn width(&self) -> usize;
}

impl WidthExt for str {
    fn width(&self) -> usize {
        use unicode_width::UnicodeWidthStr;
        UnicodeWidthStr::width(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachment::AttachmentOrigin;
    use crate::tui::effects::{
        active_test_pixel_mode as active_mode, text_test_pixel_mode as text_mode, Capabilities,
        RecordingSink,
    };
    use std::path::PathBuf;

    fn attachment(id: &str, width: u32, height: u32) -> Attachment {
        Attachment {
            id: id.to_string(),
            mime: "image/png".to_string(),
            bytes: 10,
            width,
            height,
            path: PathBuf::from(format!("/tmp/{id}.png")),
            origin: AttachmentOrigin::Paste,
            animated: false,
            note: None,
        }
    }

    fn cell() -> CellSize {
        CellSize {
            width: 8,
            height: 16,
        }
    }

    fn graphical() -> Capabilities {
        Capabilities {
            kitty_graphics: true,
            cell_size: Some(cell()),
            ..Capabilities::default()
        }
    }

    fn graphics_text(effect: &super::super::effects::Effect) -> String {
        super::super::effects::sequence_for(effect, &graphical(), active_mode()).unwrap_or_default()
    }

    #[test]
    fn aspect_ratio_is_preserved_across_transcript_widths() {
        let landscape = attachment("wide", 800, 400);
        let portrait = attachment("tall", 400, 800);

        let (wide_w, wide_h) = inline_cells(&landscape, 100, cell());
        let (narrow_w, narrow_h) = inline_cells(&landscape, 30, cell());
        assert_eq!(wide_w, MAX_INLINE_WIDTH_CELLS);
        assert_eq!(narrow_w, 28);
        // 2:1 image in 8x16 cells: height = width * 8 / 2 / 16.
        assert_eq!(wide_h, wide_w / 4);
        assert_eq!(narrow_h, narrow_w / 4);

        let (tall_w, tall_h) = inline_cells(&portrait, 100, cell());
        assert!(tall_h <= MAX_INLINE_HEIGHT_CELLS);
        assert!(tall_w < wide_w, "portrait images narrow to keep the height");
    }

    #[test]
    fn one_aspect_fit_handles_both_inline_height_and_zoom_bounds() {
        // A very tall image hits the explicit max height passed by the caller.
        assert_eq!(fit_cells(100, 1000, 40, 6, cell()), (1, 6));
        // The inline helper is the same algorithm with the inline max height.
        let tall = attachment("tall", 100, 1000);
        let (_, inline_h) = inline_cells(&tall, 100, cell());
        assert_eq!(inline_h, MAX_INLINE_HEIGHT_CELLS);
        // Width is preserved for a wide image when height is the limiting edge.
        let wide = attachment("wide", 1000, 100);
        let (w, h) = fit_cells(wide.width, wide.height, 20, 4, cell());
        assert!(w <= 20);
        assert_eq!(h, 1);
    }

    #[test]
    fn placeholder_always_names_the_file_type_size_and_dimensions() {
        let attachment = attachment("diagram", 800, 400);
        let rows = placeholder_rows(&attachment, 40, 6);
        let all = [
            rows.top.clone(),
            rows.name.clone(),
            rows.metadata.clone(),
            rows.note.clone().unwrap_or_default(),
            rows.hint.clone().unwrap_or_default(),
            rows.bottom.clone(),
        ]
        .join("\n");
        assert!(all.contains("diagram.png"), "{all}");
        assert!(all.contains("PNG"), "{all}");
        assert!(all.contains("10 B"), "{all}");
        assert!(all.contains("800×400"), "{all}");
        assert!(all.contains("open"), "{all}");
        assert!(all.contains("copy"), "{all}");
    }

    #[test]
    fn animated_placeholder_states_that_motion_is_not_preserved() {
        let mut attachment = attachment("motion", 800, 400);
        attachment.animated = true;
        attachment.mime = "image/png".to_string();
        attachment.note = Some("GIF flattened to first frame; motion is not preserved".to_string());
        let rows = placeholder_rows(&attachment, 60, 8);
        let all = rows.lines().join("\n");
        assert!(all.contains("motion is not preserved"), "{all}");
        assert!(all.contains("open"), "{all}");
    }

    #[test]
    fn visible_slice_crops_the_source_for_a_partially_scrolled_image() {
        let attachment = attachment("sliced", 800, 400);
        let image = InlineImage {
            attachment,
            top_row: 0,
            rows: 8,
            reserved_rows: 8,
            display_width: 20,
        };
        let area = Rect::new(0, 10, 40, 4);
        let (rect, source) = visible_placement(&image, 0, area).expect("partially visible");
        assert_eq!(rect, Rect::new(0, 10, 20, 4));
        // The first four rows of an eight-row image are cropped from the top.
        assert_eq!(source.y, 0);
        assert_eq!(source.h, 200);
        assert_eq!(source.w, 800);

        let (rect, source) = visible_placement(&image, 4, area).expect("lower slice");
        assert_eq!(rect, Rect::new(0, 10, 20, 4));
        assert_eq!(source.y, 200);
        assert_eq!(source.h, 200);

        assert!(visible_placement(&image, 20, area).is_none());
    }

    #[test]
    fn offscreen_images_keep_their_cached_transmission() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = attachment("a", 40, 20);
        let path = dir.path().join("a.png");
        std::fs::write(&path, b"png-a").unwrap();
        first.path = path;
        let mut second = attachment("b", 40, 20);
        let path = dir.path().join("b.png");
        std::fs::write(&path, b"png-b").unwrap();
        second.path = path;
        let images = vec![
            InlineImage {
                attachment: first.clone(),
                top_row: 0,
                rows: 4,
                reserved_rows: 4,
                display_width: 10,
            },
            InlineImage {
                attachment: second.clone(),
                top_row: 20,
                rows: 4,
                reserved_rows: 4,
                display_width: 10,
            },
        ];
        let area = Rect::new(0, 0, 40, 10);
        let mut controller = InlineImageController::default();
        controller.set_cell_size(cell());
        controller.update_inline(&images, 0, area, active_mode());
        assert_eq!(controller.placement_count(), 1);
        let first_effects = controller.take_effects();
        assert!(
            first_effects.iter().any(|effect| matches!(
                effect,
                super::super::effects::Effect::Graphics(g)
                    if graphics_text(&super::super::effects::Effect::Graphics(g.clone())).contains("a=t,f=100")
            )),
            "first placement transmits: {first_effects:?}"
        );

        // Scrolling down places the second image and culls the first.
        let effects = {
            controller.update_inline(&images, 20, area, active_mode());
            controller.take_effects()
        };
        assert_eq!(controller.placement_count(), 1);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            super::super::effects::Effect::Graphics(g)
                if graphics_text(&super::super::effects::Effect::Graphics(g.clone())).contains("a=d,d=p")
        )));

        // Scrolling back reuses the cached id and never retransmits the first.
        let effects = {
            controller.update_inline(&images, 0, area, active_mode());
            controller.take_effects()
        };
        assert_eq!(controller.placement_count(), 1);
        assert!(
            !effects.iter().any(|effect| matches!(
                effect,
                super::super::effects::Effect::Graphics(g)
                    if graphics_text(&super::super::effects::Effect::Graphics(g.clone())).contains("a=t,f=100")
            )),
            "scrollback must not retransmit: {effects:?}"
        );
        assert!(effects.iter().any(|effect| matches!(
            effect,
            super::super::effects::Effect::Graphics(g)
                if graphics_text(&super::super::effects::Effect::Graphics(g.clone())).contains("a=p")
        )));
    }

    #[test]
    fn revalidate_retransmits_and_replaces_visible_inline_places() {
        let dir = tempfile::tempdir().unwrap();
        let mut attachment = attachment("clear-image", 40, 20);
        let path = dir.path().join("clear-image.png");
        std::fs::write(&path, b"png-clear").unwrap();
        attachment.path = path;
        let image = InlineImage {
            attachment,
            top_row: 0,
            rows: 4,
            reserved_rows: 4,
            display_width: 10,
        };
        let area = Rect::new(0, 0, 40, 10);
        let mut controller = InlineImageController::default();
        controller.set_cell_size(cell());
        controller.update_inline(&[image], 0, area, active_mode());
        controller.take_effects();
        let placed = controller
            .layer()
            .placements()
            .next()
            .cloned()
            .expect("image placement");

        // A full-screen clear freed the terminal's image data, so the inline
        // image is restored with a fresh id and its bytes retransmitted.
        controller.revalidate();
        let effects = controller.take_effects();
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                super::super::effects::Effect::Graphics(
                    super::super::effects::GraphicsEffect::Transmit { .. }
                )
            )),
            "inline revalidation retransmits the image: {effects:?}"
        );
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                super::super::effects::Effect::Graphics(
                    super::super::effects::GraphicsEffect::Place { id, .. }
                ) if *id != placed.id.0
            )),
            "the fresh id is re-placed, not the dead one: {effects:?}"
        );
    }

    #[test]
    fn zoom_uses_a_positive_z_and_removes_inline_placements() {
        let dir = tempfile::tempdir().unwrap();
        let mut attachment = attachment("zoom", 40, 20);
        let path = dir.path().join("zoom.png");
        std::fs::write(&path, b"png-zoom").unwrap();
        attachment.path = path;
        let image = InlineImage {
            attachment: attachment.clone(),
            top_row: 0,
            rows: 4,
            reserved_rows: 4,
            display_width: 10,
        };
        let area = Rect::new(0, 0, 40, 10);
        let mut controller = InlineImageController::default();
        controller.set_cell_size(cell());
        controller.update_inline(&[image], 0, area, active_mode());
        controller.take_effects();

        let zoom = ZoomImage::new(attachment.clone());
        let zoom_rect = Rect::new(5, 2, 20, 6);
        controller.update_zoom(&zoom, zoom_rect, active_mode());
        let effects = controller.take_effects();
        assert_eq!(controller.placement_count(), 1);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            super::super::effects::Effect::Graphics(g)
                if graphics_text(&super::super::effects::Effect::Graphics(g.clone())).contains("a=p") && graphics_text(&super::super::effects::Effect::Graphics(g.clone())).contains("z=10")
        )));
        assert!(controller.is_visible(&zoom_key(&attachment, 20, 6)));

        // Closing the zoom re-places the inline slice.
        controller.update_inline(&[], 0, area, active_mode());
        assert_eq!(controller.placement_count(), 0);
    }

    #[test]
    fn cleanup_clears_placements_and_ids() {
        let dir = tempfile::tempdir().unwrap();
        let mut attachment = attachment("cleanup", 40, 20);
        let path = dir.path().join("cleanup.png");
        std::fs::write(&path, b"png-cleanup").unwrap();
        attachment.path = path;
        let image = InlineImage {
            attachment,
            top_row: 0,
            rows: 4,
            reserved_rows: 4,
            display_width: 10,
        };
        let area = Rect::new(0, 0, 40, 10);
        let mut controller = InlineImageController::default();
        controller.set_cell_size(cell());
        controller.update_inline(&[image], 0, area, active_mode());
        controller.take_effects();

        controller.clear();
        let effects = controller.take_effects();
        assert_eq!(controller.placement_count(), 0);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            super::super::effects::Effect::Graphics(g)
                if graphics_text(&super::super::effects::Effect::Graphics(g.clone())).contains("a=d,d=i")
        )));
        controller.clear();
        assert!(controller.take_effects().is_empty(), "idempotent");
    }

    #[test]
    fn inline_image_controller_consumes_resolved_pixel_mode() {
        let dir = tempfile::tempdir().unwrap();
        let mut attachment = attachment("gate", 40, 20);
        let path = dir.path().join("gate.png");
        std::fs::write(&path, b"png-gate").unwrap();
        attachment.path = path;
        let image = InlineImage {
            attachment: attachment.clone(),
            top_row: 0,
            rows: 4,
            reserved_rows: 4,
            display_width: 10,
        };
        let caps = graphical();
        let off =
            super::super::effects::PixelMode::resolve(crate::config::GraphicsMode::Off, &caps);
        let active =
            super::super::effects::PixelMode::resolve(crate::config::GraphicsMode::Auto, &caps);
        let area = Rect::new(0, 0, 40, 10);

        let mut controller = InlineImageController::default();
        controller.set_cell_size(cell());
        controller.update_inline(std::slice::from_ref(&image), 0, area, off);
        assert_eq!(
            controller.placement_count(),
            0,
            "resolved TextOnly suppresses inline images even on capable caps"
        );
        assert!(controller.take_effects().is_empty());

        let zoom = ZoomImage::new(attachment);
        controller.update_zoom(&zoom, Rect::new(5, 2, 20, 6), off);
        assert_eq!(
            controller.placement_count(),
            0,
            "resolved TextOnly suppresses the zoom image"
        );

        controller.update_inline(&[image], 0, area, active);
        assert_eq!(controller.placement_count(), 1);
    }

    #[test]
    fn text_only_capabilities_never_plan_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let mut attachment = attachment("text", 40, 20);
        let path = dir.path().join("text.png");
        std::fs::write(&path, b"png-text").unwrap();
        attachment.path = path;
        let image = InlineImage {
            attachment,
            top_row: 0,
            rows: 4,
            reserved_rows: 4,
            display_width: 10,
        };
        let mut controller = InlineImageController::default();
        controller.update_inline(&[image], 0, Rect::new(0, 0, 40, 10), text_mode());
        assert_eq!(controller.placement_count(), 0);
        assert!(controller.take_effects().is_empty());
    }

    #[test]
    fn zoom_rect_stays_centered_inside_the_frame() {
        let attachment = attachment("wide", 800, 400);
        let frame = Rect::new(0, 0, 100, 40);
        let rect = zoom_rect(&attachment, frame, cell());
        assert!(rect.width <= 80);
        assert!(rect.height <= 36);
        assert!(frame.contains((rect.x + rect.width / 2, rect.y + rect.height / 2).into()));
    }

    #[test]
    fn effects_flow_through_the_recording_sink() {
        let dir = tempfile::tempdir().unwrap();
        let mut attachment = attachment("sink", 40, 20);
        let path = dir.path().join("sink.png");
        std::fs::write(&path, b"png-sink").unwrap();
        attachment.path = path;
        let image = InlineImage {
            attachment,
            top_row: 0,
            rows: 4,
            reserved_rows: 4,
            display_width: 10,
        };
        let mut controller = InlineImageController::default();
        controller.set_cell_size(cell());
        controller.update_inline(&[image], 0, Rect::new(0, 0, 40, 10), active_mode());
        let mut sink = RecordingSink::default();
        for effect in controller.take_effects() {
            super::super::effects::EffectSink::emit(&mut sink, &effect).unwrap();
        }
        assert!(!sink.effects.is_empty());
    }
}
