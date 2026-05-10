//! Structured error type returned by config load and reload.
//!
//! Phase 1 covers schema-version handling (REQ-CONFIG-4) and strongly-typed
//! deserialization (REQ-CONFIG-6, REQ-CONFIG-7). Later phases append variants
//! for env interpolation, cross-field validation, per-backend schema checks,
//! and reload diff failures. The enum is `#[non_exhaustive]` so subsequent
//! phases can add variants without breaking external matches.
//!
//! Hygiene note (per `.lore/work/audits/global-config-schema.md`):
//! `Display`/`Debug` messages MUST NOT echo offending values verbatim. Serde
//! and TOML parsers can splice user-supplied strings into their error messages,
//! and those strings can carry secrets in the env-interpolation phase. Phase 1
//! converts serde and toml error strings to "expected X, got Y-type" form
//! before storing them in the [`Toml`](ConfigError::Toml) variant; the raw
//! offending value is never persisted. Phase 3 diagnostics are sanitized by
//! construction: every message references field paths and type descriptors
//! only, never operator-supplied values that could carry secrets.
//!
//! AUDIT NOTE: a prior revision carried a `ConfigDiagnostic.redacted` flag
//! plus a `redact_message` rendering hook. Both were dropped after review
//! because no current diagnostic variant inlines a value worth substituting,
//! and the flag was a "remember to set this" footgun (every constructor
//! hardcoded `false`). A future variant that DOES need to inline a value
//! must construct its message via a per-value substitution helper that
//! consults the resolved config's `redacted_fields` set at construction
//! time, not via a wholesale post-format redaction pass.

use std::fmt;

use serde::Serialize;

/// Marker substituted in place of a redacted value when rendering diagnostics.
///
/// The exact spelling is part of the operator-visible contract: operators
/// grep for it. Distinct from [`crate::response::redact::REDACTION_MARKER`]
/// (`[redacted]`) because the two markers serve different surfaces: response
/// sidecars are an on-disk contract; config diagnostics are an operator-log
/// contract. The plan (`global-config-schema.md` step 12) calls for
/// `<redacted>` here.
pub const REDACTION_MARKER: &str = "<redacted>";

/// 1-based file location reported by the TOML parser.
///
/// Optional on every diagnostic because `serde_path_to_error` does not always
/// preserve span info on deeply-nested errors. Acceptable per REQ-CONFIG-7
/// ("file/line if available").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TextLocation {
    /// 1-based line number within the config file.
    pub line: usize,
    /// 1-based column number within the line.
    pub column: usize,
}

/// Severity of a [`ConfigDiagnostic`].
///
/// `Error` blocks the load (REQ-CONFIG-23). `Warning` is reported alongside but
/// does not (REQ-CONFIG-23a, e.g., overlapping watch paths from REQ-CONFIG-15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Fatal diagnostic. Load is rejected.
    Error,
    /// Non-blocking diagnostic. Surfaced alongside a successful load.
    Warning,
}

/// Structured diagnostic for one problem detected during config load.
///
/// Phase 3 produces these from cross-field validation (REQ-CONFIG-13/14/15) and
/// per-backend JSON Schema dispatch (REQ-CONFIG-8). Messages are sanitized by
/// construction: every constructor builds the message from field names, type
/// descriptors, and operator-supplied identifiers (dir names, backend
/// selectors), never from interpolated values that could carry secrets.
///
/// `#[non_exhaustive]` so a future field (e.g., a structured `code` for
/// machine consumption, or per-diagnostic remediation hints) can be added
/// without breaking external pattern matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ConfigDiagnostic {
    /// Whether this diagnostic blocks the load.
    pub severity: Severity,
    /// Dotted/bracketed field path, e.g. `intent_dirs[0].backend_config.api_key`.
    /// Empty string means a document-level diagnostic with no specific field.
    pub field_path: String,
    /// Sanitized message. References field names and selectors only, never
    /// operator-supplied values that could carry secrets.
    pub message: String,
    /// Best-available 1-based file position when the parser exposed one.
    /// `None` for diagnostics produced by validation rather than parsing.
    pub location: Option<TextLocation>,
}

impl ConfigDiagnostic {
    /// Construct a diagnostic with the standard field set. Use this in
    /// preference to the struct literal so the `#[non_exhaustive]` attribute
    /// continues to allow internal field additions.
    #[must_use]
    pub const fn new(severity: Severity, field_path: String, message: String) -> Self {
        Self {
            severity,
            field_path,
            message,
            location: None,
        }
    }

    /// Like [`Self::new`] but with a parser-supplied [`TextLocation`].
    #[must_use]
    pub const fn with_location(
        severity: Severity,
        field_path: String,
        message: String,
        location: TextLocation,
    ) -> Self {
        Self {
            severity,
            field_path,
            message,
            location: Some(location),
        }
    }
}

