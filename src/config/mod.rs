//! Global config: TOML parser, validator, env interpolation, and hot-reload
//! diff. Owned by plan 4 (`.lore/work/plans/global-config-schema.md`).
//!
//! Pipeline (Phase 4 wires every step):
//!
//! 1. Read file → bytes ([`load`]).
//! 2. Parse to [`parse::RawConfig`] (Phase 1).
//! 3. Interpolate `${VAR}` over every string field (Phase 2 via
//!    [`interpolate::interpolate`]), tracking which field paths sourced an
//!    interpolated byte range. The interpolated values feed the next step;
//!    the field-path set is carried forward as `redacted_fields`.
//! 4. Cross-field validation + per-backend JSON Schema dispatch ([`validate`])
//!    on the post-interpolation values (Phase 3 reads them as if they were
//!    operator-supplied literals).
//! 5. Build [`ResolvedConfig`] carrying typed values + the redacted-fields
//!    set + warnings.
//! 6. For [`reload`]: compute a [`reload::ConfigDiff`] against the prior
//!    [`ResolvedConfig`].
//!
//! Step 3 happens before step 4 so validators see the same paths the runner
//! eventually uses (e.g. `intent_dir = "${BASE}/intents"` is resolved before
//! its existence check). The audit recommended this ordering; the only cost
//! is that schema-violation diagnostics may need to inline a value that came
//! from interpolation. No current variant does so; if a future one is added,
//! it must consult `redacted_fields` (via [`is_redacted_ancestor_of`]) at
//! message-construction time and substitute [`REDACTION_MARKER`] in place
//! of the value.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use serde_json::Value as JsonValue;
use toml::Value as TomlValue;

use crate::backend::Registry;

pub mod error;
pub mod interpolate;
pub mod parse;
pub mod reload;
pub mod schema_help;
pub mod validate;

pub use error::{ConfigDiagnostic, ConfigError, Severity, TextLocation, REDACTION_MARKER};
pub use reload::{ConfigDiff, DirModification, GlobalsChange, ModKind};
pub use validate::ValidationOutcome;

// ---- defaults from REQ-CONFIG-11 --------------------------------------

/// Default state database path, resolved against the config dir.
const DEFAULT_STATE_DB_FILENAME: &str = "commission-runner.state.db";
/// Default soft cancellation deadline applied to backend runs.
const DEFAULT_CANCELLATION_DEADLINE_SECS: u32 = 5;

// ---- log level / format -----------------------------------------------

/// Tracing log level, parsed from the `globals.log_level` config field.
///
/// Per REQ-CONFIG-11 the default is `Info`. Parsing is case-insensitive over
/// the closed set below; an unknown spelling is a validation error reporting
/// the bad value AND the allowed set so the operator can spot a typo without
/// re-reading the spec.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogLevel {
    /// Errors only.
    Error,
    /// Warnings and errors.
    Warn,
    /// Info, warnings, and errors. Default per REQ-CONFIG-11.
    #[default]
    Info,
    /// Debug and above.
    Debug,
    /// Most verbose. Trace and above.
    Trace,
}

impl LogLevel {
    /// Wire spelling, lowercase. Matches the input spelling on the inverse
    /// path so logs and config round-trip cleanly.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    /// Parse from a config string. Case-insensitive; the allowed set is closed.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] carrying a single fatal diagnostic
    /// whose message names the bad value AND the allowed set.
    pub fn parse(value: &str, field_path: &str) -> Result<Self, ConfigError> {
        match value.to_ascii_lowercase().as_str() {
            "error" => Ok(Self::Error),
            "warn" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            "trace" => Ok(Self::Trace),
            _ => Err(ConfigError::Validation {
                diagnostics: vec![ConfigDiagnostic {
                    severity: Severity::Error,
                    field_path: field_path.to_owned(),
                    message: format!(
                        "unknown log_level `{value}`; expected one of: \
                         error, warn, info, debug, trace"
                    ),
                    location: None,
                }],
            }),
        }
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Tracing log format, parsed from `globals.log_format`.
///
/// Per REQ-CONFIG-11 the default is `Text`. Same parsing contract as
/// [`LogLevel`].
///
/// **v1 limitation**: hot-reload of this field is NOT supported. The format
/// is locked at the first subscriber init and edits to `globals.log_format`
/// in the live config take effect only on next service restart. The
/// rationale and the `tracing-subscriber` 0.3 type-plumbing cost are recorded
/// in `src/log.rs`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogFormat {
    /// Human-readable text formatter (`tracing_subscriber::fmt::format::Full`).
    /// Default per REQ-CONFIG-11.
    #[default]
    Text,
    /// JSON formatter (`tracing_subscriber::fmt::format::Json`).
    Json,
}

impl LogFormat {
    /// Wire spelling, lowercase.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }

    /// Parse from a config string. Case-insensitive; the allowed set is closed.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] carrying a single fatal diagnostic
    /// whose message names the bad value AND the allowed set.
    pub fn parse(value: &str, field_path: &str) -> Result<Self, ConfigError> {
        match value.to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err(ConfigError::Validation {
                diagnostics: vec![ConfigDiagnostic {
                    severity: Severity::Error,
                    field_path: field_path.to_owned(),
                    message: format!("unknown log_format `{value}`; expected one of: text, json"),
                    location: None,
                }],
            }),
        }
    }
}

impl fmt::Display for LogFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---- resolved config types --------------------------------------------

/// Process-wide settings, with defaults applied (REQ-CONFIG-11).
///
/// `#[non_exhaustive]` because REQ-CONFIG-11 evolution is expected to add
/// new globals fields (e.g. additional log knobs, runtime tuning); we don't
/// want each addition to force every external pattern match to update.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolvedGlobals {
    /// Path to the shared state database (REQ-CONFIG-11). Resolved against
    /// the config dir; never interpolated in v1.
    pub state_db_path: PathBuf,
    /// Tracing log level.
    pub log_level: LogLevel,
    /// Tracing log format. Hot-reload of this field is NOT supported in v1;
    /// the format is locked at first init and edits take effect only on
    /// next service restart. See [`LogFormat`] and `src/log.rs` for the
    /// rationale.
    pub log_format: LogFormat,
    /// Soft cancellation deadline applied to backend runs, in seconds.
    /// Encoded as `NonZeroU32` so the "must be ≥ 1" invariant is enforced
    /// at the type level: a `0` config value is rejected by [`build_globals`]
    /// before the struct is constructed, and downstream callers (the runner,
    /// tests) cannot accidentally synthesize a zero value.
    pub cancellation_deadline_secs: NonZeroU32,
}

impl fmt::Debug for ResolvedGlobals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // No globals field is interpolatable in v1; if a future field is added
        // that could carry a secret, this Debug must consult a redaction
        // predicate (see ResolvedConfig::fmt below for the per-dir analogue).
        f.debug_struct("ResolvedGlobals")
            .field("state_db_path", &self.state_db_path)
            .field("log_level", &self.log_level)
            .field("log_format", &self.log_format)
            .field(
                "cancellation_deadline_secs",
                &self.cancellation_deadline_secs,
            )
            .finish()
    }
}

