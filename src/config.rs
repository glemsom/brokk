//! Typed configuration for Brokk.
//!
//! `Config::load()` reads `~/.config/brokk/config.toml`, honoring the
//! `BROKK_CONFIG` environment variable as an override (used by tests and
//! development). A missing file yields defaults; malformed TOML is an error.
//!
//! Secrets are never stored here. The only key-related setting is
//! [`ProviderConfig::api_key_env`], the *name* of the environment variable
//! that holds the key.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Top-level Brokk configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Provider connection settings.
    pub provider: ProviderConfig,
    /// Maximum agent turns (provider round trips) before Brokk stops (runaway guard).
    pub session_turn_cap: u32,
    /// Sandbox writable paths and extra environment variables.
    pub sandbox: SandboxConfig,
    /// Terminal color management.
    pub terminal: TerminalConfig,
    /// Skills loading.
    pub skills: SkillsConfig,
    /// `AGENTS.md` project-instruction loading.
    pub instructions: InstructionsConfig,
    /// Automatic closing of finished subagent tabs.
    pub subagent_auto_close: AutoCloseMode,
    /// System-prompt profile: mechanism-only `lean` (default) or `guided`.
    pub prompt_profile: PromptProfile,
}

/// System-prompt profile.
///
/// Both profiles retain every runtime and security boundary; `guided` adds
/// the working-efficiency and web guidance sections on top of `lean`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptProfile {
    /// Mechanism and boundaries only (default).
    #[default]
    Lean,
    /// Lean plus working-efficiency and web-access guidance.
    Guided,
}

/// Provider connection settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    /// Human-readable provider name.
    pub name: String,
    /// API base URL, without a trailing slash.
    pub base_url: String,
    /// Model identifier.
    pub model: String,
    /// Wire format spoken by the endpoint.
    pub wire_format: WireFormat,
    /// Context window in tokens, e.g. `200_000`.
    pub context_window: usize,
    /// Name of the environment variable holding the API key.
    pub api_key_env: String,
    /// Whether image attachments may be sent to this provider.
    pub vision: bool,
}

/// Supported provider wire formats.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireFormat {
    /// OpenAI-compatible `chat/completions`.
    #[default]
    Chat,
    /// OpenAI-compatible Responses API.
    Responses,
}

/// Sandbox-related settings.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
    /// Additional paths made writable inside the sandbox.
    pub extra_writable_paths: Vec<PathBuf>,
    /// Additional environment variable names passed into the sandbox.
    pub env_allowlist: Vec<String>,
    /// Whether the host SSH agent socket is forwarded into the sandbox at the
    /// fixed path [`SANDBOX_SSH_AGENT`]. Opt-in; off by default.
    pub forward_ssh_agent: bool,
    /// Explicit host agent socket to forward, bypassing the host
    /// `SSH_AUTH_SOCK`. When set, forwarding is enabled and this socket is
    /// validated and bound. Let: [`SANDBOX_SSH_AGENT`].
    pub ssh_agent_socket: Option<PathBuf>,
}

/// Terminal behavior settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    /// Whether Brokk manages the terminal's default foreground/background.
    pub manage_colors: bool,
    /// Pixel graphics policy.
    pub graphics: GraphicsMode,
    /// Animation/motion policy.
    pub motion: MotionMode,
    /// Whether desktop notifications are allowed.
    pub notifications: bool,
}

/// Pixel graphics policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphicsMode {
    /// Use the probed capability profile.
    #[default]
    Auto,
    /// Never emit graphics sequences.
    Off,
}

/// Motion/animation policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionMode {
    /// Full animations.
    #[default]
    Full,
    /// Reduce or skip animations.
    Reduced,
}

/// Skills behavior settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    /// Whether skills are loaded and exposed.
    pub enabled: bool,
}

/// `AGENTS.md` project-instruction settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InstructionsConfig {
    /// Whether `AGENTS.md` files are read and rendered into the system prompt.
    pub enabled: bool,
}

impl Default for InstructionsConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Automatic closing policy for settled subagent tabs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoCloseMode {
    /// Never auto-close a subagent tab.
    #[default]
    Off,
    /// Close tabs whose turn completed successfully; keep failures and
    /// cancellations open.
    Successful,
    /// Close every settled subagent tab, successful or not.
    All,
}

