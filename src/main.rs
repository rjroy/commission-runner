//! commission-runner binary entry point.
//!
//! Plan 2 step 9 wires the `state` and `db` subcommand groups (REQ-STATE-12,
//! REQ-STATE-13, REQ-STATE-14). The `serve` subcommand is reserved for plan 5.
//! `--config <path>` is global so every subcommand consumes the same global
//! config file the service does.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use commission_runner::backend::registry::{self, Registry};
use commission_runner::config;
use commission_runner::log;
use commission_runner::runner;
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
    let cli = Cli::parse();
    let config = cli.config.as_deref();
    let mut stdout = std::io::stdout();

    // Logging init is deferred per arm. The `Serve` arm (plan 5) will
    // load the global config first and then call `log::init_from(&cfg.globals)`
    // so the operator-configured level/format is authoritative from the
    // very first event. The `State`/`Db` arms run `log::init_default()`
    // because they print their own logs before any config has been
    // parsed. Calling both would race because `try_init` only succeeds
    // once per process; per-arm initialization keeps the contract tidy.
    match cli.command {
        TopCommand::Serve => {
            let config_path = match cli.config.as_deref() {
                Some(p) => p.to_path_buf(),
                None => {
                    eprintln!("error: --config <PATH> is required for serve");
                    return ExitCode::from(2);
                }
            };
            let registry: Registry = registry::default_with_backends();
            let cfg = match config::load(&config_path, &registry) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(2);
                }
            };
            log::init_from(&cfg.globals);
            match runner::serve(config_path, cfg, registry).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    tracing::error!(error = %e, "runner.serve.failed");
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        TopCommand::State { cmd } => {
            log::init_default();
            match run_state(cmd, config, &mut stdout).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        TopCommand::Db { cmd } => {
            log::init_default();
            match run_db(cmd, config, &mut stdout).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
    }
}
