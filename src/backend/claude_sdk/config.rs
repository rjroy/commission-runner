//! Typed configuration for the `claude-sdk` backend, plus its JSON Schema.
//!
//! This module owns the operator-facing wire shape (REQ-CLAUDE-2, REQ-CLAUDE-5):
//! the `Deserialize` struct that the registry hands the factory, the JSON Schema
//! that gates that deserialization at config-load time, and the override-allowed
//! list (REQ-CLAUDE-7) the runner consults before merging per-intent frontmatter.
//!
//! The wire format here is `snake_case` throughout. The SDK's own
//! `PermissionMode` is `camelCase`; the boundary translation lives in the runner
//! module (a later phase) and is deliberately NOT a serde round-trip.

use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{json, Value};

/// Operator-supplied configuration for one `claude-sdk` backend instance.
///
/// `workspace_dir` is the only required field (REQ-CLAUDE-6); every other field
/// has a documented default. `deny_unknown_fields` mirrors the JSON Schema's
/// `additionalProperties: false` so a typo at the typed-deserialize layer surfaces
/// the same way as one caught earlier by the schema (REQ-CONFIG-6 spirit).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeBackendConfig {
    /// Working directory the agent operates against (REQ-CLAUDE-6).
    ///
    /// Mapped to the SDK's `cwd` option. The factory verifies it exists and is
    /// writable; the runner does not clean it between intents (REQ-CLAUDE-8).
    pub workspace_dir: PathBuf,

    /// System prompt forwarded to the agent. Override-allowed (REQ-CLAUDE-7).
    #[serde(default)]
    pub system_prompt: Option<String>,

    /// Model identifier. `None` lets the SDK pick the default. Override-allowed.
    #[serde(default)]
    pub model: Option<String>,

    /// Hard ceiling on agent turns. `None` lets the SDK use its own default.
    /// Override-allowed.
    #[serde(default)]
    pub max_turns: Option<u32>,

    /// Permission policy for tool use. Defaults to `PermissionMode::Default`.
    /// Override-allowed.
    #[serde(default = "default_permission_mode")]
    pub permission_mode: PermissionMode,

    /// Whitelist of tools the agent is allowed to invoke. `None` defers to the
    /// SDK's default (which is "all available"); an empty `Some(vec![])` means
    /// "no tools". Not override-allowed.
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,

    /// MCP server registration block. Treated as opaque JSON at this layer
    /// (REQ-CLAUDE-5); the runner deserializes into the SDK's typed structure
    /// at run-start.
    #[serde(default)]
    pub mcp_servers: Option<Value>,

    /// Optional explicit path to the `claude` CLI binary. When `None`, the
    /// factory locates it via `which` (REQ-CLAUDE-4).
    #[serde(default)]
    pub claude_cli_path: Option<PathBuf>,

    /// Cooperative cancellation grace, in seconds. When `None`, the runner
    /// derives a value from the global cancellation deadline minus a small
    /// reserve.
    #[serde(default)]
    pub cancellation_grace_secs: Option<u32>,
}

/// Permission policy values accepted on the wire. The `snake_case` wire
/// spelling is intentional; the SDK's own `PermissionMode` uses `camelCase`,
/// and translation happens at the runner boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// SDK default policy.
    Default,
    /// Auto-accept file edits proposed by the agent.
    AcceptEdits,
    /// Plan mode: agent describes actions without executing them.
    Plan,
    /// Disable permission prompts (operator opt-in only).
    BypassPermissions,
}

const fn default_permission_mode() -> PermissionMode {
    PermissionMode::Default
}

/// Field names per-intent frontmatter is allowed to override (REQ-CLAUDE-7).
///
/// The runner reads this slice via `BackendEntry::override_allowed` and uses it
/// to gate `apply_overrides`. Anything not on this list that appears in
/// frontmatter is dropped with a `warn` log.
pub const OVERRIDE_ALLOWED: &[&str] = &["system_prompt", "model", "max_turns", "permission_mode"];

