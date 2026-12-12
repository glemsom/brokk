//! Brokk command-line entry point.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};

use clap::{Parser, Subcommand};

use brokk::config::Config;
use brokk::session::Session;
use brokk::tui::{self, TuiDeps};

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
    let session = match Session::create() {
        Ok(session) => session,
        Err(error) => {
            eprintln!("brokk: failed to create session: {error}");
            return ExitCode::from(1);
        }
    };

    let deps = TuiDeps {
        config: Arc::new(RwLock::new(config)),
        session,
        workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        sandbox_posture: posture.to_string(),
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
