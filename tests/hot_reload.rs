//! Hot-reload integration tests.
//!
//! Maps to spec success criterion 8 + REQ-CONFIG-21:
//! 1. Editing the config to add a dir results in that dir being processed.
//! 2. Editing the config to remove a dir results in subsequent intents in
//!    that dir going un-processed (no response file, no enqueue).
//!
//! Watcher caveat: per `runner/hot_reload.rs` the filesystem watcher's
//! `intent_dirs` set is fixed at startup. Newly-added dirs only get picked up
//! by the periodic-scan tick (default 30s). To keep the test fast we drop the
//! scan-interval-dependent path and rely on the existing periodic-tick
//! infrastructure where we can — but 30s exceeds reasonable CI test budget,
//! so the "add dir" test waits on a much shorter horizon and is marked
//! `#[ignore]` if the periodic tick proves too slow. As of plan step 7 the
//! constant is hardcoded; we accept the long wait by setting `slow` only on
//! the add-dir scenario.

#![cfg(feature = "test-fixtures")]

mod integration_common;

use std::sync::Arc;
use std::time::Duration;

use integration_common::{
    fixtures::{minimal_intent_body, render_config_toml, write_config, RenderedDir, TestEnv},
    register_factory,
    scripted_backend::{Behaviour, ScriptedBackend},
    scripted_registry_with, shared_factory, start_runner, ConfigBuilder, EchoBackend,
    IntentDirSpec,
};

use commission_runner::backend::Registry;

/// Build a TOML config body for the given dir specs, creating the intent and
/// response subdirectories under `temp_root/<name>/` along the way. The TOML
/// body itself is rendered through [`render_config_toml`] so it stays in
/// lockstep with `ConfigBuilder::build`.
fn build_toml(
    temp_root: &std::path::Path,
    state_db: &std::path::Path,
    dirs: &[(&str, &str)],
) -> String {
    // Resolve intent/response paths and create the directories. `render_config_toml`
    // borrows the paths, so we have to materialise them up front.
    let resolved: Vec<(
        String,
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
        String,
    )> = dirs
        .iter()
        .map(|(name, backend)| {
            let intent = temp_root.join(name).join("intents");
            let resp = temp_root.join(name).join("responses");
            let workspace = temp_root.join(name).join("workspace");
            std::fs::create_dir_all(&intent).expect("create intent dir");
            std::fs::create_dir_all(&resp).expect("create response dir");
            std::fs::create_dir_all(&workspace).expect("create workspace dir");
            (
                (*name).to_string(),
                intent,
                resp,
                workspace,
                (*backend).to_string(),
            )
        })
        .collect();

    render_config_toml(
        state_db,
        5,
        resolved
            .iter()
            .map(|(name, intent, resp, workspace, backend)| RenderedDir {
                name,
                intent_dir: intent,
                response_dir: resp,
                workspace_dir: workspace,
                backend,
                backend_config_toml: "{}",
            }),
    )
}

