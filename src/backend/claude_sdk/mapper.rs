//! JSONL event-to-turn translation for the `claude-sdk` backend.
//!
//! The `claude` CLI emits one JSON object per line. Each object has a `type`
//! field that drives dispatch. The cardinal rule (REQ-CLAUDE-12): within an
//! `assistant` event, content blocks are emitted as turns in their original
//! order regardless of kind. Text and tool-use blocks interleave as the CLI
//! delivered them.

use serde_json::Value;
use tracing::warn;

use crate::backend::{MessageRole, Turn};

/// Caller-visible outcome of processing one JSONL event.
#[derive(Debug)]
pub enum MapperOutput {
    /// Zero or more turns produced by this event.
    Turns(Vec<Turn>),
    /// The `result` event arrived with `is_error: false`; stream is complete.
    ResultEnd {
        /// Input token count from the CLI usage field.
        input_tokens: Option<u64>,
        /// Output token count from the CLI usage field.
        output_tokens: Option<u64>,
    },
    /// The `result` event arrived with `is_error: true`; stream is complete.
    ResultError {
        /// Error message from the CLI result field.
        message: String,
    },
    /// Event is valid but produces no turns (e.g. `system`, `rate_limit_event`).
    Ignored,
}

/// Translate one JSONL event value into a [`MapperOutput`].
///
/// The cardinal rule (REQ-CLAUDE-12): within an `assistant` message, blocks are
/// emitted as turns in their original order regardless of kind.
///
/// Unknown `type` values are warn-logged and mapped to `Ignored` so that future
/// CLI additions surface during development without crashing the runner.
#[must_use]
pub fn map_event(event: &Value) -> MapperOutput {
    match event["type"].as_str() {
        Some("assistant") => {
            let turns = map_assistant_content(&event["message"]["content"]);
            MapperOutput::Turns(turns)
        }
        Some("user") => {
            // The user event carries tool results in
            // event["message"]["content"], same nesting as assistant.
            let turns = map_user_content(&event["message"]["content"]);
            MapperOutput::Turns(turns)
        }
        Some("result") => {
            if event["is_error"].as_bool().unwrap_or(false) {
                let msg = event["result"]
                    .as_str()
                    .unwrap_or("unknown error")
                    .to_owned();
                MapperOutput::ResultError { message: msg }
            } else {
                MapperOutput::ResultEnd {
                    input_tokens: event["usage"]["input_tokens"].as_u64(),
                    output_tokens: event["usage"]["output_tokens"].as_u64(),
                }
            }
        }
        // Explicitly-known ignored types.
        Some("system" | "rate_limit_event" | "stream_event") => MapperOutput::Ignored,
        Some(other) => {
            warn!(
                target: "backend.claude_sdk",
                event_type = other,
                "unmapped claude cli event type"
            );
            MapperOutput::Ignored
        }
        None => {
            warn!(
                target: "backend.claude_sdk",
                "claude cli event missing 'type' field"
            );
            MapperOutput::Ignored
        }
    }
}

fn map_assistant_content(content: &Value) -> Vec<Turn> {
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    let mut turns = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => {
                let text = block["text"].as_str().unwrap_or_default();
                if !text.is_empty() {
                    turns.push(Turn::Message {
                        role: MessageRole::Assistant,
                        text: text.to_owned(),
                    });
                }
            }
            Some("tool_use") => {
                let id = block["id"].as_str().unwrap_or_default().to_owned();
                let name = block["name"].as_str().unwrap_or_default().to_owned();
                let arguments = block["input"].clone();
                turns.push(Turn::ToolCall {
                    id,
                    name,
                    arguments,
                });
            }
            Some("thinking") => warn_unmapped("thinking"),
            Some("image") => warn_unmapped("image"),
            Some(other) => warn_unmapped(other),
            None => warn_unmapped("<missing block type>"),
        }
    }
    turns
}

fn map_user_content(content: &Value) -> Vec<Turn> {
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    let mut turns = Vec::with_capacity(blocks.len());
    for block in blocks {
        if block["type"].as_str() == Some("tool_result") {
            let call_id = block["tool_use_id"].as_str().unwrap_or_default().to_owned();
            let is_error = block["is_error"].as_bool().unwrap_or(false);
            // `content` may be a string or an array of content blocks.
            let result = block["content"].clone();
            turns.push(Turn::ToolResult {
                call_id,
                result,
                is_error,
            });
        }
        // Other block types on user side are ignored per spec (REQ-CLAUDE-12).
    }
    turns
}

