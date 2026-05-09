//! Thin wrapper over the `jsonschema` crate.
//!
//! Exists so the registry (Phase 4) and the global-config plan get a stable
//! surface that survives upstream API churn or a crate swap. The wrapper
//! deliberately avoids exposing `jsonschema` types in its public API.
//!
//! Only five items are public: [`CompiledSchema`], [`SchemaError`],
//! [`SchemaValidationError`], [`SchemaCompileError`], and [`compile`].
//! Everything else is an implementation detail.

#![warn(missing_docs)]

use serde_json::Value;
use thiserror::Error;

/// A compiled JSON Schema ready to validate against.
///
/// Compile once, validate many times. Compilation is the expensive step;
/// `validate` is meant to be called repeatedly across config reloads or
/// per-request payloads.
pub struct CompiledSchema {
    inner: jsonschema::JSONSchema,
}

impl CompiledSchema {
    /// Validate a value against the compiled schema.
    ///
    /// Returns `Ok(())` on success, or a [`SchemaValidationError`] carrying
    /// every validation failure. The underlying `jsonschema` crate reports
    /// all failures (not just the first), and this wrapper preserves that
    /// behavior so callers can surface comprehensive diagnostics.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaValidationError`] when `value` does not satisfy the
    /// schema. Its `errors` vector is non-empty and contains one entry per
    /// detected violation, each tagged with a JSON Pointer to the failing
    /// location.
    pub fn validate(&self, value: &Value) -> Result<(), SchemaValidationError> {
        match self.inner.validate(value) {
            Ok(()) => Ok(()),
            Err(errors) => Err(SchemaValidationError {
                errors: errors
                    .map(|e| SchemaError::from_validation_error(&e))
                    .collect(),
            }),
        }
    }
}

/// One or more validation failures. Returned by [`CompiledSchema::validate`].
///
/// Wraps `Vec<SchemaError>` so callers can `?`-bubble through
/// [`std::error::Error`] chains. The contained vector is never empty
/// (validation is only `Err` if at least one failure was reported), but the
/// type does not enforce non-empty at the type level.
#[derive(Debug, Clone, Error)]
pub struct SchemaValidationError {
    /// All validation failures in encounter order.
    pub errors: Vec<SchemaError>,
}

impl std::fmt::Display for SchemaValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "schema validation failed ({} error(s))",
            self.errors.len()
        )?;
        for e in &self.errors {
            write!(f, "; {e}")?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for CompiledSchema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The inner `JSONSchema` does not implement Debug in a useful way,
        // and exposing it would leak the upstream type. Print a stable tag.
        f.debug_struct("CompiledSchema").finish_non_exhaustive()
    }
}

/// A single schema validation failure.
///
/// Field-path-aware so callers (plan 4 diagnostics) can report precise
/// locations. Owned data only: safe to return across async boundaries and
/// outlives the input value the failure was produced from.
#[derive(Debug, Clone)]
pub struct SchemaError {
    /// JSON Pointer (RFC 6901) to the failing value, e.g.,
    /// `/backends/claude-sdk/model`. Empty string means the root value.
    pub pointer: String,
    /// Human-readable description of the failure.
    pub message: String,
}

impl SchemaError {
    /// Convert a borrowed `jsonschema::ValidationError` into an owned
    /// [`SchemaError`]. Kept private so the `jsonschema` type does not leak
    /// into the public surface.
    fn from_validation_error(error: &jsonschema::ValidationError<'_>) -> Self {
        Self {
            pointer: error.instance_path.to_string(),
            message: format!("{error}"),
        }
    }
}

impl std::fmt::Display for SchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.pointer.is_empty() {
            write!(f, "(root): {}", self.message)
        } else {
            write!(f, "{}: {}", self.pointer, self.message)
        }
    }
}

impl std::error::Error for SchemaError {}

/// Failure to compile a schema document (malformed schema, unsupported
/// draft, etc.).
///
/// Distinct from [`SchemaError`], which is a validation failure against an
/// already-valid schema. The split lets callers handle "the operator wrote
/// a bad schema" separately from "the value did not match a good schema."
#[derive(Debug, Clone, Error)]
#[error("schema compilation failed at {schema_path}: {message}")]
pub struct SchemaCompileError {
    /// JSON Pointer (RFC 6901) into the schema document where compilation failed.
    /// Empty string means the failure is at the root of the schema.
    pub schema_path: String,
    /// Human-readable message describing why compilation failed.
    pub message: String,
}

