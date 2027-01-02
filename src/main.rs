//! Brokk command-line entry point.

use std::fmt::Write as _;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, RwLock};

use clap::{Args, Parser, Subcommand};
use serde_json::Value;

use brokk::config::{Config, WireFormat};
use brokk::ctl::{
    cli, client, CompactCtl, CompactRequest, ControlPlaneApprovalRequest, ControlPlaneGate,
    CtlArgs, CtlErrorKind, CtlHandler, CtlServer, HostCtl, SkillCtl,
};
use brokk::instructions;
use brokk::mcp::{McpArgs, McpCtl, McpManager};
use brokk::sandbox::{Posture, Sandbox};
use brokk::session::{Session, SessionMeta, TranscriptEvent};
use brokk::sessions::{self, SessionInspection, VerifyIssue};
use brokk::skills::SkillLoader;
use brokk::subagent::{CtlHandlerFactory, SubagentCtl, SubagentManager, SubagentManagerParams};
use brokk::tui::{self, SkillInvocation, TuiDeps};

/// Brokk: a terminal-native AI assistant for GNU/Linux.
#[derive(Debug, Parser)]
#[command(name = "brokk", version, about, long_about = None)]
struct Cli {
    /// Opt out of the sandbox for this entire session (runs bash with your
    /// privileges). Launching with this flag is the acknowledgement.
    #[arg(long)]
    yolo_unsafe: bool,

    /// Use an explicit config file instead of `~/.config/brokk/config.toml`.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Forward the host SSH agent into the sandbox for this session (in
    /// addition to `sandbox.forward_ssh_agent`). Off by default.
    #[arg(long)]
    ssh_agent: bool,

    /// Continue an earlier session: bare `--resume` opens the most recent one,
    /// `--resume <SELECTOR>` opens a session path, UUID, or unique prefix.
    #[arg(long, value_name = "SELECTOR")]
    resume: Option<Option<String>>,

    /// Escape-hatch client for the running session.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Talk to the running session's escape-hatch socket.
    Ctl(CtlArgs),
    /// Call MCP tools through the running session.
    Mcp(McpArgs),
    /// Inspect recorded sessions (list, show, verify).
    Sessions(SessionsArgs),
}

#[derive(Debug, Args)]
struct SessionsArgs {
    /// Sessions directory (default: $XDG_STATE_HOME/brokk/sessions).
    #[arg(long, value_name = "DIR", global = true)]
    root: Option<PathBuf>,

    #[command(subcommand)]
    command: SessionsCommand,
}

#[derive(Debug, Subcommand)]
enum SessionsCommand {
    /// List sessions, newest first.
    List,
    /// Show session metadata, transcript events, and verification findings.
    Show {
        /// Session directory, full UUID, or unique UUID prefix.
        #[arg(value_name = "SESSION")]
        selector: String,
    },
    /// Verify metadata and tool-call pairing for one session.
    Verify {
        /// Session directory, full UUID, or unique UUID prefix.
        #[arg(value_name = "SESSION")]
        selector: String,
    },
}

fn main() -> ExitCode {
    // The TUI owns stdout, so warnings (malformed skills, failed transcript
    // writes) go to a file under the state dir. Keep the writer alive for the
    // whole process.
    let _log_guard = brokk::logging::init();

    let cli = Cli::parse();

    match cli.command {
        Some(Command::Ctl(args)) => run_ctl(args),
        Some(Command::Mcp(args)) => run_mcp(args),
        Some(Command::Sessions(args)) => run_sessions(args),
        None => run(cli),
    }
}

fn run_sessions(args: SessionsArgs) -> ExitCode {
    let root = args.root.unwrap_or_else(sessions::default_root);
    match args.command {
        SessionsCommand::List => run_sessions_list(&root),
        SessionsCommand::Show { selector } => run_sessions_show(&root, &selector),
        SessionsCommand::Verify { selector } => run_sessions_verify(&root, &selector),
    }
}

