//! Run lifecycle for the `claude-sdk` backend (REQ-CLAUDE-10..14, REQ-CLAUDE-17).
//!
//! The `claude` CLI is spawned as a subprocess communicating over stdin/stdout
//! in JSONL format. A [`ClaudeTransport`] trait abstracts the subprocess
//! boundary so the lifecycle can be tested deterministically with a scriptable
//! fake.
//!
//! # Hard-abort cleanup caveat (REQ-CLAUDE-14a)
//!
//! After hard-abort, an orphaned `claude` subprocess may remain. Operators
//! observing such processes should reap them via OS tools.

use std::ffi::OsString;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use futures::stream::BoxStream;
use futures::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::backend::{
    Backend, BackendError, BackendErrorCode, ResolvedIntent, RunSummary, TokenUsage, Turn, TurnSink,
};

use super::config::ClaudeBackendConfig;
use super::error::{classify, redact_secrets, ClaudeErrorKind};
use super::mapper::{map_event, MapperOutput};
use super::ClaudeBackend;

// ---------- Transport trait ------------------------------------------------

/// Internal abstraction over the `claude` subprocess boundary.
///
/// The lifecycle takes a `&mut dyn ClaudeTransport` so tests can substitute a
/// scriptable fake without spawning real processes.
///
/// `take_event_stream` returns an OWNED `'static` stream to prevent a
/// mutable borrow of `self` lasting the entire event loop. The method MUST be
/// called exactly once per run.
#[async_trait]
trait ClaudeTransport: Send {
    fn take_event_stream(
        &mut self,
    ) -> BoxStream<'static, Result<serde_json::Value, std::io::Error>>;
    /// Write the prompt text to stdin. Does NOT close stdin.
    async fn send_prompt(&mut self, prompt: &str) -> Result<(), std::io::Error>;
    /// Close stdin to signal EOF to the subprocess.
    async fn close_stdin(&mut self);
    /// Send SIGKILL (or platform equivalent) immediately. Last resort only.
    async fn kill(&mut self);
    /// Wait for the subprocess to exit. Returns `true` if it exited within
    /// `timeout`, `false` if the timeout elapsed first.
    async fn wait_exit(&mut self, timeout: Duration) -> bool;
}

// ---------- RealClaudeTransport -------------------------------------------

/// Production transport backed by a live [`tokio::process::Child`].
struct RealClaudeTransport {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    event_stream: Option<BoxStream<'static, Result<serde_json::Value, std::io::Error>>>,
    stderr_handle: Option<tokio::task::JoinHandle<Vec<u8>>>,
}

impl RealClaudeTransport {
    fn new(mut child: tokio::process::Child) -> Self {
        use tokio::io::AsyncBufReadExt;

        let stdout = child.stdout.take().expect("stdout must be piped");
        let reader = tokio::io::BufReader::new(stdout);
        let lines = reader.lines();
        let event_stream: BoxStream<'static, Result<serde_json::Value, std::io::Error>> =
            futures::stream::unfold(lines, |mut lines| async move {
                match lines.next_line().await {
                    Ok(Some(line)) if line.is_empty() => {
                        // Empty lines between JSON objects are valid; emit Null
                        // which the mapper maps to Ignored, keeping the stream alive.
                        Some((Ok(serde_json::Value::Null), lines))
                    }
                    Ok(Some(line)) => {
                        let item = serde_json::from_str(&line)
                            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e));
                        Some((item, lines))
                    }
                    Ok(None) => None,
                    Err(e) => Some((Err(e), lines)),
                }
            })
            .boxed();

        // Collect stderr in a background task (capped at 1024 bytes).
        let stderr_handle = child.stderr.take().map(|stderr| {
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut buf = Vec::new();
                let mut reader = tokio::io::BufReader::new(stderr);
                let mut tmp = [0u8; 256];
                loop {
                    match reader.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let remaining = 1024_usize.saturating_sub(buf.len());
                            let take = n.min(remaining);
                            buf.extend_from_slice(&tmp[..take]);
                            if buf.len() >= 1024 {
                                break;
                            }
                        }
                    }
                }
                buf
            })
        });

        let stdin = child.stdin.take();
        Self {
            child,
            stdin,
            event_stream: Some(event_stream),
            stderr_handle,
        }
    }

    /// Attempt to read captured stderr for error augmentation.
    async fn take_stderr(&mut self) -> Option<String> {
        let handle = self.stderr_handle.take()?;
        match tokio::time::timeout(Duration::from_millis(200), handle).await {
            Ok(Ok(bytes)) if !bytes.is_empty() => {
                Some(String::from_utf8_lossy(&bytes).into_owned())
            }
            _ => None,
        }
    }
}

