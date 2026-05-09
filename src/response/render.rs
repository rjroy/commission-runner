//! Final response file render: frontmatter, summary, and turn log composition
//! (REQ-RESPONSE-3, REQ-RESPONSE-5, REQ-RESPONSE-13).
//!
//! The composer in this module emits the canonical on-disk shape that the
//! recovery path (Phase 5) will read back. There is intentionally no parser
//! here: round-trip is exercised by tests that re-derive structure from the
//! emitted bytes, but production reading lives in `recovery.rs`.

use super::frontmatter::{ResponseFrontmatter, ResponseStatus};
use super::sidecar::TurnRecord;
use super::ResponseError;
use crate::backend::BackendErrorCode;

/// Opening fence for the turn log JSONL block. Defined as a constant so the
/// triple-backtick literal does not appear inline in formatting code where it
/// could be mistaken for an unterminated markdown fence.
const TURN_LOG_FENCE_OPEN: &str = "```jsonl\n";

/// Closing fence for the turn log JSONL block.
const TURN_LOG_FENCE_CLOSE: &str = "```\n";

/// Render the body of the `## Summary` section per REQ-RESPONSE-13.
///
/// Returns the body text only: no `## Summary` header, no leading blank line,
/// no trailing newline. The caller (typically [`compose_response_markdown`])
/// is responsible for surrounding it with the section header and the blank
/// lines that delimit it from the turn log.
#[must_use]
pub fn render_summary(fm: &ResponseFrontmatter) -> String {
    let mut out = String::new();
    out.push_str(&render_status_line(fm));

    if let Some(ms) = fm.duration_ms {
        out.push('\n');
        out.push_str(&render_duration_line(ms));
    }

    out.push_str("\n\n");
    out.push_str(&render_summary_body(fm));
    out
}

fn render_status_line(fm: &ResponseFrontmatter) -> String {
    match fm.status {
        ResponseStatus::Succeeded => "Status: succeeded".to_string(),
        ResponseStatus::Malformed => "Status: malformed".to_string(),
        ResponseStatus::Failed => {
            // Failed without a code is a programmer error: the constructors
            // never produce that shape. Render with a placeholder rather than
            // panicking so a corrupted-on-disk frontmatter still produces a
            // readable summary.
            let code = fm.error_code.map_or("unknown", error_code_wire_spelling);
            format!("Status: failed: {code}")
        }
    }
}

/// Wire spelling of the error code as it appears in JSON/YAML
/// (`#[serde(rename_all = "snake_case")]`). An explicit match is preferred
/// over `serde_json::to_string` here: it allocates nothing, reads cleanly,
/// and turns "added a variant without thinking" into a compile error.
const fn error_code_wire_spelling(code: BackendErrorCode) -> &'static str {
    match code {
        BackendErrorCode::Cancelled => "cancelled",
        BackendErrorCode::Timeout => "timeout",
        BackendErrorCode::Auth => "auth",
        BackendErrorCode::Transport => "transport",
        BackendErrorCode::Protocol => "protocol",
        BackendErrorCode::Internal => "internal",
    }
}

fn render_duration_line(ms: u64) -> String {
    if ms < 1000 {
        format!("Duration: {ms}ms")
    } else {
        // 3-decimal seconds. f64 is fine for ms values: u64::MAX ms is well
        // beyond any realistic run, and the precision we care about (3
        // decimals from a millisecond integer) is exactly representable.
        #[allow(clippy::cast_precision_loss)]
        let seconds = ms as f64 / 1000.0;
        format!("Duration: {seconds:.3}s")
    }
}

fn render_summary_body(fm: &ResponseFrontmatter) -> String {
    match fm.status {
        ResponseStatus::Succeeded => fm.last_assistant_text.as_deref().map_or_else(
            || "No assistant message produced.".to_string(),
            render_blockquote,
        ),
        ResponseStatus::Failed | ResponseStatus::Malformed => {
            // If `error_message` is missing for a status that requires it, the
            // frontmatter is corrupt. Emit an empty paragraph rather than
            // panicking; the status line above already names the problem.
            fm.error_message.clone().unwrap_or_default()
        }
    }
}

