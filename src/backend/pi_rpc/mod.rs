//! Pi RPC backend skeleton.
//!
//! Phase 1 provides configuration types and the module skeleton only.
//! Subsequent phases add error types, argument mapping, factory, and the
//! full `Backend` trait implementation.

pub mod config;
pub mod error; // added in Phase 2
pub mod factory; // added in Phase 4
pub mod mapper; // added in Phase 3
pub mod runner; // added in Phase 5

use std::path::PathBuf;

use crate::backend::{Registry, RegistryError};

pub use config::{schema as config_schema, PiRpcBackendConfig, OVERRIDE_ALLOWED};

/// A constructed pi-rpc backend instance.
///
/// Holds the resolved config, the verified path to the pi CLI binary, and
/// the CLI version string discovered at factory time.
pub struct PiBackend {
    /// Operator-supplied configuration for this backend instance.
    /// Carried for potential future use (e.g. per-run config inspection);
    /// not read by the v1 runner directly.
    #[allow(dead_code)]
    pub(super) config: PiRpcBackendConfig,
    /// Verified path to the `pi` CLI binary.
    pub(super) cli_path: PathBuf,
    /// Version string reported by the `pi` CLI at factory time.
    pub(super) cli_version: String,
}

/// Register the `pi-rpc` backend on `registry`.
///
/// Called once at service startup. The selector is fixed at `"pi-rpc"`.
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

    let entry = crate::backend::BackendEntry::new(factory, config_schema(), override_allowed)?;
    registry.register("pi-rpc", entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1. register succeeds against a fresh Registry and adds exactly one entry
    //    with the correct selector and override_allowed list.
    #[test]
    fn register_adds_one_entry() {
        let mut r = Registry::new();
        register(&mut r).expect("register should succeed");
        assert_eq!(r.len(), 1);
        let entry = r.lookup("pi-rpc").expect("selector registered");
        let allowed = entry.override_allowed();
        for name in OVERRIDE_ALLOWED {
            assert!(
                allowed.iter().any(|s| s == name),
                "override_allowed missing {name:?}"
            );
        }
        assert_eq!(
            allowed.len(),
            OVERRIDE_ALLOWED.len(),
            "override_allowed length mismatch"
        );
    }

    // 2. Registering the same selector twice surfaces DuplicateSelector.
    #[test]
    fn register_twice_fails_with_duplicate() {
        let mut r = Registry::new();
        register(&mut r).expect("first register");
        let err = register(&mut r).expect_err("second register should fail");
        match err {
            RegistryError::DuplicateSelector { selector } => {
                assert_eq!(selector, "pi-rpc");
            }
            other => panic!("expected DuplicateSelector, got {other:?}"),
        }
    }

    // 3. An empty resolved_config (missing required `working_dir`) surfaces as
    //    Internal at the resolved_config deserialize step, before any subprocess
    //    is spawned. This guards the typed-config boundary in the runner.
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
        let cli = cli_dir.path().join("pi");
        std::fs::write(
            &cli,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '0.0.0-test'; exit 0; fi\nexit 2\n",
        )
        .expect("write fake pi script");
        let mut perms = std::fs::metadata(&cli).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&cli, perms).expect("chmod");

        let mut r = Registry::new();
        register(&mut r).expect("register");

        let cfg = serde_json::json!({
            "working_dir": workspace.path().to_string_lossy(),
            "pi_cli_path": cli.to_string_lossy(),
        });

        let backend = tokio::task::spawn_blocking(move || r.build("pi-rpc", &cfg))
            .await
            .expect("blocking joins")
            .expect("schema-valid build with fake CLI");

        let intent = ResolvedIntent {
            intent_id: 1,
            dir_name: "test".into(),
            body: "hello".into(),
            frontmatter: serde_json::json!({}),
            // Deliberately invalid: resolved_config is missing required
            // fields, which the typed deserialize at the lifecycle boundary catches.
            resolved_config: serde_json::json!({}),
            workspace_dir: tempdir.path().to_path_buf(),
            cancellation_deadline: Duration::from_secs(1),
        };
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let err = backend
            .run(&intent, CancellationToken::new(), sink)
            .await
            .expect_err("missing working_dir must error");
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(
            err.message.contains("resolved_config deserialize"),
            "expected resolved_config marker, got: {}",
            err.message
        );
    }
}