/// One per-directory dispatch entry, fully resolved and validated.
///
/// `Debug` is implemented manually: deriving it would print
/// `backend_config` verbatim, which can include interpolated values. The
/// crate-level `ResolvedConfig::fmt` impl walks each dir's
/// [`ResolvedIntentDir`] through the redaction predicate; calling this
/// type's `Debug` directly (without going through the parent
/// [`ResolvedConfig`]) prints `<redacted>` for every string leaf in
/// `backend_config` defensively, since the bare type cannot tell which
/// fields are tainted. Operators who want the unredacted view should
/// inspect through [`ResolvedConfigView`].
///
/// `#[non_exhaustive]` for the same reason as [`ResolvedGlobals`]:
/// REQ-CONFIG-13 evolution may add per-dir fields without warning.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolvedIntentDir {
    /// Operator-supplied unique name.
    pub name: String,
    /// Watched intent directory (resolved against the config dir).
    pub intent_dir: PathBuf,
    /// Response output directory (resolved against the config dir).
    pub response_dir: PathBuf,
    /// Working directory the backend agent operates against (resolved against
    /// the config dir). Passed as `cwd` to every subprocess spawned for this
    /// entry; it is the authoritative working root for that agent run.
    pub workspace_dir: PathBuf,
    /// Backend selector.
    pub backend: String,
    /// Backend-specific configuration block, post-interpolation.
    pub backend_config: JsonValue,
}

impl fmt::Debug for ResolvedIntentDir {
    /// Defensive `Debug` for use in test failure output and panic messages.
    ///
    /// **Contract.** This impl runs WITHOUT a redaction predicate (no parent
    /// [`ResolvedConfig`] in scope), so it cannot tell which `backend_config`
    /// string leaves were interpolated. It therefore replaces every string
    /// leaf inside `backend_config` with [`REDACTION_MARKER`]. The `name`
    /// and `backend` fields, by contrast, are operator-controlled
    /// identifiers (a dir name and a backend selector); they are NOT treated
    /// as secrets and ARE printed verbatim. If a future schema admits
    /// interpolation into either of those fields, this impl must be revised
    /// to redact them as well, OR the contract narrowed to "test-only".
    ///
    /// Production logging never goes through this impl; it goes through
    /// [`ResolvedConfigView::render_for_log`] which DOES have access to the
    /// `redacted_fields` set and can make per-field decisions.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedIntentDir")
            .field("name", &self.name)
            .field("intent_dir", &self.intent_dir)
            .field("response_dir", &self.response_dir)
            .field("workspace_dir", &self.workspace_dir)
            .field("backend", &self.backend)
            .field(
                "backend_config",
                &redact_all_strings_in(&self.backend_config),
            )
            .finish()
    }
}

/// Resolved, validated config the runner consumes.
///
/// `Debug` is implemented manually so interpolated string values cannot leak
/// through `{:?}` (REQ-CONFIG-19). The custom impl walks `intent_dirs[i]` and
/// `globals` consulting `redacted_fields`, substituting [`REDACTION_MARKER`]
/// for any leaf whose path is in the set.
#[derive(Clone)]
#[non_exhaustive]
pub struct ResolvedConfig {
    /// Schema version of the loaded document.
    pub schema_version: u32,
    /// Process-wide settings.
    pub globals: ResolvedGlobals,
    /// Per-directory dispatch entries, in document order.
    pub intent_dirs: Vec<ResolvedIntentDir>,
    /// Field paths whose final value contained at least one byte range from
    /// `${VAR}` interpolation. Paths use the same dotted/bracketed shape as
    /// [`ConfigDiagnostic::field_path`], e.g.
    /// `intent_dirs[0].backend_config.api_key`.
    pub redacted_fields: HashSet<String>,
    /// Non-blocking diagnostics surfaced during validation
    /// (REQ-CONFIG-23a). Errors are returned through [`ConfigError`] and
    /// never reach this vector.
    pub warnings: Vec<ConfigDiagnostic>,
}

impl fmt::Debug for ResolvedConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let view = ResolvedConfigView(self);
        let mut dirs_dbg: Vec<DirDebugView<'_>> = Vec::with_capacity(self.intent_dirs.len());
        for (i, dir) in self.intent_dirs.iter().enumerate() {
            dirs_dbg.push(DirDebugView {
                view,
                index: i,
                dir,
            });
        }
        f.debug_struct("ResolvedConfig")
            .field("schema_version", &self.schema_version)
            .field("globals", &self.globals)
            .field("intent_dirs", &dirs_dbg)
            .field("redacted_fields", &self.redacted_fields)
            .field("warnings", &self.warnings)
            .finish()
    }
}

/// Helper: format one [`ResolvedIntentDir`] under a redaction predicate so
/// `${VAR}`-derived string leaves render as [`REDACTION_MARKER`] in `Debug`
/// output. Tied to [`ResolvedConfig::fmt`] only.
struct DirDebugView<'a> {
    view: ResolvedConfigView<'a>,
    index: usize,
    dir: &'a ResolvedIntentDir,
}

impl fmt::Debug for DirDebugView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let prefix = format!("intent_dirs[{i}]", i = self.index);
        let bc = redact_json_value(
            &self.dir.backend_config,
            &format!("{prefix}.backend_config"),
            self.view,
        );
        f.debug_struct("ResolvedIntentDir")
            .field(
                "name",
                &render_path(self.view, &format!("{prefix}.name"), &self.dir.name),
            )
            .field("intent_dir", &self.dir.intent_dir)
            .field("response_dir", &self.dir.response_dir)
            .field("workspace_dir", &self.dir.workspace_dir)
            .field(
                "backend",
                &render_path(self.view, &format!("{prefix}.backend"), &self.dir.backend),
            )
            .field("backend_config", &bc)
            .finish()
    }
}

fn render_path<'a>(view: ResolvedConfigView<'_>, path: &str, value: &'a str) -> Cow<'a, str> {
    if view.is_field_redacted(path) {
        Cow::Owned(REDACTION_MARKER.to_owned())
    } else {
        Cow::Borrowed(value)
    }
}

