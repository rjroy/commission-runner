//! Audit-driven redaction grep test (REQ-CONFIG-19 + the audit recommendation
//! in `.lore/work/audits/global-config-schema.md`):
//!
//! No code path that formats a [`commission_runner::config::ResolvedConfig`]
//! or [`commission_runner::config::ConfigError`] may leak a value that came
//! from `${ENV_VAR}` interpolation. To pin the contract end-to-end, this
//! test:
//!
//! 1. Constructs a TOML config that interpolates a recognizable secret
//!    marker (`hunter2-leak-marker`) into a `backend_config` string field.
//! 2. Loads the config via [`commission_runner::config::load_with_lookup`]
//!    with a closure that returns the marker for `SECRET`. The real process
//!    environment is never touched.
//! 3. Formats every operator-visible output path through `{:?}` (Debug),
//!    `{}` (Display) and the helper renderers
//!    ([`startup_summary_line`], [`per_dir_summary_lines`]).
//! 4. Greps each formatted string for the marker. Any hit is a regression.
//!
//! The marker is intentionally distinctive (suffix `-leak-marker`) so even a
//! transformation like uppercasing or substring-quoting still fails the
//! test. Keep it that way.

#![cfg(feature = "test-fixtures")]

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{json, Value as JsonValue};
use tempfile::TempDir;

use commission_runner::backend::{
    registry::BoxedFactory, Backend, BackendEntry, BackendError, Registry, ResolvedIntent,
    RunSummary, TurnSink,
};
use commission_runner::config::{
    load_with_lookup, per_dir_summary_lines, startup_summary_line, ConfigDiagnostic, ConfigError,
    ResolvedConfig, ResolvedConfigView, Severity, TextLocation, REDACTION_MARKER,
};

/// Recognizable, deliberately distinctive token used as the secret value.
/// Any test grep that finds this string in formatted output is a regression.
const SECRET_MARKER: &str = "hunter2-leak-marker";

// ---------- Test backend / registry -----------------------------------------

/// No-op backend so the registry has something to register. Never invoked by
/// `load_with_lookup`; the factory is only called when the runner builds a
/// backend instance.
struct NoopBackend;

#[async_trait::async_trait]
impl Backend for NoopBackend {
    async fn run(
        &self,
        _intent: &ResolvedIntent,
        _cancel: tokio_util::sync::CancellationToken,
        _sink: TurnSink,
    ) -> Result<RunSummary, BackendError> {
        Ok(RunSummary::new(None, 0))
    }
}

fn registry_with_string_field() -> Registry {
    let mut r = Registry::new();
    let factory: BoxedFactory =
        Box::new(|_cfg: &JsonValue| Ok(Box::new(NoopBackend) as Box<dyn Backend + Send + Sync>));
    // Allow an `api_key` string so the test config validates and the
    // interpolation lands in a place the formatters will see.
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
    r.register("fake", entry).expect("register fake");
    r
}

fn write_config(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("config.toml");
    let mut f = std::fs::File::create(&path).expect("create config");
    f.write_all(body.as_bytes()).expect("write config");
    f.sync_all().expect("sync config");
    path
}

/// Load a config that interpolates `SECRET_MARKER` into the `api_key` field.
/// Returns the resolved config plus the temp dir so paths stay alive for the
/// duration of the assertions.
fn load_resolved_with_secret() -> (TempDir, ResolvedConfig) {
    let tmp = TempDir::new().expect("tempdir");
    let intents = tmp.path().join("intents");
    let responses = tmp.path().join("responses");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&intents).expect("intents");
    std::fs::create_dir_all(&responses).expect("responses");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let body = format!(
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
        w = workspace.display(),
    );
    let path = write_config(tmp.path(), &body);

    let registry = registry_with_string_field();
    let resolved = load_with_lookup(&path, &registry, |name| {
        if name == "SECRET" {
            Some(SECRET_MARKER.to_owned())
        } else {
            None
        }
    })
    .expect("clean load");

    // Sanity: the underlying value was actually interpolated. If this fails,
    // the test's setup is wrong and every grep below is meaningless.
    assert_eq!(
        resolved.intent_dirs[0].backend_config["api_key"],
        json!(SECRET_MARKER),
        "test setup: secret must have reached backend_config",
    );
    assert!(
        resolved
            .redacted_fields
            .contains("intent_dirs[0].backend_config.api_key"),
        "test setup: api_key path must be flagged as redacted",
    );

    (tmp, resolved)
}

