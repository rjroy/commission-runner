//! Factory for the `claude-sdk` backend.
//!
//! This module owns the CLI probe and the workspace writability check. The
//! factory converts a schema-validated JSON config block into a
//! `Box<dyn Backend + Send + Sync>` ready to receive intents
//! (REQ-CLAUDE-3, REQ-CLAUDE-4).
//!
//! Runtime assumption: [`build`] uses `tokio::runtime::Handle::current()` to
//! drive the bounded `--version` probe. The factory is invoked from
//! `Registry::build` during service startup, which runs inside the binary's
//! `#[tokio::main]` runtime, so a current handle is always available. The probe
//! is the only async work in the factory; everything else is synchronous std
//! filesystem and process API.
//!
//! REQ-CLAUDE-3 (no auth management): the probe deliberately does NOT inspect
//! or set `ANTHROPIC_API_KEY` or any auth-related environment variable. The
//! `claude` CLI is responsible for whatever auth posture it was configured
//! with.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;
use tokio::time::timeout;

use crate::backend::{Backend, BackendError, BackendErrorCode};

use super::config::ClaudeBackendConfig;
use super::ClaudeBackend;

/// Hard ceiling on the `<claude-cli> --version` probe (REQ-CLAUDE-4).
///
/// Two seconds is generous for a CLI that just prints its version and exits;
/// anything slower is evidence the binary is wedged or wrong, and the operator
/// is better served by a fast factory failure than a long wait.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum stderr bytes captured into a probe-failure message before truncation.
///
/// The factory error surfaces directly into operator logs and the failed-to-start
/// directory record; a runaway stderr from a misconfigured binary would
/// otherwise dominate the log line.
const STDERR_CAPTURE_LIMIT: usize = 200;

/// Build an `Internal`-coded factory error. All factory failures share the
/// same shape: `Internal` code, `duration_ms = 0` (the run hasn't started),
/// `retryable = false` (config/environment problems need operator attention).
fn internal_err(message: impl Into<String>) -> BackendError {
    BackendError::new(BackendErrorCode::Internal, message, 0, false)
}

/// Materialize a `claude-sdk` backend from an already-schema-validated config.
///
/// Steps:
/// 1. Deserialize `config` into [`ClaudeBackendConfig`].
/// 2. Resolve the `claude` CLI path (explicit override or `which`).
/// 3. Confirm the binary exists and (on Unix) carries an executable bit.
/// 4. Run `--version` with a 2s timeout, capturing stdout for diagnostics.
/// 5. Confirm `workspace_dir` is an existing, writable directory.
/// 6. Return the constructed [`ClaudeBackend`].
///
/// Failures are mapped to [`BackendError`] with code [`BackendErrorCode::Internal`]:
/// schema validation already gated the config block, so any failure observed
/// here reflects a runtime/environment problem the operator must fix
/// (REQ-CLAUDE-4 maps "factory probe failed" to "directory failed-to-start").
///
/// # Errors
///
/// Returns [`BackendError`] for any of: deserialize failure (would-be schema
/// bug), CLI path not resolvable, CLI not executable, `--version` probe
/// failure (non-zero exit, timeout, or process spawn error), or `workspace_dir`
/// failing the existence/writability checks.
pub fn build(config: &Value) -> Result<Box<dyn Backend + Send + Sync>, BackendError> {
    let config: ClaudeBackendConfig = serde_json::from_value(config.clone()).map_err(|e| {
        // Schema validation in the registry has already accepted this value, so
        // hitting this branch is an internal bug (schema drift relative to the
        // typed struct). Surface it as Internal so the runner attributes the
        // failure correctly without obscuring its provenance.
        internal_err(format!("claude-sdk config deserialize bug: {e}"))
    })?;

    let cli_path = resolve_cli_path(&config)?;
    verify_cli_executable(&cli_path)?;
    let cli_version = probe_cli_version(&cli_path)?;
    verify_workspace_writable(&config.workspace_dir)?;

    Ok(Box::new(ClaudeBackend {
        config,
        cli_path,
        cli_version,
    }))
}

/// Resolve the `claude` CLI binary path: explicit override wins, otherwise PATH.
fn resolve_cli_path(config: &ClaudeBackendConfig) -> Result<PathBuf, BackendError> {
    if let Some(path) = &config.claude_cli_path {
        return Ok(path.clone());
    }
    which::which("claude").map_err(|e| internal_err(format!("claude CLI not found on PATH: {e}")))
}

/// Verify the resolved CLI path exists and (on Unix) has an executable bit set.
///
/// On Windows, executable status is decided by extension (PATHEXT) at spawn
/// time; existence here plus a successful spawn-and-exit in the version probe
/// are sufficient.
fn verify_cli_executable(path: &Path) -> Result<(), BackendError> {
    let metadata = std::fs::metadata(path).map_err(|e| {
        internal_err(format!(
            "claude CLI metadata check failed at {}: {e}",
            path.display()
        ))
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Any of owner/group/other exec bits is sufficient: the runner inherits
        // the service's uid/gid, and we don't have visibility into which class
        // the path belongs to without resolving the entire ACL chain. The
        // version probe below exercises a real spawn, which is the authoritative
        // check; this is the cheap pre-flight.
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(internal_err(format!(
                "claude CLI at {} is not executable",
                path.display()
            )));
        }
    }

    #[cfg(not(unix))]
    {
        // is_file() check is the closest portable analogue: spawn() handles the
        // PATHEXT semantics on Windows.
        if !metadata.is_file() {
            return Err(internal_err(format!(
                "claude CLI at {} is not a regular file",
                path.display()
            )));
        }
    }

    Ok(())
}

