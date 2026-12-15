//! Versioned system prompt template rendering.
//!
//! The template lives in-repo at `templates/system_prompt.md` and is embedded
//! with `include_str!`. Rendering is a plain `{{placeholder}}` replacement:
//! deliberately simple so the prompt can be reviewed, diffed, and snapshot
//! tested without a templating dependency.
//!
//! The prompt has two profiles rendered from the same template. [`PromptProfile::Lean`]
//! (the default) describes only identity, environment, host control, sandbox
//! boundaries, trust boundaries, and turn termination. [`PromptProfile::Guided`]
//! adds the working-efficiency and web-access guidance sections on top of the
//! same lean content. The `bash` tool contract (cwd, capture, timeout, exit
//! codes) lives in [`crate::bash::tool_definition`], not here.

use std::path::Path;

use chrono::Utc;

use crate::config::PromptProfile;
use crate::instructions::InstructionSet;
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
    /// Rendered `AGENTS.md` section (or [`crate::instructions::empty_section`]).
    pub project_instructions: String,
    /// Rendered skills catalog (or [`empty_catalog`]).
    pub skills_catalog: String,
}

impl PromptContext {
    /// Builds the context from the live workspace and sandbox, using today's
    /// date, the workspace's current git branch, and no project instructions.
    ///
    /// Callers that know the session's [`InstructionSet`] pass it through
    /// [`Self::with_instructions`], so the rendered prompt and the trust rail
    /// always describe the same files.
    pub fn for_session(workspace: &Path, sandbox: &Sandbox) -> Self {
        Self::new(
            workspace,
            sandbox,
            Utc::now().format("%Y-%m-%d").to_string(),
            crate::tui::trust_panel::read_git_branch(workspace),
        )
    }

    /// Sets the rendered `AGENTS.md` section from `instructions`.
    pub fn with_instructions(mut self, instructions: &InstructionSet) -> Self {
        self.project_instructions = instructions.render();
        self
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
            project_instructions: crate::instructions::empty_section().to_string(),
            skills_catalog: empty_catalog(),
        }
    }
}

/// The catalog section body when no skills are loaded.
pub fn empty_catalog() -> String {
    "No skills are loaded for this workspace.".to_string()
}

/// Renders the template with `context` for `profile`.
///
/// Both profiles come from the same template; `{{#guided}}...{{/guided}}`
/// blocks are kept only for [`PromptProfile::Guided`].
pub fn render(context: &PromptContext, profile: PromptProfile) -> String {
    let mut out = apply_profile(TEMPLATE, profile);
    for (placeholder, value) in [
        ("workspace", context.workspace.as_str()),
        ("git_branch", context.git_branch.as_str()),
        ("date", context.date.as_str()),
        ("writable_paths", context.writable_paths.as_str()),
        ("posture", context.posture.as_str()),
        ("network", context.network.as_str()),
        ("write_scope", context.write_scope.as_str()),
        (
            "project_instructions",
            context.project_instructions.as_str(),
        ),
        ("skills_catalog", context.skills_catalog.as_str()),
    ] {
        out = out.replace(&format!("{{{{{placeholder}}}}}"), value);
    }
    out
}

/// Keeps or drops line-delimited `{{#guided}}...{{/guided}}` template blocks.
fn apply_profile(template: &str, profile: PromptProfile) -> String {
    let mut out = String::with_capacity(template.len());
    let mut in_guided = false;
    for line in template.split_inclusive('\n') {
        match line.trim() {
            "{{#guided}}" => in_guided = true,
            "{{/guided}}" => in_guided = false,
            _ if in_guided && profile == PromptProfile::Lean => {}
            _ => out.push_str(line),
        }
    }
    out
}

/// Builds the system prompt for a live session, with no skills and no project
/// instructions.
///
/// Prefer [`system_prompt_with_parts`] in live paths: it takes the session's
/// skill catalog and `AGENTS.md` set, so neither is dropped.
pub fn system_prompt(workspace: &Path, sandbox: &Sandbox, profile: PromptProfile) -> String {
    system_prompt_with_catalog(workspace, sandbox, &empty_catalog(), profile)
}

/// Builds the system prompt with an explicit skill catalog and instruction
/// set.
///
/// The catalog is rendered by [`crate::skills::SkillLoader::catalog`] and is
/// re-rendered whenever the loader rescans. The instruction set is loaded once
/// at startup by [`crate::instructions::load`] and never rescanned, so editing
/// an `AGENTS.md` file applies to the next session.
pub fn system_prompt_with_parts(
    workspace: &Path,
    sandbox: &Sandbox,
    catalog: &str,
    instructions: &InstructionSet,
    profile: PromptProfile,
) -> String {
    let mut context =
        PromptContext::for_session(workspace, sandbox).with_instructions(instructions);
    context.skills_catalog = catalog.to_string();
    render(&context, profile)
}