#[async_trait]
impl ClaudeTransport for RealClaudeTransport {
    fn take_event_stream(
        &mut self,
    ) -> BoxStream<'static, Result<serde_json::Value, std::io::Error>> {
        self.event_stream
            .take()
            .expect("take_event_stream called once")
    }

    async fn send_prompt(&mut self, prompt: &str) -> Result<(), std::io::Error> {
        if let Some(stdin) = self.stdin.as_mut() {
            stdin.write_all(prompt.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
        }
        Ok(())
    }

    async fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    async fn kill(&mut self) {
        self.child.kill().await.ok();
    }

    async fn wait_exit(&mut self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, self.child.wait())
            .await
            .is_ok()
    }
}

// ---------- build_subprocess_args -----------------------------------------

/// Build the argument list for the `claude` CLI subprocess.
///
/// Always present: `--print`, `--output-format stream-json`, `--verbose`,
/// `--permission-mode <mode>`.
///
/// Conditionally present: `--system-prompt`, `--model`, `--allowed-tools`,
/// `--max-turns` (when `Some`/non-empty in the resolved config).
///
/// MCP servers via `--mcp-config`: not yet supported. The caller returns
/// `BackendError::Internal` before reaching this function if `mcp_servers` is
/// set; this note is here so the gap is discoverable.
/// TODO: lift to actual `--mcp-config` support in a follow-on plan.
fn build_subprocess_args(resolved: &ClaudeBackendConfig) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--print".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--permission-mode".into(),
        resolved.permission_mode.as_cli_flag().into(),
    ];
    if let Some(prompt) = &resolved.system_prompt {
        args.push("--system-prompt".into());
        args.push(prompt.into());
    }

    if let Some(model) = &resolved.model {
        args.push("--model".into());
        args.push(model.into());
    }

    if let Some(tools) = &resolved.allowed_tools {
        if !tools.is_empty() {
            args.push("--allowedTools".into());
            args.push(tools.join(",").into());
        }
    }

    if let Some(max_turns) = resolved.max_turns {
        args.push("--max-turns".into());
        args.push(max_turns.to_string().into());
    }

    args
}

// ---------- compute_grace --------------------------------------------------

/// Compute the cooperative cancellation grace window.
pub(super) fn compute_grace(resolved: &ClaudeBackendConfig, global_deadline: Duration) -> Duration {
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

// ---------- elapsed_ms -------------------------------------------------------

/// Compute elapsed milliseconds, clamped to [`u64::MAX`].
pub(super) fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

// ---------- turn_kind_str --------------------------------------------------

const fn turn_kind_str(turn: &Turn) -> &'static str {
    match turn {
        Turn::Message { .. } => "message",
        Turn::ToolCall { .. } => "tool_call",
        Turn::ToolResult { .. } => "tool_result",
    }
}

// ---------- run_lifecycle --------------------------------------------------

