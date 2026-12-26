//! Pixel-chrome choreography: capabilities, the resolved pixel mode, the
//! chrome and inline-image controllers, and the per-frame ordering that
//! connects them.
//!
//! The per-frame contract lives here so the shell only sequences frames:
//!
//! - [`PixelChrome::plan`] runs after the frame's layout is known. It
//!   re-checks the viewport, picks the chrome spec for the resolved pixel
//!   mode, feeds both controllers the same cell size (this module owns the
//!   single `capabilities.cell_size` -> [`graphics::DEFAULT_CELL_SIZE`]
//!   fallback), and updates chrome, face, and inline images.
//! - [`PixelChrome::revalidate_after_draw`] runs after `terminal.draw` and
//!   before the flush: it re-places graphics that survived a full-screen
//!   clear.
//! - [`PixelChrome::finish_frame`] then flushes this frame's effects in
//!   canonical order — the canonical turn-off
//!   ordering lives in docs/architecture.md ("terminal profile + effects
//!   seam"): enable before placing, emit this frame's teardown deletes,
//!   then pin the seam to the decision.
//! - Resize and any other full-screen clear schedule the same
//!   re-placement through [`PixelChrome::note_full_screen_clear`].

use ratatui::layout::Rect;

use crate::config::GraphicsMode;
use crate::tui::effects;
use crate::tui::graphics;
use crate::tui::inline_images::{InlineImage, InlineImageController, ZoomImage};
use crate::tui::LayoutAreas;

/// The view facts [`PixelChrome::plan`] reads to build its chrome specs and
/// inline placements. The caller snapshots them from its own state so the
/// shell state and the graphics planning can be passed together (same
/// pattern as `event_application::ViewFacts`).
#[derive(Clone)]
pub struct PlanFacts {
    /// The full frame layout; the chrome planner reads every card rect
    /// from it.
    pub layout: LayoutAreas,
    /// The viewport the layout was built for; a mismatch against the last
    /// planned viewport means the screen was cleared.
    pub viewport: Rect,
    /// The rail rectangle the trust face was fitted into this frame.
    pub face_rect: Option<Rect>,
    /// Whether a modal or anchored overlay owns the frame.
    pub overlay_open: bool,
    /// The overlay card rectangle, when one is open.
    pub overlay_card: Option<Rect>,
    /// The screen rectangle of the active tab's rail label.
    pub active_tab: Option<Rect>,
    /// The rail rectangle under the pointer, if any.
    pub hovered_tab: Option<Rect>,
    /// Whether the composer owns input this frame.
    pub composer_focused: bool,
    /// Whether the active tab has a live turn.
    pub composer_busy: bool,
    /// Trust-rail sections drawn this frame, one micro-card each.
    pub rail_cards: Vec<graphics::RailCard>,
    /// The open zoom overlay and the rectangle it should be placed in; the
    /// rect is the frame's resolved zoom rect, or the fallback it was fitted
    /// into when the frame did not resolve one.
    pub zoom: Option<(ZoomImage, Rect)>,
    /// Inline image blocks laid out in the transcript this frame.
    pub inline_images: Vec<InlineImage>,
    /// The transcript scroll offset the inline blocks were laid out for.
    pub scroll: usize,
    /// The transcript's inner rectangle.
    pub main_inner: Rect,
}

/// Owns everything the pixel chrome needs between frames and the ordering
/// that connects them. See the module docs for the per-frame contract.
pub struct PixelChrome {
    /// Probed terminal capabilities; pixel chrome stays off until this says
    /// graphics are usable.
    capabilities: effects::Capabilities,
    /// The mode [`Self::resolve`] stored for the frame in flight; `plan`
    /// and `finish_frame` read it so a policy change never lands half a
    /// frame late.
    pixel_mode: effects::PixelMode,
    chrome: graphics::ChromeController,
    /// Set when the terminal cleared the screen (resize or an explicit
    /// clear); the next frame re-places the surviving graphics,
    /// retransmitting their PNGs because the clear freed the terminal's
    /// image data.
    pending_graphics_revalidation: bool,
    /// The viewport the last drawn chrome plan was built for. A frame whose
    /// rendered viewport differs from this was cleared by ratatui's
    /// autoresize (or another full-screen clear) even when no resize event
    /// has been processed yet, so the frame must re-place the surviving
    /// graphics.
    planned_viewport: Option<Rect>,
    inline: InlineImageController,
}

