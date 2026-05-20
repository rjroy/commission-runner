//! Annotated YAML reference output for the `config schema` subcommand.
//!
//! The goal is a self-contained, copy-paste-ready config file reference that
//! gives an LLM or a human enough detail to build or update a
//! commission-runner config file from scratch without consulting external
//! documentation.
//!
//! Per-backend field documentation is derived entirely from the live registry:
//! field names, types, required/optional status, descriptions, enum variants,
//! defaults, and override-allowed flags all come from each backend's
//! `raw_schema()` and `override_allowed()`. Nothing about specific backends is
//! hardcoded here; adding a new backend or changing a field description
//! automatically flows through to this output.

use std::fmt::Write as _;

use serde_json::Value;

use crate::backend::registry::Registry;

/// Print the full config schema reference to a `String`.
///
/// When `backend` is `Some`, only that backend's section is printed.
/// When `None`, all registered backends are shown in lexicographic order.
#[must_use]
pub fn render(registry: &Registry, backend: Option<&str>) -> String {
    let mut out = String::new();
    write_file_overview(&mut out);
    write_globals_section(&mut out);
    write_intent_dirs_header(&mut out);

    let mut found_any = false;
    for (selector, entry) in registry.iter_sorted() {
        if let Some(filter) = backend {
            if selector != filter {
                continue;
            }
        }
        found_any = true;
        write_backend_section(
            &mut out,
            selector,
            entry.raw_schema(),
            entry.override_allowed(),
        );
    }

    if !found_any {
        if let Some(name) = backend {
            _ = writeln!(
                out,
                "# (no backend named {name:?} is registered in this build)"
            );
        }
    }

    write_env_interpolation_note(&mut out);
    out
}

// ── Static prose sections ─────────────────────────────────────────────────────

fn write_file_overview(out: &mut String) {
    out.push_str(
        "# commission-runner configuration reference\n\
         # -----------------------------------------------\n\
         # Format: TOML  |  Schema version: 1\n\
         #\n\
         # This file is the single source of truth for the commission-runner service.\n\
         # It controls global service settings and wires watched directories to backends.\n\
         #\n\
         # Usage:\n\
         #   commission-runner --config <PATH> serve\n\
         #\n\
         # Env interpolation:\n\
         #   String values may embed ${ENV_VAR}. The runner resolves them at load time.\n\
         #   Unset variables are a fatal error. Interpolated fields are redacted in logs.\n\
         #\n\
         # Paths:\n\
         #   Relative paths are resolved against the directory containing this file.\n\
         #   Tilde (~) is NOT expanded; use absolute paths or ${HOME}/... instead.\n\
         \n\
         schema_version = 1\n\
         \n",
    );
}

/// Produce `# ── <label> ─────...` header lines with a fixed total width.
/// The box-drawing character (U+2500) fills to column 79.
fn section_header(label: &str) -> String {
    // `# ── ` prefix (4 display chars) + label + ` ` + fill
    let prefix = "# \u{2500}\u{2500} ";
    let suffix_start = " ";
    let used = prefix.chars().count() + label.chars().count() + suffix_start.len();
    let total: usize = 79;
    let fill = total.saturating_sub(used);
    format!("{prefix}{label}{suffix_start}{}", "\u{2500}".repeat(fill))
}

fn write_globals_section(out: &mut String) {
    _ = writeln!(out, "{}", section_header("globals"));
    out.push_str(
        "# Process-wide settings. All fields are optional; defaults are shown.\n\
         #\n\
         [globals]\n\
         \n\
         # Path to the shared SQLite state database.\n\
         # Default: \"state.db\" (resolved against the config file's directory).\n\
         state_db_path = \"state.db\"\n\
         \n\
         # Minimum log level emitted by the service.\n\
         # One of: \"error\" | \"warn\" | \"info\" | \"debug\" | \"trace\"\n\
         # Default: \"info\"\n\
         log_level = \"info\"\n\
         \n\
         # Log output format.\n\
         # One of: \"text\" (human-readable) | \"json\" (structured, for log aggregators)\n\
         # Default: \"text\"\n\
         log_format = \"text\"\n\
         \n\
         # Soft cancellation deadline for backend runs, in seconds.\n\
         # The runner signals cancellation after this many seconds; backends are\n\
         # expected to finish within a short grace period afterward.\n\
         # Must be >= 1.  Default: 300 (5 minutes)\n\
         cancellation_deadline_secs = 300\n\
         \n",
    );
}

