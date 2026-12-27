//! `brokk mcp` command-line surface: stateless client argument parsing, stdin
//! JSON validation, and help/list documentation.

use clap::{Args, Subcommand};
use serde_json::{json, Value};

use crate::ctl::proto::Request;

/// MCP method/protocol or tool `isError` error.
pub const EXIT_MCP_ERROR: u8 = 1;
/// Bad usage, including invalid or non-object stdin JSON (clap also uses 2).
pub const EXIT_BAD_USAGE: u8 = 2;
/// Missing `BROKK_SOCK`, connection failure, or malformed reply.
pub const EXIT_UNREACHABLE: u8 = 3;
/// Unknown MCP server or tool.
pub const EXIT_NOT_FOUND: u8 = 4;

const EXIT_CODE_HELP: &str = "\
Commands:
  brokk mcp list [--server <name>]
      List configured MCP servers and their tools as JSON.
  brokk mcp describe <server> [tool]
      Print full tool definitions for a server, or one tool's schema.
  brokk mcp call <server> <tool>
      Read one JSON object from stdin as the tool arguments (empty stdin is {})
      and print the normalized JSON result.

Exit codes:
  0  ok
  1  MCP protocol error or tool isError (message on stderr)
  2  bad usage (including invalid or non-object stdin JSON)
  3  harness unreachable (missing/nonexistent BROKK_SOCK, transport failure)
  4  unknown server or tool (message on stderr points at list/describe)

Commands may also be discovered with: brokk mcp --list";

/// Arguments for `brokk mcp`.
#[derive(Debug, Args)]
#[command(
    about = "Call MCP tools through the running session",
    long_about = "Call MCP tools through the running session.\n\n\
The socket path comes from BROKK_SOCK. brokk mcp is stateless: it loads no \
config and creates no session or sandbox. JSON arguments for `call` arrive on \
stdin and a normalized JSON result is printed on stdout.",
    after_help = EXIT_CODE_HELP
)]
pub struct McpArgs {
    /// List the available commands and exit.
    #[arg(long)]
    pub list: bool,

    #[command(subcommand)]
    pub command: Option<McpCommand>,
}

/// One `brokk mcp` command.
#[derive(Debug, Subcommand)]
pub enum McpCommand {
    /// Call a tool with one JSON object on stdin and print normalized JSON.
    Call {
        /// Configured MCP server name.
        server: String,
        /// Tool name on that server.
        tool: String,
    },

    /// List configured MCP servers and tools as JSON.
    List {
        /// Restrict the listing to one server.
        #[arg(long)]
        server: Option<String>,
    },

    /// Print full tool schemas for a server, or one tool.
    Describe {
        /// Configured MCP server name.
        server: String,
        /// Optional tool name.
        tool: Option<String>,
    },
}

/// A CLI invocation resolved to its wire method and request envelope.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedMcpRequest {
    pub method: &'static str,
    pub request: Request,
}

impl McpCommand {
    /// Resolves arguments into one wire request. `stdin` is only read for
    /// `call`; invalid or non-object JSON is a usage error (exit 2).
    pub fn prepare(&self, stdin: &str) -> Result<PreparedMcpRequest, String> {
        let (method, request) = match self {
            Self::Call { server, tool } => {
                let arguments = parse_call_arguments(stdin)?;
                (
                    "mcp_call",
                    Request::new(
                        "mcp_call",
                        json!({
                            "server": server,
                            "tool": tool,
                            "arguments": arguments,
                        }),
                    ),
                )
            }
            Self::List { server } => (
                "mcp_list",
                Request::new("mcp_list", json!({ "server": server })),
            ),
            Self::Describe { server, tool } => (
                "mcp_describe",
                Request::new(
                    "mcp_describe",
                    json!({
                        "server": server,
                        "tool": tool,
                    }),
                ),
            ),
        };
        Ok(PreparedMcpRequest { method, request })
    }
}

/// Parses `brokk mcp call` stdin: whitespace-only is `{}`, otherwise exactly
/// one JSON object. Error messages never echo the input.
pub fn parse_call_arguments(stdin: &str) -> Result<Value, String> {
    if stdin.trim().is_empty() {
        return Ok(json!({}));
    }
    let value: Value = serde_json::from_str(stdin)
        .map_err(|source| format!("stdin must be one JSON object: {source}"))?;
    match value {
        Value::Object(object) => Ok(Value::Object(object)),
        _ => Err("stdin must be a JSON object".to_string()),
    }
}

pub fn list_text() -> String {
    String::from(
        "MCP bridge commands:\n  \
         brokk mcp list [--server <name>]\n      \
         List configured servers and tools as JSON.\n  \
         brokk mcp describe <server> [tool]\n      \
         Print full tool schemas for a server or one tool.\n  \
         brokk mcp call <server> <tool>\n      \
         Read one JSON object from stdin (empty means {}) and print normalized JSON.\n\n\
         Transport: BROKK_SOCK, newline-delimited JSON (v=1).\n\
         Exit codes:\n  \
         0  ok\n  \
         1  MCP protocol error or tool isError (message on stderr)\n  \
         2  bad usage\n  \
         3  harness unreachable (missing/nonexistent BROKK_SOCK, transport failure)\n  \
         4  unknown server or tool (message on stderr points at list/describe)\n",
    )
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
        Mcp(McpArgs),
    }

    fn parse(args: &[&str]) -> McpArgs {
        let cli = TestCli::parse_from(std::iter::once("brokk").chain(args.iter().copied()));
        let TestCommand::Mcp(mcp) = cli.command;
        mcp
    }

    #[test]
    fn parses_call_with_json_arguments_and_defaults_to_empty_object() {
        let prepared = parse(&["mcp", "call", "docs", "search"])
            .command
            .unwrap()
            .prepare(r#"{"q":"rust"}"#)
            .unwrap();
        assert_eq!(prepared.method, "mcp_call");
        assert_eq!(
            prepared.request.params,
            json!({"server":"docs","tool":"search","arguments":{"q":"rust"}})
        );

        let empty = parse(&["mcp", "call", "docs", "search"])
            .command
            .unwrap()
            .prepare("  \n")
            .unwrap();
        assert_eq!(empty.request.params["arguments"], json!({}));
    }

    #[test]
    fn rejects_invalid_and_non_object_stdin() {
        for stdin in ["not json", "[]", "\"x\"", "1", "null"] {
            let error = parse(&["mcp", "call", "s", "t"])
                .command
                .unwrap()
                .prepare(stdin)
                .unwrap_err();
            assert!(!error.is_empty(), "{stdin}");
        }
    }

    #[test]
    fn parses_list_and_describe() {
        let list = parse(&["mcp", "list", "--server", "docs"])
            .command
            .unwrap()
            .prepare("")
            .unwrap();
        assert_eq!(list.method, "mcp_list");
        assert_eq!(list.request.params, json!({"server":"docs"}));

        let describe = parse(&["mcp", "describe", "docs", "search"])
            .command
            .unwrap()
            .prepare("")
            .unwrap();
        assert_eq!(describe.method, "mcp_describe");
        assert_eq!(
            describe.request.params,
            json!({"server":"docs","tool":"search"})
        );
    }

    #[test]
    fn help_text_documents_commands_and_exit_codes() {
        for needle in [
            "brokk mcp list",
            "brokk mcp describe",
            "brokk mcp call",
            "4  unknown server or tool",
        ] {
            assert!(EXIT_CODE_HELP.contains(needle), "missing {needle}");
            assert!(list_text().contains(needle), "missing {needle}");
        }
    }
}
