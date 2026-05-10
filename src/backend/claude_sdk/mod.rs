//! The `claude-sdk` selector backend (REQ-CLAUDE-1).
//!
//! Wraps `claude-agent-sdk-rs` so the runner can dispatch intents to the Claude
//! agent CLI as a backend. The submodules split up by concern: [`config`] for
//! the typed config block and its JSON Schema, [`factory`] for the CLI probe,
//! [`runner`] for the per-intent lifecycle, [`mapper`] for SDK-message-to-turn
//! translation, and [`error`] for classification + secret redaction.
//!
//! ## Hard-abort cleanup caveat (REQ-CLAUDE-14a)
//!
//! When the runner enforces the global cancellation deadline by aborting the
//! task at its current await point, `Drop` on internal SDK clients MAY not run.
//! The launched `claude` subprocess can be left orphaned in that case. Operators
//! observing such processes should reap them via OS tools. Backend code is
//! structured so that `interrupt()` reliably finishes within the configured
//! grace; the hard-abort path is the safety net, not the primary teardown.

pub mod config;
pub mod error;
pub mod factory;
pub mod mapper;
pub mod runner;

use std::path::PathBuf;

use crate::backend::{BackendEntry, Registry, RegistryError};

pub use config::{schema as config_schema, ClaudeBackendConfig, PermissionMode, OVERRIDE_ALLOWED};

/// One backend instance per intent directory (REQ-BACKEND-16, REQ-CLAUDE-11).
///
/// The instance carries operator-supplied config plus the resolved CLI binary
/// metadata captured at factory time. It does NOT hold a `ClaudeClient`: per
/// REQ-CLAUDE-11 the client is built per-`run` and dropped at end-of-run, so no
/// per-run state lives on the struct itself. The `Backend` impl lives in
/// [`runner`].
pub struct ClaudeBackend {
    /// Operator-supplied configuration after schema validation.
    pub config: ClaudeBackendConfig,
    /// Resolved path to the `claude` CLI binary, captured by the factory
    /// (REQ-CLAUDE-4).
    pub cli_path: PathBuf,
    /// CLI version string, captured by the factory's `--version` probe. Logged
    /// at backend start (REQ-CLAUDE-17).
    pub cli_version: String,
}

/// Register the `claude-sdk` backend on `registry`.
///
/// Called once at service startup by `Registry::default_with_backends`
/// (REQ-BACKEND-12). The selector is fixed at `"claude-sdk"` (REQ-CLAUDE-1).
/// The factory wired here is the real CLI-probe factory ([`factory::build`]);
/// it must run inside a tokio runtime, which the binary's `#[tokio::main]`
/// supplies.
///
/// # Errors
///
/// Propagates any [`RegistryError`] from the underlying register call: the
/// schema failing to compile, the selector being malformed, or the selector
/// already being registered.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
    let factory: crate::backend::registry::BoxedFactory = Box::new(factory::build);

    let override_allowed: Vec<String> = OVERRIDE_ALLOWED.iter().map(|s| (*s).to_owned()).collect();

    let entry = BackendEntry::new(factory, config_schema(), override_allowed)?;
    registry.register("claude-sdk", entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1. register succeeds against a fresh Registry and adds exactly one entry.
    #[test]
    fn register_adds_one_entry() {
        let mut r = Registry::new();
        register(&mut r).expect("register should succeed");
        assert_eq!(r.len(), 1);
        let entry = r.lookup("claude-sdk").expect("selector registered");
        assert_eq!(
            entry.override_allowed(),
            &[
                "system_prompt".to_string(),
                "model".to_string(),
                "max_turns".to_string(),
                "permission_mode".to_string()
            ]
        );
    }

    // 2. Registering twice on the same registry surfaces DuplicateSelector.
    #[test]
    fn register_twice_fails_with_duplicate() {
        let mut r = Registry::new();
        register(&mut r).expect("first register");
        let err = register(&mut r).expect_err("second register should fail");
        match err {
            RegistryError::DuplicateSelector { selector } => {
                assert_eq!(selector, "claude-sdk");
            }
            other => panic!("expected DuplicateSelector, got {other:?}"),
        }
    }

    // 3. An empty resolved_config (missing required `workspace_dir`) surfaces
    //    as Internal at the resolved_config deserialize step, BEFORE any SDK
    //    call. This guards the lifecycle's typed-config boundary: the runner
    //    is responsible for resolving a valid backend_config + override merge,
    //    and the backend trusts that contract.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_with_invalid_resolved_config_returns_internal() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        use tempfile::tempdir;
        use tokio_util::sync::CancellationToken;

        use crate::backend::{BackendErrorCode, ResolvedIntent, TurnSink};

        let cli_dir = tempdir().expect("cli tempdir");
        let workspace = tempdir().expect("workspace tempdir");
        let cli = cli_dir.path().join("claude");
        std::fs::write(
            &cli,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '0.0.0-test'; exit 0; fi\nexit 2\n",
        )
        .expect("write cli");
        let mut perms = std::fs::metadata(&cli).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&cli, perms).expect("chmod");

        let mut r = Registry::new();
        register(&mut r).expect("register");

        let cfg = serde_json::json!({
            "workspace_dir": workspace.path().to_string_lossy(),
            "claude_cli_path": cli.to_string_lossy(),
        });

        let backend = tokio::task::spawn_blocking(move || r.build("claude-sdk", &cfg))
            .await
            .expect("blocking joins")
            .expect("schema-valid build with fake CLI");

        let intent = ResolvedIntent {
            intent_id: 1,
            dir_name: "test".into(),
            body: "hello".into(),
            frontmatter: serde_json::json!({}),
            // Deliberately invalid: resolved_config is missing workspace_dir,
            // which the typed deserialize at the lifecycle boundary catches.
            resolved_config: serde_json::json!({}),
            cancellation_deadline: Duration::from_secs(1),
        };
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let err = backend
            .run(&intent, CancellationToken::new(), sink)
            .await
            .expect_err("missing workspace_dir must error");
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(
            err.message.contains("resolved_config deserialize"),
            "expected resolved_config marker, got: {}",
            err.message
        );
    }
}
