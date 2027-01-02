//! Typed configuration for Brokk.
//!
//! `Config::load()` reads `~/.config/brokk/config.toml`, honoring the
//! `BROKK_CONFIG` environment variable as an override (used by tests and
//! development). A missing file yields defaults; malformed TOML is an error.
//!
//! Secrets are never stored here. The only key-related setting is
//! [`ProviderConfig::api_key_env`], the *name* of the environment variable
//! that holds the key.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Top-level Brokk configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub provider: ProviderConfig,
    /// Maximum agent turns (provider round trips) before Brokk stops (runaway guard).
    pub session_turn_cap: u32,
    pub sandbox: SandboxConfig,
    pub terminal: TerminalConfig,
    pub skills: SkillsConfig,
    pub instructions: InstructionsConfig,
    pub mcp: McpConfig,
    pub approval: ApprovalConfig,
    pub subagent_auto_close: AutoCloseMode,
    /// Maximum number of subagent jobs allowed to run in parallel; local LLM
    /// setups with limited capacity may want a smaller value.
    pub subagent_max_concurrent_jobs: usize,
    pub context_maintenance: ContextMaintenanceConfig,
}

/// Sandbox-originated control-plane methods that skip the confirmation modal.
///
/// Toggles are evaluated live by the control-plane gate; host-originated calls
/// never prompt regardless of these settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApprovalConfig {
    /// Auto-approve `open_in_browser` from the sandbox.
    pub auto_approve_open_in_browser: bool,
    /// Auto-approve `mcp_list` and `mcp_describe` from the sandbox.
    pub auto_approve_mcp_metadata: bool,
    /// Auto-approve `mcp_call` from the sandbox.
    pub auto_approve_mcp_call: bool,
    /// Auto-approve `subagent_spawn` from the sandbox.
    pub auto_approve_subagent_spawn: bool,
}

impl Default for ApprovalConfig {
    fn default() -> Self {
        Self {
            auto_approve_open_in_browser: false,
            auto_approve_mcp_metadata: true,
            auto_approve_mcp_call: false,
            auto_approve_subagent_spawn: true,
        }
    }
}

/// Safe range for [`ContextMaintenanceConfig::smart_zone_percent`].
pub const SMART_ZONE_MIN_PERCENT: u8 = 50;
pub const SMART_ZONE_MAX_PERCENT: u8 = 85;
pub const DEFAULT_SMART_ZONE_PERCENT: u8 = 75;

/// Shared range validation for load, save, and the settings editor so the
/// accepted range and message cannot drift.
pub fn validate_smart_zone_percent(value: u8) -> std::result::Result<(), String> {
    if (SMART_ZONE_MIN_PERCENT..=SMART_ZONE_MAX_PERCENT).contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "smart zone percent must be between {SMART_ZONE_MIN_PERCENT} and {SMART_ZONE_MAX_PERCENT}"
        ))
    }
}

/// Harness-owned context-maintenance settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextMaintenanceConfig {
    /// Percentage of `provider.context_window` at which automatic maintenance
    /// starts; constrained to [`SMART_ZONE_MIN_PERCENT`]..=[`SMART_ZONE_MAX_PERCENT`].
    #[serde(deserialize_with = "deserialize_smart_zone_percent")]
    pub smart_zone_percent: u8,
}

impl Default for ContextMaintenanceConfig {
    fn default() -> Self {
        Self {
            smart_zone_percent: DEFAULT_SMART_ZONE_PERCENT,
        }
    }
}

impl ContextMaintenanceConfig {
    pub fn validate(&self) -> std::result::Result<(), String> {
        validate_smart_zone_percent(self.smart_zone_percent)
    }
}

fn deserialize_smart_zone_percent<'de, D>(deserializer: D) -> std::result::Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    let value = u8::deserialize(deserializer)?;
    validate_smart_zone_percent(value).map_err(D::Error::custom)?;
    Ok(value)
}

/// Provider connection settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub name: String,
    /// API base URL, without a trailing slash.
    pub base_url: String,
    pub model: String,
    /// Wire format spoken by the endpoint.
    pub wire_format: WireFormat,
    /// Reasoning effort requested from the configured provider.
    pub reasoning_effort: ReasoningEffort,
    pub context_window: usize,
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
    Responses,
}