fn write_intent_dirs_header(out: &mut String) {
    _ = writeln!(out, "{}", section_header("intent_dirs"));
    out.push_str(
        "# One entry per watched directory. The runner monitors each intent_dir for\n\
         # new intent files and dispatches them to the configured backend.\n\
         # Multiple entries may share a backend type with different configs.\n\
         \n",
    );
}

fn write_env_interpolation_note(out: &mut String) {
    _ = writeln!(
        out,
        "{}",
        section_header("Environment variable interpolation")
    );
    out.push_str(
        "# Any string value in this file may reference environment variables:\n\
         #\n\
         #   state_db_path = \"${HOME}/.local/share/commission-runner/state.db\"\n\
         #   system_prompt = \"${AGENT_PROMPT}\"\n\
         #\n\
         # Rules:\n\
         #   - Variables are resolved once at load time (not at run time).\n\
         #   - An unset variable is a fatal load error.\n\
         #   - Fields whose final value came from interpolation are redacted in logs.\n\
         #   - Tilde (~) is NOT a recognized expansion; use ${HOME} instead.\n",
    );
}

// ── Schema-driven backend section ─────────────────────────────────────────────

/// Render one `[[intent_dirs]]` example for `selector`, driving all field
/// details from `schema` and `override_allowed`.
fn write_backend_section(
    out: &mut String,
    selector: &str,
    schema: &Value,
    override_allowed: &[String],
) {
    _ = writeln!(out, "# Example entry using the `{selector}` backend:");
    out.push_str("[[intent_dirs]]\n");
    out.push_str(
        "# Unique name for this dispatch entry. Used in log output and state records.\n\
         # Required; must be unique across all [[intent_dirs]] entries.\n\
         name = \"my-project\"\n\
         \n\
         # Directory watched for incoming intent files. Required.\n\
         # Resolved against the config file's directory.\n\
         intent_dir = \"./intents/my-project\"\n\
         \n\
         # Directory where the backend writes response files. Required.\n\
         # Resolved against the config file's directory.\n\
         response_dir = \"./responses/my-project\"\n\
         \n",
    );
    _ = writeln!(out, "# Backend selector — must be exactly \"{selector}\".");
    _ = writeln!(out, "backend = \"{selector}\"\n");

    write_backend_config_block(out, selector, schema, override_allowed);
    out.push('\n');
}

/// Render the `[backend_config]` block by walking the schema's `properties`.
fn write_backend_config_block(
    out: &mut String,
    selector: &str,
    schema: &Value,
    override_allowed: &[String],
) {
    _ = writeln!(
        out,
        "{}",
        section_header(&format!("backend_config for `{selector}`"))
    );
    out.push_str("# Unknown fields are rejected at load time.\n");
    out.push_str("[backend_config]\n\n");

    let required = required_fields(schema);
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        out.push_str("# (schema has no documented properties)\n");
        return;
    };

    // Required fields first, then optional — matches what an operator needs to fill in.
    let mut req_fields: Vec<(&String, &Value)> = Vec::new();
    let mut opt_fields: Vec<(&String, &Value)> = Vec::new();
    for (name, prop) in properties {
        if required.contains(&name.as_str()) {
            req_fields.push((name, prop));
        } else {
            opt_fields.push((name, prop));
        }
    }

    if !req_fields.is_empty() {
        out.push_str("# Required fields\n");
        out.push_str("# ----------------\n");
        for (name, prop) in &req_fields {
            write_field(out, name, prop, &required, override_allowed, false);
        }
    }

    if !opt_fields.is_empty() {
        out.push_str("# Optional fields (comment out or omit to accept the default)\n");
        out.push_str("# -------------------------------------------------------------\n");
        for (name, prop) in &opt_fields {
            write_field(out, name, prop, &required, override_allowed, true);
        }
    }

    // Override summary at the end.
    if !override_allowed.is_empty() {
        out.push_str(
            "# Per-intent frontmatter override:\n\
             #   An intent file may include a frontmatter block that overrides\n\
             #   a subset of these fields for that run only.\n",
        );
        _ = writeln!(
            out,
            "#   Override-allowed fields: {}",
            override_allowed
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

/// Render one field as a commented TOML entry with inline annotations.
fn write_field(
    out: &mut String,
    name: &str,
    prop: &Value,
    required: &[&str],
    override_allowed: &[String],
    comment_out: bool,
) {
    let prefix = if comment_out { "# " } else { "" };

    // Description
    if let Some(desc) = prop.get("description").and_then(Value::as_str) {
        _ = writeln!(out, "# {desc}");
    }

    // Type annotation
    let type_str = format_type(prop);
    if !type_str.is_empty() {
        _ = writeln!(out, "# Type: {type_str}");
    }

    // Enum variants
    if let Some(variants) = enum_variants(prop) {
        _ = writeln!(out, "# Values: {}", variants.join(" | "));
    }

    // Required / optional
    if required.contains(&name) {
        out.push_str("# Required.\n");
    } else {
        // Default value from schema, or generic "none"
        let default_hint = schema_default_hint(prop);
        _ = writeln!(out, "# Default: {default_hint}");
    }

    // Override flag
    if override_allowed.iter().any(|a| a == name) {
        out.push_str("# Override-allowed: yes (per-intent frontmatter may set this).\n");
    }

    // The TOML line itself
    let example_val = example_value(prop, required.contains(&name));
    _ = writeln!(out, "{prefix}{name} = {example_val}");
    out.push('\n');
}

// ── Schema introspection helpers ──────────────────────────────────────────────

/// Extract `required` field names from a JSON Schema object.
fn required_fields(schema: &Value) -> Vec<&str> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<&str>>())
        .unwrap_or_default()
}