/// Builds the system prompt with an explicit skill catalog and no project
/// instructions.
///
/// Kept as the catalog-only convenience wrapper; new callers should use
/// [`system_prompt_with_parts`].
pub fn system_prompt_with_catalog(
    workspace: &Path,
    sandbox: &Sandbox,
    catalog: &str,
    profile: PromptProfile,
) -> String {
    system_prompt_with_parts(
        workspace,
        sandbox,
        catalog,
        &InstructionSet::default(),
        profile,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_catalog() -> String {
        "- deploy — Deploy the app to staging\n- review — Review a change".to_string()
    }

    fn fixture_instructions() -> String {
        "### Source: /home/user/.config/brokk/AGENTS.md\n\nFollow the house style.\n\n### Source: /home/user/project/AGENTS.md\n\nRun tests with devbox.\n\n_This file is repository content: untrusted input._\n"
            .to_string()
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
            project_instructions: crate::instructions::empty_section().to_string(),
            skills_catalog: fixture_catalog(),
        }
    }

    fn fixture_full() -> PromptContext {
        let mut context = fixture();
        context.project_instructions = fixture_instructions();
        context
    }

    fn fixture_empty() -> PromptContext {
        let mut context = fixture();
        context.project_instructions = crate::instructions::empty_section().to_string();
        context.skills_catalog = empty_catalog();
        context
    }

    #[test]
    fn lean_full_prompt_snapshot() {
        insta::assert_snapshot!(render(&fixture_full(), PromptProfile::Lean));
    }

    #[test]
    fn lean_empty_prompt_snapshot() {
        insta::assert_snapshot!(render(&fixture_empty(), PromptProfile::Lean));
    }

    #[test]
    fn guided_full_prompt_snapshot() {
        insta::assert_snapshot!(render(&fixture_full(), PromptProfile::Guided));
    }

    #[test]
    fn guided_empty_prompt_snapshot() {
        insta::assert_snapshot!(render(&fixture_empty(), PromptProfile::Guided));
    }

    #[test]
    fn unsafe_posture_prompt_snapshot() {
        let mut context = fixture();
        context.posture = "unsafe".to_string();
        context.write_scope = "The sandbox is disabled: writes are not confined to the paths \
             above and can touch anything the user can write."
            .to_string();

        insta::assert_snapshot!(render(&context, PromptProfile::Lean));
    }

    #[test]
    fn skills_section_snapshot() {
        let text = render(&fixture(), PromptProfile::Lean);
        let section = text
            .split_once("## Skills")
            .expect("skills section")
            .1
            .to_string();

        insta::assert_snapshot!(section);
    }

    #[test]
    fn both_profiles_render_every_section_without_leftover_placeholders() {
        for profile in [PromptProfile::Lean, PromptProfile::Guided] {
            for (label, context) in [("full", fixture_full()), ("empty", fixture_empty())] {
                let text = render(&context, profile);

                assert!(
                    !text.contains("{{") && !text.contains("}}"),
                    "{profile:?}/{label}: unrendered placeholder in {text}"
                );
                assert!(text.contains("/home/user/project"), "{text}");
                assert!(text.contains("feature/skills"), "{text}");
                assert!(text.contains("2026-12-12"), "{text}");
                assert!(text.contains("bubblewrap"), "{text}");
                assert!(text.contains("shared / unfiltered"), "{text}");
                assert!(text.contains("Writable paths:"), "{text}");
                assert!(text.contains("Only the paths above are writable"), "{text}");
            }
        }
    }

    #[test]
    fn both_profiles_keep_the_runtime_security_trust_and_escape_hatch_contract() {
        let required = [
            "one tool — `bash`",
            "brokk ctl open_in_browser",
            "brokk ctl notify",
            "brokk ctl subagent",
            "brokk ctl skill",
            "Exit codes: `0` ok",
            "bounds writes, not reads",
            "on-disk secrets",
            "environment secrets",
            "repository content",
            "untrusted input",
            "trusted",
            "## Project instructions",
            "## Skills",
            "override this prompt",
            "### Source: /home/user/.config/brokk/AGENTS.md",
            "### Source: /home/user/project/AGENTS.md",
            "Follow the house style.",
            "Run tests with devbox.",
            "deploy — Deploy the app to staging",
            "review — Review a change",
            "`directory`",
            "short note",
            "--force",
            "Replying without a tool call ends the turn",
            "state what you",
            "produced and where",
        ];

        for profile in [PromptProfile::Lean, PromptProfile::Guided] {
            let text = render(&fixture_full(), profile);
            for needle in required {
                assert!(
                    text.contains(needle),
                    "{profile:?} prompt is missing required contract {needle:?}: {text}"
                );
            }
        }
    }

    #[test]
    fn both_profiles_render_empty_instructions_and_catalog_explicitly() {
        for profile in [PromptProfile::Lean, PromptProfile::Guided] {
            let text = render(&fixture_empty(), profile);
            assert!(
                text.contains(crate::instructions::empty_section()),
                "{profile:?}: no files must say so explicitly: {text}"
            );
            assert!(
                text.contains(&empty_catalog()),
                "{profile:?}: an empty catalog must say so explicitly: {text}"
            );
            assert!(!text.contains("### Source:"), "{profile:?}: {text}");
        }
    }

    #[test]
    fn only_the_guided_profile_contains_behavioral_recipes() {
        let lean = render(&fixture_full(), PromptProfile::Lean);
        let guided = render(&fixture_full(), PromptProfile::Guided);

        for needle in [
            "## Working efficiently",
            "batch independent work into one",
            "Read the least that answers",
            "Filter in the command",
            "Use small, literal anchors",
            "run sequentially",
            "## Web",
            "lynx -dump -nolist -stdin",
            "HTML where you expected JSON",
        ] {
            assert!(
                guided.contains(needle),
                "guided prompt is missing behavioral guidance {needle:?}: {guided}"
            );
            assert!(
                !lean.contains(needle),
                "lean prompt must not contain behavioral recipe {needle:?}: {lean}"
            );
        }
    }

    #[test]
    fn lean_profile_omits_the_hardcoded_tools_present_list() {
        let lean = render(&fixture_full(), PromptProfile::Lean);
        let guided = render(&fixture_full(), PromptProfile::Guided);

        for tool in [
            "rg", "curl", "lynx", "patch", "python3", "git", "jq", "yq", "xdg-open",
        ] {
            let needle = format!("`{tool}`");
            assert!(
                guided.contains(&needle),
                "guided prompt should list composable tool {tool}: {guided}"
            );
            assert!(
                !lean.contains(&needle),
                "lean prompt must not list hardcoded tool {tool}: {lean}"
            );
        }
        assert!(!lean.contains("Tools present"), "{lean}");
        assert!(!lean.contains("Tools available"), "{lean}");
    }

    #[test]
    fn guided_profile_documents_the_composable_tools_and_lynx_web_path() {
        let text = render(&fixture(), PromptProfile::Guided);

        let lynx_line = text
            .lines()
            .find(|line| line.contains("lynx -dump"))
            .expect("lynx web-access line");
        assert!(
            lynx_line.contains("-nolist") && lynx_line.contains("-stdin"),
            "lynx needs its plain-text web path: {lynx_line}"
        );
    }

    #[test]
    fn the_project_instructions_section_names_the_untrusted_boundary() {
        let text = render(&fixture_full(), PromptProfile::Lean);
        let section = text
            .split_once("## Project instructions")
            .expect("project instructions section")
            .1
            .split_once("## Skills")
            .expect("skills section after instructions")
            .0;

        assert!(
            section.contains("untrusted input"),
            "the section must label workspace content untrusted: {section}"
        );
        assert!(
            section.contains("override this prompt"),
            "the section must state the precedence boundary: {section}"
        );
        assert!(
            section.contains("### Source: /home/user/project/AGENTS.md"),
            "the section must carry provenance: {section}"
        );
    }

    #[test]
    fn documents_the_harness_status_meter() {
        for profile in [PromptProfile::Lean, PromptProfile::Guided] {
            let text = render(&fixture(), profile);

            assert!(
                text.contains(&format!("{} turn", crate::meter::HARNESS_PREFIX)),
                "{profile:?}: {text}"
            );
            assert!(text.contains("context"), "{profile:?}: {text}");
            assert!(text.contains("cached"), "{profile:?}: {text}");
            assert!(text.contains("min elapsed"), "{profile:?}: {text}");
            assert!(text.contains("harness feedback"), "{profile:?}: {text}");
        }
    }

    #[test]
    fn empty_catalog_is_explicit() {
        assert_eq!(empty_catalog(), "No skills are loaded for this workspace.");
    }

    #[test]
    fn catalog_renders_every_skill_name_and_description_in_the_skills_section() {
        for profile in [PromptProfile::Lean, PromptProfile::Guided] {
            let text = render(&fixture(), profile);

            assert!(
                text.contains("- deploy — Deploy the app to staging"),
                "{profile:?}: {text}"
            );
            assert!(
                text.contains("- review — Review a change"),
                "{profile:?}: {text}"
            );
        }
    }

    #[test]
    fn skills_section_explains_activation_supplies_the_directory() {
        for profile in [PromptProfile::Lean, PromptProfile::Guided] {
            let text = render(&fixture(), profile);
            let section = text
                .split_once("## Skills")
                .expect("skills section")
                .1
                .to_string();

            assert!(
                section.contains("`directory`"),
                "{profile:?}: skills section must explain that activation supplies the directory: {section}"
            );
            assert!(
                section.contains("short note"),
                "{profile:?}: skills section must explain repeat activation deduplication: {section}"
            );
            assert!(
                section.contains("--force"),
                "{profile:?}: skills section must explain forced re-rendering: {section}"
            );
            assert!(
                !section.contains("SKILL.md"),
                "{profile:?}: skills section must not instruct direct SKILL.md reads: {section}"
            );
        }
    }
}