/// Run `<path> --version` with a hard 2-second timeout and capture stdout.
///
/// Why this is async-on-the-inside: `std::process::Command` has no native
/// timeout. Rather than reimplement the wait-with-timeout dance over a thread,
/// we use `tokio::process::Command` and `tokio::time::timeout`, then drive the
/// future from the current runtime via `Handle::current().block_on(...)`. The
/// factory's overall signature stays sync because [`crate::backend::registry::BoxedFactory`]
/// is sync; the binary's `#[tokio::main]` is what supplies the runtime.
fn probe_cli_version(path: &Path) -> Result<String, BackendError> {
    let owned_path = path.to_path_buf();
    let probe_path = owned_path.clone();
    let probe = async move { Command::new(&probe_path).args(["--version"]).output().await };

    let handle = tokio::runtime::Handle::try_current().map_err(|e| {
        internal_err(format!(
            "claude-sdk factory requires a tokio runtime context: {e}"
        ))
    })?;

    let output = match handle.block_on(timeout(VERSION_PROBE_TIMEOUT, probe)) {
        Ok(Ok(output)) => output,
        Ok(Err(io_err)) => {
            return Err(internal_err(format!(
                "claude CLI {} --version failed to spawn: {io_err}",
                owned_path.display()
            )));
        }
        Err(_elapsed) => {
            return Err(internal_err(format!(
                "claude CLI {} --version timed out after {}s",
                owned_path.display(),
                VERSION_PROBE_TIMEOUT.as_secs()
            )));
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let truncated = truncate_stderr(stderr.trim());
        return Err(internal_err(format!(
            "claude CLI {} --version returned non-zero exit ({}): {}",
            owned_path.display(),
            output.status,
            truncated
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.trim_end_matches(['\r', '\n']).trim().to_string())
}

/// Truncate stderr text to [`STDERR_CAPTURE_LIMIT`] bytes for log-friendly
/// diagnostics. The limit is a byte budget, not a char budget, so we walk to
/// the nearest char boundary at or below the limit to avoid breaking UTF-8.
fn truncate_stderr(s: &str) -> String {
    if s.len() <= STDERR_CAPTURE_LIMIT {
        return s.to_string();
    }
    let mut cut = STDERR_CAPTURE_LIMIT;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = String::with_capacity(cut + 4);
    out.push_str(&s[..cut]);
    out.push_str("...");
    out
}

/// Confirm `workspace_dir` exists, is a directory, and is writable.
///
/// Writability is established positively by writing a probe file rather than
/// reading the bits off `metadata.permissions()`: filesystem ACLs, mount
/// options, and `SELinux` rules can deny a write that the bits suggest is
/// allowed. A real write costs roughly nothing here and answers the question
/// authoritatively.
fn verify_workspace_writable(path: &Path) -> Result<(), BackendError> {
    let metadata = std::fs::metadata(path).map_err(|e| {
        internal_err(format!(
            "workspace_dir not accessible at {}: {e}",
            path.display()
        ))
    })?;

    if !metadata.is_dir() {
        return Err(internal_err(format!(
            "workspace_dir is not a directory: {}",
            path.display()
        )));
    }

    let probe_name = format!(
        ".commission-runner-write-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let probe_path = path.join(&probe_name);

    std::fs::write(&probe_path, b"x").map_err(|e| {
        internal_err(format!(
            "workspace_dir not writable: {}: {e}",
            path.display()
        ))
    })?;

    // Best-effort cleanup; if removal fails the probe file persists and the
    // operator can clean it up. The factory's job is answered the moment the
    // write succeeded.
    let _ = std::fs::remove_file(&probe_path);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::path::Path;

    use serde_json::json;
    use tempfile::tempdir;

    /// Drive `build` from inside an async test without nesting runtimes.
    ///
    /// `build` calls `Handle::current().block_on(...)` to drive the version
    /// probe. From a `#[tokio::test]` async fn, calling `block_on` on the same
    /// handle would deadlock (current-thread) or panic (multi-thread). Wrapping
    /// in `spawn_blocking` moves the sync call to the blocking pool, where the
    /// `Handle` is still live and `block_on` works.
    async fn build_in_blocking(cfg: Value) -> Result<(), BackendError> {
        tokio::task::spawn_blocking(move || build(&cfg).map(|_| ()))
            .await
            .expect("blocking task joins")
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, body).expect("write fake claude script");
        let mut perms = fs::metadata(path).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod 0755");
    }

    #[cfg(not(unix))]
    fn write_executable(path: &Path, body: &str) {
        // On non-unix platforms the test harness still creates a regular file.
        // The actual --version probe will fail without a real PE; we mark these
        // tests `#[cfg(unix)]` so they don't run on Windows.
        fs::write(path, body).expect("write fake claude script");
    }

    fn config_for(cli: &Path, workspace: &Path) -> Value {
        json!({
            "workspace_dir": workspace.to_string_lossy(),
            "claude_cli_path": cli.to_string_lossy(),
        })
    }

    // 1. Success: a fake `claude` script that prints a version and exits 0
    //    yields an Ok backend.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_succeeds_with_executable_cli_and_writable_workspace() {
        let tmp = tempdir().expect("tempdir");
        let workspace = tempdir().expect("workspace tempdir");

        let cli = tmp.path().join("claude");
        write_executable(
            &cli,
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then echo '1.2.3'; exit 0; fi\n\
             echo 'unexpected invocation' 1>&2; exit 2\n",
        );

        let cfg = config_for(&cli, workspace.path());
        build_in_blocking(cfg)
            .await
            .expect("build should succeed for executable CLI + writable workspace");
    }

    // 2. Failure: cli path does not exist.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_fails_when_cli_path_missing() {
        let tmp = tempdir().expect("tempdir");
        let workspace = tempdir().expect("workspace tempdir");

        let cli = tmp.path().join("does-not-exist-claude");
        let cfg = config_for(&cli, workspace.path());

        let err = build_in_blocking(cfg)
            .await
            .expect_err("missing CLI must fail");
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(
            err.message.contains("metadata check failed"),
            "expected metadata error, got: {}",
            err.message
        );
    }

    // 3. Failure: workspace_dir does not exist.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_fails_when_workspace_dir_missing() {
        let tmp = tempdir().expect("tempdir");

        let cli = tmp.path().join("claude");
        write_executable(
            &cli,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '1.2.3'; exit 0; fi\nexit 2\n",
        );

        let bogus_workspace = tmp.path().join("nope-not-a-real-dir");
        let cfg = config_for(&cli, &bogus_workspace);

        let err = build_in_blocking(cfg)
            .await
            .expect_err("missing workspace must fail");
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(
            err.message.contains("workspace_dir not accessible"),
            "expected workspace-not-accessible error, got: {}",
            err.message
        );
    }

    // 4. Failure: workspace_dir is a regular file, not a directory.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_fails_when_workspace_dir_is_a_file() {
        let tmp = tempdir().expect("tempdir");

        let cli = tmp.path().join("claude");
        write_executable(
            &cli,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '1.2.3'; exit 0; fi\nexit 2\n",
        );

        let workspace_file = tmp.path().join("workspace-but-actually-a-file");
        fs::write(&workspace_file, b"hi").expect("write file");

        let cfg = config_for(&cli, &workspace_file);

        let err = build_in_blocking(cfg)
            .await
            .expect_err("file-as-workspace must fail");
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(
            err.message.contains("not a directory"),
            "expected not-a-directory error, got: {}",
            err.message
        );
    }

    // 5. Failure: --version exits non-zero, stderr captured (truncated).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_fails_when_version_probe_returns_non_zero() {
        let tmp = tempdir().expect("tempdir");
        let workspace = tempdir().expect("workspace tempdir");

        let cli = tmp.path().join("claude");
        // Emit a long stderr to confirm truncation kicks in.
        let long_stderr = "x".repeat(STDERR_CAPTURE_LIMIT * 2);
        let body = format!("#!/bin/sh\necho '{long_stderr}' 1>&2\nexit 7\n");
        write_executable(&cli, &body);

        let cfg = config_for(&cli, workspace.path());
        let err = build_in_blocking(cfg)
            .await
            .expect_err("non-zero --version must fail");
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(
            err.message.contains("non-zero exit"),
            "expected non-zero-exit phrase, got: {}",
            err.message
        );
        assert!(
            err.message.contains("..."),
            "expected truncation marker for long stderr, got: {}",
            err.message
        );
        // Sanity: the stderr fragment is present but capped.
        assert!(
            err.message.len() < long_stderr.len() + 200,
            "message should be truncated, got length {}",
            err.message.len()
        );
    }

    // 6. Failure: --version hangs; the 2s timeout fires.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_fails_when_version_probe_hangs() {
        let tmp = tempdir().expect("tempdir");
        let workspace = tempdir().expect("workspace tempdir");

        let cli = tmp.path().join("claude");
        // Sleep for 5s — well beyond the 2s probe timeout.
        write_executable(&cli, "#!/bin/sh\nsleep 5\n");

        let cfg = config_for(&cli, workspace.path());

        let started = std::time::Instant::now();
        let err = build_in_blocking(cfg)
            .await
            .expect_err("hanging --version must fail");
        let elapsed = started.elapsed();

        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(
            err.message.contains("timed out"),
            "expected timeout phrase, got: {}",
            err.message
        );
        // The probe is bounded at 2s; allow a generous slack for CI noise.
        assert!(
            elapsed < Duration::from_secs(4),
            "expected timeout to fire near 2s, elapsed = {elapsed:?}"
        );
    }
}
