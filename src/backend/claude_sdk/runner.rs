//! Run lifecycle for the `claude-sdk` backend (REQ-CLAUDE-10..14, REQ-CLAUDE-17).
//!
//! The SDK's [`claude_agent_sdk_rs::ClaudeClient`] is wrapped behind an internal
//! [`ClaudeRunner`] trait so the lifecycle can be tested deterministically with
//! a scriptable fake. The SDK's own `with_transport` seam is feature-gated
//! (`testing`), and we don't want to take that gate into production builds.
//!
//! # Hard-abort cleanup caveat (REQ-CLAUDE-14a)
//!
//! After hard-abort, an orphaned `claude` subprocess may remain. Operators
//! observing such processes should reap them via OS tools.

use std::path::Path;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use claude_agent_sdk_rs::{
    ClaudeAgentOptions, ClaudeClient, Message, PermissionMode as SdkPermissionMode,
    Result as SdkResult, SystemPrompt,
};
use futures::stream::BoxStream;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::backend::{
    Backend, BackendError, BackendErrorCode, MessageRole, ResolvedIntent, RunSummary, TokenUsage,
    Turn, TurnSink,
};

use super::config::{ClaudeBackendConfig, PermissionMode as OurPermissionMode};
use super::error::{classify, redact_secrets};
use super::mapper::map_message;
use super::ClaudeBackend;

/// Internal abstraction over [`ClaudeClient`].
///
/// The lifecycle takes a `&mut dyn ClaudeRunner` so tests can substitute a
/// scripted fake without compiling the SDK's `testing` feature into the
/// production binary.
#[async_trait]
trait ClaudeRunner: Send + Sync {
    async fn connect(&mut self) -> SdkResult<()>;
    async fn query(&mut self, prompt: String) -> SdkResult<()>;
    fn receive_response(&self) -> BoxStream<'_, SdkResult<Message>>;
    async fn interrupt(&self) -> SdkResult<()>;
    async fn disconnect(&mut self) -> SdkResult<()>;
}

/// Production implementation backed by [`ClaudeClient`].
struct RealClaudeRunner {
    client: ClaudeClient,
}

impl RealClaudeRunner {
    fn new(opts: ClaudeAgentOptions) -> Self {
        Self {
            client: ClaudeClient::new(opts),
        }
    }
}

#[async_trait]
impl ClaudeRunner for RealClaudeRunner {
    async fn connect(&mut self) -> SdkResult<()> {
        self.client.connect().await
    }

    async fn query(&mut self, prompt: String) -> SdkResult<()> {
        self.client.query(prompt).await
    }

    fn receive_response(&self) -> BoxStream<'_, SdkResult<Message>> {
        self.client.receive_response()
    }

    async fn interrupt(&self) -> SdkResult<()> {
        self.client.interrupt().await
    }

    async fn disconnect(&mut self) -> SdkResult<()> {
        self.client.disconnect().await
    }
}

/// Outcome of [`drive_stream`] before the lifecycle stamps the final
/// [`RunSummary`] / [`BackendError`].
enum Outcome {
    Success { token_usage: Option<TokenUsage> },
    Cancelled,
    Failed(BackendError),
}

/// Compute elapsed milliseconds with the same clamp the rest of the crate uses.
///
/// Lives here (and not in `error.rs`) because the run lifecycle is the primary
/// caller and the clamp belongs near where wall-clock is read. `error.rs::classify`
/// imports this through `super::runner::elapsed_ms` rather than carrying its
/// own copy.
pub(super) fn elapsed_ms(start: Instant) -> u64 {
    let elapsed = start.elapsed().as_millis();
    u64::try_from(elapsed.min(u128::from(u64::MAX))).unwrap_or(u64::MAX)
}

/// Translate our `snake_case` [`OurPermissionMode`] to the SDK's `camelCase`
/// [`SdkPermissionMode`]. Variant NAMES match; only the wire serde format
/// differs. Round-tripping through serde would force us to share a serde
/// definition between the two crates, which we deliberately don't.
const fn permission_mode_to_sdk(mode: OurPermissionMode) -> SdkPermissionMode {
    match mode {
        OurPermissionMode::Default => SdkPermissionMode::Default,
        OurPermissionMode::AcceptEdits => SdkPermissionMode::AcceptEdits,
        OurPermissionMode::Plan => SdkPermissionMode::Plan,
        OurPermissionMode::BypassPermissions => SdkPermissionMode::BypassPermissions,
    }
}

