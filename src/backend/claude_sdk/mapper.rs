//! SDK message-to-turn translation for the `claude-sdk` backend.
//!
//! Every SDK [`Message`] becomes zero or more [`Turn`]s emitted in the same
//! relative order as the SDK's content blocks (REQ-CLAUDE-12 cardinal rule).
//! The mapper does NOT group blocks by kind, does NOT concatenate adjacent text
//! blocks, and does NOT reorder. A `Result` message is consumed by the run
//! lifecycle (it carries token usage), not the mapper; this function returns an
//! empty `Vec` for it.

use claude_agent_sdk_rs::{ContentBlock, Message};
use serde_json::Value;
use tracing::warn;

use crate::backend::{MessageRole, Turn};

/// Translate one SDK [`Message`] into the ordered turns it produces.
///
/// The cardinal rule (REQ-CLAUDE-12): within an assistant message, blocks are
/// emitted as turns in their original order regardless of kind. Text and
/// tool-use blocks interleave as the SDK delivered them.
///
/// Variants the spec ignores at the turn level (`System`, `Result`, `User`
/// without tool-result content, plus SDK-only `StreamEvent` and
/// `ControlCancelRequest`) return an empty vector. Unmapped block variants
/// inside an assistant or user message log a `warn` and emit no turn so that
/// future SDK additions surface during development.
#[must_use]
pub fn map_message(msg: &Message) -> Vec<Turn> {
    match msg {
        Message::Assistant(assistant) => map_assistant_blocks(&assistant.message.content),
        Message::User(user) => user
            .content
            .as_deref()
            .map_or_else(Vec::new, map_user_blocks),
        Message::System(_) | Message::Result(_) => Vec::new(),
        Message::StreamEvent(_) => {
            warn_unmapped("message", "stream_event");
            Vec::new()
        }
        Message::ControlCancelRequest(_) => {
            warn_unmapped("message", "control_cancel_request");
            Vec::new()
        }
    }
}

/// Log an `unmapped sdk <kind> variant` warning. `kind` is `"message"` or
/// `"block"`; `variant` is the wire-stable name. Centralized so the four call
/// sites share an identical log shape for scrapers.
fn warn_unmapped(kind: &'static str, variant: &'static str) {
    warn!(
        target: "backend.claude_sdk",
        kind,
        variant,
        "unmapped sdk variant"
    );
}

fn map_assistant_blocks(blocks: &[ContentBlock]) -> Vec<Turn> {
    let mut turns = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            ContentBlock::Text(t) => {
                if !t.text.is_empty() {
                    turns.push(Turn::Message {
                        role: MessageRole::Assistant,
                        text: t.text.clone(),
                    });
                }
            }
            ContentBlock::ToolUse(u) => {
                turns.push(Turn::ToolCall {
                    id: u.id.clone(),
                    name: u.name.clone(),
                    arguments: u.input.clone(),
                });
            }
            ContentBlock::Thinking(_) => warn_unmapped("block", "thinking"),
            ContentBlock::Image(_) => warn_unmapped("block", "image"),
            ContentBlock::ToolResult(_) => {
                // Tool results normally arrive in user messages; ignoring on
                // the assistant side avoids pretending an out-of-band frame is
                // a real turn.
                warn_unmapped("block", "tool_result_on_assistant");
            }
        }
    }
    turns
}

fn map_user_blocks(blocks: &[ContentBlock]) -> Vec<Turn> {
    let mut turns = Vec::with_capacity(blocks.len());
    for block in blocks {
        if let ContentBlock::ToolResult(r) = block {
            let result = r.content.as_ref().map_or(Value::Null, |content| {
                serde_json::to_value(content).unwrap_or(Value::Null)
            });
            turns.push(Turn::ToolResult {
                call_id: r.tool_use_id.clone(),
                result,
                is_error: r.is_error.unwrap_or(false),
            });
        }
        // Text/Image/ToolUse/Thinking on the user side are ignored:
        // REQ-CLAUDE-12 says the user prompt is already known to the runner.
    }
    turns
}

#[cfg(test)]
mod tests {
    use super::*;

    use claude_agent_sdk_rs::types::messages::{
        AssistantMessage, AssistantMessageInner, ResultMessage, StreamEvent, SystemMessage,
        TextBlock, ThinkingBlock, ToolResultBlock, ToolResultContent, ToolUseBlock, UserMessage,
    };
    use serde_json::json;

    fn assistant(blocks: Vec<ContentBlock>) -> Message {
        Message::Assistant(AssistantMessage {
            message: AssistantMessageInner {
                content: blocks,
                model: None,
                id: None,
                stop_reason: None,
                usage: None,
                error: None,
            },
            parent_tool_use_id: None,
            session_id: None,
            uuid: None,
        })
    }

    fn user_with_blocks(blocks: Vec<ContentBlock>) -> Message {
        Message::User(UserMessage {
            text: None,
            content: Some(blocks),
            uuid: None,
            parent_tool_use_id: None,
            extra: Value::Null,
        })
    }

    fn user_text_only() -> Message {
        Message::User(UserMessage {
            text: Some("ignored".into()),
            content: None,
            uuid: None,
            parent_tool_use_id: None,
            extra: Value::Null,
        })
    }

