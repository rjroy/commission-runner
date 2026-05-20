//! Backend registry: selector-string -> factory + JSON Schema + override-allowed list.
//!
//! Constructed once at service startup (REQ-BACKEND-12) and frozen thereafter.
//! New selectors are added by their owning plan registering at startup;
//! [`default_with_backends`] now wires the `claude-sdk` entry (plan 6 phase 1).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::backend::{
    compile as compile_schema, Backend, BackendError, CompiledSchema, SchemaCompileError,
    SchemaValidationError,
};

/// Boxed factory that produces a [`Backend`] instance from a validated config.
///
/// The closure runs after the registry has already validated `config` against
/// the entry's schema, so factories may treat the value as schema-conforming.
/// Factories still return [`BackendError`] for failures that depend on runtime
/// state (e.g., missing credentials, unreachable transport).
pub type BoxedFactory =
    Box<dyn Fn(&Value) -> Result<Box<dyn Backend + Send + Sync>, BackendError> + Send + Sync>;

/// One entry in the registry: factory + compiled schema + which fields per-intent
/// frontmatter may override (REQ-BACKEND-15).
pub struct BackendEntry {
    factory: BoxedFactory,
    config_schema: CompiledSchema,
    raw_schema: Value, // retained for diagnostics + apply_overrides field-name validation in Phase 6
    override_allowed: Vec<String>,
}

impl BackendEntry {
    /// Construct an entry. Compiles the JSON Schema eagerly so registration-time
    /// errors fire before any directory worker spins up.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::SchemaCompile`] when `config_schema` is
    /// malformed or otherwise rejected by the schema compiler.
    pub fn new(
        factory: BoxedFactory,
        config_schema: Value,
        override_allowed: Vec<String>,
    ) -> Result<Self, RegistryError> {
        let compiled = compile_schema(&config_schema).map_err(RegistryError::SchemaCompile)?;
        Ok(Self {
            factory,
            config_schema: compiled,
            raw_schema: config_schema,
            override_allowed,
        })
    }

    /// Field paths in the backend config that per-intent frontmatter may override.
    ///
    /// The runner uses this in plan 6 to gate `apply_overrides` so frontmatter
    /// cannot reach into fields the operator did not opt into.
    #[must_use]
    pub fn override_allowed(&self) -> &[String] {
        &self.override_allowed
    }

    /// The original schema document, retained for diagnostics and for plan 6's
    /// override field-name validation. Borrowing avoids copying the JSON value.
    #[must_use]
    pub const fn raw_schema(&self) -> &Value {
        &self.raw_schema
    }

    /// Validate `config` against this entry's compiled schema WITHOUT invoking
    /// the factory.
    ///
    /// Plan 4 phase 3 calls this directly while validating the global config
    /// document so per-backend `backend_config` blocks are checked BEFORE the
    /// runner ever asks the factory to materialize a backend instance
    /// (REQ-CONFIG-8). [`Registry::build`] is the matching call that runs both
    /// validation and the factory in sequence; use this method when only the
    /// schema check is wanted.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaValidationError`] when `config` does not satisfy the
    /// entry's schema. The error carries every detected violation so the
    /// caller can surface comprehensive diagnostics.
    pub fn validate_config(&self, config: &Value) -> Result<(), SchemaValidationError> {
        self.config_schema.validate(config)
    }
}