impl PixelChrome {
    /// Chrome, the trust face, and inline images share one terminal
    /// image-id namespace so their placements can never collide.
    pub fn new(capabilities: effects::Capabilities) -> Self {
        let image_ids = graphics::ImageIdAllocator::new();
        Self {
            capabilities,
            pixel_mode: effects::PixelMode::TextOnly,
            chrome: graphics::ChromeController::with_allocator(
                graphics::DEFAULT_BUDGET_BYTES,
                image_ids.clone(),
            ),
            pending_graphics_revalidation: false,
            planned_viewport: None,
            inline: InlineImageController::with_allocator(
                graphics::DEFAULT_BUDGET_BYTES,
                image_ids,
            ),
        }
    }

    pub fn set_capabilities(&mut self, capabilities: effects::Capabilities) {
        self.capabilities = capabilities;
    }

    /// Resolves the configured graphics policy against the owned
    /// capabilities, stores it as the mode for the frame in flight, and
    /// returns it. [`Self::plan`] and [`Self::finish_frame`] read the stored
    /// mode, so a policy change resolves once per frame and is never applied
    /// half a frame late.
    pub fn resolve(&mut self, policy: GraphicsMode) -> effects::PixelMode {
        self.pixel_mode = effects::PixelMode::resolve(policy, &self.capabilities);
        self.pixel_mode
    }

    /// The mode [`Self::resolve`] last stored for the frame in flight.
    pub fn pixel_mode(&self) -> effects::PixelMode {
        self.pixel_mode
    }

    /// A snapshot of the owned capabilities, for callers that build an
    /// effects emitter from the same profile the chrome resolved against.
    pub fn capabilities(&self) -> effects::Capabilities {
        self.capabilities.clone()
    }

    /// The cell size the graphics layer draws at: the probed size, or the
    /// fallback when the terminal did not answer the probe. The one place
    /// this fallback lives; callers planning placements ask instead of
    /// duplicating it.
    pub fn cell_size(&self) -> effects::CellSize {
        self.capabilities
            .cell_size
            .unwrap_or(graphics::DEFAULT_CELL_SIZE)
    }

    pub fn chrome(&self) -> &graphics::ChromeController {
        &self.chrome
    }

    pub fn inline_controller(&self) -> &InlineImageController {
        &self.inline
    }

    /// Drains the inline controller's recorded effects.
    pub fn take_inline_effects(&mut self) -> Vec<super::effects::Effect> {
        self.inline.take_effects()
    }

    /// Resize and any other full-screen clear schedule the same re-placement.
    pub fn note_full_screen_clear(&mut self) {
        self.pending_graphics_revalidation = true;
    }