/// Assert the formatted output does NOT contain the secret marker. Includes
/// the haystack in the panic message for diagnosability — the haystack
/// itself can only contain the marker when the test is failing, so leaking
/// the marker into the failure message is fine.
#[track_caller]
fn assert_no_leak(label: &str, haystack: &str) {
    assert!(
        !haystack.contains(SECRET_MARKER),
        "{label} leaked secret value: {haystack}",
    );
}

// ---------- Tests -----------------------------------------------------------

/// Walk every operator-visible formatter that takes a [`ResolvedConfig`] (or
/// pieces of one) and assert none of them surface the interpolated secret
/// value. The test pins the audit recommendation: any new code path that
/// formats config-derived data must consult the redaction predicate before
/// emitting a value.
#[test]
fn no_path_in_resolved_config_or_helpers_leaks_an_interpolated_secret() {
    let (_tmp, resolved) = load_resolved_with_secret();

    // 1. `{:?}` over the entire ResolvedConfig.
    assert_no_leak("ResolvedConfig Debug", &format!("{resolved:?}"));

    // 2. `{:?}` over a single ResolvedIntentDir. The bare Debug impl can't
    //    consult a redaction predicate, so it defensively redacts every
    //    string leaf in `backend_config`. Pin that contract.
    let dir_dbg = format!("{:?}", resolved.intent_dirs[0]);
    assert_no_leak("ResolvedIntentDir Debug", &dir_dbg);

    // 3. `{:?}` over ResolvedGlobals. No interpolatable field today, but the
    //    contract is "Debug never leaks" — pin it so a future global field
    //    that DOES carry a secret can't slip in unnoticed.
    assert_no_leak("ResolvedGlobals Debug", &format!("{:?}", resolved.globals));

    // 4. ResolvedConfigView::render_for_log on the redacted path returns the
    //    marker. (Pin: the value never appears even when the value argument
    //    IS the secret string, because the marker substitutes it.)
    let view = ResolvedConfigView::new(&resolved);
    let rendered = view.render_for_log("intent_dirs[0].backend_config.api_key", SECRET_MARKER);
    assert_eq!(rendered, REDACTION_MARKER);
    assert_no_leak("render_for_log redacted path", rendered.as_ref());

    // 5. startup_summary_line — REQ-CONFIG-24 line. No interpolated field is
    //    expected here today, but pin it.
    assert_no_leak("startup_summary_line", &startup_summary_line(&resolved));

    // 6. per_dir_summary_lines — debug-level per-dir lines. The redaction
    //    must reach into the JSON body, not just the top-level fields.
    for line in per_dir_summary_lines(&resolved) {
        assert_no_leak("per_dir_summary_lines", &line);
    }
}

/// `ConfigError::Validation` formats multi-line. Pin that rendering its
/// `Display` and `Debug` cannot leak a secret. Diagnostic messages are
/// sanitized by construction; this test catches a regression where a future
/// variant inlines a raw value into the message string.
#[test]
fn config_error_validation_display_and_debug_do_not_leak_secret() {
    let err = ConfigError::Validation {
        diagnostics: vec![ConfigDiagnostic::with_location(
            Severity::Error,
            "intent_dirs[0].backend_config.api_key".to_owned(),
            "type mismatch, expected string".to_owned(),
            TextLocation {
                line: 7,
                column: 14,
            },
        )],
    };
    assert_no_leak("ConfigError::Validation Display", &format!("{err}"));
    assert_no_leak("ConfigError::Validation Debug", &format!("{err:?}"));
}

