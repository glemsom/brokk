//! Canonical provenance vocabulary for the right rail: user content is
//! trusted, workspace content is untrusted repository content.

/// Where a piece of rendered content came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Provenance {
    /// The user's own configuration — trusted.
    #[default]
    User,
    /// The repository — untrusted content.
    Workspace,
}

impl Provenance {
    /// Maps a free-form source string onto the rail vocabulary. Unknown
    /// sources default to [`Provenance::User`], the least alarming reading.
    pub fn from_source(source: &str) -> Self {
        match source.trim().to_ascii_lowercase().as_str() {
            "workspace" | "w" => Self::Workspace,
            _ => Self::User,
        }
    }

    /// The single-letter rail tag: `[U]` or `[W]`.
    pub fn marker(self) -> char {
        match self {
            Self::User => 'U',
            Self::Workspace => 'W',
        }
    }

    /// The full provenance word, for text that is not a rail tag.
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Workspace => "workspace",
        }
    }

    /// Whether this is repository content and therefore untrusted.
    pub fn is_untrusted(self) -> bool {
        matches!(self, Self::Workspace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_source_is_case_insensitive_and_defaults_to_user() {
        assert_eq!(Provenance::from_source("workspace"), Provenance::Workspace);
        assert_eq!(Provenance::from_source("WORKSPACE"), Provenance::Workspace);
        assert_eq!(Provenance::from_source(" W "), Provenance::Workspace);
        assert_eq!(Provenance::from_source("user"), Provenance::User);
        assert_eq!(Provenance::from_source("U"), Provenance::User);
        // Anything unrecognized — "builtin", "", nonsense — reads as trusted.
        assert_eq!(Provenance::from_source("builtin"), Provenance::User);
        assert_eq!(Provenance::from_source(""), Provenance::User);
    }

    #[test]
    fn marker_and_label_agree() {
        assert_eq!(Provenance::User.marker(), 'U');
        assert_eq!(Provenance::Workspace.marker(), 'W');
        assert_eq!(Provenance::User.label(), "user");
        assert_eq!(Provenance::Workspace.label(), "workspace");
    }

    #[test]
    fn only_workspace_is_untrusted() {
        assert!(!Provenance::User.is_untrusted());
        assert!(Provenance::Workspace.is_untrusted());
    }

    #[test]
    fn marker_round_trips_through_from_source() {
        let letter = Provenance::Workspace.marker().to_string();
        assert_eq!(Provenance::from_source(&letter), Provenance::Workspace);
        let letter = Provenance::User.marker().to_string();
        assert_eq!(Provenance::from_source(&letter), Provenance::User);
    }
}