    /// Plans shell/overlay chrome and inline images for one frame, after the
    /// frame's layout is known. Pure state update; [`Self::finish_frame`]
    /// emits the resulting effects after the frame has been drawn.
    ///
    /// The shell plan covers every tab; an open overlay replaces it with a
    /// dimmed backdrop plus an elevated card. Either way the controller
    /// debounces changes and reuses unchanged image ids.
    pub fn plan(&mut self, facts: PlanFacts) {
        // ratatui's autoresize clears the whole screen (and with it every
        // placed image) inside `terminal.draw` whenever the backend size
        // changed, which can happen a frame before `Event::Resize` is even
        // processed. A frame whose rendered viewport differs from the one the
        // last chrome plan was built for has been cleared, so schedule the
        // re-placement immediately instead of waiting for the event.
        let mismatch = self.pixel_mode.is_active() && self.planned_viewport != Some(facts.viewport);
        if mismatch {
            self.pending_graphics_revalidation = true;
        }
        let palette = graphics::ChromePalette::brand();
        let spec = if !self.pixel_mode.is_active() {
            // `graphics = "off"` is a policy, not just a capability fallback:
            // no new pixel chrome is planned even on a capable terminal.
            None
        } else if facts.overlay_open {
            Some(graphics::plan_overlay_chrome(
                facts.viewport,
                facts.overlay_card.unwrap_or_default(),
                palette,
            ))
        } else {
            let hints = graphics::ShellChromeHints {
                active_tab: facts.active_tab,
                hovered_tab: facts.hovered_tab,
                composer_focused: facts.composer_focused,
                composer_busy: facts.composer_busy,
                rail_cards: facts.rail_cards,
            };
            Some(graphics::plan_shell_chrome_with(
                &facts.layout,
                palette,
                hints,
            ))
        };
        // One cell-size fallback for both controllers, so chrome and inline
        // placements can never disagree about scale.
        let cell = self.cell_size();
        self.chrome.set_cell_size(cell);

        let plans_chrome = self.pixel_mode.is_active() && spec.is_some();
        self.chrome.update(spec, self.pixel_mode);
        self.planned_viewport = plans_chrome.then_some(facts.viewport);
        let face_rect = if self.pixel_mode.is_active() && !facts.overlay_open {
            facts.face_rect
        } else {
            None
        };
        self.chrome.update_face(face_rect, self.pixel_mode);

        self.inline.set_cell_size(cell);
        // Inline images are only drawn while the composer owns input: an
        // overlay or a non-focus-following terminal surface would show a
        // transcript image no one is reading.
        let inline_visible = self.pixel_mode.is_active() && facts.composer_focused;
        if !inline_visible {
            self.inline.hide();
        } else if let Some((zoom, rect)) = facts.zoom {
            self.inline.update_zoom(&zoom, rect, self.pixel_mode);
        } else {
            self.inline.update_inline(
                &facts.inline_images,
                facts.scroll,
                facts.main_inner,
                self.pixel_mode,
            );
        }
    }

    /// Emits this frame's effects in the canonical turn-off ordering. The
    /// pending full-screen clear is applied first by
    /// [`Self::revalidate_after_draw`], which the event loop runs before
    /// this; callers that draw without an event loop may flush without it.
    pub fn finish_frame(&mut self, effects: &mut effects::Effects) {
        // Canonical turn-off ordering lives in docs/architecture.md
        // ("terminal profile + effects seam"): enable before placing, emit
        // this frame's teardown deletes, then pin the seam to the decision.
        if self.pixel_mode.is_active() {
            effects.set_pixel_mode(self.pixel_mode);
        }
        for effect in self.chrome.take_effects() {
            effects.emit(effect);
        }
        for effect in self.inline.take_effects() {
            effects.emit(effect);
        }
        effects.set_pixel_mode(self.pixel_mode);
    }

    /// Drops every inline placement immediately (tab switch/overlay/explicit
    /// cleanup). Cached image bytes are released too.
    pub fn clear_inline(&mut self) {
        self.inline.clear();
    }

    /// Applies a pending full-screen clear to the surviving placements.
    ///
    /// A full-screen clear frees the terminal's image data, so the surviving
    /// placements are restored with fresh ids and retransmitted PNGs. Only
    /// the applied plan is re-emitted; a plan still debouncing is left to its
    /// normal apply. Runs before [`Self::finish_frame`] in the event loop,
    /// exactly as `App::revalidate_graphics_after_draw` did before the
    /// extraction.
    pub fn revalidate_after_draw(&mut self) {
        if !self.pending_graphics_revalidation {
            return;
        }
        self.pending_graphics_revalidation = false;
        self.chrome.revalidate();
        self.inline.revalidate();
    }
}

#[cfg(test)]
mod tests;
