//! End-to-end integration tests for `commission_runner::config`. Pins the
//! public API contract that the unit tests inside `src/config/` cover only
//! at the algorithm level.
//!
//! Two test families live here:
//!
//! 1. **Fixture-driven reload-diff loop** — discovers every subdirectory of
//!    `tests/config/fixtures/reload_diff/`, treats each as a (before, after,
//!    expected) triple, and asserts the diff (or rejection) matches.
//!    Required by the spec's AI Validation section.
//! 2. **Hot-reload re-resolution** — a `${VAR}` that resolves to a different
//!    value on the second load must surface as a `backend_config` change in
//!    the diff (REQ-CONFIG-19 + audit recommendation: diff on RESOLVED
//!    values, not literal `${VAR}` text).
//!
//! Both families use [`load_with_lookup`] / [`reload_with_lookup`] with
//! deterministic closures so the process environment is never mutated.

#![cfg(feature = "test-fixtures")]

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{json, Value as JsonValue};
use tempfile::TempDir;

use commission_runner::backend::{
    registry::BoxedFactory, Backend, BackendEntry, BackendError, Registry, ResolvedIntent,
    RunSummary, TurnSink,
};
use commission_runner::config::{
    load_with_lookup, reload_with_lookup, ConfigDiff, ConfigError, ModKind, ReloadOutcome,
    ResolvedConfig,
};

// ---------- Test backend / registry -----------------------------------------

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

/// Registry containing one selector `fake` with a permissive schema that
/// accepts the fields used across all fixture configs (`model`, `api_key`,
/// `tokens`).
fn registry_with_fake() -> Registry {
    let mut r = Registry::new();
    let factory: BoxedFactory =
        Box::new(|_cfg: &JsonValue| Ok(Box::new(NoopBackend) as Box<dyn Backend + Send + Sync>));
    let schema = json!({
        "type": "object",
        "properties": {
            "model": { "type": "string" },
            "api_key": { "type": "string" },
            "tokens": { "type": "array", "items": { "type": "string" } }
        },
        "required": ["model"],
        "additionalProperties": false,
    });
    let entry = BackendEntry::new(factory, schema, vec![]).expect("schema compiles");
    r.register("fake", entry).expect("register fake");
    r
}

fn write_text(path: &Path, body: &str) {
    let mut f = std::fs::File::create(path).expect("create config");
    f.write_all(body.as_bytes()).expect("write");
    f.sync_all().expect("sync");
}

// ---------- Fixture discovery & loader --------------------------------------

/// Path to the fixtures root, relative to the test crate's manifest dir.
fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("config")
        .join("fixtures")
        .join("reload_diff")
}

/// Discover every immediate subdirectory under [`fixtures_root`]. Returns the
/// scenario name (the directory leaf) plus its full path.
fn discover_scenarios() -> Vec<(String, PathBuf)> {
    let root = fixtures_root();
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&root)
        .unwrap_or_else(|e| panic!("read fixtures dir {}: {e}", root.display()))
    {
        let entry = entry.expect("read dir entry");
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned)
            .expect("scenario dir has valid utf-8 name");
        out.push((name, path));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(
        !out.is_empty(),
        "no fixtures found under {}",
        root.display(),
    );
    out
}

/// Materialize a fixture into a test workspace: copy `before.toml` and
/// `after.toml` into the supplied tempdir, substituting the `${TMP}`
/// placeholder via the lookup closure that the loader calls. The returned
/// closure resolves `TMP` to the tempdir's display path so the configs
/// reference real, existing intent directories.
struct ScenarioContext {
    tmp: TempDir,
    before_path: PathBuf,
    after_path: PathBuf,
    expected: ExpectedOutcome,
}

#[derive(Debug)]
enum ExpectedOutcome {
    Accepted(ExpectedDiff),
    Rejected(ExpectedRejection),
}

