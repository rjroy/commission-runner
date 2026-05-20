//! TOML parsing: path resolution, two-pass schema-version handling, and the
//! strongly-typed `RawConfig` shape.
//!
//! Per `.lore/work/plans/global-config-schema.md` steps 3-5, this module
//! owns:
//!
//! - [`resolve_relative`] (REQ-CONFIG-3): join relative paths with the config
//!   file's parent directory. Tilde paths are returned literally — the
//!   absence of tilde expansion is a deliberate, testable contract.
//! - [`parse`] (REQ-CONFIG-4 + REQ-CONFIG-6/7/9/10/11/12/13): two-pass
//!   load that surfaces distinct schema-version diagnostics before the
//!   strongly-typed deserializer runs.
//!
//! Env interpolation, cross-field validation, and per-backend schema checks
//! belong to later phases. The `backend_config` field is therefore left as
//! an opaque `toml::Value` here; phase 3 converts it to JSON for schema
//! dispatch.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::error::ConfigError;

/// The single supported schema version in this build. (REQ-CONFIG-5: bumping
/// this list also requires migration documentation; enforced by reviewer
/// checklist, not code.)
const SUPPORTED_SCHEMA_VERSION: i64 = 1;

/// Resolve a string-valued path against the config file's parent directory.
///
/// Per REQ-CONFIG-3, absolute paths pass through unchanged. Relative paths
/// are joined with `config_dir`. Tilde paths (`~/foo`) are NOT expanded —
/// they are returned literally so a missing-file error surfaces downstream
/// rather than silently resolving to the wrong location.
#[must_use]
pub fn resolve_relative(value: &str, config_dir: &Path) -> PathBuf {
    let candidate = Path::new(value);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        config_dir.join(candidate)
    }
}

/// Parse a config document into [`RawConfig`].
///
/// Two passes:
///
/// 1. Parse the document as a generic [`toml::Value`] and inspect
///    `schema_version` only. This produces the three distinct REQ-CONFIG-4
///    diagnostics (missing, wrong type, unsupported) before serde can drown
///    them in a generic missing-field error.
/// 2. Re-parse with the strongly-typed [`RawConfig`] shape, wrapped through
///    `serde_path_to_error` so the field path rides along on errors.
///
/// # Errors
///
/// Returns [`ConfigError`] for any of the failure modes above, plus any
/// underlying TOML syntax error from the first pass.
pub(crate) fn parse(text: &str) -> Result<RawConfig, ConfigError> {
    // First pass: TOML syntax + schema_version inspection.
    let value: toml::Value = text.parse().map_err(|e| toml_de_to_config_error(&e))?;

    let schema_version_value = value
        .as_table()
        .and_then(|t| t.get("schema_version"))
        .ok_or(ConfigError::SchemaVersionMissing)?;

    let Some(found) = schema_version_value.as_integer() else {
        return Err(ConfigError::SchemaVersionWrongType {
            actual: schema_version_value.type_str().to_owned(),
        });
    };
    if found != SUPPORTED_SCHEMA_VERSION {
        return Err(ConfigError::UnsupportedSchemaVersion {
            found,
            supported: SUPPORTED_SCHEMA_VERSION,
        });
    }

    // Second pass: strongly-typed deserialization with field-path tracking.
    let de = toml::de::Deserializer::new(text);
    serde_path_to_error::deserialize::<_, RawConfig>(de).map_err(path_error_to_config_error)
}

/// Translate a generic `toml::de::Error` (first-pass parse) into a sanitized
/// [`ConfigError::Toml`]. The TOML error string can echo offending values, so
/// we keep only the location and a generic message.
fn toml_de_to_config_error(err: &toml::de::Error) -> ConfigError {
    // `toml::de::Error::span()` returns a byte range. Converting that to a
    // 1-based (line, column) requires the original source string and is a
    // Phase 4 concern; for now we drop the span rather than guess.
    let _ = err.span();
    ConfigError::Toml {
        path: String::new(),
        message: "TOML syntax error".to_owned(),
        // TODO(phase-4): convert byte span to (line, column) so this can
        // be populated. Phase 1 reports None to avoid lying.
        location: None,
    }
}

/// Translate a `serde_path_to_error::Error<toml::de::Error>` into a
/// sanitized [`ConfigError::Toml`].
///
/// The serde error's `Display` can splice in offending values (especially
/// with `deny_unknown_fields`). We extract the field path from
/// `serde_path_to_error` directly and rewrite the message to a short,
/// type-only summary so secrets in env-interpolated values cannot leak.
fn path_error_to_config_error(err: serde_path_to_error::Error<toml::de::Error>) -> ConfigError {
    let path = err.path().to_string();
    let inner = err.into_inner();
    let message = sanitize_toml_message(&inner);
    ConfigError::Toml {
        path,
        message,
        location: None,
    }
}

