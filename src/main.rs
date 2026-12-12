//! Brokk command-line entry point.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};

use clap::{Parser, Subcommand};

use brokk::config::Config;
use brokk::tui::{self, TuiDeps};
use uuid::Uuid;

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
    /// Talk to the running session's escape-hatch socket (not yet implemented).
    Ctl,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Some(Command::Ctl) => {
            eprintln!("brokk ctl is not implemented yet (ticket #10)");
            ExitCode::from(3)
        }
        None => run(cli),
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
        println!(
            "brokk: stdout is not a TTY; the interactive TUI shell (ticket #4) needs a terminal."
        );
        return ExitCode::SUCCESS;
    }

    let posture = if cli.yolo_unsafe {
        "unsafe"
    } else {
        "bubblewrap"
    };
    let session_id = Uuid::now_v7();
    let session_dir = session_root().join(session_id.to_string());

    let deps = TuiDeps {
        config: Arc::new(RwLock::new(config)),
        workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        sandbox_posture: posture.to_string(),
        session_id,
        session_dir,
    };

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("brokk: failed to start async runtime: {error}");
            return ExitCode::from(1);
        }
    };

    match runtime.block_on(tui::run(deps)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("brokk: {error}");
            ExitCode::from(1)
        }
    }
}

/// Where ticket #3's session directories will live.
///
/// The session lifecycle itself is ticket #3; the shell only needs the path it
/// displays in the trust rail.
fn session_root() -> PathBuf {
    dirs::state_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("brokk")
        .join("sessions")
}