/// Walk a JSON value substituting [`REDACTION_MARKER`] for any string leaf
/// whose dotted/bracketed path satisfies `should_redact`. Non-string leaves
/// pass through untouched. Path tracking is built up as the walk descends so
/// the predicate sees the full path at each leaf.
fn redact_json_walk(
    value: &JsonValue,
    path: &str,
    should_redact: &impl Fn(&str) -> bool,
) -> JsonValue {
    match value {
        JsonValue::String(_) if should_redact(path) => {
            JsonValue::String(REDACTION_MARKER.to_owned())
        }
        JsonValue::String(s) => JsonValue::String(s.clone()),
        JsonValue::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(
                    k.clone(),
                    redact_json_walk(v, &format!("{path}.{k}"), should_redact),
                );
            }
            JsonValue::Object(out)
        }
        JsonValue::Array(items) => JsonValue::Array(
            items
                .iter()
                .enumerate()
                .map(|(i, v)| redact_json_walk(v, &format!("{path}[{i}]"), should_redact))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Walk a JSON value substituting [`REDACTION_MARKER`] for any string leaf
/// whose dotted/bracketed path is in the resolved config's `redacted_fields`
/// set. Non-string leaves pass through untouched.
fn redact_json_value(value: &JsonValue, path: &str, view: ResolvedConfigView<'_>) -> JsonValue {
    redact_json_walk(value, path, &|p| view.is_field_redacted(p))
}

/// Defensive walk over a JSON value substituting [`REDACTION_MARKER`] for
/// every string leaf, used by the bare [`ResolvedIntentDir::fmt`] when no
/// redaction predicate is available.
fn redact_all_strings_in(value: &JsonValue) -> JsonValue {
    redact_json_walk(value, "", &|_| true)
}

/// Read-only view over a [`ResolvedConfig`] exposing the redaction predicate.
///
/// Carried by value (it's a thin newtype over a borrow) so callers can pass
/// it into formatters that walk the resolved config without lifetime
/// gymnastics. The view does not expose the underlying config; everything
/// downstream of redaction is mediated by [`Self::is_field_redacted`] and
/// [`Self::render_for_log`].
#[derive(Debug, Clone, Copy)]
pub struct ResolvedConfigView<'a>(&'a ResolvedConfig);

impl<'a> ResolvedConfigView<'a> {
    /// Construct a view over an existing [`ResolvedConfig`].
    #[must_use]
    pub const fn new(cfg: &'a ResolvedConfig) -> Self {
        Self(cfg)
    }

    /// True iff `path` is tainted by the resolved config's `redacted_fields`
    /// set. (REQ-CONFIG-19 predicate.) A path is tainted when EITHER the
    /// exact path is recorded OR an ancestor of the path is recorded
    /// (segment-aware: see [`is_redacted_ancestor_of`]). The ancestor case
    /// catches `intent_dirs[0].backend_config` tainting
    /// `intent_dirs[0].backend_config.api_key` if a future taint source
    /// records the parent rather than each leaf.
    #[must_use]
    pub fn is_field_redacted(&self, path: &str) -> bool {
        self.0
            .redacted_fields
            .iter()
            .any(|p| is_redacted_ancestor_of(p.as_str(), path))
    }

    /// Return the value to render in operator-visible logs for `path`.
    ///
    /// Returns [`REDACTION_MARKER`] when [`Self::is_field_redacted`] is true,
    /// `value` otherwise. The `value` argument is the caller's idea of the
    /// underlying string (typically a clone of the resolved field), so this
    /// is a pure function of `(path, value)`.
    #[must_use]
    pub fn render_for_log(&self, path: &str, value: &'a str) -> Cow<'a, str> {
        if self.is_field_redacted(path) {
            Cow::Owned(REDACTION_MARKER.to_owned())
        } else {
            Cow::Borrowed(value)
        }
    }
}

// ---- ReloadOutcome ----------------------------------------------------

/// Outcome of a [`reload`] call. (REQ-CONFIG-20.)
#[derive(Debug)]
#[non_exhaustive]
pub enum ReloadOutcome {
    /// Reload succeeded. Carries the new resolved config and the diff against
    /// the prior. The runner applies the diff atomically (REQ-CONFIG-22a).
    Accepted(ResolvedConfig, ConfigDiff),
    /// Reload was rejected. The runner keeps the prior valid config active.
    Rejected(ConfigError),
}

// ---- load -------------------------------------------------------------

/// Load a config from disk.
///
/// # Errors
///
/// - [`ConfigError::Io`] if the file cannot be read.
/// - Any parse-time error from [`parse::parse`].
/// - [`ConfigError::EnvVarMissing`] / [`ConfigError::EnvVarMalformed`] from
///   the interpolation pass.
/// - [`ConfigError::Validation`] when cross-field validation produced one or
///   more fatal diagnostics. Warnings never block load.
pub fn load(path: &Path, registry: &Registry) -> Result<ResolvedConfig, ConfigError> {
    load_with_lookup(path, registry, |name| std::env::var(name).ok())
}

/// Load a config from disk using a caller-supplied env-var lookup.
///
/// Tests pass a deterministic closure to avoid mutating the process
/// environment; production callers go through [`load`].
///
/// # Errors
///
/// Same set as [`load`].
pub fn load_with_lookup<F>(
    path: &Path,
    registry: &Registry,
    lookup: F,
) -> Result<ResolvedConfig, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let text = std::fs::read_to_string(path).map_err(|e| ConfigError::Io {
        path: path.display().to_string(),
        message: e.to_string(),
    })?;
    let raw = parse::parse(&text)?;

    // Resolve relative paths against the config file's parent directory.
    let config_dir = path.parent().unwrap_or_else(|| Path::new("."));

    // Step 3: interpolate every string field. Fail fast on any miss/malformed.
    let interpolated = interpolate_raw(&raw, &lookup)?;

    // Step 4: cross-field + per-backend schema validation on interpolated values.
    let outcome = validate::validate_cross_field(&interpolated.raw, config_dir, registry);
    if !outcome.is_ok() {
        let mut diagnostics = outcome.errors;
        diagnostics.extend(outcome.warnings);
        // Stable sort: severity first (Error before Warning), then field_path.
        diagnostics.sort_by(|a, b| {
            severity_rank(a.severity)
                .cmp(&severity_rank(b.severity))
                .then_with(|| a.field_path.cmp(&b.field_path))
        });
        // Diagnostic messages are sanitized by construction (built from
        // field paths and type descriptors only); no current variant inlines
        // a value worth substituting. The taint-propagation predicate
        // `is_redacted_ancestor_of` is preserved (and unit-tested) so a
        // future variant that DOES inline a value can consult it directly
        // when constructing its message.
        return Err(ConfigError::Validation { diagnostics });
    }

    // Step 5: build the resolved config (apply globals defaults, parse log
    // enums, validate cancellation_deadline, snapshot warnings).
    let warnings = outcome.warnings;
    let globals = build_globals(&interpolated.raw, config_dir)?;
    let intent_dirs = build_intent_dirs(&interpolated.raw, config_dir);

    Ok(ResolvedConfig {
        schema_version: interpolated.raw.schema_version,
        globals,
        intent_dirs,
        redacted_fields: interpolated.redacted_fields,
        warnings,
    })
}

/// Rank for the diagnostic sort. Error before Warning.
const fn severity_rank(s: Severity) -> u8 {
    match s {
        Severity::Error => 0,
        Severity::Warning => 1,
    }
}

/// True iff `ancestor` equals `path` or is a structural prefix of it. A bare
/// `str::starts_with` is NOT enough: `globals.log_level` would match
/// `globals.log_level_extra`, falsely tainting an unrelated diagnostic. The
/// next byte after a true prefix must be `.` (table member) or `[` (array
/// index) — the only segment delimiters our dotted/bracketed paths use.
fn is_redacted_ancestor_of(ancestor: &str, path: &str) -> bool {
    path == ancestor
        || path
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.starts_with('.') || rest.starts_with('['))
}

// ---- interpolation pass ----------------------------------------------

