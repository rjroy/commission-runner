//! Real-CLI integration test for the `pi-rpc` backend.
//!
//! This is the only test in the suite that talks to the live `pi` CLI (and,
//! transitively, the network). This test:
//!
//! 1. Confirms the `pi` CLI is locatable and the factory probe passes.
//! 2. Drives a single trivial intent end-to-end and asserts a real assistant
//!    Message turn round-trips out of the backend.
//!
//! ## Gating: env var, not `#[ignore]`
//!
//! The test compiles unconditionally so CI without the env var still exercises
//! the test binary's compile path. At runtime, the test body checks for
//! `RUN_PI_INTEGRATION` and early-exits with a clear message when it isn't set.
//! A CI job that sets the env var picks the test up by name without juggling
//! `--ignored` flags.
//!
//! ## What "pass" means on an unauthenticated host
//!
//! When the env var IS set but the host's `pi` CLI isn't logged in, `Backend::run`
//! surfaces that as `BackendErrorCode::Auth`. The test treats `Auth` as an
//! acceptable outcome: the gating contract is "the backend reached the CLI and
//! got an auth signal back," which is exactly what an unauthenticated host
//! produces. A logged-in host produces a successful run; both shapes are
//! documented success conditions of this test.
//!
//! Any other failure (factory probe error, transport/timeout/protocol error,
//! `Internal`) fails the test loudly. Those represent real regressions in the
//! CLI pin or the lifecycle wiring.
//!
//! ## Timeout
//!
//! The whole `run` future is wrapped in a 60-second `tokio::time::timeout` so a
//! wedged subprocess can't pin the test runner indefinitely.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tempfile::tempdir;
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use commission_runner::backend::{
    default_with_backends, BackendErrorCode, MessageRole, ResolvedIntent, StampedTurn, Turn,
    TurnSink,
};

const RUN_GATE_ENV: &str = "RUN_PI_INTEGRATION";
const RUN_TIMEOUT: Duration = Duration::from_secs(60);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_rpc_integration_smoke_test() {
    if std::env::var_os(RUN_GATE_ENV).is_none() {
        eprintln!(
            "skipped: set {RUN_GATE_ENV}=1 to run the real-CLI integration test \
             (requires `pi` on PATH; an authenticated CLI exercises the success path, \
             an unauthenticated one exercises the auth-classification path)"
        );
        return;
    }

    let working_dir = tempdir().expect("working_dir tempdir");

    // Build the registry pre-populated with the real `pi-rpc` backend. The
    // factory probe runs as a precondition: a missing or non-executable CLI
    // surfaces here, BEFORE we get to drive the lifecycle.
    let registry = default_with_backends();

    // Minimal config: working_dir is the only required field. system_prompt
    // scopes the run so the success path is cheap. pi_cli_path is unset so the
    // factory resolves via PATH.
    let resolved_config = json!({
        "working_dir": working_dir.path().to_string_lossy(),
        "system_prompt": "You are a test agent. Reply with the single word 'pong' and nothing else.",
    });

    // The factory's probe is sync-but-async-driven; spawn_blocking mirrors the
    // convention from the in-tree factory tests so the probe's internal
    // block_on can't collide with the test runtime.
    let resolved_for_build = resolved_config.clone();
    let backend =
        match tokio::task::spawn_blocking(move || registry.build("pi-rpc", &resolved_for_build))
            .await
            .expect("blocking joins")
        {
            Ok(b) => b,
            Err(err) => {
                panic!("pi-rpc factory build failed (is `pi` on PATH and executable?): {err}")
            }
        };

    let intent = ResolvedIntent {
        intent_id: 1,
        dir_name: "pi-rpc-real-cli".into(),
        body: "ping".into(),
        frontmatter: json!({}),
        resolved_config,
        workspace_dir: working_dir.path().to_path_buf(),
        cancellation_deadline: Duration::from_secs(45),
    };

    let (sink, mut rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
    let collected: Arc<Mutex<Vec<StampedTurn>>> = Arc::new(Mutex::new(Vec::new()));
    let collected_writer = Arc::clone(&collected);
    let drain_handle = tokio::spawn(async move {
        while let Some(t) = rx.recv().await {
            collected_writer.lock().await.push(t);
        }
    });

    let cancel = CancellationToken::new();
    let run_fut = backend.run(&intent, cancel, sink);

    let outcome = match timeout(RUN_TIMEOUT, run_fut).await {
        Ok(o) => o,
        Err(_) => panic!(
            "pi-rpc run did not return within {}s; subprocess may be wedged",
            RUN_TIMEOUT.as_secs()
        ),
    };

    drain_handle.await.expect("drain task joins");
    let turns = collected.lock().await.clone();

    match outcome {
        Ok(summary) => {
            // Success path: at least one assistant Message turn delivered, and
            // the backend reported usage.
            let assistant_messages = turns
                .iter()
                .filter(|t| {
                    matches!(
                        &t.turn,
                        Turn::Message {
                            role: MessageRole::Assistant,
                            ..
                        }
                    )
                })
                .count();
            assert!(
                assistant_messages >= 1,
                "expected at least one assistant Message turn; got {} stamped turns: {:?}",
                turns.len(),
                turns
            );
            assert!(
                summary.token_usage.is_some(),
                "expected token_usage from the pi CLI response; got None. \
                 Either the pi CLI stopped emitting usage or the lifecycle dropped the result \
                 before recording it. Full summary: {summary:?}"
            );
        }
        Err(err) if err.code == BackendErrorCode::Auth => {
            // Acceptable on an unauthenticated host: the backend reached the
            // CLI, the CLI rejected the request for auth reasons, the classifier
            // mapped it to `Auth`. This still validates the backend<->CLI
            // handshake up to the auth boundary.
            eprintln!(
                "pi-rpc real-CLI test: host is not authenticated (BackendErrorCode::Auth). \
                 Treating as a clean skip: {message}",
                message = err.message
            );
        }
        Err(err) => panic!(
            "pi-rpc run failed with non-auth error code {:?}: {} \
             (duration_ms={}, turns_observed={})",
            err.code,
            err.message,
            err.duration_ms,
            turns.len()
        ),
    }
}