/// Format the `type` field of a property into a human-readable string.
///
/// JSON Schema allows `"type"` to be a string or an array of strings.
/// We strip `"null"` from arrays because optional fields are already flagged
/// via the Default annotation; showing `string | null` adds noise.
fn format_type(prop: &Value) -> String {
    match prop.get("type") {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(types)) => {
            let non_null: Vec<&str> = types
                .iter()
                .filter_map(Value::as_str)
                .filter(|&t| t != "null")
                .collect();
            non_null.join(" | ")
        }
        // `oneOf` / no `type` — describe generically
        None if prop.get("oneOf").is_some() => "one of the listed variants".to_owned(),
        _ => String::new(),
    }
}

/// Extract enum variant strings from a property, handling both direct `enum`
/// arrays and `oneOf` patterns where one branch has an `enum`.
fn enum_variants(prop: &Value) -> Option<Vec<String>> {
    // Direct enum
    if let Some(arr) = prop.get("enum").and_then(Value::as_array) {
        let variants: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(|s| format!("\"{s}\""))
            .collect();
        if !variants.is_empty() {
            return Some(variants);
        }
    }
    // oneOf pattern: look for a branch with an "enum"
    if let Some(one_of) = prop.get("oneOf").and_then(Value::as_array) {
        for branch in one_of {
            if let Some(arr) = branch.get("enum").and_then(Value::as_array) {
                let variants: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| format!("\"{s}\""))
                    .collect();
                if !variants.is_empty() {
                    return Some(variants);
                }
            }
        }
    }
    None
}

/// Produce a short default-value hint from the schema's `"default"` key,
/// or fall back to a type-appropriate description.
fn schema_default_hint(prop: &Value) -> String {
    if let Some(default) = prop.get("default") {
        return match default {
            Value::String(s) => format!("\"{s}\""),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Null => "null (none)".to_owned(),
            other => other.to_string(),
        };
    }
    // No explicit default — use type to suggest meaning of absence
    match prop.get("type") {
        Some(Value::Array(_)) | None => "none (omit this field)".to_owned(),
        _ => "none".to_owned(),
    }
}

