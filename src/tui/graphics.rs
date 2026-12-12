//! Graphics layer: image identities, placements, z-order, caching, and the
//! declarative chrome plan.
//!
//! This module never renders text. It owns the *pixel* side of the TUI and
//! turns a [`ChromeSpec`] into Kitty graphics protocol sequences. Those
//! sequences are emitted exclusively through [`crate::tui::effects::Effect::Graphics`];
//! render code still draws ordinary ratatui cells on top with `z < 0`
//! placements behind them.
//!
//! Ticket 33 extends the spike to the whole shell: an ambient backdrop behind
//! the work area, elevated cards for the top rail, main window, trust rail and
//! composer, a focus glow, and dimmed/elevated overlay chrome. The data model
//! remains a general list of surfaces so tickets 42+ can add more without
//! changing the API.
//!
//! Safety rules:
//! - Every sequence is built by a pure function, so tests assert exact bytes.
//! - All builders use `q=2` (no terminal replies).
//! - [`ChromeController`] does nothing when `capabilities.is_graphics_usable()`
//!   is false, so text-only terminals and multiplexers keep the existing rail
//!   with no pixel escapes.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

use ratatui::layout::Rect;

use super::effects::{
    Capabilities, CellSize, Effect, GraphicsEffect, GraphicsPlacement, ImageSourceRect,
};
use super::theme;
use super::LayoutAreas;
use crate::assets;

/// Fallback cell size in pixels when the terminal did not answer the probe.
pub const DEFAULT_CELL_SIZE: CellSize = CellSize {
    width: 8,
    height: 16,
};

/// Default memory budget for cached PNG assets.
pub const DEFAULT_BUDGET_BYTES: usize = 8 * 1024 * 1024;

/// Stable identity for one graphic surface.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GraphicKey(pub String);

impl GraphicKey {
    /// Creates a key from any stable string.
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }
}

/// Ambient brand backdrop behind the whole work area.
pub const CHROME_BACKDROP_KEY: &str = "chrome:backdrop";
/// Elevated card behind the top rail.
pub const CHROME_TOP_KEY: &str = "chrome:top";
/// Elevated card behind the main transcript window.
pub const CHROME_MAIN_KEY: &str = "chrome:main";
/// The stable key used for the trust-rail card.
pub const CHROME_TRUST_KEY: &str = "chrome:trust";
/// Elevated card behind the composer.
pub const CHROME_COMPOSER_KEY: &str = "chrome:composer";
/// The dimming layer behind a modal overlay.
pub const CHROME_OVERLAY_DIM_KEY: &str = "chrome:overlay-dim";
/// The elevated card behind the active modal overlay.
pub const CHROME_OVERLAY_CARD_KEY: &str = "chrome:overlay-card";
/// Focus glow keys, one per possible pane.
pub const CHROME_GLOW_MAIN_KEY: &str = "chrome:glow:main";
/// Focus glow around the trust rail.
pub const CHROME_GLOW_TRUST_KEY: &str = "chrome:glow:trust";
/// Focus glow around the composer.
pub const CHROME_GLOW_COMPOSER_KEY: &str = "chrome:glow:composer";
/// The trust-rail face image, placed on the shared graphics layer.
pub const CHROME_FACE_KEY: &str = "chrome:face";

/// A kitty image id (always non-zero).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ImageId(pub u32);

/// A source rectangle in image pixels, used to draw only the visible slice of
/// an inline image while it scrolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceRect {
    /// Left edge in source pixels.
    pub x: u32,
    /// Top edge in source pixels.
    pub y: u32,
    /// Width in source pixels.
    pub w: u32,
    /// Height in source pixels.
    pub h: u32,
}

/// Where a placement lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementMode {
    /// A cell rectangle. The image is positioned at the cursor and covers
    /// exactly `w` columns by `h` rows.
    Absolute {
        /// Left column (zero-based).
        x: u16,
        /// Top row (zero-based).
        y: u16,
        /// Width in cells.
        w: u16,
        /// Height in cells.
        h: u16,
    },
    /// A visible slice of an image: the source rectangle is cropped out of the
    /// full image and drawn into the cell rectangle. Used by inline transcript
    /// images so partially visible images render correctly at any scroll
    /// offset.
    Sliced {
        /// Left column (zero-based).
        x: u16,
        /// Top row (zero-based).
        y: u16,
        /// Width in cells.
        w: u16,
        /// Height in cells.
        h: u16,
        /// Pixels cropped from the source image.
        source: SourceRect,
    },
    /// A unicode-placeholder placement that scrolls with text.
    Placeholder {
        /// Left column (zero-based).
        x: u16,
        /// Top row (zero-based).
        y: u16,
    },
}

impl PlacementMode {
    /// The row range this placement can occupy.
    pub fn row_range(&self) -> std::ops::Range<usize> {
        match self {
            Self::Absolute { y, h, .. } | Self::Sliced { y, h, .. } => {
                *y as usize..(*y as usize).saturating_add(*h as usize)
            }
            Self::Placeholder { y, .. } => *y as usize..(*y as usize).saturating_add(1),
        }
    }

    /// Converts to the structured intent the effects seam renders.
    pub fn to_graphics(self) -> GraphicsPlacement {
        match self {
            Self::Absolute { x, y, w, h } => GraphicsPlacement::Absolute { x, y, w, h },
            Self::Sliced { x, y, w, h, source } => GraphicsPlacement::Sliced {
                x,
                y,
                w,
                h,
                source: ImageSourceRect {
                    x: source.x,
                    y: source.y,
                    w: source.w,
                    h: source.h,
                },
            },
            Self::Placeholder { x, y } => GraphicsPlacement::Placeholder { x, y },
        }
    }
}

/// One live placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// Stable surface identity.
    pub key: GraphicKey,
    /// The terminal image id.
    pub id: ImageId,
    /// Stacking order; negative draws behind text.
    pub z: i32,
    /// How the image maps to cells.
    pub mode: PlacementMode,
    /// Content hash used to detect changed assets.
    pub bytes_hash: u64,
}

#[derive(Debug, Clone)]
struct CachedAsset {
    id: ImageId,
    bytes_hash: u64,
    bytes: usize,
    last_used: u64,
}

/// The graphics layer: deterministic ids, a bounded asset cache, placements,
/// and z-order.
#[derive(Debug)]
pub struct GraphicsLayer {
    next_id: u32,
    placements: BTreeMap<GraphicKey, Placement>,
    cache: BTreeMap<GraphicKey, CachedAsset>,
    transmitted: BTreeSet<ImageId>,
    budget_bytes: usize,
    cached_bytes: usize,
    clock: u64,
    commands: Vec<Effect>,
}

impl Default for GraphicsLayer {
    fn default() -> Self {
        Self::new(DEFAULT_BUDGET_BYTES)
    }
}