fn run_sessions_list(root: &Path) -> ExitCode {
    let summaries = match sessions::list_sessions(root) {
        Ok(summaries) => summaries,
        Err(error) => {
            eprintln!("brokk sessions: {error}");
            return ExitCode::from(1);
        }
    };
    if summaries.is_empty() {
        println!("no sessions found");
        return ExitCode::SUCCESS;
    }

    println!(
        "{:<36}  {:<24}  {:>6}  {:<30}  PARENT",
        "ID", "CREATED", "EVENTS", "WORKSPACE"
    );
    for summary in summaries {
        let meta = summary.meta.as_ref();
        let created = meta
            .map(|meta| meta.created_at.as_str())
            .filter(|created| !created.is_empty())
            .unwrap_or("-");
        let workspace = meta
            .and_then(|meta| meta.workspace.as_deref())
            .unwrap_or("-");
        let parent = meta
            .and_then(|meta| meta.parent_session_id.as_deref())
            .unwrap_or("-");
        println!(
            "{:<36}  {:<24}  {:>6}  {:<30}  {}",
            summary.id, created, summary.event_count, workspace, parent
        );
    }
    ExitCode::SUCCESS
}

fn run_sessions_show(root: &Path, selector: &str) -> ExitCode {
    let dir = match sessions::resolve_session(root, selector) {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("brokk sessions: {error}");
            return ExitCode::from(1);
        }
    };
    let inspection = match sessions::inspect_session(&dir) {
        Ok(inspection) => inspection,
        Err(error) => {
            eprintln!("brokk sessions: {error}");
            return ExitCode::from(1);
        }
    };

    print_session_metadata(&inspection.dir, inspection.meta.as_ref());
    for event in &inspection.events {
        print!("{}", render_event(event));
    }
    if !inspection.malformed.is_empty() {
        println!("Malformed lines: {}", inspection.malformed.len());
        for line in &inspection.malformed {
            println!("  line {}: {}", line.line, line.error);
        }
    }
    if inspection.issues.is_empty() {
        println!(
            "Verify: OK ({} events, {} tool calls)",
            inspection.event_count,
            tool_call_count(&inspection)
        );
    } else {
        println!("Verify issues: {}", inspection.issues.len());
        for issue in &inspection.issues {
            println!("  {}", format_issue(issue));
        }
    }
    ExitCode::SUCCESS
}

fn run_sessions_verify(root: &Path, selector: &str) -> ExitCode {
    let dir = match sessions::resolve_session(root, selector) {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("brokk sessions: {error}");
            return ExitCode::from(1);
        }
    };
    let inspection = match sessions::inspect_session(&dir) {
        Ok(inspection) => inspection,
        Err(error) => {
            eprintln!("brokk sessions: {error}");
            return ExitCode::from(1);
        }
    };
    if inspection.is_clean() {
        println!(
            "OK {}: {} events, {} tool calls",
            session_id(&inspection.dir, inspection.meta.as_ref()),
            inspection.event_count,
            tool_call_count(&inspection)
        );
        ExitCode::SUCCESS
    } else {
        for issue in &inspection.issues {
            println!("{}", format_issue(issue));
        }
        ExitCode::from(1)
    }
}

fn session_id(dir: &Path, meta: Option<&SessionMeta>) -> String {
    meta.map(|meta| meta.session_id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| {
            dir.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("session")
                .to_string()
        })
}

fn print_session_metadata(dir: &Path, meta: Option<&SessionMeta>) {
    println!("Session: {}", session_id(dir, meta));
    println!("Dir: {}", dir.display());
    let Some(meta) = meta else {
        println!("Metadata: unavailable");
        return;
    };
    println!("Schema version: {}", meta.schema_version);
    println!("Brokk version: {}", meta.brokk_version);
    println!("Created: {}", meta.created_at);
    println!("Workspace: {}", meta.workspace.as_deref().unwrap_or("-"));
    println!(
        "Parent session id: {}",
        meta.parent_session_id.as_deref().unwrap_or("-")
    );
    println!(
        "Parent session dir: {}",
        meta.parent_session_dir.as_deref().unwrap_or("-")
    );
    if let Some(config) = &meta.config {
        println!(
            "Provider: {} model={} wire_format={}",
            config.provider.name,
            config.provider.model,
            wire_format_name(config.provider.wire_format)
        );
    } else {
        println!("Provider: -");
    }
}

