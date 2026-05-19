//! Typed configuration for the `pi-rpc` backend, plus its JSON Schema.
//!
//! This module owns the operator-facing wire shape: the `Deserialize` struct
//! the registry hands the factory, the JSON Schema that gates deserialization
//! at config-load time, and the override-allowed list the runner consults
//! before merging per-intent frontmatter.
//!
//! Wire format is `snake_case` throughout. The `ThinkingLevel` enum maps to
//! the pi CLI's own `--thinking` flag values at the runner boundary (a later
//! phase); that translation is NOT a serde round-trip.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Operator-supplied configuration for one `pi-rpc` backend instance.
///
/// `working_dir` is the only required field; every other field has a
/// documented default. `deny_unknown_fields` mirrors the JSON Schema's
/// `additionalProperties: false` so a typo at the typed-deserialize layer
/// surfaces the same way as one caught earlier by the schema.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PiRpcBackendConfig {
    /// Working directory the agent operates against.
    ///
    /// Mapped to the pi CLI's working directory. Required; no default.
    pub working_dir: PathBuf,

    /// Model identifier. `None` lets the pi CLI pick its default.
    /// Override-allowed.
    #[serde(default)]
    pub model: Option<String>,

    /// Provider identifier. `None` defers to the pi CLI default.
    /// Override-allowed.
    #[serde(default)]
    pub provider: Option<String>,

    /// System prompt forwarded to the agent. Override-allowed.
    #[serde(default)]
    pub system_prompt: Option<String>,

    /// Additional system prompt appended after the primary. Override-allowed.
    #[serde(default)]
    pub append_system_prompt: Option<String>,

    /// Thinking depth requested from the model. Override-allowed.
    #[serde(default)]
    pub thinking: Option<ThinkingLevel>,

    /// Whitelist of tools the agent is allowed to invoke. `None` defers to
    /// the pi CLI's default (all available); `Some(vec![])` means no tools.
    /// Not override-allowed.
    #[serde(default)]
    pub tools: Option<Vec<String>>,

    /// When `true`, the pi CLI is invoked without loading context files.
    /// Defaults to `false`.
    #[serde(default)]
    pub no_context_files: bool,

    /// Optional explicit path to the `pi` CLI binary. When `None`, the
    /// factory locates it via `which`.
    #[serde(default)]
    pub pi_cli_path: Option<PathBuf>,

    /// Cooperative cancellation grace, in seconds. When `None`, the runner
    /// derives a value from the global cancellation deadline minus a small
    /// reserve.
    #[serde(default)]
    pub cancellation_grace_secs: Option<u32>,
}

/// Thinking depth requested from the model on the wire.
///
/// Maps to the pi CLI's `--thinking` flag values. The `snake_case` wire
/// spelling matches the CLI's own vocabulary; translation from these values to
/// the CLI flag string happens at the runner boundary.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingLevel {
    /// No extended thinking.
    Off,
    /// Minimal extended thinking budget.
    Minimal,
    /// Low extended thinking budget.
    Low,
    /// Medium extended thinking budget.
    Medium,
    /// High extended thinking budget.
    High,
    /// Extra-high extended thinking budget.
    Xhigh,
}

/// Field names per-intent frontmatter is allowed to override.
///
/// The runner reads this slice via `BackendEntry::override_allowed` and uses
/// it to gate `apply_overrides`. Anything not on this list that appears in
/// frontmatter is dropped with a `warn` log.
pub const OVERRIDE_ALLOWED: &[&str] = &[
    "system_prompt",
    "append_system_prompt",
    "model",
    "provider",
    "thinking",
];

