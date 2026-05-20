//! Cross-field validation and per-backend JSON Schema dispatch. Phase 3 of
//! plan 4.
//!
//! Per `.lore/work/plans/global-config-schema.md` steps 7-8: name
//! uniqueness (REQ-CONFIG-14), intent/response dir existence and writability
//! (REQ-CONFIG-13), overlap warnings (REQ-CONFIG-15), backend selector
//! lookup, and per-backend `backend_config` validation against the
//! registry's JSON Schema (REQ-CONFIG-8).
//!
//! Phase 3 collects across dirs so a config with three duplicate names
//! produces three diagnostics, not one (Phase C of REQ-CONFIG-23). Failure of
//! the path-existence or selector check for a single dir does not prevent
//! validation of other dirs, and per-backend schema validation runs only on
//! dirs whose selector resolved successfully.
//!
//! Phase 4 owns env-var interpolation. Phase 3 reads raw string values from
//! the parsed [`RawConfig`]; for relative paths this is the operator's
//! literal string. If a future phase needs interpolation BEFORE the
//! path-existence check (e.g., `intent_dir = "${BASE}/intents"` is required
//! to validate cleanly), the ordering between Phase 3 and Phase 4 will need
//! to be revisited; today the plan keeps them separate and we follow that.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value as JsonValue;
use toml::Value as TomlValue;

use super::error::{ConfigDiagnostic, Severity};
use super::parse::{resolve_relative, RawConfig, RawIntentDir};
use crate::backend::Registry;

/// Result of cross-field validation.
///
/// `errors` is non-empty when the config should be rejected; the load entry
/// point in [`super::load`] surfaces them via
/// [`super::error::ConfigError::Validation`]. `warnings` is reported alongside
/// but never blocks load (REQ-CONFIG-23a). Both vectors carry the same
/// [`ConfigDiagnostic`] shape.
#[derive(Debug, Clone, Default)]
pub struct ValidationOutcome {
    /// Fatal diagnostics. Non-empty means reject the load.
    pub errors: Vec<ConfigDiagnostic>,
    /// Non-blocking diagnostics (REQ-CONFIG-23a).
    pub warnings: Vec<ConfigDiagnostic>,
}

