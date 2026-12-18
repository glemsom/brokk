//! Modal input ownership.
//!
//! A single decision answers which modal surface owns terminal input for the
//! current state. Key, mouse, and paste handlers consult this instead of each
//! re-encoding the priority order.

use super::App;

/// A modal surface that can take input away from the composer and transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSurface {
    Settings,
    SkillPicker,
    CommandPalette,
    MissionControl,
    Zoom,
}

/// The terminal input channel being routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Key,
    Mouse,
    Paste,
}

// Modal surfaces are normally mutually exclusive; these orders preserve the
// established precedence if a test or a race opens two at once. Zoom is modal
// only for pointer presses; keys still belong to the shell and paste passes
// through (Esc closes zoom in the ordinary key path).
const KEY_PRIORITY: &[InputSurface] = &[
    InputSurface::Settings,
    InputSurface::SkillPicker,
    InputSurface::CommandPalette,
    InputSurface::MissionControl,
];

const MOUSE_PRIORITY: &[InputSurface] = &[
    InputSurface::CommandPalette,
    InputSurface::Settings,
    InputSurface::SkillPicker,
    InputSurface::MissionControl,
    InputSurface::Zoom,
];

const PASTE_PRIORITY: &[InputSurface] = &[
    InputSurface::Settings,
    InputSurface::SkillPicker,
    InputSurface::CommandPalette,
    InputSurface::MissionControl,
];

impl App {
    /// Returns the surface that owns `kind` input right now, if any.
    ///
    /// Mouse wheel scrolling is resolved before this decision because it moves
    /// the transcript even while an overlay is open.
    pub(crate) fn input_owner(&self, kind: InputKind) -> Option<InputSurface> {
        let priority = match kind {
            InputKind::Key => KEY_PRIORITY,
            InputKind::Mouse => MOUSE_PRIORITY,
            InputKind::Paste => PASTE_PRIORITY,
        };
        priority
            .iter()
            .copied()
            .find(|surface| self.surface_is_open(*surface))
    }

    fn surface_is_open(&self, surface: InputSurface) -> bool {
        match surface {
            InputSurface::Settings => self.settings.is_some(),
            InputSurface::SkillPicker => self.picker.open,
            InputSurface::CommandPalette => self.palette.open,
            InputSurface::MissionControl => self.mission.open,
            InputSurface::Zoom => self.zoom.is_some(),
        }
    }
}