impl AutoCloseMode {
    /// Cycles to the next policy (settings-pane toggle order).
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Successful,
            Self::Successful => Self::All,
            Self::All => Self::Off,
        }
    }

    /// Short label used by the settings pane.
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Successful => "successful",
            Self::All => "all",
        }
    }

    /// One-line behavior description used by the settings pane.
    pub fn description(self) -> &'static str {
        match self {
            Self::Off => "keep finished subagent tabs",
            Self::Successful => "close successful, keep failed/cancelled",
            Self::All => "close every settled subagent tab",
        }
    }

    /// Whether a settled tab should close under this policy.
    ///
    /// `successful` is false for failed and user-cancelled turns.
    pub fn should_close(self, successful: bool) -> bool {
        match self {
            Self::Off => false,
            Self::Successful => successful,
            Self::All => true,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: ProviderConfig::default(),
            session_turn_cap: 250,
            sandbox: SandboxConfig::default(),
            terminal: TerminalConfig::default(),
            skills: SkillsConfig::default(),
            instructions: InstructionsConfig::default(),
            subagent_auto_close: AutoCloseMode::default(),
            prompt_profile: PromptProfile::default(),
        }
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            name: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            model: "gpt-5".to_string(),
            wire_format: WireFormat::default(),
            context_window: 200_000,
            api_key_env: "OPENAI_API_KEY".to_string(),
            vision: true,
        }
    }
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            manage_colors: true,
            graphics: GraphicsMode::Auto,
            motion: MotionMode::Full,
            notifications: true,
        }
    }
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl Config {
    /// Returns the config path: `BROKK_CONFIG` when set and non-empty,
    /// otherwise `~/.config/brokk/config.toml`.
    pub fn path() -> PathBuf {
        match std::env::var_os("BROKK_CONFIG") {
            Some(value) if !value.is_empty() => PathBuf::from(value),
            _ => dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from(".config"))
                .join("brokk")
                .join("config.toml"),
        }
    }

    /// Loads the configuration from [`Config::path`].
    pub fn load() -> Result<Self> {
        Self::load_from(&Self::path())
    }

    /// Loads configuration from an explicit path.
    ///
    /// A missing file returns defaults; any other read failure or malformed
    /// TOML is an error.
    pub fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|source| Error::ConfigParse {
                path: path.to_path_buf(),
                source,
            }),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(Error::ConfigRead {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Saves the configuration to [`Config::path`], creating parent
    /// directories as needed.
    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::path())
    }

    /// Saves the configuration to an explicit path.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| Error::ConfigWrite {
                path: path.to_path_buf(),
                source,
            })?;
        }
        std::fs::write(path, text).map_err(|source| Error::ConfigWrite {
            path: path.to_path_buf(),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_architecture_contract() {
        let config = Config::default();
        assert_eq!(config.session_turn_cap, 250);
        assert_eq!(config.provider.context_window, 200_000);
        assert_eq!(config.provider.wire_format, WireFormat::Chat);
        assert!(config.terminal.manage_colors);
        assert_eq!(config.terminal.graphics, GraphicsMode::Auto);
        assert_eq!(config.terminal.motion, MotionMode::Full);
        assert!(config.terminal.notifications);
        assert!(config.skills.enabled);
        assert!(config.instructions.enabled);
        assert_eq!(config.prompt_profile, PromptProfile::Lean);
        assert!(config.provider.vision);
        assert!(config.sandbox.extra_writable_paths.is_empty());
        assert!(config.sandbox.env_allowlist.is_empty());
        assert!(!config.sandbox.forward_ssh_agent);
        assert!(config.sandbox.ssh_agent_socket.is_none());
        assert!(!config.provider.api_key_env.is_empty());
    }

    #[test]
    fn missing_file_loads_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist.toml");

        let loaded = Config::load_from(&path).unwrap();

        assert_eq!(loaded, Config::default());
    }

    #[test]
    fn malformed_toml_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.toml");
        std::fs::write(&path, "provider = [this is not toml").unwrap();

        let error = Config::load_from(&path).unwrap_err();

        assert!(matches!(error, Error::ConfigParse { .. }));
    }

    #[test]
    fn partial_config_fills_in_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.toml");
        std::fs::write(
            &path,
            r#"
[provider]
model = "custom-model"
"#,
        )
        .unwrap();

        let loaded = Config::load_from(&path).unwrap();

        assert_eq!(loaded.provider.model, "custom-model");
        assert_eq!(loaded.provider.wire_format, WireFormat::Chat);
        assert_eq!(loaded.session_turn_cap, 250);
    }

    #[test]
    fn terminal_modes_use_snake_case_and_default_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal.toml");
        std::fs::write(
            &path,
            r#"
[terminal]
graphics = "off"
motion = "reduced"
notifications = false
"#,
        )
        .unwrap();

        let loaded = Config::load_from(&path).unwrap();
        assert_eq!(loaded.terminal.graphics, GraphicsMode::Off);
        assert_eq!(loaded.terminal.motion, MotionMode::Reduced);
        assert!(!loaded.terminal.notifications);
        // Missing `manage_colors` keeps its default.
        assert!(loaded.terminal.manage_colors);

        let text = toml::to_string_pretty(&loaded).unwrap();
        assert!(text.contains("graphics = \"off\""));
        assert!(text.contains("motion = \"reduced\""));
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.toml");

        let config = Config {
            provider: ProviderConfig {
                name: "copilot".to_string(),
                wire_format: WireFormat::Responses,
                ..Default::default()
            },
            session_turn_cap: 42,
            sandbox: SandboxConfig {
                extra_writable_paths: vec![PathBuf::from("/tmp/extra")],
                env_allowlist: vec!["CARGO_HOME".to_string()],
                ..Default::default()
            },
            terminal: TerminalConfig {
                manage_colors: false,
                graphics: GraphicsMode::Off,
                motion: MotionMode::Reduced,
                notifications: false,
            },
            skills: SkillsConfig { enabled: false },
            instructions: InstructionsConfig { enabled: false },
            subagent_auto_close: AutoCloseMode::All,
            prompt_profile: PromptProfile::Guided,
        };

        config.save_to(&path).unwrap();
        let loaded = Config::load_from(&path).unwrap();

        assert_eq!(loaded, config);
    }

    #[test]
    fn auto_close_defaults_off_and_round_trips_all_modes() {
        assert_eq!(Config::default().subagent_auto_close, AutoCloseMode::Off);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auto-close.toml");
        for (mode, text) in [
            (AutoCloseMode::Off, "\"off\""),
            (AutoCloseMode::Successful, "\"successful\""),
            (AutoCloseMode::All, "\"all\""),
        ] {
            let config = Config {
                subagent_auto_close: mode,
                ..Default::default()
            };
            config.save_to(&path).unwrap();
            let serialized = std::fs::read_to_string(&path).unwrap();
            assert!(
                serialized.contains(&format!("subagent_auto_close = {text}")),
                "{serialized}"
            );
            assert_eq!(Config::load_from(&path).unwrap(), config);
        }

        // Missing field keeps the serde default, so old configs stay valid.
        std::fs::write(&path, "[provider]\nmodel = \"m\"\n").unwrap();
        assert_eq!(
            Config::load_from(&path).unwrap().subagent_auto_close,
            AutoCloseMode::Off
        );
    }

    #[test]
    fn prompt_profile_defaults_to_lean_and_round_trips_both_values() {
        assert_eq!(Config::default().prompt_profile, PromptProfile::Lean);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prompt-profile.toml");
        for (profile, text) in [
            (PromptProfile::Lean, "\"lean\""),
            (PromptProfile::Guided, "\"guided\""),
        ] {
            let config = Config {
                prompt_profile: profile,
                ..Default::default()
            };
            config.save_to(&path).unwrap();
            let serialized = std::fs::read_to_string(&path).unwrap();
            assert!(
                serialized.contains(&format!("prompt_profile = {text}")),
                "{serialized}"
            );
            assert_eq!(Config::load_from(&path).unwrap(), config);
        }

        // Old configs without the field load as lean.
        std::fs::write(&path, "[provider]\nmodel = \"m\"\n").unwrap();
        assert_eq!(
            Config::load_from(&path).unwrap().prompt_profile,
            PromptProfile::Lean
        );
    }

    #[test]
    fn unknown_prompt_profile_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad-profile.toml");
        std::fs::write(&path, "prompt_profile = \"verbose\"\n").unwrap();

        let error = Config::load_from(&path).unwrap_err();

        assert!(matches!(error, Error::ConfigParse { .. }), "{error:?}");
    }

    #[test]
    fn saved_file_never_contains_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::env::set_var("BROKK_TEST_SECRET", "super-secret-value");
        let config = Config {
            provider: ProviderConfig {
                api_key_env: "BROKK_TEST_SECRET".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };

        config.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();

        assert!(text.contains("api_key_env"));
        assert!(!text.contains("super-secret-value"));
        std::env::remove_var("BROKK_TEST_SECRET");
    }

    #[test]
    fn brokk_config_env_var_overrides_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("override.toml");
        let config = Config {
            session_turn_cap: 7,
            ..Default::default()
        };
        config.save_to(&path).unwrap();

        let previous = std::env::var_os("BROKK_CONFIG");
        std::env::set_var("BROKK_CONFIG", &path);
        let loaded = Config::load().unwrap();
        match previous {
            Some(value) => std::env::set_var("BROKK_CONFIG", value),
            None => std::env::remove_var("BROKK_CONFIG"),
        }

        assert_eq!(loaded.session_turn_cap, 7);
    }
}