impl GraphicsLayer {
    /// Creates a layer with a bounded PNG cache.
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            next_id: 1,
            placements: BTreeMap::new(),
            cache: BTreeMap::new(),
            transmitted: BTreeSet::new(),
            budget_bytes,
            cached_bytes: 0,
            clock: 0,
            commands: Vec::new(),
        }
    }

    /// Places `bytes` under `key`, reusing the image id when the content hash
    /// is unchanged (no retransmission). A content change allocates a new id
    /// and queues a delete of the old image before transmitting.
    pub fn place(
        &mut self,
        key: GraphicKey,
        z: i32,
        mode: PlacementMode,
        bytes: &[u8],
    ) -> &Placement {
        let hash = hash_bytes(bytes);
        let previous_placement = self.placements.get(&key).cloned();
        let previous_cache = self.cache.get(&key).cloned();

        let id = match &previous_cache {
            Some(cached) if cached.bytes_hash == hash => cached.id,
            _ => {
                if let Some(cached) = &previous_cache {
                    self.queue_delete(cached.id);
                    self.transmitted.remove(&cached.id);
                    self.cached_bytes = self.cached_bytes.saturating_sub(cached.bytes);
                }
                let id = self.allocate_id();
                self.transmitted.insert(id);
                self.commands
                    .push(Effect::Graphics(GraphicsEffect::Transmit {
                        id: id.0,
                        png: bytes.to_vec(),
                    }));
                self.cache.insert(
                    key.clone(),
                    CachedAsset {
                        id,
                        bytes_hash: hash,
                        bytes: bytes.len(),
                        last_used: 0,
                    },
                );
                self.cached_bytes = self.cached_bytes.saturating_add(bytes.len());
                id
            }
        };

        let placement = Placement {
            key: key.clone(),
            id,
            z,
            mode,
            bytes_hash: hash,
        };
        let needs_place = match &previous_placement {
            Some(previous) => previous.id != id || previous.z != z || previous.mode != mode,
            None => true,
        };
        self.placements.insert(key.clone(), placement);
        if needs_place {
            self.commands.push(Effect::Graphics(GraphicsEffect::Place {
                id: id.0,
                z,
                mode: mode.to_graphics(),
            }));
        }

        self.touch(&key);
        self.enforce_budget(&key);

        self.placements
            .get(&key)
            .expect("the just-placed key must survive budget eviction")
    }

    /// Removes a placement and frees its cached asset. Idempotent.
    pub fn remove(&mut self, key: &GraphicKey) {
        let placement_id = self.placements.remove(key).map(|placement| placement.id);
        let cache_id = self.cache.remove(key).map(|cached| {
            self.cached_bytes = self.cached_bytes.saturating_sub(cached.bytes);
            self.transmitted.remove(&cached.id);
            cached.id
        });
        let mut deleted = BTreeSet::new();
        for id in [placement_id, cache_id].into_iter().flatten() {
            if deleted.insert(id) {
                self.queue_delete(id);
            }
        }
    }

    /// Removes every placement and cached asset. Idempotent.
    pub fn clear(&mut self) {
        let ids: BTreeSet<ImageId> = self
            .placements
            .values()
            .map(|placement| placement.id)
            .chain(self.transmitted.iter().copied())
            .chain(self.cache.values().map(|cached| cached.id))
            .collect();
        for id in ids {
            self.queue_delete(id);
        }
        self.placements.clear();
        self.cache.clear();
        self.transmitted.clear();
        self.cached_bytes = 0;
    }

    /// Drops placements whose rows do not intersect `visible_rows`.
    ///
    /// Cached assets stay available for a later re-placement.
    pub fn retain_visible(&mut self, visible_rows: std::ops::Range<usize>) {
        let stale: Vec<GraphicKey> = self
            .placements
            .iter()
            .filter(|(_, placement)| {
                let rows = placement.mode.row_range();
                rows.start >= visible_rows.end || rows.end <= visible_rows.start
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            self.remove_placement_only(&key);
        }
    }

    /// Drops placements whose key is not in `keys`. Cached assets stay.
    pub fn retain_keys(&mut self, keys: &BTreeSet<GraphicKey>) {
        let stale: Vec<GraphicKey> = self
            .placements
            .keys()
            .filter(|key| !keys.contains(*key))
            .cloned()
            .collect();
        for key in stale {
            self.remove_placement_only(&key);
        }
    }

    /// Releases cached assets whose key is not in `keys`.
    ///
    /// Scroll culling uses [`Self::retain_keys`] instead so off-screen assets
    /// stay available; the chrome controller is authoritative about which
    /// surfaces still exist and calls this after applying a new spec.
    pub fn retain_cached(&mut self, keys: &BTreeSet<GraphicKey>) {
        let stale: Vec<GraphicKey> = self
            .cache
            .keys()
            .filter(|key| !keys.contains(*key))
            .cloned()
            .collect();
        for key in stale {
            self.remove(&key);
        }
    }

    /// Placements in stable key order.
    pub fn placements(&self) -> impl Iterator<Item = &Placement> {
        self.placements.values()
    }

    /// Placements sorted by z-index then id, the order chrome should be
    /// emitted in (lower z paints further back).
    pub fn ordered_placements(&self) -> Vec<&Placement> {
        let mut placements: Vec<&Placement> = self.placements.values().collect();
        placements.sort_by_key(|placement| (placement.z, placement.id));
        placements
    }

    /// Number of live placements.
    pub fn placement_count(&self) -> usize {
        self.placements.len()
    }

    /// Bytes currently held by the cache.
    pub fn cached_bytes(&self) -> usize {
        self.cached_bytes
    }

    /// The configured cache budget.
    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    /// Drains queued commands into graphics effects.
    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.commands)
    }

    fn remove_placement_only(&mut self, key: &GraphicKey) {
        if let Some(placement) = self.placements.remove(key) {
            // Remove only the on-screen placement so the transmitted image
            // stays cached for a later re-placement (scroll culling).
            self.commands
                .push(Effect::Graphics(GraphicsEffect::DeletePlacement {
                    id: placement.id.0,
                }));
        }
    }

    fn queue_delete(&mut self, id: ImageId) {
        // The id may still have a placement even when the cache entry was
        // already evicted; deleting is harmless and keeps cleanup honest.
        self.transmitted.remove(&id);
        self.commands
            .push(Effect::Graphics(GraphicsEffect::Delete { id: id.0 }));
    }

    fn allocate_id(&mut self) -> ImageId {
        // Image id zero is reserved by the protocol.
        if self.next_id == 0 {
            self.next_id = 1;
        }
        let id = ImageId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn touch(&mut self, key: &GraphicKey) {
        self.clock = self.clock.wrapping_add(1);
        if let Some(cached) = self.cache.get_mut(key) {
            cached.last_used = self.clock;
        }
    }

    fn enforce_budget(&mut self, keep: &GraphicKey) {
        while self.cached_bytes > self.budget_bytes {
            let victim = self
                .cache
                .iter()
                .filter(|(key, _)| *key != keep)
                .min_by_key(|(_, cached)| cached.last_used)
                .map(|(key, _)| key.clone());
            let Some(victim) = victim else {
                // The only asset is the one `place` just returned; budgets
                // smaller than a single asset cannot evict it safely.
                break;
            };
            self.remove(&victim);
        }
    }
}

/// Hashes asset bytes for cache/identity checks.
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// An eight-bit RGBA color used by the chrome plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba {
    /// Red.
    pub r: u8,
    /// Green.
    pub g: u8,
    /// Blue.
    pub b: u8,
    /// Alpha.
    pub a: u8,
}

impl Rgba {
    /// Creates a new color.
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Full-opacity color from a ratatui RGB color.
    pub fn from_color(color: ratatui::style::Color) -> Option<Self> {
        match color {
            ratatui::style::Color::Rgb(r, g, b) => Some(Self::new(r, g, b, 255)),
            _ => None,
        }
    }
}

