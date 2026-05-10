//! Cancellation grace primitive.
//!
//! `run_with_grace` layers a hard-abort timer on top of cooperative
//! cancellation. The wrapped future is NOT expected to observe the
//! [`CancellationToken`] itself — observing the token is the backend's
//! job (REQ-BACKEND-11). This helper exists to bound how long the
//! runner is willing to wait after the token has been tripped before
//! it gives up and returns control to the worker loop.
//!
//! Addresses plan 5 step 9 (REQ-BACKEND-11, REQ-RUNNER-1).

use std::future::Future;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

/// Outcome of [`run_with_grace`].
///
/// `Completed(T)` carries the future's return value. `HardAborted`
/// signals that the token was tripped, the grace deadline elapsed,
/// and the future was dropped without producing a value.
#[derive(Debug)]
pub enum RunWithGraceOutcome<T> {
    /// Future returned a value before the grace deadline elapsed.
    /// This includes the case where the cancellation token was tripped
    /// but the future still completed within the deadline window.
    Completed(T),
    /// The cancellation token was tripped and the grace deadline
    /// elapsed before the future returned. The future has been dropped.
    HardAborted,
}

/// Run `fut` to completion, with a hard-abort grace window applied
/// after `token` is tripped.
///
/// Behavior:
/// - If `fut` completes before `token` is cancelled, returns
///   [`RunWithGraceOutcome::Completed`] with the value.
/// - If `token` is cancelled, a `deadline` timer starts. If `fut`
///   completes during that window, returns
///   [`RunWithGraceOutcome::Completed`]. If the timer fires first,
///   the future is dropped and [`RunWithGraceOutcome::HardAborted`]
///   is returned.
///
/// Tie-breaking: the future winning is preferred whenever it can
/// resolve in the same poll as the deadline arm. `tokio::select!` is
/// biased here, so the future arm is polled first; in practice this
/// means a future that becomes ready in the same tick as the deadline
/// expiry is reported as `Completed`, not `HardAborted`. This matches
/// the spec intent: producing a value is always preferable to
/// abandoning work.
///
/// The future is NOT given the token; observation is the backend's
/// responsibility. This helper only enforces the upper bound on how
/// long cooperation will be awaited.
pub async fn run_with_grace<F, T>(
    token: CancellationToken,
    deadline: Duration,
    fut: F,
) -> RunWithGraceOutcome<T>
where
    F: Future<Output = T>,
{
    tokio::pin!(fut);
    tokio::select! {
        biased;
        value = &mut fut => RunWithGraceOutcome::Completed(value),
        () = async {
            token.cancelled().await;
            tokio::time::sleep(deadline).await;
        } => RunWithGraceOutcome::HardAborted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::oneshot;

    #[tokio::test(start_paused = true)]
    async fn future_completes_before_cancel_returns_completed() {
        let token = CancellationToken::new();
        let outcome = run_with_grace(token, Duration::from_secs(5), async { 42_u32 }).await;
        match outcome {
            RunWithGraceOutcome::Completed(v) => assert_eq!(v, 42),
            RunWithGraceOutcome::HardAborted => panic!("expected Completed"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_then_deadline_elapses_returns_hard_aborted() {
        let token = CancellationToken::new();
        // A future that never completes on its own.
        let never = std::future::pending::<()>();

        let token_clone = token.clone();
        // Trip the token shortly after starting; the deadline is the
        // window after that point.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            token_clone.cancel();
        });

        let deadline = Duration::from_secs(5);
        let start = tokio::time::Instant::now();
        let outcome = run_with_grace(token, deadline, never).await;
        let elapsed = start.elapsed();

        match outcome {
            RunWithGraceOutcome::HardAborted => {}
            RunWithGraceOutcome::Completed(()) => panic!("expected HardAborted"),
        }
        // Cancel fired at +10ms, deadline is 5s, so elapsed should be
        // ~5.01s. With `start_paused`, virtual time is exact.
        assert!(
            elapsed >= deadline,
            "elapsed {elapsed:?} should be at least deadline {deadline:?}"
        );
        assert!(
            elapsed < deadline + Duration::from_secs(1),
            "elapsed {elapsed:?} should be roughly deadline plus a small fudge"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn future_completes_after_cancel_but_before_deadline_returns_completed() {
        let token = CancellationToken::new();
        let (tx, rx) = oneshot::channel::<u32>();

        let token_clone = token.clone();
        tokio::spawn(async move {
            // Trip cancel before the future completes.
            tokio::time::sleep(Duration::from_millis(10)).await;
            token_clone.cancel();
            // Then resolve the future well before the 5s deadline.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = tx.send(7);
        });

        let outcome = run_with_grace(token, Duration::from_secs(5), async {
            rx.await.expect("sender dropped")
        })
        .await;
        match outcome {
            RunWithGraceOutcome::Completed(v) => assert_eq!(v, 7),
            RunWithGraceOutcome::HardAborted => panic!("expected Completed"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_already_tripped_with_pending_future_aborts_after_deadline() {
        // Cancel is tripped before the helper is even awaited. The
        // pending future never resolves, so HardAborted is the only
        // outcome; verify it lands at deadline.
        let token = CancellationToken::new();
        token.cancel();

        let deadline = Duration::from_millis(250);
        let start = tokio::time::Instant::now();
        let outcome = run_with_grace(token, deadline, std::future::pending::<()>()).await;
        let elapsed = start.elapsed();

        assert!(matches!(outcome, RunWithGraceOutcome::HardAborted));
        assert!(elapsed >= deadline);
        assert!(elapsed < deadline + Duration::from_millis(50));
    }
}