fn wire_format_name(wire_format: WireFormat) -> &'static str {
    match wire_format {
        WireFormat::Chat => "chat",
        WireFormat::Responses => "responses",
    }
}

fn tool_call_count(inspection: &SessionInspection) -> usize {
    inspection
        .events
        .iter()
        .filter(|event| matches!(event, TranscriptEvent::ToolCall { .. }))
        .count()
}

fn format_issue(issue: &VerifyIssue) -> String {
    match &issue.call_id {
        Some(call_id) => format!("{} (call_id={call_id}): {}", issue.code, issue.message),
        None => format!("{}: {}", issue.code, issue.message),
    }
}

fn event_header(turn: u64, ts: &str, kind: &str) -> String {
    format!("[turn {turn}] {ts} {kind}\n")
}

fn push_indented(out: &mut String, prefix: &str, text: &str) {
    if text.is_empty() {
        let _ = writeln!(out, "{prefix}<empty>");
        return;
    }
    for line in text.lines() {
        let _ = writeln!(out, "{prefix}{line}");
    }
}

fn render_event(event: &TranscriptEvent) -> String {
    let mut out = String::new();
    match event {
        TranscriptEvent::UserMessage { ts, turn, content } => {
            out.push_str(&event_header(*turn, ts, "user_message"));
            push_indented(&mut out, "  ", content);
        }
        TranscriptEvent::AssistantMessage {
            ts,
            turn,
            content,
            tool_calls,
        } => {
            out.push_str(&event_header(*turn, ts, "assistant_message"));
            if !content.is_empty() || tool_calls.is_empty() {
                push_indented(&mut out, "  ", content);
            }
            for call in tool_calls {
                let _ = writeln!(
                    out,
                    "  requested_tool_call: call_id={} name={}",
                    call.call_id, call.name
                );
                let _ = writeln!(out, "    arguments:");
                push_indented(&mut out, "      ", &call.arguments);
            }
        }
        TranscriptEvent::Round {
            ts,
            turn,
            model,
            provider,
            wire_format,
            message_count,
            tool_count,
            context_estimate,
            usage,
            retry_attempt,
            outcome,
            duration_ms,
        } => {
            out.push_str(&event_header(*turn, ts, "round"));
            let _ = writeln!(
                out,
                "  model={} provider={} wire_format={} messages={} tools={} context_estimate={} retry_attempt={} outcome={} duration_ms={}",
                model,
                provider,
                wire_format_name(*wire_format),
                message_count,
                tool_count,
                context_estimate,
                retry_attempt,
                outcome,
                duration_ms
            );
            match usage {
                Some(usage) => {
                    let cached = usage
                        .cached_tokens
                        .map_or_else(|| "-".to_string(), |tokens| tokens.to_string());
                    let _ = writeln!(
                        out,
                        "  usage: input_tokens={} output_tokens={} cached_tokens={}",
                        usage.input_tokens, usage.output_tokens, cached
                    );
                }
                None => {
                    let _ = writeln!(out, "  usage: -");
                }
            }
        }
        TranscriptEvent::ToolCall {
            ts,
            turn,
            call_id,
            command,
            description,
            timeout_secs,
        } => {
            out.push_str(&event_header(*turn, ts, "tool_call"));
            let _ = writeln!(out, "  call_id={call_id} timeout_secs={timeout_secs}");
            let _ = writeln!(out, "  description={description}");
            let _ = writeln!(out, "  command:");
            push_indented(&mut out, "    ", command);
        }
        TranscriptEvent::ToolResult {
            ts,
            turn,
            call_id,
            exit_code,
            output,
            inline,
            path,
            bytes,
            lines,
            truncated,
            elapsed_secs,
        } => {
            out.push_str(&event_header(*turn, ts, "tool_result"));
            let exit_code = exit_code.map_or_else(|| "-".to_string(), |code| code.to_string());
            let _ = writeln!(
                out,
                "  call_id={call_id} exit_code={exit_code} inline={inline} bytes={bytes} lines={lines} truncated={truncated} elapsed_secs={elapsed_secs}"
            );
            let _ = writeln!(out, "  path={}", path.as_deref().unwrap_or("-"));
            if *inline || path.is_none() {
                let _ = writeln!(out, "  output:");
                push_indented(&mut out, "    ", output);
            }
        }
        TranscriptEvent::SkillInvoked {
            ts,
            turn,
            name,
            path,
            source,
            bytes,
        } => {
            out.push_str(&event_header(*turn, ts, "skill_invoked"));
            let _ = writeln!(out, "  name={name} source={source} bytes={bytes}");
            let _ = writeln!(out, "  path={path}");
        }
        TranscriptEvent::Attachment {
            ts,
            turn,
            id,
            mime,
            bytes,
            width,
            height,
            path,
            origin,
        } => {
            out.push_str(&event_header(*turn, ts, "attachment"));
            let _ = writeln!(
                out,
                "  id={id} mime={mime} bytes={bytes} width={width} height={height} origin={origin}"
            );
            let _ = writeln!(out, "  path={path}");
        }
        TranscriptEvent::Error { ts, turn, message } => {
            out.push_str(&event_header(*turn, ts, "error"));
            push_indented(&mut out, "  ", message);
        }
        TranscriptEvent::Notice { ts, turn, message } => {
            out.push_str(&event_header(*turn, ts, "notice"));
            push_indented(&mut out, "  ", message);
        }
        TranscriptEvent::ContextEditLoaded { ts, turn, messages } => {
            out.push_str(&event_header(*turn, ts, "context_edit_loaded"));
            let _ = writeln!(out, "  messages={messages}");
        }
        TranscriptEvent::ContextEditRejected { ts, turn, reason } => {
            out.push_str(&event_header(*turn, ts, "context_edit_rejected"));
            let _ = writeln!(out, "  reason:");
            push_indented(&mut out, "    ", reason);
        }
        TranscriptEvent::ContextEditReverted { ts, turn, reason } => {
            out.push_str(&event_header(*turn, ts, "context_edit_reverted"));
            let _ = writeln!(out, "  reason:");
            push_indented(&mut out, "    ", reason);
        }
        TranscriptEvent::ContextRestored { ts, turn, reason } => {
            out.push_str(&event_header(*turn, ts, "context_restored"));
            let _ = writeln!(out, "  reason:");
            push_indented(&mut out, "    ", reason);
        }
        TranscriptEvent::ContextCompacted {
            ts,
            turn,
            archive,
            before_tokens,
            after_tokens,
            saved_tokens,
            summary_input_tokens,
            summary_output_tokens,
            summary_cached_tokens,
        } => {
            out.push_str(&event_header(*turn, ts, "context_compacted"));
            let cached =
                summary_cached_tokens.map_or_else(|| "-".to_string(), |tokens| tokens.to_string());
            let _ = writeln!(
                out,
                "  archive={archive} before_tokens={before_tokens} after_tokens={after_tokens} saved_tokens={saved_tokens} summary_input_tokens={summary_input_tokens} summary_output_tokens={summary_output_tokens} summary_cached_tokens={cached}"
            );
        }
        TranscriptEvent::ContextTrimmed {
            ts,
            turn,
            archive,
            before_tokens,
            after_tokens,
            saved_tokens,
        } => {
            out.push_str(&event_header(*turn, ts, "context_trimmed"));
            let _ = writeln!(
                out,
                "  archive={archive} before_tokens={before_tokens} after_tokens={after_tokens} saved_tokens={saved_tokens}"
            );
        }
        TranscriptEvent::ContextMaintenanceSkipped {
            ts,
            turn,
            reason,
            before_tokens,
            after_tokens,
            saved_tokens,
        }
        | TranscriptEvent::ContextMaintenanceFailed {
            ts,
            turn,
            reason,
            before_tokens,
            after_tokens,
            saved_tokens,
        } => {
            let tag = match event {
                TranscriptEvent::ContextMaintenanceSkipped { .. } => "context_maintenance_skipped",
                _ => "context_maintenance_failed",
            };
            out.push_str(&event_header(*turn, ts, tag));
            let _ = writeln!(
                out,
                "  before_tokens={before_tokens} after_tokens={after_tokens} saved_tokens={saved_tokens}"
            );
            out.push_str("  reason:\n");
            push_indented(&mut out, "    ", reason);
        }
    }
    out
}