/// Errors raised by registry operations.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// The supplied selector did not match `^[a-z][a-z0-9-]*$` (REQ-BACKEND-13).
    #[error("invalid backend selector {selector:?}: must be kebab-case (^[a-z][a-z0-9-]*$)")]
    InvalidSelector {
        /// The rejected selector string.
        selector: String,
    },

    /// Attempted to register a selector that was already registered.
    #[error("backend selector {selector:?} is already registered")]
    DuplicateSelector {
        /// The selector that was already present.
        selector: String,
    },

    /// Looked up or built a selector that was never registered.
    #[error("unknown backend selector {selector:?}")]
    UnknownSelector {
        /// The selector that was missing.
        selector: String,
    },

    /// The supplied config failed validation against the entry's schema.
    #[error("backend {selector:?} config failed schema validation: {source}")]
    ConfigInvalid {
        /// The selector whose schema rejected the config.
        selector: String,
        /// All schema validation failures.
        #[source]
        source: SchemaValidationError,
    },

    /// The factory itself failed after schema validation succeeded
    /// (REQ-BACKEND-19). The runner inspects `source` to attribute the failure.
    #[error("backend {selector:?} factory failed: {source}")]
    FactoryFailed {
        /// The selector whose factory failed.
        selector: String,
        /// The structured failure returned by the factory.
        #[source]
        source: BackendError,
    },

    /// The schema document attached to a [`BackendEntry`] is malformed.
    #[error("backend schema is malformed: {0}")]
    SchemaCompile(#[source] SchemaCompileError),
}

/// Selector -> entry mapping. Built at startup; not mutated during runtime.
///
/// Construction follows REQ-BACKEND-12: assemble the registry, freeze it (by
/// passing it into the runner as `Arc<Registry>`), and never mutate it again.
/// The `Registry` itself does not enforce the freeze; the surrounding code does.
pub struct Registry {
    entries: HashMap<String, BackendEntry>,
}