    // 1. Cardinal rule: text/tool/text emits three turns in that order.
    #[test]
    fn assistant_blocks_preserve_order_across_kinds() {
        let msg = assistant(vec![
            ContentBlock::Text(TextBlock { text: "a".into() }),
            ContentBlock::ToolUse(ToolUseBlock {
                id: "c1".into(),
                name: "t".into(),
                input: json!({}),
            }),
            ContentBlock::Text(TextBlock { text: "b".into() }),
        ]);

        let turns = map_message(&msg);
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

    // 2. All-text message: one turn per non-empty block; empties dropped.
    #[test]
    fn empty_text_blocks_are_dropped() {
        let msg = assistant(vec![
            ContentBlock::Text(TextBlock {
                text: "first".into(),
            }),
            ContentBlock::Text(TextBlock {
                text: String::new(),
            }),
            ContentBlock::Text(TextBlock {
                text: "second".into(),
            }),
        ]);
        let turns = map_message(&msg);
        assert_eq!(turns.len(), 2);
    }

    // 3. ToolResult propagates is_error: Some(true) -> true.
    #[test]
    fn tool_result_is_error_true_propagates() {
        let msg = user_with_blocks(vec![ContentBlock::ToolResult(ToolResultBlock {
            tool_use_id: "c1".into(),
            content: Some(ToolResultContent::Text("oops".into())),
            is_error: Some(true),
        })]);
        let turns = map_message(&msg);
        assert_eq!(turns.len(), 1);
        match &turns[0] {
            Turn::ToolResult {
                call_id,
                is_error,
                result,
            } => {
                assert_eq!(call_id, "c1");
                assert!(*is_error);
                assert_eq!(result, &Value::String("oops".into()));
            }
            other => panic!("expected ToolResult turn, got {other:?}"),
        }
    }

    // 3b. is_error: None defaults to false.
    #[test]
    fn tool_result_is_error_none_defaults_to_false() {
        let msg = user_with_blocks(vec![ContentBlock::ToolResult(ToolResultBlock {
            tool_use_id: "c2".into(),
            content: None,
            is_error: None,
        })]);
        let turns = map_message(&msg);
        assert_eq!(turns.len(), 1);
        match &turns[0] {
            Turn::ToolResult {
                is_error, result, ..
            } => {
                assert!(!*is_error);
                assert_eq!(result, &Value::Null);
            }
            other => panic!("expected ToolResult turn, got {other:?}"),
        }
    }

    // 4. User message with text only emits no turns (REQ-CLAUDE-12).
    #[test]
    fn user_text_only_emits_no_turn() {
        let turns = map_message(&user_text_only());
        assert!(turns.is_empty());
    }

    #[test]
    fn user_text_block_inside_content_emits_no_turn() {
        let msg = user_with_blocks(vec![ContentBlock::Text(TextBlock {
            text: "user echo".into(),
        })]);
        assert!(map_message(&msg).is_empty());
    }

    // 5. System message yields no turn.
    #[test]
    fn system_message_emits_no_turn() {
        let msg = Message::System(SystemMessage {
            subtype: "session_start".into(),
            cwd: None,
            session_id: None,
            tools: None,
            mcp_servers: None,
            model: None,
            permission_mode: None,
            uuid: None,
            data: Value::Null,
        });
        assert!(map_message(&msg).is_empty());
    }

    // 6. Result message: mapper returns empty (lifecycle handles usage extraction).
    #[test]
    fn result_message_returns_empty() {
        let msg = Message::Result(ResultMessage {
            subtype: "complete".into(),
            duration_ms: 0,
            duration_api_ms: 0,
            is_error: false,
            num_turns: 1,
            session_id: "s".into(),
            total_cost_usd: None,
            usage: None,
            result: None,
            structured_output: None,
        });
        assert!(map_message(&msg).is_empty());
    }

    // 7. Thinking block in assistant: warn-logged, no turn.
    #[test]
    fn assistant_thinking_block_emits_no_turn() {
        let msg = assistant(vec![ContentBlock::Thinking(ThinkingBlock {
            thinking: "internal".into(),
            signature: "sig".into(),
        })]);
        assert!(map_message(&msg).is_empty());
    }

    // 8. StreamEvent and ControlCancelRequest variants: no turn.
    #[test]
    fn stream_event_emits_no_turn() {
        let msg = Message::StreamEvent(StreamEvent {
            uuid: "u".into(),
            session_id: "s".into(),
            event: Value::Null,
            parent_tool_use_id: None,
        });
        assert!(map_message(&msg).is_empty());
    }

    #[test]
    fn control_cancel_request_emits_no_turn() {
        let msg = Message::ControlCancelRequest(Value::Null);
        assert!(map_message(&msg).is_empty());
    }

    // 9. ToolCall arguments preserved verbatim (REQ-CLAUDE-12 round-trip).
    #[test]
    fn tool_call_arguments_round_trip() {
        let args = json!({"path": "/tmp", "n": 3});
        let msg = assistant(vec![ContentBlock::ToolUse(ToolUseBlock {
            id: "c1".into(),
            name: "fs.read".into(),
            input: args.clone(),
        })]);
        match map_message(&msg).into_iter().next().expect("one turn") {
            Turn::ToolCall { arguments, .. } => assert_eq!(arguments, args),
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }
}