/// Compile a JSON Schema document. The wrapper sets Draft 2020-12 as the fallback draft
/// (used when the document does not declare `$schema`); documents that declare `$schema`
/// keep their declared draft.
///
/// Per the foundation plan's Open Questions, Draft 2020-12 is the project's default;
/// Draft 7 (or any other declared draft) is honored when the schema declares it.
///
/// # Errors
///
/// Returns [`SchemaCompileError`] when the schema document is malformed,
/// references unsupported features, or otherwise fails the `jsonschema`
/// crate's compilation step.
pub fn compile(schema: &Value) -> Result<CompiledSchema, SchemaCompileError> {
    let inner = jsonschema::JSONSchema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .compile(schema)
        .map_err(|e| SchemaCompileError {
            schema_path: e.schema_path.to_string(),
            message: format!("{e}"),
        })?;
    Ok(CompiledSchema { inner })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn simple_object_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "x": {"type": "integer"}
            },
            "required": ["x"]
        })
    }

    #[test]
    fn valid_value_passes() {
        let schema = compile(&simple_object_schema()).expect("schema compiles");
        assert!(schema.validate(&json!({"x": 1})).is_ok());
    }

    #[test]
    fn invalid_value_reports_pointer_and_type() {
        let schema = compile(&simple_object_schema()).expect("schema compiles");
        let err = schema
            .validate(&json!({"x": "not-int"}))
            .expect_err("should reject non-integer");

        assert!(!err.errors.is_empty(), "expected at least one error");
        let hit = err
            .errors
            .iter()
            .find(|e| e.pointer == "/x")
            .expect("error pointer at /x");
        assert!(
            hit.message.to_lowercase().contains("integer"),
            "message should mention 'integer', got: {}",
            hit.message
        );
    }

    #[test]
    fn missing_required_reports_root_pointer() {
        let schema = compile(&simple_object_schema()).expect("schema compiles");
        let err = schema
            .validate(&json!({}))
            .expect_err("should reject missing required");

        // Missing-required is reported at the root, not at the missing child path.
        let hit = err
            .errors
            .iter()
            .find(|e| e.pointer.is_empty())
            .expect("error at root pointer");
        assert!(
            hit.message.to_lowercase().contains("required")
                || hit.message.to_lowercase().contains("\"x\""),
            "message should reference required/x, got: {}",
            hit.message
        );
    }

    #[test]
    fn multiple_failures_collected() {
        let schema = compile(&json!({
            "type": "object",
            "properties": {
                "a": {"type": "integer"},
                "b": {"type": "integer"}
            },
            "required": ["a", "b"]
        }))
        .expect("schema compiles");

        let err = schema
            .validate(&json!({}))
            .expect_err("should report two missing required fields");
        assert!(
            err.errors.len() >= 2,
            "expected at least two errors for two missing fields, got {}: {:?}",
            err.errors.len(),
            err.errors
        );
    }

    #[test]
    fn malformed_schema_returns_compile_error() {
        // `"type"` only accepts a known set of strings; "not-a-real-type" is rejected
        // by the schema metaschema during compilation.
        let bad = json!({"type": "not-a-real-type"});
        let err = compile(&bad).expect_err("should fail to compile");
        assert!(
            !err.message.is_empty(),
            "compile error should carry a message"
        );
        // Display formats both fields together.
        assert!(err.to_string().contains("schema compilation failed"));
    }

    #[test]
    fn compiled_schema_is_reusable() {
        let schema = compile(&simple_object_schema()).expect("schema compiles");

        // First call: passing input.
        assert!(schema.validate(&json!({"x": 1})).is_ok());

        // Second call on the same compiled schema: failing input.
        let err = schema
            .validate(&json!({"x": "nope"}))
            .expect_err("second call should fail as expected");
        assert!(err.errors.iter().any(|e| e.pointer == "/x"));

        // Third call: passing again, to confirm no internal state was mutated.
        assert!(schema.validate(&json!({"x": 42})).is_ok());
    }

    #[test]
    fn defaults_to_draft_2020_12_when_schema_unspecified() {
        // `prefixItems` is a Draft 2020-12 keyword. Under Draft 7 (the jsonschema crate's
        // runtime default), it is silently treated as an unknown keyword and not enforced.
        // Under Draft 2020-12 it constrains the array prefix.
        let schema = json!({
            "type": "array",
            "prefixItems": [{ "type": "string" }, { "type": "integer" }]
        });
        let compiled = compile(&schema).expect("schema compiles");
        let bad = json!([42, 42]); // first element should be string under 2020-12
        let result = compiled.validate(&bad);
        assert!(
            result.is_err(),
            "Draft 2020-12 prefixItems should reject wrong type at index 0"
        );
    }

    #[test]
    fn schema_error_display_distinguishes_root() {
        let root = SchemaError {
            pointer: String::new(),
            message: "missing required".into(),
        };
        let child = SchemaError {
            pointer: "/x".into(),
            message: "wrong type".into(),
        };
        assert_eq!(root.to_string(), "(root): missing required");
        assert_eq!(child.to_string(), "/x: wrong type");
    }

    #[test]
    fn declared_schema_keyword_is_honored() {
        // Declare Draft 7 via `$schema`. Draft 7 uses `definitions`; Draft 2020-12 uses
        // `$defs`. A schema that references `#/definitions/...` compiles successfully
        // under an explicit Draft 7 declaration and validates as expected.
        let schema = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": {
                "name": { "$ref": "#/definitions/nonEmptyString" }
            },
            "required": ["name"],
            "definitions": {
                "nonEmptyString": {
                    "type": "string",
                    "minLength": 1
                }
            }
        });
        let compiled = compile(&schema).expect("draft-7 schema compiles under declared $schema");
        assert!(compiled.validate(&json!({"name": "ok"})).is_ok());
        let err = compiled
            .validate(&json!({"name": ""}))
            .expect_err("empty string fails minLength");
        assert!(err.errors.iter().any(|e| e.pointer == "/name"));
    }

    #[test]
    fn schema_validation_error_display_aggregates_failures() {
        let err = SchemaValidationError {
            errors: vec![
                SchemaError {
                    pointer: String::new(),
                    message: "missing required".into(),
                },
                SchemaError {
                    pointer: "/x".into(),
                    message: "wrong type".into(),
                },
            ],
        };
        let s = err.to_string();
        assert!(
            s.starts_with("schema validation failed (2 error(s))"),
            "got: {s}"
        );
        assert!(s.contains("(root): missing required"), "got: {s}");
        assert!(s.contains("/x: wrong type"), "got: {s}");
    }

    #[test]
    fn schema_validation_error_implements_std_error() {
        // Compile-time guard: SchemaValidationError must implement std::error::Error
        // so callers can `?`-bubble it through error chains.
        fn assert_error<E: std::error::Error>() {}
        assert_error::<SchemaValidationError>();
        assert_error::<SchemaCompileError>();
    }
}