/// Produce a TOML-literal example value for a field.
///
/// Required fields get a concrete placeholder; optional ones get a
/// type-appropriate placeholder that makes the type obvious.
fn example_value(prop: &Value, required: bool) -> String {
    // Use the schema default if present
    if let Some(default) = prop.get("default") {
        return match default {
            Value::String(s) => format!("\"{s}\""),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            other => other.to_string(),
        };
    }

    // Use the first enum variant as the example
    if let Some(variants) = enum_variants(prop) {
        if let Some(first) = variants.first() {
            return first.clone();
        }
    }

    // Fall back on type
    let type_str = format_type(prop);
    match type_str.as_str() {
        "string" if required => "\"/path/to/directory\"".to_owned(),
        "string" => "\"example\"".to_owned(),
        "integer" => "0".to_owned(),
        "boolean" => "false".to_owned(),
        "array" | "array | null" => "[]".to_owned(),
        _ => "{}".to_owned(),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::registry;

    fn full_registry() -> Registry {
        registry::default_with_backends()
    }

    #[test]
    fn render_all_contains_both_backends() {
        let r = full_registry();
        let out = render(&r, None);
        assert!(
            out.contains("claude-sdk"),
            "must mention claude-sdk backend"
        );
        assert!(out.contains("pi-rpc"), "must mention pi-rpc backend");
        assert!(
            out.contains("schema_version = 1"),
            "must include schema_version"
        );
    }

    #[test]
    fn render_claude_sdk_filter_excludes_pi_rpc() {
        let r = full_registry();
        let out = render(&r, Some("claude-sdk"));
        // permission_mode is a claude-sdk-specific field (not in pi-rpc schema).
        assert!(
            out.contains("permission_mode"),
            "must include claude-sdk field"
        );
        // pi_cli_path is a pi-rpc-specific field (not in claude-sdk schema).
        assert!(
            !out.contains("pi_cli_path"),
            "must not include pi-rpc field"
        );
    }

    #[test]
    fn render_pi_rpc_filter_excludes_claude_sdk() {
        let r = full_registry();
        let out = render(&r, Some("pi-rpc"));
        // pi_cli_path is a pi-rpc-specific field (not in claude-sdk schema).
        assert!(
            out.contains("pi_cli_path"),
            "must include pi-rpc field"
        );
        // permission_mode is a claude-sdk-specific field (not in pi-rpc schema).
        assert!(
            !out.contains("permission_mode"),
            "must not include claude-sdk field"
        );
    }

    #[test]
    fn render_unknown_backend_emits_note() {
        let r = full_registry();
        let out = render(&r, Some("nonexistent"));
        assert!(
            out.contains("no backend named"),
            "must note unknown backend"
        );
    }

    #[test]
    fn render_all_contains_structural_markers() {
        let r = full_registry();
        let out = render(&r, None);
        assert!(out.contains("[globals]"));
        assert!(out.contains("[[intent_dirs]]"));
        assert!(out.contains("cancellation_deadline_secs"));
    }

    #[test]
    fn render_includes_override_allowed_summary() {
        let r = full_registry();
        let out = render(&r, Some("claude-sdk"));
        assert!(
            out.contains("Override-allowed fields:"),
            "must list override-allowed fields"
        );
        assert!(
            out.contains("system_prompt"),
            "system_prompt is override-allowed"
        );
    }

    #[test]
    fn render_shows_enum_variants_for_permission_mode() {
        let r = full_registry();
        let out = render(&r, Some("claude-sdk"));
        assert!(
            out.contains("accept_edits"),
            "permission_mode enum variants must appear"
        );
    }

    #[test]
    fn render_required_field_not_commented_out() {
        let r = full_registry();
        let out = render(&r, Some("claude-sdk"));
        // The [globals] structural field schema_version is required in TOML.
        assert!(
            out.contains("\nschema_version = 1"),
            "required TOML field must not be commented out"
        );
    }

    #[test]
    fn render_optional_field_is_commented_out() {
        let r = full_registry();
        let out = render(&r, Some("claude-sdk"));
        // Optional field system_prompt must be commented out.
        assert!(
            out.contains("\n# system_prompt = "),
            "optional field must be commented out"
        );
    }

    #[test]
    fn required_fields_extracts_correctly() {
        use serde_json::json;
        let schema = json!({"required": ["a", "b"], "properties": {}});
        let req = required_fields(&schema);
        assert_eq!(req, vec!["a", "b"]);
    }

    #[test]
    fn format_type_strips_null_from_array() {
        use serde_json::json;
        let prop = json!({"type": ["string", "null"]});
        assert_eq!(format_type(&prop), "string");
    }

    #[test]
    fn enum_variants_extracts_direct_enum() {
        use serde_json::json;
        let prop = json!({"enum": ["a", "b", "c"]});
        assert_eq!(
            enum_variants(&prop),
            Some(vec![r#""a""#.into(), r#""b""#.into(), r#""c""#.into()])
        );
    }
}
