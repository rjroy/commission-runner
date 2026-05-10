//! Golden-path integration test: a well-formed intent flows end-to-end into a
//! `succeeded` response file with the recorded turn embedded.
//!
//! Maps to spec success criteria 1 and 2 (Phase 9 plan step 14).

#![cfg(feature = "test-fixtures")]

mod integration_common;

use std::sync::Arc;
use std::time::Duration;

use integration_common::{
    fixtures::{minimal_intent_body, read_response_frontmatter},
    scripted_backend::{Behaviour, ScriptedBackend},
    scripted_registry_with, start_runner, ConfigBuilder, IntentDirSpec,
};

use commission_runner::response::ResponseStatus;

#[tokio::test]
async fn runner_processes_well_formed_intent_to_response() {
    let env = ConfigBuilder::default()
        .with_dir(IntentDirSpec::new("alpha", "fake"))
        .build();

    let backend = Arc::new(ScriptedBackend::new(Behaviour::OneTurnSuccess {
        text: "hello from alpha".to_string(),
    }));
    let registry = scripted_registry_with(vec![("fake", backend)]);

    let handle = start_runner(env, registry).await;
    let (alpha_intent_dir, alpha_response_dir) = {
        let (n, i, r) = &handle.dirs[0];
        assert_eq!(n, "alpha");
        (i.clone(), r.clone())
    };

    // Drop a well-formed intent.
    let intent_path = alpha_intent_dir.join("hello.md");
    std::fs::write(&intent_path, minimal_intent_body("hello")).expect("write intent");

    // Wait for the response file. 5s is plenty: there is no scripted delay.
    let response_path = handle
        .wait_for_response(&alpha_response_dir, "hello", Duration::from_secs(5))
        .await
        .expect("response file appears");

    // Frontmatter checks: `status: succeeded`, turn_count = 1, sidecar absent.
    let fm = read_response_frontmatter(&response_path);
    assert_eq!(fm.status, ResponseStatus::Succeeded, "status field");
    assert_eq!(fm.turn_count, 1, "turn_count field");
    assert_eq!(fm.dir_name, "alpha");
    assert_eq!(fm.filename, "hello.md");
    assert!(fm.intent_id >= 1, "intent_id assigned");

    let sidecar = alpha_response_dir.join("hello.response.partial.jsonl");
    assert!(
        !handle.path_exists(&sidecar),
        "sidecar should be deleted after successful finalize: {}",
        sidecar.display(),
    );

    handle.shutdown().await.expect("clean shutdown");
}
