//! Versioned system prompt template rendering.
//!
//! The template lives in-repo at `templates/system_prompt.md` and is embedded
//! with `include_str!`. Rendering is a plain `{{placeholder}}` replacement:
//! deliberately simple so the prompt can be reviewed, diffed, and snapshot
//! tested without a templating dependency.
//!
//! This module renders the sections the agent loop needs: environment, the
//! one-tool philosophy, `bash` docs, the escape hatch, sandbox posture, and
//! the skills catalog.

use std::path::Path;

use chrono::Utc;

use crate::sandbox::{Posture, Sandbox};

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
    /// What the current posture allows a command to write.
    pub write_scope: String,
    /// Rendered skills catalog (or [`empty_catalog`]).
    pub skills_catalog: String,
}

impl PromptContext {
    /// Builds the context from the live workspace and sandbox, using today's
    /// date and the workspace's current git branch.
    pub fn for_session(workspace: &Path, sandbox: &Sandbox) -> Self {
        Self::new(
            workspace,
            sandbox,
            Utc::now().format("%Y-%m-%d").to_string(),
            crate::tui::trust_panel::read_git_branch(workspace),
        )
    }

    /// Builds the context with an explicit date and branch.
    ///
    /// The live entry point uses [`PromptContext::for_session`]; tests inject a
    /// fixed date/branch here so prompt snapshots stay deterministic.
    pub fn new(
        workspace: &Path,
        sandbox: &Sandbox,
        date: impl Into<String>,
        git_branch: impl Into<String>,
    ) -> Self {
        let posture = sandbox.posture().label().to_string();
        let network = if sandbox.share_net() {
            "shared / unfiltered".to_string()
        } else {
            "filtered".to_string()
        };
        let write_scope = match sandbox.posture() {
            Posture::Bubblewrap => {
                "Only the paths above are writable; the rest of the host root is read-only."
                    .to_string()
            }
            Posture::Unsafe => "The sandbox is disabled: writes are not confined to the paths \
                 above and can touch anything the user can write."
                .to_string(),
        };
        Self {
            workspace: workspace.display().to_string(),
            git_branch: git_branch.into(),
            date: date.into(),
            writable_paths: sandbox.describe_paths(),
            posture,
            network,
            write_scope,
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
        ("write_scope", context.write_scope.as_str()),
        ("skills_catalog", context.skills_catalog.as_str()),
    ] {
        out = out.replace(&format!("{{{{{placeholder}}}}}"), value);
    }
    out
}

/// Builds the system prompt for a live session.
pub fn system_prompt(workspace: &Path, sandbox: &Sandbox) -> String {
    system_prompt_with_catalog(workspace, sandbox, &empty_catalog())
}

/// Builds the system prompt with an explicit skill catalog.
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
    use crate::sandbox::REQUIRED_HOST_TOOLS;

    fn fixture_catalog() -> String {
        "- deploy — Deploy the app to staging\n- review — Review a change".to_string()
    }

    fn fixture() -> PromptContext {
        PromptContext {
            workspace: "/home/user/project".to_string(),
            git_branch: "feature/skills".to_string(),
            date: "2026-12-12".to_string(),
            writable_paths: "Writable paths:\n\
                 - workspace: /home/user/project\n\
                 - session temp: /home/user/.local/state/brokk/sessions/0193b0c4\n\
                 - extra: /home/user/shared"
                .to_string(),
            posture: "bubblewrap".to_string(),
            network: "shared / unfiltered".to_string(),
            write_scope:
                "Only the paths above are writable; the rest of the host root is read-only."
                    .to_string(),
            skills_catalog: fixture_catalog(),
        }
    }

    #[test]
    fn full_bubblewrap_prompt_snapshot() {
        insta::assert_snapshot!(render(&fixture()));
    }

    #[test]
    fn empty_catalog_prompt_snapshot() {
        let mut context = fixture();
        context.skills_catalog = empty_catalog();

        insta::assert_snapshot!(render(&context));
    }