/// A soft drop shadow described declaratively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shadow {
    /// Horizontal offset in pixels.
    pub dx: i32,
    /// Vertical offset in pixels.
    pub dy: i32,
    /// Fade distance in pixels.
    pub blur: u16,
    /// Shadow color; alpha is the peak opacity.
    pub color: Rgba,
}

/// Which pane owns focus, so a later ticket can add a focus glow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// No explicit focus.
    None,
    /// The trust rail.
    Trust,
    /// The main transcript.
    Main,
    /// The composer.
    Composer,
}

/// The brand palette used by the chrome plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChromePalette {
    /// Card fill.
    pub fill: Rgba,
    /// Elevated card fill (top rail, composer, overlay cards).
    pub elevated: Rgba,
    /// Card border.
    pub border: Rgba,
    /// Shadow color.
    pub shadow: Rgba,
    /// Focus glow.
    pub glow: Rgba,
    /// Top color of the ambient backdrop gradient.
    pub backdrop_top: Rgba,
    /// Bottom color of the ambient backdrop gradient.
    pub backdrop_bottom: Rgba,
    /// Overlay dimming fill.
    pub dim: Rgba,
}

impl ChromePalette {
    /// Builds the palette from the fixed brand theme.
    pub fn brand() -> Self {
        Self {
            fill: Rgba::from_color(theme::PANEL).unwrap_or(Rgba::new(15, 19, 27, 255)),
            elevated: Rgba::from_color(theme::ELEVATED).unwrap_or(Rgba::new(21, 26, 36, 255)),
            border: Rgba::from_color(theme::BORDER_STRONG)
                .unwrap_or(Rgba::new(0x36, 0x42, 0x55, 255)),
            shadow: Rgba::new(0, 0, 0, 150),
            glow: Rgba::from_color(theme::ACCENT).unwrap_or(Rgba::new(46, 230, 246, 255)),
            backdrop_top: Rgba::from_color(theme::BG).unwrap_or(Rgba::new(10, 13, 20, 255)),
            // A quiet cyan/indigo wash at the bottom keeps the brand visible
            // while staying far darker than any text surface.
            backdrop_bottom: Rgba::new(0x11, 0x1a, 0x2c, 255),
            dim: Rgba::new(0, 0, 0, 190),
        }
    }
}

/// One declarative chrome surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeSurface {
    /// Stable graphic identity.
    pub key: GraphicKey,
    /// Cell rectangle the image covers.
    pub rect: Rect,
    /// Stacking order; negative draws behind text.
    pub z: i32,
    /// Corner radius in pixels.
    pub radius_px: u16,
    /// Inset from the canvas edge, leaving room for the shadow.
    pub inset_px: u16,
    /// Card fill.
    pub fill: Rgba,
    /// Optional bottom color for a vertical fill gradient.
    pub gradient: Option<Rgba>,
    /// Card border.
    pub border: Rgba,
    /// Optional drop shadow.
    pub shadow: Option<Shadow>,
}

impl ChromeSurface {
    /// The placement mode this surface uses.
    pub fn mode(&self) -> PlacementMode {
        PlacementMode::Absolute {
            x: self.rect.x,
            y: self.rect.y,
            w: self.rect.width,
            h: self.rect.height,
        }
    }
}

/// A declarative description of every pixel surface in one frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChromeSpec {
    /// Surfaces in painting order (lower z first).
    pub surfaces: Vec<ChromeSurface>,
}

/// The full shell chrome plan: ambient backdrop, elevated cards for every
/// surface, and one focus glow.
///
/// Kept as the historical entry point; ticket 33 callers use
/// [`plan_shell_chrome`] which carries the same behaviour.
pub fn plan_chrome(layout: &LayoutAreas, palette: ChromePalette, focus: Focus) -> ChromeSpec {
    plan_shell_chrome(layout, palette, focus)
}

/// Plans chrome for the ordinary shell (no modal overlay).
pub fn plan_shell_chrome(layout: &LayoutAreas, palette: ChromePalette, focus: Focus) -> ChromeSpec {
    let mut surfaces = Vec::new();
    let area = shell_area(layout);
    if area.width > 0 && area.height > 0 {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_BACKDROP_KEY),
            rect: area,
            z: -10,
            radius_px: 0,
            inset_px: 0,
            fill: palette.backdrop_top,
            gradient: Some(palette.backdrop_bottom),
            border: Rgba::new(0, 0, 0, 0),
            shadow: None,
        });
    }

    let card_shadow = Shadow {
        dx: 2,
        dy: 3,
        blur: 6,
        color: palette.shadow,
    };
    if layout.top_rail.width > 0 && layout.top_rail.height > 0 {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_TOP_KEY),
            rect: layout.top_rail,
            z: -5,
            radius_px: 5,
            inset_px: 1,
            fill: palette.elevated,
            gradient: Some(palette.fill),
            border: palette.border,
            shadow: Some(Shadow {
                blur: 4,
                ..card_shadow
            }),
        });
    }
    if layout.main.width > 0 && layout.main.height > 0 {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_MAIN_KEY),
            rect: layout.main,
            z: -5,
            radius_px: 10,
            inset_px: 2,
            fill: palette.fill,
            gradient: None,
            border: palette.border,
            shadow: Some(card_shadow),
        });
    }
    if layout.trust.width > 0 && layout.trust.height > 0 {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_TRUST_KEY),
            rect: layout.trust,
            z: -5,
            radius_px: 10,
            inset_px: 3,
            fill: palette.fill,
            gradient: None,
            border: palette.border,
            shadow: Some(card_shadow),
        });
    }
    if layout.composer_input.width > 0 && layout.composer_input.height > 0 {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_COMPOSER_KEY),
            rect: layout.composer_input,
            z: -5,
            radius_px: 8,
            inset_px: 2,
            fill: palette.elevated,
            gradient: Some(palette.fill),
            border: palette.border,
            shadow: Some(card_shadow),
        });
    }

    if let Some((key, rect)) = focus_glow(layout, focus) {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(key),
            rect,
            z: -4,
            radius_px: 12,
            inset_px: 4,
            fill: Rgba::new(palette.glow.r, palette.glow.g, palette.glow.b, 0),
            gradient: None,
            border: Rgba::new(palette.glow.r, palette.glow.g, palette.glow.b, 190),
            shadow: Some(Shadow {
                dx: 0,
                dy: 0,
                blur: 10,
                color: Rgba::new(palette.glow.r, palette.glow.g, palette.glow.b, 90),
            }),
        });
    }

    ChromeSpec { surfaces }
}

/// Plans the dimmed backdrop plus elevated card for an open overlay.
pub fn plan_overlay_chrome(frame_area: Rect, card: Rect, palette: ChromePalette) -> ChromeSpec {
    let mut surfaces = Vec::new();
    if frame_area.width > 0 && frame_area.height > 0 {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_OVERLAY_DIM_KEY),
            rect: frame_area,
            z: -30,
            radius_px: 0,
            inset_px: 0,
            fill: palette.dim,
            gradient: Some(Rgba::new(
                palette.dim.r,
                palette.dim.g,
                palette.dim.b,
                palette.dim.a.saturating_add(20),
            )),
            border: Rgba::new(0, 0, 0, 0),
            shadow: None,
        });
    }
    if card.width > 0 && card.height > 0 {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_OVERLAY_CARD_KEY),
            rect: card,
            z: -20,
            radius_px: 12,
            inset_px: 3,
            fill: palette.elevated,
            gradient: Some(palette.fill),
            border: Rgba::new(
                palette.glow.r,
                palette.glow.g,
                palette.glow.b,
                palette.border.a,
            ),
            shadow: Some(Shadow {
                dx: 0,
                dy: 4,
                blur: 12,
                color: palette.shadow,
            }),
        });
    }
    ChromeSpec { surfaces }
}