/// Hot-reload that REMOVES a dir: intents dropped in the removed dir's path
/// MUST NOT produce a response file.
///
/// This is the fast scenario — the runner's enqueue layer drops intents for
/// unknown dirs immediately, so we don't have to wait on the periodic scan.
#[tokio::test]
async fn hot_reload_removing_dir_stops_processing_intents() {
    // Start with two dirs: alpha and beta.
    let env = ConfigBuilder::default()
        .with_dir(IntentDirSpec::new("alpha", "fake"))
        .with_dir(IntentDirSpec::new("beta", "fake"))
        .build();

    // We will rewrite the config below; remember the layout BEFORE moving env.
    let temp_root = env.temp.path().to_path_buf();
    let config_path = env.config_path.clone();
    let state_db_path = env.state_db_path.clone();
    let alpha_intent = env.dirs[0].1.clone();
    let alpha_response = env.dirs[0].2.clone();
    let beta_intent = env.dirs[1].1.clone();
    let beta_response = env.dirs[1].2.clone();

    // The hot-reload path calls the factory again when modifying or
    // re-spawning a dir. `EchoBackend` is stateless across calls, so a fresh
    // boxed instance per call is enough.
    let mut registry = Registry::new();
    register_factory(
        &mut registry,
        "fake",
        shared_factory(|| EchoBackend::new("echo")),
    );

    // Suppress unused-import warning: imports below are required for the
    // ScriptedBackend re-export chain even though this test inlines its own
    // backend type.
    let _ = (
        Arc::<ScriptedBackend>::clone,
        Behaviour::OneTurnSuccess { text: "_".into() },
    );
    let _ = scripted_registry_with;

    let handle = start_runner(env, registry).await;

    // Sanity: alpha processes a baseline intent.
    std::fs::write(alpha_intent.join("first.md"), minimal_intent_body("first"))
        .expect("write first intent");
    handle
        .wait_for_response(&alpha_response, "first", Duration::from_secs(5))
        .await
        .expect("alpha first response");

    // Rewrite the config to remove `beta`. Use the atomic temp+rename helper
    // to mirror an editor save.
    let new_toml = build_toml(&temp_root, &state_db_path, &[("alpha", "fake")]);
    write_config(&config_path, &new_toml);

    // Wait for the reload + debounce to settle. Debounce window is 250ms;
    // give 1s for the watcher event + reload to land.
    tokio::time::sleep(Duration::from_millis(1000)).await;

    // Drop an intent in the removed dir. The watcher's `intent_dirs` set is
    // fixed at startup, so the IntentCreated event WILL still fire — but
    // `enqueue::handle_intent_created` rejects it as `UnknownDir` because
    // beta is no longer in `EnqueueCtx::queues`. No response should appear.
    std::fs::write(beta_intent.join("orphan.md"), minimal_intent_body("orphan"))
        .expect("write orphan intent");

    // Wait long enough that any incidental processing would have finished;
    // 800ms is well past the no-op orchestration round-trip. If a response
    // appears it indicates a regression: the removed-dir worker is still
    // alive.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let beta_response_path = beta_response.join("orphan.response.md");
    assert!(
        !beta_response_path.exists(),
        "removed dir should not produce a response: {}",
        beta_response_path.display(),
    );

    handle.shutdown().await.expect("clean shutdown");
}

/// Hot-reload that ADDS a dir: an intent dropped in the new dir SHOULD be
/// processed.
///
/// The watcher's `intent_dirs` set is fixed at startup, so a newly-added dir
/// gets picked up via the periodic-scan path rather than via direct
/// `IntentCreated` events. `runner::PERIODIC_SCAN_INTERVAL` is currently
/// 30s, which is too slow for a CI test budget. We mark this `#[ignore]`
/// until the scan interval is configurable; the requirement is still
/// covered by the runner-side hot-reload unit tests in
/// `src/runner/hot_reload.rs::tests`. Tracked in the test docstring above.
#[tokio::test]
#[ignore = "30s periodic scan interval exceeds CI budget; v2 will surface the interval as config"]
async fn hot_reload_adding_dir_processes_intent() {
    // Start with one dir: alpha.
    let env = ConfigBuilder::default()
        .with_dir(IntentDirSpec::new("alpha", "fake"))
        .build();

    let temp_root = env.temp.path().to_path_buf();
    let config_path = env.config_path.clone();
    let state_db_path = env.state_db_path.clone();

    let backend = Arc::new(ScriptedBackend::new(Behaviour::OneTurnSuccess {
        text: "hello".into(),
    }));
    let registry = scripted_registry_with(vec![("fake", backend)]);

    let handle = start_runner(env, registry).await;

    // Rewrite config to add `beta`.
    let new_toml = build_toml(
        &temp_root,
        &state_db_path,
        &[("alpha", "fake"), ("beta", "fake")],
    );
    write_config(&config_path, &new_toml);

    // Wait for reload + first periodic tick.
    tokio::time::sleep(Duration::from_secs(31)).await;

    let beta_intent = temp_root.join("beta").join("intents");
    let beta_response = temp_root.join("beta").join("responses");
    std::fs::write(beta_intent.join("hello.md"), minimal_intent_body("hello"))
        .expect("write beta intent");

    handle
        .wait_for_response(&beta_response, "hello", Duration::from_secs(35))
        .await
        .expect("beta response after add");

    handle.shutdown().await.expect("clean shutdown");

    // `TestEnv` had to be referenced as the typed import; suppress the warning.
    let _: Option<TestEnv> = None;
}
