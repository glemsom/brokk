//! Brokk command-line entry point.

use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};

use clap::{Parser, Subcommand};
use serde_json::Value;

use brokk::config::Config;
use brokk::ctl::{
    cli, client, CompactCtl, CompactRequest, CtlArgs, CtlErrorKind, CtlHandler, CtlServer, HostCtl,
    SkillCtl,
};
use brokk::instructions;
use brokk::mcp::{McpArgs, McpCtl, McpManager};
use brokk::sandbox::{Posture, Sandbox};
use brokk::session::Session;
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
        None => run(cli),
    }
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
    let session = match Session::create() {
        Ok(session) => session,
        Err(error) => {
            eprintln!("brokk: failed to create session: {error}");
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
        match Sandbox::with_posture(
            &config,
            &workspace,
            session.dir(),
            &session.tmp_dir(),
            posture,
        ) {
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

    // Load skills once at startup; the TUI rescans the same loader when the
    // composer's `/` picker opens. `[skills] enabled = false` keeps the catalog
    // empty and makes `brokk ctl skill` report unknown names.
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
    let system_prompt = brokk::prompt::system_prompt(&workspace, &sandbox, &session.context_path());
    let provider_factory: brokk::agent::ProviderFactory = Arc::new(brokk::provider::build);
    let (subagent_tx, subagent_rx) = tokio::sync::mpsc::unbounded_channel();
    let manager = Arc::new(SubagentManager::new(SubagentManagerParams {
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
    }));
    let handler: Arc<dyn CtlHandler> = Arc::new(SubagentCtl::new(base, manager.clone()));

    // The escape-hatch server lives on the session socket, which the sandbox
    // already mounts writable; `BROKK_SOCK` tells both host children and
    // sandboxed bash where it is. Start it before the UI owns the terminal.
    let ctl = {
        let _guard = runtime.enter();
        CtlServer::start(socket_path, handler)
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