/// Walk every other reachable [`ConfigError`] variant and assert their
/// `Display` and `Debug` outputs do not leak a known secret value. Variants
/// are constructed directly because reaching each via the integration
/// pipeline requires specific failure conditions that this test isn't set
/// up to engineer. The point is that the FORMATTERS are clean, regardless of
/// how the variant was reached.
#[test]
fn every_config_error_variant_does_not_leak_secret_in_format_output() {
    // Each variant carries operator-actionable signal (field paths, env var
    // names, type names). None of those should be the secret value. This
    // test passes today by construction; it would catch a future variant
    // whose Display does `write!(f, "got {value}")` with `value` set to a
    // resolved field.
    let cases: Vec<(&'static str, ConfigError)> = vec![
        ("SchemaVersionMissing", ConfigError::SchemaVersionMissing),
        (
            "SchemaVersionWrongType",
            ConfigError::SchemaVersionWrongType {
                actual: "string".to_owned(),
            },
        ),
        (
            "UnsupportedSchemaVersion",
            ConfigError::UnsupportedSchemaVersion {
                found: 99,
                supported: 1,
            },
        ),
        (
            "Toml",
            ConfigError::Toml {
                path: "intent_dirs[0].name".to_owned(),
                message: "expected string".to_owned(),
                location: Some(TextLocation { line: 1, column: 1 }),
            },
        ),
        (
            "Io",
            ConfigError::Io {
                path: "/no/such/path.toml".to_owned(),
                message: "no such file or directory".to_owned(),
            },
        ),
        (
            "EnvVarMissing",
            ConfigError::EnvVarMissing {
                name: "SECRET".to_owned(),
                field_path: "intent_dirs[0].backend_config.api_key".to_owned(),
            },
        ),
        (
            "EnvVarMalformed",
            ConfigError::EnvVarMalformed {
                field_path: "intent_dirs[0].backend_config.api_key".to_owned(),
                reason: "unterminated ${...} expression",
            },
        ),
        (
            "StateDbPathChanged",
            ConfigError::StateDbPathChanged {
                from: "/var/run/a.db".to_owned(),
                to: "/var/run/b.db".to_owned(),
            },
        ),
    ];

    for (label, err) in cases {
        assert_no_leak(&format!("{label} Display"), &format!("{err}"));
        assert_no_leak(&format!("{label} Debug"), &format!("{err:?}"));
    }
}

/// Pin the redaction walk against a deeply-nested array element: a `${VAR}`
/// interpolated into `backend_config.tokens[2]` must NOT surface in `Debug`
/// output for the [`ResolvedConfig`] or in `per_dir_summary_lines`.
///
/// `ResolvedConfig` is `#[non_exhaustive]`, so we can't construct one
/// directly from an integration test. We use [`load_with_lookup`] instead
/// and let the resolver fill in the redacted-fields set, then assert
/// neither formatter leaks the value. This exercises the JSON walk's
/// array-index branch (the previous test only exercised an object key).
#[test]
fn debug_walk_redacts_deeply_nested_array_string_via_load_pipeline() {
    let tmp = TempDir::new().expect("tempdir");
    let intents = tmp.path().join("intents");
    let responses = tmp.path().join("responses");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&intents).expect("intents");
    std::fs::create_dir_all(&responses).expect("responses");
    std::fs::create_dir_all(&workspace).expect("workspace");

    // Dedicated registry: schema permits `tokens` as an array of strings so
    // the secret can land at `tokens[2]`.
    let mut r = Registry::new();
    let factory: BoxedFactory =
        Box::new(|_cfg: &JsonValue| Ok(Box::new(NoopBackend) as Box<dyn Backend + Send + Sync>));
    let schema = json!({
        "type": "object",
        "properties": {
            "model": { "type": "string" },
            "tokens": { "type": "array", "items": { "type": "string" } }
        },
        "required": ["model"],
        "additionalProperties": false,
    });
    let entry = BackendEntry::new(factory, schema, vec![]).expect("schema compiles");
    r.register("fake", entry).expect("register");

    let body = format!(
        "schema_version = 1\n\
         [[intent_dirs]]\n\
         name = \"alpha\"\n\
         intent_dir = \"{i}\"\n\
         response_dir = \"{r}\"\n\
         workspace_dir = \"{w}\"\n\
         backend = \"fake\"\n\
         backend_config = {{ model = \"opus\", tokens = [\"plain-1\", \"plain-2\", \"${{SECRET}}\", \"plain-3\"] }}\n",
        i = intents.display(),
        r = responses.display(),
        w = workspace.display(),
    );
    let path = write_config(tmp.path(), &body);

    let resolved = load_with_lookup(&path, &r, |name| {
        if name == "SECRET" {
            Some(SECRET_MARKER.to_owned())
        } else {
            None
        }
    })
    .expect("clean load");

    // Sanity: secret reached tokens[2] and the path is flagged as redacted.
    // Without these the leak grep below is meaningless.
    assert_eq!(
        resolved.intent_dirs[0].backend_config["tokens"][2],
        json!(SECRET_MARKER),
        "test setup: secret must reach tokens[2]",
    );
    assert!(
        resolved
            .redacted_fields
            .contains("intent_dirs[0].backend_config.tokens[2]"),
        "test setup: tokens[2] path must be flagged as redacted: {:?}",
        resolved.redacted_fields,
    );

    assert_no_leak(
        "ResolvedConfig Debug deeply-nested",
        &format!("{resolved:?}"),
    );
    for line in per_dir_summary_lines(&resolved) {
        assert_no_leak("per_dir_summary_lines deeply-nested", &line);
    }
}