/// `brokk ctl`: a stateless client. It deliberately loads no config and
/// creates no session/sandbox, so it works inside bwrap with only `BROKK_SOCK`.
fn run_ctl(args: CtlArgs) -> ExitCode {
    if args.list {
        print!("{}", cli::list_text());
        return ExitCode::SUCCESS;
    }

    let Some(method) = args.method else {
        eprintln!("brokk ctl: a method is required (try `brokk ctl --list` or `brokk ctl --help`)");
        return ExitCode::from(cli::EXIT_BAD_USAGE);
    };

    let prepared = match method.prepare() {
        Ok(prepared) => prepared,
        Err(message) => {
            eprintln!("brokk ctl: {message}");
            return ExitCode::from(cli::EXIT_BAD_USAGE);
        }
    };

    let Some(socket) = std::env::var_os("BROKK_SOCK") else {
        eprintln!("brokk ctl: BROKK_SOCK is not set; are you running inside a Brokk session?");
        return ExitCode::from(cli::EXIT_UNREACHABLE);
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("brokk ctl: cannot initialize runtime: {error}");
            return ExitCode::from(cli::EXIT_UNREACHABLE);
        }
    };

    match runtime.block_on(client::call(&PathBuf::from(socket), &prepared.request)) {
        Ok(response) if response.ok => {
            let result = response.result.unwrap_or(Value::Null);
            let rendered = client::render_result(prepared.method, &result);
            // The skill payload is exact model-facing text: print it verbatim
            // so the bash-visible bytes match the slash-injected bytes.
            if prepared.method == "skill" {
                print!("{rendered}");
                let _ = io::stdout().flush();
            } else {
                println!("{rendered}");
            }
            ExitCode::SUCCESS
        }
        Ok(response) => {
            let message = response
                .error
                .unwrap_or_else(|| "harness reported an error".to_string());
            eprintln!("{message}");
            ExitCode::from(cli::EXIT_METHOD_ERROR)
        }
        Err(error) => {
            eprintln!("brokk ctl: {error}");
            ExitCode::from(cli::EXIT_UNREACHABLE)
        }
    }
}

