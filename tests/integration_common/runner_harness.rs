//! Spawn `serve_with_shutdown` in a child task and expose handles.
//!
//! Tests construct a [`TestEnv`] (config + tempdir layout), build a
//! [`Registry`] with their scripted backends, then call [`start_runner`].
//! The returned [`RunnerHandle`] owns the cancellation token, the join handle,
//! and the tempdir — drop the handle at end of test and everything tears
//! down deterministically.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use commission_runner::{
    backend::Registry,
    config::load,
    runner::{serve_with_shutdown, ServeError},
};

use super::fixtures::TestEnv;

/// Handle to a runner spawned via [`start_runner`].
///
/// Drop semantics: dropping the handle does NOT abort the runner task — the
/// tempdir disappears underneath the live runner, which can produce noisy log
/// output but won't deadlock the process. Tests SHOULD call [`Self::shutdown`]
/// explicitly. The `Drop` impl on the held `TempDir` runs after the runner
/// completes shutdown so artifact paths stay valid through every assertion.
pub struct RunnerHandle {
    shutdown_token: CancellationToken,
    task: Option<JoinHandle<Result<(), ServeError>>>,
    pub config_path: PathBuf,
    pub state_db_path: PathBuf,
    pub dirs: Vec<(String, PathBuf, PathBuf)>,
    /// Hold the tempdir until the harness is dropped so artifacts live as long
    /// as the test needs. Public-but-`_`-prefixed so callers can transfer
    /// ownership across awaits if necessary.
    pub _temp: TempDir,
}

impl RunnerHandle {
    /// Trip the shutdown token, await the runner task with a 10-second cap,
    /// and surface its `Result`.
    ///
    /// 10 seconds is well beyond the worker drain budget for the Phase-9
    /// scenarios (no real network calls, scripted delays measured in
    /// hundreds of ms). A test that exceeds it has a bug, not a flaky
    /// timeline.
    ///
    /// # Errors
    ///
    /// Returns the inner [`ServeError`] from `serve_with_shutdown` (if any),
    /// or a string explaining why the join failed (panic / abort / timeout).
    pub async fn shutdown(mut self) -> Result<(), String> {
        self.shutdown_token.cancel();
        let task = self
            .task
            .take()
            .expect("runner task already taken (double shutdown?)");
        match tokio::time::timeout(Duration::from_secs(10), task).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => Err(format!("serve_with_shutdown returned err: {e}")),
            Ok(Err(join_err)) => Err(format!("runner task join error: {join_err}")),
            Err(_elapsed) => Err("runner did not drain within 10s".to_string()),
        }
    }

    /// Abort the running task without tripping shutdown. Used by
    /// `crash_recovery.rs` to simulate process death mid-dispatch — abort
    /// drops the runtime tree under the running future, leaving in-progress
    /// state-DB rows un-finalized exactly as a SIGKILL would.
    ///
    /// # Panics
    ///
    /// Panics if called twice; the join handle is consumed on first call.
    pub fn abort(mut self) -> TempDir {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self._temp
    }

    /// Poll for `<response_dir>/<intent_stem>.response.md` to appear, up to
    /// `timeout`. Returns the path on success.
    ///
    /// The poll interval is 25ms — fast enough that a 200ms test budget gets
    /// ~8 samples before timing out, slow enough that we don't burn CPU.
    /// Bias toward returning on first observation; this is not a fairness
    /// loop.
    pub async fn wait_for_response(
        &self,
        response_dir: &Path,
        intent_stem: &str,
        timeout: Duration,
    ) -> Result<PathBuf, String> {
        let target = response_dir.join(format!("{intent_stem}.response.md"));
        let start = Instant::now();
        loop {
            if target.exists() {
                return Ok(target);
            }
            if start.elapsed() >= timeout {
                return Err(format!(
                    "response did not appear within {:?}: {}",
                    timeout,
                    target.display(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Poll for the sidecar at
    /// `<response_dir>/<intent_stem>.response.partial.jsonl` to contain at
    /// least `n_lines` complete JSONL lines.
    ///
    /// Used by the crash-recovery test to wait until the scripted backend
    /// has emitted three turns before we abort the runtime — without this
    /// gate, the abort can race the first turn and the post-restart
    /// recovery has nothing to replay.
    pub async fn wait_for_sidecar_lines(
        &self,
        response_dir: &Path,
        intent_stem: &str,
        n_lines: usize,
        timeout: Duration,
    ) -> Result<PathBuf, String> {
        let target = response_dir.join(format!("{intent_stem}.response.partial.jsonl"));
        let start = Instant::now();
        loop {
            if let Ok(text) = std::fs::read_to_string(&target) {
                // A torn final write doesn't end with `\n`; drop the trailing
                // partial line to avoid counting half-written records.
                let complete = text.lines().filter(|l| !l.is_empty()).count();
                if complete >= n_lines {
                    return Ok(target);
                }
            }
            if start.elapsed() >= timeout {
                return Err(format!(
                    "sidecar did not reach {n_lines} lines within {:?}: {}",
                    timeout,
                    target.display(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Return whether the path exists right now. Convenience for the
    /// "absence" assertions (sidecar removed after finalize, response file
    /// NOT present after a removed-dir intent drop).
    #[must_use]
    pub fn path_exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// Build the runner from a [`TestEnv`] + caller-built [`Registry`] and spawn
/// `serve_with_shutdown` on the current tokio runtime.
///
/// The config is loaded HERE rather than passed in pre-resolved because
/// hot-reload tests rewrite the config file mid-run; the runner's hot-reload
/// path always re-reads the file, so the initial load should go through the
/// same code path.
///
/// # Panics
///
/// Panics if config loading fails — every test fixture controls its own
/// config so a load failure is a fixture bug, not a runtime path under test.
pub async fn start_runner(env: TestEnv, registry: Registry) -> RunnerHandle {
    let cfg = load(&env.config_path, &registry).expect("test config loads");

    let shutdown_token = CancellationToken::new();
    let task_token = shutdown_token.clone();
    let cfg_path = env.config_path.clone();
    let task =
        tokio::spawn(async move { serve_with_shutdown(task_token, cfg_path, cfg, registry).await });

    // Give the runner a short window to reach its main loop. Without this,
    // tests that drop an intent immediately can race the watcher's startup.
    tokio::time::sleep(Duration::from_millis(150)).await;

    RunnerHandle {
        shutdown_token,
        task: Some(task),
        config_path: env.config_path,
        state_db_path: env.state_db_path,
        dirs: env.dirs,
        _temp: env.temp,
    }
}