/// Render a multi-line string as a markdown blockquote. Each line is prefixed
/// with `> `; empty lines become a bare `>` so blank lines inside the quoted
/// text survive the round-trip without collapsing the blockquote.
fn render_blockquote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 16);
    let mut first = true;
    for line in text.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        if line.is_empty() {
            out.push('>');
        } else {
            out.push_str("> ");
            out.push_str(line);
        }
    }
    out
}

/// Compose the full response file body per REQ-RESPONSE-3 and REQ-RESPONSE-5.
///
/// The result is a complete file payload (frontmatter + summary + turn log)
/// ending in a single trailing newline; the caller writes it as-is.
///
/// # Errors
///
/// Returns [`ResponseError::Yaml`] if the frontmatter cannot be serialized to
/// YAML, or [`ResponseError::Json`] if any [`TurnRecord`] cannot be serialized
/// to JSON. Neither failure should occur for a frontmatter built through the
/// status-specific constructors with serde-clean turn payloads, but the
/// composer surfaces them rather than panicking.
pub fn compose_response_markdown(
    fm: &ResponseFrontmatter,
    turns: &[TurnRecord],
) -> Result<String, ResponseError> {
    let yaml = serde_yaml_ng::to_string(fm)?;

    let mut out = String::with_capacity(yaml.len() + 256);
    out.push_str("---\n");
    // `serde_yaml_ng::to_string` ends with a single `\n`; we rely on that so the
    // closing fence sits on its own line. The composer test asserts the exact
    // shape end-to-end so any future change in the emitter's trailing-newline
    // behavior surfaces immediately.
    out.push_str(&yaml);
    out.push_str("---\n\n");

    out.push_str("## Summary\n\n");
    out.push_str(&render_summary(fm));
    out.push_str("\n\n");

    out.push_str("## Turn Log\n\n");
    out.push_str(TURN_LOG_FENCE_OPEN);
    for turn in turns {
        let line = serde_json::to_string(turn)?;
        // coverage: deliberately uncovered — tripwire for `serde_json` ever
        // emitting a literal newline inside a string. Unreachable today.
        debug_assert!(
            !line.contains('\n'),
            "serde_json::to_string produced an embedded newline in turn record"
        );
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(TURN_LOG_FENCE_CLOSE);

    Ok(out)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use chrono::Utc;
    use serde_json::json;

    use super::*;
    use crate::backend::{BackendErrorCode, MessageRole, TokenUsage};
    use crate::response::frontmatter::{FrontmatterCommon, ResponseFrontmatter};

    fn sample_common(turn_count: u64) -> FrontmatterCommon {
        FrontmatterCommon {
            intent_id: 7,
            dir_name: "alpha".to_string(),
            filename: "intent-001.md".to_string(),
            intent_path: "/work/alpha/intent-001.md".to_string(),
            intent_content_hash: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                .to_string(),
            backend: "fake".to_string(),
            started_at: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap(),
            ended_at: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 1).unwrap(),
            turn_count,
        }
    }

    #[test]
    fn summary_succeeded_with_text_renders_as_blockquote() {
        let fm = ResponseFrontmatter::for_success(
            sample_common(1),
            50,
            None,
            Some("hello\nworld".to_string()),
        );
        let summary = render_summary(&fm);
        assert_eq!(
            summary,
            "Status: succeeded\nDuration: 50ms\n\n> hello\n> world"
        );
    }

    #[test]
    fn summary_succeeded_without_text_renders_placeholder() {
        let fm = ResponseFrontmatter::for_success(sample_common(0), 50, None, None);
        let summary = render_summary(&fm);
        assert_eq!(
            summary,
            "Status: succeeded\nDuration: 50ms\n\nNo assistant message produced."
        );
    }

    #[test]
    fn summary_succeeded_blockquote_preserves_blank_lines() {
        let fm = ResponseFrontmatter::for_success(
            sample_common(1),
            50,
            None,
            Some("first\n\nthird".to_string()),
        );
        let summary = render_summary(&fm);
        // Blank line in the source becomes a bare `>` so the blockquote is
        // unbroken.
        assert!(
            summary.ends_with("> first\n>\n> third"),
            "unexpected blockquote shape: {summary}"
        );
    }

    #[test]
    fn summary_failed_emits_status_with_code_and_message() {
        let fm = ResponseFrontmatter::for_failure(
            sample_common(0),
            500,
            BackendErrorCode::Auth,
            "bad token".to_string(),
        );
        let summary = render_summary(&fm);
        assert_eq!(
            summary,
            "Status: failed: auth\nDuration: 500ms\n\nbad token"
        );
    }

    #[test]
    fn summary_failed_lowercases_every_error_code_variant() {
        for (code, wire) in [
            (BackendErrorCode::Cancelled, "cancelled"),
            (BackendErrorCode::Timeout, "timeout"),
            (BackendErrorCode::Auth, "auth"),
            (BackendErrorCode::Transport, "transport"),
            (BackendErrorCode::Protocol, "protocol"),
            (BackendErrorCode::Internal, "internal"),
        ] {
            let fm =
                ResponseFrontmatter::for_failure(sample_common(0), 10, code, "msg".to_string());
            let summary = render_summary(&fm);
            assert!(
                summary.starts_with(&format!("Status: failed: {wire}\n")),
                "expected wire spelling {wire} for {code:?}; got:\n{summary}"
            );
        }
    }

    #[test]
    fn summary_malformed_omits_duration_line() {
        let fm = ResponseFrontmatter::for_malformed(sample_common(0), "boom".to_string());
        let summary = render_summary(&fm);
        assert_eq!(summary, "Status: malformed\n\nboom");
        assert!(
            !summary.contains("Duration:"),
            "malformed must not emit a duration line; got:\n{summary}"
        );
    }

    #[test]
    fn summary_duration_under_one_second_uses_ms_suffix() {
        let fm = ResponseFrontmatter::for_success(sample_common(0), 50, None, None);
        let summary = render_summary(&fm);
        assert!(summary.contains("Duration: 50ms"), "got: {summary}");
    }

    #[test]
    fn summary_duration_at_least_one_second_uses_three_decimal_seconds() {
        let fm = ResponseFrontmatter::for_success(sample_common(0), 1234, None, None);
        let summary = render_summary(&fm);
        assert!(summary.contains("Duration: 1.234s"), "got: {summary}");
    }

    #[test]
    fn summary_duration_exactly_one_second_renders_one_dot_zero_zero_zero() {
        let fm = ResponseFrontmatter::for_success(sample_common(0), 1000, None, None);
        let summary = render_summary(&fm);
        assert!(summary.contains("Duration: 1.000s"), "got: {summary}");
    }

    fn sample_message(seq: u64) -> TurnRecord {
        TurnRecord::Message {
            seq,
            ts: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap(),
            role: MessageRole::Assistant,
            text: format!("msg {seq}"),
        }
    }

    fn sample_tool_call(seq: u64) -> TurnRecord {
        TurnRecord::ToolCall {
            seq,
            ts: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 1).unwrap(),
            id: format!("call-{seq}"),
            name: "shell".to_string(),
            arguments: json!({ "cmd": "ls" }),
        }
    }

    fn sample_tool_result(seq: u64) -> TurnRecord {
        TurnRecord::ToolResult {
            seq,
            ts: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 2).unwrap(),
            call_id: format!("call-{seq}"),
            result: json!({ "exit": 0 }),
            is_error: false,
        }
    }

    #[test]
    fn compose_emits_expected_top_level_structure() {
        let fm =
            ResponseFrontmatter::for_success(sample_common(0), 50, None, Some("hi".to_string()));
        let out = compose_response_markdown(&fm, &[]).expect("compose");

        assert!(
            out.starts_with("---\n"),
            "must start with ---\\n; got:\n{out}"
        );
        assert!(
            out.contains("\n---\n\n## Summary\n\n"),
            "must close frontmatter with ---\\n then blank line then summary header; got:\n{out}"
        );
        assert!(
            out.contains("\n\n## Turn Log\n\n```jsonl\n```\n"),
            "empty turn log must still emit fenced jsonl block; got:\n{out}"
        );
        assert!(
            out.ends_with("```\n"),
            "must end with closing fence + trailing newline; got:\n{out}"
        );
    }

    #[test]
    fn compose_with_turns_round_trips_frontmatter_and_records() {
        let fm = ResponseFrontmatter::for_success(
            sample_common(3),
            1500,
            Some(TokenUsage {
                input: 4,
                output: 5,
                total: 9,
            }),
            Some("done".to_string()),
        );
        let turns = vec![
            sample_message(1),
            sample_tool_call(2),
            sample_tool_result(3),
        ];
        let out = compose_response_markdown(&fm, &turns).expect("compose");

        // Find the YAML block bounded by --- fences.
        let after_open = out.strip_prefix("---\n").expect("opening fence");
        let close_idx = after_open
            .find("\n---\n")
            .expect("closing fence on its own line");
        let yaml = &after_open[..=close_idx]; // include the trailing `\n` before `---`
        let parsed_fm: ResponseFrontmatter = serde_yaml_ng::from_str(yaml).expect("parse yaml");
        assert_eq!(parsed_fm, fm);

        // After the frontmatter, find the turn log fence.
        let rest = &after_open[close_idx + "\n---\n".len()..];
        let fence_idx = rest.find("```jsonl\n").expect("turn log fence");
        let body = &rest[fence_idx + "```jsonl\n".len()..];
        let close_fence_idx = body.find("```\n").expect("closing turn log fence");
        let jsonl = &body[..close_fence_idx];

        let parsed: Vec<TurnRecord> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).expect("parse turn"))
            .collect();
        assert_eq!(parsed, turns);
    }

    #[test]
    fn compose_with_no_turns_yields_zero_records_between_fences() {
        let fm = ResponseFrontmatter::for_malformed(sample_common(0), "boom".to_string());
        let out = compose_response_markdown(&fm, &[]).expect("compose");

        let fence_open = "```jsonl\n";
        let fence_close = "```\n";
        let open_idx = out.find(fence_open).expect("opening fence");
        let after_open = &out[open_idx + fence_open.len()..];
        let close_idx = after_open.find(fence_close).expect("closing fence");
        let between = &after_open[..close_idx];
        assert!(
            between.is_empty(),
            "empty turn log block must be empty between fences; got: {between:?}"
        );
    }

    #[test]
    fn compose_serializes_turn_records_without_embedded_newlines() {
        let fm = ResponseFrontmatter::for_success(sample_common(1), 10, None, None);
        let weird = TurnRecord::Message {
            seq: 1,
            ts: Utc.with_ymd_and_hms(2026, 5, 9, 12, 0, 0).unwrap(),
            role: MessageRole::Assistant,
            text: "line one\nline two".to_string(),
        };
        let out = compose_response_markdown(&fm, &[weird]).expect("compose");

        // Extract the jsonl body and confirm it contains exactly one record line.
        let fence_open = "```jsonl\n";
        let fence_close = "```\n";
        let open_idx = out.find(fence_open).expect("opening fence");
        let after_open = &out[open_idx + fence_open.len()..];
        let close_idx = after_open.find(fence_close).expect("closing fence");
        let between = &after_open[..close_idx];
        let lines: Vec<&str> = between.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "expected exactly one jsonl line; got: {between:?}"
        );
        // The escaped newline survives as the two-character sequence \n.
        assert!(
            lines[0].contains("line one\\nline two"),
            "newline in text must be JSON-escaped, not literal; got: {}",
            lines[0]
        );
    }
}
