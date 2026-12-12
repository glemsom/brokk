//! Provider authentication, including GitHub Copilot token reuse (tickets #7
//! and #16).
//!
//! Keys are read from the environment only. [`resolve_api_key`] names the
//! missing variable in its error so the user knows what to export.
//! [`resolve_provider_key`] adds the GitHub Copilot path: reuse `GH_TOKEN` /
//! `GITHUB_TOKEN` when exported, otherwise ask `gh auth token`. No bespoke
//! device flow, and nothing here stores or logs key material.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};

use crate::config::ProviderConfig;

/// How long to wait for `gh auth token` before giving up.
const GH_AUTH_TIMEOUT: Duration = Duration::from_secs(3);

/// Reads the API key from the environment variable named by `api_key_env`.
///
/// Returns a clear error when the variable is unset, empty, or not valid
/// Unicode. The error names the variable but never includes its value.
pub fn resolve_api_key(api_key_env: &str) -> anyhow::Result<String> {
    let variable = api_key_env.trim();
    if variable.is_empty() {
        bail!("no provider API key environment variable is configured; set `api_key_env` in config.toml");
    }

    match std::env::var(variable) {
        Ok(value) if !value.trim().is_empty() => Ok(value),
        Ok(_) => bail!("environment variable {variable} is set but empty; export a valid API key"),
        Err(std::env::VarError::NotPresent) => {
            bail!("environment variable {variable} is not set; export it with the provider API key")
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("environment variable {variable} is not valid Unicode; export the key as UTF-8")
        }
    }
}

/// Resolves the key for a provider config, including GitHub Copilot presets.
///
/// A regular provider uses `api_key_env`. A Copilot preset (name contains
/// "copilot", or `api_key_env` is empty / `GH_TOKEN` / `GITHUB_TOKEN`) uses an
/// explicitly configured custom secret variable when present, otherwise
/// `GH_TOKEN` then `GITHUB_TOKEN` from the environment, and finally
/// `gh auth token`.
pub fn resolve_provider_key(config: &ProviderConfig) -> anyhow::Result<String> {
    if !is_copilot_preset(config) {
        return resolve_api_key(&config.api_key_env);
    }

    let variable = config.api_key_env.trim();
    if !variable.is_empty() && !is_copilot_token_env(variable) && variable != "OPENAI_API_KEY" {
        // The user pointed Copilot at a custom secret variable; honor it.
        return resolve_api_key(variable);
    }

    for candidate in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(value) = std::env::var(candidate) {
            if !value.trim().is_empty() {
                return Ok(value);
            }
        }
    }

    gh_auth_token().context("resolving the GitHub Copilot token with `gh auth token`")
}

/// Returns true when this config should authenticate as GitHub Copilot.
pub fn is_copilot_preset(config: &ProviderConfig) -> bool {
    let variable = config.api_key_env.trim();
    config.name.to_ascii_lowercase().contains("copilot")
        || variable.is_empty()
        || is_copilot_token_env(variable)
}

fn is_copilot_token_env(variable: &str) -> bool {
    matches!(variable, "GH_TOKEN" | "GITHUB_TOKEN")
}

/// Runs `gh auth token` with a short timeout.
///
/// Never called by tests; it only runs when no GitHub token is exported and the
/// provider is a Copilot preset.
fn gh_auth_token() -> anyhow::Result<String> {
    let mut child = Command::new("gh")
        .args(["auth", "token"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                anyhow!(
                    "GitHub Copilot needs the `gh` CLI for authentication: install it and run `gh auth login`, or export GH_TOKEN"
                )
            } else {
                anyhow!("failed to run `gh auth token`: {error}")
            }
        })?;

    let deadline = Instant::now() + GH_AUTH_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    pipe.read_to_string(&mut stdout)
                        .context("failed to read `gh auth token` output")?;
                }
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    pipe.read_to_string(&mut stderr)
                        .context("failed to read `gh auth token` error output")?;
                }

                if !status.success() {
                    let detail = stderr.trim();
                    let detail = if detail.is_empty() {
                        format!("exit status {status}")
                    } else {
                        detail.to_string()
                    };
                    bail!(
                        "`gh auth token` failed ({detail}); run `gh auth login` or export GH_TOKEN"
                    );
                }

                let token = stdout.trim();
                if token.is_empty() {
                    bail!("`gh auth token` returned an empty token; run `gh auth login` or export GH_TOKEN");
                }
                return Ok(token.to_string());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("`gh auth token` timed out; run `gh auth login` or export GH_TOKEN");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => bail!("failed to wait for `gh auth token`: {error}"),
        }
    }
}