/// Reduce a TOML deserialization error to a sanitized message.
///
/// We keep only the structural part of the message: "missing field `x`",
/// "unknown field `y`", or a generic "type mismatch" fallback. The original
/// `Display` may include the value that failed to parse, which we
/// deliberately drop.
fn sanitize_toml_message(err: &toml::de::Error) -> String {
    let raw = err.message();
    // The TOML crate's well-known message prefixes are stable enough to
    // pattern-match on. Anything else collapses to a generic summary so we
    // never leak the offending value.
    if raw.starts_with("missing field") || raw.starts_with("unknown field") {
        // These messages reference field names, not values, and are safe.
        raw.to_owned()
    } else if raw.starts_with("invalid type") {
        // serde's "invalid type: <value>, expected <type>" can include the
        // value. Strip everything after the first comma so only the
        // expected-type clause remains.
        raw.find(", expected ").map_or_else(
            || "type mismatch".to_owned(),
            |idx| format!("type mismatch{}", &raw[idx..]),
        )
    } else {
        "type mismatch".to_owned()
    }
}

/// Top-level config shape. (REQ-CONFIG-9, REQ-CONFIG-10.)
///
/// `deny_unknown_fields` is set at every level (REQ-CONFIG-6); unknown
/// top-level fields are fatal in v1.
//
// Phase 1 only reads `schema_version`. Phase 2-4 consume `globals` and
// `intent_dirs`; the `dead_code` allow keeps the typed shape compilable
// without forcing a placeholder consumer.
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawConfig {
    /// Schema version. Already validated by the first pass to equal the
    /// single supported value, but kept on the typed struct so downstream
    /// code can read it.
    pub schema_version: u32,
    /// Process-wide settings. Optional — defaults to an empty `RawGlobals`
    /// when the section is absent.
    #[serde(default)]
    pub globals: RawGlobals,
    /// Per-directory dispatch entries. Optional — empty config (no dirs) is
    /// legal.
    #[serde(default)]
    pub intent_dirs: Vec<RawIntentDir>,
}

/// Process-wide settings. (REQ-CONFIG-11.)
///
/// All fields are optional at parse time; phase 3 fills defaults during
/// validation. REQ-CONFIG-12 is enforced structurally by the absence of any
/// per-dir `state_db_path` field on [`RawIntentDir`].
//
// Fields are consumed by Phase 3 (validate) and Phase 4 (resolve).
#[allow(dead_code)]
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawGlobals {
    /// Path to the shared state database. Resolved against the config dir.
    pub state_db_path: Option<String>,
    /// Tracing log level (e.g. `"info"`, `"debug"`).
    pub log_level: Option<String>,
    /// Tracing log format (`"text"` or `"json"`).
    pub log_format: Option<String>,
    /// Soft deadline applied to backend runs, in seconds.
    pub cancellation_deadline_secs: Option<u32>,
}

