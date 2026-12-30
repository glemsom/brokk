//! `brokk ctl` command-line surface: argument parsing, the ergonomic CLI shape,
//! and `--list`/`--help` documentation.
//!
//! The CLI is a *thin* framer: it turns arguments into one [`Request`] and
//! hands the rest to [`super::client`]. It never creates a session, config, or
//! sandbox, so it works inside bwrap where only `BROKK_SOCK` is set.

use clap::{Args, Subcommand};
use serde_json::json;

use crate::ctl::proto::Request;

pub const EXIT_METHOD_ERROR: u8 = 1;
/// Bad command-line usage (clap also uses 2).
pub const EXIT_BAD_USAGE: u8 = 2;
/// No `BROKK_SOCK`, connection failure, or malformed reply.
pub const EXIT_UNREACHABLE: u8 = 3;

const EXIT_CODE_HELP: &str = "\
Exit codes:
  0  ok
  1  method error (message on stderr)
  2  bad usage
  3  harness unreachable (missing/nonexistent BROKK_SOCK, transport failure)

Methods may also be discovered with: brokk ctl --list";

/// Arguments for `brokk ctl`.
#[derive(Debug, Args)]
#[command(
    about = "Talk to the running session's escape-hatch socket",
    long_about = "Talk to the running session's escape-hatch socket.\n\n\
The socket path comes from BROKK_SOCK. Each call sends one newline-delimited \
JSON request and prints the result.",
    after_help = EXIT_CODE_HELP
)]
pub struct CtlArgs {
    /// List the available methods and exit.
    #[arg(long)]
    pub list: bool,

    /// Method to invoke. Use --help for the full list.
    #[command(subcommand)]
    pub method: Option<CtlMethod>,
}

/// One escape-hatch method, in its user-facing CLI shape.
#[derive(Debug, Subcommand)]
pub enum CtlMethod {
    /// Open a file (must exist) or an http/https/file URL in the browser.
    #[command(name = "open_in_browser")]
    OpenInBrowser {
        /// Local path or URL to open.
        target: String,
    },

    /// Show a desktop notification through the session bus.
    Notify {
        /// Notification title.
        #[arg(long)]
        title: String,
        /// Notification body.
        #[arg(long)]
        body: String,
    },

    /// Delegate a task to a background agent, or wait for/inspect one.
    Subagent {
        /// Spawn a subagent and print its job id.
        #[arg(long, conflicts_with_all = ["wait", "status"])]
        prompt: Option<String>,
        /// Short user-facing title for the spawned job (defaults to the
        /// prompt's opening words; requires --prompt).
        #[arg(long)]
        name: Option<String>,
        /// Block until the job finishes and print its answer.
        #[arg(long, conflicts_with_all = ["prompt", "status"])]
        wait: Option<String>,
        /// Print a one-line status for the job.
        #[arg(long, conflicts_with_all = ["prompt", "wait"])]
        status: Option<String>,
    },

    /// Print a resolved skill's canonical activation payload.
    Skill {
        /// Re-render the full payload even if the skill is already active.
        #[arg(long)]
        force: bool,
        name: String,
    },

    /// Compact the running session's working context now.
    Compact,
}

/// A CLI invocation resolved to its wire method and request envelope.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedRequest {
    /// Wire method name (`open_in_browser`, `notify`, ...).
    pub method: &'static str,
    /// Envelope sent to the harness.
    pub request: Request,
}

impl CtlMethod {
    /// Resolves this CLI shape into a wire request.
    ///
    /// Only `subagent` can fail here (it needs exactly one of `--prompt`,
    /// `--wait`, `--status`); that is a usage error (exit 2), not a method
    /// error.
    pub fn prepare(&self) -> Result<PreparedRequest, String> {
        let (method, request) = match self {
            Self::OpenInBrowser { target } => (
                "open_in_browser",
                Request::new("open_in_browser", json!({ "target": target })),
            ),
            Self::Notify { title, body } => (
                "notify",
                Request::new("notify", json!({ "title": title, "body": body })),
            ),
            Self::Subagent {
                prompt,
                name,
                wait,
                status,
            } => {
                if name.is_some() && prompt.is_none() {
                    return Err("subagent --name requires --prompt".to_string());
                }
                let selected = [prompt.as_ref(), wait.as_ref(), status.as_ref()]
                    .into_iter()
                    .flatten()
                    .count();
                if selected != 1 {
                    return Err(
                        "subagent requires exactly one of --prompt, --wait, or --status"
                            .to_string(),
                    );
                }
                if let Some(prompt) = prompt {
                    let mut params = json!({ "prompt": prompt });
                    if let Some(name) = name {
                        params["name"] = json!(name);
                    }
                    ("subagent_spawn", Request::new("subagent_spawn", params))
                } else if let Some(id) = wait {
                    (
                        "subagent_wait",
                        Request::new("subagent_wait", json!({ "id": id })),
                    )
                } else {
                    let id = status.as_ref().expect("exactly one flag selected");
                    (
                        "subagent_status",
                        Request::new("subagent_status", json!({ "id": id })),
                    )
                }
            }
            Self::Skill { name, force } => (
                "skill",
                Request::new("skill", json!({ "name": name, "force": force })),
            ),
            Self::Compact => ("compact", Request::new("compact", json!({}))),
        };
        Ok(PreparedRequest { method, request })
    }
}