/// Validates a key without reading it from the environment (used by tests and
/// future Copilot token reuse where the token comes from `gh auth token`).
pub fn validate_key(variable: &str, value: Option<&str>) -> anyhow::Result<String> {
    let result: anyhow::Result<String> = match value {
        Some(value) if !value.trim().is_empty() => Ok(value.to_string()),
        Some(_) => {
            bail!("environment variable {variable} is set but empty; export a valid API key")
        }
        None => {
            bail!("environment variable {variable} is not set; export it with the provider API key")
        }
    };
    result.with_context(|| format!("resolving provider key from {variable}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WireFormat;

    /// Serializes tests that touch the process-wide GitHub token variables.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn copilot_config(api_key_env: &str) -> ProviderConfig {
        ProviderConfig {
            name: "github-copilot".to_string(),
            wire_format: WireFormat::Responses,
            api_key_env: api_key_env.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn resolves_a_present_variable() {
        let variable = "BROKK_TEST_AUTH_PRESENT";
        std::env::set_var(variable, "secret-value");

        let key = resolve_api_key(variable);

        std::env::remove_var(variable);
        assert_eq!(key.unwrap(), "secret-value");
    }

    #[test]
    fn missing_variable_names_the_environment_variable() {
        let variable = "BROKK_TEST_AUTH_MISSING";
        std::env::remove_var(variable);

        let error = resolve_api_key(variable).unwrap_err().to_string();

        assert!(error.contains(variable), "unexpected error: {error}");
    }

    #[test]
    fn empty_variable_is_an_error() {
        let variable = "BROKK_TEST_AUTH_EMPTY";
        std::env::set_var(variable, "   ");

        let error = resolve_api_key(variable).unwrap_err().to_string();

        std::env::remove_var(variable);
        assert!(error.contains(variable), "unexpected error: {error}");
    }

    #[test]
    fn empty_variable_name_is_an_error() {
        let error = resolve_api_key("").unwrap_err().to_string();

        assert!(error.contains("api_key_env"), "unexpected error: {error}");
    }

    #[test]
    fn validation_accepts_a_non_empty_value() {
        assert_eq!(validate_key("ANY", Some("k")).unwrap(), "k");
        assert!(validate_key("ANY", Some(" ")).is_err());
        assert!(validate_key("ANY", None).is_err());
    }

    #[test]
    fn detects_copilot_presets_by_name_or_env_var() {
        assert!(is_copilot_preset(&copilot_config("GH_TOKEN")));
        assert!(is_copilot_preset(&ProviderConfig {
            name: "github-copilot".to_string(),
            api_key_env: "OPENAI_API_KEY".to_string(),
            ..Default::default()
        }));
        assert!(is_copilot_preset(&ProviderConfig {
            name: "custom".to_string(),
            api_key_env: String::new(),
            ..Default::default()
        }));
        assert!(is_copilot_preset(&ProviderConfig {
            name: "custom".to_string(),
            api_key_env: "GITHUB_TOKEN".to_string(),
            ..Default::default()
        }));
        assert!(!is_copilot_preset(&ProviderConfig {
            name: "openai".to_string(),
            api_key_env: "OPENAI_API_KEY".to_string(),
            ..Default::default()
        }));
    }

    #[test]
    fn non_copilot_provider_uses_api_key_env() {
        let variable = "BROKK_TEST_AUTH_PLAIN";
        std::env::set_var(variable, "plain-key");
        let config = ProviderConfig {
            name: "openai".to_string(),
            api_key_env: variable.to_string(),
            ..Default::default()
        };

        let key = resolve_provider_key(&config);

        std::env::remove_var(variable);
        assert_eq!(key.unwrap(), "plain-key");
    }

    #[test]
    fn copilot_prefers_gh_token_env_and_does_not_run_gh() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let previous_gh = std::env::var_os("GH_TOKEN");
        let previous_github = std::env::var_os("GITHUB_TOKEN");
        std::env::set_var("GH_TOKEN", "gh-token-value");
        std::env::set_var("GITHUB_TOKEN", "github-token-value");

        let key = resolve_provider_key(&copilot_config("GH_TOKEN"));

        match previous_gh {
            Some(value) => std::env::set_var("GH_TOKEN", value),
            None => std::env::remove_var("GH_TOKEN"),
        }
        match previous_github {
            Some(value) => std::env::set_var("GITHUB_TOKEN", value),
            None => std::env::remove_var("GITHUB_TOKEN"),
        }

        assert_eq!(key.unwrap(), "gh-token-value");
    }

    #[test]
    fn copilot_falls_back_to_github_token_env() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let previous_gh = std::env::var_os("GH_TOKEN");
        let previous_github = std::env::var_os("GITHUB_TOKEN");
        std::env::remove_var("GH_TOKEN");
        std::env::set_var("GITHUB_TOKEN", "github-fallback");

        let key = resolve_provider_key(&copilot_config(""));

        match previous_gh {
            Some(value) => std::env::set_var("GH_TOKEN", value),
            None => std::env::remove_var("GH_TOKEN"),
        }
        match previous_github {
            Some(value) => std::env::set_var("GITHUB_TOKEN", value),
            None => std::env::remove_var("GITHUB_TOKEN"),
        }

        assert_eq!(key.unwrap(), "github-fallback");
    }

    #[test]
    fn copilot_uses_an_explicit_custom_secret_variable() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let variable = "BROKK_TEST_COPILOT_CUSTOM";
        let previous_gh = std::env::var_os("GH_TOKEN");
        std::env::set_var(variable, "custom-secret");
        std::env::set_var("GH_TOKEN", "should-not-win");

        let key = resolve_provider_key(&copilot_config(variable));

        std::env::remove_var(variable);
        match previous_gh {
            Some(value) => std::env::set_var("GH_TOKEN", value),
            None => std::env::remove_var("GH_TOKEN"),
        }

        assert_eq!(key.unwrap(), "custom-secret");
    }
}
