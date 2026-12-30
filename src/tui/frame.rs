//! Per-frame render output owned by [`super::App`].
//!
//! Rendering builds one complete value every frame and replaces the previous
//! one atomically. Input handling, interaction hit testing, and graphics
//! planning consume only this current-frame artifact, so an early return while
//! drawing a tiny or hidden area cannot leave last frame's controls live.

use ratatui::layout::Rect;

use super::graphics;
use super::inline_images::InlineImage;
use super::mission;
use super::selection::WrapJoin;
use super::transcript::{Hitbox, HitboxAction, InteractionRegistry, PRIORITY_CONTROL};
use super::trust_panel;
use super::{LayoutAreas, TabId};

/// Everything one rendered frame produced: layout, screen-space hitboxes,
/// copy rows, inline image blocks, chrome hints, and zoom geometry.
#[derive(Debug, Default)]
pub struct FrameOutput {
    pub layout: LayoutAreas,
    pub max_scroll: usize,
    pub inline_images: Vec<InlineImage>,
    pub rendered_rows: Vec<String>,
    /// Parallel to `rendered_rows`: how each row joins the previous one.
    pub rendered_row_joins: Vec<WrapJoin>,
    pub transcript_hitboxes: Vec<Hitbox>,
    pub trust_copy_hitboxes: Vec<trust_panel::CopyHitbox>,
    pub rail_cards: Vec<graphics::RailCard>,
    pub tab_hitboxes: Vec<(Rect, TabId)>,
    pub mission_card_rects: Vec<(Rect, TabId)>,
    pub mission_close_rects: Vec<(Rect, TabId)>,
    pub toast_hitboxes: Vec<(Rect, mission::ToastId)>,
    pub interaction: InteractionRegistry,
    pub face_rect: Option<Rect>,
    pub zoom_rect: Option<Rect>,
}

impl FrameOutput {
    pub(crate) fn compose_interaction(&mut self, frame_area: Rect) {
        let mut interaction = InteractionRegistry::new();
        interaction.begin_frame(frame_area);

        let mut hitboxes = self.transcript_hitboxes.clone();
        hitboxes.extend(self.tab_hitboxes.iter().map(|(rect, id)| Hitbox {
            rect: *rect,
            action: HitboxAction::ActivateTab(*id),
            priority: PRIORITY_CONTROL,
            z: 1,
        }));
        hitboxes.extend(self.trust_copy_hitboxes.iter().map(|copy| Hitbox {
            rect: copy.rect,
            action: HitboxAction::Copy(copy.value.clone()),
            priority: PRIORITY_CONTROL,
            z: 2,
        }));
        hitboxes.extend(mission::overlay_hitboxes(
            &self.mission_card_rects,
            &self.mission_close_rects,
            &self.toast_hitboxes,
        ));
        interaction.extend(hitboxes);
        self.interaction = interaction;
    }
}