/// `brokk mcp`: a stateless client. Like `brokk ctl`, it loads no config and
/// creates no session/sandbox, so it works inside bwrap with only `BROKK_SOCK`.
fn run_mcp(args: McpArgs) -> ExitCode {
    use brokk::mcp::cli::{self as mcp_cli, McpCommand};

    if args.list {
        print!("{}", mcp_cli::list_text());
        return ExitCode::SUCCESS;
    }

    let Some(command) = args.command else {
        eprintln!(
            "brokk mcp: a command is required (try `brokk mcp --list` or `brokk mcp --help`)"
        );
        return ExitCode::from(mcp_cli::EXIT_BAD_USAGE);
    };

    let stdin = if matches!(command, McpCommand::Call { .. }) {
        let mut buffer = String::new();
        if let Err(error) = io::stdin().read_to_string(&mut buffer) {
            eprintln!("brokk mcp: failed to read stdin: {error}");
            return ExitCode::from(mcp_cli::EXIT_BAD_USAGE);
        }
        buffer
    } else {
        String::new()
    };

    let prepared = match command.prepare(&stdin) {
        Ok(prepared) => prepared,
        Err(message) => {
            eprintln!("brokk mcp: {message}");
            return ExitCode::from(mcp_cli::EXIT_BAD_USAGE);
        }
    };

    let Some(socket) = std::env::var_os("BROKK_SOCK") else {
        eprintln!("brokk mcp: BROKK_SOCK is not set; are you running inside a Brokk session?");
        return ExitCode::from(mcp_cli::EXIT_UNREACHABLE);
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("brokk mcp: cannot initialize runtime: {error}");
            return ExitCode::from(mcp_cli::EXIT_UNREACHABLE);
        }
    };

    match runtime.block_on(client::call(&PathBuf::from(socket), &prepared.request)) {
        Ok(response) if response.ok => {
            let result = response.result.unwrap_or(Value::Null);
            match serde_json::to_string_pretty(&result) {
                Ok(rendered) => {
                    println!("{rendered}");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("brokk mcp: cannot render result: {error}");
                    ExitCode::from(mcp_cli::EXIT_MCP_ERROR)
                }
            }
        }
        Ok(response) => {
            let message = response
                .error
                .unwrap_or_else(|| "harness reported an error".to_string());
            eprintln!("{message}");
            if response.error_kind == Some(CtlErrorKind::NotFound) {
                ExitCode::from(mcp_cli::EXIT_NOT_FOUND)
            } else {
                ExitCode::from(mcp_cli::EXIT_MCP_ERROR)
            }
        }
        Err(error) => {
            eprintln!("brokk mcp: {error}");
            ExitCode::from(mcp_cli::EXIT_UNREACHABLE)
        }
    }
}

