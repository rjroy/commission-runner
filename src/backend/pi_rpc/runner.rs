//! Run lifecycle for the `pi-rpc` backend.
//!
//! The pi CLI is spawned as a subprocess communicating over stdin/stdout in
//! JSONL format. A [`PiRpcTransport`] trait abstracts the subprocess boundary
//! so the lifecycle can be tested deterministically with a scriptable fake.
//!
//! # Cancellation caveat
//!
//! On cancellation, an abort command is sent to the subprocess and then we wait
//! up to `grace` before issuing a hard kill. An orphaned subprocess may persist
//! if the kill itself is racing OS scheduling — operators can reap such processes
//! via OS tools.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use futures::stream::BoxStream;
use futures::StreamExt;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::backend::{
    Backend, BackendError, BackendErrorCode, ResolvedIntent, RunSummary, Turn, TurnSink,
};

use super::config::PiRpcBackendConfig;
use super::error::{classify, elapsed_ms, PiErrorKind};
use super::mapper::{extract_token_usage, EventMapper, MapperOutput};
use super::PiBackend;

// ---------- Transport trait -------------------------------------------------

/// Internal abstraction over the pi subprocess boundary.
///
/// The lifecycle takes a `&mut dyn PiRpcTransport` so tests can substitute a
/// scriptable fake without spawning real processes.
///
/// `take_event_stream` returns an OWNED `'static` stream to prevent a
/// mutable borrow of `self` lasting the entire event loop. The method MUST be
/// called exactly once per run.
#[async_trait]
trait PiRpcTransport: Send {
    fn take_event_stream(
        &mut self,
    ) -> BoxStream<'static, Result<serde_json::Value, std::io::Error>>;
    async fn send_command(&mut self, cmd: &serde_json::Value) -> Result<(), std::io::Error>;
    async fn close_stdin(&mut self);
    async fn kill(&mut self);
    /// Wait for the subprocess to exit. Returns `true` if it exited within
    /// `timeout`, `false` if the timeout elapsed first.
    async fn wait_exit(&mut self, timeout: Duration) -> bool;
}

// ---------- RealPiRpcTransport ---------------------------------------------

/// Production transport backed by a live [`tokio::process::Child`].
struct RealPiRpcTransport {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    event_stream: Option<BoxStream<'static, Result<serde_json::Value, std::io::Error>>>,
    stderr_handle: Option<tokio::task::JoinHandle<Vec<u8>>>,
}

