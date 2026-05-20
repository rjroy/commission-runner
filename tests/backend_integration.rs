//! End-to-end integration: registry + schema + FakeBackend together. Run with
//! `cargo test --features test-fixtures` (or `--all-features`).

#![cfg(feature = "test-fixtures")]

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use commission_runner::backend::{
    apply_overrides, registry::BoxedFactory, Backend, BackendEntry, BackendErrorCode, FakeBackend,
    FakeBackendScript, FakeOutcome, MessageRole, Registry, RegistryError, ResolvedIntent,
    StampedTurn, TokenUsage, Turn, TurnSink,
};

// ---------- Helpers ----------

fn label_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "label": { "type": "string" }
        },
        "required": ["label"]
    })
}

fn make_intent(resolved_config: Value, frontmatter: Value) -> ResolvedIntent {
    ResolvedIntent {
        intent_id: 1,
        dir_name: "integration".into(),
        body: "test body".into(),
        frontmatter,
        resolved_config,
        workspace_dir: std::env::temp_dir().join("integration-test"),
        cancellation_deadline: Duration::from_secs(5),
    }
}

/// Thin wrapper that holds an `Arc<FakeBackend>` and forwards `Backend::run`
/// to it. Lets the registry hand out a `Box<dyn Backend>` while the test
/// keeps its own handle for inspection.
struct SharedFake {
    inner: Arc<FakeBackend>,
}