#[derive(Debug)]
struct ExpectedDiff {
    dirs_added: Vec<String>,
    dirs_removed: Vec<String>,
    dirs_modified: Vec<ExpectedMod>,
    log_level_changed: bool,
    log_format_changed: bool,
    cancellation_deadline_secs_changed: bool,
}

#[derive(Debug)]
struct ExpectedMod {
    name: String,
    kind: ModKind,
}

#[derive(Debug)]
struct ExpectedRejection {
    code: String,
}

fn parse_mod_kind(s: &str) -> ModKind {
    // ModKind is `#[non_exhaustive]`; today only `rebuild` is reachable.
    // A future variant (e.g. `non_rebuild`) would extend this match and the
    // fixture's `expected.json` could opt into it.
    match s {
        "rebuild" => ModKind::Rebuild,
        other => panic!("unknown ModKind in expected.json: {other}"),
    }
}

fn load_expected(path: &Path) -> ExpectedOutcome {
    let body =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let v: JsonValue =
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
    let outcome = v["outcome"].as_str().expect("expected.outcome string");
    match outcome {
        "accepted" => {
            let d = &v["diff"];
            let dirs_added = d["dirs_added"]
                .as_array()
                .expect("dirs_added array")
                .iter()
                .map(|x| x.as_str().expect("dirs_added string").to_owned())
                .collect();
            let dirs_removed = d["dirs_removed"]
                .as_array()
                .expect("dirs_removed array")
                .iter()
                .map(|x| x.as_str().expect("dirs_removed string").to_owned())
                .collect();
            let dirs_modified = d["dirs_modified"]
                .as_array()
                .expect("dirs_modified array")
                .iter()
                .map(|x| ExpectedMod {
                    name: x["name"].as_str().expect("mod.name").to_owned(),
                    kind: parse_mod_kind(x["kind"].as_str().expect("mod.kind")),
                })
                .collect();
            let g = &d["globals_changed"];
            ExpectedOutcome::Accepted(ExpectedDiff {
                dirs_added,
                dirs_removed,
                dirs_modified,
                log_level_changed: g["log_level"].as_bool().expect("globals.log_level"),
                log_format_changed: g["log_format"].as_bool().expect("globals.log_format"),
                cancellation_deadline_secs_changed: g["cancellation_deadline_secs"]
                    .as_bool()
                    .expect("globals.cancellation_deadline_secs"),
            })
        }
        "rejected" => ExpectedOutcome::Rejected(ExpectedRejection {
            code: v["rejection"]["code"]
                .as_str()
                .expect("rejection.code")
                .to_owned(),
        }),
        other => panic!("unknown outcome `{other}` in {}", path.display()),
    }
}

/// Set up a scenario in a fresh tempdir: copy fixture files, create the
/// `intents-a`/`intents-b` dirs the configs reference, and parse the
/// expected outcome.
fn prepare_scenario(scenario_dir: &Path) -> ScenarioContext {
    let tmp = TempDir::new().expect("scenario tempdir");

    // Pre-create every intent_dir that any fixture in the suite uses. Doing
    // this eagerly keeps the loader simple; the cost is negligible (two
    // empty dirs per scenario tempdir).
    for sub in ["intents-a", "intents-b", "responses-a", "responses-b"] {
        std::fs::create_dir_all(tmp.path().join(sub)).expect("create scenario subdir");
    }

    let read = |name: &str| -> String {
        let p = scenario_dir.join(name);
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read fixture {}: {e}", p.display()))
    };

    let before_path = tmp.path().join("before.toml");
    let after_path = tmp.path().join("after.toml");
    write_text(&before_path, &read("before.toml"));
    write_text(&after_path, &read("after.toml"));

    let expected = load_expected(&scenario_dir.join("expected.json"));

    ScenarioContext {
        tmp,
        before_path,
        after_path,
        expected,
    }
}

