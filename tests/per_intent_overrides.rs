//! Per-intent frontmatter override end-to-end test.
//!
//! Maps to commission-runner-service spec success criterion 10:
//! "Per-intent frontmatter overrides for allowed fields take effect for that
//! intent only."
//!
//! `apply_overrides` is unit-tested in `src/backend/registry.rs`. This test
//! covers the runner-level wiring: YAML frontmatter → JSON conversion →
//! `apply_overrides` against the backend's `override_allowed` set →
//! `ResolvedIntent::resolved_config` delivered to `Backend::run`.
//!
//! Strategy: register a single backend whose `run` captures the
//! `resolved_config` it observes. Drop two intents in the same dir; one with
//! an `allowed` override, one without. After both responses appear, sort the
//! captured configs by `intent_id` (intents are serial within a dir, so the
//! observation order matches the arrival order) and assert each one matches
//! its frontmatter's effective state.

#![cfg(feature = "test-fixtures")]

mod integration_common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use commission_runner::backend::{
    registry::BoxedFactory, Backend, BackendEntry, BackendError, MessageRole, Registry,
    ResolvedIntent, RunSummary, Turn, TurnSink,
};

use integration_common::{start_runner, ConfigBuilder, IntentDirSpec};

/// (`intent_id`, `resolved_config`) captured at the moment `Backend::run`
/// was entered. `intent_id` is the runner-assigned monotonic value; sorting by
/// it gives us a stable observation order regardless of how the OS happened to
/// dispatch the test's writes.
type CapturedConfig = (u64, Value);

/// Backend that records the `resolved_config` it sees and emits one assistant
/// turn so the runner finalizes the response. Stateless across calls; the
/// shared `captured` vector is the only place observations live.
struct CapturingBackend {
    captured: Arc<Mutex<Vec<CapturedConfig>>>,
}

#[async_trait]
impl Backend for CapturingBackend {
    async fn run(
        &self,
        intent: &ResolvedIntent,
        _cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<RunSummary, BackendError> {
        // Capture FIRST: if `sink.send` ever blocks indefinitely on a buggy
        // runtime, we still want the assertion fodder.
        self.captured
            .lock()
            .expect("captured mutex not poisoned")
            .push((intent.intent_id, intent.resolved_config.clone()));
        let _ = sink
            .send(
                Turn::Message {
                    role: MessageRole::Assistant,
                    text: format!("ack {}", intent.intent_id),
                },
                Utc::now(),
            )
            .await;
        Ok(RunSummary::new(None, 0))
    }
}

/// Build a registry with a single capturing backend selector.
fn registry_with_capturing(selector: &str, captured: Arc<Mutex<Vec<CapturedConfig>>>) -> Registry {
    // Schema accepts any object so the runner's pre-dispatch schema check
    // always passes. The override field set is the contract under test.
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object"
    });
    let factory: BoxedFactory = Box::new(move |_cfg: &Value| {
        Ok(Box::new(CapturingBackend {
            captured: Arc::clone(&captured),
        }) as Box<dyn Backend + Send + Sync>)
    });
    let entry =
        BackendEntry::new(factory, schema, vec!["model".to_string()]).expect("schema compiles");
    let mut registry = Registry::new();
    registry
        .register(selector, entry)
        .expect("register capturing backend");
    registry
}

#[tokio::test]
async fn override_allowed_field_takes_effect_for_one_intent() {
    let env = ConfigBuilder::default()
        .with_dir(
            IntentDirSpec::new("alpha", "capture")
                .with_backend_config_toml(r#"{ model = "default" }"#),
        )
        .build();

    let captured: Arc<Mutex<Vec<CapturedConfig>>> = Arc::new(Mutex::new(Vec::new()));
    let registry = registry_with_capturing("capture", Arc::clone(&captured));

    let handle = start_runner(env, registry).await;
    let (alpha_intent_dir, alpha_response_dir) = {
        let (n, i, r) = &handle.dirs[0];
        assert_eq!(n, "alpha");
        (i.clone(), r.clone())
    };

    // a.md overrides `model`; b.md leaves it alone (empty frontmatter).
    // The order of writes determines arrival order within the dir, so a.md's
    // intent_id < b.md's intent_id (REQ-RUNNER-19 serial-arrival).
    std::fs::write(
        alpha_intent_dir.join("a.md"),
        "---\nmodel: override-a\n---\nbody-a\n",
    )
    .expect("write a.md");
    std::fs::write(alpha_intent_dir.join("b.md"), "---\n---\nbody-b\n").expect("write b.md");

    // Wait for both responses. 5s is generous; the capturing backend has no
    // scripted delay.
    handle
        .wait_for_response(&alpha_response_dir, "a", Duration::from_secs(5))
        .await
        .expect("a.md response appears");
    handle
        .wait_for_response(&alpha_response_dir, "b", Duration::from_secs(5))
        .await
        .expect("b.md response appears");

    // Snapshot captures. Sort by intent_id so the assertion is independent of
    // the exact mutex contention order — within a dir, the smaller intent_id
    // is the earlier-arriving intent (a.md), the larger is b.md.
    let mut snapshot = captured
        .lock()
        .expect("captured mutex not poisoned")
        .clone();
    assert_eq!(snapshot.len(), 2, "both intents reach Backend::run");
    snapshot.sort_by_key(|(id, _)| *id);
    let (_, a_cfg) = &snapshot[0];
    let (_, b_cfg) = &snapshot[1];

    // a.md's frontmatter override lands on the resolved config for THAT
    // intent only.
    assert_eq!(
        a_cfg.get("model").and_then(Value::as_str),
        Some("override-a"),
        "a.md should observe overridden model: {a_cfg}",
    );

    // b.md, with no override, sees the dir's base config — proof that the
    // override was per-intent, not sticky.
    assert_eq!(
        b_cfg.get("model").and_then(Value::as_str),
        Some("default"),
        "b.md should observe default model: {b_cfg}",
    );

    handle.shutdown().await.expect("clean shutdown");
}
