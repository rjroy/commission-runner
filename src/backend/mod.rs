//! Backend trait and supporting types.
//!
//! This module defines the contract every concrete agent implementation honors,
//! plus the closed turn-kind set and the runner-owned [`TurnSink`] that backends
//! write through. Concrete backends, the registry, and JSON-Schema validation
//! are added by later phases of the foundation plan.

pub mod claude_sdk;
pub mod pi_rpc;
pub mod registry;
pub mod schema;

#[cfg(any(test, feature = "test-fixtures"))]
pub mod fake;

pub use registry::{
    apply_overrides, default_with_backends, BackendEntry, OverrideError, OverrideOutcome, Registry,
    RegistryError,
};
pub use schema::{compile, CompiledSchema, SchemaCompileError, SchemaError, SchemaValidationError};

#[cfg(any(test, feature = "test-fixtures"))]
pub use fake::{FakeBackend, FakeBackendScript, FakeOutcome};

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// ---------- Turn kinds (REQ-BACKEND-6, REQ-BACKEND-7) ----------

/// The role of a [`Turn::Message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    /// The agent's own response.
    Assistant,
    /// Input from the human user.
    User,
    /// System-level instruction or context.
    System,
}

/// The closed set of turn kinds emitted by a backend.
///
/// Adding a variant is a coordinated breaking change across this crate, the
/// response-format spec REQ-RESPONSE-9, and every concrete backend
/// (REQ-BACKEND-20).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Turn {
    /// A natural-language message from one of the [`MessageRole`] participants.
    Message {
        /// Who is speaking.
        role: MessageRole,
        /// The message body.
        text: String,
    },
    /// A request from the assistant to invoke a tool.
    ToolCall {
        /// Backend-issued identifier used to correlate with [`Turn::ToolResult`].
        id: String,
        /// Tool name.
        name: String,
        /// Tool arguments as JSON.
        arguments: Value,
    },
    /// The result of a previously-issued [`Turn::ToolCall`].
    ToolResult {
        /// The `id` from the originating tool call.
        call_id: String,
        /// Tool result payload as JSON.
        result: Value,
        /// True when the tool reported a failure.
        is_error: bool,
    },
}

/// A [`Turn`] carrying the runner-stamped sequence number and the backend-stamped
/// wall-clock timestamp.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StampedTurn {
    /// Monotonic per-run sequence number assigned by [`TurnSink::send`].
    /// Starts at 1; 0 is reserved as the "unstamped" sentinel.
    pub seq: u64,
    /// Backend-supplied wall-clock timestamp at the moment the turn was emitted.
    pub ts: DateTime<Utc>,
    /// The turn payload. Flattened so the discriminant `kind` sits at the top level.
    #[serde(flatten)]
    pub turn: Turn,
}

// ---------- RunSummary, BackendError, sink (REQ-BACKEND-8, REQ-BACKEND-9) ----------

/// Token usage reported by the backend. All-or-nothing per REQ-BACKEND-8: a backend
/// either reports the full triple or omits the field entirely on [`RunSummary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Input (prompt) tokens consumed.
    pub input: u64,
    /// Output (completion) tokens produced.
    pub output: u64,
    /// Sum of input plus output (or the backend's own equivalent total).
    pub total: u64,
}

/// Final summary returned by a successful backend run.
///
/// `non_exhaustive` enables additive evolution per REQ-BACKEND-8a; downstream
/// consumers cannot match-bind the struct in ways a future field addition would
/// break.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RunSummary {
    /// Optional token usage; `None` when the backend cannot or does not report it.
    pub token_usage: Option<TokenUsage>,
    /// Wall-clock duration of the run, in milliseconds.
    pub duration_ms: u64,
}

impl RunSummary {
    /// Construct the v1 field set. Use this from inside the crate; once optional
    /// fields are added in future revisions, prefer struct-update syntax with a
    /// `Default` impl at construction sites.
    #[must_use]
    pub const fn new(token_usage: Option<TokenUsage>, duration_ms: u64) -> Self {
        Self {
            token_usage,
            duration_ms,
        }
    }
}

