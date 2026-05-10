//! Test-only backends layered over `FakeBackend`.
//!
//! `FakeBackend` itself does not insert artificial latency between turns; the
//! parallelism test needs ~200ms per turn to make a serial-vs-parallel timing
//! gap visible. The crash-recovery test needs a "stream N turns then hang"
//! mode that `FakeBackend::Cancellable` is close to but doesn't quite cover
//! (we want the run to be UN-cancellable from the test's point of view —
//! the test simulates a crash by aborting the runtime, not by tripping a
//! cancel token).
//!
//! Both modes live behind the same `Backend` impl so the test registry can
//! pass either through the same factory plumbing.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use commission_runner::backend::{
    registry::BoxedFactory, Backend, BackendEntry, BackendError, MessageRole, Registry,
    ResolvedIntent, RunSummary, Turn, TurnSink,
};

/// Boxed factory error type alias to keep signatures readable.
pub type BackendBuild = Result<Box<dyn Backend + Send + Sync>, BackendError>;

/// Behaviour selector for [`ScriptedBackend`]. Variants chosen to cover the
/// Phase 9 scenarios without re-implementing FakeBackend's full surface.
pub enum Behaviour {
    /// Emit one assistant `Message` with `text`, return `Ok` immediately.
    OneTurnSuccess { text: String },
    /// Emit one assistant message, sleep `delay`, then return `Ok`. Used by
    /// the multi-dir parallelism test to make wall-clock differences visible.
    DelayedSuccess { text: String, delay: Duration },
    /// Emit `n_turns` assistant messages then await forever. The runner's
    /// soft cancellation deadline DOES fire and trip `cancel`; we ignore it
    /// and keep awaiting so the only way out is for the runtime/task to be
    /// dropped (the crash simulation).
    StreamThenHang { n_turns: usize },
}

/// Backend that picks its behaviour from a shared cell. The cell is `Mutex`
/// rather than `OnceCell` because the same backend instance can be re-spawned
/// across hot-reloads in some scenarios; the test fixture is free to reset
/// the behaviour between sub-runs by swapping the inner value.
pub struct ScriptedBackend {
    behaviour: tokio::sync::Mutex<Behaviour>,
}

impl ScriptedBackend {
    /// Construct with a single behaviour. The behaviour is consumed on each
    /// `run` call; queue more by stacking [`SharedBackend`] entries.
    #[must_use]
    pub fn new(behaviour: Behaviour) -> Self {
        Self {
            behaviour: tokio::sync::Mutex::new(behaviour),
        }
    }
}