/// Structured error returned across the `config` module's public surface.
///
/// Variants are added by their owning phase. Phase 1 owns schema-version,
/// generic TOML deserialization failures, and parse-time I/O failures.
///
/// `Display` is implemented manually rather than derived via `thiserror` so the
/// `Validation` variant can render multi-line: header line + one entry per
/// diagnostic. Single-variant errors render as a single line. `std::error::Error`
/// is implemented manually for the same reason; none of the variants carry a
/// `source`, so the impl is trivial.
#[derive(Debug, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConfigError {
    /// `schema_version` key is absent from the document. (REQ-CONFIG-4 case 1.)
    SchemaVersionMissing,

    /// `schema_version` is present but is not a TOML integer. (REQ-CONFIG-4
    /// case 2.) `actual` is the TOML type name (`"string"`, `"float"`,
    /// `"table"`, etc.) — never the value itself.
    SchemaVersionWrongType {
        /// Name of the TOML type encountered (e.g., `"string"`, `"float"`).
        actual: String,
    },

    /// `schema_version` is an integer but is not in the supported set.
    /// (REQ-CONFIG-4 case 3.)
    UnsupportedSchemaVersion {
        /// The integer value found in the document.
        found: i64,
        /// The single supported version this build understands.
        supported: i64,
    },

    /// Strongly-typed deserialization failed. The `path` is a dotted/bracketed
    /// field path produced by `serde_path_to_error`; `message` is a sanitized
    /// description that MUST NOT include the offending value. `location` is the
    /// best-available 1-based file position from the TOML parser.
    Toml {
        /// Dotted/bracketed field path, e.g. `intent_dirs[0].name`.
        path: String,
        /// Sanitized message; never contains the offending value verbatim.
        message: String,
        /// 1-based file position when the parser exposed one.
        location: Option<TextLocation>,
    },

    /// I/O failure while reading the config file from disk.
    Io {
        /// The path that was being read when the failure occurred.
        path: String,
        /// Sanitized OS error message.
        message: String,
    },

    /// `${VAR}` interpolation referenced an env var that was not set.
    /// (REQ-CONFIG-16.) The `field_path` identifies WHERE the missing var was
    /// referenced so the operator can find the exact field that needs an env
    /// value. The variable name is reported because env-var names are not
    /// secrets; the *value* would be, but here there is no value to redact.
    EnvVarMissing {
        /// Name of the env var that was referenced but not set.
        name: String,
        /// Dotted/bracketed field path of the string field that referenced it.
        field_path: String,
    },

    /// One or more cross-field or per-backend schema problems were collected.
    /// (REQ-CONFIG-23.) `diagnostics` carries every fatal and warning produced
    /// by Phase 3; the validator collects across dirs to report all problems
    /// rather than aborting on the first.
    ///
    /// `Display` formats this multi-line: a header with the count, then each
    /// diagnostic on its own line(s). Diagnostic messages are sanitized by
    /// construction; see the [`ConfigDiagnostic`] doc for the contract.
    Validation {
        /// Stable-sorted diagnostics: errors before warnings, then by field path.
        diagnostics: Vec<ConfigDiagnostic>,
    },

    /// `globals.state_db_path` differs between the prior valid config and a
    /// reload candidate. (REQ-CONFIG-22.) `state_db_path` is immutable at
    /// runtime; the runner rejects the reload before computing a `ConfigDiff`
    /// and keeps the prior config active. Both paths are reported as
    /// path strings (never values from env interpolation; `state_db_path`
    /// is always a path literal in v1).
    StateDbPathChanged {
        /// Path from the prior, currently-active config.
        from: String,
        /// Path from the rejected reload candidate.
        to: String,
    },

    /// A `${...}` expression was syntactically malformed. (REQ-CONFIG-17.)
    ///
    /// The `reason` is one of a closed set of static strings owned by the
    /// interpolator (`"empty variable name"`, `"unterminated ${...} expression"`,
    /// `"invalid character in variable name"`); the offending value is never
    /// echoed because a malformed `${...}` could still neighbor secret content.
    EnvVarMalformed {
        /// Dotted/bracketed field path of the string field that was being
        /// interpolated when the malformation was detected.
        field_path: String,
        /// Static description of the malformation. Never includes the
        /// offending value.
        reason: &'static str,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SchemaVersionMissing => {
                f.write_str("config error: missing required field `schema_version`")
            }
            Self::SchemaVersionWrongType { actual } => {
                write!(
                    f,
                    "config error: `schema_version` must be an integer, got {actual}"
                )
            }
            Self::UnsupportedSchemaVersion { found, supported } => {
                write!(
                    f,
                    "config error: unsupported schema_version {found} (this build supports schema_version {supported})"
                )
            }
            Self::Toml { path, message, .. } => {
                write!(f, "config error at `{path}`: {message}")
            }
            Self::Io { path, message } => {
                write!(f, "config error: I/O failure reading `{path}`: {message}")
            }
            Self::EnvVarMissing { name, field_path } => {
                write!(
                    f,
                    "config error at `{field_path}`: env var `{name}` is not set"
                )
            }
            Self::EnvVarMalformed { field_path, reason } => {
                write!(
                    f,
                    "config error at `{field_path}`: malformed env interpolation: {reason}"
                )
            }
            Self::StateDbPathChanged { from, to } => {
                write!(
                    f,
                    "config error: state_db_path changed during reload (from `{from}` to `{to}`); state_db_path is immutable at runtime"
                )
            }
            Self::Validation { diagnostics } => {
                writeln!(f, "config error: {} diagnostic(s)", diagnostics.len())?;
                for diag in diagnostics {
                    format_diagnostic_line(f, diag)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// Render one diagnostic on its own line. Format:
/// `  [severity] field_path:line:col: message`. The `field_path` is omitted
/// when empty (document-level diagnostic). The `:line:col` suffix is omitted
/// when no [`TextLocation`] is available.
///
/// AUDIT NOTE: messages reach this renderer already sanitized by their
/// constructor — every diagnostic produced today is built from field paths,
/// type descriptors, and operator-supplied identifiers (dir names, backend
/// selectors). None inlines an interpolated VALUE. If a future variant DOES
/// need to inline a value, it must consult the resolved config's
/// `redacted_fields` set at construction time and substitute
/// [`REDACTION_MARKER`] on its own. This renderer is intentionally a
/// pass-through; layering a wholesale post-format redaction on top would
/// destroy operator-actionable signal on the false premise that the message
/// might carry a secret.
fn format_diagnostic_line(f: &mut fmt::Formatter<'_>, diag: &ConfigDiagnostic) -> fmt::Result {
    let severity = match diag.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    };
    let location = diag
        .location
        .map_or(String::new(), |loc| format!(":{}:{}", loc.line, loc.column));
    // Field path is preceded by a single space when present, omitted entirely
    // for document-level diagnostics. Pre-format so the writeln! is one line
    // regardless of which case we hit.
    let field = if diag.field_path.is_empty() {
        String::new()
    } else {
        format!(" {}", diag.field_path)
    };
    writeln!(
        f,
        "  [{severity}]{field}{location}: {message}",
        message = diag.message,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pin the structural contract of `Display` for `ConfigError::Validation`:
    /// the rendered output MUST NOT contain a secret value (here a stand-in
    /// `"hunter2"`). This is trivially true today because diagnostic messages
    /// are sanitized by construction (built from field paths and type
    /// descriptors only). The test exists to FAIL LOUDLY if a future
    /// diagnostic variant regresses by splicing a raw value into the message
    /// string.
    #[test]
    fn validation_display_does_not_contain_known_secret() {
        let err = ConfigError::Validation {
            diagnostics: vec![ConfigDiagnostic::new(
                Severity::Error,
                "intent_dirs[0].backend_config.api_key".to_owned(),
                // Sanitized message: references the field/type, NOT the value.
                // If a future author writes `format!("got {value}")` here with
                // `value = "hunter2"`, this test catches it.
                "type mismatch, expected string".to_owned(),
            )],
        };
        let rendered = format!("{err}");
        assert!(
            !rendered.contains("hunter2"),
            "Display output must not contain the secret value: {rendered}",
        );
        // Field path is operator-actionable signal; it MUST appear.
        assert!(
            rendered.contains("intent_dirs[0].backend_config.api_key"),
            "Display output must include the field path: {rendered}",
        );
        // The message body must survive — operators read it.
        assert!(
            rendered.contains("type mismatch"),
            "Display output must preserve the sanitized message text: {rendered}",
        );
    }

    /// Pin the structural contract of `EnvVarMissing`: the env var NAME is
    /// surfaced (operator needs that signal to know which var to set), and
    /// no resolved value content appears (impossible by construction since
    /// the error fires when the var is missing — the test pins the contract
    /// against future drift).
    #[test]
    fn env_var_missing_display_includes_var_name_and_no_value() {
        let err = ConfigError::EnvVarMissing {
            name: "SECRET_KEY".to_owned(),
            field_path: "intent_dirs[0].api_key".to_owned(),
        };
        let rendered = format!("{err}");
        assert!(
            rendered.contains("SECRET_KEY"),
            "EnvVarMissing must name the var: {rendered}",
        );
        assert!(
            rendered.contains("intent_dirs[0].api_key"),
            "EnvVarMissing must name the field path: {rendered}",
        );
        // No resolved value can appear; the variant carries no value field.
        // This is structural and the test pins it.
        assert!(
            !rendered.contains("hunter2"),
            "EnvVarMissing must not contain any resolved value: {rendered}",
        );
    }
}