/// Stable identity of the bound working-context codec/provider endpoint.
///
/// Shared by the `context.codec.json` sidecar, estimator calibration, and
/// persisted maintenance state so provider, wire-format, model, or base-URL
/// changes all invalidate derived measurements together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecIdentity {
    pub provider: String,
    pub wire_format: WireFormat,
    pub model: String,
    pub base_url: String,
}

impl CodecIdentity {
    pub fn new(
        provider: impl Into<String>,
        wire_format: WireFormat,
        model: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            wire_format,
            model: model.into(),
            base_url: base_url.into(),
        }
    }
}

/// Reasoning effort level accepted by `provider.reasoning_effort`.
///
/// Wire mapping lives in `docs/architecture/runtime.md` (provider).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    #[default]
    Auto,
    None,
    Low,
    Medium,
    High,
}

impl ReasoningEffort {
    /// Every accepted level, in config/UI order.
    pub const ALL: [Self; 5] = [Self::Auto, Self::None, Self::Low, Self::Medium, Self::High];

    /// The config spelling of this level.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// Cycles to the next level (settings-pane toggle order).
    pub fn next(self) -> Self {
        let index = Self::ALL
            .iter()
            .position(|effort| *effort == self)
            .unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }

    /// The provider wire value, or `None` when the request omits the field.
    pub fn wire_value(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            explicit => Some(explicit.as_str()),
        }
    }
}

impl std::fmt::Display for ReasoningEffort {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReasoningEffort {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|effort| effort.as_str() == value)
            .ok_or_else(|| format!("unknown reasoning effort {value:?}"))
    }
}

/// Sandbox-related settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// validated and bound. See [`SANDBOX_SSH_AGENT`].
    pub ssh_agent_socket: Option<PathBuf>,
    /// Whether the host session bus Secret Service is exposed through the
    /// scoped D-Bus proxy at [`SANDBOX_KEYRING`]. Opt-in; off by default.
    ///
    /// This forwards keyring secrets readable by the user — a broader blast
    /// radius than SSH-agent forwarding's single-signing-oracle scope. See the
    /// Keyring forwarding section of `docs/architecture/sandbox.md` for the full
    /// contract and diagnostic note: in sandboxed sessions, `gh` auth
    /// failures/401s usually mean the session bus is unreachable, and
    /// re-running `gh auth login` will not fix it.
    pub forward_keyring: bool,
    /// Optional explicit host `DBUS_SESSION_BUS_ADDRESS` to proxy when
    /// [`SandboxConfig::forward_keyring`] is enabled; `None` by default.
    /// Ignored when forwarding is off. See the Keyring forwarding section of
    /// `docs/architecture/sandbox.md`.
    pub keyring_bus_address: Option<String>,
    /// Whether a user-owned shadow copy of the host `/etc/ssh` is bound
    /// read-only into the bubblewrap sandbox, fixing OpenSSH's config
    /// ownership check under the user namespace. On by default; the unsafe
    /// posture ignores it (the host `/etc/ssh` is already usable there).
    /// See the SSH client config section of `docs/architecture/sandbox.md`.
    pub shadow_ssh_config: bool,
    /// Whether `$HOME/.ssh` is covered by a tmpfs inside the sandbox, with
    /// only `config`, `known_hosts`, and `*.pub` re-bound read-only over it, so
    /// private keys are unreachable. On by default; the unsafe posture ignores
    /// it. See the SSH key hiding section of `docs/architecture/sandbox.md`.
    pub hide_ssh_keys: bool,
    /// Whether sandboxed commands keep the host network namespace.
    ///
    /// On by default, so a first session behaves as before: `devbox`, cargo,
    /// and `git fetch` need outbound access. When `false`, `--share-net` is
    /// omitted and `--unshare-all` leaves the sandbox in a fresh network
    /// namespace with no route, so `connect()` fails with ENETUNREACH. This is
    /// a kill switch, not an egress policy: it permits or denies *all* traffic,
    /// with no allowlist, because the sandbox holds no `CAP_NET_ADMIN` and
    /// cannot run netfilter rules of its own.
    pub network: bool,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            extra_writable_paths: Vec::new(),
            env_allowlist: Vec::new(),
            forward_ssh_agent: false,
            ssh_agent_socket: None,
            forward_keyring: false,
            keyring_bus_address: None,
            shadow_ssh_config: true,
            hide_ssh_keys: true,
            network: true,
        }
    }
}