/// Closed set of error codes per REQ-BACKEND-9.
///
/// Unlike [`BackendError`], the *code* enum derives [`Deserialize`]: the code is
/// a plain classification value, not authority-laden runner output. The response
/// frontmatter (REQ-RESPONSE-12) stores `error_code` and recovery (Phase 5)
/// reads it back, which requires symmetric serde.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendErrorCode {
    /// The run was cancelled (cooperative cancellation observed).
    Cancelled,
    /// The run exceeded its deadline.
    Timeout,
    /// Authentication or authorization failure.
    Auth,
    /// Network or transport-layer failure.
    Transport,
    /// Protocol-level failure (malformed response, unexpected schema).
    Protocol,
    /// Internal backend error not fitting the categories above.
    Internal,
}

/// Convert a [`BackendErrorCode`] to its on-disk wire spelling.
///
/// The state DB stores `error_code` as the `snake_case` value derived from
/// `BackendErrorCode`'s serde attribute. The runner's sweep path needs that
/// spelling as a `&'static str` without paying serde's allocation overhead,
/// so the mapping is reified here once and consumed by every call site that
/// needs a stable wire string. The match is intentionally explicit: an
/// audit reader can confirm in one place that the DB spelling matches the
/// serde rename rule on [`BackendErrorCode`].
impl From<BackendErrorCode> for &'static str {
    fn from(code: BackendErrorCode) -> Self {
        match code {
            BackendErrorCode::Cancelled => "cancelled",
            BackendErrorCode::Timeout => "timeout",
            BackendErrorCode::Auth => "auth",
            BackendErrorCode::Transport => "transport",
            BackendErrorCode::Protocol => "protocol",
            BackendErrorCode::Internal => "internal",
        }
    }
}

/// Structured failure returned by [`Backend::run`] on the `Err` arm.
///
/// Deliberately not [`Deserialize`]: per REQ-BACKEND-9 the runner attributes
/// `duration_ms` (along with the closed code set) to the failure, and
/// round-tripping a [`BackendError`] through serde would let a caller produce
/// one outside that authority. Serialization is supported for logs and audit.
#[derive(Debug, Clone, Error, Serialize)]
#[error("backend error ({code:?}): {message}")]
pub struct BackendError {
    /// Closed-set classification of the failure.
    pub code: BackendErrorCode,
    /// Human-readable message; not stable for programmatic matching.
    pub message: String,
    /// Wall-clock duration of the run up to the failure, in milliseconds.
    pub duration_ms: u64,
    /// Whether the runner may retry. The runner's retry policy is the final word.
    pub retryable: bool,
}

impl BackendError {
    /// Build a [`BackendError`] from its parts.
    #[must_use]
    pub fn new(
        code: BackendErrorCode,
        message: impl Into<String>,
        duration_ms: u64,
        retryable: bool,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            duration_ms,
            retryable,
        }
    }
}

/// Returned by [`TurnSink::send`] when the receiver has been dropped.
#[derive(Debug, Error)]
#[error("turn sink closed: receiver dropped before backend finished")]
pub struct SinkClosed;

/// Sink the backend writes turns into.
///
/// Wraps a bounded [`tokio::sync::mpsc::Sender`] for backpressure
/// (REQ-BACKEND-5) and stamps the runner-attributed monotonic sequence number
/// (REQ-BACKEND-7).
///
/// Backends MUST NOT drop or reorder turns. Send-failure ([`SinkClosed`]) is
/// observable; a backend that catches it and continues is in violation of the
/// trait contract.
///
/// Closing semantics (REQ-BACKEND-4a): the sink's `Drop` closes the channel
/// because dropping the underlying [`tokio::sync::mpsc::Sender`] makes the
/// receiver observe channel close. The backend lets the sink go out of scope as
/// the last step of `run`; the runner observes channel close as the signal that
/// no more turns will arrive. There is deliberately no explicit `close` method.
pub struct TurnSink {
    tx: mpsc::Sender<StampedTurn>,
    next_seq: AtomicU64,
}

impl TurnSink {
    /// Default channel capacity for the bounded mpsc backing the sink.
    /// Phase 5 may tune this based on observed backpressure.
    pub const DEFAULT_CAPACITY: usize = 16;

    /// Create a new sink and its paired receiver. The receiver is held by the
    /// runner. Sequence numbers begin at 1 (0 is reserved as the "unstamped"
    /// sentinel).
    #[must_use]
    pub fn new(capacity: usize) -> (Self, mpsc::Receiver<StampedTurn>) {
        let (tx, rx) = mpsc::channel(capacity);
        let sink = Self {
            tx,
            next_seq: AtomicU64::new(1),
        };
        (sink, rx)
    }