/// Build the SDK options from our resolved typed config.
///
/// `factory_cli_path` is the binary the factory probed at construction time;
/// the resolved config may carry an explicit `claude_cli_path` override (the
/// override-allowed list does NOT include this field — it's a static, but the
/// resolved config still carries it from the operator's `backend_config` block).
///
/// `mcp_servers`: the SDK's `McpServers` enum is not `Deserialize` (one variant
/// holds an `Arc<dyn _>`), so we can't pass operator JSON through. Run-time
/// rejection of `mcp_servers.is_some()` happens earlier (in `Backend::run`);
/// by the time this function executes, we either have `None` or have already
/// returned an error. The SDK option therefore stays at default.
fn build_claude_agent_options(
    resolved: &ClaudeBackendConfig,
    factory_cli_path: &Path,
) -> ClaudeAgentOptions {
    // The SDK's `typed_builder`-generated builder produces a different concrete
    // type after every chained setter, which means we can't rebind a `mut
    // builder` variable across optional fields. The struct's fields are public,
    // so we initialize via struct-update with explicit fields and let
    // `Default::default()` cover the rest.
    let cli_path = resolved
        .claude_cli_path
        .clone()
        .unwrap_or_else(|| factory_cli_path.to_path_buf());

    ClaudeAgentOptions {
        cwd: Some(resolved.workspace_dir.clone()),
        cli_path: Some(cli_path),
        system_prompt: resolved.system_prompt.clone().map(SystemPrompt::from),
        model: resolved.model.clone(),
        max_turns: resolved.max_turns,
        permission_mode: Some(permission_mode_to_sdk(resolved.permission_mode)),
        allowed_tools: resolved.allowed_tools.clone().unwrap_or_default(),
        ..Default::default()
    }
}

/// Compute the cancellation grace window honoring the global ceiling.
///
/// `cancellation_grace_secs` from the resolved config wins when set, but is
/// capped by the global deadline. When unset, default to the global minus a
/// 1-second reserve so the runner's hard-abort window has room to fire after
/// our `interrupt()` returns. Floor at 1s so degenerate global deadlines never
/// produce a zero or negative grace.
fn compute_grace(resolved: &ClaudeBackendConfig, global_deadline: Duration) -> Duration {
    let one_second = Duration::from_secs(1);
    resolved.cancellation_grace_secs.map_or_else(
        || global_deadline.saturating_sub(one_second).max(one_second),
        |secs| {
            Duration::from_secs(u64::from(secs))
                .min(global_deadline)
                .max(one_second)
        },
    )
}

/// Drive the SDK's response stream, mapping messages and forwarding turns to
/// the sink (REQ-CLAUDE-12). Watches the cancellation token between
/// iterations: an in-flight `sink.send` is allowed to complete (it carries the
/// most recent turn's backpressure), but no new SDK message is pulled after
/// cancellation is observed (REQ-CLAUDE-14 step 1).
async fn drive_stream<R: ClaudeRunner + ?Sized>(
    runner: &R,
    sink: &TurnSink,
    cancel: &CancellationToken,
    grace: Duration,
    start: Instant,
) -> Outcome {
    let mut stream = runner.receive_response();

    loop {
        // Race the next message against cancellation so a parked `next()`
        // (e.g. the SDK is waiting on the agent) does not block cancel
        // observation. `biased` prefers cancellation when both are ready,
        // matching REQ-CLAUDE-14 step 1: no new message pulled after the
        // cancel token trips.
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drop(stream);
                return cancel_path(runner, grace).await;
            }
            n = stream.next() => n,
        };

        let msg = match next {
            None => return Outcome::Success { token_usage: None },
            Some(Err(e)) => {
                drop(stream);
                let err = classify(&e, start);
                log_classified_error(&err);
                return Outcome::Failed(err);
            }
            Some(Ok(m)) => m,
        };

        if let Message::Result(r) = &msg {
            let token_usage = extract_token_usage(r.usage.as_ref());
            return Outcome::Success { token_usage };
        }

        for turn in map_message(&msg) {
            let kind = turn_kind(&turn);
            if let Err(_closed) = sink.send(turn, Utc::now()).await {
                drop(stream);
                let err = BackendError::new(
                    BackendErrorCode::Protocol,
                    redact_secrets("sink closed"),
                    elapsed_ms(start),
                    false,
                );
                log_classified_error(&err);
                return Outcome::Failed(err);
            }
            debug!(target: "backend.claude_sdk", kind, "turn");
        }
    }
}

