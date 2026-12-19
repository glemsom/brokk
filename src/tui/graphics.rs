//! Graphics layer: image identities, placements, z-order, caching, and the
//! declarative chrome plan.
//!
//! This module never renders text. It owns the *pixel* side of the TUI and
//! turns a [`ChromeSpec`] into Kitty graphics protocol sequences. Those
//! sequences are emitted exclusively through [`crate::tui::effects::Effect::Graphics`];
//! render code still draws ordinary ratatui cells on top with `z < 0`
//! placements behind them.
//!
//! The shell is composed as a general list of surfaces: an ambient backdrop
//! behind the work area, elevated cards for the top rail, main window, trust
//! rail and composer, and dimmed/elevated overlay chrome.
//!
//! Safety rules:
//! - Every sequence is built by a pure function, so tests assert exact bytes.
//! - All builders use `q=2` (no terminal replies).
//! - [`ChromeController`] does nothing when the resolved pixel mode is
//!   `TextOnly`, so text-only terminals and multiplexers keep the existing
//!   rail with no pixel escapes.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};

use ratatui::layout::Rect;

use super::effects::{
    CellSize, Effect, GraphicsEffect, GraphicsPlacement, ImageSourceRect, PixelMode,
};
use super::inline_images::fit_cells;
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
/// Pill behind the active tab in the top rail.
pub const CHROME_ACTIVE_TAB_KEY: &str = "chrome:active-tab";
/// One-surface-step lift behind the hovered tab in the top rail.
pub const CHROME_HOVER_TAB_KEY: &str = "chrome:hover-tab";
/// The trust-rail face image, placed on the shared graphics layer.
pub const CHROME_FACE_KEY: &str = "chrome:face";

/// A kitty image id (always non-zero).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ImageId(pub u32);

/// Terminal-global allocator for Kitty image ids.
///
/// Every graphics layer in the app draws from one allocator so chrome, the
/// trust-rail face, inline transcript images, and zoom placements never share
/// an id. A deleted id is not handed out again.
#[derive(Debug, Clone)]
pub struct ImageIdAllocator {
    next: Arc<AtomicU32>,
}

impl Default for ImageIdAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageIdAllocator {
    pub fn new() -> Self {
        Self {
            next: Arc::new(AtomicU32::new(1)),
        }
    }

    pub fn allocate(&self) -> ImageId {
        loop {
            // Fetch-and-increment is atomic across every layer sharing this
            // allocator. Zero is reserved by the protocol, so skip it on wrap.
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return ImageId(id);
            }
        }
    }
}

/// A source rectangle in image pixels, used to draw only the visible slice of
/// an inline image while it scrolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Where a placement lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementMode {
    /// A cell rectangle. The image is positioned at the cursor and covers
    /// exactly `w` columns by `h` rows.
    Absolute { x: u16, y: u16, w: u16, h: u16 },
    /// A visible slice of an image: the source rectangle is cropped out of the
    /// full image and drawn into the cell rectangle. Used by inline transcript
    /// images so partially visible images render correctly at any scroll
    /// offset.
    Sliced {
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        source: SourceRect,
    },
    /// A unicode-placeholder placement that scrolls with text.
    Placeholder { x: u16, y: u16 },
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
    pub key: GraphicKey,
    pub id: ImageId,
    /// Stacking order; negative draws behind text.
    pub z: i32,
    pub mode: PlacementMode,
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
    ids: ImageIdAllocator,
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
    /// Creates a layer with a bounded PNG cache and its own id namespace.
    pub fn new(budget_bytes: usize) -> Self {
        Self::with_allocator(budget_bytes, ImageIdAllocator::new())
    }

    /// Creates a layer that allocates ids from a shared terminal namespace.
    pub fn with_allocator(budget_bytes: usize, ids: ImageIdAllocator) -> Self {
        Self {
            ids,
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

    /// Drops placements that do not satisfy `keep`, leaving their cached
    /// transmissions intact so a later [`Self::place`] can re-place the same
    /// image id without retransmitting its bytes.
    pub fn retain_placements(&mut self, keep: impl Fn(&Placement) -> bool) {
        let stale: Vec<GraphicKey> = self
            .placements
            .iter()
            .filter(|(_, placement)| !keep(placement))
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            self.remove_placement_only(&key);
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

    /// Drops every cached transmission while keeping the placements.
    ///
    /// A full-screen clear (ratatui's autoresize sends `ESC[2J`) makes the
    /// terminal free the image data behind every on-screen image id, so the
    /// ids no longer resolve: re-placing them would be a no-op. The next
    /// `place` for a kept placement must allocate a fresh id and retransmit
    /// its bytes. The placements themselves are kept because their geometry
    /// is still what the controller wants on screen.
    pub fn forget_caches(&mut self) {
        let ids: Vec<ImageId> = self.transmitted.iter().copied().collect();
        for id in ids {
            self.queue_delete(id);
        }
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

    /// Restores every surviving placement after a full-screen clear.
    ///
    /// A full-screen clear (`ESC[2J`, sent by ratatui's autoresize) makes the
    /// terminal free the image data behind every on-screen id, so the cached
    /// ids no longer resolve and re-placing them alone would restore nothing.
    /// Every survivor is re-placed through `place` with its PNG bytes (the
    /// caller supplies them per key), which allocates a fresh id and
    /// retransmits. The stale caches are dropped first. Nothing is emitted
    /// when the layer is empty.
    pub fn revalidate_with(&mut self, bytes_for: impl Fn(&GraphicKey) -> Option<Vec<u8>>) {
        let survivors: Vec<(GraphicKey, i32, PlacementMode, Vec<u8>)> = self
            .ordered_placements()
            .into_iter()
            .filter_map(|placement| {
                bytes_for(&placement.key)
                    .map(|bytes| (placement.key.clone(), placement.z, placement.mode, bytes))
            })
            .collect();
        self.forget_caches();
        for (key, z, mode, bytes) in survivors {
            self.place(key, z, mode, &bytes);
        }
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
        self.ids.allocate()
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

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// An eight-bit RGBA color used by the chrome plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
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

/// Mixes two chrome colors, keeping `base`'s alpha.
///
/// Used to tint the elevated rail fill with the accent without making the pill
/// translucent: the rail card behind it already supplies the surface.
fn tint(base: Rgba, tint: Rgba, amount: f64) -> Rgba {
    let amount = amount.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| -> u8 {
        (f64::from(a) + (f64::from(b) - f64::from(a)) * amount)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgba::new(
        mix(base.r, tint.r),
        mix(base.g, tint.g),
        mix(base.b, tint.b),
        base.a,
    )
}

/// A soft drop shadow described declaratively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shadow {
    pub dx: i32,
    pub dy: i32,
    pub blur: u16,
    /// Shadow color; alpha is the peak opacity.
    pub color: Rgba,
}

/// A coloured halo that hugs a card's outline.
///
/// Unlike a [`Shadow`], a glow has no offset: it radiates evenly from the
/// rounded rectangle and is painted before the shadows, so it reads as emitted
/// light rather than cast darkness. The composer uses it for focus and the
/// active tab for a lit pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glow {
    /// Glow colour; alpha is the peak opacity at the card edge.
    pub color: Rgba,
    pub blur: u16,
}

/// The brand palette used by the chrome plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChromePalette {
    /// Card fill.
    pub fill: Rgba,
    /// Deeper end of the card fill gradient.
    pub fill_deep: Rgba,
    /// Elevated card fill (top rail, composer, overlay cards).
    pub elevated: Rgba,
    /// Top edge of the card border gradient.
    pub border: Rgba,
    /// Bottom edge of the card border gradient.
    pub border_bottom: Rgba,
    /// Shadow color.
    pub shadow: Rgba,
    /// Overlay accent.
    pub accent: Rgba,
    /// Top colour of the ambient backdrop gradient.
    pub backdrop_top: Rgba,
    /// Bottom colour of the ambient backdrop gradient.
    pub backdrop_bottom: Rgba,
    /// Overlay dimming fill.
    pub dim: Rgba,
    /// One-pixel steel rim along every card's top edge.
    pub rim: Rgba,
}

impl ChromePalette {
    /// Builds the palette from the fixed brand theme.
    pub fn brand() -> Self {
        let border =
            Rgba::from_color(theme::BORDER_TOP).unwrap_or(Rgba::new(0x34, 0x44, 0x5c, 255));
        Self {
            fill: Rgba::from_color(theme::PANEL).unwrap_or(Rgba::new(0x0c, 0x10, 0x18, 255)),
            fill_deep: Rgba::from_color(theme::BG).unwrap_or(Rgba::new(0x05, 0x07, 0x0b, 255)),
            elevated: Rgba::from_color(theme::ELEVATED).unwrap_or(Rgba::new(0x12, 0x18, 0x23, 255)),
            border,
            border_bottom: Rgba::from_color(theme::BORDER_BOTTOM)
                .unwrap_or(Rgba::new(0x1f, 0x29, 0x37, 255)),
            shadow: Rgba::new(0, 0, 0, 150),
            accent: Rgba::from_color(theme::ACCENT).unwrap_or(Rgba::new(46, 230, 246, 255)),
            backdrop_top: Rgba::from_color(theme::BG).unwrap_or(Rgba::new(5, 7, 11, 255)),
            // A quiet cyan/indigo wash at the bottom keeps the brand visible
            // while staying far darker than any text surface.
            backdrop_bottom: Rgba::new(0x08, 0x0d, 0x16, 255),
            dim: Rgba::new(0, 0, 0, 190),
            // `BORDER_TOP` at reduced alpha: light catching the top edge of
            // every card, without competing with the accent glow.
            rim: Rgba::new(border.r, border.g, border.b, 180),
        }
    }
}

/// Visual values for one rail tab pill.
///
/// The active and hovered pills differ only in these values; sharing the
/// constructor below keeps their geometry, clipping, and z-order identical.
#[derive(Debug, Clone, Copy)]
struct PillStyle {
    fill: Rgba,
    gradient: Rgba,
    border: Rgba,
    border_gradient: Rgba,
    rim: Rgba,
    glow: Option<Glow>,
}

fn pill_style(
    fill: Rgba,
    gradient: Rgba,
    border: Rgba,
    border_gradient: Rgba,
    rim: Rgba,
    glow: Option<Glow>,
) -> PillStyle {
    PillStyle {
        fill,
        gradient,
        border,
        border_gradient,
        rim,
        glow,
    }
}

/// Builds one tab pill surface at `z = -4`, clipped to the rail's light box.
///
/// The light box is the bar plus its quiet gutter, so a one-row pill can
/// still cast a soft glow into the space below it without reaching the main
/// card.
fn rail_pill(key: &'static str, rect: Rect, light_clip: Rect, style: PillStyle) -> ChromeSurface {
    ChromeSurface {
        key: GraphicKey::new(key),
        rect,
        z: -4,
        radius_px: 8,
        inset_px: 1,
        bleed_x: 1,
        bleed_y: 1,
        fill: style.fill,
        gradient: Some(style.gradient),
        border: style.border,
        border_gradient: Some(style.border_gradient),
        shadow: None,
        ambient_shadow: None,
        glow: style.glow,
        clip: Some(light_clip),
        glow_clip: None,
        rim: Some(style.rim),
    }
}

/// One declarative chrome surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeSurface {
    pub key: GraphicKey,
    pub rect: Rect,
    /// Stacking order; negative draws behind text.
    pub z: i32,
    /// Corner radius in pixels.
    pub radius_px: u16,
    /// Inset from the card edge to the body, in pixels.
    pub inset_px: u16,
    /// Extra cells reserved on the left and right for the shadow bleed.
    pub bleed_x: u16,
    /// Extra cells reserved on the top and bottom for the shadow bleed.
    pub bleed_y: u16,
    pub fill: Rgba,
    /// Optional bottom color for a vertical fill gradient.
    pub gradient: Option<Rgba>,
    pub border: Rgba,
    /// Optional bottom color for a vertical border gradient.
    pub border_gradient: Option<Rgba>,
    /// Tight contact shadow, drawn closest to the card edge.
    pub shadow: Option<Shadow>,
    /// Wide ambient shadow, drawn behind the contact shadow.
    pub ambient_shadow: Option<Shadow>,
    /// Optional coloured halo around the outline.
    pub glow: Option<Glow>,
    /// Optional canvas clip, applied after the shadow/glow bleed is expanded.
    ///
    /// Adjacent cards use this to keep their light effects from painting into
    /// each other while still allowing sideways bleed into open space.
    pub clip: Option<Rect>,
    /// Optional clip for the glow only, applied after the shadow/glow bleed.
    ///
    /// This lets a card keep a four-sided cast shadow while holding its
    /// emitted halo back from an adjacent region (the composer keeps its focus
    /// glow out of the transcript while its shadow still fades into the
    /// gutter).
    pub glow_clip: Option<Rect>,
    /// Optional one-pixel light line along the top edge.
    pub rim: Option<Rgba>,
}

impl ChromeSurface {
    /// The placement mode this surface uses.
    pub fn mode(&self) -> PlacementMode {
        self.mode_for(self.rect)
    }

    /// The placement mode for an expanded canvas around this surface.
    pub fn mode_for(&self, canvas: Rect) -> PlacementMode {
        PlacementMode::Absolute {
            x: canvas.x,
            y: canvas.y,
            w: canvas.width,
            h: canvas.height,
        }
    }

    /// The canvas rectangle, expanded for shadow bleed and clamped to
    /// `viewport`.
    pub fn canvas_rect(&self, viewport: Rect) -> Rect {
        if self.bleed_x == 0 && self.bleed_y == 0 {
            return self.rect;
        }
        let viewport = if viewport.width == 0 || viewport.height == 0 {
            self.rect
        } else {
            viewport
        };
        let left = self.bleed_x.min(self.rect.x.saturating_sub(viewport.x));
        let top = self.bleed_y.min(self.rect.y.saturating_sub(viewport.y));
        let right = self
            .bleed_x
            .min(viewport.right().saturating_sub(self.rect.right()));
        let bottom = self
            .bleed_y
            .min(viewport.bottom().saturating_sub(self.rect.bottom()));
        let expanded = Rect::new(
            self.rect.x.saturating_sub(left),
            self.rect.y.saturating_sub(top),
            self.rect.width.saturating_add(left).saturating_add(right),
            self.rect.height.saturating_add(top).saturating_add(bottom),
        );
        match self.clip {
            Some(clip) if clip.width > 0 && clip.height > 0 => {
                let x = expanded.x.max(clip.x);
                let y = expanded.y.max(clip.y);
                let right = expanded.right().min(clip.right());
                let bottom = expanded.bottom().min(clip.bottom());
                Rect::new(x, y, right.saturating_sub(x), bottom.saturating_sub(y))
            }
            _ => expanded,
        }
    }
}

/// One trust-rail section rendered as a pixel micro-card.
///
/// The card is geometry only: the declarative chrome plan turns it into a
/// rounded surface, while the header stays ordinary cell text. Keys are stable
/// across frames so the graphics layer can reuse the cached image.
///
/// It lives in this module (rather than `trust_panel`) because it is part of
/// the chrome plan's input: keeping it here means the graphics layer has no
/// dependency on the trust renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RailCard {
    /// Stable chrome key, e.g. `"rail:posture"`.
    pub key: &'static str,
    /// The section block that was drawn, including its text-mode border row.
    pub rect: Rect,
    /// Semantic accent used for the hairline and the header dot.
    pub accent: Rgba,
}

/// A declarative description of every pixel surface in one frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChromeSpec {
    /// The whole viewport, used to clip shadow bleed at screen edges.
    pub viewport: Rect,
    /// Surfaces in painting order (lower z first).
    pub surfaces: Vec<ChromeSurface>,
}