/// Opens the session this launch works in: a new one, or the one a `--resume`
/// selector points at.
///
/// A resumed session's directories and working context are rebuilt on demand,
/// so a partially deleted or older session directory still opens.
fn open_session(resume: Option<&Option<String>>) -> Result<Session, brokk::error::Error> {
    match resume {
        None => Session::create().map_err(|error| {
            brokk::error::Error::other(format!("failed to create session: {error}"))
        }),
        Some(None) => {
            let root = sessions::default_root();
            let newest = sessions::list_sessions(&root)?
                .into_iter()
                .next()
                .ok_or_else(|| {
                    brokk::error::Error::other(format!(
                        "no sessions to resume under {}",
                        root.display()
                    ))
                })?;
            Session::open(&newest.dir)
        }
        Some(Some(selector)) => Session::open(&sessions::resolve_session(
            &sessions::default_root(),
            selector,
        )?),
    }
}

fn run(cli: Cli) -> ExitCode {
    let loaded = match cli.config.as_deref() {
        Some(path) => Config::load_from(path),
        None => Config::load(),
    };
    let config = match loaded {
        Ok(config) => config,
        Err(error) => {
            eprintln!("brokk: {error}");
            return ExitCode::from(1);
        }
    };

    // Session selection is resolved before the terminal check: a bad `--resume`
    // selector is a launch error, and a pipeline must not silently start a new
    // session in its place.
    let session = match open_session(cli.resume.as_ref()) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("brokk: {error}");
            return ExitCode::from(1);
        }
    };
    // Tests and pipelines get a short message instead of an alternate screen,
    // and always a clean exit.
    if !std::io::stdout().is_terminal() {
        println!("brokk: stdout is not a TTY; the interactive TUI needs a terminal.");
        return ExitCode::SUCCESS;
    }

    let workspace = match std::env::current_dir() {
        Ok(workspace) => workspace,
        Err(error) => {
            eprintln!("brokk: cannot determine workspace: {error}");
            return ExitCode::from(1);
        }
    };
    let socket_path = session.socket_path();
    // Set the socket path before building the sandbox: the sandbox takes its
    // environment snapshot now, and every `bash` call must receive BROKK_SOCK.
    std::env::set_var("BROKK_SOCK", &socket_path);
    // The CLI flag and the config field are alternatives; either opts in.
    let mut config = config;
    if cli.ssh_agent {
        config.sandbox.forward_ssh_agent = true;
    }
    // Metadata is observability, not the source of truth: a write failure must
    // never abort startup.
    if let Err(error) = session.update_meta(|meta| {
        meta.workspace = Some(workspace.display().to_string());
        meta.config = Some(config.clone());
    }) {
        tracing::warn!(%error, "failed to record main session metadata");
    }
    let posture = if cli.yolo_unsafe {
        Posture::Unsafe
    } else {
        Posture::Bubblewrap
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("brokk: failed to start async runtime: {error}");
            return ExitCode::from(1);
        }
    };
    // Proxy tasks (keyring forwarding) spawn during sandbox construction, so
    // the runtime must already exist and be entered here.
    let sandbox = {
        let _runtime = runtime.enter();
        match Sandbox::with_posture(&config, &workspace, session.layout(), posture) {
            Ok(sandbox) => sandbox,
            Err(error) => {
                eprintln!("brokk: startup aborted: {error}");
                return ExitCode::from(1);
            }
        }
    };
    if let Err(error) = sandbox.boot_check() {
        eprintln!("brokk: startup aborted: {error}");
        return ExitCode::from(1);
    }

    // Load skills once at startup; the shared loader stays frozen for the
    // session until the user explicitly refreshes skills. `[skills] enabled =
    // false` keeps the catalog empty and makes `brokk ctl skill` report unknown
    // names.
    let mut skill_loader = SkillLoader::new(&workspace);
    skill_loader.set_enabled(config.skills.enabled);
    let skills = Arc::new(RwLock::new(skill_loader));

    // Handler composition point:
    //
    //   main base = SkillCtl wrapping CompactCtl wrapping HostCtl, bound to
    //               the main session; CompactCtl relays `compact` to the TUI,
    //               SkillCtl resolves `skill` and notifies the trust panel
    //   manager   = SubagentManager whose factory builds a fresh SkillCtl
    //               wrapping CompactCtl wrapping HostCtl per subagent session
    //               (so skill audit and compaction follow that session)
    //   main      = SubagentCtl wrapping the main base
    //   sub       = DepthLimited wrapping the per-subagent base
    //
    // Keeping the base separate from the manager's spawn methods is what
    // enforces the one-level depth cap and lets skills and compact work
    // underneath both.
    let mcp_manager = Arc::new(McpManager::from_config_with_workspace(&config, &workspace));
    // Subscribe before probing so a `tools/list_changed` notification emitted
    // during startup cannot be lost. The listener refresh task delivers a
    // freshly rendered catalog to the TUI shell whenever a server announces a
    // changed tool list.
    let mcp_list_changed = mcp_manager.subscribe_list_changed();
    let (mcp_catalog_tx, mcp_catalog_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    // Probe every enabled server once in parallel with a short per-server
    // timeout. Probe failures are recorded in the catalog and never abort
    // startup.
    let mcp_catalog = runtime.block_on(mcp_manager.catalog()).render();
    let mcp_catalog_task = {
        let _guard = runtime.enter();
        mcp_manager.spawn_catalog_refresh_task(mcp_list_changed, mcp_catalog_tx)
    };
    let (skill_tx, skill_rx) = tokio::sync::mpsc::unbounded_channel::<SkillInvocation>();
    let (compact_tx, compact_rx) = tokio::sync::mpsc::unbounded_channel::<CompactRequest>();
    let (approval_tx, approval_rx) =
        tokio::sync::mpsc::unbounded_channel::<ControlPlaneApprovalRequest>();
    let main_skill_tx = skill_tx.clone();
    let main_session_id = session.id().to_string();
    let main_ctl_session_id = main_session_id.clone();
    let main_notifier = Arc::new(move |name: &str, source: &str| {
        let _ = main_skill_tx.send(SkillInvocation {
            session_id: main_session_id.clone(),
            name: name.to_string(),
            source: source.to_string(),
        });
    });
    let base: Arc<dyn CtlHandler> = Arc::new(McpCtl::new(
        SkillCtl::new(
            CompactCtl::new(
                HostCtl::new(
                    workspace.clone(),
                    session.dir().to_path_buf(),
                    session.tmp_dir(),
                ),
                compact_tx.clone(),
                main_ctl_session_id,
            ),
            skills.clone(),
            session.clone(),
        )
        .with_notifier(main_notifier),
        mcp_manager.clone(),
        session.clone(),
    ));
    let sub_skills = skills.clone();
    let sub_skill_tx = skill_tx.clone();
    let sub_mcp_manager = mcp_manager.clone();
    let sub_workspace = workspace.clone();
    let handler_factory: CtlHandlerFactory = Arc::new(move |session| {
        let session_id = session.id().to_string();
        let compact_session_id = session_id.clone();
        let compact_requests = compact_tx.clone();
        let tx = sub_skill_tx.clone();
        let notifier: brokk::ctl::skill::SkillNotifier =
            Arc::new(move |name: &str, source: &str| {
                let _ = tx.send(SkillInvocation {
                    session_id: session_id.clone(),
                    name: name.to_string(),
                    source: source.to_string(),
                });
            });
        Arc::new(McpCtl::new(
            SkillCtl::new(
                CompactCtl::new(
                    HostCtl::new(
                        sub_workspace.clone(),
                        session.dir().to_path_buf(),
                        session.tmp_dir(),
                    ),
                    compact_requests,
                    compact_session_id,
                ),
                sub_skills.clone(),
                session.clone(),
            )
            .with_notifier(notifier),
            sub_mcp_manager.clone(),
            session.clone(),
        ))
    });
    // `AGENTS.md` is read once here, like skills at startup: editing a file
    // applies to the next session, and the trust rail reports the same set the
    // prompt was rendered from.
    let instructions = instructions::load(&workspace, &config.instructions);
    let config = Arc::new(RwLock::new(config));
    let system_prompt = brokk::prompt::system_prompt(&workspace, &sandbox);
    let provider_factory: brokk::agent::ProviderFactory = Arc::new(brokk::provider::build);
    let (subagent_tx, subagent_rx) = tokio::sync::mpsc::unbounded_channel();
    let control_plane = brokk::ctl::ControlPlaneObserver::new();
    let manager = Arc::new(
        SubagentManager::new(SubagentManagerParams {
            provider_factory: provider_factory.clone(),
            config: config.clone(),
            workspace: workspace.clone(),
            parent_session_dir: session.dir().to_path_buf(),
            posture: sandbox.posture(),
            instructions: instructions.clone(),
            skills: skills.clone(),
            mcp_manager: Some(mcp_manager.clone()),
            mcp_catalog: mcp_catalog.clone(),
            handler_factory,
            event_tx: Some(subagent_tx),
            session_root: None,
        })
        .with_control_plane(control_plane.clone())
        .with_control_plane_approvals(approval_tx.clone())
        .with_git_hook_warnings(sandbox.git_hook_warning_state()),
    );
    let handler: Arc<dyn CtlHandler> = Arc::new(SubagentCtl::new(base, manager.clone()));

    // The escape-hatch server lives on the session socket, which the sandbox
    // already mounts writable; `BROKK_SOCK` tells both host children and
    // sandboxed bash where it is. Start it before the UI owns the terminal.
    let ctl = {
        let _guard = runtime.enter();
        CtlServer::start_with_observer_and_gate(
            socket_path,
            handler,
            control_plane.clone(),
            ControlPlaneGate::new(approval_tx, session.id().to_string())
                .with_config(config.clone()),
        )
    };
    let ctl = match ctl {
        Ok(ctl) => ctl,
        Err(error) => {
            eprintln!("brokk: startup aborted: {error}");
            return ExitCode::from(1);
        }
    };

    let deps = TuiDeps {
        config,
        session,
        system_prompt,
        workspace,
        sandbox_posture: sandbox.posture().label().to_string(),
        provider_factory,
        sandbox: Arc::new(sandbox),
        subagent_events: Some(subagent_rx),
        skill_invocations: Some(skill_rx),
        compact_requests: Some(compact_rx),
        skills,
        instructions,
        mcp_catalog,
        mcp_manager: Some(mcp_manager.clone()),
        mcp_catalog_updates: Some(mcp_catalog_rx),
        config_path: cli.config,
        // A launch that reaches the TUI always has an opened session, so the
        // transcript replay runs exactly when `--resume` was passed.
        resume: cli.resume.is_some(),
        control_plane,
        control_plane_approvals: Some(approval_rx),
    };

    let ui_result = runtime.block_on(tui::run(deps));
    mcp_catalog_task.abort();
    let _ = runtime.block_on(mcp_catalog_task);
    manager.cancel_all();
    let ctl_result = runtime.block_on(ctl.shutdown());
    runtime.block_on(mcp_manager.shutdown());

    if let Err(error) = ui_result {
        eprintln!("brokk: {error}");
        return ExitCode::from(1);
    }
    if let Err(error) = ctl_result {
        eprintln!("brokk: ctl shutdown failed: {error}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
