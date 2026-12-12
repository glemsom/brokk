//! Provider authentication, including GitHub Copilot token reuse (ticket #7).
//!
//! Keys are read from the environment only. [`resolve_api_key`] names the
//! missing variable in its error so the user knows what to export. Nothing here
//! stores or logs key material.

use anyhow::{bail, Context};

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
}