impl ValidationOutcome {
    /// True when no errors were collected. Warnings do not affect this.
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Run Phase 3 cross-field + per-backend schema validation.
///
/// Iterates every `[[intent_dirs]]` entry and collects diagnostics for:
///
/// 1. REQ-CONFIG-14 `name` uniqueness across the document.
/// 2. REQ-CONFIG-13 `intent_dir` existence (must be a readable directory after
///    [`resolve_relative`]), `response_dir` writability (created via
///    [`std::fs::create_dir_all`] then probed with a temp file), and
///    `workspace_dir` existence (must be a pre-existing readable directory).
/// 3. REQ-CONFIG-13 backend selector lookup against `registry`.
/// 4. REQ-CONFIG-15 path overlap across dirs (warning, not fatal).
/// 5. REQ-CONFIG-8 per-backend `backend_config` JSON Schema validation, run
///    only for dirs whose selector resolved.
///
/// The function is collect-all per phase: every dir is visited and every
/// detected violation lands in [`ValidationOutcome`]. The two phases
/// (cross-field then schema) are still ordered so a dir with an unknown
/// selector does not produce a useless schema diagnostic.
#[must_use]
pub(crate) fn validate_cross_field(
    raw: &RawConfig,
    config_dir: &Path,
    registry: &Registry,
) -> ValidationOutcome {
    let mut outcome = ValidationOutcome::default();

    // Phase 3a: per-dir checks. Track which dirs had a recognized selector so
    // Phase 3b (schema validation) can skip the rest.
    let mut name_first_index: HashMap<&str, usize> = HashMap::new();
    let mut selector_ok: Vec<bool> = Vec::with_capacity(raw.intent_dirs.len());
    // For overlap checks: collect canonicalized paths only when the path
    // exists. (intent_dir paths that failed existence are skipped to avoid
    // double-reporting; response_dir paths are canonicalized after
    // create_dir_all so they should normally exist.)
    let mut canonical_paths: Vec<(PathBuf, String, &'static str, String)> = Vec::new();

    for (i, dir) in raw.intent_dirs.iter().enumerate() {
        // 1. Name uniqueness (REQ-CONFIG-14).
        check_name_uniqueness(dir, i, &mut name_first_index, &mut outcome.errors, raw);

        // 2. intent_dir existence (REQ-CONFIG-13).
        let intent_resolved = resolve_relative(&dir.intent_dir, config_dir);
        let intent_ok = check_intent_dir(&intent_resolved, dir, i, &mut outcome.errors);
        if intent_ok {
            push_canonical(
                &intent_resolved,
                &dir.name,
                "intent_dir",
                i,
                &mut canonical_paths,
                &mut outcome.warnings,
            );
        }

        // 3. response_dir create + writability (REQ-CONFIG-13).
        let response_resolved = resolve_relative(&dir.response_dir, config_dir);
        let response_ok = check_response_dir(&response_resolved, dir, i, &mut outcome.errors);
        if response_ok {
            push_canonical(
                &response_resolved,
                &dir.name,
                "response_dir",
                i,
                &mut canonical_paths,
                &mut outcome.warnings,
            );
        }

        // 4. workspace_dir existence (REQ-CONFIG-13).
        let workspace_resolved = resolve_relative(&dir.workspace_dir, config_dir);
        let workspace_ok = check_workspace_dir(&workspace_resolved, dir, i, &mut outcome.errors);
        if workspace_ok {
            push_canonical(
                &workspace_resolved,
                &dir.name,
                "workspace_dir",
                i,
                &mut canonical_paths,
                &mut outcome.warnings,
            );
        }

        // 5. Backend selector lookup (REQ-CONFIG-13).
        let lookup_ok = check_backend_selector(dir, i, registry, &mut outcome.errors);
        selector_ok.push(lookup_ok);
    }

    // 6. Overlap detection (REQ-CONFIG-15) — warning only.
    detect_overlaps(&canonical_paths, &mut outcome.warnings);

    // Phase 3b: per-backend schema validation, only for dirs whose selector
    // resolved (REQ-CONFIG-8).
    for (i, dir) in raw.intent_dirs.iter().enumerate() {
        if selector_ok[i] {
            validate_backend_config(i, dir, registry, &mut outcome.errors);
        }
    }

    outcome
}

// ---------- name uniqueness ----------

fn check_name_uniqueness<'a>(
    dir: &'a RawIntentDir,
    index: usize,
    name_first_index: &mut HashMap<&'a str, usize>,
    errors: &mut Vec<ConfigDiagnostic>,
    raw: &'a RawConfig,
) {
    if let Some(prior) = name_first_index.get(dir.name.as_str()).copied() {
        // The prior dir's name carries the same value, but reading it from
        // `raw` makes the assertion explicit.
        let prior_name = &raw.intent_dirs[prior].name;
        errors.push(ConfigDiagnostic {
            severity: Severity::Error,
            field_path: format!("intent_dirs[{index}].name"),
            message: format!(
                "duplicate intent_dir name `{}`; first occurrence at intent_dirs[{prior}].name (`{prior_name}`)",
                dir.name
            ),
            location: None,
        });
    } else {
        name_first_index.insert(dir.name.as_str(), index);
    }
}

// ---------- intent_dir existence ----------

fn check_intent_dir(
    resolved: &Path,
    dir: &RawIntentDir,
    index: usize,
    errors: &mut Vec<ConfigDiagnostic>,
) -> bool {
    match std::fs::metadata(resolved) {
        Ok(meta) if meta.is_dir() => true,
        Ok(_) => {
            errors.push(ConfigDiagnostic {
                severity: Severity::Error,
                field_path: format!("intent_dirs[{index}].intent_dir"),
                message: format!(
                    "intent_dir for `{}` exists but is not a directory: {}",
                    dir.name,
                    resolved.display()
                ),
                location: None,
            });
            false
        }
        Err(e) => {
            errors.push(ConfigDiagnostic {
                severity: Severity::Error,
                field_path: format!("intent_dirs[{index}].intent_dir"),
                message: format!(
                    "intent_dir for `{}` is not accessible ({}): {}",
                    dir.name,
                    e.kind(),
                    resolved.display()
                ),
                location: None,
            });
            false
        }
    }
}

// ---------- response_dir create + write probe ----------

fn check_response_dir(
    resolved: &Path,
    dir: &RawIntentDir,
    index: usize,
    errors: &mut Vec<ConfigDiagnostic>,
) -> bool {
    if let Err(e) = std::fs::create_dir_all(resolved) {
        errors.push(ConfigDiagnostic {
            severity: Severity::Error,
            field_path: format!("intent_dirs[{index}].response_dir"),
            message: format!(
                "response_dir for `{}` could not be created ({}): {}",
                dir.name,
                e.kind(),
                resolved.display()
            ),
            location: None,
        });
        return false;
    }

    // Best-effort write probe: create then delete a uniquely-named file. The
    // probe can race with the directory being deleted between probe and use;
    // we accept that — it's a load-time sanity check, not a guarantee.
    let pid = std::process::id();
    let probe_name = format!(".commission-runner-probe-{pid}-{index}");
    let probe_path = resolved.join(probe_name);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path)
    {
        Ok(file) => {
            drop(file);
            // Best-effort cleanup. Failure here is non-fatal: the file would
            // be a stray dotfile under the response dir but the operator's
            // permissions are clearly fine.
            let _ = std::fs::remove_file(&probe_path);
            true
        }
        Err(e) => {
            errors.push(ConfigDiagnostic {
                severity: Severity::Error,
                field_path: format!("intent_dirs[{index}].response_dir"),
                message: format!(
                    "response_dir for `{}` is not writable ({}): {}",
                    dir.name,
                    e.kind(),
                    resolved.display()
                ),
                location: None,
            });
            false
        }
    }
}

