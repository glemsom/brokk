//! Versioned system prompt template rendering (ticket #13).
//!
//! The template lives in-repo at `templates/system_prompt.md` and is embedded
//! with `include_str!`. Rendering is a plain `{{placeholder}}` replacement:
//! deliberately simple so the prompt can be reviewed, diffed, and snapshot
//! tested without a templating dependency.
//!
//! Ticket #13 owns the final wording and snapshot tests. This module provides a
//! clean, functional v1 with the sections the agent loop needs: environment,
//! the one-tool philosophy, `bash` docs, the escape hatch, sandbox posture, and
//! an (empty for now) skills catalog.

use std::path::Path;

use chrono::Utc;

use crate::sandbox::Sandbox;

/// The embedded prompt template.
pub const TEMPLATE: &str = include_str!("../templates/system_prompt.md");

/// The values injected into [`TEMPLATE`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptContext {
    /// Absolute workspace path.
    pub workspace: String,
    /// Current git branch (or `—`).
    pub git_branch: String,
    /// Calendar date, `YYYY-MM-DD`.
    pub date: String,
    /// Model-facing description of the writable set.
    pub writable_paths: String,
    /// Sandbox posture label (`bubblewrap` or `unsafe`).
    pub posture: String,
    /// Network description; always "shared / unfiltered" for `--share-net`.
    pub network: String,
    /// Rendered skills catalog; empty until ticket #11.
    pub skills_catalog: String,
}

impl PromptContext {
    /// Builds the context from the live workspace and sandbox.
    pub fn for_session(workspace: &Path, sandbox: &Sandbox) -> Self {
        let posture = sandbox.posture().label().to_string();
        let network = if sandbox.share_net() {
            "shared / unfiltered".to_string()
        } else {
            "filtered".to_string()
        };
        Self {
            workspace: workspace.display().to_string(),
            git_branch: crate::tui::trust_panel::read_git_branch(workspace),
            date: Utc::now().format("%Y-%m-%d").to_string(),
            writable_paths: sandbox.describe_paths(),
            posture,
            network,
            skills_catalog: empty_catalog(),
        }
    }
}

/// The catalog section body when no skills are loaded.
pub fn empty_catalog() -> String {
    "No skills are loaded for this workspace.".to_string()
}

/// Renders the template with `context`.
pub fn render(context: &PromptContext) -> String {
    let mut out = TEMPLATE.to_string();
    for (placeholder, value) in [
        ("workspace", context.workspace.as_str()),
        ("git_branch", context.git_branch.as_str()),
        ("date", context.date.as_str()),
        ("writable_paths", context.writable_paths.as_str()),
        ("posture", context.posture.as_str()),
        ("network", context.network.as_str()),
        ("skills_catalog", context.skills_catalog.as_str()),
    ] {
        out = out.replace(&format!("{{{{{placeholder}}}}}"), value);
    }
    out
}

/// Builds the v1 system prompt for a live session.
pub fn system_prompt(workspace: &Path, sandbox: &Sandbox) -> String {
    system_prompt_with_catalog(workspace, sandbox, &empty_catalog())
}

/// Builds the v1 system prompt with an explicit skill catalog.
///
/// The catalog is rendered by [`crate::skills::SkillLoader::catalog`] and is
/// re-rendered whenever the loader rescans.
pub fn system_prompt_with_catalog(workspace: &Path, sandbox: &Sandbox, catalog: &str) -> String {
    let mut context = PromptContext::for_session(workspace, sandbox);
    context.skills_catalog = catalog.to_string();
    render(&context)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PromptContext {
        PromptContext {
            workspace: "/home/user/project".to_string(),
            git_branch: "feature/x".to_string(),
            date: "2026-12-12".to_string(),
            writable_paths: "Writable paths:\n- workspace: /home/user/project".to_string(),
            posture: "bubblewrap".to_string(),
            network: "shared / unfiltered".to_string(),
            skills_catalog: "No skills are loaded for this workspace.".to_string(),
        }
    }

    #[test]
    fn renders_every_section_without_leftover_placeholders() {
        let text = render(&fixture());

        assert!(text.contains("/home/user/project"), "{text}");
        assert!(text.contains("feature/x"), "{text}");
        assert!(text.contains("2026-12-12"), "{text}");
        assert!(text.contains("bubblewrap"), "{text}");
        assert!(text.contains("shared / unfiltered"), "{text}");
        assert!(text.contains("Writable paths:"), "{text}");
        assert!(text.contains("No skills are loaded"), "{text}");
        assert!(!text.contains("{{"), "unrendered placeholder in {text}");
    }

    #[test]
    fn documents_the_one_tool_philosophy_and_bash_contract() {
        let text = render(&fixture());

        assert!(text.contains("exactly one tool, `bash`"));
        assert!(text.contains("32 KiB"));
        assert!(text.contains("64 MiB"));
        assert!(text.contains("120"));
        assert!(text.contains("3600"));
        assert!(text.contains("124"));
        assert!(text.contains("brokk ctl open_in_browser"));
        assert!(text.contains("brokk ctl notify"));
        assert!(text.contains("brokk ctl subagent"));
        assert!(text.contains("brokk ctl skill"));
        assert!(text.contains("Exit codes: `0` ok"));
    }

    #[test]
    fn empty_catalog_is_explicit() {
        assert_eq!(empty_catalog(), "No skills are loaded for this workspace.");
    }

    #[test]
    fn catalog_renders_every_skill_name_and_description_in_the_skills_section() {
        let mut context = fixture();
        context.skills_catalog = "- deploy (/skills/deploy/SKILL.md) — Deploy the app to staging\n\
             - review (/skills/review/SKILL.md) — Review a diff"
            .to_string();

        let text = render(&context);

        assert!(text.contains("## Skills"), "{text}");
        assert!(text.contains("deploy (/skills/deploy/SKILL.md) — Deploy the app to staging"));
        assert!(text.contains("review (/skills/review/SKILL.md) — Review a diff"));
        assert!(!text.contains("No skills are loaded"), "{text}");
    }
}