/// The full shell chrome plan: ambient backdrop and elevated cards for every
/// surface.
///
/// Equivalent to [`plan_shell_chrome`].
pub fn plan_chrome(layout: &LayoutAreas, palette: ChromePalette) -> ChromeSpec {
    plan_shell_chrome(layout, palette)
}

/// Frame-derived emphasis for the shell chrome plan.
///
/// Everything here is optional or has a neutral default, so the plain
/// [`plan_shell_chrome`] entry point still describes the idle appearance a
/// text-only terminal sees.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellChromeHints {
    /// Screen rectangle of the active tab, used for the lit rail pill.
    pub active_tab: Option<Rect>,
    /// Screen rectangle of the hovered tab, used for a one-step lift.
    pub hovered_tab: Option<Rect>,
    /// Whether the composer owns input this frame.
    pub composer_focused: bool,
    /// Whether the active tab has a live turn.
    pub composer_busy: bool,
    /// Trust-rail sections drawn this frame, one micro-card each.
    pub rail_cards: Vec<RailCard>,
}

/// Plans chrome for the ordinary shell (no modal overlay).
pub fn plan_shell_chrome(layout: &LayoutAreas, palette: ChromePalette) -> ChromeSpec {
    plan_shell_chrome_with(layout, palette, ShellChromeHints::default())
}

/// Plans the shell chrome with frame-derived emphasis.
pub fn plan_shell_chrome_with(
    layout: &LayoutAreas,
    palette: ChromePalette,
    hints: ShellChromeHints,
) -> ChromeSpec {
    let mut surfaces = Vec::new();
    // The backdrop and every shadow clip use the full viewport, not the union
    // of the cards: the horizontal desk margin around the shell must stay
    // visible and the cards' shadows must be able to fade into it.
    let area = if layout.viewport.width > 0 && layout.viewport.height > 0 {
        layout.viewport
    } else {
        shell_area(layout)
    };
    let accent = |alpha: u8| Rgba::new(palette.accent.r, palette.accent.g, palette.accent.b, alpha);
    if area.width > 0 && area.height > 0 {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_BACKDROP_KEY),
            rect: area,
            z: -10,
            radius_px: 0,
            inset_px: 0,
            bleed_x: 0,
            bleed_y: 0,
            fill: palette.backdrop_top,
            gradient: Some(palette.backdrop_bottom),
            border: Rgba::new(0, 0, 0, 0),
            border_gradient: None,
            shadow: None,
            ambient_shadow: None,
            glow: None,
            clip: None,
            glow_clip: None,
            rim: None,
        });
    }

    // Every card in the shell casts the same shadow. The main window, trust
    // rail, and composer share these values so the layering reads as one
    // surface rather than three differently lit panes.
    let card_shadow = Shadow {
        dx: 0,
        dy: 2,
        blur: 4,
        color: Rgba::new(0, 0, 0, 170),
    };
    let card_ambient_shadow = Shadow {
        dx: 0,
        dy: 10,
        blur: 24,
        color: Rgba::new(0, 0, 0, 65),
    };
    if layout.top_rail.width > 0 && layout.top_rail.height > 0 {
        // The rail's light box: the bar, the desk above it, and the quiet
        // gutter below it, stopping at the main card's top edge. A one-row
        // bar has no room to fade its own shadow, so the gutter gives the
        // light somewhere to fall without streaking down the transcript.
        let rail_light = Rect::new(
            area.x,
            area.y,
            area.width,
            layout.main.y.saturating_sub(area.y),
        );
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_TOP_KEY),
            rect: layout.top_rail,
            z: -5,
            radius_px: 5,
            inset_px: 1,
            bleed_x: 1,
            bleed_y: 1,
            fill: palette.elevated,
            gradient: Some(palette.fill),
            border: palette.border,
            border_gradient: Some(palette.border_bottom),
            shadow: Some(Shadow {
                dx: 0,
                dy: 1,
                blur: 2,
                color: palette.shadow,
            }),
            ambient_shadow: Some(Shadow {
                dx: 0,
                dy: 4,
                blur: 10,
                color: Rgba::new(0, 0, 0, 40),
            }),
            glow: None,
            clip: Some(rail_light),
            glow_clip: None,
            rim: Some(palette.rim),
        });
        // The active and hovered pills use the full tab hitbox and share the
        // rail's light box: their glow and shadow may light the bar and fade
        // into the gutter, but can never paint into the main card below.
        let pill_rect = |tab: Rect| -> Option<Rect> {
            let left = tab.x.saturating_sub(1).max(layout.top_rail.x);
            let right = tab.right().saturating_add(1).min(layout.top_rail.right());
            let height = tab.height.min(layout.top_rail.height).max(1);
            let rect = Rect::new(left, layout.top_rail.y, right.saturating_sub(left), height);
            (rect.width > 0 && rect.height > 0).then_some(rect)
        };
        // Hover is the next neutral surface step (the same `CURSOR_LINE` step
        // text mode uses), not an accent tint. Keeping it on the ladder makes
        // "lifted" read consistently in both chrome languages.
        let hover_fill =
            Rgba::from_color(theme::CURSOR_LINE).unwrap_or(Rgba::new(0x16, 0x1e, 0x2a, 255));
        if let Some(rect) = hints.active_tab.and_then(pill_rect) {
            surfaces.push(rail_pill(
                CHROME_ACTIVE_TAB_KEY,
                rect,
                rail_light,
                pill_style(
                    tint(palette.elevated, palette.accent, 0.18),
                    tint(palette.elevated, palette.fill_deep, 0.45),
                    accent(75),
                    accent(30),
                    accent(110),
                    None,
                ),
            ));
        }
        if hints.hovered_tab != hints.active_tab {
            if let Some(rect) = hints.hovered_tab.and_then(pill_rect) {
                surfaces.push(rail_pill(
                    CHROME_HOVER_TAB_KEY,
                    rect,
                    rail_light,
                    pill_style(
                        hover_fill,
                        tint(hover_fill, palette.fill_deep, 0.35),
                        accent(45),
                        accent(24),
                        accent(90),
                        None,
                    ),
                ));
            }
        }
    }
    if layout.main.width > 0 && layout.main.height > 0 {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_MAIN_KEY),
            rect: layout.main,
            // Behind the rail, trust rail, and composer. Those cards are
            // adjacent to the main window, so their opaque bodies must paint
            // over its shadow bleed instead of letting it streak into their
            // padding (most visibly into the composer's top edge).
            z: -6,
            radius_px: 10,
            inset_px: 2,
            bleed_x: 2,
            bleed_y: 1,
            fill: palette.fill,
            gradient: Some(palette.fill_deep),
            border: palette.border,
            border_gradient: Some(palette.border_bottom),
            shadow: Some(card_shadow),
            ambient_shadow: Some(card_ambient_shadow),
            // The main card emits no light: no shell card does.
            glow: None,
            // The rail above and composer below are adjacent opaque cards.
            // Their z-order covers the main bleed, but the clip still stops the
            // shadow above the composer so it fades into the gutter instead of
            // streaking into the composer's padding.
            clip: Some(Rect::new(
                area.x,
                area.y,
                area.width,
                layout
                    .queue_chip
                    .y
                    .saturating_sub(area.y)
                    .max(layout.main.height),
            )),
            glow_clip: None,
            rim: Some(palette.rim),
        });
    }
    if layout.trust.width > 0 && layout.trust.height > 0 {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_TRUST_KEY),
            rect: layout.trust,
            z: -5,
            radius_px: 10,
            inset_px: 3,
            bleed_x: 2,
            bleed_y: 1,
            fill: palette.fill,
            gradient: Some(palette.fill_deep),
            border: palette.border,
            border_gradient: Some(palette.border_bottom),
            shadow: Some(card_shadow),
            ambient_shadow: Some(card_ambient_shadow),
            glow: None,
            clip: None,
            glow_clip: None,
            rim: Some(palette.rim),
        });
    }
    // Trust-rail micro-cards: one rounded surface per section, a step above the
    // outer rail and clipped to it so their small shadows never spill into the
    // transcript gutter.
    for card in hints.rail_cards {
        if card.rect.width == 0 || card.rect.height == 0 {
            continue;
        }
        let accent = card.accent;
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(card.key),
            rect: card.rect,
            z: -4,
            radius_px: 8,
            inset_px: 1,
            bleed_x: 1,
            bleed_y: 1,
            fill: palette.elevated,
            gradient: Some(palette.fill),
            border: Rgba::new(accent.r, accent.g, accent.b, 90),
            border_gradient: Some(Rgba::new(accent.r, accent.g, accent.b, 34)),
            shadow: Some(Shadow {
                dx: 0,
                dy: 1,
                blur: 3,
                color: Rgba::new(0, 0, 0, 120),
            }),
            ambient_shadow: None,
            glow: None,
            clip: Some(layout.trust),
            glow_clip: None,
            rim: Some(palette.rim),
        });
    }
    if layout.composer_input.width > 0 && layout.composer_input.height > 0 {
        // Focus is carried by a single accent rim ramp, never a halo: the
        // composer is one of the shell's cards and shares their surface and
        // lighting, so only the top rim acknowledges input.
        let rim_alpha = match (hints.composer_focused, hints.composer_busy) {
            (true, true) => 200,
            (true, false) => 140,
            (false, _) => 90,
        };
        let clip_top = if layout.main.height > 0 {
            layout.main.bottom()
        } else {
            area.y
        };
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_COMPOSER_KEY),
            rect: layout.composer_input,
            z: -5,
            radius_px: 8,
            inset_px: 2,
            bleed_x: 2,
            bleed_y: 1,
            fill: palette.fill,
            gradient: Some(palette.fill_deep),
            border: palette.border,
            border_gradient: Some(palette.border_bottom),
            shadow: Some(card_shadow),
            ambient_shadow: Some(card_ambient_shadow),
            glow: None,
            // The gutter between the main card and the composer belongs to
            // both cards' shadows. Let the composer's contact/ambient shadow
            // fade upward into it, but stop at the main card's bottom edge so
            // it never streaks down the transcript.
            clip: Some(Rect::new(
                area.x,
                clip_top,
                area.width,
                area.bottom().saturating_sub(clip_top),
            )),
            glow_clip: None,
            rim: Some(accent(rim_alpha)),
        });
    }

    ChromeSpec {
        viewport: area,
        surfaces,
    }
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
            bleed_x: 0,
            bleed_y: 0,
            fill: palette.dim,
            gradient: Some(Rgba::new(
                palette.dim.r,
                palette.dim.g,
                palette.dim.b,
                palette.dim.a.saturating_add(20),
            )),
            border: Rgba::new(0, 0, 0, 0),
            border_gradient: None,
            shadow: None,
            ambient_shadow: None,
            glow: None,
            clip: None,
            glow_clip: None,
            rim: None,
        });
    }
    if card.width > 0 && card.height > 0 {
        surfaces.push(ChromeSurface {
            key: GraphicKey::new(CHROME_OVERLAY_CARD_KEY),
            rect: card,
            z: -20,
            radius_px: 12,
            inset_px: 3,
            bleed_x: 2,
            bleed_y: 2,
            fill: palette.elevated,
            gradient: Some(palette.fill),
            border: Rgba::new(
                palette.accent.r,
                palette.accent.g,
                palette.accent.b,
                palette.border.a,
            ),
            border_gradient: Some(palette.border_bottom),
            shadow: Some(Shadow {
                dx: 0,
                dy: 2,
                blur: 4,
                color: palette.shadow,
            }),
            ambient_shadow: Some(Shadow {
                dx: 0,
                dy: 10,
                blur: 24,
                color: Rgba::new(0, 0, 0, 70),
            }),
            // Overlays read as lit glass above the dimmed shell.
            glow: Some(Glow {
                color: Rgba::new(palette.accent.r, palette.accent.g, palette.accent.b, 48),
                blur: 26,
            }),
            clip: None,
            glow_clip: None,
            rim: Some(Rgba::new(
                palette.accent.r,
                palette.accent.g,
                palette.accent.b,
                170,
            )),
        });
    }
    ChromeSpec {
        viewport: frame_area,
        surfaces,
    }
}