/// Lookup closure that resolves `${TMP}` to the scenario tempdir's display
/// string. Returns `None` for any other variable so the loader's
/// `EnvVarMissing` error fires if a fixture mistakenly references something
/// else.
fn make_tmp_lookup(tmp_path: PathBuf) -> impl Fn(&str) -> Option<String> {
    move |name: &str| {
        if name == "TMP" {
            Some(tmp_path.display().to_string())
        } else {
            None
        }
    }
}

// ---------- Assertion helpers -----------------------------------------------

fn assert_diff_matches(scenario: &str, actual: &ConfigDiff, expected: &ExpectedDiff) {
    assert_eq!(
        actual
            .dirs_added
            .iter()
            .map(|d| d.name.clone())
            .collect::<Vec<_>>(),
        expected.dirs_added,
        "[{scenario}] dirs_added",
    );
    assert_eq!(
        actual.dirs_removed, expected.dirs_removed,
        "[{scenario}] dirs_removed",
    );
    let actual_mods: Vec<(String, ModKind)> = actual
        .dirs_modified
        .iter()
        .map(|m| (m.name.clone(), m.kind))
        .collect();
    let expected_mods: Vec<(String, ModKind)> = expected
        .dirs_modified
        .iter()
        .map(|m| (m.name.clone(), m.kind))
        .collect();
    assert_eq!(actual_mods, expected_mods, "[{scenario}] dirs_modified");

    assert_eq!(
        actual.globals_changed.log_level.is_some(),
        expected.log_level_changed,
        "[{scenario}] globals.log_level changed",
    );
    assert_eq!(
        actual.globals_changed.log_format.is_some(),
        expected.log_format_changed,
        "[{scenario}] globals.log_format changed",
    );
    assert_eq!(
        actual.globals_changed.cancellation_deadline_secs.is_some(),
        expected.cancellation_deadline_secs_changed,
        "[{scenario}] globals.cancellation_deadline_secs changed",
    );
}

fn assert_rejection_matches(scenario: &str, actual: &ConfigError, expected: &ExpectedRejection) {
    // `ConfigError` is `#[non_exhaustive]`. We match every variant the
    // module exports today; the wildcard catches any future variant so the
    // test fails loudly with a useful diagnostic rather than refusing to
    // compile in this crate.
    let actual_code = match actual {
        ConfigError::StateDbPathChanged { .. } => "state_db_path_changed",
        ConfigError::Validation { .. } => "validation",
        ConfigError::SchemaVersionMissing => "schema_version_missing",
        ConfigError::SchemaVersionWrongType { .. } => "schema_version_wrong_type",
        ConfigError::UnsupportedSchemaVersion { .. } => "unsupported_schema_version",
        ConfigError::Toml { .. } => "toml",
        ConfigError::Io { .. } => "io",
        ConfigError::EnvVarMissing { .. } => "env_var_missing",
        ConfigError::EnvVarMalformed { .. } => "env_var_malformed",
        other => panic!(
            "[{scenario}] unhandled ConfigError variant in fixture loop; \
             add a code mapping for this variant: {other:?}"
        ),
    };
    assert_eq!(
        actual_code, expected.code,
        "[{scenario}] rejection code (actual error: {actual:?})",
    );
}

// ---------- Tests -----------------------------------------------------------