    /// Send a turn, awaiting capacity if the channel is full (backpressure).
    /// Stamps `seq` immediately before forwarding.
    ///
    /// # Errors
    ///
    /// Returns [`SinkClosed`] if the receiver has been dropped.
    pub async fn send(&self, turn: Turn, ts: DateTime<Utc>) -> Result<(), SinkClosed> {
        // Relaxed is sufficient: the sink is single-producer in practice (one
        // backend per intent), and even with concurrent sends we only need
        // unique monotonic numbers, not synchronization with other memory.
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let stamped = StampedTurn { seq, ts, turn };
        self.tx.send(stamped).await.map_err(|_| SinkClosed)
    }
}

// ---------- The Backend trait (REQ-BACKEND-11, REQ-BACKEND-16..18) ----------

/// Resolved per-intent context handed to a backend's [`Backend::run`].
///
/// Produced by the runner: frontmatter is converted from YAML to JSON at the
/// dispatch boundary, and `resolved_config` reflects post-override,
/// post-schema-validation state.
#[derive(Debug, Clone)]
pub struct ResolvedIntent {
    /// Runner-assigned identifier for this intent.
    pub intent_id: u64,
    /// Directory name (not full path) the intent originated from.
    pub dir_name: String,
    /// The intent body (markdown after frontmatter).
    pub body: String,
    /// Frontmatter parsed from YAML and converted to JSON.
    pub frontmatter: Value,
    /// Backend-specific configuration after override and schema validation.
    pub resolved_config: Value,
    /// Working directory the backend agent operates against. Passed as `cwd`
    /// to every subprocess spawned for this intent. Set from the owning
    /// `[[intent_dirs]]` entry's `workspace_dir`.
    pub workspace_dir: std::path::PathBuf,
    /// Soft deadline. Backends should observe `cancel` rather than this value
    /// directly; the runner enforces the hard-abort deadline at a higher layer.
    pub cancellation_deadline: Duration,
}

/// The contract every concrete agent implementation honors.
///
/// Lifecycle (REQ-BACKEND-16, REQ-BACKEND-17, REQ-BACKEND-18): one instance per
/// intent directory, reused across intents processed by that directory's
/// worker. `run` is never invoked concurrently on the same instance; backends
/// MAY assume serial calls. Teardown is via `Drop` -- there is deliberately no
/// `shutdown` hook.
///
/// Cancellation (REQ-BACKEND-11): backends MUST observe `cancel` at every
/// plausibly blocking await. The runner enforces a hard-abort deadline at a
/// higher layer.
#[async_trait]
pub trait Backend: Send + Sync {
    /// Run a single intent to completion, streaming turns through `sink` and
    /// returning a [`RunSummary`] on success.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] for any failure mode in [`BackendErrorCode`].
    async fn run(
        &self,
        intent: &ResolvedIntent,
        cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<RunSummary, BackendError>;
}

// Compile-time guard: if anyone makes `Backend` non-object-safe this stops compiling.
#[allow(dead_code)]
fn _assert_object_safe(_: Box<dyn Backend>) {}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use serde_json::json;
    use tokio::time::timeout;