/// JSON Schema (Draft 07) for the `pi-rpc` backend config block.
///
/// Mirrors `PiRpcBackendConfig`'s wire shape one-for-one. This is the
/// authoritative gate at config-load time; the typed `deny_unknown_fields`
/// deserialize is the secondary defence at factory-time.
#[must_use]
pub fn schema() -> Value {
    json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "additionalProperties": false,
        "required": ["working_dir"],
        "properties": {
            "working_dir": {
                "type": "string",
                "minLength": 1,
                "description": "Working directory the agent operates against. Required."
            },
            "model": {
                "type": ["string", "null"],
                "description": "Model identifier; null defers to the pi CLI default. Override-allowed."
            },
            "provider": {
                "type": ["string", "null"],
                "description": "Provider identifier; null defers to the pi CLI default. Override-allowed."
            },
            "system_prompt": {
                "type": ["string", "null"],
                "description": "System prompt forwarded to the agent. Override-allowed."
            },
            "append_system_prompt": {
                "type": ["string", "null"],
                "description": "Additional system prompt appended after the primary. Override-allowed."
            },
            "thinking": {
                "oneOf": [
                    {
                        "type": "string",
                        "enum": ["off", "minimal", "low", "medium", "high", "xhigh"],
                        "description": "Thinking depth: off, minimal, low, medium, high, or xhigh."
                    },
                    { "type": "null" }
                ],
                "description": "Thinking depth requested from the model. Override-allowed."
            },
            "tools": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "Whitelist of tools the agent is allowed to invoke; null defers to the pi CLI default."
            },
            "no_context_files": {
                "type": "boolean",
                "default": false,
                "description": "When true, the pi CLI is invoked without loading context files."
            },
            "pi_cli_path": {
                "type": ["string", "null"],
                "description": "Optional explicit path to the pi CLI binary; null locates it via which."
            },
            "cancellation_grace_secs": {
                "type": ["integer", "null"],
                "description": "Cooperative cancellation grace in seconds; null derives from the global default."
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1. Minimal config deserializes with all optional fields absent.
    #[test]
    fn minimal_config_deserializes() {
        let cfg: PiRpcBackendConfig = serde_json::from_str(r#"{"working_dir": "/tmp/test"}"#)
            .expect("minimal config deserializes");
        assert_eq!(cfg.working_dir, PathBuf::from("/tmp/test"));
        assert!(!cfg.no_context_files);
        assert!(cfg.model.is_none());
        assert!(cfg.provider.is_none());
        assert!(cfg.system_prompt.is_none());
        assert!(cfg.append_system_prompt.is_none());
        assert!(cfg.thinking.is_none());
        assert!(cfg.tools.is_none());
        assert!(cfg.pi_cli_path.is_none());
        assert!(cfg.cancellation_grace_secs.is_none());
    }

    // 2. deny_unknown_fields rejects unrecognised keys.
    #[test]
    fn schema_rejects_unknown_fields() {
        let result =
            serde_json::from_str::<PiRpcBackendConfig>(r#"{"working_dir": "/tmp", "bogus": 1}"#);
        assert!(
            result.is_err(),
            "unknown field must fail deny_unknown_fields"
        );
    }

    // 3. Invalid ThinkingLevel value fails to deserialize.
    #[test]
    fn schema_rejects_invalid_thinking() {
        let result = serde_json::from_str::<PiRpcBackendConfig>(
            r#"{"working_dir": "/tmp", "thinking": "bogus"}"#,
        );
        assert!(
            result.is_err(),
            "unrecognised thinking value must fail deserialization"
        );
    }

    // 4. OVERRIDE_ALLOWED contains exactly the five spec-mandated field names.
    #[test]
    fn override_allowed_matches_spec() {
        let expected = [
            "system_prompt",
            "append_system_prompt",
            "model",
            "provider",
            "thinking",
        ];
        // Order-independent membership check.
        assert_eq!(
            OVERRIDE_ALLOWED.len(),
            expected.len(),
            "OVERRIDE_ALLOWED length mismatch"
        );
        for name in &expected {
            assert!(
                OVERRIDE_ALLOWED.contains(name),
                "OVERRIDE_ALLOWED missing {name:?}"
            );
        }
    }

    // 5. no_context_files defaults to false when omitted.
    #[test]
    fn no_context_files_defaults_false() {
        let cfg: PiRpcBackendConfig =
            serde_json::from_str(r#"{"working_dir": "/tmp"}"#).expect("deserializes");
        assert!(!cfg.no_context_files);
    }

    // 6. ThinkingLevel variants serialize to the exact wire strings the pi CLI expects.
    #[test]
    fn thinking_level_wire_values() {
        assert_eq!(
            serde_json::to_string(&ThinkingLevel::Off).unwrap(),
            r#""off""#
        );
        assert_eq!(
            serde_json::to_string(&ThinkingLevel::Minimal).unwrap(),
            r#""minimal""#
        );
        assert_eq!(
            serde_json::to_string(&ThinkingLevel::Low).unwrap(),
            r#""low""#
        );
        assert_eq!(
            serde_json::to_string(&ThinkingLevel::Medium).unwrap(),
            r#""medium""#
        );
        assert_eq!(
            serde_json::to_string(&ThinkingLevel::High).unwrap(),
            r#""high""#
        );
        assert_eq!(
            serde_json::to_string(&ThinkingLevel::Xhigh).unwrap(),
            r#""xhigh""#
        );
    }
}