/// Output of [`interpolate_raw`]: the [`parse::RawConfig`] with every string
/// field resolved, plus the set of field paths whose value contained at least
/// one interpolated byte range.
struct InterpolatedRaw {
    raw: parse::RawConfig,
    redacted_fields: HashSet<String>,
}

/// Walk `raw`, interpolating every string field, and collect the set of paths
/// whose resolved value flipped the redaction flag.
///
/// `globals.state_db_path` IS interpolated even though it is not expected to
/// carry secrets in v1; treating it uniformly avoids a special-case here that
/// would break future fields. The validator and resolver consume the
/// post-interpolation values regardless.
fn interpolate_raw<F>(raw: &parse::RawConfig, lookup: &F) -> Result<InterpolatedRaw, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut redacted: HashSet<String> = HashSet::new();

    let globals = parse::RawGlobals {
        state_db_path: opt_interp(
            raw.globals.state_db_path.as_deref(),
            "globals.state_db_path",
            lookup,
            &mut redacted,
        )?,
        log_level: opt_interp(
            raw.globals.log_level.as_deref(),
            "globals.log_level",
            lookup,
            &mut redacted,
        )?,
        log_format: opt_interp(
            raw.globals.log_format.as_deref(),
            "globals.log_format",
            lookup,
            &mut redacted,
        )?,
        cancellation_deadline_secs: raw.globals.cancellation_deadline_secs,
    };

    let mut intent_dirs: Vec<parse::RawIntentDir> = Vec::with_capacity(raw.intent_dirs.len());
    for (i, dir) in raw.intent_dirs.iter().enumerate() {
        let name = interp_string(
            &dir.name,
            &format!("intent_dirs[{i}].name"),
            lookup,
            &mut redacted,
        )?;
        let intent_dir = interp_string(
            &dir.intent_dir,
            &format!("intent_dirs[{i}].intent_dir"),
            lookup,
            &mut redacted,
        )?;
        let response_dir = interp_string(
            &dir.response_dir,
            &format!("intent_dirs[{i}].response_dir"),
            lookup,
            &mut redacted,
        )?;
        let workspace_dir = interp_string(
            &dir.workspace_dir,
            &format!("intent_dirs[{i}].workspace_dir"),
            lookup,
            &mut redacted,
        )?;
        let backend = interp_string(
            &dir.backend,
            &format!("intent_dirs[{i}].backend"),
            lookup,
            &mut redacted,
        )?;
        let backend_config = interp_toml(
            &dir.backend_config,
            &format!("intent_dirs[{i}].backend_config"),
            lookup,
            &mut redacted,
        )?;
        intent_dirs.push(parse::RawIntentDir {
                name,
                intent_dir,
                response_dir,
                workspace_dir,
                backend,
                backend_config,
            });
    }

    Ok(InterpolatedRaw {
        raw: parse::RawConfig {
            schema_version: raw.schema_version,
            globals,
            intent_dirs,
        },
        redacted_fields: redacted,
    })
}

/// Interpolate an `Option<&str>` and return `Option<String>`. `None` passes
/// through; `Some("")` interpolates as an empty string (no `${...}` to resolve).
fn opt_interp<F>(
    value: Option<&str>,
    field_path: &str,
    lookup: &F,
    redacted: &mut HashSet<String>,
) -> Result<Option<String>, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    match value {
        None => Ok(None),
        Some(s) => Ok(Some(interp_string(s, field_path, lookup, redacted)?)),
    }
}

/// Interpolate a single string and record `field_path` in `redacted` when the
/// resolved value contained at least one substituted byte range.
fn interp_string<F>(
    value: &str,
    field_path: &str,
    lookup: &F,
    redacted: &mut HashSet<String>,
) -> Result<String, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let result = interpolate::interpolate(value, field_path, lookup)?;
    if result.is_redacted() {
        redacted.insert(field_path.to_owned());
    }
    Ok(result.value)
}

/// Walk a `toml::Value` interpolating every string leaf. Non-string scalars
/// pass through. The path notation is dotted for table keys and bracketed for
/// array indices, matching [`ConfigDiagnostic::field_path`].
fn interp_toml<F>(
    value: &TomlValue,
    field_path: &str,
    lookup: &F,
    redacted: &mut HashSet<String>,
) -> Result<TomlValue, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    match value {
        TomlValue::String(s) => Ok(TomlValue::String(interp_string(
            s, field_path, lookup, redacted,
        )?)),
        TomlValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                out.push(interp_toml(
                    item,
                    &format!("{field_path}[{i}]"),
                    lookup,
                    redacted,
                )?);
            }
            Ok(TomlValue::Array(out))
        }
        TomlValue::Table(table) => {
            let mut out = toml::map::Map::new();
            for (k, v) in table {
                out.insert(
                    k.clone(),
                    interp_toml(v, &format!("{field_path}.{k}"), lookup, redacted)?,
                );
            }
            Ok(TomlValue::Table(out))
        }
        other => Ok(other.clone()),
    }
}

// ---- ResolvedGlobals construction ------------------------------------

/// Apply REQ-CONFIG-11 defaults and validate cross-field constraints on the
/// globals block. A bad enum spelling or a sub-1 cancellation deadline is
/// surfaced as [`ConfigError::Validation`] carrying the relevant diagnostic.
fn build_globals(
    raw: &parse::RawConfig,
    config_dir: &Path,
) -> Result<ResolvedGlobals, ConfigError> {
    let state_db_path = raw.globals.state_db_path.as_deref().map_or_else(
        || parse::resolve_relative(DEFAULT_STATE_DB_FILENAME, config_dir),
        |s| parse::resolve_relative(s, config_dir),
    );

    let log_level = match raw.globals.log_level.as_deref() {
        None => LogLevel::default(),
        Some(s) => LogLevel::parse(s, "globals.log_level")?,
    };
    let log_format = match raw.globals.log_format.as_deref() {
        None => LogFormat::default(),
        Some(s) => LogFormat::parse(s, "globals.log_format")?,
    };

    let cancellation_deadline_secs = raw
        .globals
        .cancellation_deadline_secs
        .unwrap_or(DEFAULT_CANCELLATION_DEADLINE_SECS);
    let Some(cancellation_deadline_secs) = NonZeroU32::new(cancellation_deadline_secs) else {
        return Err(ConfigError::Validation {
            diagnostics: vec![ConfigDiagnostic::new(
                Severity::Error,
                "globals.cancellation_deadline_secs".to_owned(),
                "cancellation_deadline_secs must be ≥ 1".to_owned(),
            )],
        });
    };

    Ok(ResolvedGlobals {
        state_db_path,
        log_level,
        log_format,
        cancellation_deadline_secs,
    })
}

/// Build [`ResolvedIntentDir`]s from a (post-interpolation) [`parse::RawConfig`].
/// `intent_dir` and `response_dir` are resolved against `config_dir`; the JSON
/// shape of `backend_config` matches what [`validate::validate_cross_field`]
/// already used for schema validation, so the representation round-trips.
fn build_intent_dirs(raw: &parse::RawConfig, config_dir: &Path) -> Vec<ResolvedIntentDir> {
    raw.intent_dirs
        .iter()
        .map(|d| ResolvedIntentDir {
            name: d.name.clone(),
            intent_dir: parse::resolve_relative(&d.intent_dir, config_dir),
            response_dir: parse::resolve_relative(&d.response_dir, config_dir),
            workspace_dir: parse::resolve_relative(&d.workspace_dir, config_dir),
            backend: d.backend.clone(),
            backend_config: validate::toml_to_json(&d.backend_config),
        })
        .collect()
}