fn warn_unmapped(block_type: &str) {
    warn!(
        target: "backend.claude_sdk",
        block_type,
        "unmapped content block type"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    // 1. Cardinal rule: text/tool/text emits three turns in that order.
    #[test]
    fn assistant_blocks_preserve_order_across_kinds() {
        let event = json!({
            "type": "assistant",
            "message": {
                "content": [
                    {"type": "text", "text": "a"},
                    {"type": "tool_use", "id": "c1", "name": "t", "input": {}},
                    {"type": "text", "text": "b"}
                ]
            }
        });
        let MapperOutput::Turns(turns) = map_event(&event) else {
            panic!("expected Turns");
        };
        assert_eq!(turns.len(), 3, "expected three turns, got {turns:?}");

        match &turns[0] {
            Turn::Message { role, text } => {
                assert_eq!(*role, MessageRole::Assistant);
                assert_eq!(text, "a");
            }
            other => panic!("turn 0 expected Message, got {other:?}"),
        }
        match &turns[1] {
            Turn::ToolCall { id, name, .. } => {
                assert_eq!(id, "c1");
                assert_eq!(name, "t");
            }
            other => panic!("turn 1 expected ToolCall, got {other:?}"),
        }
        match &turns[2] {
            Turn::Message { text, .. } => assert_eq!(text, "b"),
            other => panic!("turn 2 expected Message, got {other:?}"),
        }
    }

    // 2. Empty text blocks are dropped.
    #[test]
    fn empty_text_blocks_are_dropped() {
        let event = json!({
            "type": "assistant",
            "message": {
                "content": [
                    {"type": "text", "text": "first"},
                    {"type": "text", "text": ""},
                    {"type": "text", "text": "second"}
                ]
            }
        });
        let MapperOutput::Turns(turns) = map_event(&event) else {
            panic!("expected Turns");
        };
        assert_eq!(turns.len(), 2);
    }

    // 3. tool_result is_error: true propagates.
    #[test]
    fn tool_result_is_error_true_propagates() {
        let event = json!({
            "type": "user",
            "message": {
                "content": [
                    {"type": "tool_result", "tool_use_id": "c1", "content": "oops", "is_error": true}
                ]
            }
        });
        let MapperOutput::Turns(turns) = map_event(&event) else {
            panic!("expected Turns");
        };
        assert_eq!(turns.len(), 1);
        match &turns[0] {
            Turn::ToolResult {
                call_id,
                is_error,
                result,
            } => {
                assert_eq!(call_id, "c1");
                assert!(*is_error);
                assert_eq!(result.as_str().unwrap(), "oops");
            }
            other => panic!("expected ToolResult turn, got {other:?}"),
        }
    }

    // 3b. is_error absent defaults to false.
    #[test]
    fn tool_result_is_error_absent_defaults_to_false() {
        let event = json!({
            "type": "user",
            "message": {
                "content": [
                    {"type": "tool_result", "tool_use_id": "c2", "content": null}
                ]
            }
        });
        let MapperOutput::Turns(turns) = map_event(&event) else {
            panic!("expected Turns");
        };
        assert_eq!(turns.len(), 1);
        match &turns[0] {
            Turn::ToolResult { is_error, .. } => assert!(!*is_error),
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    // 4. system event → Ignored.
    #[test]
    fn system_event_is_ignored() {
        let event = json!({"type": "system", "session_id": "s"});
        assert!(matches!(map_event(&event), MapperOutput::Ignored));
    }

    // 5. rate_limit_event → Ignored.
    #[test]
    fn rate_limit_event_is_ignored() {
        let event = json!({"type": "rate_limit_event"});
        assert!(matches!(map_event(&event), MapperOutput::Ignored));
    }

    // 6. result event with is_error: false → ResultEnd with token counts.
    #[test]
    fn result_event_success_extracts_token_usage() {
        let event = json!({
            "type": "result",
            "is_error": false,
            "usage": {"input_tokens": 4, "output_tokens": 6}
        });
        let MapperOutput::ResultEnd {
            input_tokens,
            output_tokens,
        } = map_event(&event)
        else {
            panic!("expected ResultEnd");
        };
        assert_eq!(input_tokens, Some(4));
        assert_eq!(output_tokens, Some(6));
    }

    // 7. result event with is_error: true → ResultError with message.
    #[test]
    fn result_event_error_extracts_message() {
        let event = json!({
            "type": "result",
            "is_error": true,
            "result": "rate limit exceeded"
        });
        let MapperOutput::ResultError { message } = map_event(&event) else {
            panic!("expected ResultError");
        };
        assert_eq!(message, "rate limit exceeded");
    }

    // 7b. result event error with missing result field uses fallback.
    #[test]
    fn result_event_error_missing_result_field_uses_fallback() {
        let event = json!({"type": "result", "is_error": true});
        let MapperOutput::ResultError { message } = map_event(&event) else {
            panic!("expected ResultError");
        };
        assert_eq!(message, "unknown error");
    }

    // 8. Unknown type → Ignored (and emits a warn).
    #[test]
    fn unknown_event_type_is_ignored() {
        let event = json!({"type": "future_event_type"});
        assert!(matches!(map_event(&event), MapperOutput::Ignored));
    }

    // 9. ToolCall arguments preserved verbatim (REQ-CLAUDE-12 round-trip).
    #[test]
    fn tool_call_arguments_round_trip() {
        let args = json!({"path": "/tmp", "n": 3});
        let event = json!({
            "type": "assistant",
            "message": {
                "content": [
                    {"type": "tool_use", "id": "c1", "name": "fs.read", "input": args}
                ]
            }
        });
        let MapperOutput::Turns(turns) = map_event(&event) else {
            panic!("expected Turns");
        };
        match turns.into_iter().next().expect("one turn") {
            Turn::ToolCall { arguments, .. } => assert_eq!(arguments, args),
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    // 10. result with no usage fields → ResultEnd with None for both counts.
    #[test]
    fn result_event_missing_usage_is_none() {
        let event = json!({"type": "result", "is_error": false});
        let MapperOutput::ResultEnd {
            input_tokens,
            output_tokens,
        } = map_event(&event)
        else {
            panic!("expected ResultEnd");
        };
        assert!(input_tokens.is_none());
        assert!(output_tokens.is_none());
    }
}