// ---------- workspace_dir existence ----------

/// Check that `workspace_dir` exists and is a directory.
///
/// Unlike `response_dir`, we do NOT create it: the workspace is pre-existing
/// project territory. If it is absent the operator made a configuration error
/// and should fix it rather than having the runner silently create a new,
/// empty directory in an unexpected location.
fn check_workspace_dir(
    resolved: &Path,
    dir: &RawIntentDir,
    index: usize,
    errors: &mut Vec<ConfigDiagnostic>,
) -> bool {
    match std::fs::metadata(resolved) {
        Ok(meta) if meta.is_dir() => true,
        Ok(_) => {
            errors.push(ConfigDiagnostic {
                severity: Severity::Error,
                field_path: format!("intent_dirs[{index}].workspace_dir"),
                message: format!(
                    "workspace_dir for `{}` exists but is not a directory: {}",
                    dir.name,
                    resolved.display()
                ),
                location: None,
            });
            false
        }
        Err(e) => {
            errors.push(ConfigDiagnostic {
                severity: Severity::Error,
                field_path: format!("intent_dirs[{index}].workspace_dir"),
                message: format!(
                    "workspace_dir for `{}` is not accessible ({}): {}",
                    dir.name,
                    e.kind(),
                    resolved.display()
                ),
                location: None,
            });
            false
        }
    }
}

// ---------- backend selector lookup ----------

fn check_backend_selector(
    dir: &RawIntentDir,
    index: usize,
    registry: &Registry,
    errors: &mut Vec<ConfigDiagnostic>,
) -> bool {
    if registry.lookup(&dir.backend).is_ok() {
        true
    } else {
        errors.push(ConfigDiagnostic {
            severity: Severity::Error,
            field_path: format!("intent_dirs[{index}].backend"),
            message: format!(
                "unknown backend selector `{}` for dir `{}`",
                dir.backend, dir.name
            ),
            location: None,
        });
        false
    }
}

// ---------- overlap detection ----------

