//! Process-level shutdown coordinator.
//!
//! Implements plan step 12 of the commission-runner-service plan
//! (REQ-RUNNER-1). The orchestrator calls [`install_signal_handlers`] once
//! at startup, then awaits the returned [`CancellationToken`] in its main
//! `select!` loop. Tripping the token is the canonical "begin clean drain"
//! signal; every worker derives a child token from it (Phase 4) so a single
//! `cancel()` reaches every dispatch path.
//!
//! # Two-strikes escalation
//!
//! v1 has no shutdown timeout: an in-flight intent is allowed to run to its
//! natural completion on the *old* backend. The escape hatch for an operator
//! who actually wants the process to die is a second SIGINT/SIGTERM. The
//! background task installed here:
//!
//! 1. Waits for the FIRST signal of either kind, trips the token, logs
//!    `runner.shutdown.start`.
//! 2. Waits for the SECOND signal of either kind, logs
//!    `runner.shutdown.escalated`, and exits the process with code `130`.
//!
//! Code 130 is the canonical "terminated by signal" exit code (128 + SIGINT 2)
//! that shells use; matching it lets standard supervisors and CI pipelines
//! classify a forced second-strike exit correctly.
//!
//! # Why no integration test for the signal path here
//!
//! Driving `tokio::signal` from a unit test means sending real OS signals to
//! the test process, which is racy with the harness's own signal handling
//! and unfriendly to parallel test execution. Phase 9 owns the
//! end-to-end "send SIGTERM, observe drain" coverage. The unit test in this
//! file only exercises the type-level seam (the returned token still works
//! when tripped manually), which is what the orchestration layer relies on.

use tokio::signal::unix::{signal, SignalKind};
use tokio_util::sync::CancellationToken;

/// Install SIGINT and SIGTERM handlers. Returns a [`CancellationToken`] that
/// trips on the first signal of either kind.
///
/// Spawns a single background task that:
/// - Waits for the first SIGINT or SIGTERM, trips the returned token, and
///   emits a `tracing::info!` event tagged `runner.shutdown.start` with
///   `reason = "signal"`.
/// - Then waits for a second signal of either kind, emits
///   `tracing::error!` event `runner.shutdown.escalated` with
///   `reason = "second signal"`, and calls `std::process::exit(130)`.
///
/// The task survives for the lifetime of the process. Dropping the returned
/// token does NOT stop the task; the task holds its own clone for the cancel
/// step.
///
/// # Errors
///
/// Returns the underlying [`std::io::Error`] if `tokio::signal::unix::signal`
/// fails to install either handler. This typically only happens at startup
/// on a platform that does not support the requested `SignalKind` or when
/// signal slot installation is exhausted; both are fatal to the runner per
/// REQ-RUNNER-24.
pub async fn install_signal_handlers() -> Result<CancellationToken, std::io::Error> {
    // Build the signal streams synchronously so any installation error is
    // reported to the caller BEFORE the spawned task is in flight. If we
    // built them inside the task, a failure would only surface in logs and
    // the runner would silently never get a shutdown signal.
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;

    let token = CancellationToken::new();
    let trip = token.clone();

    tokio::spawn(async move {
        // First signal: trip the token and let the orchestrator drain.
        tokio::select! {
            _ = sigint.recv() => {},
            _ = sigterm.recv() => {},
        }
        tracing::info!(reason = "signal", "runner.shutdown.start");
        trip.cancel();

        // Second signal during drain: escalate. Either signal counts.
        tokio::select! {
            _ = sigint.recv() => {},
            _ = sigterm.recv() => {},
        }
        tracing::error!(reason = "second signal", "runner.shutdown.escalated",);
        // Code 130 == 128 + SIGINT(2). Canonical "terminated by signal" exit
        // code in shell convention. Use it for SIGTERM-driven escalation too;
        // a single code keeps supervisor parsing simple and the operator's
        // mental model is "I asked twice, you exited hard".
        std::process::exit(130);
    });

    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The returned token must behave like any other `CancellationToken`:
    /// `cancelled()` resolves once `cancel()` is called. This exercises the
    /// type-level seam the orchestrator relies on without poking the OS
    /// signal machinery.
    #[tokio::test]
    async fn returned_token_resolves_after_manual_cancel() {
        let token = install_signal_handlers()
            .await
            .expect("install signal handlers");

        // Not yet cancelled.
        assert!(!token.is_cancelled());

        // A manual cancel (the same call the spawned task would make on
        // first signal) trips the token and any awaiter resolves.
        token.cancel();
        assert!(token.is_cancelled());

        // `cancelled()` returns immediately once tripped.
        tokio::time::timeout(std::time::Duration::from_secs(1), token.cancelled())
            .await
            .expect("cancelled() resolves promptly after cancel()");
    }
}
