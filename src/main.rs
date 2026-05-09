//! commission-runner binary entry point.
//!
//! Plan 2 step 9 wires the `state` and `db` subcommand groups (REQ-STATE-12,
//! REQ-STATE-13, REQ-STATE-14). The `serve` subcommand is reserved for plan 5.
//! `--config <path>` is global so every subcommand consumes the same global
//! config file the service does.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use commission_runner::log;
use commission_runner::state::cli::{run_db, run_state, DbCommand, StateCommand};

#[derive(Debug, Parser)]
#[command(
    name = "commission-runner",
    about = "A service that dispatches per-directory intents to pluggable backends."
)]
struct Cli {
    /// Path to the global config file (REQ-STATE-14, REQ-CONFIG-2).
    ///
    /// Required for every subcommand. Marked `global = true` so it can be
    /// passed before or after the subcommand. Clap 4 forbids combining
    /// `global = true` with `required = true`, so the value is `Option`-typed
    /// and dispatch surfaces a typed error if it is absent.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: TopCommand,
}

#[derive(Debug, clap::Subcommand)]
enum TopCommand {
    /// Run the dispatch service. Wired by plan 5.
    Serve,
    /// Inspect or modify state records.
    State {
        #[command(subcommand)]
        cmd: StateCommand,
    },
    /// Inspect schema/database metadata.
    Db {
        #[command(subcommand)]
        cmd: DbCommand,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    log::init_default();
    let cli = Cli::parse();
    let config = cli.config.as_deref();
    let mut stdout = std::io::stdout();

    match cli.command {
        TopCommand::Serve => {
            eprintln!("commission-runner serve: not yet implemented (plan 5)");
            ExitCode::from(2)
        }
        TopCommand::State { cmd } => match run_state(cmd, config, &mut stdout).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(1)
            }
        },
        TopCommand::Db { cmd } => match run_db(cmd, config, &mut stdout).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(1)
            }
        },
    }
}