/// Canonicalize `resolved` and record it for overlap detection.
///
/// On Linux, `canonicalize` can fail on a path that previously passed the
/// existence/writability check: an ancestor may deny `EACCES`, a symlink may
/// have entered an `ELOOP` cycle, or a TOCTOU race may have removed the
/// directory between probe and canonicalize. Silently dropping the path
/// would let REQ-CONFIG-15 overlap detection miss overlaps involving this
/// dir without surfacing anything to the operator. Instead, we emit a
/// warning naming the field and the underlying I/O error. The dir still
/// loads (overlap detection is best-effort, not a fatal check).
fn push_canonical(
    resolved: &Path,
    dir_name: &str,
    field: &'static str,
    index: usize,
    out: &mut Vec<(PathBuf, String, &'static str, String)>,
    warnings: &mut Vec<ConfigDiagnostic>,
) {
    match std::fs::canonicalize(resolved) {
        Ok(canonical) => {
            out.push((
                canonical,
                dir_name.to_owned(),
                field,
                format!("intent_dirs[{index}].{field}"),
            ));
        }
        Err(e) => {
            warnings.push(ConfigDiagnostic::new(
                Severity::Warning,
                format!("intent_dirs[{index}].{field}"),
                format!("overlap detection skipped: canonicalize failed: {e}"),
            ));
        }
    }
}

fn detect_overlaps(
    canonical_paths: &[(PathBuf, String, &'static str, String)],
    warnings: &mut Vec<ConfigDiagnostic>,
) {
    // O(n^2) is fine: per spec, n is the count of intent_dirs entries — small
    // by construction. The natural ordering (i < j) prevents reporting the
    // same pair twice.
    for i in 0..canonical_paths.len() {
        for j in (i + 1)..canonical_paths.len() {
            let (path_i, name_i, field_i, _path_label_i) = &canonical_paths[i];
            let (path_j, name_j, field_j, path_label_j) = &canonical_paths[j];
            if path_i != path_j {
                continue;
            }
            // Skip when both labels point at the same dir+field (shouldn't
            // happen, but defensive: we'd otherwise warn about a dir
            // overlapping itself).
            if name_i == name_j && field_i == field_j {
                continue;
            }
            warnings.push(ConfigDiagnostic {
                severity: Severity::Warning,
                field_path: path_label_j.clone(),
                message: format!(
                    "{field_j} for `{name_j}` resolves to the same path as {field_i} for `{name_i}` ({})",
                    path_i.display()
                ),
                location: None,
            });
        }
    }
}

// ---------- per-backend JSON Schema validation ----------

fn validate_backend_config(
    dir_index: usize,
    dir: &RawIntentDir,
    registry: &Registry,
    errors: &mut Vec<ConfigDiagnostic>,
) {
    // The selector was already verified by check_backend_selector; lookup
    // failure here would be a logic bug. Match conservatively anyway.
    let Ok(entry) = registry.lookup(&dir.backend) else {
        return;
    };

    let json_value = toml_to_json(&dir.backend_config);
    if let Err(err) = entry.validate_config(&json_value) {
        for schema_err in &err.errors {
            // jsonschema pointers look like `/foo/bar` or empty for the root.
            // Translate to dotted form rooted at the field's path.
            let suffix = pointer_to_suffix(&schema_err.pointer);
            let field_path = format!("intent_dirs[{dir_index}].backend_config{suffix}");
            errors.push(ConfigDiagnostic {
                severity: Severity::Error,
                field_path,
                // The jsonschema crate's message can include the offending
                // value, but for backend_config we trust the schema-author's
                // wording (no env interpolation has happened yet, so the
                // value is the literal TOML — phase 4 will re-check the
                // post-interpolation pass and apply redaction there).
                message: format!(
                    "backend_config for `{}` failed schema validation: {}",
                    dir.name, schema_err.message
                ),
                location: None,
            });
        }
    }
}

/// Convert a JSON Pointer (`/foo/bar/0`) into a dotted/bracketed suffix
/// (`.foo.bar[0]`). Empty pointer (root) yields the empty string.
fn pointer_to_suffix(pointer: &str) -> String {
    if pointer.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for segment in pointer.trim_start_matches('/').split('/') {
        // Per RFC 6901: `~1` decodes to `/`, `~0` decodes to `~`. Decode in
        // that order.
        let decoded = segment.replace("~1", "/").replace("~0", "~");
        if decoded.chars().all(|c| c.is_ascii_digit()) && !decoded.is_empty() {
            out.push('[');
            out.push_str(&decoded);
            out.push(']');
        } else {
            out.push('.');
            out.push_str(&decoded);
        }
    }
    out
}

/// Convert a [`toml::Value`] into a [`serde_json::Value`].
///
/// The two value types are structurally similar; the only non-trivial case is
/// TOML datetimes, which JSON does not have a native type for. We render them
/// as RFC 3339 strings via the TOML datetime's `Display` impl, matching the
/// plan step 8 note. Backend config schemas in this project should not declare
/// datetime fields anyway — there is no use case yet.
pub(crate) fn toml_to_json(value: &TomlValue) -> JsonValue {
    match value {
        TomlValue::String(s) => JsonValue::String(s.clone()),
        TomlValue::Integer(i) => JsonValue::Number((*i).into()),
        TomlValue::Float(f) => {
            serde_json::Number::from_f64(*f).map_or(JsonValue::Null, JsonValue::Number)
        }
        TomlValue::Boolean(b) => JsonValue::Bool(*b),
        TomlValue::Datetime(dt) => JsonValue::String(dt.to_string()),
        TomlValue::Array(items) => JsonValue::Array(items.iter().map(toml_to_json).collect()),
        TomlValue::Table(table) => {
            let mut map = serde_json::Map::with_capacity(table.len());
            for (k, v) in table {
                map.insert(k.clone(), toml_to_json(v));
            }
            JsonValue::Object(map)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;
    use tempfile::TempDir;

    use crate::backend::registry::BoxedFactory;
    use crate::backend::{
        Backend, BackendEntry, BackendError, Registry, ResolvedIntent, RunSummary, TurnSink,
    };
    use async_trait::async_trait;
    use tokio_util::sync::CancellationToken;

    // ---------- shared fixtures ----------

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
                "model": { "type": "string" }
            },
            "required": ["model"],
            "additionalProperties": false
        });
        let entry = BackendEntry::new(factory, schema, vec![]).expect("schema compiles");
        r.register(selector, entry).expect("register");
        r
    }

    fn make_dir(
        name: &str,
        intent_dir: &str,
        response_dir: &str,
        workspace_dir: &str,
        backend: &str,
        backend_config: &TomlValue,
    ) -> RawIntentDir {
        // Build via TOML round-trip so the private field set stays in sync
        // with the module under test. Constructing RawIntentDir literally
        // would require crate-private access we don't have in tests.
        let bc_inline = toml_value_to_inline(backend_config);
        let toml_doc = format!(
            "name = \"{name}\"\nintent_dir = \"{intent_dir}\"\nresponse_dir = \"{response_dir}\"\nworkspace_dir = \"{workspace_dir}\"\nbackend = \"{backend}\"\nbackend_config = {bc_inline}"
        );
        toml::from_str::<RawIntentDir>(&toml_doc).expect("RawIntentDir parses")
    }

    fn raw_with(dirs: &[RawIntentDir]) -> RawConfig {
        use std::fmt::Write as _;
        // We don't have a crate-public constructor for RawConfig (the
        // strongly-typed shape is parser-internal). Build a TOML document
        // and round-trip through the parser. Same trick as make_dir: keeps
        // tests honest about what the parser actually accepts.
        let mut doc = String::from("schema_version = 1\n");
        for dir in dirs {
            let bc_inline = toml_value_to_inline(&dir.backend_config);
            let name = &dir.name;
            let intent_dir = &dir.intent_dir;
            let response_dir = &dir.response_dir;
            let workspace_dir = &dir.workspace_dir;
            let backend = &dir.backend;
            // write! into a String never fails; the let-binding silences the
            // must-use without forcing unwrap.
            let _ = write!(
                doc,
                "[[intent_dirs]]\nname = \"{name}\"\nintent_dir = \"{intent_dir}\"\nresponse_dir = \"{response_dir}\"\nworkspace_dir = \"{workspace_dir}\"\nbackend = \"{backend}\"\nbackend_config = {bc_inline}\n",
            );
        }
        toml::from_str::<RawConfig>(&doc).expect("RawConfig parses")
    }

    fn toml_value_to_inline(v: &TomlValue) -> String {
        match v {
            TomlValue::Table(t) => {
                let pairs: Vec<String> = t
                    .iter()
                    .map(|(k, val)| format!("{k} = {}", toml_value_to_inline(val)))
                    .collect();
                format!("{{ {} }}", pairs.join(", "))
            }
            TomlValue::Array(items) => {
                let parts: Vec<String> = items.iter().map(toml_value_to_inline).collect();
                format!("[{}]", parts.join(", "))
            }
            TomlValue::String(s) => format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")),
            TomlValue::Integer(i) => i.to_string(),
            TomlValue::Float(f) => f.to_string(),
            TomlValue::Boolean(b) => b.to_string(),
            TomlValue::Datetime(dt) => format!("\"{dt}\""),
        }
    }

    fn ok_config_block() -> TomlValue {
        let mut t = toml::map::Map::new();
        t.insert("model".into(), TomlValue::String("opus".into()));
        TomlValue::Table(t)
    }

    fn empty_config_block() -> TomlValue {
        TomlValue::Table(toml::map::Map::new())
    }

    // ---------- name uniqueness (REQ-CONFIG-14) ----------

    #[test]
    fn duplicate_name_produces_fatal_referencing_both() {
        let tmp = TempDir::new().unwrap();
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&intents).unwrap();
        std::fs::create_dir_all(&responses).unwrap();
        let intents_str = intents.display().to_string();
        let responses_str = responses.display().to_string();

        let raw = raw_with(&[
            make_dir(
                "dup",
                &intents_str,
                &responses_str,
                tmp.path().to_str().unwrap(),
                "fake",
                &ok_config_block(),
            ),
            make_dir(
                "dup",
                &intents_str,
                &responses_str,
                tmp.path().to_str().unwrap(),
                "fake",
                &ok_config_block(),
            ),
        ]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));

        let dup_errors: Vec<_> = outcome
            .errors
            .iter()
            .filter(|d| d.field_path == "intent_dirs[1].name")
            .collect();
        assert_eq!(
            dup_errors.len(),
            1,
            "exactly one duplicate diagnostic at index 1"
        );
        assert!(dup_errors[0].message.contains("intent_dirs[0]"));
        assert!(dup_errors[0].message.contains("dup"));
    }

    #[test]
    fn three_duplicates_produce_three_diagnostics() {
        let tmp = TempDir::new().unwrap();
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&intents).unwrap();
        std::fs::create_dir_all(&responses).unwrap();
        let intents_str = intents.display().to_string();
        let responses_str = responses.display().to_string();

        let raw = raw_with(&[
            make_dir(
                "a",
                &intents_str,
                &responses_str,
                tmp.path().to_str().unwrap(),
                "fake",
                &ok_config_block(),
            ),
            make_dir(
                "a",
                &intents_str,
                &responses_str,
                tmp.path().to_str().unwrap(),
                "fake",
                &ok_config_block(),
            ),
            make_dir(
                "a",
                &intents_str,
                &responses_str,
                tmp.path().to_str().unwrap(),
                "fake",
                &ok_config_block(),
            ),
            make_dir(
                "a",
                &intents_str,
                &responses_str,
                tmp.path().to_str().unwrap(),
                "fake",
                &ok_config_block(),
            ),
        ]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));

        // First entry seeds the index; entries 1, 2, 3 each fire.
        let dup_count = outcome
            .errors
            .iter()
            .filter(|d| d.message.contains("duplicate intent_dir name"))
            .count();
        assert_eq!(dup_count, 3, "expected 3 duplicate diagnostics");
    }

    // ---------- intent_dir existence (REQ-CONFIG-13) ----------

    #[test]
    fn missing_intent_dir_is_fatal() {
        let tmp = TempDir::new().unwrap();
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&responses).unwrap();

        let raw = raw_with(&[make_dir(
            "x",
            "does-not-exist",
            &responses.display().to_string(),
            tmp.path().to_str().unwrap(),
            "fake",
            &ok_config_block(),
        )]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));

        assert!(
            outcome
                .errors
                .iter()
                .any(|d| d.field_path == "intent_dirs[0].intent_dir"),
            "expected fatal diagnostic on missing intent_dir, got {:?}",
            outcome.errors
        );
    }

    #[test]
    fn intent_dir_pointing_at_file_is_fatal() {
        let tmp = TempDir::new().unwrap();
        let intent_as_file = tmp.path().join("im-a-file");
        std::fs::write(&intent_as_file, "not a dir").unwrap();
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&responses).unwrap();

        let raw = raw_with(&[make_dir(
            "x",
            &intent_as_file.display().to_string(),
            &responses.display().to_string(),
            tmp.path().to_str().unwrap(),
            "fake",
            &ok_config_block(),
        )]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));

        assert!(outcome
            .errors
            .iter()
            .any(|d| d.field_path == "intent_dirs[0].intent_dir"));
    }

    #[test]
    fn response_dir_is_created_when_missing() {
        let tmp = TempDir::new().unwrap();
        let intents = tmp.path().join("intents");
        std::fs::create_dir_all(&intents).unwrap();
        // response_dir nested under tmp doesn't exist yet.
        let responses = tmp.path().join("nested/responses");

        let raw = raw_with(&[make_dir(
            "x",
            &intents.display().to_string(),
            &responses.display().to_string(),
            tmp.path().to_str().unwrap(),
            "fake",
            &ok_config_block(),
        )]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));
        assert!(
            outcome.is_ok(),
            "missing-but-creatable response_dir should not error: {:?}",
            outcome.errors
        );
        assert!(responses.exists(), "create_dir_all should have run");
    }

    #[cfg(unix)]
    #[test]
    fn read_only_response_dir_is_fatal() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let intents = tmp.path().join("intents");
        std::fs::create_dir_all(&intents).unwrap();

        // Create the response_dir with mode 0o555 (read+execute, no write).
        let responses = tmp.path().join("ro-responses");
        std::fs::create_dir_all(&responses).unwrap();
        let mut perms = std::fs::metadata(&responses).unwrap().permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(&responses, perms).unwrap();

        let raw = raw_with(&[make_dir(
            "x",
            &intents.display().to_string(),
            &responses.display().to_string(),
            tmp.path().to_str().unwrap(),
            "fake",
            &ok_config_block(),
        )]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));

        // Restore permissions so TempDir can clean up.
        let mut perms = std::fs::metadata(&responses).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&responses, perms).unwrap();

        assert!(
            outcome
                .errors
                .iter()
                .any(|d| d.field_path == "intent_dirs[0].response_dir"
                    && d.message.contains("not writable")),
            "expected write-probe failure, got {:?}",
            outcome.errors
        );
    }

    // ---------- overlap (REQ-CONFIG-15) ----------

    #[test]
    fn overlapping_intent_dirs_produce_warning_not_error() {
        let tmp = TempDir::new().unwrap();
        let shared = tmp.path().join("shared-intents");
        std::fs::create_dir_all(&shared).unwrap();
        let r1 = tmp.path().join("r1");
        let r2 = tmp.path().join("r2");
        std::fs::create_dir_all(&r1).unwrap();
        std::fs::create_dir_all(&r2).unwrap();

        let raw = raw_with(&[
            make_dir(
                "a",
                &shared.display().to_string(),
                &r1.display().to_string(),
                tmp.path().to_str().unwrap(),
                "fake",
                &ok_config_block(),
            ),
            make_dir(
                "b",
                &shared.display().to_string(),
                &r2.display().to_string(),
                tmp.path().to_str().unwrap(),
                "fake",
                &ok_config_block(),
            ),
        ]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));

        assert!(
            outcome.errors.is_empty(),
            "overlap is a warning, not a fatal: {:?}",
            outcome.errors
        );
        assert!(
            !outcome.warnings.is_empty(),
            "expected at least one overlap warning"
        );
        let w = &outcome.warnings[0];
        assert_eq!(w.severity, Severity::Warning);
        assert!(
            w.message.contains('a'),
            "warning should name dir `a`: {}",
            w.message
        );
        assert!(
            w.message.contains('b'),
            "warning should name dir `b`: {}",
            w.message
        );
    }

    // ---------- backend selector (REQ-CONFIG-13) ----------

    #[test]
    fn unknown_backend_selector_is_fatal() {
        let tmp = TempDir::new().unwrap();
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&intents).unwrap();
        std::fs::create_dir_all(&responses).unwrap();

        let raw = raw_with(&[make_dir(
            "x",
            &intents.display().to_string(),
            &responses.display().to_string(),
            tmp.path().to_str().unwrap(),
            "missing",
            &ok_config_block(),
        )]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));

        let hit = outcome
            .errors
            .iter()
            .find(|d| d.field_path == "intent_dirs[0].backend")
            .expect("expected unknown-backend diagnostic");
        assert!(hit.message.contains("missing"));
        assert!(hit.message.contains("`x`"));
    }

    // ---------- per-backend schema validation (REQ-CONFIG-8) ----------

    #[test]
    fn schema_conforming_backend_config_passes() {
        let tmp = TempDir::new().unwrap();
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&intents).unwrap();
        std::fs::create_dir_all(&responses).unwrap();

        let raw = raw_with(&[make_dir(
            "x",
            &intents.display().to_string(),
            &responses.display().to_string(),
            tmp.path().to_str().unwrap(),
            "fake",
            &ok_config_block(),
        )]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));
        assert!(
            outcome.is_ok(),
            "expected clean validation: {:?}",
            outcome.errors
        );
    }

    #[test]
    fn schema_violating_backend_config_is_fatal_with_field_path() {
        let tmp = TempDir::new().unwrap();
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&intents).unwrap();
        std::fs::create_dir_all(&responses).unwrap();

        // Empty backend_config: the test schema requires `model`.
        let raw = raw_with(&[make_dir(
            "x",
            &intents.display().to_string(),
            &responses.display().to_string(),
            tmp.path().to_str().unwrap(),
            "fake",
            &empty_config_block(),
        )]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));

        let hit = outcome
            .errors
            .iter()
            .find(|d| d.field_path.starts_with("intent_dirs[0].backend_config"))
            .unwrap_or_else(|| panic!("expected schema diagnostic, got {:?}", outcome.errors));
        assert!(hit.message.contains("schema validation"));
    }

    #[test]
    fn schema_validation_skipped_for_unknown_selector() {
        // A dir with an unknown selector should not produce schema diagnostics
        // — we already know the selector is unresolved.
        let tmp = TempDir::new().unwrap();
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&intents).unwrap();
        std::fs::create_dir_all(&responses).unwrap();

        let raw = raw_with(&[make_dir(
            "x",
            &intents.display().to_string(),
            &responses.display().to_string(),
            tmp.path().to_str().unwrap(),
            "missing",
            &empty_config_block(),
        )]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));

        let schema_diags: Vec<_> = outcome
            .errors
            .iter()
            .filter(|d| d.field_path.contains("backend_config"))
            .collect();
        assert!(
            schema_diags.is_empty(),
            "unknown selector should suppress schema validation, got {schema_diags:?}"
        );
    }

    // ---------- pointer translation ----------

    // ---------- workspace_dir existence ----------

    #[test]
    fn missing_workspace_dir_is_fatal() {
        let tmp = TempDir::new().unwrap();
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        std::fs::create_dir_all(&intents).unwrap();
        std::fs::create_dir_all(&responses).unwrap();

        let raw = raw_with(&[make_dir(
            "x",
            &intents.display().to_string(),
            &responses.display().to_string(),
            "does-not-exist",
            "fake",
            &ok_config_block(),
        )]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));

        assert!(
            outcome
                .errors
                .iter()
                .any(|d| d.field_path == "intent_dirs[0].workspace_dir"),
            "expected fatal diagnostic on missing workspace_dir, got {:?}",
            outcome.errors
        );
    }

    #[test]
    fn workspace_dir_pointing_at_file_is_fatal() {
        let tmp = TempDir::new().unwrap();
        let intents = tmp.path().join("intents");
        let responses = tmp.path().join("responses");
        let workspace_as_file = tmp.path().join("im-a-file");
        std::fs::create_dir_all(&intents).unwrap();
        std::fs::create_dir_all(&responses).unwrap();
        std::fs::write(&workspace_as_file, "not a dir").unwrap();

        let raw = raw_with(&[make_dir(
            "x",
            &intents.display().to_string(),
            &responses.display().to_string(),
            &workspace_as_file.display().to_string(),
            "fake",
            &ok_config_block(),
        )]);

        let outcome = validate_cross_field(&raw, tmp.path(), &registry_with("fake"));

        assert!(
            outcome
                .errors
                .iter()
                .any(|d| d.field_path == "intent_dirs[0].workspace_dir"),
            "expected fatal diagnostic when workspace_dir is a file, got {:?}",
            outcome.errors
        );
    }

    // ---------- pointer translation ----------

    #[test]
    fn pointer_to_suffix_handles_root_and_segments() {
        assert_eq!(pointer_to_suffix(""), "");
        assert_eq!(pointer_to_suffix("/foo"), ".foo");
        assert_eq!(pointer_to_suffix("/foo/bar"), ".foo.bar");
        assert_eq!(pointer_to_suffix("/foo/0"), ".foo[0]");
        assert_eq!(pointer_to_suffix("/0"), "[0]");
        // RFC 6901 escapes.
        assert_eq!(pointer_to_suffix("/a~1b"), ".a/b");
        assert_eq!(pointer_to_suffix("/a~0b"), ".a~b");
    }

    #[test]
    fn toml_to_json_translates_scalars_and_collections() {
        let mut t = toml::map::Map::new();
        t.insert("s".into(), TomlValue::String("hi".into()));
        t.insert("i".into(), TomlValue::Integer(7));
        t.insert("b".into(), TomlValue::Boolean(true));
        t.insert(
            "arr".into(),
            TomlValue::Array(vec![TomlValue::Integer(1), TomlValue::Integer(2)]),
        );
        let v = toml_to_json(&TomlValue::Table(t));
        assert_eq!(v["s"], json!("hi"));
        assert_eq!(v["i"], json!(7));
        assert_eq!(v["b"], json!(true));
        assert_eq!(v["arr"], json!([1, 2]));
    }

    #[test]
    fn toml_to_json_renders_datetime_as_rfc3339_string() {
        // Parse a TOML doc carrying an offset datetime; `toml::Value::Datetime`
        // is the only branch JSON has no native shape for, so the conversion
        // takes the `Display` path. We assert on the structural shape (string)
        // and on RFC 3339 markers (`T`, `Z`-or-offset) rather than literal
        // bytes — the TOML crate's `Display` is stable but verbose.
        let parsed: TomlValue = "ts = 1979-05-27T07:32:00Z"
            .parse()
            .expect("toml datetime parses");
        let dt = parsed
            .as_table()
            .and_then(|t| t.get("ts"))
            .expect("`ts` present");
        assert!(matches!(dt, TomlValue::Datetime(_)));
        let v = toml_to_json(dt);
        let s = v.as_str().expect("datetime maps to JSON string");
        assert!(s.contains('T'), "expected RFC 3339 `T` separator: {s}");
        assert!(
            s.contains('Z') || s.contains('+') || s.contains('-'),
            "expected RFC 3339 offset marker: {s}"
        );
        assert!(s.starts_with("1979-05-27"), "expected date prefix: {s}");
    }

    #[test]
    fn toml_to_json_round_trips_nested_table() {
        let mut inner = toml::map::Map::new();
        inner.insert("inner".into(), TomlValue::String("x".into()));
        let mut outer = toml::map::Map::new();
        outer.insert("outer".into(), TomlValue::Table(inner));
        let v = toml_to_json(&TomlValue::Table(outer));
        assert_eq!(v, json!({ "outer": { "inner": "x" } }));
    }

    #[test]
    fn toml_to_json_preserves_finite_float() {
        let v = toml_to_json(&TomlValue::Float(2.5));
        // Compare via f64 to avoid format quirks; the conversion should not
        // collapse a finite float to Null.
        assert_eq!(v.as_f64(), Some(2.5));
    }

    /// Pin REQ-CONFIG-15: when `canonicalize` fails on a path that previously
    /// passed the existence/writability check, the validator must surface a
    /// warning rather than silently dropping the path from overlap detection.
    ///
    /// We exercise the warning path directly by calling `push_canonical` with
    /// a path that does not exist on disk. `canonicalize` returns `Err` and
    /// the function must record a warning. (Triggering the same condition
    /// through `validate_cross_field` requires racing the existence check
    /// against the canonicalize call; the public outcome is identical.)
    #[test]
    fn push_canonical_emits_warning_when_canonicalize_fails() {
        let tmp = TempDir::new().unwrap();
        // Path that doesn't exist: canonicalize returns ENOENT.
        let missing = tmp.path().join("does-not-exist");
        let mut out: Vec<(PathBuf, String, &'static str, String)> = Vec::new();
        let mut warnings: Vec<ConfigDiagnostic> = Vec::new();

        push_canonical(&missing, "alpha", "intent_dir", 0, &mut out, &mut warnings);

        assert!(out.is_empty(), "no canonical path should be recorded");
        assert_eq!(warnings.len(), 1, "exactly one warning expected");
        let w = &warnings[0];
        assert_eq!(w.severity, Severity::Warning);
        assert_eq!(w.field_path, "intent_dirs[0].intent_dir");
        assert!(
            w.message.contains("overlap detection skipped"),
            "warning message should explain the skip: {}",
            w.message,
        );
        assert!(
            w.message.contains("canonicalize failed"),
            "warning message should name the operation: {}",
            w.message,
        );
    }
}