/// Terminal behavior settings.
///
/// Color ownership, mouse capture, and pixel graphics are always managed by
/// Brokk and gated by the probed terminal capabilities rather than config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    pub notifications: bool,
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

/// MCP bridge configuration. User servers are trusted by configuration;
/// credentials are named via `env_from` (stdio) or `bearer_token_env` (HTTP)
/// and resolved only on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    /// Master switch for configured MCP servers.
    pub enabled: bool,
    /// Whether untrusted workspace `.mcp.json` servers may be loaded. Off by
    /// default so cloning a repository cannot start host processes.
    pub workspace_servers: bool,
    #[serde(deserialize_with = "deserialize_mcp_servers")]
    pub servers: BTreeMap<String, McpServerConfig>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            workspace_servers: false,
            servers: BTreeMap::new(),
        }
    }
}

/// Transport used to reach an MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerTransport {
    Stdio,
    Http,
}

impl McpServerTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

impl std::fmt::Display for McpServerTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One configured MCP server. Fields are transport-specific; unsupported
/// fields fail config loading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    pub transport: McpServerTransport,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Host environment variable names resolved into the child environment.
    /// Values, never names, stay out of config and logs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_from: Vec<String>,
    /// Streamable-HTTP endpoint; only valid with `transport = "http"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Host environment variable holding the optional bearer token for an
    /// HTTP server. Only the variable name is stored in config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token_env: Option<String>,
    /// Optional per-server request/connection timeout in seconds; must be > 0.
    /// Falls back to the manager default when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl McpServerConfig {
    pub fn stdio(command: impl Into<String>, args: Vec<String>, env_from: Vec<String>) -> Self {
        Self {
            transport: McpServerTransport::Stdio,
            command: command.into(),
            args,
            env_from,
            url: None,
            bearer_token_env: None,
            timeout_secs: None,
        }
    }

    pub fn http(url: impl Into<String>, bearer_token_env: Option<String>) -> Self {
        Self {
            transport: McpServerTransport::Http,
            command: String::new(),
            args: Vec::new(),
            env_from: Vec::new(),
            url: Some(url.into()),
            bearer_token_env,
            timeout_secs: None,
        }
    }

    pub(crate) fn validate(&self) -> std::result::Result<(), String> {
        if self.timeout_secs == Some(0) {
            return Err("timeout_secs must be greater than 0".to_string());
        }
        match self.transport {
            McpServerTransport::Stdio => {
                if self.command.trim().is_empty() {
                    return Err("command must not be empty".to_string());
                }
                if self.command.contains('\0') {
                    return Err("command must not contain NUL bytes".to_string());
                }
                if self.args.iter().any(|arg| arg.contains('\0')) {
                    return Err("args must not contain NUL bytes".to_string());
                }
                if self.url.is_some() {
                    return Err("`url` is only valid for transport = \"http\"".to_string());
                }
                if self.bearer_token_env.is_some() {
                    return Err(
                        "`bearer_token_env` is only valid for transport = \"http\"".to_string()
                    );
                }
                for name in &self.env_from {
                    validate_env_name(name).map_err(|_| {
                        format!("env_from entry {name:?} is not a valid environment variable name")
                    })?;
                }
            }
            McpServerTransport::Http => {
                if !self.command.trim().is_empty() {
                    return Err("`command` is only valid for transport = \"stdio\"".to_string());
                }
                if !self.args.is_empty() {
                    return Err("`args` is only valid for transport = \"stdio\"".to_string());
                }
                if !self.env_from.is_empty() {
                    return Err("`env_from` is only valid for transport = \"stdio\"".to_string());
                }
                let url = self.url.as_deref().unwrap_or("");
                validate_http_url(url)?;
                if let Some(name) = &self.bearer_token_env {
                    validate_env_name(name).map_err(|_| {
                        format!(
                            "bearer_token_env {name:?} is not a valid environment variable name"
                        )
                    })?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn validate_env_name(name: &str) -> std::result::Result<(), ()> {
    if name.is_empty()
        || name.contains('=')
        || name.contains('\0')
        || name.chars().any(char::is_whitespace)
    {
        Err(())
    } else {
        Ok(())
    }
}

/// Validates an MCP HTTP endpoint URL and returns its parsed form. Shared by
/// config/workspace validation and `HttpTransport::new` so rules and messages
/// cannot drift; secrets in userinfo never appear in the error message.
pub(crate) fn validate_http_url(value: &str) -> std::result::Result<url::Url, String> {
    if value.trim().is_empty() {
        return Err("http server requires `url`".to_string());
    }
    if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err("url must not contain whitespace or control characters".to_string());
    }
    let url = url::Url::parse(value).map_err(|_| "url is not a valid absolute URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("url must use http or https".to_string());
    }
    if url.host_str().map(str::is_empty).unwrap_or(true) {
        return Err("url must include a host".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("url must not embed credentials; use `bearer_token_env`".to_string());
    }
    Ok(url)
}

fn deserialize_mcp_servers<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, McpServerConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    let raw = BTreeMap::<String, toml::Value>::deserialize(deserializer)?;
    let mut servers = BTreeMap::new();
    for (name, value) in raw {
        if name.trim().is_empty() {
            return Err(D::Error::custom("mcp server name must not be empty"));
        }
        let config: McpServerConfig = value
            .try_into()
            .map_err(|error| D::Error::custom(format!("mcp server {name:?}: {error}")))?;
        config
            .validate()
            .map_err(|message| D::Error::custom(format!("mcp server {name:?}: {message}")))?;
        servers.insert(name, config);
    }
    Ok(servers)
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

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Successful => "successful",
            Self::All => "all",
        }
    }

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
            mcp: McpConfig::default(),
            approval: ApprovalConfig::default(),
            subagent_auto_close: AutoCloseMode::default(),
            subagent_max_concurrent_jobs: 4,
            context_maintenance: ContextMaintenanceConfig::default(),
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
            reasoning_effort: ReasoningEffort::default(),
            context_window: 200_000,
            api_key_env: "OPENAI_API_KEY".to_string(),
            vision: true,
        }
    }
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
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
        assert!(config.terminal.notifications);
        assert!(config.skills.enabled);
        assert!(config.instructions.enabled);
        assert_eq!(config.subagent_max_concurrent_jobs, 4);
        assert!(config.provider.vision);
        assert!(config.sandbox.extra_writable_paths.is_empty());
        assert!(config.sandbox.env_allowlist.is_empty());
        assert!(!config.sandbox.forward_ssh_agent);
        assert!(config.sandbox.ssh_agent_socket.is_none());
        assert!(!config.sandbox.forward_keyring);
        assert!(config.sandbox.keyring_bus_address.is_none());
        assert!(config.sandbox.shadow_ssh_config);
        assert!(config.sandbox.hide_ssh_keys);
        assert!(!config.provider.api_key_env.is_empty());
    }

    #[test]
    fn smart_zone_percent_defaults_validates_and_round_trips() {
        let config = Config::default();
        assert_eq!(config.context_maintenance.smart_zone_percent, 75);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("maintenance.toml");

        let mut configured = Config::default();
        configured.context_maintenance.smart_zone_percent = 60;
        configured.save_to(&path).unwrap();
        let serialized = std::fs::read_to_string(&path).unwrap();
        assert!(
            serialized.contains("smart_zone_percent = 60"),
            "{serialized}"
        );
        assert_eq!(Config::load_from(&path).unwrap(), configured);

        std::fs::write(&path, "[context_maintenance]\n").unwrap();
        assert_eq!(
            Config::load_from(&path)
                .unwrap()
                .context_maintenance
                .smart_zone_percent,
            75
        );

        for valid in [50, 85] {
            std::fs::write(
                &path,
                format!("[context_maintenance]\nsmart_zone_percent = {valid}\n"),
            )
            .unwrap();
            assert_eq!(
                Config::load_from(&path)
                    .unwrap()
                    .context_maintenance
                    .smart_zone_percent,
                valid
            );
        }
        for invalid in [0, 49, 86, 100] {
            std::fs::write(
                &path,
                format!("[context_maintenance]\nsmart_zone_percent = {invalid}\n"),
            )
            .unwrap();
            assert!(
                Config::load_from(&path).is_err(),
                "{invalid} must be rejected"
            );
        }
    }

    #[test]
    fn reasoning_effort_accepts_all_levels_and_defaults_to_auto() {
        assert_eq!(
            Config::default().provider.reasoning_effort,
            ReasoningEffort::Auto
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reasoning.toml");
        for (effort, text) in [
            (ReasoningEffort::Auto, "\"auto\""),
            (ReasoningEffort::None, "\"none\""),
            (ReasoningEffort::Low, "\"low\""),
            (ReasoningEffort::Medium, "\"medium\""),
            (ReasoningEffort::High, "\"high\""),
        ] {
            let config = Config {
                provider: ProviderConfig {
                    reasoning_effort: effort,
                    ..Default::default()
                },
                ..Default::default()
            };
            config.save_to(&path).unwrap();
            let serialized = std::fs::read_to_string(&path).unwrap();
            assert!(
                serialized.contains(&format!("reasoning_effort = {text}")),
                "{serialized}"
            );
            let loaded = Config::load_from(&path).unwrap();
            assert_eq!(loaded.provider.reasoning_effort, effort);
            assert_eq!(loaded, config);
        }

        std::fs::write(&path, "[provider]\nmodel = \"m\"\n").unwrap();
        assert_eq!(
            Config::load_from(&path).unwrap().provider.reasoning_effort,
            ReasoningEffort::Auto
        );
    }

    #[test]
    fn invalid_reasoning_effort_is_a_config_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invalid-reasoning.toml");
        std::fs::write(&path, "[provider]\nreasoning_effort = \"extreme\"\n").unwrap();

        let error = Config::load_from(&path).unwrap_err();

        assert!(matches!(error, Error::ConfigParse { .. }), "{error:?}");
    }

    #[test]
    fn reasoning_effort_parses_displays_and_maps_to_wire_values() {
        for (effort, label) in [
            (ReasoningEffort::Auto, "auto"),
            (ReasoningEffort::None, "none"),
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "medium"),
            (ReasoningEffort::High, "high"),
        ] {
            assert_eq!(effort.to_string(), label);
            assert_eq!(label.parse::<ReasoningEffort>().unwrap(), effort);
        }
        assert!("extreme".parse::<ReasoningEffort>().is_err());
        assert_eq!(ReasoningEffort::Auto.wire_value(), None);
        assert_eq!(ReasoningEffort::None.wire_value(), Some("none"));
        assert_eq!(ReasoningEffort::Low.wire_value(), Some("low"));
        assert_eq!(ReasoningEffort::Medium.wire_value(), Some("medium"));
        assert_eq!(ReasoningEffort::High.wire_value(), Some("high"));

        let mut effort = ReasoningEffort::Auto;
        for expected in [
            ReasoningEffort::None,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::Auto,
        ] {
            effort = effort.next();
            assert_eq!(effort, expected);
        }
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
    fn legacy_terminal_ownership_fields_are_ignored_and_not_reserialized() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal.toml");
        std::fs::write(
            &path,
            r#"
[terminal]
manage_colors = false
graphics = "off"
notifications = false
mouse_capture = false
"#,
        )
        .unwrap();

        let loaded = Config::load_from(&path).unwrap();
        assert!(!loaded.terminal.notifications);

        let text = toml::to_string_pretty(&loaded).unwrap();
        assert!(text.contains("notifications = false"));
        assert!(!text.contains("manage_colors"));
        assert!(!text.contains("graphics"));
        assert!(!text.contains("mouse_capture"));
    }

    #[test]
    fn terminal_notifications_default_true_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-missing.toml");
        std::fs::write(&path, "[provider]\nmodel = \"m\"\n").unwrap();
        assert!(Config::load_from(&path).unwrap().terminal.notifications);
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
                forward_keyring: true,
                keyring_bus_address: Some("unix:path=/run/user/1000/bus".to_string()),
                hide_ssh_keys: false,
                ..Default::default()
            },
            terminal: TerminalConfig {
                notifications: false,
            },
            skills: SkillsConfig { enabled: false },
            instructions: InstructionsConfig { enabled: false },
            mcp: McpConfig::default(),
            approval: ApprovalConfig {
                auto_approve_open_in_browser: true,
                auto_approve_mcp_metadata: false,
                auto_approve_mcp_call: true,
                auto_approve_subagent_spawn: false,
            },
            subagent_auto_close: AutoCloseMode::All,
            subagent_max_concurrent_jobs: 4,
            context_maintenance: ContextMaintenanceConfig {
                smart_zone_percent: 65,
            },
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

        // Missing field keeps the serde default, so existing configs stay valid.
        std::fs::write(&path, "[provider]\nmodel = \"m\"\n").unwrap();
        assert_eq!(
            Config::load_from(&path).unwrap().subagent_auto_close,
            AutoCloseMode::Off
        );
    }

    #[test]
    fn approval_auto_approve_defaults_and_round_trips() {
        let defaults = Config::default();
        assert!(!defaults.approval.auto_approve_open_in_browser);
        assert!(defaults.approval.auto_approve_mcp_metadata);
        assert!(!defaults.approval.auto_approve_mcp_call);
        assert!(defaults.approval.auto_approve_subagent_spawn);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approval.toml");
        let config = Config {
            approval: ApprovalConfig {
                auto_approve_open_in_browser: true,
                auto_approve_mcp_metadata: false,
                auto_approve_mcp_call: true,
                auto_approve_subagent_spawn: false,
            },
            ..Default::default()
        };
        config.save_to(&path).unwrap();
        assert_eq!(Config::load_from(&path).unwrap(), config);

        // Missing section keeps the defaults, so existing configs stay valid.
        std::fs::write(&path, "[provider]\nmodel = \"m\"\n").unwrap();
        assert_eq!(
            Config::load_from(&path).unwrap().approval,
            ApprovalConfig::default()
        );

        // Existing configs predating the browser/MCP-call toggles keep them off.
        std::fs::write(
            &path,
            "[approval]\nauto_approve_mcp_metadata = true\nauto_approve_subagent_spawn = false\n",
        )
        .unwrap();
        let loaded = Config::load_from(&path).unwrap().approval;
        assert!(!loaded.auto_approve_open_in_browser);
        assert!(loaded.auto_approve_mcp_metadata);
        assert!(!loaded.auto_approve_mcp_call);
        assert!(!loaded.auto_approve_subagent_spawn);
    }

    #[test]
    fn max_concurrent_subagent_jobs_defaults_to_four_and_round_trips() {
        assert_eq!(Config::default().subagent_max_concurrent_jobs, 4);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.toml");
        let config = Config {
            subagent_max_concurrent_jobs: 2,
            ..Default::default()
        };
        config.save_to(&path).unwrap();
        assert_eq!(Config::load_from(&path).unwrap(), config);

        // Missing field keeps the default, so existing configs stay valid.
        std::fs::write(&path, "[provider]\nmodel = \"m\"\n").unwrap();
        assert_eq!(
            Config::load_from(&path)
                .unwrap()
                .subagent_max_concurrent_jobs,
            4
        );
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

    #[test]
    fn mcp_defaults_and_missing_section_load_cleanly() {
        let config = Config::default();
        assert!(config.mcp.enabled);
        assert!(!config.mcp.workspace_servers);
        assert!(config.mcp.servers.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no-mcp.toml");
        std::fs::write(&path, "[provider]\nmodel = \"m\"\n").unwrap();
        let loaded = Config::load_from(&path).unwrap();
        assert!(loaded.mcp.enabled);
        assert!(!loaded.mcp.workspace_servers);
        assert!(loaded.mcp.servers.is_empty());
    }

    #[test]
    fn mcp_workspace_servers_defaults_off_and_round_trips() {
        assert!(!McpConfig::default().workspace_servers);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.toml");
        std::fs::write(&path, "[mcp]\nenabled = true\n[mcp.servers.docs]\ntransport = \"stdio\"\ncommand = \"python3\"\n").unwrap();
        let loaded = Config::load_from(&path).unwrap();
        assert!(loaded.mcp.enabled);
        assert!(
            !loaded.mcp.workspace_servers,
            "missing field must default off"
        );

        for enabled in [true, false] {
            let config = Config {
                mcp: McpConfig {
                    workspace_servers: enabled,
                    ..Default::default()
                },
                ..Default::default()
            };
            config.save_to(&path).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(
                text.contains(&format!("workspace_servers = {enabled}")),
                "{text}"
            );
            let round_tripped = Config::load_from(&path).unwrap();
            assert_eq!(round_tripped, config);
            assert_eq!(round_tripped.mcp.workspace_servers, enabled);
        }
    }

    #[test]
    fn mcp_stdio_server_round_trips_and_uses_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.toml");
        std::fs::write(
            &path,
            r#"
[mcp]
enabled = true

[mcp.servers.docs]
transport = "stdio"
command = "python3"
args = ["server.py"]
env_from = ["DOCS_TOKEN"]
"#,
        )
        .unwrap();
        let loaded = Config::load_from(&path).unwrap();
        let server = loaded.mcp.servers.get("docs").unwrap();
        assert_eq!(server.transport, McpServerTransport::Stdio);
        assert_eq!(server.command, "python3");
        assert_eq!(server.args, vec!["server.py"]);
        assert_eq!(server.env_from, vec!["DOCS_TOKEN"]);

        loaded.save_to(&path).unwrap();
        assert_eq!(Config::load_from(&path).unwrap(), loaded);

        std::fs::write(
            &path,
            r#"
[mcp.servers.minimal]
transport = "stdio"
command = "true"
"#,
        )
        .unwrap();
        let minimal = Config::load_from(&path).unwrap();
        let server = minimal.mcp.servers.get("minimal").unwrap();
        assert!(server.args.is_empty());
        assert!(server.env_from.is_empty());
    }

    #[test]
    fn mcp_http_server_round_trips_with_optional_bearer_env_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-http.toml");
        std::fs::write(
            &path,
            r#"
[mcp.servers.docs]
transport = "http"
url = "http://127.0.0.1:9000/mcp"
bearer_token_env = "DOCS_TOKEN"

[mcp.servers.public]
transport = "http"
url = "https://example.invalid/mcp"
"#,
        )
        .unwrap();
        let loaded = Config::load_from(&path).unwrap();
        let docs = loaded.mcp.servers.get("docs").unwrap();
        assert_eq!(docs.transport, McpServerTransport::Http);
        assert_eq!(docs.url.as_deref(), Some("http://127.0.0.1:9000/mcp"));
        assert_eq!(docs.bearer_token_env.as_deref(), Some("DOCS_TOKEN"));
        assert!(docs.command.is_empty());
        assert!(docs.args.is_empty());
        assert!(docs.env_from.is_empty());
        let public = loaded.mcp.servers.get("public").unwrap();
        assert_eq!(public.transport, McpServerTransport::Http);
        assert_eq!(public.bearer_token_env, None);

        loaded.save_to(&path).unwrap();
        assert_eq!(Config::load_from(&path).unwrap(), loaded);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("command ="));
        assert!(!text.contains("args ="));
        assert!(!text.contains("env_from ="));
    }

    #[test]
    fn mcp_timeout_secs_is_optional_positive_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-timeout.toml");
        std::fs::write(
            &path,
            r#"
[mcp.servers.docs]
transport = "stdio"
command = "python3"
timeout_secs = 7

[mcp.servers.remote]
transport = "http"
url = "http://127.0.0.1:9000/mcp"
timeout_secs = 3
"#,
        )
        .unwrap();
        let loaded = Config::load_from(&path).unwrap();
        assert_eq!(loaded.mcp.servers["docs"].timeout_secs, Some(7));
        assert_eq!(loaded.mcp.servers["remote"].timeout_secs, Some(3));

        loaded.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("timeout_secs = 7"), "{text}");
        assert!(text.contains("timeout_secs = 3"), "{text}");
        assert_eq!(Config::load_from(&path).unwrap(), loaded);

        std::fs::write(
            &path,
            "[mcp.servers.broken]\ntransport = \"stdio\"\ncommand = \"x\"\ntimeout_secs = 0\n",
        )
        .unwrap();
        let error = Config::load_from(&path).unwrap_err().to_string();
        assert!(error.contains("broken"), "{error}");
        assert!(error.contains("timeout_secs"), "{error}");

        let mut unset = McpServerConfig::stdio("x", Vec::new(), Vec::new());
        assert_eq!(unset.timeout_secs, None);
        unset.timeout_secs = Some(1);
        let round_trip = toml::to_string(&unset).unwrap();
        assert!(round_trip.contains("timeout_secs = 1"), "{round_trip}");
        let http = McpServerConfig::http("http://127.0.0.1/mcp", None);
        assert_eq!(http.timeout_secs, None);
    }

    #[test]
    fn constructors_build_stdio_and_http_servers() {
        let stdio = McpServerConfig::stdio("python3", vec!["s.py".to_string()], Vec::new());
        assert_eq!(stdio.transport, McpServerTransport::Stdio);
        assert_eq!(stdio.command, "python3");
        assert_eq!(stdio.url, None);

        let http = McpServerConfig::http("http://127.0.0.1:9000/mcp", Some("TOKEN".into()));
        assert_eq!(http.transport, McpServerTransport::Http);
        assert_eq!(http.url.as_deref(), Some("http://127.0.0.1:9000/mcp"));
        assert_eq!(http.bearer_token_env.as_deref(), Some("TOKEN"));
        assert!(http.command.is_empty());
    }

    #[test]
    fn invalid_mcp_server_entry_names_the_offending_server() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad-mcp.toml");
        for body in [
            "[mcp.servers.broken]\ntransport = \"stdio\"\n",
            "[mcp.servers.broken]\ncommand = \"x\"\n",
            "[mcp.servers.broken]\ntransport = \"carrier-pigeon\"\ncommand = \"x\"\n",
            "[mcp.servers.broken]\ntransport = \"stdio\"\ncommand = \"x\"\nenv_from = [\"BAD=NAME\"]\n",
            "[mcp.servers.broken]\ntransport = \"stdio\"\ncommand = \"x\"\napi_key = \"literal-secret\"\n",
            "[mcp.servers.broken]\ntransport = \"http\"\n",
            "[mcp.servers.broken]\ntransport = \"http\"\nurl = \"not a url\"\n",
            "[mcp.servers.broken]\ntransport = \"http\"\nurl = \"ftp://example.com/mcp\"\n",
            "[mcp.servers.broken]\ntransport = \"http\"\nurl = \"http://127.0.0.1/mcp\"\nbearer_token_env = \"BAD=NAME\"\n",
            "[mcp.servers.broken]\ntransport = \"http\"\nurl = \"http://127.0.0.1/mcp\"\ncommand = \"x\"\n",
            "[mcp.servers.broken]\ntransport = \"http\"\nurl = \"http://127.0.0.1/mcp\"\nargs = [\"x\"]\n",
            "[mcp.servers.broken]\ntransport = \"http\"\nurl = \"http://127.0.0.1/mcp\"\nenv_from = [\"TOKEN\"]\n",
            "[mcp.servers.broken]\ntransport = \"stdio\"\ncommand = \"x\"\nurl = \"http://127.0.0.1/mcp\"\n",
            "[mcp.servers.broken]\ntransport = \"stdio\"\ncommand = \"x\"\nbearer_token_env = \"TOKEN\"\n",
            "[mcp.servers.broken]\ntransport = \"http\"\nurl = \"http://user:secret@127.0.0.1/mcp\"\n",
        ] {
            std::fs::write(&path, body).unwrap();
            let error = Config::load_from(&path).unwrap_err().to_string();
            assert!(error.contains("broken"), "{body}: {error}");
        }
    }
}