/// Cancellation tail (REQ-CLAUDE-14 step 2 only; steps 3-4 are handled by the
/// caller's shared cleanup tail). `interrupt()` is `&self` on the trait, so
/// the runner reference here is shared, not mutable.
async fn cancel_path<R: ClaudeRunner + ?Sized>(runner: &R, grace: Duration) -> Outcome {
    // REQ-CLAUDE-14 step 2: interrupt() is best-effort. We give the SDK up to
    // `grace` to settle; whether the interrupt itself succeeds or returns an
    // error is informational only — the cancellation outcome is fixed.
    let _ = tokio::time::timeout(grace, runner.interrupt()).await;
    Outcome::Cancelled
}

/// Token-usage extractor (REQ-CLAUDE-13). The SDK's `usage` is opaque JSON;
/// REQ-BACKEND-8's all-or-nothing rule requires both `input_tokens` and
/// `output_tokens` to be present — partial reporting collapses to `None`.
fn extract_token_usage(usage: Option<&serde_json::Value>) -> Option<TokenUsage> {
    let usage = usage?;
    let input = usage
        .get("input_tokens")
        .and_then(serde_json::Value::as_u64)?;
    let output = usage
        .get("output_tokens")
        .and_then(serde_json::Value::as_u64)?;
    Some(TokenUsage {
        input,
        output,
        total: input.saturating_add(output),
    })
}

/// Emit the canonical `error!` line for a classified [`BackendError`].
///
/// Every lifecycle classification site (connect failure, query failure,
/// mid-stream error, sink-closed) shares this exact log shape; centralizing it
/// keeps the field names consistent for log scrapers.
fn log_classified_error(err: &BackendError) {
    error!(
        target: "backend.claude_sdk",
        code = ?err.code,
        message = %err.message,
        "classified error"
    );
}

/// Stable wire-string for the turn kind (debug logs only).
const fn turn_kind(turn: &Turn) -> &'static str {
    match turn {
        Turn::Message {
            role: MessageRole::Assistant,
            ..
        } => "message.assistant",
        Turn::Message {
            role: MessageRole::User,
            ..
        } => "message.user",
        Turn::Message {
            role: MessageRole::System,
            ..
        } => "message.system",
        Turn::ToolCall { .. } => "tool_call",
        Turn::ToolResult { .. } => "tool_result",
    }
}

/// Lifecycle body shared by [`Backend::run`] and the test harness.
async fn run_lifecycle<R: ClaudeRunner + ?Sized>(
    runner: &mut R,
    body: String,
    cancel: CancellationToken,
    sink: TurnSink,
    grace: Duration,
    start: Instant,
) -> Result<RunSummary, BackendError> {
    if let Err(e) = runner.connect().await {
        let err = classify(&e, start);
        log_classified_error(&err);
        drop(sink);
        return Err(err);
    }

    if let Err(e) = runner.query(body).await {
        let err = classify(&e, start);
        log_classified_error(&err);
        drop(sink);
        if let Err(disconnect_err) = runner.disconnect().await {
            warn!(
                target: "backend.claude_sdk",
                error = %disconnect_err,
                "disconnect after query failure: best-effort cleanup also failed"
            );
        }
        return Err(err);
    }

    let outcome = drive_stream(runner, &sink, &cancel, grace, start).await;

    // REQ-BACKEND-4a: close the sink before disconnecting so the runner
    // observes channel close as the definitive end-of-turns signal.
    drop(sink);
    // Spec REQ-CLAUDE-14 step 3 blesses best-effort disconnect on the
    // cancellation path. The success/failure paths share the same disconnect
    // call site here, but we still want a forensic trail when the cleanup
    // itself misbehaves.
    if let Err(disconnect_err) = runner.disconnect().await {
        warn!(
            target: "backend.claude_sdk",
            error = %disconnect_err,
            "disconnect after run: best-effort cleanup failed"
        );
    }

    let duration_ms = elapsed_ms(start);
    match outcome {
        Outcome::Success { token_usage } => Ok(RunSummary::new(token_usage, duration_ms)),
        Outcome::Cancelled => Err(BackendError::new(
            BackendErrorCode::Cancelled,
            "cancelled",
            duration_ms,
            false,
        )),
        Outcome::Failed(err) => Err(err),
    }
}