/// The union of every non-empty shell rectangle, i.e. the whole viewport.
pub fn shell_area(layout: &LayoutAreas) -> Rect {
    let rects = [
        layout.top_rail,
        layout.main,
        layout.trust,
        layout.queue_chip,
        layout.composer_input,
        layout.footer,
    ];
    let mut area: Option<Rect> = None;
    for rect in rects {
        if rect.width == 0 || rect.height == 0 {
            continue;
        }
        area = Some(match area {
            None => rect,
            Some(current) => {
                let left = current.x.min(rect.x);
                let top = current.y.min(rect.y);
                let right = current.right().max(rect.right());
                let bottom = current.bottom().max(rect.bottom());
                Rect::new(
                    left,
                    top,
                    right.saturating_sub(left),
                    bottom.saturating_sub(top),
                )
            }
        });
    }
    area.unwrap_or_default()
}

fn focus_glow(layout: &LayoutAreas, focus: Focus) -> Option<(&'static str, Rect)> {
    let (key, rect) = match focus {
        Focus::None => return None,
        Focus::Main => (CHROME_GLOW_MAIN_KEY, layout.main),
        Focus::Trust => (CHROME_GLOW_TRUST_KEY, layout.trust),
        Focus::Composer => (CHROME_GLOW_COMPOSER_KEY, layout.composer_input),
    };
    (rect.width > 0 && rect.height > 0).then_some((key, rect))
}

/// Renders one surface to PNG bytes using the `image` crate.
///
/// The canvas is exactly the surface rectangle in pixels. Transparent corners
/// and the shadow fade let the terminal background show through, while the
/// opaque card body keeps text readable on top.
pub fn render_chrome_png(surface: &ChromeSurface, cell: CellSize) -> Vec<u8> {
    let width = u32::from(surface.rect.width).saturating_mul(u32::from(cell.width));
    let height = u32::from(surface.rect.height).saturating_mul(u32::from(cell.height));
    if width == 0 || height == 0 || cell.width == 0 || cell.height == 0 {
        return Vec::new();
    }

    let mut image = image::RgbaImage::from_pixel(width, height, image::Rgba([0, 0, 0, 0]));
    let canvas = width as f32;
    let canvas_h = height as f32;
    let inset = f32::from(
        surface
            .inset_px
            .min(surface.rect.width)
            .min(surface.rect.height),
    );
    let radius = f32::from(surface.radius_px)
        .min((canvas - inset * 2.0) / 2.0)
        .min((canvas_h - inset * 2.0) / 2.0)
        .max(0.0);

    let body_width = canvas - inset * 2.0;
    let body_height = canvas_h - inset * 2.0;

    if let Some(shadow) = surface.shadow {
        let blur = f32::from(shadow.blur).max(0.5);
        for y in 0..height {
            for x in 0..width {
                // A drop shadow only exists outside its shape. Without this,
                // a surface with a transparent fill (the focus glow) would
                // paint its shadow across its whole interior, tinting the
                // pane behind it.
                let body_coverage = rounded_rect_coverage(
                    x as f32,
                    y as f32,
                    body_width,
                    body_height,
                    radius,
                    inset,
                );
                if body_coverage >= 1.0 {
                    continue;
                }
                let px = x as f32 - shadow.dx as f32;
                let py = y as f32 - shadow.dy as f32;
                let distance = rounded_rect_sdf(
                    px,
                    py,
                    canvas - inset * 2.0,
                    canvas_h - inset * 2.0,
                    radius,
                    inset,
                );
                let coverage = (1.0 - distance / blur).clamp(0.0, 1.0) * (1.0 - body_coverage);
                if coverage <= 0.0 {
                    continue;
                }
                let alpha = (f32::from(shadow.color.a) * coverage).round() as u8;
                blend_pixel(
                    &mut image,
                    x,
                    y,
                    image::Rgba([shadow.color.r, shadow.color.g, shadow.color.b, alpha]),
                );
            }
        }
    }

    for y in 0..height {
        // Vertical gradient from `fill` at the top to `gradient` at the bottom.
        let t = ((y as f32 - inset) / body_height.max(1.0)).clamp(0.0, 1.0);
        let (r, g, b, a) = match surface.gradient {
            Some(bottom) => {
                let lerp = |top: u8, end: u8| -> u8 {
                    (f32::from(top) + (f32::from(end) - f32::from(top)) * t)
                        .round()
                        .clamp(0.0, 255.0) as u8
                };
                (
                    lerp(surface.fill.r, bottom.r),
                    lerp(surface.fill.g, bottom.g),
                    lerp(surface.fill.b, bottom.b),
                    lerp(surface.fill.a, bottom.a),
                )
            }
            None => (
                surface.fill.r,
                surface.fill.g,
                surface.fill.b,
                surface.fill.a,
            ),
        };
        for x in 0..width {
            let coverage =
                rounded_rect_coverage(x as f32, y as f32, body_width, body_height, radius, inset);
            if coverage <= 0.0 {
                continue;
            }
            let alpha = (f32::from(a) * coverage).round() as u8;
            blend_pixel(&mut image, x, y, image::Rgba([r, g, b, alpha]));
        }
    }

    // One-pixel-ish border: the body minus an inset copy.
    let border_width = f32::from(cell.width.max(1)) / 8.0;
    for y in 0..height {
        for x in 0..width {
            let outer =
                rounded_rect_coverage(x as f32, y as f32, body_width, body_height, radius, inset);
            let inner = rounded_rect_coverage(
                x as f32,
                y as f32,
                body_width - border_width * 2.0,
                body_height - border_width * 2.0,
                (radius - border_width).max(0.0),
                inset + border_width,
            );
            let coverage = (outer - inner).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }
            let alpha = (f32::from(surface.border.a) * coverage).round() as u8;
            blend_pixel(
                &mut image,
                x,
                y,
                image::Rgba([surface.border.r, surface.border.g, surface.border.b, alpha]),
            );
        }
    }

    let mut out = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut out);
    if image::ImageEncoder::write_image(
        encoder,
        image.as_raw(),
        width,
        height,
        image::ExtendedColorType::Rgba8,
    )
    .is_err()
    {
        return Vec::new();
    }
    out
}

/// Signed distance to a rounded rectangle whose top-left corner is `inset`.
fn rounded_rect_sdf(x: f32, y: f32, width: f32, height: f32, radius: f32, inset: f32) -> f32 {
    let half_w = width / 2.0;
    let half_h = height / 2.0;
    let px = (x - inset - half_w).abs() - (half_w - radius);
    let py = (y - inset - half_h).abs() - (half_h - radius);
    let outside = (px.max(0.0).powi(2) + py.max(0.0).powi(2)).sqrt();
    let inside = px.max(py).min(0.0);
    outside + inside - radius
}

/// Antialiased coverage for a rounded rectangle.
fn rounded_rect_coverage(x: f32, y: f32, width: f32, height: f32, radius: f32, inset: f32) -> f32 {
    if width <= 0.0 || height <= 0.0 {
        return 0.0;
    }
    let sdf = rounded_rect_sdf(x + 0.5, y + 0.5, width, height, radius, inset);
    (0.5 - sdf).clamp(0.0, 1.0)
}

