//! commission-runner binary entry point. Subcommands are wired up by their owning plans.

use commission_runner::log;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    log::init_default();
    eprintln!("commission-runner: no command implemented yet");
    std::process::ExitCode::from(2)
}