impl RealPiRpcTransport {
    fn new(mut child: tokio::process::Child) -> Self {
        // Build the event stream from stdout using `futures::stream::unfold`
        // so we don't need a `tokio-stream` dependency.
        use tokio::io::AsyncBufReadExt;
        let stdout = child.stdout.take().expect("stdout must be piped");
        let reader = tokio::io::BufReader::new(stdout);
        let lines = reader.lines();
        let event_stream: BoxStream<'static, Result<serde_json::Value, std::io::Error>> =
            futures::stream::unfold(lines, |mut lines| async move {
                match lines.next_line().await {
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

        // Collect stderr in a background task (cap at 1024 bytes).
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
impl PiRpcTransport for RealPiRpcTransport {
    fn take_event_stream(
        &mut self,
    ) -> BoxStream<'static, Result<serde_json::Value, std::io::Error>> {
        self.event_stream
            .take()
            .expect("take_event_stream called once")
    }

    async fn send_command(&mut self, cmd: &serde_json::Value) -> Result<(), std::io::Error> {
        let mut line = serde_json::to_string(cmd)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        if let Some(stdin) = self.stdin.as_mut() {
            stdin.write_all(line.as_bytes()).await?;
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

// ---------- build_subprocess_args ------------------------------------------

/// Build the CLI invocation from a resolved config.
///
/// Returns the binary path and the argument list. The `--mode rpc` and
/// `--no-session` flags are always included; optional config fields append
/// further flags in the order they appear.
fn build_subprocess_args(
    resolved: &PiRpcBackendConfig,
    factory_cli_path: &Path,
) -> (PathBuf, Vec<OsString>) {
    let mut args: Vec<OsString> = Vec::new();

    // Mandatory flags.
    args.push(OsString::from("--mode"));
    args.push(OsString::from("rpc"));
    args.push(OsString::from("--no-session"));

    if let Some(model) = &resolved.model {
        args.push(OsString::from("--model"));
        args.push(OsString::from(model));
    }

    if let Some(provider) = &resolved.provider {
        args.push(OsString::from("--provider"));
        args.push(OsString::from(provider));
    }

    if let Some(system_prompt) = &resolved.system_prompt {
        args.push(OsString::from("--system-prompt"));
        args.push(OsString::from(system_prompt));
    }

    if let Some(append_system_prompt) = &resolved.append_system_prompt {
        args.push(OsString::from("--append-system-prompt"));
        args.push(OsString::from(append_system_prompt));
    }

    if let Some(thinking) = &resolved.thinking {
        // Serialize to the snake_case wire string the pi CLI expects.
        let thinking_str = serde_json::to_value(thinking)
            .ok()
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
            .unwrap_or_default();
        args.push(OsString::from("--thinking"));
        args.push(OsString::from(thinking_str));
    }

    if let Some(tools) = &resolved.tools {
        args.push(OsString::from("--tools"));
        args.push(OsString::from(tools.join(",")));
    }

    if resolved.no_context_files {
        args.push(OsString::from("--no-context-files"));
    }

    (factory_cli_path.to_path_buf(), args)
}

// ---------- compute_grace --------------------------------------------------

/// Compute the cooperative cancellation grace window.
///
/// When `cancellation_grace_secs` is set, that value wins, capped at
/// `global_deadline` and floored at 1s. When unset, defaults to
/// `global_deadline - 1s`, floored at 1s.
fn compute_grace(resolved: &PiRpcBackendConfig, global_deadline: Duration) -> Duration {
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

// ---------- turn_kind_str --------------------------------------------------

/// Map a [`Turn`] variant to a stable `&'static str` label for debug logging.
const fn turn_kind_str(turn: &Turn) -> &'static str {
    match turn {
        Turn::Message { .. } => "message",
        Turn::ToolCall { .. } => "tool_call",
        Turn::ToolResult { .. } => "tool_result",
    }
}

// ---------- run_lifecycle --------------------------------------------------

/// Core lifecycle: send the prompt, drive the event stream, forward turns.
///
/// `transport` is taken as a trait object so tests substitute a fake without
/// touching the subprocess code path.
async fn run_lifecycle(
    transport: &mut dyn PiRpcTransport,
    body: String,
    cancel: CancellationToken,
    sink: TurnSink,
    grace: Duration,
    start: Instant,
) -> Result<RunSummary, BackendError> {
    // Send the initial prompt.
    let prompt_cmd = json!({"type": "prompt", "message": body});
    if let Err(e) = transport.send_command(&prompt_cmd).await {
        transport.kill().await;
        return Err(classify(
            &e.to_string(),
            PiErrorKind::StdinWriteFailed,
            start,
        ));
    }

    let mut stream = transport.take_event_stream();
    let mut mapper = EventMapper::new();
    let mut turn_seq: u64 = 0;

    // Drive the event loop; yields Some(token_usage) on successful AgentEnd.
    // All error exits return early, so this only completes on the success path.
    let token_usage = 'event_loop: loop {
        // biased: cancellation is checked before pulling the next event.
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                // Cancel path: drop stream, send abort, wait for graceful exit.
                drop(stream);
                let _ = transport.send_command(&json!({"type": "abort"})).await;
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
                // Stream closed before agent_end.
                drop(stream);
                return Err(classify(
                    "subprocess exited before agent_end",
                    PiErrorKind::StdoutClosed,
                    start,
                ));
            }
            Some(Err(io_err)) => {
                // InvalidData comes from serde parse failures (RealPiRpcTransport
                // wraps serde errors as InvalidData). Everything else — broken
                // pipe, connection reset, etc. — is a transport-level failure.
                let kind = if io_err.kind() == std::io::ErrorKind::InvalidData {
                    PiErrorKind::MalformedJson
                } else {
                    PiErrorKind::StdoutClosed
                };
                drop(stream);
                return Err(classify(&io_err.to_string(), kind, start));
            }
            Some(Ok(event)) => {
                match mapper.process_event(&event) {
                    MapperOutput::Turns(turns) => {
                        for turn in turns {
                            tracing::debug!(turn_seq, kind = turn_kind_str(&turn), "emitting turn");
                            turn_seq += 1;
                            if sink.send(turn, Utc::now()).await.is_err() {
                                drop(stream);
                                return Err(BackendError::new(
                                    BackendErrorCode::Protocol,
                                    "sink closed",
                                    elapsed_ms(start),
                                    false,
                                ));
                            }
                        }
                    }
                    MapperOutput::AgentEnd { messages } => {
                        let usage = extract_token_usage(&messages);
                        drop(stream);
                        transport.close_stdin().await;
                        break 'event_loop usage;
                    }
                    MapperOutput::AgentError { message } => {
                        drop(stream);
                        return Err(classify(&message, PiErrorKind::AgentError, start));
                    }
                    MapperOutput::RetryFailed { final_error } => {
                        drop(stream);
                        return Err(classify(&final_error, PiErrorKind::RetryExhausted, start));
                    }
                    MapperOutput::Ignored => {
                        // Nothing to do; continue the loop.
                    }
                }
            }
        }
    };

    drop(sink);

    // Give the subprocess a few seconds to exit cleanly after agent_end.
    if !transport.wait_exit(Duration::from_secs(5)).await {
        warn!(target: "backend.pi_rpc", "subprocess did not exit after agent_end; killing");
        transport.kill().await;
    }

    Ok(RunSummary::new(token_usage, elapsed_ms(start)))
}

// ---------- Backend impl ---------------------------------------------------

#[async_trait]
impl Backend for PiBackend {
    async fn run(
        &self,
        intent: &ResolvedIntent,
        cancel: CancellationToken,
        sink: TurnSink,
    ) -> Result<RunSummary, BackendError> {
        let start = Instant::now();
        info!(
            target: "backend.pi_rpc",
            intent_id = intent.intent_id,
            dir_name = %intent.dir_name,
            cli_version = %self.cli_version,
            "run start"
        );

        let resolved: PiRpcBackendConfig = serde_json::from_value(intent.resolved_config.clone())
            .map_err(|e| {
            BackendError::new(
                BackendErrorCode::Internal,
                format!("resolved_config deserialize: {e}"),
                elapsed_ms(start),
                false,
            )
        })?;

        let (cli_path, args) = build_subprocess_args(&resolved, &self.cli_path);
        let grace = compute_grace(&resolved, intent.cancellation_deadline);

        let child = tokio::process::Command::new(&cli_path)
            .args(&args)
            .current_dir(&resolved.working_dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| {
                classify(
                    &format!("failed to spawn pi CLI {}: {e}", cli_path.display()),
                    PiErrorKind::SpawnFailed,
                    start,
                )
            })?;

        let mut transport = RealPiRpcTransport::new(child);

        let result = run_lifecycle(
            &mut transport,
            intent.body.clone(),
            cancel,
            sink,
            grace,
            start,
        )
        .await;

        // Augment transport errors with any stderr output for diagnostics.
        // Extract fields before the await so the borrow on `result` is released.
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

        if let Err(ref e) = result {
            error!(
                target: "backend.pi_rpc",
                code = ?e.code,
                message = %e.message,
                "classified error"
            );
        }

        info!(
            target: "backend.pi_rpc",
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

    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use async_stream::stream;
    use futures::StreamExt;
    use serde_json::{json, Value};
    use tokio::sync::Notify;

    use crate::backend::TokenUsage;

    // --- FakePiRpcTransport ------------------------------------------------

    struct FakePiRpcTransport {
        sent_commands: Arc<Mutex<Vec<Value>>>,
        scripted: Arc<Mutex<Vec<Result<Value, std::io::Error>>>>,
        pause_after: Option<usize>,
        pause_gate: Arc<Notify>,
        killed: Arc<AtomicBool>,
        stdin_closed: Arc<AtomicBool>,
    }

    impl FakePiRpcTransport {
        fn new(scripted: Vec<Result<Value, std::io::Error>>) -> Self {
            Self {
                sent_commands: Arc::new(Mutex::new(Vec::new())),
                scripted: Arc::new(Mutex::new(scripted)),
                pause_after: None,
                pause_gate: Arc::new(Notify::new()),
                killed: Arc::new(AtomicBool::new(false)),
                stdin_closed: Arc::new(AtomicBool::new(false)),
            }
        }

        fn with_pause_after(mut self, n: usize) -> Self {
            self.pause_after = Some(n);
            self
        }
    }

    #[async_trait]
    impl PiRpcTransport for FakePiRpcTransport {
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

        async fn send_command(&mut self, cmd: &Value) -> Result<(), std::io::Error> {
            self.sent_commands.lock().expect("lock").push(cmd.clone());
            Ok(())
        }

        async fn close_stdin(&mut self) {
            self.stdin_closed.store(true, Ordering::SeqCst);
        }

        async fn kill(&mut self) {
            self.killed.store(true, Ordering::SeqCst);
        }

        async fn wait_exit(&mut self, _timeout: Duration) -> bool {
            true
        }
    }

    // --- helpers -----------------------------------------------------------

    fn agent_end_event(input: u64, output: u64) -> Value {
        json!({
            "type": "agent_end",
            "messages": [
                {
                    "role": "assistant",
                    "content": "done",
                    "usage": { "input": input, "output": output }
                }
            ]
        })
    }

    fn text_turn_events(text: &str) -> Vec<Value> {
        vec![
            json!({
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 0,
                    "delta": text
                }
            }),
            json!({
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_end",
                    "contentIndex": 0
                }
            }),
        ]
    }

    fn run_sink_pair() -> (
        TurnSink,
        tokio::sync::mpsc::Receiver<crate::backend::StampedTurn>,
    ) {
        TurnSink::new(TurnSink::DEFAULT_CAPACITY)
    }

    fn make_start() -> Instant {
        Instant::now()
    }

    // --- tests -------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn lifecycle_succeeds_with_usage() {
        let scripted = vec![Ok(agent_end_event(10, 20))];
        let mut transport = FakePiRpcTransport::new(scripted);
        let sent = Arc::clone(&transport.sent_commands);
        let stdin_closed = Arc::clone(&transport.stdin_closed);

        let (sink, mut rx) = run_sink_pair();
        let result = run_lifecycle(
            &mut transport,
            "hello".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            make_start(),
        )
        .await;

        let summary = result.expect("should succeed");
        assert_eq!(
            summary.token_usage,
            Some(TokenUsage {
                input: 10,
                output: 20,
                total: 30
            })
        );

        // Clone out values before the await so the MutexGuard is released first.
        let (cmd_type, cmd_msg) = {
            let commands = sent.lock().expect("lock");
            (commands[0]["type"].clone(), commands[0]["message"].clone())
        };
        assert_eq!(cmd_type, "prompt");
        assert_eq!(cmd_msg, "hello");

        assert!(
            stdin_closed.load(Ordering::SeqCst),
            "stdin_closed must be set"
        );
        assert!(rx.recv().await.is_none(), "no turns expected");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lifecycle_streams_turns_in_order() {
        // message_update(text_delta + text_end), toolcall_end, tool_execution_end, agent_end
        let scripted = vec![
            Ok(json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "hi" }
            })),
            Ok(json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_end", "contentIndex": 0 }
            })),
            Ok(json!({
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "toolcall_end",
                    "toolCall": { "id": "t1", "name": "read_file", "arguments": {} }
                }
            })),
            Ok(json!({
                "type": "tool_execution_end",
                "toolCallId": "t1",
                "result": { "content": "ok" },
                "isError": false
            })),
            Ok(agent_end_event(5, 10)),
        ];
        let mut transport = FakePiRpcTransport::new(scripted);

        let (sink, mut rx) = run_sink_pair();
        let recv_task: tokio::task::JoinHandle<Vec<_>> = tokio::spawn(async move {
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
            make_start(),
        )
        .await
        .expect("should succeed");

        let turns = recv_task.await.expect("recv task joins");
        assert_eq!(turns.len(), 3, "expected 3 turns, got: {turns:?}");
        assert!(matches!(
            &turns[0].turn,
            crate::backend::Turn::Message { .. }
        ));
        assert!(matches!(
            &turns[1].turn,
            crate::backend::Turn::ToolCall { .. }
        ));
        assert!(matches!(
            &turns[2].turn,
            crate::backend::Turn::ToolResult { .. }
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lifecycle_cancelled_mid_stream() {
        // pause_after=1, cancel the token after the pause
        let scripted = vec![
            Ok(json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "hi" }
            })),
            Ok(agent_end_event(1, 1)), // never reached
        ];
        let mut transport = FakePiRpcTransport::new(scripted).with_pause_after(1);
        let sent = Arc::clone(&transport.sent_commands);

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        // Cancel from a separate task.
        let barrier = Arc::new(Notify::new());
        let barrier_clone = Arc::clone(&barrier);
        let gate_clone = Arc::clone(&transport.pause_gate);

        let (sink, _rx) = run_sink_pair();
        let start = make_start();

        // Launch a task that cancels once the stream is paused.
        tokio::spawn(async move {
            barrier_clone.notified().await;
            cancel_clone.cancel();
            gate_clone.notify_one();
        });

        // Notify the cancel task after a brief yield so it is waiting.
        tokio::task::yield_now().await;
        barrier.notify_one();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            cancel,
            sink,
            Duration::from_secs(5),
            start,
        )
        .await
        .expect_err("should return Cancelled");

        assert_eq!(err.code, BackendErrorCode::Cancelled);
        assert!(err.duration_ms < 5_000);

        let has_abort = {
            let commands = sent.lock().expect("lock");
            commands.iter().any(|c| c["type"] == "abort")
        };
        assert!(has_abort, "abort command must be sent");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn subprocess_hangs_after_agent_end() {
        // Override wait_exit to return false by making killed observable.
        struct HangingTransport {
            inner: FakePiRpcTransport,
        }

        #[async_trait]
        impl PiRpcTransport for HangingTransport {
            fn take_event_stream(&mut self) -> BoxStream<'static, Result<Value, std::io::Error>> {
                self.inner.take_event_stream()
            }

            async fn send_command(&mut self, cmd: &Value) -> Result<(), std::io::Error> {
                self.inner.send_command(cmd).await
            }

            async fn close_stdin(&mut self) {
                self.inner.close_stdin().await;
            }

            async fn kill(&mut self) {
                self.inner.kill().await;
            }

            async fn wait_exit(&mut self, _timeout: Duration) -> bool {
                false // always reports hung
            }
        }

        let inner = FakePiRpcTransport::new(vec![Ok(agent_end_event(1, 2))]);
        let killed = Arc::clone(&inner.killed);
        let mut transport = HangingTransport { inner };

        let (sink, _rx) = run_sink_pair();
        let result = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            make_start(),
        )
        .await;

        assert!(result.is_ok(), "run should still succeed");
        assert!(
            killed.load(Ordering::SeqCst),
            "kill must be called on hung subprocess"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retry_failed_with_auth_signal() {
        let scripted = vec![Ok(json!({
            "type": "auto_retry_end",
            "success": false,
            "finalError": "invalid api key provided"
        }))];
        let mut transport = FakePiRpcTransport::new(scripted);
        let (sink, _rx) = run_sink_pair();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            make_start(),
        )
        .await
        .expect_err("should fail");

        assert_eq!(err.code, BackendErrorCode::Auth);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retry_failed_without_auth_signal() {
        let scripted = vec![Ok(json!({
            "type": "auto_retry_end",
            "success": false,
            "finalError": "rate limit exceeded"
        }))];
        let mut transport = FakePiRpcTransport::new(scripted);
        let (sink, _rx) = run_sink_pair();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            make_start(),
        )
        .await
        .expect_err("should fail");

        assert_eq!(err.code, BackendErrorCode::Transport);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn agent_error_returns_internal() {
        let scripted = vec![Ok(json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "error",
                "reason": "error",
                "message": "tool execution failed"
            }
        }))];
        let mut transport = FakePiRpcTransport::new(scripted);
        let (sink, _rx) = run_sink_pair();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            make_start(),
        )
        .await
        .expect_err("should fail");

        assert_eq!(err.code, BackendErrorCode::Internal);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stdout_closes_before_agent_end() {
        // Empty stream: None immediately.
        let mut transport = FakePiRpcTransport::new(vec![]);
        let (sink, _rx) = run_sink_pair();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            make_start(),
        )
        .await
        .expect_err("should fail");

        assert_eq!(err.code, BackendErrorCode::Transport);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sink_closed_returns_protocol() {
        // Script a text turn so the sink gets a message.
        let mut events: Vec<Result<Value, std::io::Error>> = Vec::new();
        for e in text_turn_events("hello") {
            events.push(Ok(e));
        }
        events.push(Ok(agent_end_event(1, 1)));

        let mut transport = FakePiRpcTransport::new(events);
        let (sink, rx) = run_sink_pair();

        // Drop receiver before running — sink sends will fail immediately.
        drop(rx);

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            make_start(),
        )
        .await
        .expect_err("sink closed must error");

        assert_eq!(err.code, BackendErrorCode::Protocol);
        assert!(err.message.contains("sink closed"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stdin_write_failure_kills_subprocess() {
        struct FailingWriteTransport {
            inner: FakePiRpcTransport,
            killed: Arc<AtomicBool>,
        }

        #[async_trait]
        impl PiRpcTransport for FailingWriteTransport {
            fn take_event_stream(&mut self) -> BoxStream<'static, Result<Value, std::io::Error>> {
                self.inner.take_event_stream()
            }

            async fn send_command(&mut self, _cmd: &Value) -> Result<(), std::io::Error> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "broken pipe",
                ))
            }

            async fn close_stdin(&mut self) {}

            async fn kill(&mut self) {
                self.killed.store(true, Ordering::SeqCst);
            }

            async fn wait_exit(&mut self, _timeout: Duration) -> bool {
                true
            }
        }

        let inner = FakePiRpcTransport::new(vec![]);
        let killed = Arc::new(AtomicBool::new(false));
        let mut transport = FailingWriteTransport {
            inner,
            killed: Arc::clone(&killed),
        };

        let (sink, _rx) = run_sink_pair();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            make_start(),
        )
        .await
        .expect_err("should fail");

        assert_eq!(err.code, BackendErrorCode::Transport);
        assert!(
            killed.load(Ordering::SeqCst),
            "subprocess must be killed on stdin write failure"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn io_error_not_invalid_data_returns_transport() {
        // A BrokenPipe error is a transport-level failure, not a JSON parse
        // failure. It must map to BackendErrorCode::Transport, not Protocol.
        let broken_pipe = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "broken pipe");
        let scripted = vec![Err(broken_pipe)];
        let mut transport = FakePiRpcTransport::new(scripted);
        let (sink, _rx) = run_sink_pair();

        let err = run_lifecycle(
            &mut transport,
            "prompt".into(),
            CancellationToken::new(),
            sink,
            Duration::from_secs(5),
            make_start(),
        )
        .await
        .expect_err("should fail");

        assert_eq!(
            err.code,
            BackendErrorCode::Transport,
            "non-InvalidData io error must map to Transport, got {:?}",
            err.code
        );
    }

    // --- build_subprocess_args tests ---------------------------------------

    fn minimal_config() -> PiRpcBackendConfig {
        serde_json::from_str(r#"{"working_dir": "/tmp"}"#).expect("minimal config")
    }

    #[test]
    fn build_subprocess_args_all_fields() {
        use super::super::config::ThinkingLevel;

        let config = PiRpcBackendConfig {
            model: Some("claude-3-7-sonnet".into()),
            provider: Some("anthropic".into()),
            system_prompt: Some("you are helpful".into()),
            append_system_prompt: Some("be concise".into()),
            thinking: Some(ThinkingLevel::High),
            tools: Some(vec!["read_file".into(), "write_file".into()]),
            no_context_files: true,
            ..minimal_config()
        };

        let cli_path = PathBuf::from("/usr/local/bin/pi");
        let (path, args) = build_subprocess_args(&config, &cli_path);

        assert_eq!(path, cli_path);

        let args_str: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert!(args_str.contains(&"--mode".to_string()));
        assert!(args_str.contains(&"rpc".to_string()));
        assert!(args_str.contains(&"--no-session".to_string()));
        assert!(args_str.contains(&"--model".to_string()));
        assert!(args_str.contains(&"claude-3-7-sonnet".to_string()));
        assert!(args_str.contains(&"--provider".to_string()));
        assert!(args_str.contains(&"anthropic".to_string()));
        assert!(args_str.contains(&"--system-prompt".to_string()));
        assert!(args_str.contains(&"--thinking".to_string()));
        assert!(args_str.contains(&"high".to_string()));
        assert!(args_str.contains(&"--tools".to_string()));
        assert!(args_str.contains(&"read_file,write_file".to_string()));
        assert!(args_str.contains(&"--no-context-files".to_string()));
    }

    #[test]
    fn build_subprocess_args_minimal() {
        let config = minimal_config();
        let cli_path = PathBuf::from("/usr/local/bin/pi");
        let (_path, args) = build_subprocess_args(&config, &cli_path);

        let args_str: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert!(args_str.contains(&"--mode".to_string()));
        assert!(args_str.contains(&"rpc".to_string()));
        assert!(args_str.contains(&"--no-session".to_string()));

        // No optional flags.
        assert!(!args_str.contains(&"--model".to_string()));
        assert!(!args_str.contains(&"--provider".to_string()));
        assert!(!args_str.contains(&"--system-prompt".to_string()));
        assert!(!args_str.contains(&"--thinking".to_string()));
        assert!(!args_str.contains(&"--tools".to_string()));
        assert!(!args_str.contains(&"--no-context-files".to_string()));
    }

    // --- compute_grace tests -----------------------------------------------

    fn grace_cfg(grace_secs: Option<u32>) -> PiRpcBackendConfig {
        PiRpcBackendConfig {
            cancellation_grace_secs: grace_secs,
            ..minimal_config()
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
        // grace_secs=0 — floors to 1s.
        let g = compute_grace(&grace_cfg(Some(0)), Duration::from_mins(1));
        assert_eq!(g, Duration::from_secs(1));
    }
}
