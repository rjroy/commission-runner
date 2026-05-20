//! Test fixture: a scriptable in-memory backend.
//!
//! Each call to `Backend::run` consumes one script from the front of an internal queue
//! and replays it against the provided sink. Tests that need N runs queue N scripts.
//!
//! Available behind `#[cfg(any(test, feature = "test-fixtures"))]` so production
//! builds do not link this module.

#![cfg(any(test, feature = "test-fixtures"))]

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use async_trait::async_trait;
use chrono::Utc;
use tokio_util::sync::CancellationToken;

use crate::backend::{
    Backend, BackendError, BackendErrorCode, ResolvedIntent, RunSummary, TokenUsage, Turn, TurnSink,
};

/// One scripted run for [`FakeBackend`]. Streams `turns` through the sink in order,
/// then resolves to `outcome`.
#[derive(Debug, Clone)]
pub struct FakeBackendScript {
    /// Turns to deliver, in order, before resolving.
    pub turns: Vec<Turn>,
    /// What the run resolves to after the turns are sent.
    pub outcome: FakeOutcome,
}

/// How a [`FakeBackendScript`] resolves.
#[derive(Debug, Clone)]
pub enum FakeOutcome {
    /// Resolve as `Ok(RunSummary)` with the supplied token usage and the
    /// run's measured wall-clock duration.
    Success {
        /// Token usage to attach to the [`RunSummary`]; `None` mirrors backends
        /// that cannot report usage.
        token_usage: Option<TokenUsage>,
    },
    /// Resolve as `Err(BackendError)` with the supplied code and message.
    /// `duration_ms` is filled in by the run from the measured wall-clock duration.
    Failure {
        /// Closed-set classification surfaced on the resulting [`BackendError`].
        code: BackendErrorCode,
        /// Human-readable message attached to the [`BackendError`].
        message: String,
    },
    /// Wait on the cancellation token until tripped, then resolve as
    /// `Err(BackendError { code: cancelled, ... })`. Used to exercise REQ-BACKEND-11.
    ///
    /// Caller contract: the test MUST trip the cancellation token within a bounded
    /// window (use `tokio::time::timeout` around the `JoinHandle` to enforce). A
    /// `Cancellable` script with no `cancel.cancel()` call hangs the run future
    /// indefinitely. Pre-cancellation turns in `turns` are streamed first; the wait
    /// happens after them.
    Cancellable,
    /// Panic inside `run`. Used to verify panic isolation (REQ-BACKEND-10).
    Panic,
}

/// Scriptable backend used by integration and unit tests. One instance can serve
/// multiple runs by queueing scripts in advance; runs consume the queue front-to-back.
///
/// Calling [`Backend::run`] with an empty queue panics with a clear message; tests
/// that add scripts incrementally should use [`FakeBackend::enqueue`].
pub struct FakeBackend {
    scripts: Mutex<VecDeque<FakeBackendScript>>,
}

impl FakeBackend {
    /// Construct with the given scripts, in run order.
    #[must_use]
    pub fn new(scripts: Vec<FakeBackendScript>) -> Self {
        Self {
            scripts: Mutex::new(scripts.into()),
        }
    }

    /// Append a script to the queue. Useful when test setup adds scripts incrementally.
    ///
    /// # Panics
    ///
    /// Panics if the internal script mutex is poisoned (a programmer error in
    /// the test fixture).
    pub fn enqueue(&self, script: FakeBackendScript) {
        self.lock_scripts().push_back(script);
    }

    /// Number of scripts remaining in the queue.
    ///
    /// # Panics
    ///
    /// Panics if the internal script mutex is poisoned.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.lock_scripts().len()
    }

    /// Lock the script queue. Centralizes the poison-panic message so call
    /// sites stay short and consistent.
    fn lock_scripts(&self) -> MutexGuard<'_, VecDeque<FakeBackendScript>> {
        self.scripts.lock().expect("script mutex poisoned")
    }
}