/// Core lifecycle: send the prompt, drive the JSONL event stream, forward turns.
///
/// `transport` is taken as a trait object so tests substitute a fake without
/// touching the subprocess code path.
#[allow(clippy::too_many_lines)]
async fn run_lifecycle(
    transport: &mut dyn ClaudeTransport,
    body: String,
    cancel: CancellationToken,
    sink: TurnSink,
    grace: Duration,
    start: Instant,
) -> Result<RunSummary, BackendError> {
    // Send the prompt then close stdin so the CLI knows input is complete.
    if let Err(e) = transport.send_prompt(&body).await {
        transport.kill().await;
        return Err(classify(
            ClaudeErrorKind::StdinWriteFailed,
            &redact_secrets(&e.to_string()),
            start,
        ));
    }
    transport.close_stdin().await;

    let mut stream = transport.take_event_stream();
    let mut turn_seq: u64 = 0;

    let token_usage = 'event_loop: loop {
        // biased: cancellation is checked before pulling the next event.
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drop(stream);
                // Wait for the subprocess to exit within the grace window;
                // hard-kill only if it doesn't.
                if !transport.wait_exit(grace).await {
                    transport.kill().await;
                }
                drop(sink);
                return Err(BackendError::new(
                    BackendErrorCode::Cancelled,
                    "cancelled",
                    elapsed_ms(start),
                    false,
                ));
            }
            result = stream.next() => result,
        };

        match result {
            None => {
                // Stream closed before a `result` event.
                drop(stream);
                return Err(classify(
                    ClaudeErrorKind::StdoutClosedEarly,
                    "subprocess exited before result event",
                    start,
                ));
            }
            Some(Err(io_err)) => {
                let kind = if io_err.kind() == std::io::ErrorKind::InvalidData {
                    ClaudeErrorKind::MalformedJson
                } else {
                    ClaudeErrorKind::StdoutClosedEarly
                };
                drop(stream);
                return Err(classify(kind, &redact_secrets(&io_err.to_string()), start));
            }
            Some(Ok(event)) => {
                match map_event(&event) {
                    MapperOutput::Turns(turns) => {
                        for turn in turns {
                            debug!(turn_seq, kind = turn_kind_str(&turn), "emitting turn");
                            turn_seq += 1;
                            if sink.send(turn, Utc::now()).await.is_err() {
                                drop(stream);
                                return Err(classify(
                                    ClaudeErrorKind::SinkClosed,
                                    "sink closed",
                                    start,
                                ));
                            }
                        }
                    }
                    MapperOutput::ResultEnd {
                        input_tokens,
                        output_tokens,
                    } => {
                        let usage = match (input_tokens, output_tokens) {
                            (Some(i), Some(o)) => Some(TokenUsage {
                                input: i,
                                output: o,
                                total: i.saturating_add(o),
                            }),
                            _ => None,
                        };
                        drop(stream);
                        break 'event_loop usage;
                    }
                    MapperOutput::ResultError { message } => {
                        drop(stream);
                        return Err(classify(
                            ClaudeErrorKind::ResultError,
                            &redact_secrets(&message),
                            start,
                        ));
                    }
                    MapperOutput::Ignored => {
                        // Nothing to do; continue the loop.
                    }
                }
            }
        }
    };

    drop(sink);

    // Give the subprocess a few seconds to exit cleanly after result.
    if !transport.wait_exit(Duration::from_secs(5)).await {
        warn!(target: "backend.claude_sdk", "subprocess did not exit after result; killing");
        transport.kill().await;
    }

    Ok(RunSummary::new(token_usage, elapsed_ms(start)))
}

// ---------- Backend impl ---------------------------------------------------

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

        // `mcp_servers` is not yet pluggable via `--mcp-config`.
        // Rather than silently ignore the setting, reject the run.
        // TODO: lift to actual `--mcp-config` support in a follow-on plan.
        if resolved.mcp_servers.is_some() {
            return Err(BackendError::new(
                BackendErrorCode::Internal,
                "mcp_servers is configured but not currently supported by the claude-sdk backend; \
                 remove this field or wait for a plan that adds --mcp-config support",
                elapsed_ms(start),
                false,
            ));
        }

        let cli_path = resolved
            .claude_cli_path
            .clone()
            .unwrap_or_else(|| self.cli_path.clone());

        let args = build_subprocess_args(&resolved);
        let grace = compute_grace(&resolved, intent.cancellation_deadline);

        let child = tokio::process::Command::new(&cli_path)
            .args(&args)
            .current_dir(&resolved.workspace_dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| {
                classify(
                    ClaudeErrorKind::SpawnFailed,
                    &redact_secrets(&format!(
                        "failed to spawn claude CLI {}: {e}",
                        cli_path.display()
                    )),
                    start,
                )
            })?;

        let mut transport = RealClaudeTransport::new(child);

        let result = run_lifecycle(
            &mut transport,
            intent.body.clone(),
            cancel,
            sink,
            grace,
            start,
        )
        .await;

        // Augment transport errors with stderr for diagnostics.
        let stderr_augment = if let Err(ref e) = result {
            if e.code == BackendErrorCode::Transport {
                transport.take_stderr().await.map(|text| {
                    (
                        e.code,
                        format!("{} (stderr: {})", e.message, text.trim()),
                        e.duration_ms,
                        e.retryable,
                    )
                })
            } else {
                None
            }
        } else {
            None
        };
        let result = match stderr_augment {
            Some((code, msg, dur, retry)) => Err(BackendError::new(code, msg, dur, retry)),
            None => result,
        };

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