/// JSON Schema (Draft 2020-12) for the `claude-sdk` backend config block.
///
/// The schema mirrors `ClaudeBackendConfig`'s wire shape one-for-one. It is the
/// authoritative gate at config-load time (plan 4 phase 3 calls
/// `BackendEntry::validate_config` BEFORE the factory ever runs); the typed
/// `deny_unknown_fields` deserialize is the secondary defence at factory-time.
#[must_use]
pub fn schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["workspace_dir"],
        "properties": {
            "workspace_dir": {
                "type": "string",
                "minLength": 1,
                "description": "Working directory the agent operates against (REQ-CLAUDE-6)."
            },
            "system_prompt": {
                "type": ["string", "null"],
                "description": "System prompt forwarded to the agent. Override-allowed."
            },
            "model": {
                "type": ["string", "null"],
                "description": "Model identifier; null defers to the SDK default. Override-allowed."
            },
            "max_turns": {
                "type": ["integer", "null"],
                "minimum": 1,
                "description": "Hard ceiling on agent turns. Override-allowed."
            },
            "permission_mode": {
                "type": "string",
                "enum": ["default", "accept_edits", "plan", "bypass_permissions"],
                "default": "default",
                "description": "Permission policy for tool use. Override-allowed."
            },
            "allowed_tools": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "Whitelist of tools the agent is allowed to invoke."
            },
            "mcp_servers": {
                "description": "Opaque MCP server registration; deserialized into the SDK's typed shape at run-start."
            },
            "claude_cli_path": {
                "type": ["string", "null"],
                "description": "Optional explicit path to the claude CLI binary."
            },
            "cancellation_grace_secs": {
                "type": ["integer", "null"],
                "minimum": 1,
                "description": "Cooperative cancellation grace in seconds; null derives from the global default."
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::compile;

    fn minimal_config() -> Value {
        json!({ "workspace_dir": "/tmp" })
    }

    // 1. Minimal config deserializes with all defaults populated (REQ-CLAUDE-6).
    #[test]
    fn minimal_config_uses_defaults() {
        let v = minimal_config();
        let cfg: ClaudeBackendConfig =
            serde_json::from_value(v).expect("minimal config deserializes");
        assert_eq!(cfg.workspace_dir, PathBuf::from("/tmp"));
        assert!(cfg.system_prompt.is_none());
        assert!(cfg.model.is_none());
        assert!(cfg.max_turns.is_none());
        assert_eq!(cfg.permission_mode, PermissionMode::Default);
        assert!(cfg.allowed_tools.is_none());
        assert!(cfg.mcp_servers.is_none());
        assert!(cfg.claude_cli_path.is_none());
        assert!(cfg.cancellation_grace_secs.is_none());
    }

    // 2. Schema rejects max_turns: 0 (must satisfy minimum: 1).
    #[test]
    fn schema_rejects_max_turns_zero() {
        let compiled = compile(&schema()).expect("schema compiles");
        let bad = json!({ "workspace_dir": "/tmp", "max_turns": 0 });
        let err = compiled
            .validate(&bad)
            .expect_err("max_turns: 0 must fail minimum: 1");
        assert!(
            err.errors.iter().any(|e| e.pointer == "/max_turns"),
            "expected error pointer at /max_turns, got: {:?}",
            err.errors
        );
    }

    // 3. Schema rejects unknown fields (additionalProperties: false).
    #[test]
    fn schema_rejects_unknown_field() {
        let compiled = compile(&schema()).expect("schema compiles");
        let bad = json!({ "workspace_dir": "/tmp", "totally_made_up": true });
        let err = compiled
            .validate(&bad)
            .expect_err("unknown field must fail additionalProperties: false");
        assert!(
            !err.errors.is_empty(),
            "expected at least one error for unknown field"
        );
    }

    // 4. PermissionMode round-trips via snake_case wire format.
    #[test]
    fn permission_mode_uses_snake_case_wire_format() {
        let cases = [
            ("default", PermissionMode::Default),
            ("accept_edits", PermissionMode::AcceptEdits),
            ("plan", PermissionMode::Plan),
            ("bypass_permissions", PermissionMode::BypassPermissions),
        ];
        for (wire, expected) in cases {
            let v = json!({ "workspace_dir": "/tmp", "permission_mode": wire });
            let cfg: ClaudeBackendConfig =
                serde_json::from_value(v).expect("permission_mode value deserializes");
            assert_eq!(cfg.permission_mode, expected, "wire={wire:?}");
        }
    }

    // 4b. Schema enforces snake_case enum values (camelCase rejected).
    #[test]
    fn schema_rejects_camelcase_permission_mode() {
        let compiled = compile(&schema()).expect("schema compiles");
        let bad = json!({ "workspace_dir": "/tmp", "permission_mode": "acceptEdits" });
        let err = compiled
            .validate(&bad)
            .expect_err("camelCase permission_mode must fail enum");
        assert!(
            err.errors.iter().any(|e| e.pointer == "/permission_mode"),
            "expected error at /permission_mode, got: {:?}",
            err.errors
        );
    }

    // 5. Schema compiles cleanly through our wrapper.
    #[test]
    fn schema_compiles_cleanly() {
        let compiled = compile(&schema()).expect("schema compiles");
        // Sanity: validate the minimal config we already use.
        compiled
            .validate(&minimal_config())
            .expect("minimal config validates");
    }

    // 6. Schema requires workspace_dir.
    #[test]
    fn schema_requires_workspace_dir() {
        let compiled = compile(&schema()).expect("schema compiles");
        let err = compiled
            .validate(&json!({}))
            .expect_err("missing workspace_dir must fail");
        assert!(
            !err.errors.is_empty(),
            "expected at least one error for missing required field"
        );
    }

    // 7. OVERRIDE_ALLOWED matches REQ-CLAUDE-7 exactly.
    #[test]
    fn override_allowed_matches_spec() {
        assert_eq!(
            OVERRIDE_ALLOWED,
            &["system_prompt", "model", "max_turns", "permission_mode"]
        );
    }
}