    fn ts() -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(0, 0).expect("epoch is valid")
    }

    fn sample_intent() -> ResolvedIntent {
        ResolvedIntent {
            intent_id: 1,
            dir_name: "test".into(),
            body: "hello".into(),
            frontmatter: json!({}),
            resolved_config: json!({}),
            workspace_dir: std::path::PathBuf::from("/tmp"),
            cancellation_deadline: Duration::from_secs(1),
        }
    }

    struct NoopBackend;

    #[async_trait]
    impl Backend for NoopBackend {
        async fn run(
            &self,
            _intent: &ResolvedIntent,
            _cancel: CancellationToken,
            _sink: TurnSink,
        ) -> Result<RunSummary, BackendError> {
            Ok(RunSummary::new(None, 0))
        }
    }

    // 1. Object safety: take a constructed Box<dyn Backend> and call its method.
    #[tokio::test]
    async fn backend_is_object_safe() {
        let backend: Box<dyn Backend> = Box::new(NoopBackend);
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let cancel = CancellationToken::new();
        let intent = sample_intent();
        let summary = backend.run(&intent, cancel, sink).await.expect("noop run");
        assert_eq!(summary.duration_ms, 0);
        assert!(summary.token_usage.is_none());
    }

    // 2. TurnSink seq stamping.
    #[tokio::test]
    async fn turn_sink_stamps_sequence_in_order() {
        let (sink, mut rx) = TurnSink::new(4);
        let handle = tokio::spawn(async move {
            for i in 0..3 {
                sink.send(
                    Turn::Message {
                        role: MessageRole::User,
                        text: format!("msg {i}"),
                    },
                    ts(),
                )
                .await
                .expect("send succeeds");
            }
            // sink dropped here, closing channel
        });

        let mut seqs = Vec::new();
        while let Some(stamped) = rx.recv().await {
            seqs.push(stamped.seq);
        }
        handle.await.expect("sender task joins");
        assert_eq!(seqs, vec![1, 2, 3]);
    }

    // 3. TurnSink backpressure.
    #[tokio::test]
    async fn turn_sink_applies_backpressure() {
        let (sink, mut rx) = TurnSink::new(1);

        // Turn 1 fits in capacity and returns immediately.
        sink.send(
            Turn::Message {
                role: MessageRole::User,
                text: "first".into(),
            },
            ts(),
        )
        .await
        .expect("first send fits in capacity");

        // Spawn turn 2; the channel is full, so this send must await capacity.
        let send_task = tokio::spawn(async move {
            sink.send(
                Turn::Message {
                    role: MessageRole::User,
                    text: "second".into(),
                },
                ts(),
            )
            .await
        });

        // Yield long enough for the spawned task to be polled and observe
        // channel-full. Real sleep, not wrapped in timeout: we want the runtime
        // to actually schedule the spawned send before we check its state.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !send_task.is_finished(),
            "second send must still be blocked on capacity"
        );

        // Drain turn 1; that frees capacity for the awaiting send.
        let first = rx.recv().await.expect("first turn arrives");
        assert_eq!(first.seq, 1);

        // Once capacity opens, the spawned send must complete promptly.
        timeout(Duration::from_secs(1), send_task)
            .await
            .expect("spawned send completes after drain")
            .expect("task joins")
            .expect("send returns Ok");

        // Both turns are now observable in order.
        let second = rx.recv().await.expect("second turn arrives");
        assert_eq!(second.seq, 2);
    }

    // 4. TurnSink closed observation.
    #[tokio::test]
    async fn dropping_sink_closes_receiver() {
        let (sink, mut rx) = TurnSink::new(4);
        drop(sink);
        assert!(rx.recv().await.is_none());
    }

    // 5. SinkClosed error when receiver dropped.
    #[tokio::test]
    async fn send_returns_sink_closed_after_receiver_dropped() {
        let (sink, rx) = TurnSink::new(4);
        drop(rx);
        let err = sink
            .send(
                Turn::Message {
                    role: MessageRole::Assistant,
                    text: "lost".into(),
                },
                ts(),
            )
            .await
            .expect_err("receiver gone");
        // SinkClosed is a unit struct; just confirm the Display is non-empty.
        assert!(!err.to_string().is_empty());
    }

    // 6. Turn serde round-trip and on-the-wire shape.
    #[test]
    fn turn_message_roundtrip() {
        let turn = Turn::Message {
            role: MessageRole::Assistant,
            text: "hi".into(),
        };
        let v = serde_json::to_value(&turn).expect("serialize");
        assert_eq!(v["kind"], "message");
        assert_eq!(v["role"], "assistant");
        assert_eq!(v["text"], "hi");
        let back: Turn = serde_json::from_value(v).expect("deserialize");
        match back {
            Turn::Message { role, text } => {
                assert_eq!(role, MessageRole::Assistant);
                assert_eq!(text, "hi");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn turn_tool_call_roundtrip() {
        let turn = Turn::ToolCall {
            id: "c1".into(),
            name: "fs.read".into(),
            arguments: json!({"path": "/tmp"}),
        };
        let v = serde_json::to_value(&turn).expect("serialize");
        assert_eq!(v["kind"], "tool_call");
        assert_eq!(v["id"], "c1");
        assert_eq!(v["name"], "fs.read");
        let back: Turn = serde_json::from_value(v).expect("deserialize");
        assert!(matches!(back, Turn::ToolCall { .. }));
    }

    #[test]
    fn turn_tool_result_roundtrip() {
        let turn = Turn::ToolResult {
            call_id: "c1".into(),
            result: json!({"ok": true}),
            is_error: false,
        };
        let v = serde_json::to_value(&turn).expect("serialize");
        assert_eq!(v["kind"], "tool_result");
        assert_eq!(v["call_id"], "c1");
        assert_eq!(v["is_error"], false);
        let back: Turn = serde_json::from_value(v).expect("deserialize");
        assert!(matches!(back, Turn::ToolResult { .. }));
    }

    // 7. StampedTurn serde flattens the inner Turn.
    #[test]
    fn stamped_turn_flattens_kind_at_top_level() {
        let stamped = StampedTurn {
            seq: 42,
            ts: ts(),
            turn: Turn::Message {
                role: MessageRole::System,
                text: "boot".into(),
            },
        };
        let v = serde_json::to_value(&stamped).expect("serialize");
        assert_eq!(v["seq"], 42);
        assert_eq!(v["kind"], "message");
        assert_eq!(v["role"], "system");
        assert_eq!(v["text"], "boot");
        assert!(v.get("ts").is_some());
        let back: StampedTurn = serde_json::from_value(v).expect("deserialize");
        assert_eq!(back.seq, 42);
        assert!(matches!(back.turn, Turn::Message { .. }));
    }

    // 8. RunSummary construction and serde with non_exhaustive.
    #[test]
    fn run_summary_constructs_and_serializes() {
        let empty = RunSummary::new(None, 100);
        let v = serde_json::to_value(&empty).expect("serialize empty");
        assert_eq!(v["duration_ms"], 100);
        assert!(v["token_usage"].is_null());

        let full = RunSummary::new(
            Some(TokenUsage {
                input: 1,
                output: 2,
                total: 3,
            }),
            200,
        );
        let v = serde_json::to_value(&full).expect("serialize full");
        assert_eq!(v["duration_ms"], 200);
        assert_eq!(v["token_usage"]["input"], 1);
        assert_eq!(v["token_usage"]["output"], 2);
        assert_eq!(v["token_usage"]["total"], 3);
    }

    // 8b. BackendErrorCode -> &'static str mapping. The state DB stores the
    // wire spelling; the From impl is the runner's path to that spelling.
    // Match-exhaustive so adding a variant forces a corresponding test
    // assertion (and a corresponding match arm in the From impl).
    #[test]
    fn backend_error_code_into_str_matches_state_storage() {
        // Iterate every variant. The match here is the audit anchor: a
        // future `BackendErrorCode::Foo` variant won't compile until both
        // this test and the From impl are updated.
        for code in [
            BackendErrorCode::Cancelled,
            BackendErrorCode::Timeout,
            BackendErrorCode::Auth,
            BackendErrorCode::Transport,
            BackendErrorCode::Protocol,
            BackendErrorCode::Internal,
        ] {
            let s: &'static str = code.into();
            let expected = match code {
                BackendErrorCode::Cancelled => "cancelled",
                BackendErrorCode::Timeout => "timeout",
                BackendErrorCode::Auth => "auth",
                BackendErrorCode::Transport => "transport",
                BackendErrorCode::Protocol => "protocol",
                BackendErrorCode::Internal => "internal",
            };
            assert_eq!(s, expected, "wrong wire spelling for {code:?}");
        }
    }

    // 9. BackendError serializes with snake_case codes. Deliberately
    // serialize-only: round-tripping a BackendError would let a caller fabricate
    // a `duration_ms` that bypasses the runner's authoritative accounting per
    // REQ-BACKEND-9.
    #[test]
    fn backend_error_serializes_with_snake_case_codes() {
        let err = BackendError::new(BackendErrorCode::Cancelled, "user abort", 50, false);
        let v = serde_json::to_value(&err).expect("serialize");
        assert_eq!(v["code"], "cancelled");
        assert_eq!(v["message"], "user abort");
        assert_eq!(v["duration_ms"], 50);
        assert_eq!(v["retryable"], false);

        // Spot-check another variant.
        let err = BackendError::new(BackendErrorCode::Transport, "io", 1, true);
        let v = serde_json::to_value(&err).expect("serialize");
        assert_eq!(v["code"], "transport");

        // The snake_case wire spelling for BackendErrorCode itself is
        // load-bearing for log/audit consumers; assert it directly.
        assert_eq!(
            serde_json::to_value(BackendErrorCode::Cancelled).expect("serialize code"),
            Value::String("cancelled".into()),
        );
    }
}