#[async_trait::async_trait]
impl Backend for SharedFake {
    async fn run(
        &self,
        intent: &ResolvedIntent,
        cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<commission_runner::backend::RunSummary, commission_runner::backend::BackendError>
    {
        self.inner.run(intent, cancel, sink).await
    }
}

/// Factory closure that hands out a fresh `SharedFake` over the supplied
/// `Arc<FakeBackend>` on every call. Each invocation returns a
/// `Box<dyn Backend>` that internally references the same backend, so tests
/// can inspect `pending()` from the outside.
fn shared_fake_factory(backend: Arc<FakeBackend>) -> BoxedFactory {
    Box::new(move |_cfg: &Value| {
        Ok(Box::new(SharedFake {
            inner: Arc::clone(&backend),
        }) as Box<dyn Backend + Send + Sync>)
    })
}

/// Build a registry containing one selector "fake" backed by `backend`.
fn registry_with_fake(
    selector: &str,
    backend: Arc<FakeBackend>,
    override_allowed: Vec<String>,
) -> Registry {
    let entry = BackendEntry::new(
        shared_fake_factory(backend),
        label_schema(),
        override_allowed,
    )
    .expect("label schema compiles");
    let mut r = Registry::new();
    r.register(selector, entry).expect("register fake selector");
    r
}

async fn drain(mut rx: tokio::sync::mpsc::Receiver<StampedTurn>) -> Vec<StampedTurn> {
    let mut out = Vec::new();
    while let Some(t) = rx.recv().await {
        out.push(t);
    }
    out
}

fn assistant_msg(text: &str) -> Turn {
    Turn::Message {
        role: MessageRole::Assistant,
        text: text.into(),
    }
}

// ---------- Tests ----------

// 1. Full happy path: register → build → run → drain turns.
#[tokio::test]
async fn end_to_end_happy_path_registers_builds_runs_and_drains() {
    let fake = Arc::new(FakeBackend::new(vec![FakeBackendScript {
        turns: vec![assistant_msg("hello"), assistant_msg("world")],
        outcome: FakeOutcome::Success {
            token_usage: Some(TokenUsage {
                input: 10,
                output: 20,
                total: 30,
            }),
        },
    }]));
    let registry = registry_with_fake("fake", Arc::clone(&fake), vec!["label".into()]);

    // Apply overrides: base + frontmatter.
    let base = json!({"label": "base"});
    let frontmatter = json!({"label": "intent-specific"});
    let allowed = registry
        .lookup("fake")
        .expect("entry registered")
        .override_allowed()
        .to_vec();
    let outcome = apply_overrides(&base, &frontmatter, &allowed).expect("override applies");
    assert_eq!(outcome.resolved["label"], json!("intent-specific"));
    assert!(outcome.ignored.is_empty());

    // Build the backend through the registry; schema validates.
    let backend = registry
        .build("fake", &outcome.resolved)
        .expect("schema-valid build");

    let (sink, rx) = TurnSink::new(8);
    let cancel = CancellationToken::new();
    let intent = make_intent(outcome.resolved.clone(), frontmatter);

    // Run + drain concurrently so backpressure can't deadlock the run.
    let drain_handle = tokio::spawn(drain(rx));
    let summary = backend
        .run(&intent, cancel, sink)
        .await
        .expect("happy-path run");
    let stamped = drain_handle.await.expect("drain task joins");

    assert_eq!(stamped.len(), 2, "exactly two turns delivered");
    assert_eq!(stamped[0].seq, 1);
    assert_eq!(stamped[1].seq, 2);
    match &stamped[0].turn {
        Turn::Message { role, text } => {
            assert_eq!(*role, MessageRole::Assistant);
            assert_eq!(text, "hello");
        }
        _ => panic!("expected Message"),
    }
    match &stamped[1].turn {
        Turn::Message { text, .. } => assert_eq!(text, "world"),
        _ => panic!("expected Message"),
    }

    let usage = summary.token_usage.expect("usage reported");
    assert_eq!(usage.total, 30);
    assert_eq!(usage.input, 10);
    assert_eq!(usage.output, 20);
    // duration_ms is wall-clock; in a fast test it can round to zero. Per
    // RunSummary semantics we just want it to be the run's measured time.
    // We assert it's bounded (sanity check).
    assert!(summary.duration_ms < 60_000);
}

// 2. Schema rejection short-circuits before the factory runs.
#[tokio::test]
async fn schema_rejection_short_circuits_before_factory() {
    let fake = Arc::new(FakeBackend::new(vec![FakeBackendScript {
        turns: vec![assistant_msg("never delivered")],
        outcome: FakeOutcome::Success { token_usage: None },
    }]));
    let registry = registry_with_fake("fake", Arc::clone(&fake), vec!["label".into()]);

    // Wrong type: schema requires label to be a string.
    let bad_config = json!({"label": 42});
    let Err(err) = registry.build("fake", &bad_config) else {
        panic!("schema must reject wrong-typed config");
    };
    match err {
        RegistryError::ConfigInvalid { selector, source } => {
            assert_eq!(selector, "fake");
            assert!(
                !source.errors.is_empty(),
                "schema validation should produce at least one error"
            );
        }
        other => panic!("expected ConfigInvalid, got {other:?}"),
    }

    // Factory never invoked → script untouched.
    assert_eq!(fake.pending(), 1, "factory must not consume the script");
}

// 3. Override flow: disallowed override is dropped + reported.
#[tokio::test]
async fn override_flow_drops_disallowed_keys_and_reports_them() {
    let fake = Arc::new(FakeBackend::new(vec![FakeBackendScript {
        turns: vec![],
        outcome: FakeOutcome::Success { token_usage: None },
    }]));
    let registry = registry_with_fake("fake", Arc::clone(&fake), vec!["label".into()]);

    let base = json!({"label": "base"});
    let frontmatter = json!({"label": "ok", "secret": "blocked"});
    let allowed = registry
        .lookup("fake")
        .expect("entry registered")
        .override_allowed()
        .to_vec();

    let outcome = apply_overrides(&base, &frontmatter, &allowed).expect("override applies");

    assert_eq!(outcome.ignored, vec!["secret".to_string()]);
    assert_eq!(outcome.resolved, json!({"label": "ok"}));
    assert!(
        outcome.resolved.get("secret").is_none(),
        "disallowed key must not leak through"
    );
}

// 4. Cancellation observed end-to-end.
#[tokio::test]
async fn cancellation_observed_end_to_end() {
    let fake = Arc::new(FakeBackend::new(vec![FakeBackendScript {
        turns: vec![],
        outcome: FakeOutcome::Cancellable,
    }]));
    let registry = registry_with_fake("fake", Arc::clone(&fake), vec!["label".into()]);

    let backend = registry
        .build("fake", &json!({"label": "ok"}))
        .expect("schema-valid build");

    let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
    let cancel = CancellationToken::new();
    let cancel_for_trip = cancel.clone();

    let intent = make_intent(json!({"label": "ok"}), json!({}));
    let join = tokio::spawn(async move { backend.run(&intent, cancel, sink).await });

    // Let the run park on cancelled().await before tripping.
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel_for_trip.cancel();

    let result = timeout(Duration::from_secs(1), join)
        .await
        .expect("cancellation observed in time")
        .expect("task joins")
        .expect_err("cancelled outcome");

    assert_eq!(result.code, BackendErrorCode::Cancelled);
    assert!(
        result.duration_ms > 0,
        "duration should reflect the wait before cancellation"
    );
}

// 5. Kebab-case enforcement at the integration layer.
#[tokio::test]
async fn register_rejects_non_kebab_case_selector() {
    let fake = Arc::new(FakeBackend::new(vec![]));
    let entry = BackendEntry::new(shared_fake_factory(fake), label_schema(), vec![])
        .expect("label schema compiles");

    let mut r = Registry::new();
    let err = r
        .register("Bad_Selector", entry)
        .expect_err("invalid selector must be rejected");
    match err {
        RegistryError::InvalidSelector { selector } => {
            assert_eq!(selector, "Bad_Selector");
        }
        other => panic!("expected InvalidSelector, got {other:?}"),
    }
}