#[async_trait]
impl Backend for FakeBackend {
    async fn run(
        &self,
        _intent: &ResolvedIntent,
        cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<RunSummary, BackendError> {
        let started = Instant::now();
        let script = self
            .lock_scripts()
            .pop_front()
            .expect("FakeBackend: run() called with no script queued");

        match script.outcome {
            FakeOutcome::Panic => {
                panic!("FakeBackend: scripted panic");
            }
            FakeOutcome::Cancellable => {
                // Stream any pre-cancellation turns first.
                for turn in script.turns {
                    if cancel.is_cancelled() {
                        break;
                    }
                    if sink.send(turn, Utc::now()).await.is_err() {
                        return Err(sink_closed_error(started));
                    }
                }
                cancel.cancelled().await;
                Err(BackendError::new(
                    BackendErrorCode::Cancelled,
                    "FakeBackend: cancellable script tripped",
                    duration_ms(started),
                    false,
                ))
            }
            FakeOutcome::Success { token_usage } => {
                for turn in script.turns {
                    if sink.send(turn, Utc::now()).await.is_err() {
                        return Err(sink_closed_error(started));
                    }
                }
                Ok(RunSummary::new(token_usage, duration_ms(started)))
            }
            FakeOutcome::Failure { code, message } => {
                for turn in script.turns {
                    if sink.send(turn, Utc::now()).await.is_err() {
                        // Sink closure is the more proximate failure; the configured
                        // code/message is shadowed in favor of the sink-closed report.
                        return Err(sink_closed_error(started));
                    }
                }
                Err(BackendError::new(
                    code,
                    message,
                    duration_ms(started),
                    false,
                ))
            }
        }
    }
}

/// Build the `Protocol`/"sink closed" error all three outcome arms emit when
/// the sink's receiver is dropped mid-script.
fn sink_closed_error(started: Instant) -> BackendError {
    BackendError::new(
        BackendErrorCode::Protocol,
        "sink closed",
        duration_ms(started),
        false,
    )
}

// `.min(u128::from(u64::MAX))` clamps before the cast, but clippy still flags
// the `as u64` itself; the allow is paired with the explicit clamp above.
#[allow(clippy::cast_possible_truncation)]
fn duration_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::panic::AssertUnwindSafe;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::time::timeout;

    use crate::backend::{MessageRole, StampedTurn};

    fn intent() -> ResolvedIntent {
        ResolvedIntent {
            intent_id: 1,
            dir_name: "fake-dir".into(),
            body: "test body".into(),
            frontmatter: serde_json::Value::Null,
            resolved_config: serde_json::Value::Null,
            workspace_dir: PathBuf::from("/tmp"),
            cancellation_deadline: Duration::from_secs(5),
        }
    }

    fn msg(text: &str) -> Turn {
        Turn::Message {
            role: MessageRole::Assistant,
            text: text.into(),
        }
    }

    async fn drain(mut rx: tokio::sync::mpsc::Receiver<StampedTurn>) -> Vec<StampedTurn> {
        let mut out = Vec::new();
        while let Some(t) = rx.recv().await {
            out.push(t);
        }
        out
    }

    // 1. Script with N turns delivers them in order with monotonic seq starting at 1.
    #[tokio::test]
    async fn success_script_delivers_turns_in_order_with_monotonic_seq() {
        let backend = FakeBackend::new(vec![FakeBackendScript {
            turns: vec![msg("one"), msg("two"), msg("three")],
            outcome: FakeOutcome::Success {
                token_usage: Some(TokenUsage {
                    input: 5,
                    output: 7,
                    total: 12,
                }),
            },
        }]);

        let (sink, rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let cancel = CancellationToken::new();
        let intent = intent();

        let summary = backend
            .run(&intent, cancel, sink)
            .await
            .expect("success outcome");

        let stamped = drain(rx).await;
        assert_eq!(stamped.len(), 3);
        assert_eq!(stamped[0].seq, 1);
        assert_eq!(stamped[1].seq, 2);
        assert_eq!(stamped[2].seq, 3);
        for (i, want) in ["one", "two", "three"].iter().enumerate() {
            match &stamped[i].turn {
                Turn::Message { text, .. } => assert_eq!(text, want),
                _ => panic!("expected Message variant"),
            }
        }
        let usage = summary.token_usage.expect("usage reported");
        assert_eq!(usage.total, 12);
    }

    // 2. Cancellable script returns `cancelled` shortly after the token is tripped.
    #[tokio::test]
    async fn cancellable_script_returns_cancelled_after_token_trip() {
        let backend = Arc::new(FakeBackend::new(vec![FakeBackendScript {
            turns: vec![],
            outcome: FakeOutcome::Cancellable,
        }]));
        let cancel = CancellationToken::new();
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);

        let backend_clone = Arc::clone(&backend);
        let cancel_clone = cancel.clone();
        let join = tokio::spawn(async move {
            let intent = intent();
            backend_clone.run(&intent, cancel_clone, sink).await
        });

        // Brief pause so the spawned run is parked on `cancelled().await`.
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();

        let result = timeout(Duration::from_millis(100), join)
            .await
            .expect("cancellation observed in time")
            .expect("task joins")
            .expect_err("expected cancelled error");

        assert_eq!(result.code, BackendErrorCode::Cancelled);
        // Wall-clock should reflect the wait; non-zero, though small.
        assert!(result.duration_ms < 1_000);
    }