    #[test]
    fn unsafe_posture_prompt_snapshot() {
        let mut context = fixture();
        context.posture = "unsafe".to_string();
        context.write_scope = "The sandbox is disabled: writes are not confined to the paths \
             above and can touch anything the user can write."
            .to_string();

        insta::assert_snapshot!(render(&context));
    }

    #[test]
    fn skills_section_snapshot() {
        let text = render(&fixture());
        let section = text
            .split_once("## Skills")
            .expect("skills section")
            .1
            .to_string();

        insta::assert_snapshot!(section);
    }

    #[test]
    fn renders_every_section_without_leftover_placeholders() {
        let text = render(&fixture());

        assert!(text.contains("/home/user/project"), "{text}");
        assert!(text.contains("feature/skills"), "{text}");
        assert!(text.contains("2026-12-12"), "{text}");
        assert!(text.contains("bubblewrap"), "{text}");
        assert!(text.contains("shared / unfiltered"), "{text}");
        assert!(text.contains("Writable paths:"), "{text}");
        assert!(text.contains("Deploy the app to staging"), "{text}");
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
        assert!(text.contains("killed by signal <n>"));
        assert!(text.contains("run sequentially"));
        assert!(text.contains("code-mode"));
        assert!(text.contains("brokk ctl open_in_browser"));
        assert!(text.contains("brokk ctl notify"));
        assert!(text.contains("brokk ctl subagent"));
        assert!(text.contains("brokk ctl skill"));
        assert!(text.contains("Exit codes: `0` ok"));
    }

    #[test]
    fn documents_every_boot_checked_tool_with_a_role() {
        let text = render(&fixture());

        for tool in REQUIRED_HOST_TOOLS {
            assert!(
                text.contains(&format!("`{tool}`")),
                "prompt does not document boot-checked tool {tool}: {text}"
            );
        }

        let lynx_line = text
            .lines()
            .find(|line| line.contains("`lynx`"))
            .expect("lynx line");
        assert!(
            lynx_line.contains("read web pages as plain text"),
            "lynx needs its plain-text web role: {lynx_line}"
        );
        let xdg_start = text.find("`xdg-open`").expect("xdg-open entry");
        let xdg_entry = &text[xdg_start..text.len().min(xdg_start + 300)];
        assert!(
            xdg_entry.contains("D-Bus") && xdg_entry.contains("display"),
            "xdg-open must say it may not work in-sandbox: {xdg_entry}"
        );
    }

    #[test]
    fn security_note_covers_reads_skills_and_environment_secrets() {
        let text = render(&fixture());

        assert!(text.contains("bounds writes, not\nreads"), "{text}");
        assert!(text.contains("on-disk secrets"), "{text}");
        assert!(text.contains("environment secrets"), "{text}");
        assert!(text.contains("repository content"), "{text}");
        assert!(text.contains("prompt-injection"), "{text}");
        assert!(text.contains("trusted skills"), "{text}");
    }

    #[test]
    fn empty_catalog_is_explicit() {
        assert_eq!(empty_catalog(), "No skills are loaded for this workspace.");
    }

    #[test]
    fn catalog_renders_every_skill_name_and_description_in_the_skills_section() {
        let text = render(&fixture());

        assert!(
            text.contains("- deploy — Deploy the app to staging"),
            "{text}"
        );
        assert!(text.contains("- review — Review a change"), "{text}");
    }

    #[test]
    fn skills_section_explains_activation_supplies_the_directory() {
        let text = render(&fixture());
        let section = text
            .split_once("## Skills")
            .expect("skills section")
            .1
            .split_once("Security:")
            .expect("security note after skills")
            .0;

        assert!(
            section.contains("activation payload") && section.contains("skill `directory`"),
            "skills section must explain that activation supplies the directory: {section}"
        );
        assert!(
            section.contains("already") || section.contains("short note"),
            "skills section must explain repeat activation deduplication: {section}"
        );
        assert!(
            section.contains("--force"),
            "skills section must explain forced re-rendering: {section}"
        );
        assert!(
            !section.contains("SKILL.md"),
            "skills section must not instruct direct SKILL.md reads: {section}"
        );
    }
}
