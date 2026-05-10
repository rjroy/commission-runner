//! Crash recovery integration test.
//!
//! Maps to spec success criterion 5, REQ-RUNNER-11a, REQ-RESPONSE-21.
//!
//! Strategy: configure a backend that streams 3 turns to the sidecar then
//! hangs forever. Once the sidecar has 3 lines we abort the runner's join
//! handle, which drops the runtime under the in-flight dispatch (the
//! closest in-process simulation of SIGKILL — no `Drop` impl gets to run on
//! the dispatch task's owned data).
//!
//! On the second `start_runner` against the same state DB and response dir,
//! the startup recovery sweep (REQ-RUNNER-11a) MUST:
//! - transition the abandoned `in_progress` row to `failed`,
//! - emit a recovery response file using the sidecar's 3 turns,
//! - delete the sidecar (REQ-RESPONSE-19).

#![cfg(feature = "test-fixtures")]

mod integration_common;

use std::sync::Arc;
use std::time::Duration;

use integration_common::{
    fixtures::{minimal_intent_body, read_response_frontmatter},
    scripted_backend::{Behaviour, ScriptedBackend},
    scripted_registry_with, start_runner, ConfigBuilder, IntentDirSpec,
};

use commission_runner::{
    backend::BackendErrorCode,
    response::{recovery::RECOVERY_ERROR_MESSAGE, ResponseStatus},
};

#[tokio::test]
async fn crash_mid_dispatch_recovers_to_failed_with_response() {
    let env = ConfigBuilder::default()
        .with_dir(IntentDirSpec::new("alpha", "fake"))
        // Larger deadline so the soft-cancel doesn't fire and translate the
        // hang into an in-band cancellation; we want the runtime drop to be
        // the only resolution path on this run.
        .cancellation_deadline_secs(60)
        .build();

    // Snapshot paths before `env` is moved into `start_runner`.
    let config_path = env.config_path.clone();
    let state_db_path = env.state_db_path.clone();
    let alpha_intent = env.dirs[0].1.clone();
    let alpha_response = env.dirs[0].2.clone();
    let temp_handle = env.temp;

    // First run: streamer that emits 3 turns and hangs.
    let backend = Arc::new(ScriptedBackend::new(Behaviour::StreamThenHang {
        n_turns: 3,
    }));
    let registry = scripted_registry_with(vec![("fake", backend)]);

    // Reconstruct a TestEnv from the snapshot we took. The harness signature
    // takes ownership; we rebuild here from the same paths so the second run
    // can do the same.
    use integration_common::fixtures::TestEnv;
    let env_first = TestEnv {
        temp: temp_handle,
        config_path: config_path.clone(),
        state_db_path: state_db_path.clone(),
        dirs: vec![(
            "alpha".to_string(),
            alpha_intent.clone(),
            alpha_response.clone(),
        )],
    };

    let handle = start_runner(env_first, registry).await;

    // Drop a well-formed intent.
    std::fs::write(
        alpha_intent.join("hang.md"),
        minimal_intent_body("please stream and hang"),
    )
    .expect("write intent");

    // Wait until the sidecar has 3 complete lines. 5s is generous; the
    // backend has no scripted delay so the first 3 turns flush instantly.
    handle
        .wait_for_sidecar_lines(&alpha_response, "hang", 3, Duration::from_secs(5))
        .await
        .expect("sidecar reaches 3 lines");

    // Abort: drops the runtime tree under the hanging dispatch. The state-DB
    // row stays `in_progress`; the sidecar with 3 turns stays on disk; no
    // canonical response file exists yet.
    let temp_handle = handle.abort();

    // Sanity: response file is NOT yet present, sidecar IS.
    let canonical = alpha_response.join("hang.response.md");
    assert!(
        !canonical.exists(),
        "no canonical response should exist before recovery: {}",
        canonical.display(),
    );
    let sidecar = alpha_response.join("hang.response.partial.jsonl");
    assert!(
        sidecar.exists(),
        "sidecar should be on disk after crash: {}",
        sidecar.display(),
    );

    // Second run: same state DB, same response dir, but a benign backend
    // (the recovery sweep runs BEFORE workers spawn, so the backend factory
    // is invoked but its `run` is never called for the recovered row).
    let benign = Arc::new(ScriptedBackend::new(Behaviour::OneTurnSuccess {
        text: "unused".to_string(),
    }));
    let registry2 = scripted_registry_with(vec![("fake", benign)]);
    let env_second = TestEnv {
        temp: temp_handle,
        config_path,
        state_db_path,
        dirs: vec![("alpha".to_string(), alpha_intent, alpha_response.clone())],
    };
    let handle2 = start_runner(env_second, registry2).await;

    // The recovery sweep runs synchronously inside `serve_with_shutdown`
    // BEFORE the loop starts, so by the time `start_runner` returns (its
    // 150ms warm-up sleep already elapsed) the recovery output is on disk.
    // We still wrap in a short poll to absorb any filesystem-flush jitter.
    let response = handle2
        .wait_for_response(&alpha_response, "hang", Duration::from_secs(5))
        .await
        .expect("recovery wrote response file");

    let fm = read_response_frontmatter(&response);
    assert_eq!(
        fm.status,
        ResponseStatus::Failed,
        "recovery should mark response as failed",
    );
    assert_eq!(fm.error_code, Some(BackendErrorCode::Internal));
    let msg = fm.error_message.as_deref().unwrap_or("");
    assert!(
        msg.contains(RECOVERY_ERROR_MESSAGE),
        "recovery message should contain {RECOVERY_ERROR_MESSAGE:?}; got: {msg:?}",
    );
    assert_eq!(fm.turn_count, 3, "recovered turn count from sidecar");
    // Sidecar deleted post-recovery (REQ-RESPONSE-19).
    assert!(
        !sidecar.exists(),
        "sidecar should be removed after recovery: {}",
        sidecar.display(),
    );

    handle2.shutdown().await.expect("clean shutdown");
}