/// The fixture-driven reload-diff loop. Every subdirectory under
/// `tests/config/fixtures/reload_diff/` is one (before, after, expected)
/// triple. Adding a new scenario is "drop a directory in"; the test picks
/// it up automatically.
#[test]
fn reload_diff_fixture_loop() {
    let registry = registry_with_fake();
    let scenarios = discover_scenarios();

    // Sanity: every scenario name we've documented in the plan is present.
    let names: BTreeSet<String> = scenarios.iter().map(|(n, _)| n.clone()).collect();
    for required in [
        "added_dir",
        "removed_dir",
        "modified_backend_config",
        "name_change",
        "globals_only_change",
        "state_db_path_rejected",
    ] {
        assert!(
            names.contains(required),
            "fixture suite is missing the `{required}` scenario; fixtures present: {names:?}",
        );
    }

    for (scenario, dir) in scenarios {
        let ctx = prepare_scenario(&dir);
        let lookup = make_tmp_lookup(ctx.tmp.path().to_path_buf());

        let prior = load_with_lookup(&ctx.before_path, &registry, &lookup)
            .unwrap_or_else(|e| panic!("[{scenario}] before.toml failed to load: {e}"));

        let outcome = reload_with_lookup(&ctx.after_path, &prior, &registry, &lookup)
            .unwrap_or_else(|e| panic!("[{scenario}] reload pipeline errored: {e:?}"));

        // `ReloadOutcome` is `#[non_exhaustive]`; the wildcard arm makes a
        // future variant fail the test loudly rather than refuse to compile.
        match (outcome, &ctx.expected) {
            (ReloadOutcome::Accepted(_, diff), ExpectedOutcome::Accepted(expected)) => {
                assert_diff_matches(&scenario, &diff, expected);
            }
            (ReloadOutcome::Rejected(err), ExpectedOutcome::Rejected(expected)) => {
                assert_rejection_matches(&scenario, &err, expected);
            }
            (ReloadOutcome::Accepted(_, diff), ExpectedOutcome::Rejected(expected)) => panic!(
                "[{scenario}] expected rejection `{}`, got Accepted with diff: {diff:?}",
                expected.code,
            ),
            (ReloadOutcome::Rejected(err), ExpectedOutcome::Accepted(_)) => {
                panic!("[{scenario}] expected Accepted, got Rejected: {err:?}")
            }
            (other, _) => panic!("[{scenario}] unhandled ReloadOutcome variant: {other:?}"),
        }
    }
}

/// REQ-CONFIG-19 + audit recommendation: a `${VAR}` whose lookup result
/// changes between the prior load and the reload must produce a backend_config
/// delta in the diff. The literal text is unchanged in the TOML; only the
/// resolved value changed. The diff must catch it (otherwise a rotated secret
/// wouldn't trigger a rebuild and would silently keep a stale credential).
///
/// Also asserts the reloaded config STILL flags the api_key path as redacted
/// — the redaction set is recomputed on every load, so a rotation does not
/// turn off redaction on the rotating field.
#[test]
fn hot_reload_re_resolves_env_vars_and_diff_catches_resolved_value_change() {
    let tmp = TempDir::new().expect("tempdir");
    let intents = tmp.path().join("intents");
    let responses = tmp.path().join("responses");
    std::fs::create_dir_all(&intents).expect("intents");
    std::fs::create_dir_all(&responses).expect("responses");

    let body = format!(
        "schema_version = 1\n\
         [[intent_dirs]]\n\
         name = \"alpha\"\n\
         intent_dir = \"{i}\"\n\
         response_dir = \"{r}\"\n\
         workspace_dir = \"{i}\"\n\
         backend = \"fake\"\n\
         backend_config = {{ model = \"opus\", api_key = \"${{SECRET}}\" }}\n",
        i = intents.display(),
        r = responses.display(),
    );
    let path = tmp.path().join("config.toml");
    write_text(&path, &body);

    let registry = registry_with_fake();

    let prior = load_with_lookup(&path, &registry, |name| {
        if name == "SECRET" {
            Some("v1".to_owned())
        } else {
            None
        }
    })
    .expect("v1 load");

    // The TOML on disk did not change. Only the env-lookup result did.
    let outcome = reload_with_lookup(&path, &prior, &registry, |name| {
        if name == "SECRET" {
            Some("v2".to_owned())
        } else {
            None
        }
    })
    .expect("reload pipeline");

    let (new_cfg, diff) = match outcome {
        ReloadOutcome::Accepted(cfg, diff) => (cfg, diff),
        ReloadOutcome::Rejected(err) => panic!("expected Accepted, got Rejected: {err:?}"),
        // `ReloadOutcome` is `#[non_exhaustive]`; future variants land here.
        other => panic!("unhandled ReloadOutcome variant: {other:?}"),
    };

    // The value rotated, so the diff sees a backend_config change → Rebuild.
    assert_eq!(
        diff.dirs_modified.len(),
        1,
        "rotated secret must trigger a dir modification: {diff:?}",
    );
    let m = &diff.dirs_modified[0];
    assert_eq!(m.name, "alpha");
    assert_eq!(m.kind, ModKind::Rebuild);

    // And the new config still has the api_key path flagged as redacted —
    // the rotation did not silently strip the redaction marker off it.
    assert!(
        new_cfg
            .redacted_fields
            .contains("intent_dirs[0].backend_config.api_key"),
        "post-rotation redacted_fields lost the api_key path: {:?}",
        new_cfg.redacted_fields,
    );

    // Sanity: the underlying value really did rotate.
    assert_eq!(
        new_cfg.intent_dirs[0].backend_config["api_key"],
        json!("v2"),
    );
}