#[async_trait]
impl Backend for ClaudeBackend {
    async fn run(
        &self,
        intent: &ResolvedIntent,
        cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<RunSummary, BackendError> {
        let start = Instant::now();
        info!(
            target: "backend.claude_sdk",
            intent_id = intent.intent_id,
            dir_name = %intent.dir_name,
            cli_version = %self.cli_version,
            "run start"
        );

        let resolved: ClaudeBackendConfig = serde_json::from_value(intent.resolved_config.clone())
            .map_err(|e| {
                BackendError::new(
                    BackendErrorCode::Internal,
                    format!("resolved_config deserialize: {e}"),
                    elapsed_ms(start),
                    false,
                )
            })?;

        // `mcp_servers` is currently not pluggable through this backend: the
        // SDK's `McpServers` enum holds an `Arc<dyn SdkMcpServer>` in one
        // variant, which prevents `Deserialize` and therefore prevents us from
        // round-tripping operator JSON. Rather than silently ignore a setting
        // operators expect to take effect, we reject the run.
        if resolved.mcp_servers.is_some() {
            return Err(BackendError::new(
                BackendErrorCode::Internal,
                "mcp_servers is configured but not currently supported by the claude-sdk backend; remove this field or upgrade the SDK to one that exposes Deserialize on McpServers",
                elapsed_ms(start),
                false,
            ));
        }

        let opts = build_claude_agent_options(&resolved, &self.cli_path);
        let grace = compute_grace(&resolved, intent.cancellation_deadline);
        let mut runner = RealClaudeRunner::new(opts);

        let result =
            run_lifecycle(&mut runner, intent.body.clone(), cancel, sink, grace, start).await;

        let duration_ms = match &result {
            Ok(s) => s.duration_ms,
            Err(e) => e.duration_ms,
        };
        let status = match &result {
            Ok(_) => "succeeded",
            Err(e) if matches!(e.code, BackendErrorCode::Cancelled) => "cancelled",
            Err(_) => "failed",
        };
        let error_code = result.as_ref().err().map(|e| e.code);
        info!(
            target: "backend.claude_sdk",
            intent_id = intent.intent_id,
            dir_name = %intent.dir_name,
            duration_ms,
            status,
            error_code = ?error_code,
            "run end"
        );

        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use claude_agent_sdk_rs::types::messages::{
        AssistantMessage, AssistantMessageInner, ResultMessage, TextBlock,
    };
    use claude_agent_sdk_rs::{ClaudeError, ContentBlock};
    use serde_json::{json, Value};
    use tempfile::tempdir;
    use tokio::sync::Notify;

    use crate::backend::{StampedTurn, TokenUsage};

    /// Scriptable [`ClaudeRunner`] for unit tests.
    struct FakeClaudeRunner {
        connect_count: Arc<Mutex<u32>>,
        query_count: Arc<Mutex<u32>>,
        interrupt_count: Arc<Mutex<u32>>,
        disconnect_count: Arc<Mutex<u32>>,
        last_query_prompt: Arc<Mutex<Option<String>>>,
        scripted: Arc<Mutex<Vec<SdkResult<Message>>>>,
        // Optional pre-cancellation pause: the stream pulls items, then awaits
        // this notify before yielding more. Tests trigger the cancellation
        // token, then call `notify_one` to release the pause.
        pause_after: Option<usize>,
        pause_gate: Arc<Notify>,
    }

    impl FakeClaudeRunner {
        fn new(scripted: Vec<SdkResult<Message>>) -> Self {
            Self {
                connect_count: Arc::new(Mutex::new(0)),
                query_count: Arc::new(Mutex::new(0)),
                interrupt_count: Arc::new(Mutex::new(0)),
                disconnect_count: Arc::new(Mutex::new(0)),
                last_query_prompt: Arc::new(Mutex::new(None)),
                scripted: Arc::new(Mutex::new(scripted)),
                pause_after: None,
                pause_gate: Arc::new(Notify::new()),
            }
        }

        fn with_pause_after(mut self, n: usize) -> Self {
            self.pause_after = Some(n);
            self
        }
    }

    #[async_trait]
    impl ClaudeRunner for FakeClaudeRunner {
        async fn connect(&mut self) -> SdkResult<()> {
            *self.connect_count.lock().expect("lock") += 1;
            Ok(())
        }

        async fn query(&mut self, prompt: String) -> SdkResult<()> {
            *self.query_count.lock().expect("lock") += 1;
            *self.last_query_prompt.lock().expect("lock") = Some(prompt);
            Ok(())
        }

        fn receive_response(&self) -> BoxStream<'_, SdkResult<Message>> {
            let scripted = Arc::clone(&self.scripted);
            let pause_after = self.pause_after;
            let pause_gate = Arc::clone(&self.pause_gate);

            let s = async_stream::stream! {
                let mut emitted = 0usize;
                loop {
                    if let Some(pause) = pause_after {
                        if emitted == pause {
                            // Park here forever unless the test releases us.
                            pause_gate.notified().await;
                        }
                    }
                    let next = {
                        let mut lock = scripted.lock().expect("lock");
                        if lock.is_empty() {
                            None
                        } else {
                            Some(lock.remove(0))
                        }
                    };
                    match next {
                        None => break,
                        Some(item) => {
                            emitted += 1;
                            yield item;
                        }
                    }
                }
            };
            Box::pin(s)
        }

        async fn interrupt(&self) -> SdkResult<()> {
            *self.interrupt_count.lock().expect("lock") += 1;
            Ok(())
        }

        async fn disconnect(&mut self) -> SdkResult<()> {
            *self.disconnect_count.lock().expect("lock") += 1;
            Ok(())
        }
    }

    /// Build a `ClaudeBackendConfig` with every field at its default except
    /// `workspace_dir`. Tests that care about a single field (`system_prompt`,
    /// `cancellation_grace_secs`, ...) layer that on top via struct-update
    /// rather than restating the full literal.
    fn cfg_with_workspace(workspace: PathBuf) -> ClaudeBackendConfig {
        ClaudeBackendConfig {
            workspace_dir: workspace,
            system_prompt: None,
            model: None,
            max_turns: None,
            permission_mode: OurPermissionMode::Default,
            allowed_tools: None,
            mcp_servers: None,
            claude_cli_path: None,
            cancellation_grace_secs: None,
        }
    }

    fn assistant_text(text: &str) -> Message {
        Message::Assistant(AssistantMessage {
            message: AssistantMessageInner {
                content: vec![ContentBlock::Text(TextBlock { text: text.into() })],
                model: None,
                id: None,
                stop_reason: None,
                usage: None,
                error: None,
            },
            parent_tool_use_id: None,
            session_id: None,
            uuid: None,
        })
    }

    fn result_with_usage(usage: Option<Value>) -> Message {
        Message::Result(ResultMessage {
            subtype: "complete".into(),
            duration_ms: 0,
            duration_api_ms: 0,
            is_error: false,
            num_turns: 1,
            session_id: "s".into(),
            total_cost_usd: None,
            usage,
            result: None,
            structured_output: None,
        })
    }

    // --- build_claude_agent_options + override application -----------------

    #[test]
    fn options_carry_workspace_as_cwd_only() {
        // REQ-CLAUDE-9: workspace_dir is the only filesystem path passed in.
        let workspace = PathBuf::from("/tmp/some-workspace");
        let cfg = cfg_with_workspace(workspace.clone());
        let factory_cli = PathBuf::from("/usr/bin/claude");
        let opts = build_claude_agent_options(&cfg, &factory_cli);
        assert_eq!(opts.cwd.as_ref(), Some(&workspace));
        assert_eq!(opts.cli_path.as_ref(), Some(&factory_cli));
    }

    #[test]
    fn override_swaps_system_prompt_per_intent() {
        // Build a "base" intent and an "override" intent — same workspace, the
        // resolved_config is what the runner already merged from base + override.
        let workspace = tempdir().expect("tempdir");
        let factory_cli = PathBuf::from("/usr/bin/claude");

        let prompt_check = |prompt: &str| {
            let cfg = ClaudeBackendConfig {
                system_prompt: Some(prompt.into()),
                ..cfg_with_workspace(workspace.path().to_path_buf())
            };
            let opts = build_claude_agent_options(&cfg, &factory_cli);
            match opts.system_prompt.as_ref().expect("system_prompt set") {
                SystemPrompt::Text(s) => assert_eq!(s, prompt),
                SystemPrompt::Preset(_) => panic!("expected text variant"),
            }
        };
        prompt_check("BASE");
        prompt_check("OVERRIDE");
    }

    // --- token usage extraction --------------------------------------------

    #[test]
    fn token_usage_both_present_returns_some() {
        let usage = json!({"input_tokens": 10, "output_tokens": 5});
        let extracted = extract_token_usage(Some(&usage));
        assert_eq!(
            extracted,
            Some(TokenUsage {
                input: 10,
                output: 5,
                total: 15
            })
        );
    }

    #[test]
    fn token_usage_partial_returns_none() {
        let usage = json!({"input_tokens": 10});
        assert!(extract_token_usage(Some(&usage)).is_none());
    }

    #[test]
    fn token_usage_null_returns_none() {
        assert!(extract_token_usage(None).is_none());
    }

    // --- end-to-end lifecycle using the FakeClaudeRunner -------------------

    fn intent(body: &str, resolved_config: Value) -> ResolvedIntent {
        ResolvedIntent {
            intent_id: 1,
            dir_name: "test".into(),
            body: body.into(),
            frontmatter: json!({}),
            resolved_config,
            cancellation_deadline: Duration::from_secs(5),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_returns_token_usage_from_result_message() {
        let scripted = vec![Ok(result_with_usage(Some(json!({
            "input_tokens": 4,
            "output_tokens": 6
        }))))];
        let mut runner = FakeClaudeRunner::new(scripted);
        let (sink, mut rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let cancel = CancellationToken::new();
        let summary = run_lifecycle(
            &mut runner,
            "hi".into(),
            cancel,
            sink,
            Duration::from_secs(2),
            Instant::now(),
        )
        .await
        .expect("success");
        assert_eq!(
            summary.token_usage,
            Some(TokenUsage {
                input: 4,
                output: 6,
                total: 10
            })
        );
        assert!(rx.recv().await.is_none(), "no turns expected");
        assert_eq!(*runner.connect_count.lock().expect("lock"), 1);
        assert_eq!(*runner.query_count.lock().expect("lock"), 1);
        assert_eq!(*runner.disconnect_count.lock().expect("lock"), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_streams_turns_then_succeeds() {
        let scripted = vec![Ok(assistant_text("hello")), Ok(result_with_usage(None))];
        let mut runner = FakeClaudeRunner::new(scripted);
        let (sink, mut rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let cancel = CancellationToken::new();

        let recv_task: tokio::task::JoinHandle<Vec<StampedTurn>> = tokio::spawn(async move {
            let mut out = Vec::new();
            while let Some(t) = rx.recv().await {
                out.push(t);
            }
            out
        });

        let summary = run_lifecycle(
            &mut runner,
            "go".into(),
            cancel,
            sink,
            Duration::from_secs(2),
            Instant::now(),
        )
        .await
        .expect("success");
        assert!(summary.token_usage.is_none());

        let turns = recv_task.await.expect("recv joins");
        assert_eq!(turns.len(), 1);
        match &turns[0].turn {
            Turn::Message { text, .. } => assert_eq!(text, "hello"),
            other => panic!("expected Message, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_mid_stream_transport_error_classifies_and_cleans_up() {
        // One assistant turn, then a Transport error mid-stream. Asserts the
        // end-to-end path: drive_stream observes Err(e), classify() maps to
        // BackendErrorCode::Transport, the partial turn log carries exactly
        // the one turn that landed before the error, and disconnect() ran as
        // best-effort cleanup. (No auth signal in the message, so the auth
        // override does not hijack the classification.)
        let scripted = vec![
            Ok(assistant_text("partial")),
            Err(ClaudeError::Transport("pipe broken".into())),
        ];
        let mut runner = FakeClaudeRunner::new(scripted);
        let disconnect_count = Arc::clone(&runner.disconnect_count);
        let (sink, mut rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);

        let recv_task: tokio::task::JoinHandle<Vec<StampedTurn>> = tokio::spawn(async move {
            let mut out = Vec::new();
            while let Some(t) = rx.recv().await {
                out.push(t);
            }
            out
        });

        let err = run_lifecycle(
            &mut runner,
            "go".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(2),
            Instant::now(),
        )
        .await
        .expect_err("mid-stream transport error must surface");

        assert_eq!(err.code, BackendErrorCode::Transport);

        let turns = recv_task.await.expect("recv joins");
        assert_eq!(
            turns.len(),
            1,
            "exactly the one pre-error turn is observed: {turns:?}"
        );
        match &turns[0].turn {
            Turn::Message { text, .. } => assert_eq!(text, "partial"),
            other => panic!("expected Message, got {other:?}"),
        }

        assert_eq!(
            *disconnect_count.lock().expect("lock"),
            1,
            "best-effort cleanup ran"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_cancellation_invokes_interrupt_and_returns_cancelled() {
        // 3 assistant turns, then the script pauses indefinitely. The test
        // trips the cancellation token after the turns flush; the lifecycle
        // observes cancellation, calls interrupt(), and resolves Cancelled.
        let scripted = vec![
            Ok(assistant_text("a")),
            Ok(assistant_text("b")),
            Ok(assistant_text("c")),
            Ok(result_with_usage(None)), // never reached
        ];
        let mut runner = FakeClaudeRunner::new(scripted).with_pause_after(3);
        let interrupt_count = Arc::clone(&runner.interrupt_count);
        let disconnect_count = Arc::clone(&runner.disconnect_count);
        let (sink, mut rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        let recv_task: tokio::task::JoinHandle<Vec<StampedTurn>> = tokio::spawn(async move {
            let mut out = Vec::new();
            while let Some(t) = rx.recv().await {
                out.push(t);
                if out.len() == 3 {
                    cancel_clone.cancel();
                }
            }
            out
        });

        let err = run_lifecycle(
            &mut runner,
            "go".into(),
            cancel,
            sink,
            Duration::from_secs(2),
            Instant::now(),
        )
        .await
        .expect_err("cancellation must error");

        assert_eq!(err.code, BackendErrorCode::Cancelled);
        let turns = recv_task.await.expect("recv joins");
        assert_eq!(turns.len(), 3, "exactly 3 pre-cancel turns: {turns:?}");
        assert_eq!(*interrupt_count.lock().expect("lock"), 1);
        assert_eq!(*disconnect_count.lock().expect("lock"), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_sink_closed_returns_protocol_error() {
        let scripted = vec![Ok(assistant_text("orphan")), Ok(result_with_usage(None))];
        let mut runner = FakeClaudeRunner::new(scripted);
        let (sink, rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        // Receiver dropped before the lifecycle runs.
        drop(rx);

        let err = run_lifecycle(
            &mut runner,
            "go".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(2),
            Instant::now(),
        )
        .await
        .expect_err("sink closed must error");
        assert_eq!(err.code, BackendErrorCode::Protocol);
        assert!(err.message.contains("sink closed"));
    }

    // REQ-CLAUDE-8: workspace files persist across runs (no cleanup).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workspace_marker_file_persists_through_run() {
        let workspace = tempdir().expect("workspace tempdir");
        let marker = workspace.path().join("marker.txt");
        std::fs::write(&marker, b"survive").expect("write marker");
        assert!(marker.exists(), "marker exists pre-run");

        // Use the lifecycle path (no real backend) since the SDK's own probe
        // would otherwise need a real `claude` CLI. The lifecycle takes the
        // workspace path nowhere except into `build_claude_agent_options`,
        // which is asserted separately. The point of THIS test is that the
        // lifecycle does not delete or rewrite the workspace dir.
        let scripted = vec![Ok(result_with_usage(None))];
        let mut runner = FakeClaudeRunner::new(scripted);
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let _ = run_lifecycle(
            &mut runner,
            "noop".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(2),
            Instant::now(),
        )
        .await
        .expect("noop run succeeds");

        assert!(marker.exists(), "marker must survive the run");
    }

    // Backend::run end-to-end: feed a ResolvedIntent with a resolved_config
    // missing workspace_dir to confirm the deserialize error surfaces as
    // Internal — same code path that bridges resolved_config -> typed config.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_returns_internal_when_resolved_config_is_invalid() {
        // Build a backend without going through the factory: we just need a
        // ClaudeBackend struct to drive the trait method.
        let backend = ClaudeBackend {
            config: cfg_with_workspace(PathBuf::from("/tmp")),
            cli_path: PathBuf::from("/usr/bin/claude"),
            cli_version: "test".into(),
        };
        let bad_intent = intent("hi", json!({})); // missing workspace_dir
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let err = backend
            .run(&bad_intent, CancellationToken::new(), sink)
            .await
            .expect_err("missing workspace_dir must error");
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(err.message.contains("resolved_config deserialize"));
    }

    // Backend::run end-to-end: mcp_servers configured -> Internal error,
    // before the run lifecycle is reached. Replaces the previous "warn and
    // proceed" behavior, which silently dropped the operator's setting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_returns_internal_when_mcp_servers_is_configured() {
        let workspace = tempdir().expect("workspace tempdir");
        let backend = ClaudeBackend {
            config: cfg_with_workspace(workspace.path().to_path_buf()),
            cli_path: PathBuf::from("/usr/bin/claude"),
            cli_version: "test".into(),
        };
        let resolved = json!({
            "workspace_dir": workspace.path(),
            "permission_mode": "default",
            "mcp_servers": { "example": { "command": "example" } },
        });
        let intent = intent("hi", resolved);
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let err = backend
            .run(&intent, CancellationToken::new(), sink)
            .await
            .expect_err("mcp_servers configured must error");
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(
            err.message.contains("mcp_servers"),
            "message names the field: {}",
            err.message
        );
        assert!(
            err.message.contains("not currently supported"),
            "message explains the limitation: {}",
            err.message
        );
    }

    // The complement: mcp_servers unset means the run proceeds normally
    // through the lifecycle. We wire up a fake runner via the lifecycle
    // helper directly because Backend::run constructs a real ClaudeClient
    // (which would shell out). The point is to prove the absence of
    // mcp_servers is the common, working path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_succeeds_when_mcp_servers_is_none() {
        let scripted = vec![Ok(result_with_usage(Some(json!({
            "input_tokens": 1,
            "output_tokens": 2
        }))))];
        let mut runner = FakeClaudeRunner::new(scripted);
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let summary = run_lifecycle(
            &mut runner,
            "hi".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(2),
            Instant::now(),
        )
        .await
        .expect("None mcp_servers must allow normal completion");
        assert_eq!(
            summary.token_usage,
            Some(TokenUsage {
                input: 1,
                output: 2,
                total: 3
            })
        );
    }

    // compute_grace boundary tests.
    fn grace_cfg(grace_secs: Option<u32>) -> ClaudeBackendConfig {
        ClaudeBackendConfig {
            cancellation_grace_secs: grace_secs,
            ..cfg_with_workspace(PathBuf::from("/tmp"))
        }
    }

    #[test]
    fn grace_uses_specified_when_within_global() {
        let g = compute_grace(&grace_cfg(Some(3)), Duration::from_secs(10));
        assert_eq!(g, Duration::from_secs(3));
    }

    #[test]
    fn grace_capped_by_global_when_specified_too_large() {
        let g = compute_grace(&grace_cfg(Some(60)), Duration::from_secs(10));
        assert_eq!(g, Duration::from_secs(10));
    }

    #[test]
    fn grace_default_is_global_minus_one_second() {
        let g = compute_grace(&grace_cfg(None), Duration::from_secs(10));
        assert_eq!(g, Duration::from_secs(9));
    }

    #[test]
    fn grace_floor_at_one_second() {
        let g = compute_grace(&grace_cfg(None), Duration::from_millis(500));
        assert_eq!(g, Duration::from_secs(1));
    }
}