// ---- reload ----------------------------------------------------------

/// Re-load a config from disk and produce the diff against `prior`.
///
/// The runner is responsible for not swapping its in-memory copy when this
/// returns [`ReloadOutcome::Rejected`] (REQ-CONFIG-20).
///
/// # Errors
///
/// Returns an `Err` only for the same I/O / parse failures [`load`] surfaces.
/// A failed *validation* or a `state_db_path` change comes back as
/// [`ReloadOutcome::Rejected`] so the caller has one match arm for "keep the
/// prior config" without inspecting variants.
pub fn reload(
    path: &Path,
    prior: &ResolvedConfig,
    registry: &Registry,
) -> Result<ReloadOutcome, ConfigError> {
    reload_with_lookup(path, prior, registry, |name| std::env::var(name).ok())
}

/// Re-load a config from disk using a caller-supplied env-var lookup and
/// produce the diff against `prior`.
///
/// Symmetrical with [`load_with_lookup`]: tests pass a deterministic closure
/// to avoid mutating the process environment. Production callers go through
/// [`reload`].
///
/// REQ-CONFIG-19 / audit recommendation: the diff is computed on RESOLVED
/// values, so a `${VAR}` whose lookup result changes between loads surfaces
/// as a `backend_config` delta (and therefore a [`ModKind::Rebuild`]) rather
/// than being silently treated as unchanged literal text.
///
/// # Errors
///
/// Same shape as [`reload`]. Validation failures and `state_db_path` changes
/// arrive as [`ReloadOutcome::Rejected`]; only I/O and parse failures from
/// [`load_with_lookup`] propagate as `Err`.
pub fn reload_with_lookup<F>(
    path: &Path,
    prior: &ResolvedConfig,
    registry: &Registry,
    lookup: F,
) -> Result<ReloadOutcome, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    match load_with_lookup(path, registry, lookup) {
        Err(e) => Ok(ReloadOutcome::Rejected(e)),
        Ok(new) => match reload::diff(prior, &new) {
            Ok(diff) => Ok(ReloadOutcome::Accepted(new, diff)),
            Err(e) => Ok(ReloadOutcome::Rejected(e)),
        },
    }
}

// ---- startup summary -------------------------------------------------

/// One-line operator-facing summary of a successfully loaded config.
/// (REQ-CONFIG-24.) Plan 5 logs this at info level after a clean load.
///
/// `state_db_path` is never interpolated in v1 so no redaction is needed; if
/// a future field added to this line could be interpolated, consult
/// `cfg.redacted_fields` and substitute [`REDACTION_MARKER`] before formatting.
#[must_use]
pub fn startup_summary_line(cfg: &ResolvedConfig) -> String {
    format!(
        "loaded {n} intent dir(s), schema_version={v}, log_level={l}, log_format={f}, state_db_path={p}",
        n = cfg.intent_dirs.len(),
        v = cfg.schema_version,
        l = cfg.globals.log_level,
        f = cfg.globals.log_format,
        p = cfg.globals.state_db_path.display(),
    )
}

/// Per-dir details rendered through the redaction view. Plan 5 logs each at
/// debug level after the [`startup_summary_line`].
///
/// String leaves under `backend_config` whose path lives in
/// `cfg.redacted_fields` render as [`REDACTION_MARKER`]; the rest pass
/// through. `name`, `intent_dir`, `response_dir`, and `backend` are checked
/// the same way (operator-supplied strings can in principle be interpolated,
/// even though it's unusual).
#[must_use]
pub fn per_dir_summary_lines(cfg: &ResolvedConfig) -> Vec<String> {
    let view = ResolvedConfigView::new(cfg);
    cfg.intent_dirs
        .iter()
        .enumerate()
        .map(|(i, dir)| {
            let prefix = format!("intent_dirs[{i}]");
            let name = view.render_for_log(&format!("{prefix}.name"), &dir.name);
            let backend = view.render_for_log(&format!("{prefix}.backend"), &dir.backend);
            let bc = redact_json_value(
                &dir.backend_config,
                &format!("{prefix}.backend_config"),
                view,
            );
            format!(
                "dir {name}: intent_dir={i_path}, response_dir={r_path}, workspace_dir={w_path}, backend={backend}, backend_config={bc}",
                i_path = dir.intent_dir.display(),
                r_path = dir.response_dir.display(),
                w_path = dir.workspace_dir.display(),
                bc = serde_json::to_string(&bc).unwrap_or_else(|err| {
                    // The serializer error names the JSON structure that
                    // failed (type, depth) — it does not contain
                    // interpolated VALUES. Logging it is safe and gives
                    // the operator something to file a bug against
                    // instead of seeing only `<unrenderable>`.
                    tracing::warn!(
                        ?err,
                        dir_name = %dir.name,
                        "failed to serialize backend_config; substituting <unrenderable>"
                    );
                    "<unrenderable>".to_owned()
                }),
            )
        })
        .collect()
}