// ---------- Tests ----------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use async_stream::stream;
    use futures::StreamExt;
    use serde_json::{json, Value};
    use tempfile::tempdir;
    use tokio::sync::Notify;

    use crate::backend::claude_sdk::PermissionMode;
    use crate::backend::{StampedTurn, TokenUsage};

    // --- FakeClaudeTransport -----------------------------------------------

    /// Scriptable [`ClaudeTransport`] for unit tests.
    struct FakeClaudeTransport {
        last_prompt: Arc<Mutex<Option<String>>>,
        scripted: Arc<Mutex<Vec<Result<Value, std::io::Error>>>>,
        stdin_closed_count: Arc<Mutex<u32>>,
        kill_count: Arc<Mutex<u32>>,
        wait_exit_returns: bool,
        /// When `Some(n)`, the stream pauses after emitting `n` items and waits
        /// on `pause_gate` before continuing. Tests fire the cancel token, then
        /// call `pause_gate.notify_one()` to release.
        pause_after: Option<usize>,
        pause_gate: Arc<Notify>,
    }

    impl FakeClaudeTransport {
        fn new(scripted: Vec<Result<Value, std::io::Error>>) -> Self {
            Self {
                last_prompt: Arc::new(Mutex::new(None)),
                scripted: Arc::new(Mutex::new(scripted)),
                stdin_closed_count: Arc::new(Mutex::new(0)),
                kill_count: Arc::new(Mutex::new(0)),
                wait_exit_returns: true,
                pause_after: None,
                pause_gate: Arc::new(Notify::new()),
            }
        }

        fn with_pause_after(mut self, n: usize) -> Self {
            self.pause_after = Some(n);
            self
        }

        fn with_wait_exit_returns(mut self, v: bool) -> Self {
            self.wait_exit_returns = v;
            self
        }
    }

    #[async_trait]
    impl ClaudeTransport for FakeClaudeTransport {
        fn take_event_stream(&mut self) -> BoxStream<'static, Result<Value, std::io::Error>> {
            let scripted = Arc::clone(&self.scripted);
            let pause_after = self.pause_after;
            let pause_gate = Arc::clone(&self.pause_gate);
            let s = stream! {
                let mut emitted = 0usize;
                loop {
                    if let Some(pause) = pause_after {
                        if emitted == pause {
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
            s.boxed()
        }

        async fn send_prompt(&mut self, prompt: &str) -> Result<(), std::io::Error> {
            *self.last_prompt.lock().expect("lock") = Some(prompt.to_owned());
            Ok(())
        }

        async fn close_stdin(&mut self) {
            *self.stdin_closed_count.lock().expect("lock") += 1;
        }

        async fn kill(&mut self) {
            *self.kill_count.lock().expect("lock") += 1;
        }

        async fn wait_exit(&mut self, _timeout: Duration) -> bool {
            self.wait_exit_returns
        }
    }

    // --- helpers ----------------------------------------------------------

    fn result_end(input: u64, output: u64) -> Value {
        json!({
            "type": "result",
            "is_error": false,
            "usage": {"input_tokens": input, "output_tokens": output}
        })
    }

    fn result_end_no_usage() -> Value {
        json!({"type": "result", "is_error": false})
    }

    fn result_err(msg: &str) -> Value {
        json!({"type": "result", "is_error": true, "result": msg})
    }

    fn assistant_text(text: &str) -> Value {
        json!({
            "type": "assistant",
            "message": {
                "content": [{"type": "text", "text": text}]
            }
        })
    }

    fn assistant_tool_call(id: &str, name: &str, input: &Value) -> Value {
        json!({
            "type": "assistant",
            "message": {
                "content": [{"type": "tool_use", "id": id, "name": name, "input": input}]
            }
        })
    }

    fn user_tool_result(tool_use_id: &str, content: &Value, is_error: bool) -> Value {
        json!({
            "type": "user",
            "message": {
                "content": [{"type": "tool_result", "tool_use_id": tool_use_id, "content": content, "is_error": is_error}]
            }
        })
    }

    fn sink_pair() -> (TurnSink, tokio::sync::mpsc::Receiver<StampedTurn>) {
        TurnSink::new(TurnSink::DEFAULT_CAPACITY)
    }

    fn cfg_with_workspace(workspace: PathBuf) -> ClaudeBackendConfig {
        ClaudeBackendConfig {
            workspace_dir: workspace,
            system_prompt: None,
            model: None,
            max_turns: None,
            permission_mode: PermissionMode::Default,
            allowed_tools: None,
            mcp_servers: None,
            claude_cli_path: None,
            cancellation_grace_secs: None,
        }
    }

    // --- Normal message / prompt recording --------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_streams_turns_then_succeeds() {
        let scripted = vec![Ok(assistant_text("hello")), Ok(result_end(4, 6))];
        let mut transport = FakeClaudeTransport::new(scripted);
        let prompt_ref = Arc::clone(&transport.last_prompt);
        let close_ref = Arc::clone(&transport.stdin_closed_count);
        let (sink, mut rx) = sink_pair();
        let cancel = CancellationToken::new();

        let recv_task: tokio::task::JoinHandle<Vec<StampedTurn>> = tokio::spawn(async move {
            let mut out = Vec::new();
            while let Some(t) = rx.recv().await {
                out.push(t);
            }
            out
        });

        let summary = run_lifecycle(
            &mut transport,
            "hi".into(),
            cancel,
            sink,
            Duration::from_secs(5),
            Instant::now(),
        )
        .await
        .expect("should succeed");

        assert_eq!(
            summary.token_usage,
            Some(TokenUsage {
                input: 4,
                output: 6,
                total: 10
            })
        );
        assert_eq!(
            prompt_ref.lock().expect("lock").as_deref(),
            Some("hi"),
            "prompt must be recorded"
        );
        assert_eq!(
            *close_ref.lock().expect("lock"),
            1,
            "close_stdin must be called once"
        );

        let turns = recv_task.await.expect("recv");
        assert_eq!(turns.len(), 1);
        match &turns[0].turn {
            Turn::Message { text, .. } => assert_eq!(text, "hello"),
            other => panic!("expected Message, got {other:?}"),
        }
    }

    // --- Block ordering (REQ-CLAUDE-12) ------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tool_call_round_trip_preserves_input() {
        let args = json!({"path": "/tmp", "n": 3});
        let scripted = vec![
            Ok(assistant_tool_call("c1", "fs.read", &args)),
            Ok(result_end(1, 2)),
        ];
        let mut transport = FakeClaudeTransport::new(scripted);
        let (sink, mut rx) = sink_pair();

        let recv_task: tokio::task::JoinHandle<Vec<StampedTurn>> = tokio::spawn(async move {
            let mut out = Vec::new();
            while let Some(t) = rx.recv().await {
                out.push(t);
            }
            out
        });

        run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            Instant::now(),
        )
        .await
        .expect("should succeed");

        let turns = recv_task.await.expect("recv");
        assert_eq!(turns.len(), 1);
        match &turns[0].turn {
            Turn::ToolCall { arguments, .. } => assert_eq!(arguments, &args),
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tool_result_round_trip() {
        let content = json!({"output": "file contents"});
        let scripted = vec![
            Ok(user_tool_result("c1", &content, false)),
            Ok(result_end(1, 2)),
        ];
        let mut transport = FakeClaudeTransport::new(scripted);
        let (sink, mut rx) = sink_pair();

        let recv_task: tokio::task::JoinHandle<Vec<StampedTurn>> = tokio::spawn(async move {
            let mut out = Vec::new();
            while let Some(t) = rx.recv().await {
                out.push(t);
            }
            out
        });

        run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            Instant::now(),
        )
        .await
        .expect("should succeed");

        let turns = recv_task.await.expect("recv");
        assert_eq!(turns.len(), 1);
        match &turns[0].turn {
            Turn::ToolResult {
                call_id,
                result,
                is_error,
            } => {
                assert_eq!(call_id, "c1");
                assert_eq!(result, &content);
                assert!(!is_error);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_ordering_text_tool_text() {
        let event = json!({
            "type": "assistant",
            "message": {
                "content": [
                    {"type": "text", "text": "a"},
                    {"type": "tool_use", "id": "c1", "name": "t", "input": {}},
                    {"type": "text", "text": "b"}
                ]
            }
        });
        let scripted = vec![Ok(event), Ok(result_end(1, 2))];
        let mut transport = FakeClaudeTransport::new(scripted);
        let (sink, mut rx) = sink_pair();

        let recv_task: tokio::task::JoinHandle<Vec<StampedTurn>> = tokio::spawn(async move {
            let mut out = Vec::new();
            while let Some(t) = rx.recv().await {
                out.push(t);
            }
            out
        });

        run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            Instant::now(),
        )
        .await
        .expect("should succeed");

        let turns = recv_task.await.expect("recv");
        assert_eq!(turns.len(), 3);
        assert!(matches!(&turns[0].turn, Turn::Message { .. }));
        assert!(matches!(&turns[1].turn, Turn::ToolCall { .. }));
        assert!(matches!(&turns[2].turn, Turn::Message { .. }));
    }

    // --- Token usage -------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_returns_token_usage_from_result() {
        let scripted = vec![Ok(result_end(4, 6))];
        let mut transport = FakeClaudeTransport::new(scripted);
        let (sink, _rx) = sink_pair();
        let summary = run_lifecycle(
            &mut transport,
            "hi".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(2),
            Instant::now(),
        )
        .await
        .expect("should succeed");

        assert_eq!(
            summary.token_usage,
            Some(TokenUsage {
                input: 4,
                output: 6,
                total: 10
            })
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_returns_none_token_usage_when_absent() {
        let scripted = vec![Ok(result_end_no_usage())];
        let mut transport = FakeClaudeTransport::new(scripted);
        let (sink, _rx) = sink_pair();
        let summary = run_lifecycle(
            &mut transport,
            "hi".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(2),
            Instant::now(),
        )
        .await
        .expect("should succeed");
        assert!(summary.token_usage.is_none());
    }

    // --- Override application (spec AI Validation) -------------------------

    #[test]
    fn build_subprocess_args_carries_system_prompt() {
        let workspace = PathBuf::from("/tmp");
        let cfg = ClaudeBackendConfig {
            system_prompt: Some("OVERRIDE".into()),
            ..cfg_with_workspace(workspace)
        };
        let args: Vec<String> = build_subprocess_args(&cfg)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let idx = args
            .iter()
            .position(|a| a == "--system-prompt")
            .expect("--system-prompt");
        assert_eq!(args[idx + 1], "OVERRIDE");
    }

    #[test]
    fn build_subprocess_args_no_system_prompt_when_none() {
        let cfg = cfg_with_workspace(PathBuf::from("/tmp"));
        let has_system_prompt = build_subprocess_args(&cfg)
            .iter()
            .any(|a| a.to_string_lossy() == "--system-prompt");
        assert!(!has_system_prompt);
    }

    #[test]
    fn build_subprocess_args_mandatory_flags_always_present() {
        let cfg = cfg_with_workspace(PathBuf::from("/tmp"));
        let args: Vec<String> = build_subprocess_args(&cfg)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--print".to_string()));
        assert!(args.contains(&"stream-json".to_string()));
        assert!(args.contains(&"--verbose".to_string()));
        assert!(args.contains(&"--permission-mode".to_string()));
        assert!(args.contains(&"default".to_string()));
    }

    #[test]
    fn build_subprocess_args_permission_mode_bypass() {
        let cfg = ClaudeBackendConfig {
            permission_mode: PermissionMode::BypassPermissions,
            ..cfg_with_workspace(PathBuf::from("/tmp"))
        };
        let args: Vec<String> = build_subprocess_args(&cfg)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let idx = args
            .iter()
            .position(|a| a == "--permission-mode")
            .expect("flag");
        assert_eq!(args[idx + 1], "bypassPermissions");
    }

    #[test]
    fn build_subprocess_args_allowed_tools_joined() {
        let cfg = ClaudeBackendConfig {
            allowed_tools: Some(vec!["read_file".into(), "write_file".into()]),
            ..cfg_with_workspace(PathBuf::from("/tmp"))
        };
        let args: Vec<String> = build_subprocess_args(&cfg)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|a| a.contains("read_file,write_file")));
    }

    #[test]
    fn build_subprocess_args_empty_tools_omitted() {
        let cfg = ClaudeBackendConfig {
            allowed_tools: Some(vec![]),
            ..cfg_with_workspace(PathBuf::from("/tmp"))
        };
        let has_allowed_tools = build_subprocess_args(&cfg)
            .iter()
            .any(|a| a.to_string_lossy() == "--allowedTools");
        assert!(!has_allowed_tools);
    }

    #[test]
    fn build_subprocess_args_max_turns() {
        let cfg = ClaudeBackendConfig {
            max_turns: Some(5),
            ..cfg_with_workspace(PathBuf::from("/tmp"))
        };
        let args: Vec<String> = build_subprocess_args(&cfg)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let idx = args
            .iter()
            .position(|a| a == "--max-turns")
            .expect("--max-turns");
        assert_eq!(args[idx + 1], "5");
    }

    // --- Cancellation (REQ-CLAUDE-14) --------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_cancelled_mid_stream() {
        let scripted = vec![
            Ok(assistant_text("partial")),
            Ok(result_end(1, 1)), // never reached after cancel
        ];
        let mut transport = FakeClaudeTransport::new(scripted).with_pause_after(1);
        let kill_ref = Arc::clone(&transport.kill_count);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let pause_gate = Arc::clone(&transport.pause_gate);

        let (sink, _rx) = sink_pair();

        // Barrier so the spawned cancel task waits for us to be in the event loop.
        let barrier = Arc::new(Notify::new());
        let barrier2 = Arc::clone(&barrier);

        tokio::spawn(async move {
            barrier2.notified().await;
            cancel_clone.cancel();
            pause_gate.notify_one();
        });

        tokio::task::yield_now().await;
        barrier.notify_one();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            cancel,
            sink,
            Duration::from_secs(5),
            Instant::now(),
        )
        .await
        .expect_err("should return Cancelled");

        assert_eq!(err.code, BackendErrorCode::Cancelled);
        // kill should NOT have been called (wait_exit returned true).
        assert_eq!(
            *kill_ref.lock().expect("lock"),
            0,
            "kill must not be called when subprocess exits cleanly"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_cancelled_kill_when_grace_expires() {
        let scripted = vec![Ok(assistant_text("partial")), Ok(result_end(1, 1))];
        let mut transport = FakeClaudeTransport::new(scripted)
            .with_pause_after(1)
            .with_wait_exit_returns(false);
        let kill_ref = Arc::clone(&transport.kill_count);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let pause_gate = Arc::clone(&transport.pause_gate);

        let (sink, _rx) = sink_pair();
        let barrier = Arc::new(Notify::new());
        let barrier2 = Arc::clone(&barrier);

        tokio::spawn(async move {
            barrier2.notified().await;
            cancel_clone.cancel();
            pause_gate.notify_one();
        });

        tokio::task::yield_now().await;
        barrier.notify_one();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            cancel,
            sink,
            Duration::from_millis(1),
            Instant::now(),
        )
        .await
        .expect_err("should return Cancelled");

        assert_eq!(err.code, BackendErrorCode::Cancelled);
        assert_eq!(
            *kill_ref.lock().expect("lock"),
            1,
            "kill must be called when grace expires"
        );
    }

    // --- Error cases -------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_closed_before_result_returns_transport() {
        let mut transport = FakeClaudeTransport::new(vec![]);
        let (sink, _rx) = sink_pair();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            Instant::now(),
        )
        .await
        .expect_err("should fail");

        assert_eq!(err.code, BackendErrorCode::Transport);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_json_returns_protocol() {
        let bad = std::io::Error::new(std::io::ErrorKind::InvalidData, "json parse failure");
        let mut transport = FakeClaudeTransport::new(vec![Err(bad)]);
        let (sink, _rx) = sink_pair();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            Instant::now(),
        )
        .await
        .expect_err("should fail");

        assert_eq!(err.code, BackendErrorCode::Protocol);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn result_error_returns_internal() {
        let scripted = vec![Ok(result_err("rate limit exceeded"))];
        let mut transport = FakeClaudeTransport::new(scripted);
        let (sink, _rx) = sink_pair();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            Instant::now(),
        )
        .await
        .expect_err("should fail");

        assert_eq!(err.code, BackendErrorCode::Internal);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn result_error_with_auth_signal_returns_auth() {
        let scripted = vec![Ok(result_err("api key invalid"))];
        let mut transport = FakeClaudeTransport::new(scripted);
        let (sink, _rx) = sink_pair();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            Instant::now(),
        )
        .await
        .expect_err("should fail");

        assert_eq!(err.code, BackendErrorCode::Auth);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sink_closed_returns_protocol() {
        let scripted = vec![Ok(assistant_text("hello")), Ok(result_end(1, 1))];
        let mut transport = FakeClaudeTransport::new(scripted);
        let (sink, rx) = sink_pair();
        drop(rx); // close sink receiver before run

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            Instant::now(),
        )
        .await
        .expect_err("should fail");

        assert_eq!(err.code, BackendErrorCode::Protocol);
        assert!(err.message.contains("sink closed"));
    }

    // --- Secret redaction on error messages (REQ-CLAUDE-16) ---------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn result_error_message_is_redacted() {
        let secret = "sk-ant-AAAAAAAAAAAAAAAAAAAAAAA";
        let scripted = vec![Ok(result_err(&format!("token: {secret}")))];
        let mut transport = FakeClaudeTransport::new(scripted);
        let (sink, _rx) = sink_pair();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            Instant::now(),
        )
        .await
        .expect_err("should fail");

        assert!(
            !err.message.contains(secret),
            "secret must not appear in error message: {}",
            err.message
        );
    }

    // --- Backend::run end-to-end ------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_returns_internal_when_mcp_servers_is_configured() {
        let workspace = tempdir().expect("tempdir");
        let resolved_config = json!({
            "workspace_dir": workspace.path().to_str().unwrap(),
            "mcp_servers": {"type": "stdio"}
        });
        let backend = ClaudeBackend {
            cli_path: PathBuf::from("/usr/bin/claude"),
            cli_version: "1.0.0".into(),
        };
        let intent = crate::backend::ResolvedIntent {
            intent_id: 1,
            dir_name: "test".into(),
            body: "hi".into(),
            frontmatter: json!({}),
            resolved_config,
            cancellation_deadline: Duration::from_secs(10),
        };
        let (sink, _rx) = sink_pair();
        let err = backend
            .run(&intent, CancellationToken::new(), sink)
            .await
            .expect_err("mcp_servers configured must error");
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(err.message.contains("mcp_servers"));
        assert!(err.message.contains("not currently supported"));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_returns_internal_when_resolved_config_is_invalid() {
        let workspace = tempdir().expect("tempdir");
        // Make an executable that doesn't exist (invalid path)
        let cli = workspace.path().join("nonexistent_claude");
        let backend = ClaudeBackend {
            cli_path: cli.clone(),
            cli_version: "1.0.0".into(),
        };
        let resolved_config = json!({
            "workspace_dir": workspace.path().to_str().unwrap()
        });
        let intent = crate::backend::ResolvedIntent {
            intent_id: 1,
            dir_name: "test".into(),
            body: "hi".into(),
            frontmatter: json!({}),
            resolved_config,
            cancellation_deadline: Duration::from_secs(10),
        };
        let (sink, _rx) = sink_pair();
        let err = backend
            .run(&intent, CancellationToken::new(), sink)
            .await
            .expect_err("nonexistent CLI must error");
        assert_eq!(err.code, BackendErrorCode::Internal);
    }

    // --- compute_grace tests -----------------------------------------------

    fn grace_cfg(grace_secs: Option<u32>) -> ClaudeBackendConfig {
        ClaudeBackendConfig {
            cancellation_grace_secs: grace_secs,
            ..cfg_with_workspace(PathBuf::from("/tmp"))
        }
    }

    #[test]
    fn compute_grace_within_global() {
        let g = compute_grace(&grace_cfg(Some(10)), Duration::from_mins(1));
        assert_eq!(g, Duration::from_secs(10));
    }

    #[test]
    fn compute_grace_exceeds_global() {
        let g = compute_grace(&grace_cfg(Some(100)), Duration::from_mins(1));
        assert_eq!(g, Duration::from_mins(1));
    }

    #[test]
    fn compute_grace_default() {
        let g = compute_grace(&grace_cfg(None), Duration::from_mins(1));
        assert_eq!(g, Duration::from_secs(59));
    }

    #[test]
    fn compute_grace_floor() {
        let g = compute_grace(&grace_cfg(Some(0)), Duration::from_mins(1));
        assert_eq!(g, Duration::from_secs(1));
    }
}