#[async_trait]
impl Backend for ScriptedBackend {
    async fn run(
        &self,
        _intent: &ResolvedIntent,
        cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<RunSummary, BackendError> {
        let mut guard = self.behaviour.lock().await;
        // We need owned ownership to move `text` out of the variant; replace
        // with a "default-ish" placeholder that subsequent runs would consume
        // if the test re-pointed the cell. None of the Phase-9 scenarios
        // re-use a single behaviour cell across runs.
        let behaviour = std::mem::replace(
            &mut *guard,
            Behaviour::OneTurnSuccess {
                text: "(consumed)".to_string(),
            },
        );
        drop(guard);

        match behaviour {
            Behaviour::OneTurnSuccess { text } => {
                let _ = sink
                    .send(
                        Turn::Message {
                            role: MessageRole::Assistant,
                            text,
                        },
                        Utc::now(),
                    )
                    .await;
                Ok(RunSummary::new(None, 0))
            }
            Behaviour::DelayedSuccess { text, delay } => {
                let _ = sink
                    .send(
                        Turn::Message {
                            role: MessageRole::Assistant,
                            text,
                        },
                        Utc::now(),
                    )
                    .await;
                tokio::time::sleep(delay).await;
                Ok(RunSummary::new(None, 0))
            }
            Behaviour::StreamThenHang { n_turns } => {
                for i in 0..n_turns {
                    let _ = sink
                        .send(
                            Turn::Message {
                                role: MessageRole::Assistant,
                                text: format!("turn-{i}"),
                            },
                            Utc::now(),
                        )
                        .await;
                }
                // Hang. We DO NOT honor the cancel token: the test simulates a
                // hard process death by aborting the JoinHandle from outside,
                // which drops the runtime and tears this future down.
                let _ = cancel; // explicitly ignored
                std::future::pending::<()>().await;
                unreachable!("std::future::pending never resolves");
            }
        }
    }
}

/// Owns one or more `ScriptedBackend` instances behind an `Arc`.
///
/// The factory closure registered with the [`Registry`] hands out a thin
/// adapter (`SharedBackend`) per call so the registry sees a fresh
/// `Box<dyn Backend>` while every dispatch keeps reaching the same scripted
/// instance.
pub struct SharedBackend {
    inner: Arc<ScriptedBackend>,
}

impl SharedBackend {
    fn new(inner: Arc<ScriptedBackend>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl Backend for SharedBackend {
    async fn run(
        &self,
        intent: &ResolvedIntent,
        cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<RunSummary, BackendError> {
        self.inner.run(intent, cancel, sink).await
    }
}

/// Build a permissive JSON Schema that accepts any object. Tests aren't
/// exercising the schema validator here; the orchestration is.
fn permissive_schema() -> Value {
    json!({ "$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object" })
}

/// Register `selector` in `registry` with a factory that hands out
/// `SharedBackend` instances pointing at `backend`.
///
/// # Panics
///
/// Panics on duplicate registration or invalid selector — both are
/// programmer errors in the test fixture.
pub fn register_scripted(registry: &mut Registry, selector: &str, backend: Arc<ScriptedBackend>) {
    let factory: BoxedFactory = Box::new(move |_cfg: &Value| -> BackendBuild {
        Ok(Box::new(SharedBackend::new(Arc::clone(&backend))) as Box<dyn Backend + Send + Sync>)
    });
    let entry = BackendEntry::new(factory, permissive_schema(), Vec::new())
        .expect("permissive schema compiles");
    registry
        .register(selector, entry)
        .expect("register scripted backend");
}

/// Convenience: build a registry seeded with `(selector, backend)` pairs.
#[must_use]
pub fn scripted_registry_with(entries: Vec<(&str, Arc<ScriptedBackend>)>) -> Registry {
    let mut r = Registry::new();
    for (sel, b) in entries {
        register_scripted(&mut r, sel, b);
    }
    r
}

// ---------- Reusable inline backends for scenario tests ----------
//
// `ScriptedBackend` consumes its `Behaviour` cell once per run; tests that
// need the same behaviour applied to N intents back-to-back used to inline a
// purpose-built `Backend` impl. Two of those — a one-turn echo and a delayed
// looping success — were duplicated across `hot_reload.rs` and `multi_dir.rs`.
// Both are reified here so each scenario only declares the test intent.

/// Backend that emits a single assistant message (`text`) for every run, with
/// no delay. The text is cloned per call so a single instance can serve
/// arbitrarily many intents.
pub struct EchoBackend {
    text: String,
}

impl EchoBackend {
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }
}

#[async_trait]
impl Backend for EchoBackend {
    async fn run(
        &self,
        _intent: &ResolvedIntent,
        _cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<RunSummary, BackendError> {
        let _ = sink
            .send(
                Turn::Message {
                    role: MessageRole::Assistant,
                    text: self.text.clone(),
                },
                Utc::now(),
            )
            .await;
        Ok(RunSummary::new(None, 0))
    }
}

/// Backend that emits one assistant message and then sleeps `delay` before
/// returning success. Reusable across N runs; the only state is `delay` and
/// `text`.
pub struct LoopingDelayedBackend {
    text: String,
    delay: Duration,
}

impl LoopingDelayedBackend {
    #[must_use]
    pub fn new(text: impl Into<String>, delay: Duration) -> Self {
        Self {
            text: text.into(),
            delay,
        }
    }
}

#[async_trait]
impl Backend for LoopingDelayedBackend {
    async fn run(
        &self,
        _intent: &ResolvedIntent,
        _cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<RunSummary, BackendError> {
        let _ = sink
            .send(
                Turn::Message {
                    role: MessageRole::Assistant,
                    text: self.text.clone(),
                },
                Utc::now(),
            )
            .await;
        tokio::time::sleep(self.delay).await;
        Ok(RunSummary::new(None, 0))
    }
}

/// Boxed-factory closure that mints a fresh `B` per call. Use with
/// [`register_factory`] to skip the `Arc<ScriptedBackend>` plumbing for
/// stateless backends.
pub fn shared_factory<B>(make: impl Fn() -> B + Send + Sync + 'static) -> BoxedFactory
where
    B: Backend + Send + Sync + 'static,
{
    Box::new(move |_cfg: &Value| -> BackendBuild {
        Ok(Box::new(make()) as Box<dyn Backend + Send + Sync>)
    })
}

/// Register `selector` against `factory` with the permissive schema and no
/// override-allowed fields. The mate to [`register_scripted`] for tests that
/// hand in their own factory directly.
///
/// # Panics
///
/// Panics on duplicate registration or invalid schema.
pub fn register_factory(registry: &mut Registry, selector: &str, factory: BoxedFactory) {
    let entry = BackendEntry::new(factory, permissive_schema(), Vec::new())
        .expect("permissive schema compiles");
    registry
        .register(selector, entry)
        .expect("register factory");
}