/// Pin the Reload-keep-prior contract end-to-end: a reload that fails
/// validation comes back as `ReloadOutcome::Rejected`, not an `Err`, so the
/// runner can keep its prior `ResolvedConfig` without inspecting variants.
#[test]
fn reload_with_invalid_after_returns_rejected_not_err() {
    let tmp = TempDir::new().expect("tempdir");
    let intents = tmp.path().join("intents");
    let responses = tmp.path().join("responses");
    std::fs::create_dir_all(&intents).expect("intents");
    std::fs::create_dir_all(&responses).expect("responses");

    let good = format!(
        "schema_version = 1\n\
         [[intent_dirs]]\n\
         name = \"alpha\"\n\
         intent_dir = \"{i}\"\n\
         response_dir = \"{r}\"\n\
         workspace_dir = \"{i}\"\n\
         backend = \"fake\"\n\
         backend_config = {{ model = \"opus\" }}\n",
        i = intents.display(),
        r = responses.display(),
    );
    let path = tmp.path().join("config.toml");
    write_text(&path, &good);

    let registry = registry_with_fake();
    let prior = load_with_lookup(&path, &registry, |_| None).expect("good load");

    // Rewrite with a duplicate name → cross-field validation fails.
    let bad = format!(
        "schema_version = 1\n\
         [[intent_dirs]]\n\
         name = \"alpha\"\n\
         intent_dir = \"{i}\"\n\
         response_dir = \"{r}\"\n\
         workspace_dir = \"{i}\"\n\
         backend = \"fake\"\n\
         backend_config = {{ model = \"opus\" }}\n\
         [[intent_dirs]]\n\
         name = \"alpha\"\n\
         intent_dir = \"{i}\"\n\
         response_dir = \"{r}\"\n\
         workspace_dir = \"{i}\"\n\
         backend = \"fake\"\n\
         backend_config = {{ model = \"haiku\" }}\n",
        i = intents.display(),
        r = responses.display(),
    );
    write_text(&path, &bad);

    let outcome =
        reload_with_lookup(&path, &prior, &registry, |_| None).expect("reload returns Ok");
    match outcome {
        ReloadOutcome::Rejected(ConfigError::Validation { diagnostics }) => {
            assert!(
                diagnostics.iter().any(|d| d.message.contains("duplicate")),
                "expected duplicate-name diagnostic: {diagnostics:?}",
            );
        }
        ReloadOutcome::Rejected(other) => {
            panic!("expected Validation rejection, got {other:?}")
        }
        ReloadOutcome::Accepted(_, diff) => {
            panic!("expected Rejected, got Accepted with diff: {diff:?}")
        }
        // `ReloadOutcome` is `#[non_exhaustive]`; future variants land here.
        other => panic!("unhandled ReloadOutcome variant: {other:?}"),
    }
}