    // 3. Panic outcome panics inside `run` without propagating to the caller task.
    #[tokio::test]
    async fn panic_script_panics_inside_run() {
        let backend = Arc::new(FakeBackend::new(vec![FakeBackendScript {
            turns: vec![],
            outcome: FakeOutcome::Panic,
        }]));
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let cancel = CancellationToken::new();
        let backend_clone = Arc::clone(&backend);

        let join = tokio::spawn(async move {
            let intent = intent();
            backend_clone.run(&intent, cancel, sink).await
        });

        let joined = join.await;
        assert!(
            joined.is_err(),
            "spawned task should report panic via JoinError"
        );
        assert!(joined.unwrap_err().is_panic());
    }

    // 4. Failure outcome returns the supplied code and message verbatim.
    #[tokio::test]
    async fn failure_script_returns_supplied_code_and_message() {
        let backend = FakeBackend::new(vec![FakeBackendScript {
            turns: vec![],
            outcome: FakeOutcome::Failure {
                code: BackendErrorCode::Transport,
                message: "network down".into(),
            },
        }]);
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let cancel = CancellationToken::new();

        let err = backend
            .run(&intent(), cancel, sink)
            .await
            .expect_err("failure outcome");
        assert_eq!(err.code, BackendErrorCode::Transport);
        assert_eq!(err.message, "network down");
    }

    // 5. Multiple scripts queued; consumed in FIFO order.
    #[tokio::test]
    async fn multiple_scripts_consumed_in_fifo_order() {
        let backend = FakeBackend::new(vec![
            FakeBackendScript {
                turns: vec![msg("first")],
                outcome: FakeOutcome::Success { token_usage: None },
            },
            FakeBackendScript {
                turns: vec![],
                outcome: FakeOutcome::Failure {
                    code: BackendErrorCode::Auth,
                    message: "second".into(),
                },
            },
        ]);

        // First run: success.
        let (sink, rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let cancel = CancellationToken::new();
        let intent = intent();
        backend
            .run(&intent, cancel, sink)
            .await
            .expect("first run succeeds");
        let drained = drain(rx).await;
        assert_eq!(drained.len(), 1);
        match &drained[0].turn {
            Turn::Message { text, .. } => assert_eq!(text, "first"),
            _ => panic!("expected Message"),
        }

        // Second run: failure.
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let cancel = CancellationToken::new();
        let err = backend
            .run(&intent, cancel, sink)
            .await
            .expect_err("second run fails");
        assert_eq!(err.code, BackendErrorCode::Auth);
        assert_eq!(err.message, "second");
    }

    // 6. `pending()` reflects queue depth across construction and consumption.
    #[tokio::test]
    async fn pending_reflects_queue_depth() {
        let backend = FakeBackend::new(vec![
            FakeBackendScript {
                turns: vec![],
                outcome: FakeOutcome::Success { token_usage: None },
            },
            FakeBackendScript {
                turns: vec![],
                outcome: FakeOutcome::Success { token_usage: None },
            },
            FakeBackendScript {
                turns: vec![],
                outcome: FakeOutcome::Success { token_usage: None },
            },
        ]);
        assert_eq!(backend.pending(), 3);

        let intent = intent();
        for _ in 0..2 {
            let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
            backend
                .run(&intent, CancellationToken::new(), sink)
                .await
                .expect("queued success");
        }
        assert_eq!(backend.pending(), 1);
    }

    // 7. `enqueue` then drain to zero, plus empty-queue panic via catch_unwind.
    #[tokio::test]
    async fn enqueue_grows_queue_and_empty_queue_panics() {
        let backend = FakeBackend::new(vec![]);
        assert_eq!(backend.pending(), 0);
        backend.enqueue(FakeBackendScript {
            turns: vec![msg("hi")],
            outcome: FakeOutcome::Success { token_usage: None },
        });
        assert_eq!(backend.pending(), 1);

        // Consume the queued script.
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        backend
            .run(&intent(), CancellationToken::new(), sink)
            .await
            .expect("queued script ran");
        assert_eq!(backend.pending(), 0);

        // Calling run with an empty queue must panic. catch_unwind on the
        // sync wrapper around a current_thread runtime gives a deterministic
        // boundary for the panic.
        let panicked = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async {
                let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
                let _ = backend.run(&intent(), CancellationToken::new(), sink).await;
            });
        }))
        .is_err();
        assert!(panicked, "empty-queue run must panic");
    }
}
