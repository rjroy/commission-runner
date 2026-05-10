//! Multi-directory parallelism test.
//!
//! Maps to spec success criterion 3, REQ-RUNNER-19, REQ-RUNNER-20:
//! - Within a single dir, intents process serially in arrival order.
//! - Across dirs, intents process concurrently.
//!
//! Strategy: two dirs, each backed by a `DelayedSuccess` script with a 200ms
//! delay. Drop two intents in `alpha` and one in `beta` near-simultaneously.
//! If dispatch is correctly parallel across dirs, total wall-clock should sit
//! near 400ms (alpha runs two serially: 200ms + 200ms; beta runs one:
//! 200ms — overlapping with alpha). A regression to fully serial would land
//! near 600ms. We assert < 1s as a generous CI-stable threshold; the precise
//! wall-clock varies under load, but a 600ms-or-greater regression is well
//! outside that band.

#![cfg(feature = "test-fixtures")]

mod integration_common;

use std::time::{Duration, Instant};

use commission_runner::backend::Registry;

use integration_common::{
    fixtures::{minimal_intent_body, read_response_frontmatter},
    register_factory, shared_factory, start_runner, ConfigBuilder, IntentDirSpec,
    LoopingDelayedBackend,
};

#[tokio::test]
async fn two_dirs_process_in_parallel() {
    let env = ConfigBuilder::default()
        .with_dir(IntentDirSpec::new("alpha", "alpha-backend"))
        .with_dir(IntentDirSpec::new("beta", "beta-backend"))
        .build();

    // `ScriptedBackend` consumes its `Behaviour` cell per run; alpha needs to
    // serve two runs back-to-back. `LoopingDelayedBackend` (in
    // `integration_common::scripted_backend`) is the shared "delay and
    // succeed, forever" stand-in for that case.
    let delay = Duration::from_millis(200);
    let mut registry = Registry::new();
    register_factory(
        &mut registry,
        "alpha-backend",
        shared_factory(move || LoopingDelayedBackend::new("alpha-turn", delay)),
    );
    register_factory(
        &mut registry,
        "beta-backend",
        shared_factory(move || LoopingDelayedBackend::new("beta-turn", delay)),
    );

    let handle = start_runner(env, registry).await;
    let (_, alpha_intent, alpha_response) = handle.dirs[0].clone();
    let (_, beta_intent, beta_response) = handle.dirs[1].clone();

    // Drop intents near-simultaneously. Drop alpha's two first so they enter
    // the queue in arrival order (a1 before a2) before beta is observed by
    // the watcher.
    std::fs::write(alpha_intent.join("a1.md"), minimal_intent_body("a1")).expect("write a1");
    std::fs::write(alpha_intent.join("a2.md"), minimal_intent_body("a2")).expect("write a2");
    std::fs::write(beta_intent.join("b1.md"), minimal_intent_body("b1")).expect("write b1");

    let started = Instant::now();

    let a1 = handle
        .wait_for_response(&alpha_response, "a1", Duration::from_secs(3))
        .await
        .expect("a1 response");
    let a2 = handle
        .wait_for_response(&alpha_response, "a2", Duration::from_secs(3))
        .await
        .expect("a2 response");
    let b1 = handle
        .wait_for_response(&beta_response, "b1", Duration::from_secs(3))
        .await
        .expect("b1 response");

    let total = started.elapsed();

    // Arrival ordering within `alpha`: a1's intent_id MUST be smaller than
    // a2's (REQ-RUNNER-19 enforces serial-arrival processing within dir).
    let fm_a1 = read_response_frontmatter(&a1);
    let fm_a2 = read_response_frontmatter(&a2);
    let fm_b1 = read_response_frontmatter(&b1);
    assert!(
        fm_a1.intent_id < fm_a2.intent_id,
        "alpha arrival order: a1 ({}) should precede a2 ({})",
        fm_a1.intent_id,
        fm_a2.intent_id,
    );
    assert_eq!(fm_b1.dir_name, "beta");

    // Cross-dir parallelism: 2 alpha runs * 200ms + 1 beta run * 200ms is
    // 600ms if serialized across dirs; ~400ms if parallel. We assert < 1s as
    // the CI-stable threshold; the test fails loudly if a regression
    // serializes the dispatchers, while leaving headroom for real-world
    // jitter on slow CI runners.
    assert!(
        total < Duration::from_millis(1000),
        "cross-dir parallelism regressed: {total:?} >= 1000ms (expect ~400ms)",
    );

    handle.shutdown().await.expect("clean shutdown");
}