/// End-to-end success path through the public surface: load → assert
/// resolved fields → reload with a no-op change → assert empty diff.
#[test]
fn end_to_end_load_then_reload_no_change_yields_empty_diff() {
    let tmp = TempDir::new().expect("tempdir");
    let intents = tmp.path().join("intents");
    let responses = tmp.path().join("responses");
    std::fs::create_dir_all(&intents).expect("intents");
    std::fs::create_dir_all(&responses).expect("responses");

    let body = format!(
        "schema_version = 1\n\
         [globals]\n\
         log_level = \"info\"\n\
         [[intent_dirs]]\n\
         name = \"alpha\"\n\
         intent_dir = \"{i}\"\n\
         response_dir = \"{r}\"\n\
         workspace_dir = \"{i}\"\n\
         backend = \"fake\"\n\
         backend_config = {{ model = \"opus\" }}\n",
        i = intents.display(),
        r = responses.display(),
    );
    let path = tmp.path().join("config.toml");
    write_text(&path, &body);

    let registry = registry_with_fake();

    let prior = load_with_lookup(&path, &registry, |_| None).expect("initial load");
    assert_eq!(prior.intent_dirs.len(), 1);
    assert_eq!(prior.intent_dirs[0].name, "alpha");

    // Identical TOML; reloading should produce an Accepted outcome whose
    // diff has no per-dir entries and no globals deltas.
    let outcome = reload_with_lookup(&path, &prior, &registry, |_| None).expect("reload pipeline");
    let diff = match outcome {
        ReloadOutcome::Accepted(_, diff) => diff,
        ReloadOutcome::Rejected(err) => panic!("expected Accepted, got Rejected: {err:?}"),
        // `ReloadOutcome` is `#[non_exhaustive]`; future variants land here.
        other => panic!("unhandled ReloadOutcome variant: {other:?}"),
    };
    assert!(diff.dirs_added.is_empty());
    assert!(diff.dirs_removed.is_empty());
    assert!(diff.dirs_modified.is_empty());
    assert!(diff.globals_changed.is_empty());
}

/// Plain `load_with_lookup` end-to-end: pin the resolved field values
/// surface through the public API. (Algorithm-level coverage is in
/// `src/config/mod.rs#tests`; this test exists to catch regressions where
/// internal refactors silently change the public signatures.)
#[test]
fn load_with_lookup_resolves_paths_and_globals_through_public_api() {
    let tmp = TempDir::new().expect("tempdir");
    let intents = tmp.path().join("intents");
    let responses = tmp.path().join("responses");
    std::fs::create_dir_all(&intents).expect("intents");
    std::fs::create_dir_all(&responses).expect("responses");

    let body = format!(
        "schema_version = 1\n\
         [globals]\n\
         log_level = \"debug\"\n\
         log_format = \"json\"\n\
         cancellation_deadline_secs = 42\n\
         [[intent_dirs]]\n\
         name = \"alpha\"\n\
         intent_dir = \"{i}\"\n\
         response_dir = \"{r}\"\n\
         workspace_dir = \"{i}\"\n\
         backend = \"fake\"\n\
         backend_config = {{ model = \"opus\" }}\n",
        i = intents.display(),
        r = responses.display(),
    );
    let path = tmp.path().join("config.toml");
    write_text(&path, &body);

    let registry = registry_with_fake();
    let cfg: ResolvedConfig = load_with_lookup(&path, &registry, |_| None).expect("clean load");

    assert_eq!(cfg.schema_version, 1);
    assert_eq!(
        cfg.globals.log_level,
        commission_runner::config::LogLevel::Debug,
    );
    assert_eq!(
        cfg.globals.log_format,
        commission_runner::config::LogFormat::Json,
    );
    assert_eq!(
        cfg.globals.cancellation_deadline_secs,
        std::num::NonZeroU32::new(42).unwrap(),
    );
    assert_eq!(cfg.intent_dirs.len(), 1);
    assert_eq!(cfg.intent_dirs[0].intent_dir, intents);
    assert_eq!(cfg.intent_dirs[0].response_dir, responses);
    assert!(cfg.redacted_fields.is_empty());
}