impl Registry {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// Register a backend entry under `selector`.
    ///
    /// Selector must match `^[a-z][a-z0-9-]*$` (REQ-BACKEND-13). Duplicate
    /// registration is a programming error and surfaces as
    /// [`RegistryError::DuplicateSelector`].
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::InvalidSelector`] when `selector` does not
    /// match the kebab-case rule, or [`RegistryError::DuplicateSelector`] when
    /// `selector` is already present in the registry.
    pub fn register(&mut self, selector: &str, entry: BackendEntry) -> Result<(), RegistryError> {
        if !is_valid_selector(selector) {
            return Err(RegistryError::InvalidSelector {
                selector: selector.to_owned(),
            });
        }
        if self.entries.contains_key(selector) {
            return Err(RegistryError::DuplicateSelector {
                selector: selector.to_owned(),
            });
        }
        self.entries.insert(selector.to_owned(), entry);
        Ok(())
    }

    /// Look up an entry by selector.
    ///
    /// Used by the runner to read override metadata before invoking
    /// [`Self::build`], and by tests.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::UnknownSelector`] when no entry is registered
    /// under `selector`.
    pub fn lookup(&self, selector: &str) -> Result<&BackendEntry, RegistryError> {
        self.entries
            .get(selector)
            .ok_or_else(|| RegistryError::UnknownSelector {
                selector: selector.to_owned(),
            })
    }

    /// Validate the supplied config against the entry's schema, then invoke the factory.
    ///
    /// Configuration errors (schema validation) and factory failures
    /// (REQ-BACKEND-19) surface as distinct error variants so the runner can
    /// attribute the failure correctly.
    ///
    /// # Errors
    ///
    /// - [`RegistryError::UnknownSelector`] if `selector` is not registered.
    /// - [`RegistryError::ConfigInvalid`] if `config` does not satisfy the
    ///   entry's schema.
    /// - [`RegistryError::FactoryFailed`] if schema validation passed but the
    ///   factory itself returned a [`BackendError`].
    pub fn build(
        &self,
        selector: &str,
        config: &Value,
    ) -> Result<Box<dyn Backend + Send + Sync>, RegistryError> {
        let entry = self.lookup(selector)?;
        entry
            .config_schema
            .validate(config)
            .map_err(|source| RegistryError::ConfigInvalid {
                selector: selector.to_owned(),
                source,
            })?;
        (entry.factory)(config).map_err(|source| RegistryError::FactoryFailed {
            selector: selector.to_owned(),
            source,
        })
    }

    /// Number of registered selectors. Useful for tests.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no selectors are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterate over all registered selectors and their entries, in
    /// lexicographic selector order.
    ///
    /// Sorted so callers (e.g. `config schema`) get stable output regardless
    /// of `HashMap` iteration order.
    pub fn iter_sorted(&self) -> impl Iterator<Item = (&str, &BackendEntry)> {
        let mut pairs: Vec<(&str, &BackendEntry)> =
            self.entries.iter().map(|(k, v)| (k.as_str(), v)).collect();
        pairs.sort_by_key(|(k, _)| *k);
        pairs.into_iter()
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

/// Build the registry pre-populated with all in-tree backends.
///
/// Registers `claude-sdk` (REQ-CLAUDE-1, REQ-BACKEND-12) and `pi-rpc`.
///
/// # Panics
///
/// Panics if any in-tree backend's schema fails to compile or its selector is
/// already registered. Both are build-time invariants of in-tree code, not
/// runtime conditions; a failure here means the static schema or registration
/// scaffold is broken.
#[must_use]
pub fn default_with_backends() -> Registry {
    let mut r = Registry::new();
    crate::backend::claude_sdk::register(&mut r).expect("register claude-sdk");
    crate::backend::pi_rpc::register(&mut r).expect("register pi-rpc");
    r
}

/// Selector validation per REQ-BACKEND-13: `^[a-z][a-z0-9-]*$`.
///
/// Inlined rather than pulling in the `regex` crate; the rule is small enough
/// that a hand-rolled check is clearer than the dependency.
fn is_valid_selector(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Result of applying per-intent frontmatter overrides to a base config.
///
/// `resolved` is the merged config the runner hands to [`Registry::build`].
/// `ignored` lists frontmatter top-level keys that were rejected because they
/// are not in the entry's `override_allowed` list. The runner logs each at
/// `warn` level (REQ-CONFIG-23a, plan 4).
#[derive(Debug, Clone)]
pub struct OverrideOutcome {
    /// Post-override config to validate and hand to the factory.
    pub resolved: Value,
    /// Frontmatter keys that were dropped because they were not in `allowed`.
    /// Sorted lexicographically for stable output across `serde_json::Map`
    /// iteration orders.
    pub ignored: Vec<String>,
}

/// Errors raised by [`apply_overrides`].
#[derive(Debug, thiserror::Error)]
pub enum OverrideError {
    /// `intent_frontmatter` was not a JSON object at the top level.
    #[error("intent frontmatter must be a JSON object, got {actual:?}")]
    FrontmatterNotObject {
        /// Short tag for the actual JSON kind (`"null"`, `"array"`, `"string"`, etc.).
        actual: &'static str,
    },
    /// `base_config` was not a JSON object at the top level.
    #[error("base config must be a JSON object, got {actual:?}")]
    BaseConfigNotObject {
        /// Short tag for the actual JSON kind.
        actual: &'static str,
    },
}

/// Apply per-intent frontmatter overrides to a per-directory base config.
///
/// Behavior (REQ-BACKEND-15):
/// - Walks `intent_frontmatter` as a top-level mapping.
/// - For each key in `intent_frontmatter` that exists in `allowed`, replaces the
///   matching top-level field of `base_config` with the override value (the key
///   is introduced if it was absent from the base; the schema validation step in
///   [`Registry::build`] is the contract that decides whether the merged result
///   is acceptable).
/// - For each key in `intent_frontmatter` not in `allowed`, the key is recorded
///   in [`OverrideOutcome::ignored`] so the runner can warn.
/// - Keys in `base_config` not present in `intent_frontmatter` keep their base
///   value.
///
/// Override semantics: top-level scalar replacement only. Nested objects are not
/// merged recursively. An override on a nested object replaces the entire
/// object. This matches the Claude backend's allowed list (`system_prompt`,
/// `model`, `max_turns`, `permission_mode` per REQ-CLAUDE-7), all of which are
/// scalars.
///
/// `ignored` is sorted lexicographically so callers and tests get stable output
/// regardless of `serde_json::Map` iteration order.
///
/// # Errors
///
/// Returns [`OverrideError::FrontmatterNotObject`] or
/// [`OverrideError::BaseConfigNotObject`] if either input is not a JSON object
/// at the top level.
pub fn apply_overrides(
    base_config: &Value,
    intent_frontmatter: &Value,
    allowed: &[String],
) -> Result<OverrideOutcome, OverrideError> {
    let base_map = require_object(base_config)
        .map_err(|actual| OverrideError::BaseConfigNotObject { actual })?;
    let frontmatter_map = require_object(intent_frontmatter)
        .map_err(|actual| OverrideError::FrontmatterNotObject { actual })?;

    let allowed_set: HashSet<&str> = allowed.iter().map(String::as_str).collect();

    // Clone once. The base map's existing keys carry through unless the
    // frontmatter overwrites them via an allowed key.
    let mut resolved = serde_json::Map::with_capacity(base_map.len());
    for (k, v) in base_map {
        resolved.insert(k.clone(), v.clone());
    }

    let mut ignored = Vec::new();
    for (key, value) in frontmatter_map {
        if allowed_set.contains(key.as_str()) {
            resolved.insert(key.clone(), value.clone());
        } else {
            ignored.push(key.clone());
        }
    }

    ignored.sort();

    Ok(OverrideOutcome {
        resolved: Value::Object(resolved),
        ignored,
    })
}

/// Borrow a [`Value`] as an object map, or surface its variant tag for
/// diagnostics. Single source of truth for the object-or-error pattern used
/// when validating top-level inputs.
const fn require_object(v: &Value) -> Result<&serde_json::Map<String, Value>, &'static str> {
    match v {
        Value::Object(map) => Ok(map),
        Value::Null => Err("null"),
        Value::Bool(_) => Err("bool"),
        Value::Number(_) => Err("number"),
        Value::String(_) => Err("string"),
        Value::Array(_) => Err("array"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use crate::backend::{BackendErrorCode, ResolvedIntent, RunSummary, TurnSink};

    // ---------- Test helpers ----------

    struct NoopBackend {
        marker: usize,
    }

    #[async_trait]
    impl Backend for NoopBackend {
        async fn run(
            &self,
            _intent: &ResolvedIntent,
            _cancel: CancellationToken,
            _sink: TurnSink,
        ) -> Result<RunSummary, BackendError> {
            Ok(RunSummary::new(
                None,
                u64::try_from(self.marker).unwrap_or(0),
            ))
        }
    }

    fn simple_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "model": { "type": "string" }
            },
            "required": ["model"],
            "additionalProperties": false
        })
    }

    fn make_noop_entry() -> BackendEntry {
        let factory: BoxedFactory = Box::new(|_cfg: &Value| {
            Ok(Box::new(NoopBackend { marker: 7 }) as Box<dyn Backend + Send + Sync>)
        });
        BackendEntry::new(factory, simple_schema(), vec!["model".into()])
            .expect("simple schema compiles")
    }

    // ---------- Tests ----------

    // 1. register rejects non-kebab-case selectors.
    #[test]
    fn register_rejects_invalid_selectors() {
        let cases = ["Claude-Sdk", "claude_sdk", "-claude", "1backend", ""];
        for bad in cases {
            let mut r = Registry::new();
            let err = r
                .register(bad, make_noop_entry())
                .expect_err(&format!("{bad:?} should be rejected"));
            match err {
                RegistryError::InvalidSelector { selector } => {
                    assert_eq!(selector, bad);
                }
                other => panic!("expected InvalidSelector for {bad:?}, got {other:?}"),
            }
        }
    }

    // 2. register accepts valid selectors.
    #[test]
    fn register_accepts_valid_selectors() {
        for good in ["claude-sdk", "x", "a1-b2"] {
            let mut r = Registry::new();
            r.register(good, make_noop_entry())
                .unwrap_or_else(|_| panic!("{good:?} should be accepted"));
            assert_eq!(r.len(), 1);
        }
    }

    // 3. register rejects duplicate selector.
    #[test]
    fn register_rejects_duplicate_selector() {
        let mut r = Registry::new();
        r.register("claude-sdk", make_noop_entry())
            .expect("first register");
        let err = r
            .register("claude-sdk", make_noop_entry())
            .expect_err("second register should fail");
        match err {
            RegistryError::DuplicateSelector { selector } => assert_eq!(selector, "claude-sdk"),
            other => panic!("expected DuplicateSelector, got {other:?}"),
        }
    }

    // 4. lookup on an unknown selector returns UnknownSelector { selector }.
    #[test]
    fn lookup_unknown_selector_reports_selector_in_message() {
        let r = Registry::new();
        let Err(err) = r.lookup("missing") else {
            panic!("nothing registered, lookup must fail");
        };
        match &err {
            RegistryError::UnknownSelector { selector } => assert_eq!(selector, "missing"),
            other => panic!("expected UnknownSelector, got {other:?}"),
        }
        // The runner relies on the Display message containing the selector
        // string for plan 5 diagnostics.
        assert!(err.to_string().contains("missing"));
    }

    // 5. lookup on a registered selector returns the entry with the right
    //    override_allowed.
    #[test]
    fn lookup_registered_returns_entry_with_overrides() {
        let mut r = Registry::new();
        r.register("claude-sdk", make_noop_entry())
            .expect("register");
        let entry = r.lookup("claude-sdk").expect("lookup hit");
        assert_eq!(entry.override_allowed(), &["model".to_string()]);
        assert!(entry.raw_schema().get("type").is_some());
    }

    // 6. build rejects a config that violates the schema.
    #[test]
    fn build_reports_config_invalid_for_schema_violation() {
        let mut r = Registry::new();
        r.register("claude-sdk", make_noop_entry())
            .expect("register");

        // Empty object violates `required: ["model"]`.
        let Err(err) = r.build("claude-sdk", &json!({})) else {
            panic!("missing required field must fail");
        };
        match err {
            RegistryError::ConfigInvalid { selector, source } => {
                assert_eq!(selector, "claude-sdk");
                assert!(
                    !source.errors.is_empty(),
                    "expected at least one schema error"
                );
            }
            other => panic!("expected ConfigInvalid, got {other:?}"),
        }
    }

    // 7. build invokes the factory for schema-valid config.
    #[tokio::test]
    async fn build_invokes_factory_for_valid_config() {
        let mut r = Registry::new();
        r.register("claude-sdk", make_noop_entry())
            .expect("register");

        let backend = r
            .build("claude-sdk", &json!({"model": "opus"}))
            .expect("schema-valid build");

        // Drive run() to confirm we got a real Backend back.
        let (sink, _rx) = TurnSink::new(TurnSink::DEFAULT_CAPACITY);
        let intent = ResolvedIntent {
            intent_id: 1,
            dir_name: "d".into(),
            body: String::new(),
            frontmatter: json!({}),
            resolved_config: json!({"model": "opus"}),
            workspace_dir: std::env::temp_dir().join("noop-test-workspace"),
            cancellation_deadline: Duration::from_secs(1),
        };
        let summary = backend
            .run(&intent, CancellationToken::new(), sink)
            .await
            .expect("noop run");
        assert_eq!(summary.duration_ms, 7);
    }

    // 8. build propagates a factory error as FactoryFailed { selector, source }.
    #[test]
    fn build_propagates_factory_failure() {
        // Confirm the factory was actually invoked (vs. some short-circuit path).
        let invocations = Arc::new(AtomicUsize::new(0));
        let invocations_for_factory = Arc::clone(&invocations);

        let factory: BoxedFactory = Box::new(move |_cfg: &Value| {
            invocations_for_factory.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::new(
                BackendErrorCode::Auth,
                "missing api key",
                42,
                false,
            ))
        });
        let entry =
            BackendEntry::new(factory, simple_schema(), vec![]).expect("simple schema compiles");

        let mut r = Registry::new();
        r.register("claude-sdk", entry).expect("register");

        let Err(err) = r.build("claude-sdk", &json!({"model": "opus"})) else {
            panic!("factory should fail");
        };
        match err {
            RegistryError::FactoryFailed { selector, source } => {
                assert_eq!(selector, "claude-sdk");
                assert_eq!(source.code, BackendErrorCode::Auth);
                assert_eq!(source.message, "missing api key");
                assert_eq!(source.duration_ms, 42);
                assert!(!source.retryable);
            }
            other => panic!("expected FactoryFailed, got {other:?}"),
        }
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
    }

    // 9. BackendEntry::new returns SchemaCompile for a malformed schema.
    #[test]
    fn entry_new_reports_schema_compile_error_for_malformed_schema() {
        let factory: BoxedFactory = Box::new(|_cfg: &Value| {
            Ok(Box::new(NoopBackend { marker: 0 }) as Box<dyn Backend + Send + Sync>)
        });
        // "type" only accepts known type names.
        let bad_schema = json!({"type": "not-a-real-type"});
        let Err(err) = BackendEntry::new(factory, bad_schema, vec![]) else {
            panic!("malformed schema must fail to compile");
        };
        match err {
            RegistryError::SchemaCompile(inner) => {
                assert!(!inner.message.is_empty(), "expected a non-empty message");
            }
            other => panic!("expected SchemaCompile, got {other:?}"),
        }
    }

    // 10. default_with_backends populates all in-tree backends.
    #[test]
    fn default_with_backends_registers_all_backends() {
        let r = default_with_backends();
        assert_eq!(r.len(), 2);
        r.lookup("claude-sdk").expect("claude-sdk registered");
        r.lookup("pi-rpc").expect("pi-rpc registered");
    }

    // 11. is_empty / len agree with insertions.
    #[test]
    fn is_empty_and_len_agree_with_insertions() {
        let mut r = Registry::new();
        assert!(r.is_empty());
        assert_eq!(r.len(), 0);

        r.register("a", make_noop_entry()).expect("register a");
        assert!(!r.is_empty());
        assert_eq!(r.len(), 1);

        r.register("b", make_noop_entry()).expect("register b");
        assert_eq!(r.len(), 2);
    }

    // Sanity: confirm Default impl is just a synonym for Registry::new.
    #[test]
    fn default_constructs_empty_registry() {
        let r = Registry::default();
        assert!(r.is_empty());
    }

    // ---------- apply_overrides tests ----------

    // 1. Allowed override is applied.
    #[test]
    fn apply_overrides_applies_allowed_key() {
        let base = json!({"model": "old"});
        let frontmatter = json!({"model": "new"});
        let allowed = vec!["model".to_string()];

        let outcome =
            apply_overrides(&base, &frontmatter, &allowed).expect("override should succeed");

        assert_eq!(outcome.resolved, json!({"model": "new"}));
        assert!(outcome.ignored.is_empty());
    }

    // 2. Disallowed override is ignored and reported.
    #[test]
    fn apply_overrides_drops_disallowed_key_and_reports_it() {
        let base = json!({"model": "old"});
        let frontmatter = json!({"unsafe": true});
        let allowed = vec!["model".to_string()];

        let outcome =
            apply_overrides(&base, &frontmatter, &allowed).expect("override should succeed");

        assert_eq!(outcome.resolved, base, "base should be unchanged");
        assert_eq!(outcome.ignored, vec!["unsafe".to_string()]);
    }

    // 3. Mixed allowed and disallowed.
    #[test]
    fn apply_overrides_handles_mixed_allowed_and_disallowed() {
        let base = json!({"model": "old", "limit": 10});
        let frontmatter = json!({"model": "new", "secret": "x"});
        let allowed = vec!["model".to_string(), "limit".to_string()];

        let outcome =
            apply_overrides(&base, &frontmatter, &allowed).expect("override should succeed");

        assert_eq!(outcome.resolved["model"], json!("new"));
        assert_eq!(outcome.resolved["limit"], json!(10));
        assert_eq!(outcome.ignored, vec!["secret".to_string()]);
    }

    // 4. Allowed key not in frontmatter is unchanged.
    #[test]
    fn apply_overrides_leaves_base_alone_when_frontmatter_empty() {
        let base = json!({"model": "old"});
        let frontmatter = json!({});
        let allowed = vec!["model".to_string()];

        let outcome =
            apply_overrides(&base, &frontmatter, &allowed).expect("override should succeed");

        assert_eq!(outcome.resolved, base);
        assert!(outcome.ignored.is_empty());
    }

    // 5. Allowed key not yet in base is introduced. Documents the design choice
    //    that override-allowed is the contract; schema validation downstream
    //    decides whether the merged result conforms.
    #[test]
    fn apply_overrides_introduces_allowed_key_absent_from_base() {
        let base = json!({});
        let frontmatter = json!({"model": "new"});
        let allowed = vec!["model".to_string()];

        let outcome =
            apply_overrides(&base, &frontmatter, &allowed).expect("override should succeed");

        assert_eq!(outcome.resolved, json!({"model": "new"}));
        assert!(outcome.ignored.is_empty());
    }

    // 6. Frontmatter not an object -> error. Cover several non-object kinds.
    #[test]
    fn apply_overrides_rejects_non_object_frontmatter() {
        let base = json!({});
        let allowed: Vec<String> = vec![];

        let cases: &[(Value, &str)] = &[
            (Value::Null, "null"),
            (json!([1, 2, 3]), "array"),
            (json!("hello"), "string"),
            (json!(42), "number"),
            (json!(true), "bool"),
        ];

        for (frontmatter, expected_kind) in cases {
            let err = apply_overrides(&base, frontmatter, &allowed)
                .expect_err("non-object frontmatter must fail");
            match err {
                OverrideError::FrontmatterNotObject { actual } => {
                    assert_eq!(
                        actual, *expected_kind,
                        "wrong kind tag for frontmatter {frontmatter:?}"
                    );
                }
                OverrideError::BaseConfigNotObject { actual } => {
                    panic!(
                        "expected FrontmatterNotObject for {frontmatter:?}, \
                         got BaseConfigNotObject {{ actual: {actual:?} }}"
                    );
                }
            }
        }
    }

    // 7. Base config not an object -> error.
    #[test]
    fn apply_overrides_rejects_non_object_base_config() {
        let base = json!([1, 2, 3]);
        let frontmatter = json!({});
        let allowed: Vec<String> = vec![];

        let err =
            apply_overrides(&base, &frontmatter, &allowed).expect_err("non-object base must fail");
        match err {
            OverrideError::BaseConfigNotObject { actual } => assert_eq!(actual, "array"),
            OverrideError::FrontmatterNotObject { actual } => {
                panic!(
                    "expected BaseConfigNotObject, \
                     got FrontmatterNotObject {{ actual: {actual:?} }}"
                );
            }
        }
    }

    // 8. Empty allowed list rejects all overrides.
    #[test]
    fn apply_overrides_with_empty_allowed_list_rejects_everything() {
        let base = json!({"a": 1});
        let frontmatter = json!({"a": 2, "b": 3});
        let allowed: Vec<String> = vec![];

        let outcome =
            apply_overrides(&base, &frontmatter, &allowed).expect("override should succeed");

        assert_eq!(outcome.resolved, base);
        // Sorted output: "a", "b".
        assert_eq!(outcome.ignored, vec!["a".to_string(), "b".to_string()]);
    }

    // 9. ignored is sorted regardless of frontmatter key order.
    #[test]
    fn apply_overrides_ignored_is_sorted_lexicographically() {
        let base = json!({});
        // Insert keys in reverse-alphabetical order; serde_json::Map preserves
        // insertion order with the `preserve_order` feature off (BTreeMap), but
        // we assert sorted output regardless to keep the contract explicit.
        let frontmatter = json!({"zebra": 1, "alpha": 2, "mango": 3});
        let allowed: Vec<String> = vec![];

        let outcome =
            apply_overrides(&base, &frontmatter, &allowed).expect("override should succeed");

        assert_eq!(
            outcome.ignored,
            vec![
                "alpha".to_string(),
                "mango".to_string(),
                "zebra".to_string()
            ]
        );
    }
}
