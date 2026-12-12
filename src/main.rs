//! Brokk command-line entry point.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use brokk::config::Config;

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

    match loaded {
        Ok(config) => {
            let posture = if cli.yolo_unsafe {
                "unsafe"
            } else {
                "bubblewrap"
            };
            println!(
                "brokk {} — config loaded (provider: {}, model: {}, posture: {}).",
                env!("CARGO_PKG_VERSION"),
                config.provider.name,
                config.provider.model,
                posture
            );
            println!("The TUI lands in ticket #4.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("brokk: {error}");
            ExitCode::from(1)
        }
    }
}