/// The union of every non-empty shell rectangle.
///
/// This is the fallback backdrop when a caller did not populate
/// [`LayoutAreas::viewport`]. Real frames always use the full viewport so the
/// horizontal desk margin is included.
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

/// Renders one surface to PNG bytes using the `image` crate.
///
/// The canvas includes the surface's shadow bleed so the soft edges have room
/// to fade instead of being clipped by the card rectangle.
pub fn render_chrome_png(surface: &ChromeSurface, cell: CellSize) -> Vec<u8> {
    let canvas = Rect::new(
        surface.rect.x.saturating_sub(surface.bleed_x),
        surface.rect.y.saturating_sub(surface.bleed_y),
        surface
            .rect
            .width
            .saturating_add(surface.bleed_x.saturating_mul(2)),
        surface
            .rect
            .height
            .saturating_add(surface.bleed_y.saturating_mul(2)),
    );
    render_chrome_png_in(surface, canvas, cell)
}

/// Renders one surface into `canvas` (which must contain its card rectangle).
pub fn render_chrome_png_in(surface: &ChromeSurface, canvas: Rect, cell: CellSize) -> Vec<u8> {
    let width = u32::from(canvas.width).saturating_mul(u32::from(cell.width));
    let height = u32::from(canvas.height).saturating_mul(u32::from(cell.height));
    if width == 0 || height == 0 || cell.width == 0 || cell.height == 0 {
        return Vec::new();
    }

    let mut image = image::RgbaImage::from_pixel(width, height, image::Rgba([0, 0, 0, 0]));
    let inset = f32::from(
        surface
            .inset_px
            .min(surface.rect.width)
            .min(surface.rect.height),
    );
    let body_left =
        f32::from(surface.rect.x.saturating_sub(canvas.x)) * f32::from(cell.width) + inset;
    let body_top =
        f32::from(surface.rect.y.saturating_sub(canvas.y)) * f32::from(cell.height) + inset;
    let body_width = f32::from(surface.rect.width) * f32::from(cell.width) - inset * 2.0;
    let body_height = f32::from(surface.rect.height) * f32::from(cell.height) - inset * 2.0;
    if body_width <= 0.0 || body_height <= 0.0 {
        return Vec::new();
    }
    let radius = f32::from(surface.radius_px)
        .min(body_width / 2.0)
        .min(body_height / 2.0)
        .max(0.0);

    // A glow radiates outwards from the same rounded outline, so paint it
    // before the shadows that are allowed to darken its outer edge.
    if let Some(glow) = surface.glow {
        let blur = f32::from(glow.blur).max(0.5);
        // The glow is only drawn outside the card body, so its natural reach
        // is bounded by the canvas. When the blur is wider than the bleed the
        // halo would otherwise stop dead at the canvas edge and read as a
        // flat, boxy band in the narrow gutter between adjacent cards (the
        // landing-page halo did exactly that beside the trust rail). Fade the
        // halo to nothing over whatever room the canvas actually has.
        let canvas_right = f32::from(canvas.width) * f32::from(cell.width);
        let canvas_bottom = f32::from(canvas.height) * f32::from(cell.height);
        let left_room = body_left;
        let right_room = (canvas_right - (body_left + body_width)).max(0.0);
        let top_room = body_top;
        let bottom_room = (canvas_bottom - (body_top + body_height)).max(0.0);
        let edge_fade = |distance: f32, room: f32| -> f32 {
            if room <= 0.0 || room >= blur {
                1.0
            } else {
                (distance / room).clamp(0.0, 1.0)
            }
        };
        // A glow may be held back from an adjacent region without shrinking
        // the canvas: the composer keeps its four-sided shadow but its halo
        // starts at its own top edge.
        let glow_bounds = surface.glow_clip.map(|clip| {
            (
                f32::from(clip.x.saturating_sub(canvas.x)) * f32::from(cell.width),
                f32::from(clip.y.saturating_sub(canvas.y)) * f32::from(cell.height),
                f32::from(clip.right().saturating_sub(canvas.x)) * f32::from(cell.width),
                f32::from(clip.bottom().saturating_sub(canvas.y)) * f32::from(cell.height),
            )
        });
        for y in 0..height {
            for x in 0..width {
                if let Some((left, top, right, bottom)) = glow_bounds {
                    let center_x = x as f32 + 0.5;
                    let center_y = y as f32 + 0.5;
                    if center_x < left || center_x >= right || center_y < top || center_y >= bottom
                    {
                        continue;
                    }
                }
                let body_coverage = rounded_rect_coverage(
                    x as f32,
                    y as f32,
                    body_left,
                    body_top,
                    body_width,
                    body_height,
                    radius,
                );
                if body_coverage >= 1.0 {
                    continue;
                }
                let distance = rounded_rect_sdf(
                    x as f32,
                    y as f32,
                    body_left,
                    body_top,
                    body_width,
                    body_height,
                    radius,
                );
                let falloff = (1.0 - distance / blur).clamp(0.0, 1.0);
                // Squaring the falloff keeps the halo concentrated at the
                // edge instead of washing the whole card background.
                let center_x = x as f32 + 0.5;
                let center_y = y as f32 + 0.5;
                let canvas_fade = edge_fade(center_x, left_room)
                    .min(edge_fade(canvas_right - center_x, right_room))
                    .min(edge_fade(center_y, top_room))
                    .min(edge_fade(canvas_bottom - center_y, bottom_room));
                let coverage = falloff * falloff * (1.0 - body_coverage) * canvas_fade;
                if coverage <= 0.0 {
                    continue;
                }
                let alpha = (f32::from(glow.color.a) * coverage).round() as u8;
                blend_pixel(
                    &mut image,
                    x,
                    y,
                    image::Rgba([glow.color.r, glow.color.g, glow.color.b, alpha]),
                );
            }
        }
    }

    // Ambient first, then the tight contact shadow on top of it.
    for shadow in [surface.ambient_shadow, surface.shadow]
        .into_iter()
        .flatten()
    {
        let blur = f32::from(shadow.blur).max(0.5);
        for y in 0..height {
            for x in 0..width {
                // A drop shadow only exists outside its shape. Without this,
                // a surface with a partially transparent fill would paint its
                // shadow across its whole interior, tinting whatever sits
                // behind it.
                let body_coverage = rounded_rect_coverage(
                    x as f32,
                    y as f32,
                    body_left,
                    body_top,
                    body_width,
                    body_height,
                    radius,
                );
                if body_coverage >= 1.0 {
                    continue;
                }
                let px = x as f32 - shadow.dx as f32;
                let py = y as f32 - shadow.dy as f32;
                let distance =
                    rounded_rect_sdf(px, py, body_left, body_top, body_width, body_height, radius);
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
        let t = ((y as f32 - body_top) / body_height.max(1.0)).clamp(0.0, 1.0);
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
            let coverage = rounded_rect_coverage(
                x as f32,
                y as f32,
                body_left,
                body_top,
                body_width,
                body_height,
                radius,
            );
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
        let t = ((y as f32 - body_top) / body_height.max(1.0)).clamp(0.0, 1.0);
        let border = match surface.border_gradient {
            Some(bottom) => {
                let lerp = |top: u8, end: u8| -> u8 {
                    (f32::from(top) + (f32::from(end) - f32::from(top)) * t)
                        .round()
                        .clamp(0.0, 255.0) as u8
                };
                Rgba::new(
                    lerp(surface.border.r, bottom.r),
                    lerp(surface.border.g, bottom.g),
                    lerp(surface.border.b, bottom.b),
                    lerp(surface.border.a, bottom.a),
                )
            }
            None => surface.border,
        };
        for x in 0..width {
            let outer = rounded_rect_coverage(
                x as f32,
                y as f32,
                body_left,
                body_top,
                body_width,
                body_height,
                radius,
            );
            let inner = rounded_rect_coverage(
                x as f32,
                y as f32,
                body_left + border_width,
                body_top + border_width,
                body_width - border_width * 2.0,
                body_height - border_width * 2.0,
                (radius - border_width).max(0.0),
            );
            let coverage = (outer - inner).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }
            let alpha = (f32::from(border.a) * coverage).round() as u8;
            blend_pixel(
                &mut image,
                x,
                y,
                image::Rgba([border.r, border.g, border.b, alpha]),
            );
        }
    }

    if let Some(rim) = surface.rim {
        // A one-pixel accent line along the top border arc. It replaces the
        // old focus glow as the only colour cue on an otherwise static card.
        for y in 0..height {
            if y as f32 >= body_top + 1.0 {
                break;
            }
            for x in 0..width {
                let outer = rounded_rect_coverage(
                    x as f32,
                    y as f32,
                    body_left,
                    body_top,
                    body_width,
                    body_height,
                    radius,
                );
                let inner = rounded_rect_coverage(
                    x as f32,
                    y as f32,
                    body_left + border_width,
                    body_top + border_width,
                    body_width - border_width * 2.0,
                    body_height - border_width * 2.0,
                    (radius - border_width).max(0.0),
                );
                let coverage = (outer - inner).clamp(0.0, 1.0);
                if coverage <= 0.0 {
                    continue;
                }
                let alpha = (f32::from(rim.a) * coverage).round() as u8;
                blend_pixel(&mut image, x, y, image::Rgba([rim.r, rim.g, rim.b, alpha]));
            }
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

/// Signed distance to a rounded rectangle whose top-left corner is
/// `(left, top)`.
fn rounded_rect_sdf(
    x: f32,
    y: f32,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    radius: f32,
) -> f32 {
    let half_w = width / 2.0;
    let half_h = height / 2.0;
    let px = (x - left - half_w).abs() - (half_w - radius);
    let py = (y - top - half_h).abs() - (half_h - radius);
    let outside = (px.max(0.0).powi(2) + py.max(0.0).powi(2)).sqrt();
    let inside = px.max(py).min(0.0);
    outside + inside - radius
}

/// Antialiased coverage for a rounded rectangle.
fn rounded_rect_coverage(
    x: f32,
    y: f32,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    radius: f32,
) -> f32 {
    if width <= 0.0 || height <= 0.0 {
        return 0.0;
    }
    // Equivalent to `0.5 - rounded_rect_sdf x+0.5, y+0.5`, with the common
    // interior/outside cases resolved without a square root. Most pixels of a
    // card are strictly inside or outside, and this runs several times per
    // pixel while rasterizing.
    let half_w = width / 2.0;
    let half_h = height / 2.0;
    let cx = x + 0.5 - left - half_w;
    let cy = y + 0.5 - top - half_h;
    let px = cx.abs() - (half_w - radius);
    let py = cy.abs() - (half_h - radius);
    let sdf = match (px > 0.0, py > 0.0) {
        (false, false) => px.max(py) - radius,
        (true, false) => px - radius,
        (false, true) => py - radius,
        (true, true) => {
            let outside = (px * px + py * py).sqrt();
            if outside - radius >= 0.5 {
                return 0.0;
            }
            outside - radius
        }
    };
    if sdf <= -0.5 {
        1.0
    } else if sdf >= 0.5 {
        0.0
    } else {
        0.5 - sdf
    }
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

/// Whether two specs share the same surface geometry.
///
/// An unchanged layout keeps the cards alive so their image ids are reused; a
/// resize or an overlay swap changes the geometry and clears immediately.
fn same_base_geometry(left: &ChromeSpec, right: &ChromeSpec) -> bool {
    // The active and hovered pills follow the rail selection/pointer, so their
    // rectangles move without a resize. Treat them as content: a tab switch or
    // hover must not invalidate and retransmit every other chrome surface.
    let base = |spec: &ChromeSpec| {
        spec.surfaces
            .iter()
            .filter(|surface| {
                surface.key.0 != CHROME_ACTIVE_TAB_KEY && surface.key.0 != CHROME_HOVER_TAB_KEY
            })
            .map(|surface| (surface.key.clone(), surface.rect))
            .collect::<BTreeMap<_, _>>()
    };
    base(left) == base(right)
}

/// One rendered PNG plus the inputs that produced it.
#[derive(Debug)]
struct RenderedSurface {
    surface: ChromeSurface,
    canvas: Rect,
    cell: CellSize,
    png: Vec<u8>,
}

impl RenderedSurface {
    fn matches(&self, surface: &ChromeSurface, canvas: Rect, cell: CellSize) -> bool {
        self.cell == cell && self.canvas == canvas && self.surface == *surface
    }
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
    /// The rail rectangle the face was fitted into, for post-clear restores.
    face_rect: Option<Rect>,
    rendered: BTreeMap<GraphicKey, RenderedSurface>,
}

impl Default for ChromeController {
    fn default() -> Self {
        Self::new(DEFAULT_BUDGET_BYTES)
    }
}

impl ChromeController {
    pub fn new(budget_bytes: usize) -> Self {
        Self::with_allocator(budget_bytes, ImageIdAllocator::new())
    }

    pub fn with_allocator(budget_bytes: usize, ids: ImageIdAllocator) -> Self {
        Self {
            layer: GraphicsLayer::with_allocator(budget_bytes, ids),
            applied: None,
            pending: None,
            pending_frames: 0,
            cell: DEFAULT_CELL_SIZE,
            face_key: None,
            face_rect: None,
            rendered: BTreeMap::new(),
        }
    }

    /// The underlying graphics layer (for diagnostics/tests).
    pub fn layer_mut(&mut self) -> &mut GraphicsLayer {
        &mut self.layer
    }

    /// The underlying graphics layer (read-only).
    pub fn layer(&self) -> &GraphicsLayer {
        &self.layer
    }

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
            self.rendered.clear();
        }
    }

    /// Requests the desired chrome for this frame.
    ///
    /// `TextOnly` (including unusable capabilities) removes every placement
    /// immediately. A changed spec is held for [`DEBOUNCE_FRAMES`] stable
    /// frames before the PNG is regenerated, so a drag-resize never paints
    /// stretched chrome.
    pub fn update(&mut self, spec: Option<ChromeSpec>, pixel_mode: PixelMode) {
        if !pixel_mode.is_active() {
            self.hide();
            return;
        }
        let Some(spec) = spec else {
            self.hide();
            return;
        };

        if self.pending.as_ref() != Some(&spec) {
            // A new target. Unchanged geometry keeps the current cards alive
            // so their image ids and cache entries survive; a resize or
            // overlay swap clears the old (now misaligned) chrome right away.
            // Either way the new plan waits for the size to settle before
            // spending pixels on it.
            let previous = self.pending.as_ref().or(self.applied.as_ref());
            let geometry_changed = previous
                .map(|previous| !same_base_geometry(previous, &spec))
                .unwrap_or(true);
            if geometry_changed {
                // Only surfaces whose placement actually moved are removed
                // immediately; unchanged surfaces stay on screen and keep
                // their cached image ids for the applied plan.
                let face = GraphicKey::new(CHROME_FACE_KEY);
                let desired: BTreeMap<&str, GraphicsPlacement> = spec
                    .surfaces
                    .iter()
                    .map(|surface| {
                        (
                            surface.key.0.as_str(),
                            surface
                                .mode_for(surface.canvas_rect(spec.viewport))
                                .to_graphics(),
                        )
                    })
                    .collect();
                self.layer.retain_placements(|placement| {
                    placement.key == face
                        || desired
                            .get(placement.key.0.as_str())
                            .is_some_and(|mode| *mode == placement.mode.to_graphics())
                });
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
    /// placement sits at `z = -3` so ordinary cells still own text, and a
    /// `TextOnly` mode removes any previous face so the text placeholder
    /// remains the fallback.
    ///
    /// `rect` is the rail rows reserved for the portrait, not the image size:
    /// the image is fitted inside it with its aspect ratio intact and centred,
    /// so a wide rail never stretches the face across the full width.
    pub fn update_face(&mut self, rect: Option<Rect>, pixel_mode: PixelMode) {
        let key = GraphicKey::new(CHROME_FACE_KEY);
        match rect {
            Some(rect) if pixel_mode.is_active() && rect.width > 0 && rect.height > 0 => {
                let (w, h) = fit_cells(
                    assets::FACE_WIDTH,
                    assets::FACE_HEIGHT,
                    rect.width,
                    rect.height,
                    self.cell,
                );
                let w = w.min(rect.width);
                let h = h.min(rect.height);
                let mode = PlacementMode::Absolute {
                    x: rect.x.saturating_add(rect.width.saturating_sub(w) / 2),
                    y: rect.y.saturating_add(rect.height.saturating_sub(h) / 2),
                    w,
                    h,
                };
                self.layer.place(key, -3, mode, assets::face_png_bytes());
                self.face_key = Some(GraphicKey::new(CHROME_FACE_KEY));
                self.face_rect = Some(rect);
            }
            _ => {
                if self.face_key.take().is_some() {
                    self.layer.remove(&key);
                }
                self.face_rect = None;
            }
        }
    }

    /// Restores the shell after the terminal cleared the screen.
    ///
    /// A full-screen clear frees the terminal's image data, so every
    /// placement is re-placed with a fresh id and its PNG retransmitted from
    /// the rendered cache. Filtering on "geometry did not change" would drop
    /// exactly the surfaces the clear removed and nothing else re-places
    /// (the debounced apply emits no `Place` for unchanged geometry), so
    /// every placement is restored.
    ///
    /// The face's PNG is a constant asset, so revalidation restores it from
    /// the fitted rectangle `update_face` last used.
    pub fn revalidate(&mut self) {
        let rendered = std::mem::take(&mut self.rendered);
        let face_rect = self.face_rect;
        self.layer.revalidate_with(|key| {
            if key.0 == CHROME_FACE_KEY {
                return face_rect
                    .filter(|rect| rect.width > 0 && rect.height > 0)
                    .map(|_| assets::face_png_bytes().to_vec());
            }
            rendered.get(key).map(|entry| entry.png.clone())
        });
        self.rendered = rendered;
    }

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
            let canvas = surface.canvas_rect(spec.viewport);
            let needs_render = self
                .rendered
                .get(&surface.key)
                .is_none_or(|entry| !entry.matches(surface, canvas, self.cell));
            if needs_render {
                let png = render_chrome_png_in(surface, canvas, self.cell);
                if png.is_empty() {
                    self.rendered.remove(&surface.key);
                    continue;
                }
                self.rendered.insert(
                    surface.key.clone(),
                    RenderedSurface {
                        surface: surface.clone(),
                        canvas,
                        cell: self.cell,
                        png,
                    },
                );
            }
            let png = &self.rendered[&surface.key].png;
            visible.insert(surface.key.clone());
            self.layer.place(
                surface.key.clone(),
                surface.z,
                surface.mode_for(canvas),
                png,
            );
        }
        // The face is placed by `update_face` after the chrome plan, but the
        // plan application must not cull it or drop its cached transmission.
        if let Some(face) = &self.face_key {
            visible.insert(face.clone());
        }
        self.layer.retain_keys(&visible);
        self.layer.retain_cached(&visible);
        self.rendered.retain(|key, _| visible.contains(key));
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
        self.rendered.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::effects::{
        active_test_pixel_mode as active_mode, text_test_pixel_mode as text_mode, Capabilities,
        RecordingSink,
    };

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
        crate::tui::effects::sequence_for(
            &Effect::Graphics(effect.clone()),
            &graphical_caps(),
            active_mode(),
        )
        .unwrap_or_default()
    }

    fn spec(width: u16, height: u16) -> ChromeSpec {
        ChromeSpec {
            viewport: Rect::new(0, 0, 120, 40),
            surfaces: vec![ChromeSurface {
                key: key(CHROME_TRUST_KEY),
                rect: Rect::new(80, 1, width, height),
                z: -1,
                radius_px: 10,
                inset_px: 3,
                bleed_x: 2,
                bleed_y: 1,
                fill: Rgba::new(10, 20, 30, 255),
                gradient: None,
                border: Rgba::new(40, 50, 60, 255),
                border_gradient: None,
                shadow: Some(Shadow {
                    dx: 2,
                    dy: 3,
                    blur: 6,
                    color: Rgba::new(0, 0, 0, 150),
                }),
                ambient_shadow: None,
                glow: None,
                clip: None,
                glow_clip: None,
                rim: None,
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
    fn layers_sharing_an_allocator_allocate_disjoint_image_ids() {
        let ids = ImageIdAllocator::new();
        let mut chrome = GraphicsLayer::with_allocator(DEFAULT_BUDGET_BYTES, ids.clone());
        let mut inline = GraphicsLayer::with_allocator(DEFAULT_BUDGET_BYTES, ids.clone());

        let chrome_id = chrome
            .place(key(CHROME_TRUST_KEY), -1, absolute(0, 0, 4, 2), b"chrome")
            .id;
        let inline_id = inline
            .place(key("img:one@4x2"), 0, absolute(0, 10, 4, 2), b"inline")
            .id;
        assert_ne!(
            chrome_id, inline_id,
            "chrome and inline images must never share a terminal image id"
        );

        // Deleting one layer's asset must not let the shared allocator hand the
        // same id to the other layer.
        chrome.remove(&key(CHROME_TRUST_KEY));
        let next_inline = inline
            .place(key("img:two@4x2"), 0, absolute(0, 12, 4, 2), b"inline two")
            .id;
        assert_ne!(next_inline, inline_id);
        assert_ne!(next_inline, chrome_id);

        let next_chrome = chrome
            .place(
                key(CHROME_BACKDROP_KEY),
                -10,
                absolute(0, 0, 4, 2),
                b"backdrop",
            )
            .id;
        assert_ne!(next_chrome, chrome_id);
        assert_ne!(next_chrome, inline_id);
        assert_ne!(next_chrome, next_inline);
    }

    #[test]
    fn revalidate_replaces_every_survivor_with_a_fresh_id_and_retransmits() {
        let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
        let main = layer
            .place(key(CHROME_MAIN_KEY), -6, absolute(0, 4, 20, 10), b"main")
            .clone();
        let top = layer
            .place(key(CHROME_TOP_KEY), -5, absolute(0, 0, 20, 4), b"top")
            .clone();
        layer.take_effects();

        // A full-screen clear frees the terminal's image data, so every id
        // the layer cached is dead. Revalidation must retransmit each PNG
        // under a fresh id and re-place it, in back-to-front order.
        layer.revalidate_with(|key| match key.0.as_str() {
            CHROME_MAIN_KEY => Some(b"main".to_vec()),
            CHROME_TOP_KEY => Some(b"top".to_vec()),
            _ => None,
        });
        let effects = layer.take_effects();

        let transmits: Vec<u32> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Graphics(GraphicsEffect::Transmit { id, .. }) => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(
            transmits.len(),
            2,
            "every survivor retransmits its bytes: {effects:?}"
        );
        let places: Vec<(u32, i32, GraphicsPlacement)> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Graphics(GraphicsEffect::Place { id, z, mode }) => Some((*id, *z, *mode)),
                _ => None,
            })
            .collect();
        assert_eq!(places.len(), 2, "every survivor is re-placed: {effects:?}");
        assert_eq!(places[0].1, -6, "the back card is placed first");
        assert_eq!(places[1].1, -5);
        assert_ne!(places[0].0, main.id.0, "the dead id is not reused");
        assert_ne!(places[1].0, top.id.0, "the dead id is not reused");
        assert_eq!(
            transmits,
            vec![places[0].0, places[1].0],
            "each fresh id carries its own transmission"
        );
        assert_eq!(layer.placement_count(), 2, "revalidation loses no state");
        assert!(layer.take_effects().is_empty(), "effects are drained");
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
        let joined =
            crate::tui::effects::sequence_for(&effect, &graphical_caps(), active_mode()).unwrap();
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
        let sequence =
            crate::tui::effects::sequence_for(&effect, &graphical_caps(), active_mode()).unwrap();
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
        let sequence =
            crate::tui::effects::sequence_for(&effect, &graphical_caps(), active_mode()).unwrap();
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
            crate::tui::effects::sequence_for(&delete, &graphical_caps(), active_mode()).as_deref(),
            Some("\x1b_Ga=d,d=i,i=9,q=2\x1b\\")
        );
    }

    #[test]
    fn face_placement_uses_the_shared_layer_and_falls_back_to_text() {
        let mut controller = ChromeController::default();
        let rect = Rect::new(80, 2, 20, 8);

        controller.update_face(Some(rect), text_mode());
        assert!(
            controller.take_effects().is_empty(),
            "text-only terminals never plan a pixel face"
        );
        assert!(controller
            .layer()
            .placements()
            .all(|placement| placement.key.0 != CHROME_FACE_KEY));

        controller.update_face(Some(rect), active_mode());
        let face = controller
            .layer()
            .placements()
            .find(|placement| placement.key.0 == CHROME_FACE_KEY)
            .cloned()
            .expect("graphical profile places the face");
        let (w, h) = fit_cells(
            crate::assets::FACE_WIDTH,
            crate::assets::FACE_HEIGHT,
            rect.width,
            rect.height,
            DEFAULT_CELL_SIZE,
        );
        assert_eq!(
            face.mode,
            PlacementMode::Absolute {
                x: rect.x + (rect.width - w) / 2,
                y: rect.y + (rect.height - h) / 2,
                w,
                h,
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
        controller.update_face(Some(rect), active_mode());
        assert!(controller.take_effects().is_empty());

        // Losing graphics removes the placement; the text fallback takes over.
        controller.update_face(None, active_mode());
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
    fn face_placement_fits_the_portrait_without_stretching_it() {
        let mut controller = ChromeController::default();
        // A wide, short reservation was the stretched case: the old code
        // filled it edge to edge, distorting the portrait horizontally.
        let rect = Rect::new(80, 2, 24, 8);
        controller.update_face(Some(rect), active_mode());
        let face = controller
            .layer()
            .placements()
            .find(|placement| placement.key.0 == CHROME_FACE_KEY)
            .cloned()
            .expect("graphical profile places the face");
        let PlacementMode::Absolute { x, y, w, h } = face.mode else {
            panic!("face uses an absolute placement: {:?}", face.mode);
        };

        assert!(w < rect.width, "the face must not fill the rail width: {w}");
        assert_eq!(h, rect.height, "the portrait fills the reserved height");

        let image_aspect =
            f64::from(crate::assets::FACE_WIDTH) / f64::from(crate::assets::FACE_HEIGHT);
        let cell = DEFAULT_CELL_SIZE;
        let displayed_aspect =
            f64::from(w) * f64::from(cell.width) / (f64::from(h) * f64::from(cell.height));
        assert!(
            (displayed_aspect - image_aspect).abs() < 0.1,
            "cell rectangle keeps the portrait aspect: {displayed_aspect} vs {image_aspect}"
        );

        assert_eq!(x, rect.x + (rect.width - w) / 2, "centred horizontally");
        assert_eq!(y, rect.y + (rect.height - h) / 2, "centred vertically");
    }

    #[test]
    fn chrome_controller_consumes_resolved_pixel_mode() {
        let caps = graphical_caps();
        let active =
            crate::tui::effects::PixelMode::resolve(crate::config::GraphicsMode::Auto, &caps);
        let policy_off =
            crate::tui::effects::PixelMode::resolve(crate::config::GraphicsMode::Off, &caps);
        let rect = Rect::new(80, 2, 20, 8);

        let mut controller = ChromeController::default();
        controller.update(Some(spec(40, 20)), policy_off);
        controller.update(Some(spec(40, 20)), policy_off);
        controller.update_face(Some(rect), policy_off);
        assert_eq!(
            controller.layer().placement_count(),
            0,
            "resolved TextOnly suppresses chrome even on capable caps"
        );
        assert!(
            controller
                .layer()
                .placements()
                .all(|placement| placement.key.0 != CHROME_FACE_KEY),
            "resolved TextOnly suppresses the face even on capable caps"
        );

        controller.update(Some(spec(40, 20)), active);
        controller.update(Some(spec(40, 20)), active);
        controller.update_face(Some(rect), active);
        assert_eq!(controller.layer().placement_count(), 2);
        assert!(controller
            .layer()
            .placements()
            .any(|placement| placement.key.0 == CHROME_FACE_KEY));
    }

    #[test]
    fn chrome_controller_no_ops_when_graphics_are_unusable() {
        let mut controller = ChromeController::default();
        controller.update(Some(spec(40, 20)), text_mode());
        assert_eq!(controller.layer().placement_count(), 0);
        assert!(controller.take_effects().is_empty());

        controller.update(Some(spec(40, 20)), active_mode());
        assert_eq!(controller.layer().placement_count(), 0, "debounce");
        controller.update(Some(spec(40, 20)), active_mode());
        assert_eq!(controller.layer().placement_count(), 1);
        assert!(!controller.take_effects().is_empty());

        // Going text-only removes the placement without emitting pixel work
        // through the controller (the effects seam handles global cleanup).
        controller.update(Some(spec(40, 20)), text_mode());
        assert_eq!(controller.layer().placement_count(), 0);
    }

    #[test]
    fn chrome_controller_revalidates_every_placement_with_fresh_transmissions() {
        let mut controller = ChromeController::default();
        // Nothing placed yet: a clear has nothing to restore.
        controller.revalidate();
        assert!(controller.take_effects().is_empty());

        controller.update(Some(spec(40, 20)), active_mode());
        controller.update(Some(spec(40, 20)), active_mode());
        assert!(controller.is_applied());
        controller.take_effects();
        let applied: Vec<(i32, crate::tui::effects::GraphicsPlacement)> = controller
            .layer()
            .ordered_placements()
            .into_iter()
            .map(|placement| (placement.z, placement.mode.to_graphics()))
            .collect();

        // The screen was cleared and the clear freed the image data, so the
        // controller restores the plan with fresh ids and retransmitted PNGs.
        controller.revalidate();
        let effects = controller.take_effects();
        let places: Vec<(i32, crate::tui::effects::GraphicsPlacement)> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Graphics(GraphicsEffect::Place { z, mode, .. }) => Some((*z, *mode)),
                _ => None,
            })
            .collect();
        assert_eq!(places, applied, "the applied plan is re-placed");
        assert_eq!(
            places.len(),
            effects
                .iter()
                .filter(|effect| matches!(
                    effect,
                    Effect::Graphics(GraphicsEffect::Transmit { .. })
                ))
                .count(),
            "every restored surface retransmits its bytes"
        );

        // Once hidden there are no placements, so a clear re-places nothing.
        controller.update(None, active_mode());
        controller.take_effects();
        controller.revalidate();
        assert!(controller.take_effects().is_empty());
    }

    /// A full-screen clear is assumed to remove every image, so revalidation
    /// re-places every placement — including one whose rectangle the resize
    /// already replaced. Filtering on "still fits the viewport" would drop the
    /// surfaces the controller believes did not move, which is exactly what the
    /// resize clear removes from the terminal.
    #[test]
    fn chrome_controller_revalidates_a_plan_the_resize_made_stale() {
        let mut controller = ChromeController::default();
        controller.update(Some(spec(40, 20)), active_mode());
        controller.update(Some(spec(40, 20)), active_mode());
        assert!(controller.is_applied());
        controller.take_effects();

        // The card now overflows a resized viewport, yet the terminal lost it
        // in the clear, so it comes back at the rectangle it had — with a
        // fresh id and a retransmitted PNG, because the clear freed the data.
        controller.revalidate();
        let effects = controller.take_effects();
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Graphics(GraphicsEffect::Transmit { .. }))),
            "a stale rectangle retransmits after the clear: {effects:?}"
        );
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Graphics(GraphicsEffect::Place { .. }))),
            "a stale rectangle is still re-placed after the clear: {effects:?}"
        );
    }

    #[test]
    fn geometry_change_replaces_only_changed_surfaces_and_keeps_caches() {
        let mut controller = ChromeController::default();
        let palette = ChromePalette::brand();
        let first_layout = desk_layout(120, 40);
        let first = plan_shell_chrome_with(
            &first_layout,
            palette,
            ShellChromeHints {
                active_tab: Some(Rect::new(
                    first_layout.top_rail.x + 2,
                    first_layout.top_rail.y,
                    12,
                    1,
                )),
                ..ShellChromeHints::default()
            },
        );
        controller.update(Some(first.clone()), active_mode());
        controller.update(Some(first.clone()), active_mode());
        assert!(controller.is_applied());
        controller.take_effects();

        let id_of = |controller: &ChromeController, key: &str| {
            controller
                .layer()
                .placements()
                .find(|placement| placement.key.0 == key)
                .map(|placement| placement.id)
                .unwrap_or_else(|| panic!("missing placement {key}"))
        };
        let backdrop_id = id_of(&controller, CHROME_BACKDROP_KEY);
        let top_id = id_of(&controller, CHROME_TOP_KEY);
        let pill_id = id_of(&controller, CHROME_ACTIVE_TAB_KEY);
        let main_id = id_of(&controller, CHROME_MAIN_KEY);

        // Growing the composer shrinks the main card and moves the composer.
        let second_layout = crate::tui::layout_with_desk(Rect::new(0, 0, 120, 40), 4, 0, true);
        let second = plan_shell_chrome_with(
            &second_layout,
            palette,
            ShellChromeHints {
                active_tab: Some(Rect::new(
                    second_layout.top_rail.x + 2,
                    second_layout.top_rail.y,
                    12,
                    1,
                )),
                ..ShellChromeHints::default()
            },
        );
        controller.update(Some(second.clone()), active_mode());
        assert!(!controller.is_applied(), "the resized plan debounces");
        let invalidated = controller.take_effects();
        assert!(
            !invalidated.iter().any(|effect| match effect {
                Effect::Graphics(GraphicsEffect::Delete { id })
                | Effect::Graphics(GraphicsEffect::DeletePlacement { id }) => {
                    *id == backdrop_id.0 || *id == top_id.0 || *id == pill_id.0
                }
                _ => false,
            }),
            "unchanged surfaces are never removed: {invalidated:?}"
        );
        assert!(
            invalidated.iter().any(|effect| matches!(
                effect,
                Effect::Graphics(GraphicsEffect::DeletePlacement { id }) if *id == main_id.0
            )),
            "the changed main card is removed immediately: {invalidated:?}"
        );
        assert_eq!(id_of(&controller, CHROME_BACKDROP_KEY), backdrop_id);
        assert_eq!(id_of(&controller, CHROME_TOP_KEY), top_id);
        assert_eq!(id_of(&controller, CHROME_ACTIVE_TAB_KEY), pill_id);

        controller.update(Some(second.clone()), active_mode());
        assert!(controller.is_applied());
        let applied = controller.take_effects();
        assert_eq!(id_of(&controller, CHROME_BACKDROP_KEY), backdrop_id);
        assert_eq!(id_of(&controller, CHROME_TOP_KEY), top_id);
        assert_eq!(id_of(&controller, CHROME_ACTIVE_TAB_KEY), pill_id);
        assert_ne!(
            id_of(&controller, CHROME_MAIN_KEY),
            main_id,
            "the changed card gets fresh pixels"
        );
        let transmits = applied
            .iter()
            .filter(|effect| matches!(effect, Effect::Graphics(GraphicsEffect::Transmit { .. })))
            .count();
        assert_eq!(
            transmits, 3,
            "only main, trust, and composer retransmit: {applied:?}"
        );
    }

    #[test]
    fn chrome_controller_debounces_resizes_and_clears_on_hide() {
        let mut controller = ChromeController::default();
        controller.update(Some(spec(40, 20)), active_mode());
        controller.update(Some(spec(40, 20)), active_mode());
        assert!(controller.is_applied());
        let first = controller.take_effects();
        assert!(!first.is_empty());

        // A new size clears the old card immediately and waits.
        controller.update(Some(spec(42, 20)), active_mode());
        assert!(!controller.is_applied());
        let cleared = controller.take_effects();
        assert!(
            cleared.iter().all(
                |effect| matches!(effect, Effect::Graphics(g) if graphics_text(g).contains("a=d"))
            ),
            "{cleared:?}"
        );
        controller.update(Some(spec(42, 20)), active_mode());
        assert!(controller.is_applied());

        // Hiding (tab switch/overlay) removes every placement.
        controller.update(None, active_mode());
        assert_eq!(controller.layer().placement_count(), 0);
        assert!(!controller.take_effects().is_empty());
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

    /// The pixel-chrome layout: desk margin enabled, matching what a
    /// graphical terminal at this size renders.
    fn desk_layout(width: u16, height: u16) -> crate::tui::LayoutAreas {
        crate::tui::layout_with_desk(Rect::new(0, 0, width, height), 3, 0, true)
    }

    #[test]
    fn shell_plan_covers_every_surface_and_keeps_cards_behind_text() {
        let layout = desk_layout(120, 40);
        let spec = plan_shell_chrome(&layout, ChromePalette::brand());

        assert_eq!(
            keys(&spec),
            vec![
                CHROME_BACKDROP_KEY,
                CHROME_TOP_KEY,
                CHROME_MAIN_KEY,
                CHROME_TRUST_KEY,
                CHROME_COMPOSER_KEY,
            ]
        );
        assert_eq!(surface(&spec, CHROME_BACKDROP_KEY).rect, layout.viewport);
        assert_eq!(
            spec.viewport, layout.viewport,
            "shadows clip to the full viewport, desk margin included"
        );
        assert_eq!(surface(&spec, CHROME_TOP_KEY).rect, layout.top_rail);
        assert_eq!(surface(&spec, CHROME_MAIN_KEY).rect, layout.main);
        assert_eq!(surface(&spec, CHROME_TRUST_KEY).rect, layout.trust);
        assert_eq!(
            surface(&spec, CHROME_COMPOSER_KEY).rect,
            layout.composer_input
        );
        for surface in &spec.surfaces {
            assert!(surface.z < 0, "chrome sits behind text: {surface:?}");
        }
        let main_z = surface(&spec, CHROME_MAIN_KEY).z;
        for adjacent in [CHROME_TOP_KEY, CHROME_TRUST_KEY, CHROME_COMPOSER_KEY] {
            assert!(
                surface(&spec, adjacent).z > main_z,
                "{adjacent} must paint over the main window's shadow bleed"
            );
        }
        assert!(surface(&spec, CHROME_BACKDROP_KEY).gradient.is_some());
        assert!(surface(&spec, CHROME_TRUST_KEY).shadow.is_some());
        assert!(
            surface(&spec, CHROME_MAIN_KEY).border_gradient.is_some(),
            "card borders carry the static brand gradient"
        );
        assert!(
            surface(&spec, CHROME_MAIN_KEY).ambient_shadow.is_some(),
            "cards carry a soft ambient shadow"
        );
        assert!(
            surface(&spec, CHROME_MAIN_KEY).bleed_x > 0,
            "cards reserve pixels for the shadow bleed"
        );
        assert!(
            surface(&spec, CHROME_COMPOSER_KEY).rim.is_some(),
            "the composer carries the single accent rim"
        );
    }

    #[test]
    fn every_card_carries_a_one_pixel_top_rim() {
        let layout = desk_layout(120, 40);
        let palette = ChromePalette::brand();
        let cards = vec![RailCard {
            key: "rail:posture",
            rect: Rect::new(
                layout.trust.x + 1,
                layout.trust.y + 1,
                layout.trust.width - 2,
                4,
            ),
            accent: Rgba::from_color(theme::HEALTHY).unwrap(),
        }];
        let spec = plan_shell_chrome_with(
            &layout,
            palette,
            ShellChromeHints {
                rail_cards: cards,
                ..ShellChromeHints::default()
            },
        );
        for key in [
            CHROME_TOP_KEY,
            CHROME_MAIN_KEY,
            CHROME_TRUST_KEY,
            "rail:posture",
        ] {
            let card = surface(&spec, key);
            assert_eq!(
                card.rim,
                Some(palette.rim),
                "{key} carries the steel top rim"
            );
        }
        assert!(
            surface(&spec, CHROME_COMPOSER_KEY).rim.is_some(),
            "the composer keeps its accent rim"
        );
        assert!(
            palette.rim.a > 0 && palette.rim.a < 255,
            "the rim is a reduced-alpha steel highlight"
        );
    }

    #[test]
    fn shell_cards_cast_the_same_shadow() {
        let layout = desk_layout(120, 40);
        let spec = plan_shell_chrome(&layout, ChromePalette::brand());
        let main = surface(&spec, CHROME_MAIN_KEY);
        let trust = surface(&spec, CHROME_TRUST_KEY);
        let composer = surface(&spec, CHROME_COMPOSER_KEY);
        for (name, card) in [("trust", trust), ("composer", composer)] {
            assert_eq!(
                card.shadow, main.shadow,
                "the {name} contact shadow matches the main window"
            );
            assert_eq!(
                card.ambient_shadow, main.ambient_shadow,
                "the {name} ambient shadow matches the main window"
            );
        }
    }

    #[test]
    fn desk_margin_lets_card_shadows_fade_horizontally() {
        let layout = desk_layout(120, 40);
        let spec = plan_shell_chrome(&layout, ChromePalette::brand());
        for key in [
            CHROME_TOP_KEY,
            CHROME_MAIN_KEY,
            CHROME_TRUST_KEY,
            CHROME_COMPOSER_KEY,
        ] {
            let card = surface(&spec, key);
            let canvas = card.canvas_rect(spec.viewport);
            assert!(
                canvas.x < card.rect.x,
                "{key} shadow fades on the left: {canvas:?} vs {:?}",
                card.rect
            );
            assert!(
                canvas.right() > card.rect.right(),
                "{key} shadow fades on the right: {canvas:?} vs {:?}",
                card.rect
            );
        }
        let rail = surface(&spec, CHROME_TOP_KEY);
        assert_eq!(
            rail.canvas_rect(spec.viewport).y,
            spec.viewport.y,
            "the rail sits on the top edge, so its shadow is clipped there"
        );
        let composer = surface(&spec, CHROME_COMPOSER_KEY);
        assert_eq!(
            composer.canvas_rect(spec.viewport).bottom(),
            spec.viewport.bottom(),
            "the composer sits on the bottom edge, so its shadow is clipped there"
        );
    }

    #[test]
    fn active_tab_pill_and_composer_focus_stay_quiet() {
        let layout = desk_layout(120, 40);
        let palette = ChromePalette::brand();
        let plain = plan_shell_chrome(&layout, palette);
        assert!(
            !keys(&plain).contains(&CHROME_ACTIVE_TAB_KEY),
            "an idle plan without hints has no active pill"
        );
        assert!(surface(&plain, CHROME_COMPOSER_KEY).glow.is_none());

        let tab = Rect::new(3, layout.top_rail.y, 12, 1);
        let active = plan_shell_chrome_with(
            &layout,
            palette,
            ShellChromeHints {
                active_tab: Some(tab),
                hovered_tab: None,
                composer_focused: true,
                composer_busy: false,
                ..ShellChromeHints::default()
            },
        );
        let pill = surface(&active, CHROME_ACTIVE_TAB_KEY);
        assert_eq!(pill.rect.y, layout.top_rail.y);
        assert_eq!(pill.rect.x, 2, "the pill pads one column each side");
        assert_eq!(pill.rect.width, 14);
        assert!(pill.z > surface(&active, CHROME_TOP_KEY).z);
        assert!(pill.z < 0, "even the pill stays behind text");
        assert!(
            pill.glow.is_none(),
            "the active tab is marked by its tinted fill and border, not a halo"
        );
        assert!(pill.rim.is_some());

        let focused = surface(&active, CHROME_COMPOSER_KEY);
        assert!(focused.glow.is_none(), "focus never lights a halo");
        let plain_rim = surface(&plain, CHROME_COMPOSER_KEY).rim.unwrap().a;
        assert!(focused.rim.unwrap().a > plain_rim);

        let main = surface(&active, CHROME_MAIN_KEY);
        assert!(
            main.glow.is_none(),
            "the main card stays quiet even with the landing page up"
        );
        assert!(main.rim.is_some());
    }

    fn channel_sum(color: Rgba) -> u32 {
        u32::from(color.r) + u32::from(color.g) + u32::from(color.b)
    }

    #[test]
    fn composer_matches_the_other_shell_cards() {
        let layout = desk_layout(120, 40);
        let spec = plan_shell_chrome(&layout, ChromePalette::brand());
        let main = surface(&spec, CHROME_MAIN_KEY);
        let composer = surface(&spec, CHROME_COMPOSER_KEY);
        assert_eq!(
            (
                composer.fill,
                composer.gradient,
                composer.border,
                composer.border_gradient
            ),
            (main.fill, main.gradient, main.border, main.border_gradient),
            "the composer shares the main window's surface and border ladder"
        );
        assert!(
            composer.glow.is_none(),
            "the composer never outshines the other cards"
        );
    }

    #[test]
    fn rail_light_is_clipped_to_the_quiet_gutter() {
        let layout = desk_layout(120, 40);
        let palette = ChromePalette::brand();
        let active = Rect::new(
            layout.top_rail.x + 2,
            layout.top_rail.y,
            16,
            layout.top_rail.height,
        );
        let hover = Rect::new(
            layout.top_rail.x + 22,
            layout.top_rail.y,
            16,
            layout.top_rail.height,
        );
        let spec = plan_shell_chrome_with(
            &layout,
            palette,
            ShellChromeHints {
                active_tab: Some(active),
                hovered_tab: Some(hover),
                ..ShellChromeHints::default()
            },
        );

        let rail = surface(&spec, CHROME_TOP_KEY);
        let active_pill = surface(&spec, CHROME_ACTIVE_TAB_KEY);
        let hover_pill = surface(&spec, CHROME_HOVER_TAB_KEY);
        let light_box = Rect::new(
            spec.viewport.x,
            spec.viewport.y,
            spec.viewport.width,
            layout.main.y.saturating_sub(spec.viewport.y),
        );
        assert_eq!(
            rail.clip,
            Some(light_box),
            "the rail card fades into the desk and the quiet gutter, never the transcript"
        );
        for pill in [active_pill, hover_pill] {
            assert_eq!(
                pill.clip,
                Some(light_box),
                "pill glow/shadow shares the rail's light box"
            );
            let canvas = pill.canvas_rect(spec.viewport);
            assert!(canvas.y >= spec.viewport.y);
            assert!(
                canvas.bottom() <= layout.main.y,
                "pill light never reaches the main card: {canvas:?} vs main {:?}",
                layout.main
            );
            assert!(canvas.x >= spec.viewport.x);
            assert!(canvas.right() <= spec.viewport.right());
        }
        assert!(
            active_pill.glow.is_none() && hover_pill.glow.is_none(),
            "neither pill emits light"
        );
        assert!(hover_pill.rim.is_some());
        let hover_step = Rgba::from_color(theme::CURSOR_LINE).unwrap();
        assert_eq!(
            hover_pill.fill, hover_step,
            "hover is the next neutral ladder step, not an accent tint"
        );
        assert_ne!(
            hover_pill.fill, rail.fill,
            "hover is visibly above the idle rail surface"
        );
        assert!(
            channel_sum(hover_pill.fill) > channel_sum(rail.fill),
            "hover is one surface step above the rail"
        );
        assert!(
            channel_sum(active_pill.fill) > channel_sum(hover_pill.fill),
            "the active pill is the strongest fill"
        );

        let no_hover = plan_shell_chrome_with(
            &layout,
            palette,
            ShellChromeHints {
                active_tab: Some(active),
                ..ShellChromeHints::default()
            },
        );
        assert!(!keys(&no_hover).contains(&CHROME_HOVER_TAB_KEY));
    }

    #[test]
    fn hover_plans_a_lifted_pill_even_though_the_cells_are_unchanged() {
        let layout = desk_layout(120, 40);
        let palette = ChromePalette::brand();
        let hover = Rect::new(
            layout.top_rail.x + 22,
            layout.top_rail.y,
            16,
            layout.top_rail.height,
        );
        let spec = plan_shell_chrome_with(
            &layout,
            palette,
            ShellChromeHints {
                active_tab: Some(Rect::new(
                    layout.top_rail.x + 2,
                    layout.top_rail.y,
                    16,
                    layout.top_rail.height,
                )),
                hovered_tab: Some(hover),
                ..ShellChromeHints::default()
            },
        );
        let pill = surface(&spec, CHROME_HOVER_TAB_KEY);
        assert_eq!(
            pill.fill,
            Rgba::from_color(theme::CURSOR_LINE).unwrap(),
            "the hovered pill carries the next ladder fill in the plan"
        );
        assert_ne!(pill.fill, surface(&spec, CHROME_TOP_KEY).fill);
        assert!(
            !render_chrome_png(pill, DEFAULT_CELL_SIZE).is_empty(),
            "the hovered surface renders its own pixels"
        );
    }

    #[test]
    fn busy_composer_rim_is_stronger_than_idle_focus() {
        let layout = desk_layout(120, 40);
        let palette = ChromePalette::brand();
        let idle = plan_shell_chrome_with(
            &layout,
            palette,
            ShellChromeHints {
                composer_focused: true,
                ..ShellChromeHints::default()
            },
        );
        let busy = plan_shell_chrome_with(
            &layout,
            palette,
            ShellChromeHints {
                composer_focused: true,
                composer_busy: true,
                ..ShellChromeHints::default()
            },
        );
        let idle = surface(&idle, CHROME_COMPOSER_KEY);
        let busy = surface(&busy, CHROME_COMPOSER_KEY);
        assert!(idle.glow.is_none() && busy.glow.is_none());
        assert!(busy.rim.unwrap().a > idle.rim.unwrap().a);
    }

    #[test]
    fn glow_paints_a_halo_outside_the_card_body() {
        let mut surface = spec(10, 4).surfaces.pop().unwrap();
        surface.shadow = None;
        surface.ambient_shadow = None;
        surface.glow = Some(Glow {
            color: Rgba::new(46, 230, 246, 220),
            blur: 8,
        });
        let cell = CellSize {
            width: 8,
            height: 16,
        };
        let png = render_chrome_png(&surface, cell);
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        let canvas_x = surface.rect.x.saturating_sub(surface.bleed_x);
        let body_left = u32::from(surface.rect.x - canvas_x) * u32::from(cell.width)
            + u32::from(surface.inset_px);
        let body_right = body_left + u32::from(surface.rect.width) * u32::from(cell.width)
            - u32::from(surface.inset_px) * 2;
        let x = (body_right + 3).min(decoded.width() - 1);
        let y = decoded.height() / 2;
        let pixel = decoded.get_pixel(x, y);
        assert!(pixel[3] > 0, "glow reaches the bleed outside the card");
        assert!(pixel[2] > pixel[0], "the halo keeps the accent hue");
    }

    #[test]
    fn glow_fades_instead_of_clipping_at_the_canvas_edge() {
        // A blur wider than the reserved bleed used to paint a flat, boxy
        // halo right up to the canvas edge (visible in the gutter beside the
        // trust rail on the landing page).
        let mut surface = spec(10, 4).surfaces.pop().unwrap();
        surface.shadow = None;
        surface.ambient_shadow = None;
        surface.glow = Some(Glow {
            color: Rgba::new(46, 230, 246, 220),
            blur: 64,
        });
        let cell = CellSize {
            width: 8,
            height: 16,
        };
        let png = render_chrome_png(&surface, cell);
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        let canvas_x = surface.rect.x.saturating_sub(surface.bleed_x);
        let body_left = u32::from(surface.rect.x - canvas_x) * u32::from(cell.width)
            + u32::from(surface.inset_px);
        let body_right = body_left + u32::from(surface.rect.width) * u32::from(cell.width)
            - u32::from(surface.inset_px) * 2;
        let y = decoded.height() / 2;
        let near_card = decoded.get_pixel(body_right + 1, y)[3];
        let at_canvas_edge = decoded.get_pixel(decoded.width() - 1, y)[3];
        assert!(near_card > 0, "the halo still starts at the card edge");
        assert!(
            at_canvas_edge < near_card / 4,
            "the halo fades out by the canvas edge instead of being cut off: \
             {at_canvas_edge} vs {near_card}"
        );
    }

    #[test]
    fn main_card_never_emits_a_glow() {
        let layout = desk_layout(120, 40);
        let palette = ChromePalette::brand();
        for hints in [
            ShellChromeHints::default(),
            ShellChromeHints {
                composer_focused: true,
                composer_busy: true,
                ..ShellChromeHints::default()
            },
        ] {
            let spec = plan_shell_chrome_with(&layout, palette, hints);
            let main = surface(&spec, CHROME_MAIN_KEY);
            assert!(main.glow.is_none(), "the main card stays plain");
            assert_eq!(main.rim, Some(palette.rim));
        }
    }

    #[test]
    fn moving_the_active_tab_pill_does_not_invalidate_base_geometry() {
        let layout = desk_layout(120, 40);
        let palette = ChromePalette::brand();
        let left = plan_shell_chrome_with(
            &layout,
            palette,
            ShellChromeHints {
                active_tab: Some(Rect::new(2, layout.top_rail.y, 10, 2)),
                hovered_tab: None,
                ..ShellChromeHints::default()
            },
        );
        let right = plan_shell_chrome_with(
            &layout,
            palette,
            ShellChromeHints {
                active_tab: Some(Rect::new(20, layout.top_rail.y, 14, 2)),
                hovered_tab: Some(Rect::new(40, layout.top_rail.y, 12, 2)),
                ..ShellChromeHints::default()
            },
        );
        assert!(
            same_base_geometry(&left, &right),
            "a tab switch or hover only moves the pill, it is not a resize"
        );
        let resized = desk_layout(119, 40);
        let resized = plan_shell_chrome_with(
            &resized,
            palette,
            ShellChromeHints {
                active_tab: Some(Rect::new(20, layout.top_rail.y, 14, 1)),
                ..ShellChromeHints::default()
            },
        );
        assert!(
            !same_base_geometry(&left, &resized),
            "a real resize still debounces and rebuilds"
        );
    }

    #[test]
    fn adjacent_cards_keep_their_bleed_out_of_each_other() {
        let layout = desk_layout(120, 40);
        let palette = ChromePalette::brand();
        let tab = Rect::new(3, layout.top_rail.y, 12, 1);
        // Cover the composer before and after the first prompt: it turns busy.
        for hints in [
            ShellChromeHints {
                active_tab: Some(tab),
                composer_focused: true,
                ..ShellChromeHints::default()
            },
            ShellChromeHints {
                active_tab: Some(tab),
                hovered_tab: None,
                composer_focused: true,
                composer_busy: true,
                ..ShellChromeHints::default()
            },
        ] {
            let spec = plan_shell_chrome_with(&layout, palette, hints);
            let main = surface(&spec, CHROME_MAIN_KEY);
            let composer = surface(&spec, CHROME_COMPOSER_KEY);
            let rail = surface(&spec, CHROME_TOP_KEY);
            let main_canvas = main.canvas_rect(spec.viewport);
            let composer_canvas = composer.canvas_rect(spec.viewport);
            let rail_canvas = rail.canvas_rect(spec.viewport);

            assert!(
                main_canvas.bottom() <= composer.rect.y,
                "main shadow/glow must stop above the composer: {:?} vs {:?}",
                main_canvas,
                composer.rect
            );
            assert!(
                main_canvas.bottom() > main.rect.bottom(),
                "the main card's shadow fades into the gutter beneath it"
            );
            assert!(
                composer_canvas.y >= main.rect.bottom(),
                "composer glow must stop below the main card: {:?} vs {:?}",
                composer_canvas,
                main.rect
            );
            assert_eq!(
                composer_canvas.y,
                main.rect.bottom(),
                "the composer shadow fades up into the gutter but not into the transcript"
            );
            assert!(
                main_canvas.y >= spec.viewport.y,
                "main bleed stays inside the viewport: {:?} vs {:?}",
                main_canvas,
                spec.viewport
            );
            assert!(
                rail_canvas.height > 0 && main_canvas.height > 0,
                "clipping never collapses a card"
            );
            assert!(
                rail_canvas.bottom() <= main.rect.y,
                "rail shadow/glow fades into the gutter but stops at the transcript's top edge: {:?} vs {:?}",
                rail_canvas,
                main.rect
            );
            assert!(
                rail_canvas.bottom() > rail.rect.bottom(),
                "the rail's one-row bar still casts light into the quiet gutter"
            );
        }
    }

    #[test]
    fn main_and_trust_cards_share_a_bottom_edge_above_the_gutter() {
        let layout = desk_layout(120, 40);
        assert_eq!(
            layout.main.bottom(),
            layout.trust.bottom(),
            "the main window and trust rail share a bottom edge"
        );
        assert_eq!(
            layout.main.height, layout.trust.height,
            "both cards share the same height"
        );
        assert!(
            layout.composer_input.y > layout.main.bottom(),
            "a gutter separates the cards from the composer"
        );
        assert_eq!(
            layout.trust.x,
            layout.main.right() + 2,
            "a two-column gutter separates the main card from the rail"
        );
        let spec = plan_shell_chrome_with(
            &layout,
            ChromePalette::brand(),
            ShellChromeHints {
                composer_focused: true,
                composer_busy: true,
                ..ShellChromeHints::default()
            },
        );
        let main = surface(&spec, CHROME_MAIN_KEY);
        let canvas = main.canvas_rect(spec.viewport);
        assert_eq!(
            canvas.bottom(),
            layout.queue_chip.y,
            "the main shadow fills the gutter but does not leak into the composer"
        );
    }

    #[test]
    fn main_shadow_fills_the_gutter_below_the_card_after_the_first_prompt() {
        let layout = desk_layout(120, 40);
        let spec = plan_shell_chrome_with(
            &layout,
            ChromePalette::brand(),
            ShellChromeHints {
                composer_focused: true,
                composer_busy: true,
                ..ShellChromeHints::default()
            },
        );
        let main = surface(&spec, CHROME_MAIN_KEY);
        let canvas = main.canvas_rect(spec.viewport);
        assert!(
            canvas.bottom() > main.rect.bottom(),
            "the gutter beneath the main card stays in its canvas"
        );
        let cell = CellSize {
            width: 8,
            height: 16,
        };
        let png = render_chrome_png_in(main, canvas, cell);
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        let x = decoded.width() / 2;
        let y = decoded.height() - 1;
        assert!(
            decoded.get_pixel(x, y)[3] > 0,
            "the main shadow is still painted after the first prompt"
        );
    }

    #[test]
    fn card_shadows_render_into_the_bleed_outside_the_body() {
        let layout = desk_layout(120, 40);
        let spec = plan_shell_chrome(&layout, ChromePalette::brand());
        let cell = CellSize {
            width: 8,
            height: 16,
        };
        for key in [CHROME_TOP_KEY, CHROME_MAIN_KEY, CHROME_TRUST_KEY] {
            let card = surface(&spec, key);
            let canvas = card.canvas_rect(spec.viewport);
            let png = render_chrome_png_in(card, canvas, cell);
            let decoded = image::load_from_memory(&png).unwrap().to_rgba8();

            let body_left = u32::from(card.rect.x - canvas.x) * u32::from(cell.width)
                + u32::from(card.inset_px);
            let body_top = u32::from(card.rect.y - canvas.y) * u32::from(cell.height)
                + u32::from(card.inset_px);
            let body_right = body_left + u32::from(card.rect.width) * u32::from(cell.width)
                - u32::from(card.inset_px) * 2;
            let body_bottom = body_top + u32::from(card.rect.height) * u32::from(cell.height)
                - u32::from(card.inset_px) * 2;

            let mid_x = decoded.width() / 2;
            let mid_y = decoded.height() / 2;
            assert!(
                decoded.get_pixel(body_left.saturating_sub(1), mid_y)[3] > 0,
                "{key} casts a left shadow"
            );
            assert!(
                decoded.get_pixel((body_right + 1).min(decoded.width() - 1), mid_y)[3] > 0,
                "{key} casts a right shadow"
            );
            if card.rect.y > spec.viewport.y {
                assert!(
                    body_top > 4 && decoded.get_pixel(mid_x, body_top - 4)[3] > 0,
                    "{key} casts a top shadow"
                );
            } else {
                assert_eq!(
                    canvas.y, card.rect.y,
                    "{key} sits on the top edge, so it has no top bleed"
                );
            }
            if card.rect.bottom() < spec.viewport.bottom() {
                assert!(
                    decoded.get_pixel(mid_x, (body_bottom + 1).min(decoded.height() - 1))[3] > 0,
                    "{key} casts a bottom shadow"
                );
            } else {
                assert_eq!(
                    canvas.bottom(),
                    card.rect.bottom(),
                    "{key} sits on the bottom edge, so it has no bottom bleed"
                );
            }
        }
    }

    #[test]
    fn rail_micro_cards_sit_above_the_trust_card_below_text_and_clip_to_it() {
        let layout = desk_layout(120, 40);
        let palette = ChromePalette::brand();
        let accent = |color: ratatui::style::Color| Rgba::from_color(color).unwrap();
        let cards: Vec<RailCard> = [
            ("rail:posture", theme::HEALTHY, 4),
            ("rail:telemetry", theme::ACCENT, 6),
            ("rail:provenance", theme::ACCENT_DIM, 8),
            ("rail:skills", theme::CONTEXT, 3),
        ]
        .into_iter()
        .scan(layout.trust.y + 1, |y, (key, color, height)| {
            let rect = Rect::new(layout.trust.x + 1, *y, layout.trust.width - 2, height);
            *y += height + 1;
            Some(RailCard {
                key,
                rect,
                accent: accent(color),
            })
        })
        .collect();

        let spec = plan_shell_chrome_with(
            &layout,
            palette,
            ShellChromeHints {
                rail_cards: cards.clone(),
                ..ShellChromeHints::default()
            },
        );
        let trust = surface(&spec, CHROME_TRUST_KEY);
        for card in &cards {
            let micro = surface(&spec, card.key);
            assert_eq!(micro.rect, card.rect, "the surface matches the drawn block");
            assert_eq!(micro.z, -4);
            assert!(micro.z > trust.z, "micro-cards sit above the trust card");
            assert!(micro.z < 0, "micro-cards stay behind text");
            assert_eq!(
                micro.fill, palette.elevated,
                "micro-card fill is one step above the trust card"
            );
            assert_eq!(micro.gradient, Some(palette.fill));
            assert_eq!(micro.inset_px, 1);
            assert_eq!((micro.bleed_x, micro.bleed_y), (1, 1));
            assert!(micro.shadow.is_some(), "micro-cards cast a small shadow");
            assert_eq!(micro.clip, Some(layout.trust), "viewports clip to the rail");
            assert_eq!(
                (micro.border.r, micro.border.g, micro.border.b),
                (card.accent.r, card.accent.g, card.accent.b),
                "the hairline carries the semantic accent"
            );
            assert!(
                micro.border.a < card.accent.a,
                "the accent border is drawn at low alpha"
            );
            let canvas = micro.canvas_rect(spec.viewport);
            assert!(canvas.x >= layout.trust.x && canvas.y >= layout.trust.y);
            assert!(canvas.right() <= layout.trust.right());
            assert!(canvas.bottom() <= layout.trust.bottom());
            assert!(canvas.width > 0 && canvas.height > 0);
        }
    }

    #[test]
    fn narrow_layouts_plan_no_trust_card_but_keep_the_shell() {
        let layout = desk_layout(60, 40);
        assert_eq!(layout.trust.width, 0);
        let spec = plan_shell_chrome(&layout, ChromePalette::brand());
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
        assert_eq!(decoded.width(), (10 + 2 * 2) * 8);
        assert_eq!(decoded.height(), (4 + 2) * 16);
        assert_eq!(decoded.get_pixel(0, 0)[3], 0, "corner is transparent");
        assert_eq!(
            decoded.get_pixel(decoded.width() / 2, decoded.height() / 2)[3],
            255,
            "card body is opaque"
        );
    }

    #[test]
    fn card_borders_render_a_static_vertical_gradient() {
        let layout = LayoutAreas {
            main: Rect::new(0, 0, 80, 20),
            ..LayoutAreas::default()
        };
        let spec = plan_shell_chrome(&layout, ChromePalette::brand());
        let main = surface(&spec, CHROME_MAIN_KEY);
        let cell = CellSize {
            width: 8,
            height: 16,
        };
        let png = render_chrome_png(main, cell);
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        let x = decoded.width() / 2;
        let top_pad = u32::from(main.bleed_y) * u32::from(cell.height);
        let bottom_pad = top_pad;
        let inset = u32::from(main.inset_px);
        let top = decoded.get_pixel(x, top_pad + inset);
        let bottom = decoded.get_pixel(x, decoded.height() - bottom_pad - inset - 1);
        assert!(top[3] > 0 && bottom[3] > 0, "border is rendered");
        let luminance = |pixel: &image::Rgba<u8>| {
            u32::from(pixel[0]) + u32::from(pixel[1]) + u32::from(pixel[2])
        };
        assert!(
            luminance(top) > luminance(bottom),
            "the border fades from a bright top to a deep bottom: {top:?} vs {bottom:?}"
        );
    }

    #[test]
    fn chrome_effects_flow_through_recording_sink() {
        let caps = graphical_caps();
        let mut effects = crate::tui::effects::Effects::new(
            Box::new(RecordingSink::default()),
            caps,
            active_mode(),
            false,
        );
        let mut controller = ChromeController::default();
        controller.update(Some(spec(20, 10)), active_mode());
        controller.update(Some(spec(20, 10)), active_mode());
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