/// Source-over blend of one RGBA pixel.
fn blend_pixel(image: &mut image::RgbaImage, x: u32, y: u32, source: image::Rgba<u8>) {
    if x >= image.width() || y >= image.height() {
        return;
    }
    let destination = *image.get_pixel(x, y);
    let src_alpha = f32::from(source[3]) / 255.0;
    if src_alpha <= 0.0 {
        return;
    }
    let dst_alpha = f32::from(destination[3]) / 255.0;
    let out_alpha = src_alpha + dst_alpha * (1.0 - src_alpha);
    let channel = |src: u8, dst: u8| -> u8 {
        let value = (f32::from(src) * src_alpha + f32::from(dst) * dst_alpha * (1.0 - src_alpha))
            / out_alpha.max(f32::EPSILON);
        value.round().clamp(0.0, 255.0) as u8
    };
    image.put_pixel(
        x,
        y,
        image::Rgba([
            channel(source[0], destination[0]),
            channel(source[1], destination[1]),
            channel(source[2], destination[2]),
            (out_alpha * 255.0).round().clamp(0.0, 255.0) as u8,
        ]),
    );
}

/// How many stable frames a new chrome spec must survive before the card is
/// regenerated (debounce).
pub const DEBOUNCE_FRAMES: u8 = 2;

/// Whether two specs share the same non-glow surface geometry.
///
/// Focus-only changes keep the cards alive so their image ids are reused; a
/// resize or an overlay swap changes the base geometry and clears immediately.
fn same_base_geometry(left: &ChromeSpec, right: &ChromeSpec) -> bool {
    let base = |spec: &ChromeSpec| {
        spec.surfaces
            .iter()
            .filter(|surface| !surface.key.0.starts_with("chrome:glow:"))
            .map(|surface| (surface.key.clone(), surface.rect))
            .collect::<BTreeMap<_, _>>()
    };
    base(left) == base(right)
}

/// Owns the graphics layer plus chrome debounce/cache state.
#[derive(Debug)]
pub struct ChromeController {
    layer: GraphicsLayer,
    applied: Option<ChromeSpec>,
    pending: Option<ChromeSpec>,
    pending_frames: u8,
    cell: CellSize,
    face_key: Option<GraphicKey>,
}

impl Default for ChromeController {
    fn default() -> Self {
        Self::new(DEFAULT_BUDGET_BYTES)
    }
}