// ---- tests -----------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Write as _;

    use serde_json::json;
    use tempfile::{NamedTempFile, TempDir};

    use crate::backend::registry::BoxedFactory;
    use crate::backend::{
        Backend, BackendEntry, BackendError, ResolvedIntent, RunSummary, TurnSink,
    };
    use async_trait::async_trait;
    use tokio_util::sync::CancellationToken;

    // ---------- shared fixtures ----------

    /// Minimal Backend impl so we can populate a Registry for the load tests.
    /// The factory is never actually invoked by `load`; `Registry::register`
    /// requires a real entry.
    struct NoopBackend;

    #[async_trait]
    impl Backend for NoopBackend {
        async fn run(
            &self,
            _intent: &ResolvedIntent,
            _cancel: CancellationToken,
            _sink: TurnSink,
        ) -> Result<RunSummary, BackendError> {
            Ok(RunSummary::new(None, 0))
        }
    }

    fn registry_with(selector: &str) -> Registry {
        let mut r = Registry::new();
        let factory: BoxedFactory = Box::new(|_cfg: &serde_json::Value| {
            Ok(Box::new(NoopBackend) as Box<dyn Backend + Send + Sync>)
        });
        let schema = json!({
            "type": "object",
            "properties": {
                "model": { "type": "string" },
                "api_key": { "type": "string" }
            },
            "required": ["model"],
            "additionalProperties": false,
        });
        let entry = BackendEntry::new(factory, schema, vec![]).expect("schema compiles");
        r.register(selector, entry).expect("register");
        r
    }

    fn write_config(dir: &Path, name: &str, text: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).expect("create config file");
        f.write_all(text.as_bytes()).expect("write config");
        f.sync_all().expect("sync config");
        path
    }

    // ---------- load: success ----------

    #[test]
    fn load_minimal_valid_config_succeeds_with_defaults() {
        let mut tmp = NamedTempFile::new().expect("tempfile");
        tmp.write_all(b"schema_version = 1\n").expect("write");
        tmp.flush().expect("flush");

        let registry = Registry::new();
        let resolved = load(tmp.path(), &registry).expect("clean load");
        assert_eq!(resolved.schema_version, 1);
        assert_eq!(resolved.globals.log_level, LogLevel::Info);
        assert_eq!(resolved.globals.log_format, LogFormat::Text);
        assert_eq!(
            resolved.globals.cancellation_deadline_secs,
            NonZeroU32::new(5).unwrap()
        );
        assert!(resolved.intent_dirs.is_empty());
        assert!(resolved.redacted_fields.is_empty());
    }

    // ---------- load: env interpolation marks redacted ----------

    #[test]
    fn load_with_env_interpolation_marks_redacted_fields() {
        let tmp = TempDir::new().expect("tempdir");
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&intents).expect("intents");
        std::fs::create_dir_all(&responses).expect("responses");

        let doc = format!(
            "schema_version = 1\n\
             [[intent_dirs]]\n\
             name = \"alpha\"\n\
             intent_dir = \"{i}\"\n\
             response_dir = \"{r}\"\n\
             workspace_dir = \"{w}\"\n\
             backend = \"fake\"\n\
             backend_config = {{ model = \"opus\", api_key = \"${{SECRET}}\" }}\n",
            i = intents.display(),
            r = responses.display(),
            w = tmp.path().display(),
        );
        let path = write_config(tmp.path(), "config.toml", &doc);

        let resolved = load_with_lookup(&path, &registry_with("fake"), |name| {
            if name == "SECRET" {
                Some("hunter2".to_owned())
            } else {
                None
            }
        })
        .expect("clean load");

        assert!(
            resolved
                .redacted_fields
                .contains("intent_dirs[0].backend_config.api_key"),
            "expected api_key flagged: {:?}",
            resolved.redacted_fields,
        );
        // Underlying value is correctly resolved.
        assert_eq!(
            resolved.intent_dirs[0].backend_config["api_key"],
            json!("hunter2"),
        );
    }

    // ---------- ResolvedConfigView ----------

    #[test]
    fn view_predicate_and_render_for_log() {
        let cfg = ResolvedConfig {
            schema_version: 1,
            globals: ResolvedGlobals {
                state_db_path: PathBuf::from("/tmp/cr.db"),
                log_level: LogLevel::Info,
                log_format: LogFormat::Text,
                cancellation_deadline_secs: NonZeroU32::new(5).unwrap(),
            },
            intent_dirs: Vec::new(),
            redacted_fields: {
                let mut s = HashSet::new();
                s.insert("intent_dirs[0].backend_config.api_key".to_owned());
                s
            },
            warnings: Vec::new(),
        };
        let view = ResolvedConfigView::new(&cfg);
        assert!(view.is_field_redacted("intent_dirs[0].backend_config.api_key"));
        assert!(!view.is_field_redacted("globals.log_level"));
        assert_eq!(
            view.render_for_log("intent_dirs[0].backend_config.api_key", "hunter2"),
            REDACTION_MARKER,
        );
        assert_eq!(view.render_for_log("globals.log_level", "info"), "info");
    }

    // ---------- Debug does NOT leak secrets ----------

    #[test]
    fn debug_resolved_config_does_not_emit_secret_value() {
        let tmp = TempDir::new().expect("tempdir");
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&intents).expect("intents");
        std::fs::create_dir_all(&responses).expect("responses");

        let doc = format!(
            "schema_version = 1\n\
             [[intent_dirs]]\n\
             name = \"alpha\"\n\
             intent_dir = \"{i}\"\n\
             response_dir = \"{r}\"\n\
             workspace_dir = \"{w}\"\n\
             backend = \"fake\"\n\
             backend_config = {{ model = \"opus\", api_key = \"${{SECRET}}\" }}\n",
            i = intents.display(),
            r = responses.display(),
            w = tmp.path().display(),
        );
        let path = write_config(tmp.path(), "config.toml", &doc);

        let resolved = load_with_lookup(&path, &registry_with("fake"), |name| {
            if name == "SECRET" {
                Some("hunter2".to_owned())
            } else {
                None
            }
        })
        .expect("clean load");

        let dbg = format!("{resolved:?}");
        assert!(
            !dbg.contains("hunter2"),
            "Debug must not leak the secret: {dbg}",
        );
        assert!(
            dbg.contains(REDACTION_MARKER),
            "Debug should mark redaction: {dbg}"
        );
    }

    // ---------- redaction-taint prefix match ----------

    #[test]
    fn is_redacted_ancestor_of_respects_segment_boundaries() {
        // Exact match taints.
        assert!(is_redacted_ancestor_of(
            "globals.log_level",
            "globals.log_level"
        ));
        // True descendant via `.` taints.
        assert!(is_redacted_ancestor_of(
            "globals.log_level",
            "globals.log_level.subfield"
        ));
        // True descendant via `[` taints.
        assert!(is_redacted_ancestor_of("intent_dirs", "intent_dirs[0]"));
        // Sibling that shares a textual prefix MUST NOT be tainted.
        assert!(!is_redacted_ancestor_of(
            "globals.log_level",
            "globals.log_level_extra"
        ));
        // Unrelated path is not tainted.
        assert!(!is_redacted_ancestor_of(
            "globals.log_level",
            "globals.log_format"
        ));
    }

    #[test]
    fn redaction_taint_does_not_leak_to_sibling_field_with_shared_prefix() {
        // Build a ResolvedConfig whose redacted_fields contains
        // `globals.log_level` and probe via the view that a sibling field
        // `globals.log_level_extra` (which `starts_with("globals.log_level")`)
        // is NOT considered redacted, while a true descendant IS.
        let cfg = ResolvedConfig {
            schema_version: 1,
            globals: ResolvedGlobals {
                state_db_path: PathBuf::from("/tmp/cr.db"),
                log_level: LogLevel::Info,
                log_format: LogFormat::Text,
                cancellation_deadline_secs: NonZeroU32::new(5).unwrap(),
            },
            intent_dirs: Vec::new(),
            redacted_fields: {
                let mut s = HashSet::new();
                s.insert("globals.log_level".to_owned());
                s
            },
            warnings: Vec::new(),
        };
        let view = ResolvedConfigView::new(&cfg);
        // Exact match is tainted.
        assert!(view.is_field_redacted("globals.log_level"));
        // True descendants ARE tainted (segment-aware predicate).
        assert!(view.is_field_redacted("globals.log_level.subfield"));
        // Sibling sharing a textual prefix is NOT tainted.
        assert!(!view.is_field_redacted("globals.log_level_extra"));
        // Bare helper exhibits the same behavior.
        for path in &cfg.redacted_fields {
            assert!(!is_redacted_ancestor_of(path, "globals.log_level_extra"));
            assert!(is_redacted_ancestor_of(path, "globals.log_level.subfield"));
        }
    }

    // ---------- bare ResolvedIntentDir Debug contract ----------

    #[test]
    fn bare_intent_dir_debug_prints_name_and_backend_verbatim() {
        // Pin the contract documented on `impl Debug for ResolvedIntentDir`:
        // `name` and `backend` are operator-controlled identifiers, not
        // secrets, and DO appear in the bare Debug output. Only string leaves
        // inside `backend_config` are defensively redacted.
        let dir = ResolvedIntentDir {
            name: "alpha-id".to_owned(),
            intent_dir: PathBuf::from("/i"),
            response_dir: PathBuf::from("/r"),
            workspace_dir: PathBuf::from("/w"),
            backend: "fake-selector".to_owned(),
            backend_config: json!({"api_key": "should-be-redacted"}),
        };
        let dbg = format!("{dir:?}");
        assert!(dbg.contains("alpha-id"), "name must appear verbatim: {dbg}");
        assert!(
            dbg.contains("fake-selector"),
            "backend must appear verbatim: {dbg}"
        );
        assert!(
            !dbg.contains("should-be-redacted"),
            "backend_config string leaves must be redacted: {dbg}"
        );
        assert!(
            dbg.contains(REDACTION_MARKER),
            "redaction marker must appear in backend_config: {dbg}"
        );
    }

    // ---------- LogLevel / LogFormat parsing ----------

    #[test]
    fn log_level_parses_each_valid_value_case_insensitively() {
        for (input, expected) in [
            ("error", LogLevel::Error),
            ("WARN", LogLevel::Warn),
            ("Info", LogLevel::Info),
            ("debug", LogLevel::Debug),
            ("TRACE", LogLevel::Trace),
        ] {
            assert_eq!(
                LogLevel::parse(input, "globals.log_level").expect("ok"),
                expected,
                "case {input}",
            );
        }
    }

    #[test]
    fn log_level_rejects_unknown_with_allowed_set_in_message() {
        let err =
            LogLevel::parse("verbose", "globals.log_level").expect_err("unknown level rejected");
        match err {
            ConfigError::Validation { diagnostics } => {
                assert_eq!(diagnostics.len(), 1);
                let msg = &diagnostics[0].message;
                assert!(msg.contains("verbose"), "msg should name the value: {msg}");
                assert!(msg.contains("trace"), "msg should list `trace`: {msg}");
                assert!(msg.contains("info"), "msg should list `info`: {msg}");
            }
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[test]
    fn log_format_parses_each_valid_value_case_insensitively() {
        assert_eq!(
            LogFormat::parse("text", "globals.log_format").expect("ok"),
            LogFormat::Text,
        );
        assert_eq!(
            LogFormat::parse("JSON", "globals.log_format").expect("ok"),
            LogFormat::Json,
        );
    }

    #[test]
    fn log_format_rejects_unknown_with_allowed_set_in_message() {
        let err =
            LogFormat::parse("logfmt", "globals.log_format").expect_err("unknown format rejected");
        match err {
            ConfigError::Validation { diagnostics } => {
                let msg = &diagnostics[0].message;
                assert!(msg.contains("logfmt"));
                assert!(msg.contains("text") && msg.contains("json"));
            }
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    // ---------- cancellation_deadline_secs ----------

    fn config_with_deadline(path: &Path, secs: &str) -> std::path::PathBuf {
        let doc = format!("schema_version = 1\n[globals]\ncancellation_deadline_secs = {secs}\n");
        write_config(path, "config.toml", &doc)
    }

    #[test]
    fn cancellation_deadline_valid_values_load() {
        for secs in ["1", "60", "3600"] {
            let tmp = TempDir::new().expect("tempdir");
            let path = config_with_deadline(tmp.path(), secs);
            let resolved = load(&path, &Registry::new()).expect(secs);
            assert_eq!(
                resolved.globals.cancellation_deadline_secs,
                NonZeroU32::new(secs.parse::<u32>().unwrap()).unwrap(),
            );
        }
    }

    #[test]
    fn cancellation_deadline_zero_is_validation_error() {
        let tmp = TempDir::new().expect("tempdir");
        let path = config_with_deadline(tmp.path(), "0");
        let err = load(&path, &Registry::new()).expect_err("zero rejected");
        match err {
            ConfigError::Validation { diagnostics } => {
                assert!(diagnostics.iter().any(|d| {
                    d.field_path == "globals.cancellation_deadline_secs"
                        && d.message.contains("≥ 1")
                }));
            }
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    // ---------- startup_summary_line ----------

    #[test]
    fn startup_summary_line_format_is_stable() {
        let cfg = ResolvedConfig {
            schema_version: 1,
            globals: ResolvedGlobals {
                state_db_path: PathBuf::from("/var/run/cr.db"),
                log_level: LogLevel::Info,
                log_format: LogFormat::Text,
                cancellation_deadline_secs: NonZeroU32::new(5).unwrap(),
            },
            intent_dirs: Vec::new(),
            redacted_fields: HashSet::new(),
            warnings: Vec::new(),
        };
        let line = startup_summary_line(&cfg);
        assert_eq!(
            line,
            "loaded 0 intent dir(s), schema_version=1, log_level=info, log_format=text, state_db_path=/var/run/cr.db",
        );
    }

    // ---------- per_dir_summary_lines redaction ----------

    #[test]
    fn per_dir_summary_lines_redact_interpolated_string_in_backend_config() {
        let cfg = ResolvedConfig {
            schema_version: 1,
            globals: ResolvedGlobals {
                state_db_path: PathBuf::from("/tmp/cr.db"),
                log_level: LogLevel::Info,
                log_format: LogFormat::Text,
                cancellation_deadline_secs: NonZeroU32::new(5).unwrap(),
            },
            intent_dirs: vec![ResolvedIntentDir {
                name: "alpha".to_owned(),
                intent_dir: PathBuf::from("/tmp/intents"),
                response_dir: PathBuf::from("/tmp/responses"),
                workspace_dir: PathBuf::from("/tmp/workspace"),
                backend: "fake".to_owned(),
                backend_config: json!({"model": "opus", "api_key": "hunter2"}),
            }],
            redacted_fields: {
                let mut s = HashSet::new();
                s.insert("intent_dirs[0].backend_config.api_key".to_owned());
                s
            },
            warnings: Vec::new(),
        };
        let lines = per_dir_summary_lines(&cfg);
        assert_eq!(lines.len(), 1);
        assert!(
            !lines[0].contains("hunter2"),
            "must not leak secret: {}",
            lines[0]
        );
        assert!(lines[0].contains(REDACTION_MARKER));
        // Non-redacted leaf passes through.
        assert!(lines[0].contains("opus"));
    }

    // ---------- ReloadOutcome ----------

    #[test]
    fn reload_returns_accepted_with_diff_for_valid_change() {
        let tmp = TempDir::new().expect("tempdir");
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&intents).expect("intents");
        std::fs::create_dir_all(&responses).expect("responses");

        let v1 = format!(
            "schema_version = 1\n\
             [globals]\n\
             log_level = \"info\"\n\
             [[intent_dirs]]\n\
             name = \"alpha\"\n\
             intent_dir = \"{i}\"\n\
             response_dir = \"{r}\"\n\
             workspace_dir = \"{w}\"\n\
             backend = \"fake\"\n\
             backend_config = {{ model = \"opus\" }}\n",
            i = intents.display(),
            r = responses.display(),
            w = tmp.path().display(),
        );
        let path = write_config(tmp.path(), "config.toml", &v1);
        let prior = load(&path, &registry_with("fake")).expect("v1 loads");

        // Bump log_level only.
        let v2 = v1.replace("log_level = \"info\"", "log_level = \"debug\"");
        write_config(tmp.path(), "config.toml", &v2);

        let outcome = reload(&path, &prior, &registry_with("fake")).expect("reload");
        match outcome {
            ReloadOutcome::Accepted(_, diff) => {
                assert_eq!(diff.globals_changed.log_level, Some(LogLevel::Debug));
                assert!(diff.dirs_added.is_empty());
                assert!(diff.dirs_removed.is_empty());
            }
            ReloadOutcome::Rejected(e) => panic!("expected Accepted, got {e:?}"),
        }
    }

    #[test]
    fn reload_returns_rejected_on_state_db_path_change() {
        let tmp = TempDir::new().expect("tempdir");
        let v1 = format!(
            "schema_version = 1\n[globals]\nstate_db_path = \"{}\"\n",
            "a.db"
        );
        let path = write_config(tmp.path(), "config.toml", &v1);
        let prior = load(&path, &Registry::new()).expect("v1 loads");

        let v2 = format!(
            "schema_version = 1\n[globals]\nstate_db_path = \"{}\"\n",
            "b.db"
        );
        write_config(tmp.path(), "config.toml", &v2);

        let outcome = reload(&path, &prior, &Registry::new()).expect("reload");
        match outcome {
            ReloadOutcome::Rejected(ConfigError::StateDbPathChanged { .. }) => {}
            ReloadOutcome::Rejected(other) => panic!("expected StateDbPathChanged, got {other:?}"),
            ReloadOutcome::Accepted(_, _) => panic!("expected Rejected"),
        }
    }

    // ---------- existing Phase 3 tests preserved ----------

    #[test]
    fn load_duplicate_name_returns_validation_error() {
        let tmp = TempDir::new().expect("tempdir");
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&intents).expect("intents");
        std::fs::create_dir_all(&responses).expect("responses");

        let doc = format!(
            "schema_version = 1\n\
             [[intent_dirs]]\n\
             name = \"dup\"\n\
             intent_dir = \"{i}\"\n\
             response_dir = \"{r}\"\n\
             workspace_dir = \"{w}\"\n\
             backend = \"fake\"\n\
             backend_config = {{ model = \"opus\" }}\n\
             [[intent_dirs]]\n\
             name = \"dup\"\n\
             intent_dir = \"{i}\"\n\
             response_dir = \"{r}\"\n\
             workspace_dir = \"{w}\"\n\
             backend = \"fake\"\n\
             backend_config = {{ model = \"opus\" }}\n",
            i = intents.display(),
            r = responses.display(),
            w = tmp.path().display(),
        );
        let path = write_config(tmp.path(), "config.toml", &doc);

        let err = load(&path, &registry_with("fake")).expect_err("duplicate name rejected");
        match err {
            ConfigError::Validation { diagnostics } => {
                assert!(!diagnostics.is_empty());
                assert!(
                    diagnostics
                        .iter()
                        .any(|d| d.message.contains("duplicate intent_dir name")),
                    "expected duplicate-name diagnostic, got {diagnostics:?}",
                );
            }
            other => panic!("expected Validation error, got {other:?}"),
        }
    }

    #[test]
    fn load_garbage_toml_returns_toml_error() {
        let mut tmp = NamedTempFile::new().expect("tempfile");
        tmp.write_all(b"[[unterminated\nname = \"x\"\n")
            .expect("write");
        tmp.flush().expect("flush");

        let err = load(tmp.path(), &Registry::new()).expect_err("garbage rejected");
        assert!(
            matches!(err, ConfigError::Toml { .. }),
            "expected ConfigError::Toml, got {err:?}",
        );
    }

    #[test]
    fn load_missing_path_returns_io_error() {
        let tmp = TempDir::new().expect("tempdir");
        let missing = tmp.path().join("does-not-exist.toml");

        let err = load(&missing, &Registry::new()).expect_err("missing file rejected");
        match err {
            ConfigError::Io { path, .. } => {
                assert!(path.contains("does-not-exist.toml"));
            }
            other => panic!("expected Io error, got {other:?}"),
        }
    }

    #[test]
    fn load_sorts_diagnostics_errors_first_then_field_path() {
        let tmp = TempDir::new().expect("tempdir");
        let shared = tmp.path().join("shared-intents");
        let r0 = tmp.path().join("r0");
        let r1 = tmp.path().join("r1");
        let r2 = tmp.path().join("r2");
        for d in [&shared, &r0, &r1, &r2] {
            std::fs::create_dir_all(d).expect("mkdir");
        }

        let doc = format!(
            "schema_version = 1\n\
             [[intent_dirs]]\n\
             name = \"a\"\n\
             intent_dir = \"{s}\"\n\
             response_dir = \"{r0}\"\n\
             workspace_dir = \"{w}\"\n\
             backend = \"fake\"\n\
             backend_config = {{ model = \"opus\" }}\n\
             [[intent_dirs]]\n\
             name = \"a\"\n\
             intent_dir = \"{s}\"\n\
             response_dir = \"{r1}\"\n\
             workspace_dir = \"{w}\"\n\
             backend = \"fake\"\n\
             backend_config = {{ model = \"opus\" }}\n\
             [[intent_dirs]]\n\
             name = \"b\"\n\
             intent_dir = \"{s}\"\n\
             response_dir = \"{r2}\"\n\
             workspace_dir = \"{w}\"\n\
             backend = \"missing\"\n\
             backend_config = {{ model = \"opus\" }}\n",
            s = shared.display(),
            r0 = r0.display(),
            r1 = r1.display(),
            r2 = r2.display(),
            w = tmp.path().display(),
        );
        let path = write_config(tmp.path(), "config.toml", &doc);

        let err = load(&path, &registry_with("fake")).expect_err("validation errors expected");
        let diagnostics = match err {
            ConfigError::Validation { diagnostics } => diagnostics,
            other => panic!("expected Validation error, got {other:?}"),
        };

        let first_warning = diagnostics
            .iter()
            .position(|d| d.severity == Severity::Warning);
        if let Some(boundary) = first_warning {
            assert!(diagnostics[..boundary]
                .iter()
                .all(|d| d.severity == Severity::Error));
            assert!(diagnostics[boundary..]
                .iter()
                .all(|d| d.severity == Severity::Warning));
        }

        for severity in [Severity::Error, Severity::Warning] {
            let paths: Vec<&str> = diagnostics
                .iter()
                .filter(|d| d.severity == severity)
                .map(|d| d.field_path.as_str())
                .collect();
            for window in paths.windows(2) {
                assert!(window[0] <= window[1]);
            }
        }

        assert!(diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error && d.field_path == "intent_dirs[1].name"));
        assert!(diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error && d.field_path == "intent_dirs[2].backend"));
        assert!(diagnostics.iter().any(|d| d.severity == Severity::Warning));
    }
}