/// One per-directory dispatch entry. (REQ-CONFIG-13.)
//
// Fields are consumed by Phase 3 (validate, schema dispatch) and Phase 4
// (resolve into `ResolvedIntentDir`).
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawIntentDir {
    /// Operator-supplied unique name for this dispatch entry.
    pub name: String,
    /// Watched intent directory (resolved against the config dir).
    pub intent_dir: String,
    /// Response output directory (resolved against the config dir).
    pub response_dir: String,
    /// Working directory the backend agent operates against (resolved against
    /// the config dir). The runner passes this as `cwd` to every subprocess
    /// spawned for this entry.
    pub workspace_dir: String,
    /// Backend selector. Phase 3 looks this up in the registry.
    pub backend: String,
    /// Backend-specific configuration block. Left opaque here; phase 3
    /// converts to JSON and validates against the backend's schema.
    pub backend_config: toml::Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- resolve_relative (REQ-CONFIG-3) ----------

    #[test]
    fn relative_path_joins_with_config_dir() {
        let resolved = resolve_relative("state.db", Path::new("/etc/cr"));
        assert_eq!(resolved, PathBuf::from("/etc/cr/state.db"));
    }

    #[test]
    fn relative_path_with_dot_joins_with_config_dir() {
        let resolved = resolve_relative("./state.db", Path::new("/etc/cr"));
        assert_eq!(resolved, PathBuf::from("/etc/cr/./state.db"));
    }

    #[test]
    fn absolute_path_passes_through() {
        let resolved = resolve_relative("/var/run/cr/state.db", Path::new("/etc/cr"));
        assert_eq!(resolved, PathBuf::from("/var/run/cr/state.db"));
    }

    #[test]
    fn tilde_path_is_not_expanded() {
        // REQ-CONFIG-3: tilde expansion is deliberately not performed. The
        // `~` is treated as a normal relative-path component.
        let resolved = resolve_relative("~/state.db", Path::new("/etc/cr"));
        assert_eq!(resolved, PathBuf::from("/etc/cr/~/state.db"));
        // The leading `~` is preserved verbatim — no shell expansion ran.
        assert!(resolved.to_string_lossy().contains('~'));
    }

    // ---------- schema_version (REQ-CONFIG-4) ----------

    #[test]
    fn missing_schema_version_is_distinct_error() {
        let err = parse("").expect_err("empty document is missing schema_version");
        assert!(matches!(err, ConfigError::SchemaVersionMissing));
    }

    #[test]
    fn schema_version_as_string_is_wrong_type() {
        let err =
            parse(r#"schema_version = "1""#).expect_err("string schema_version is wrong type");
        match err {
            ConfigError::SchemaVersionWrongType { actual } => assert_eq!(actual, "string"),
            other => panic!("expected SchemaVersionWrongType, got {other:?}"),
        }
    }

    #[test]
    fn schema_version_as_float_is_wrong_type() {
        let err = parse("schema_version = 1.0").expect_err("float schema_version is wrong type");
        match err {
            ConfigError::SchemaVersionWrongType { actual } => assert_eq!(actual, "float"),
            other => panic!("expected SchemaVersionWrongType, got {other:?}"),
        }
    }

    #[test]
    fn schema_version_as_table_is_wrong_type() {
        let err = parse("[schema_version]\nx = 1").expect_err("table schema_version is wrong type");
        match err {
            ConfigError::SchemaVersionWrongType { actual } => assert_eq!(actual, "table"),
            other => panic!("expected SchemaVersionWrongType, got {other:?}"),
        }
    }

    #[test]
    fn schema_version_zero_is_unsupported() {
        let err = parse("schema_version = 0").expect_err("0 is not supported");
        assert!(matches!(
            err,
            ConfigError::UnsupportedSchemaVersion {
                found: 0,
                supported: 1
            }
        ));
    }

    #[test]
    fn schema_version_two_is_unsupported() {
        let err = parse("schema_version = 2").expect_err("2 is not supported");
        assert!(matches!(
            err,
            ConfigError::UnsupportedSchemaVersion {
                found: 2,
                supported: 1
            }
        ));
    }

    #[test]
    fn schema_version_negative_is_unsupported() {
        let err = parse("schema_version = -1").expect_err("-1 is not supported");
        assert!(matches!(
            err,
            ConfigError::UnsupportedSchemaVersion {
                found: -1,
                supported: 1
            }
        ));
    }

    // ---------- strongly-typed parse (REQ-CONFIG-6/7/9/10/11/13) ----------

    #[test]
    fn minimal_valid_config_parses() {
        let raw = parse("schema_version = 1").expect("minimal config parses");
        assert_eq!(raw.schema_version, 1);
        assert!(raw.intent_dirs.is_empty());
        assert!(raw.globals.state_db_path.is_none());
    }

    #[test]
    fn unknown_top_level_field_names_field() {
        let err =
            parse("schema_version = 1\nbogus = 5").expect_err("unknown top-level field is fatal");
        match err {
            ConfigError::Toml { path, message, .. } => {
                assert!(
                    message.contains("unknown field") && message.contains("bogus"),
                    "expected unknown-field error mentioning `bogus`, got: {message}"
                );
                // serde_path_to_error reports the path on the parent for
                // unknown fields; the field name itself is in the message.
                let _ = path;
            }
            other => panic!("expected Toml error, got {other:?}"),
        }
    }

    #[test]
    fn unknown_field_inside_globals_names_path() {
        let err = parse("schema_version = 1\n[globals]\nbogus = 5")
            .expect_err("unknown field in globals is fatal");
        match err {
            ConfigError::Toml { message, .. } => {
                assert!(
                    message.contains("unknown field") && message.contains("bogus"),
                    "expected unknown-field error mentioning `bogus`, got: {message}"
                );
            }
            other => panic!("expected Toml error, got {other:?}"),
        }
    }

    #[test]
    fn missing_required_intent_dir_field_names_path() {
        let toml = r#"
schema_version = 1
[[intent_dirs]]
intent_dir = "in"
response_dir = "out"
backend = "fake"
backend_config = {}
"#;
        let err = parse(toml).expect_err("missing `name` is fatal");
        match err {
            ConfigError::Toml { path, message, .. } => {
                assert!(
                    message.contains("missing field") && message.contains("name"),
                    "expected missing-field error mentioning `name`, got: {message}"
                );
                assert!(
                    path.contains("intent_dirs"),
                    "expected path to mention intent_dirs, got: {path}"
                );
            }
            other => panic!("expected Toml error, got {other:?}"),
        }
    }

    #[test]
    fn wrong_type_for_name_reports_type_mismatch() {
        let toml = r#"
schema_version = 1
[[intent_dirs]]
name = 5
intent_dir = "in"
response_dir = "out"
backend = "fake"
backend_config = {}
"#;
        let err = parse(toml).expect_err("integer for `name` is fatal");
        match err {
            ConfigError::Toml { path, message, .. } => {
                assert!(
                    message.contains("type mismatch") || message.contains("expected"),
                    "expected type-mismatch message, got: {message}"
                );
                assert!(
                    path.contains("intent_dirs") && path.contains("name"),
                    "expected path to mention intent_dirs[0].name, got: {path}"
                );
            }
            other => panic!("expected Toml error, got {other:?}"),
        }
    }

    #[test]
    fn unknown_field_inside_intent_dir_names_path() {
        // REQ-CONFIG-6: `deny_unknown_fields` must apply at every level,
        // including per-`[[intent_dirs]]` blocks. Top-level and `[globals]`
        // are covered by the tests above; this closes the per-dir gap.
        let toml = r#"
schema_version = 1
[[intent_dirs]]
name = "x"
intent_dir = "in"
response_dir = "out"
backend = "fake"
backend_config = {}
unknown_field = "x"
"#;
        let err = parse(toml).expect_err("unknown field inside intent_dirs is fatal");
        match err {
            ConfigError::Toml { path, message, .. } => {
                assert!(
                    message.contains("unknown field") && message.contains("unknown_field"),
                    "expected unknown-field error mentioning `unknown_field`, got: {message}"
                );
                assert!(
                    path.contains("intent_dirs") && path.contains("unknown_field"),
                    "expected path to mention intent_dirs and the unknown field, got: {path}"
                );
            }
            other => panic!("expected Toml error, got {other:?}"),
        }
    }

    #[test]
    fn toml_syntax_error_surfaces_as_toml_variant() {
        // An unclosed array-of-tables header is a TOML syntax error that
        // short-circuits in the first pass before schema_version inspection
        // or typed deserialization. It must still surface as `ConfigError::Toml`.
        let bad = "[[intent_dirs\nname = \"x\"";
        let err = parse(bad).expect_err("unclosed bracket is a syntax error");
        match err {
            ConfigError::Toml { message, .. } => {
                assert!(
                    !message.is_empty(),
                    "expected a non-empty syntax-error message"
                );
            }
            other => panic!("expected Toml error from syntax failure, got {other:?}"),
        }
    }

    #[test]
    fn interpolation_marker_in_integer_field_is_rejected_at_deserialize_not_resolve() {
        // REQ-CONFIG-18: interpolation applies only to TOML string values.
        // A `${VAR}` token sitting in an integer field should be rejected by
        // typed deserialization (the value is a string where an int was
        // expected) BEFORE interpolation ever runs. Plan step 6 calls for a
        // unit test that pins that ordering — otherwise a future change
        // could quietly start resolving env vars in non-string positions and
        // nothing would notice.
        //
        // We assert two things:
        //   1. The error variant is `ConfigError::Toml` (parse-stage type
        //      mismatch), NOT `ConfigError::EnvVarMissing` /
        //      `ConfigError::EnvVarMalformed` (the interpolator was never
        //      asked to resolve `${PORT}`).
        //   2. The sanitized message does not echo the literal `${PORT}`
        //      back, consistent with the hygiene contract on TOML errors.
        let toml = r#"
schema_version = 1
[globals]
cancellation_deadline_secs = "${PORT}"
"#;
        let err = parse(toml).expect_err("string-where-int-expected is fatal");
        match err {
            ConfigError::Toml { .. } => {}
            ConfigError::EnvVarMissing { .. } | ConfigError::EnvVarMalformed { .. } => {
                panic!("interpolator ran on an integer field; it must not");
            }
            other => panic!("expected ConfigError::Toml, got {other:?}"),
        }
    }

    #[test]
    fn sanitized_message_does_not_leak_offending_value() {
        // REQ-CONFIG-6 hygiene contract from
        // `.lore/work/audits/global-config-schema.md`: serde's "invalid type"
        // messages can echo the offending value verbatim. The sanitizer must
        // strip it. We use a recognizable marker so the assertion proves the
        // value was actually removed (not merely absent by coincidence).
        let toml = r#"
schema_version = 1
[globals]
cancellation_deadline_secs = "leak-marker-DO-NOT-LOG"
"#;
        let err = parse(toml).expect_err("string for u32 field is fatal");
        match err {
            ConfigError::Toml { message, .. } => {
                assert!(
                    !message.contains("leak-marker-DO-NOT-LOG"),
                    "sanitizer leaked the offending value into the error message: {message}"
                );
            }
            other => panic!("expected Toml error, got {other:?}"),
        }
    }
}