pub fn list_text() -> String {
    let mut out = String::from("Escape-hatch methods:\n");
    for (signature, description) in crate::ctl::methods::method_documentation() {
        out.push_str(&format!("  brokk ctl {signature}\n      {description}\n"));
    }
    out.push_str("\nTransport: BROKK_SOCK, newline-delimited JSON (v=1).\n");
    out.push_str("Exit codes: 0 ok, 1 method error, 2 bad usage, 3 unreachable.\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    #[command(name = "brokk")]
    struct TestCli {
        #[command(subcommand)]
        command: TestCommand,
    }

    #[derive(Debug, Subcommand)]
    enum TestCommand {
        Ctl(CtlArgs),
    }

    fn parse(args: &[&str]) -> CtlArgs {
        let cli = TestCli::parse_from(std::iter::once("brokk").chain(args.iter().copied()));
        let TestCommand::Ctl(ctl) = cli.command;
        ctl
    }

    #[test]
    fn parses_open_in_browser() {
        let ctl = parse(&["ctl", "open_in_browser", "/tmp/a.png"]);
        let prepared = ctl.method.unwrap().prepare().unwrap();
        assert_eq!(prepared.method, "open_in_browser");
        assert_eq!(prepared.request.params, json!({ "target": "/tmp/a.png" }));
    }

    #[test]
    fn parses_notify() {
        let ctl = parse(&["ctl", "notify", "--title", "T", "--body", "B"]);
        let prepared = ctl.method.unwrap().prepare().unwrap();
        assert_eq!(prepared.method, "notify");
        assert_eq!(
            prepared.request.params,
            json!({ "title": "T", "body": "B" })
        );
    }

    #[test]
    fn parses_subagent_modes() {
        let cases = [
            (
                vec!["ctl", "subagent", "--prompt", "do it"],
                "subagent_spawn",
                "prompt",
                "do it",
            ),
            (
                vec!["ctl", "subagent", "--wait", "job-1"],
                "subagent_wait",
                "id",
                "job-1",
            ),
            (
                vec!["ctl", "subagent", "--status", "job-2"],
                "subagent_status",
                "id",
                "job-2",
            ),
        ];

        for (args, method, key, value) in cases {
            let prepared = parse(&args).method.unwrap().prepare().unwrap();
            assert_eq!(prepared.method, method);
            assert_eq!(prepared.request.params, json!({ key: value }));
        }
    }

    #[test]
    fn parses_subagent_spawn_with_name() {
        let prepared = parse(&[
            "ctl",
            "subagent",
            "--name",
            "Flaky test investigation",
            "--prompt",
            "do it",
        ])
        .method
        .unwrap()
        .prepare()
        .unwrap();
        assert_eq!(prepared.method, "subagent_spawn");
        assert_eq!(
            prepared.request.params,
            json!({ "prompt": "do it", "name": "Flaky test investigation" })
        );
    }

    #[test]
    fn subagent_name_requires_prompt() {
        let error = parse(&["ctl", "subagent", "--name", "Title"])
            .method
            .unwrap()
            .prepare()
            .unwrap_err();
        assert!(error.contains("requires --prompt"));
    }

    #[test]
    fn subagent_without_a_mode_is_a_usage_error() {
        let error = parse(&["ctl", "subagent"])
            .method
            .unwrap()
            .prepare()
            .unwrap_err();
        assert!(error.contains("exactly one"));
    }

    #[test]
    fn parses_skill_and_list() {
        let prepared = parse(&["ctl", "skill", "deploy"])
            .method
            .unwrap()
            .prepare()
            .unwrap();
        assert_eq!(prepared.method, "skill");
        assert_eq!(
            prepared.request.params,
            json!({ "name": "deploy", "force": false })
        );

        let forced = parse(&["ctl", "skill", "--force", "deploy"])
            .method
            .unwrap()
            .prepare()
            .unwrap();
        assert_eq!(forced.method, "skill");
        assert_eq!(
            forced.request.params,
            json!({ "name": "deploy", "force": true })
        );

        assert!(parse(&["ctl", "--list"]).list);
    }

    #[test]
    fn parses_compact_and_lists_it() {
        let prepared = parse(&["ctl", "compact"])
            .method
            .unwrap()
            .prepare()
            .unwrap();
        assert_eq!(prepared.method, "compact");
        assert_eq!(prepared.request.params, json!({}));
        assert!(list_text().contains("brokk ctl compact"), "{}", list_text());
    }

    #[test]
    fn list_documents_every_method_and_the_exit_codes() {
        let text = list_text();
        for method in crate::ctl::proto::Method::ALL {
            assert!(
                text.contains(method.name()) || text.contains("open_in_browser"),
                "missing {method:?}: {text}"
            );
        }
        for needle in [
            "open_in_browser",
            "notify",
            "subagent",
            "skill",
            "compact",
            "Exit codes",
        ] {
            assert!(text.contains(needle), "missing {needle}: {text}");
        }
    }
}