impl ChromeController {
    /// Creates a controller with a bounded cache.
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            layer: GraphicsLayer::new(budget_bytes),
            applied: None,
            pending: None,
            pending_frames: 0,
            cell: DEFAULT_CELL_SIZE,
            face_key: None,
        }
    }

    /// The underlying graphics layer (for diagnostics/tests).
    pub fn layer(&self) -> &GraphicsLayer {
        &self.layer
    }

    /// The cell size used for rendering.
    pub fn cell_size(&self) -> CellSize {
        self.cell
    }

    /// Updates the pixel cell size. A change invalidates the current card so
    /// it is regenerated at the new scale.
    pub fn set_cell_size(&mut self, cell: CellSize) {
        let cell = if cell.width == 0 || cell.height == 0 {
            DEFAULT_CELL_SIZE
        } else {
            cell
        };
        if self.cell != cell {
            self.cell = cell;
            self.applied = None;
            self.pending = None;
            self.pending_frames = 0;
            self.layer.clear();
            self.face_key = None;
        }
    }

    /// Requests the desired chrome for this frame.
    ///
    /// `None` (or unusable capabilities) removes every placement immediately.
    /// A changed spec is held for [`DEBOUNCE_FRAMES`] stable frames before the
    /// PNG is regenerated, so a drag-resize never paints stretched chrome.
    pub fn update(&mut self, spec: Option<ChromeSpec>, caps: &Capabilities) {
        if !caps.is_graphics_usable() {
            self.hide();
            return;
        }
        let Some(spec) = spec else {
            self.hide();
            return;
        };

        if self.pending.as_ref() != Some(&spec) {
            // A new target. Unchanged base geometry (for example a focus-only
            // change) keeps the current cards alive so their image ids and
            // cache entries survive; a resize or overlay swap clears the old
            // (now misaligned) chrome right away. Either way the new plan waits
            // for the size to settle before spending pixels on it.
            let previous = self.pending.as_ref().or(self.applied.as_ref());
            let geometry_changed = previous
                .map(|previous| !same_base_geometry(previous, &spec))
                .unwrap_or(true);
            if geometry_changed {
                self.layer.clear();
                self.applied = None;
            }
            self.pending = Some(spec);
            self.pending_frames = 1;
            return;
        }

        if self.applied.as_ref() == Some(&spec) {
            return;
        }

        self.pending_frames = self.pending_frames.saturating_add(1);
        if self.pending_frames >= DEBOUNCE_FRAMES {
            self.apply(&spec);
        }
    }

    /// Places the trust-rail face through the same graphics layer as chrome.
    ///
    /// The embedded PNG bytes are loaded here (never by render code), the
    /// placement sits at `z = -3` so ordinary cells still own text, and an
    /// unusable profile removes any previous face so the text placeholder
    /// remains the fallback.
    pub fn update_face(&mut self, rect: Option<Rect>, caps: &Capabilities) {
        let key = GraphicKey::new(CHROME_FACE_KEY);
        match rect {
            Some(rect) if caps.is_graphics_usable() && rect.width > 0 && rect.height > 0 => {
                let mode = PlacementMode::Absolute {
                    x: rect.x,
                    y: rect.y,
                    w: rect.width,
                    h: rect.height,
                };
                self.layer.place(key, -3, mode, assets::face_png_bytes());
                self.face_key = Some(GraphicKey::new(CHROME_FACE_KEY));
            }
            _ => {
                if self.face_key.take().is_some() {
                    self.layer.remove(&key);
                }
            }
        }
    }

    /// Drains queued graphics effects.
    pub fn take_effects(&mut self) -> Vec<Effect> {
        self.layer.take_effects()
    }

    /// Whether a card matching the current spec is displayed.
    pub fn is_applied(&self) -> bool {
        self.applied.is_some()
    }

    fn apply(&mut self, spec: &ChromeSpec) {
        let mut visible = BTreeSet::new();
        let mut surfaces: Vec<&ChromeSurface> = spec.surfaces.iter().collect();
        surfaces.sort_by(|left, right| (left.z, &left.key).cmp(&(right.z, &right.key)));
        for surface in surfaces {
            if surface.rect.width == 0 || surface.rect.height == 0 {
                continue;
            }
            let png = render_chrome_png(surface, self.cell);
            if png.is_empty() {
                continue;
            }
            visible.insert(surface.key.clone());
            self.layer
                .place(surface.key.clone(), surface.z, surface.mode(), &png);
        }
        // The face is placed by `update_face` after the chrome plan, but the
        // plan application must not cull it or drop its cached transmission.
        if let Some(face) = &self.face_key {
            visible.insert(face.clone());
        }
        self.layer.retain_keys(&visible);
        self.layer.retain_cached(&visible);
        self.applied = Some(spec.clone());
    }

    fn hide(&mut self) {
        if self.applied.is_some() || self.pending.is_some() || self.layer.placement_count() > 0 {
            self.layer.clear();
        }
        self.applied = None;
        self.pending = None;
        self.pending_frames = 0;
        self.face_key = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::effects::{Capabilities, RecordingSink};

    fn key(name: &str) -> GraphicKey {
        GraphicKey::new(name)
    }

    fn absolute(x: u16, y: u16, w: u16, h: u16) -> PlacementMode {
        PlacementMode::Absolute { x, y, w, h }
    }

    fn graphical_caps() -> Capabilities {
        Capabilities {
            kitty_graphics: true,
            ..Capabilities::default()
        }
    }

    fn graphics_text(effect: &GraphicsEffect) -> String {
        crate::tui::effects::sequence_for(&Effect::Graphics(effect.clone()), &graphical_caps())
            .unwrap_or_default()
    }

    fn spec(width: u16, height: u16) -> ChromeSpec {
        ChromeSpec {
            surfaces: vec![ChromeSurface {
                key: key(CHROME_TRUST_KEY),
                rect: Rect::new(80, 1, width, height),
                z: -1,
                radius_px: 10,
                inset_px: 3,
                fill: Rgba::new(10, 20, 30, 255),
                gradient: None,
                border: Rgba::new(40, 50, 60, 255),
                shadow: Some(Shadow {
                    dx: 2,
                    dy: 3,
                    blur: 6,
                    color: Rgba::new(0, 0, 0, 150),
                }),
            }],
        }
    }

    #[test]
    fn place_reuses_identity_for_identical_bytes() {
        let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
        let first = layer
            .place(key("chrome:trust"), -1, absolute(0, 0, 4, 2), b"same")
            .clone();
        let first_effects = layer.take_effects();
        assert_eq!(first_effects.len(), 2, "transmit + place");

        let second = layer
            .place(key("chrome:trust"), -1, absolute(0, 0, 4, 2), b"same")
            .clone();
        assert_eq!(first.id, second.id, "same bytes reuse the image id");
        assert!(
            layer.take_effects().is_empty(),
            "nothing is retransmitted or replaced"
        );
    }

    #[test]
    fn changed_bytes_allocate_a_new_id_and_retransmit() {
        let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
        let first = layer
            .place(key("chrome:trust"), -1, absolute(0, 0, 4, 2), b"one")
            .clone();
        layer.take_effects();

        let second = layer
            .place(key("chrome:trust"), -1, absolute(0, 0, 4, 2), b"two")
            .clone();
        assert_ne!(first.id, second.id);
        let effects = layer.take_effects();
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::Graphics(g) if graphics_text(g).contains(&format!(
                    "a=d,d=i,i={}",
                    first.id.0
                ))
            )),
            "old image is deleted: {effects:?}"
        );
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::Graphics(g) if graphics_text(g).contains("a=t,f=100")
            )),
            "new asset is transmitted: {effects:?}"
        );
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::Graphics(g) if graphics_text(g).contains(&format!(
                    "a=p,i={}",
                    second.id.0
                ))
            )),
            "new placement is emitted: {effects:?}"
        );
    }

    #[test]
    fn ordered_placements_sort_by_z_then_id() {
        let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
        layer.place(key("front"), 5, absolute(0, 0, 2, 1), b"front");
        layer.place(key("back"), -2, absolute(0, 1, 2, 1), b"back");
        let ordered = layer.ordered_placements();
        assert_eq!(ordered[0].key, key("back"));
        assert_eq!(ordered[0].z, -2);
        assert_eq!(ordered[1].key, key("front"));
        assert_eq!(ordered[1].z, 5);
    }

    #[test]
    fn retain_visible_culls_offscreen_placements() {
        let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
        let visible = layer
            .place(key("visible"), -1, absolute(0, 2, 4, 2), b"visible")
            .clone();
        let hidden = layer
            .place(key("hidden"), -1, absolute(0, 30, 4, 2), b"hidden")
            .clone();
        layer.take_effects();

        layer.retain_visible(0..10);
        let keys: Vec<&GraphicKey> = layer.placements().map(|placement| &placement.key).collect();
        assert_eq!(keys, vec![&key("visible")]);
        let effects = layer.take_effects();
        assert_eq!(effects.len(), 1);
        assert!(matches!(
            &effects[0],
            Effect::Graphics(g)
                if graphics_text(g).contains(&format!("a=d,d=p,i={}", hidden.id.0))
        ));
        // The culled asset stays cached for reuse.
        assert_eq!(layer.cached_bytes(), b"visible".len() + b"hidden".len());
        assert_eq!(
            layer
                .place(key("visible"), -1, absolute(0, 2, 4, 2), b"visible")
                .id,
            visible.id
        );
    }

    #[test]
    fn clear_and_remove_are_idempotent() {
        let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
        layer.place(key("a"), -1, absolute(0, 0, 2, 2), b"a");
        layer.place(key("b"), -1, absolute(0, 2, 2, 2), b"b");
        layer.take_effects();

        layer.clear();
        let first = layer.take_effects();
        assert_eq!(first.len(), 2, "one delete per transmitted image");
        layer.clear();
        assert!(layer.take_effects().is_empty());
        assert_eq!(layer.placement_count(), 0);
        assert_eq!(layer.cached_bytes(), 0);

        layer.remove(&key("missing"));
        assert!(layer.take_effects().is_empty());
    }

    #[test]
    fn cache_is_bounded() {
        let budget = 8;
        let mut layer = GraphicsLayer::new(budget);
        layer.place(key("a"), -1, absolute(0, 0, 1, 1), b"1234");
        layer.place(key("b"), -1, absolute(0, 1, 1, 1), b"5678");
        layer.place(key("c"), -1, absolute(0, 2, 1, 1), b"9012");
        assert!(layer.cached_bytes() <= budget, "{}", layer.cached_bytes());
    }

    #[test]
    fn placement_mode_change_reuses_the_image_but_replaces_the_placement() {
        let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
        let first = layer
            .place(key("a"), -1, absolute(0, 0, 2, 2), b"asset")
            .clone();
        layer.take_effects();

        let moved = layer
            .place(key("a"), -1, absolute(4, 5, 2, 2), b"asset")
            .clone();
        assert_eq!(first.id, moved.id);
        let effects = layer.take_effects();
        assert_eq!(effects.len(), 1, "only a new placement");
        assert!(matches!(
            &effects[0],
            Effect::Graphics(g)
                if graphics_text(g).contains("a=p") && graphics_text(g).contains("\x1b[6;5H")
        ));
    }

    #[test]
    fn transmission_is_chunked_with_quiet_replies() {
        let effect = Effect::Graphics(GraphicsEffect::Transmit {
            id: 7,
            png: vec![0u8; 6000],
        });
        let joined = crate::tui::effects::sequence_for(&effect, &graphical_caps()).unwrap();
        let sequences: Vec<&str> = joined
            .split_inclusive("\x1b\\")
            .filter(|part| !part.is_empty())
            .collect();
        assert!(sequences.len() > 1, "large assets are chunked");
        assert!(sequences[0].contains("a=t,f=100,i=7,q=2,m=1;"));
        assert!(sequences.last().unwrap().contains("m=0;"));
        for sequence in &sequences {
            assert!(sequence.starts_with("\x1b_G"));
            assert!(sequence.ends_with("\x1b\\"));
            let payload = sequence
                .split_once(';')
                .and_then(|(_, rest)| rest.strip_suffix("\x1b\\"))
                .unwrap();
            assert!(
                payload.len() <= crate::tui::effects::GRAPHICS_CHUNK_BYTES,
                "chunk too large"
            );
        }
    }

    #[test]
    fn placement_sequences_are_behind_text_and_do_not_move_the_cursor() {
        let effect = Effect::Graphics(GraphicsEffect::Place {
            id: 3,
            z: -1,
            mode: absolute(20, 10, 30, 8).to_graphics(),
        });
        let sequence = crate::tui::effects::sequence_for(&effect, &graphical_caps()).unwrap();
        assert!(
            sequence.contains("\x1b[11;21H"),
            "moves to the cell: {sequence}"
        );
        assert!(sequence.contains("a=p,i=3,p=1,z=-1,q=2,C=1,c=30,r=8"));
        assert!(sequence.starts_with("\x1b7"), "saves cursor");
        assert!(sequence.ends_with("\x1b8"), "restores cursor");
    }

    #[test]
    fn sliced_placement_crops_the_source_rectangle() {
        let mode = PlacementMode::Sliced {
            x: 4,
            y: 6,
            w: 20,
            h: 3,
            source: SourceRect {
                x: 0,
                y: 120,
                w: 400,
                h: 60,
            },
        };
        let effect = Effect::Graphics(GraphicsEffect::Place {
            id: 5,
            z: 0,
            mode: mode.to_graphics(),
        });
        let sequence = crate::tui::effects::sequence_for(&effect, &graphical_caps()).unwrap();
        assert!(
            sequence.contains("\x1b[7;5H"),
            "moves to the cell: {sequence}"
        );
        assert!(
            sequence.contains("a=p,i=5,p=1,z=0,q=2,C=1,x=0,y=120,w=400,h=60,c=20,r=3"),
            "{sequence}"
        );
        assert_eq!(mode.row_range(), 6..9);
    }

    #[test]
    fn delete_and_clear_sequences_are_quiet() {
        let delete = Effect::Graphics(GraphicsEffect::Delete { id: 9 });
        assert_eq!(
            crate::tui::effects::sequence_for(&delete, &graphical_caps()).as_deref(),
            Some("\x1b_Ga=d,d=i,i=9,q=2\x1b\\")
        );
    }

    #[test]
    fn face_placement_uses_the_shared_layer_and_falls_back_to_text() {
        let mut controller = ChromeController::default();
        let rect = Rect::new(80, 2, 20, 8);

        controller.update_face(Some(rect), &Capabilities::text_only());
        assert!(
            controller.take_effects().is_empty(),
            "text-only terminals never plan a pixel face"
        );
        assert!(controller
            .layer()
            .placements()
            .all(|placement| placement.key.0 != CHROME_FACE_KEY));

        controller.update_face(Some(rect), &graphical_caps());
        let face = controller
            .layer()
            .placements()
            .find(|placement| placement.key.0 == CHROME_FACE_KEY)
            .cloned()
            .expect("graphical profile places the face");
        assert_eq!(
            face.mode,
            PlacementMode::Absolute {
                x: rect.x,
                y: rect.y,
                w: rect.width,
                h: rect.height,
            }
        );
        assert!(face.z < 0, "the face stays behind ordinary text");
        let effects = controller.take_effects();
        assert!(
            effects.iter().any(|effect| match effect {
                Effect::Graphics(g) => graphics_text(g).contains("a=t,f=100"),
                _ => false,
            }),
            "the face PNG is transmitted through the effects seam: {effects:?}"
        );
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Graphics(GraphicsEffect::Place {
                z,
                mode: GraphicsPlacement::Absolute { .. },
                ..
            }) if *z == -3
        )));

        // Re-planning the same rectangle reuses the id and emits nothing.
        controller.take_effects();
        controller.update_face(Some(rect), &graphical_caps());
        assert!(controller.take_effects().is_empty());

        // Losing graphics removes the placement; the text fallback takes over.
        controller.update_face(None, &graphical_caps());
        assert!(controller
            .layer()
            .placements()
            .all(|placement| placement.key.0 != CHROME_FACE_KEY));
        assert!(controller.take_effects().iter().any(|effect| matches!(
            effect,
            Effect::Graphics(GraphicsEffect::DeletePlacement { .. })
                | Effect::Graphics(GraphicsEffect::Delete { .. })
        )));
    }

    #[test]
    fn chrome_controller_no_ops_when_graphics_are_unusable() {
        let mut controller = ChromeController::default();
        controller.update(Some(spec(40, 20)), &Capabilities::text_only());
        assert_eq!(controller.layer().placement_count(), 0);
        assert!(controller.take_effects().is_empty());

        controller.update(Some(spec(40, 20)), &graphical_caps());
        assert_eq!(controller.layer().placement_count(), 0, "debounce");
        controller.update(Some(spec(40, 20)), &graphical_caps());
        assert_eq!(controller.layer().placement_count(), 1);
        assert!(!controller.take_effects().is_empty());

        // Going text-only removes the placement without emitting pixel work
        // through the controller (the effects seam handles global cleanup).
        controller.update(Some(spec(40, 20)), &Capabilities::text_only());
        assert_eq!(controller.layer().placement_count(), 0);
    }

    #[test]
    fn chrome_controller_debounces_resizes_and_clears_on_hide() {
        let mut controller = ChromeController::default();
        controller.update(Some(spec(40, 20)), &graphical_caps());
        controller.update(Some(spec(40, 20)), &graphical_caps());
        assert!(controller.is_applied());
        let first = controller.take_effects();
        assert!(!first.is_empty());

        // A new size clears the old card immediately and waits.
        controller.update(Some(spec(42, 20)), &graphical_caps());
        assert!(!controller.is_applied());
        let cleared = controller.take_effects();
        assert!(
            cleared.iter().all(
                |effect| matches!(effect, Effect::Graphics(g) if graphics_text(g).contains("a=d"))
            ),
            "{cleared:?}"
        );
        controller.update(Some(spec(42, 20)), &graphical_caps());
        assert!(controller.is_applied());

        // Hiding (tab switch/overlay) removes every placement.
        controller.update(None, &graphical_caps());
        assert_eq!(controller.layer().placement_count(), 0);
        assert!(!controller.take_effects().is_empty());
    }

    #[test]
    fn focus_change_replaces_the_glow_without_leaving_the_old_one() {
        let layout = crate::tui::layout(Rect::new(0, 0, 100, 30), 2);
        let mut controller = ChromeController::default();

        let trust = plan_shell_chrome(&layout, ChromePalette::brand(), Focus::Trust);
        controller.update(Some(trust.clone()), &graphical_caps());
        controller.update(Some(trust), &graphical_caps());
        assert!(controller.is_applied());
        let old_glow = controller
            .layer()
            .placements()
            .find(|placement| placement.key.0 == CHROME_GLOW_TRUST_KEY)
            .map(|placement| placement.id)
            .expect("trust glow is applied");
        controller.take_effects();

        let composer = plan_shell_chrome(&layout, ChromePalette::brand(), Focus::Composer);
        controller.update(Some(composer.clone()), &graphical_caps());
        controller.update(Some(composer), &graphical_caps());
        let placements: Vec<&Placement> = controller.layer().placements().collect();
        assert!(placements
            .iter()
            .any(|placement| placement.key.0 == CHROME_GLOW_COMPOSER_KEY));
        assert!(
            !placements
                .iter()
                .any(|placement| placement.key.0 == CHROME_GLOW_TRUST_KEY),
            "no stale trust glow: {placements:?}"
        );
        let effects = controller.take_effects();
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::Graphics(g)
                    if graphics_text(g).contains(&format!("a=d,d=i,i={}", old_glow.0))
            )),
            "the old glow image is released: {effects:?}"
        );
    }

    fn keys(spec: &ChromeSpec) -> Vec<&str> {
        spec.surfaces
            .iter()
            .map(|surface| surface.key.0.as_str())
            .collect()
    }

    fn surface<'a>(spec: &'a ChromeSpec, name: &str) -> &'a ChromeSurface {
        spec.surfaces
            .iter()
            .find(|surface| surface.key.0 == name)
            .unwrap_or_else(|| panic!("missing {name}: {:?}", keys(spec)))
    }

    #[test]
    fn shell_plan_covers_every_surface_and_keeps_cards_behind_text() {
        let layout = crate::tui::layout(Rect::new(0, 0, 120, 40), 3);
        let spec = plan_shell_chrome(&layout, ChromePalette::brand(), Focus::Composer);

        assert_eq!(
            keys(&spec),
            vec![
                CHROME_BACKDROP_KEY,
                CHROME_TOP_KEY,
                CHROME_MAIN_KEY,
                CHROME_TRUST_KEY,
                CHROME_COMPOSER_KEY,
                CHROME_GLOW_COMPOSER_KEY,
            ]
        );
        assert_eq!(
            surface(&spec, CHROME_BACKDROP_KEY).rect,
            shell_area(&layout)
        );
        assert_eq!(surface(&spec, CHROME_TOP_KEY).rect, layout.top_rail);
        assert_eq!(surface(&spec, CHROME_MAIN_KEY).rect, layout.main);
        assert_eq!(surface(&spec, CHROME_TRUST_KEY).rect, layout.trust);
        assert_eq!(
            surface(&spec, CHROME_COMPOSER_KEY).rect,
            layout.composer_input
        );
        assert_eq!(
            surface(&spec, CHROME_GLOW_COMPOSER_KEY).rect,
            layout.composer_input
        );
        for surface in &spec.surfaces {
            assert!(surface.z < 0, "chrome sits behind text: {surface:?}");
        }
        assert!(surface(&spec, CHROME_BACKDROP_KEY).gradient.is_some());
        assert!(surface(&spec, CHROME_TRUST_KEY).shadow.is_some());
    }

    #[test]
    fn focus_glow_moves_to_the_active_pane() {
        let layout = crate::tui::layout(Rect::new(0, 0, 120, 40), 3);
        let trust = plan_shell_chrome(&layout, ChromePalette::brand(), Focus::Trust);
        let main = plan_shell_chrome(&layout, ChromePalette::brand(), Focus::Main);
        let composer = plan_shell_chrome(&layout, ChromePalette::brand(), Focus::Composer);
        let none = plan_shell_chrome(&layout, ChromePalette::brand(), Focus::None);

        assert!(keys(&trust).contains(&CHROME_GLOW_TRUST_KEY));
        assert!(!keys(&trust).contains(&CHROME_GLOW_COMPOSER_KEY));
        assert!(keys(&main).contains(&CHROME_GLOW_MAIN_KEY));
        assert!(keys(&composer).contains(&CHROME_GLOW_COMPOSER_KEY));
        assert!(!keys(&none)
            .iter()
            .any(|key| key.starts_with("chrome:glow:")));
        assert_eq!(surface(&trust, CHROME_GLOW_TRUST_KEY).rect, layout.trust);
        assert_eq!(surface(&main, CHROME_GLOW_MAIN_KEY).rect, layout.main);
    }

    #[test]
    fn narrow_layouts_plan_no_trust_card_but_keep_the_shell() {
        let layout = crate::tui::layout(Rect::new(0, 0, 60, 40), 3);
        assert_eq!(layout.trust.width, 0);
        let spec = plan_shell_chrome(&layout, ChromePalette::brand(), Focus::Composer);
        assert!(!keys(&spec).contains(&CHROME_TRUST_KEY));
        assert!(keys(&spec).contains(&CHROME_BACKDROP_KEY));
        assert!(keys(&spec).contains(&CHROME_MAIN_KEY));
    }

    #[test]
    fn overlay_plan_dims_the_frame_and_elevates_the_card() {
        let frame = Rect::new(0, 0, 120, 40);
        let card = Rect::new(20, 8, 80, 24);
        let spec = plan_overlay_chrome(frame, card, ChromePalette::brand());
        assert_eq!(
            keys(&spec),
            vec![CHROME_OVERLAY_DIM_KEY, CHROME_OVERLAY_CARD_KEY]
        );
        assert_eq!(surface(&spec, CHROME_OVERLAY_DIM_KEY).rect, frame);
        assert_eq!(surface(&spec, CHROME_OVERLAY_CARD_KEY).rect, card);
        assert!(
            surface(&spec, CHROME_OVERLAY_DIM_KEY).z < surface(&spec, CHROME_OVERLAY_CARD_KEY).z
        );
        assert!(surface(&spec, CHROME_OVERLAY_CARD_KEY).shadow.is_some());
    }

    #[test]
    fn chrome_png_matches_the_cell_rectangle_and_is_transparent_at_the_corners() {
        let surface = spec(10, 4).surfaces.pop().unwrap();
        let cell = CellSize {
            width: 8,
            height: 16,
        };
        let png = render_chrome_png(&surface, cell);
        assert!(!png.is_empty());
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");

        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.width(), 80);
        assert_eq!(decoded.height(), 64);
        assert_eq!(decoded.get_pixel(0, 0)[3], 0, "corner is transparent");
        assert_eq!(
            decoded.get_pixel(decoded.width() / 2, decoded.height() / 2)[3],
            255,
            "card body is opaque"
        );
    }

    #[test]
    fn focus_glow_does_not_tint_the_whole_pane() {
        let layout = LayoutAreas {
            main: Rect::new(0, 0, 80, 20),
            composer_input: Rect::new(0, 22, 80, 3),
            ..LayoutAreas::default()
        };
        let spec = plan_shell_chrome(&layout, ChromePalette::brand(), Focus::Composer);
        let glow = spec
            .surfaces
            .iter()
            .find(|surface| surface.key.0 == CHROME_GLOW_COMPOSER_KEY)
            .expect("composer glow");
        let cell = CellSize {
            width: 8,
            height: 16,
        };
        let png = render_chrome_png(glow, cell);
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        let center = decoded.get_pixel(decoded.width() / 2, decoded.height() / 2);
        assert_eq!(
            center[3], 0,
            "focus glow must leave the pane interior untouched, got {center:?}"
        );
        let border = decoded.get_pixel(3, decoded.height() / 2);
        assert!(
            border[3] > 0,
            "the focus glow outline must still render, got {border:?}"
        );
    }

    #[test]
    fn chrome_effects_flow_through_recording_sink() {
        let caps = graphical_caps();
        let mut effects =
            crate::tui::effects::Effects::new(Box::new(RecordingSink::default()), caps, false);
        let mut controller = ChromeController::default();
        controller.update(Some(spec(20, 10)), &effects.capabilities().clone());
        controller.update(Some(spec(20, 10)), &effects.capabilities().clone());
        for effect in controller.take_effects() {
            effects.emit(effect);
        }
        let recorded = effects.recording_effects().unwrap();
        assert!(
            recorded
                .iter()
                .any(|effect| matches!(effect, Effect::Graphics(g) if graphics_text(g).contains("a=t,f=100"))),
            "{recorded:?}"
        );
        assert!(
            recorded.iter().any(
                |effect| matches!(effect, Effect::Graphics(g) if graphics_text(g).contains("a=p"))
            ),
            "{recorded:?}"
        );
    }
}
