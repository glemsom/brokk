//! Brokk command-line entry point.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use serde_json::Value;

use brokk::config::Config;
use brokk::ctl::{cli, client, CtlArgs, CtlHandler, CtlServer, HostCtl};
use brokk::sandbox::{Posture, Sandbox};
use brokk::session::Session;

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

    /// Escape-hatch client for the running session (ticket #10).
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Talk to the running session's escape-hatch socket.
    Ctl(CtlArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Some(Command::Ctl(args)) => run_ctl(args),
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
            println!("{}", client::render_result(prepared.method, &result));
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

fn run(cli: Cli) -> ExitCode {
    let loaded = match cli.config.as_deref() {
        Some(path) => Config::load_from(path),
        None => Config::load(),
    };

    match loaded {
        Ok(config) => match start(&config, cli.yolo_unsafe) {
            Ok((sandbox, session)) => {
                // The escape-hatch server lives on the session socket, which
                // the sandbox already mounts writable; `BROKK_SOCK` tells both
                // host children and sandboxed bash where it is.
                let runtime = match tokio::runtime::Runtime::new() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        eprintln!("brokk: cannot initialize runtime: {error}");
                        return ExitCode::from(1);
                    }
                };
                let handler: Arc<dyn CtlHandler> = Arc::new(HostCtl::new());
                let ctl = {
                    let _guard = runtime.enter();
                    CtlServer::start(session.socket_path(), handler)
                };
                let ctl = match ctl {
                    Ok(ctl) => ctl,
                    Err(error) => {
                        eprintln!("brokk: startup aborted: {error}");
                        return ExitCode::from(1);
                    }
                };
                std::env::set_var("BROKK_SOCK", ctl.path());

                println!(
                    "brokk {} — config loaded (provider: {}, model: {}, posture: {}).",
                    env!("CARGO_PKG_VERSION"),
                    config.provider.name,
                    config.provider.model,
                    sandbox.posture()
                );
                println!("{}", sandbox.describe_paths());
                println!("Escape hatch: BROKK_SOCK={}", ctl.path().display());
                println!("The TUI lands in ticket #4.");

                if let Err(error) = runtime.block_on(ctl.shutdown()) {
                    eprintln!("brokk: ctl shutdown failed: {error}");
                    return ExitCode::from(1);
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("brokk: startup aborted: {error}");
                ExitCode::from(1)
            }
        },
        Err(error) => {
            eprintln!("brokk: {error}");
            ExitCode::from(1)
        }
    }
}

/// Constructs the session-wide sandbox and verifies the host toolchain.
///
/// Both failures are fatal: Brokk fails closed rather than running unsandboxed
/// or with a system prompt that lies about available tools.
fn start(config: &Config, yolo_unsafe: bool) -> brokk::Result<(Sandbox, Session)> {
    let workspace = std::env::current_dir()
        .map_err(|source| brokk::Error::other(format!("cannot determine workspace: {source}")))?;
    let session = Session::create()?;
    // Set the socket path before building the sandbox: the sandbox takes its
    // environment snapshot now, and every `bash` call must receive BROKK_SOCK.
    std::env::set_var("BROKK_SOCK", session.socket_path());
    let posture = if yolo_unsafe {
        Posture::Unsafe
    } else {
        Posture::Bubblewrap
    };
    let sandbox = Sandbox::with_posture(config, &workspace, session.dir(), posture)?;
    sandbox.boot_check()?;
    Ok((sandbox, session))
}
