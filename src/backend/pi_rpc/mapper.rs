//! Pi RPC event-to-turn translation (Phase 3).
//!
//! Unlike the `claude-sdk` mapper, this mapper is STATEFUL: it accumulates
//! streaming text deltas per `contentIndex` before emitting a [`Turn`] when the
//! block ends. Every other event type either produces turns directly or is
//! intentionally ignored.

use std::collections::HashMap;

use serde_json::Value;

use crate::backend::{MessageRole, TokenUsage, Turn};

// ---------- Output type -------------------------------------------------

/// The set of outcomes [`EventMapper::process_event`] can produce.
#[derive(Debug)]
pub enum MapperOutput {
    /// Zero or more turns produced by this event. May be empty for events that
    /// update internal state (e.g. `text_delta`) without closing a block.
    Turns(Vec<Turn>),
    /// The agent run finished successfully.
    AgentEnd {
        /// Full conversation message array from the `agent_end` event.
        /// Callers extract token usage from this via [`extract_token_usage`].
        messages: Value,
    },
    /// The agent reported an unrecoverable error.
    AgentError {
        /// Human-readable error message from the agent.
        message: String,
    },
    /// All automatic retry attempts were exhausted and the run failed.
    RetryFailed {
        /// Error message from the final retry attempt.
        final_error: String,
    },
    /// The event carries no information that the runner needs to act on.
    Ignored,
}

// ---------- Mapper -------------------------------------------------------

/// Stateful translator from raw pi-rpc JSON events to [`Turn`]s.
///
/// Maintains one text buffer per `contentIndex` so that streaming `text_delta`
/// events are accumulated before a `text_end` flushes them into a turn.
pub struct EventMapper {
    text_buffers: HashMap<u64, String>,
}

impl Default for EventMapper {
    fn default() -> Self {
        Self::new()
    }
}

impl EventMapper {
    /// Create a new, empty mapper.
    #[must_use]
    pub fn new() -> Self {
        Self {
            text_buffers: HashMap::new(),
        }
    }

    /// Translate one raw JSON event into a [`MapperOutput`].
    ///
    /// The mapper mutates its internal state for streaming events. Callers
    /// should process events in the order they arrive from the pi process.
    #[must_use]
    pub fn process_event(&mut self, event: &Value) -> MapperOutput {
        match event["type"].as_str() {
            Some("message_update") => self.handle_message_update(event),
            Some("tool_execution_end") => handle_tool_execution_end(event),
            Some("agent_end") => MapperOutput::AgentEnd {
                messages: event["messages"].clone(),
            },
            Some("auto_retry_end") => {
                if event["success"].as_bool() == Some(false) {
                    MapperOutput::RetryFailed {
                        final_error: event["finalError"]
                            .as_str()
                            .unwrap_or("retry exhausted")
                            .to_string(),
                    }
                } else {
                    tracing::debug!(
                        event_type = "auto_retry_end",
                        success = true,
                        "pi auto-retry succeeded"
                    );
                    MapperOutput::Ignored
                }
            }
            Some("auto_retry_start") => {
                tracing::debug!(event_type = "auto_retry_start", "pi auto-retry started");
                MapperOutput::Ignored
            }
            Some("compaction_start") => {
                tracing::debug!(event_type = "compaction_start", "pi compaction started");
                MapperOutput::Ignored
            }
            Some("compaction_end") => {
                tracing::debug!(event_type = "compaction_end", "pi compaction ended");
                MapperOutput::Ignored
            }
            // Known intentional no-ops at the outer level.
            Some(
                "agent_start"
                | "turn_start"
                | "turn_end"
                | "message_start"
                | "message_end"
                | "tool_execution_start"
                | "tool_execution_update"
                | "queue_update"
                | "extension_error",
            ) => MapperOutput::Ignored,
            Some(other) => {
                warn_unmapped("outer", other);
                MapperOutput::Ignored
            }
            None => {
                warn_unmapped("outer", "<missing type>");
                MapperOutput::Ignored
            }
        }
    }

    fn handle_message_update(&mut self, event: &Value) -> MapperOutput {
        let inner = &event["assistantMessageEvent"];
        match inner["type"].as_str() {
            Some("text_delta") => {
                let content_index = inner["contentIndex"].as_u64().unwrap_or(0);
                let delta = inner["delta"].as_str().unwrap_or("");
                self.text_buffers
                    .entry(content_index)
                    .or_default()
                    .push_str(delta);
                MapperOutput::Turns(vec![])
            }
            Some("text_end") => {
                let content_index = inner["contentIndex"].as_u64().unwrap_or(0);
                let text = self.text_buffers.remove(&content_index).unwrap_or_default();
                if text.is_empty() {
                    MapperOutput::Turns(vec![])
                } else {
                    MapperOutput::Turns(vec![Turn::Message {
                        role: MessageRole::Assistant,
                        text,
                    }])
                }
            }
            Some("toolcall_end") => {
                let tool_call = &inner["toolCall"];
                let id = tool_call["id"].as_str().unwrap_or("").to_string();
                let name = tool_call["name"].as_str().unwrap_or("").to_string();
                let arguments = tool_call["arguments"].clone();
                MapperOutput::Turns(vec![Turn::ToolCall {
                    id,
                    name,
                    arguments,
                }])
            }
            Some("error") => match inner["reason"].as_str() {
                Some("error") => MapperOutput::AgentError {
                    message: inner["message"]
                        .as_str()
                        .unwrap_or("unknown agent error")
                        .to_string(),
                },
                Some("aborted") => MapperOutput::Ignored,
                Some(other) => {
                    warn_unmapped("message_update error reason", other);
                    MapperOutput::Ignored
                }
                None => {
                    warn_unmapped("message_update error reason", "<missing reason>");
                    MapperOutput::Ignored
                }
            },
            // Known intentional no-ops inside assistantMessageEvent.
            Some(
                "text_start" | "thinking_start" | "thinking_delta" | "thinking_end"
                | "toolcall_delta" | "start" | "done",
            ) => MapperOutput::Ignored,
            Some(other) => {
                warn_unmapped("assistantMessageEvent", other);
                MapperOutput::Ignored
            }
            None => {
                warn_unmapped("assistantMessageEvent", "<missing type>");
                MapperOutput::Ignored
            }
        }
    }
}

fn handle_tool_execution_end(event: &Value) -> MapperOutput {
    let tool_call_id = event["toolCallId"].as_str().unwrap_or("").to_string();
    let result = event["result"].clone();
    let is_error = event["isError"].as_bool().unwrap_or(false);
    MapperOutput::Turns(vec![Turn::ToolResult {
        call_id: tool_call_id,
        result,
        is_error,
    }])
}

/// Extract summed token usage from the `messages` array of an `agent_end` event.
///
/// Sums `usage.input` and `usage.output` across all assistant messages that
/// have both fields present as integers. Returns `None` when no messages
/// contribute usage data.
#[must_use]
pub fn extract_token_usage(messages: &Value) -> Option<TokenUsage> {
    let arr = messages.as_array()?;
    let mut total_input: u64 = 0;
    let mut total_output: u64 = 0;
    let mut any = false;

    for msg in arr {
        if msg["role"].as_str() != Some("assistant") {
            continue;
        }
        let usage = &msg["usage"];
        let Some(input) = usage["input"].as_u64() else {
            continue;
        };
        let Some(output) = usage["output"].as_u64() else {
            continue;
        };
        total_input = total_input.saturating_add(input);
        total_output = total_output.saturating_add(output);
        any = true;
    }

    if any {
        Some(TokenUsage {
            input: total_input,
            output: total_output,
            total: total_input.saturating_add(total_output),
        })
    } else {
        None
    }
}

/// Log a warn for an unrecognized event or inner variant.
///
/// All warn!() call sites converge here so log-scrapers see a consistent shape.
fn warn_unmapped(context: &str, variant: &str) {
    tracing::warn!(context, variant, "unmapped pi-rpc event variant");
}

// ---------- Tests --------------------------------------------------------

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    // 1. Two text_delta events on contentIndex 0, then text_end emits one Turn::Message.
    #[test]
    fn text_delta_accumulation() {
        let mut m = EventMapper::new();

        let out = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "hello " }
        }));
        assert!(matches!(out, MapperOutput::Turns(ref v) if v.is_empty()));

        let out = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "world" }
        }));
        assert!(matches!(out, MapperOutput::Turns(ref v) if v.is_empty()));

        let out = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "text_end", "contentIndex": 0 }
        }));
        match out {
            MapperOutput::Turns(turns) => {
                assert_eq!(turns.len(), 1);
                match &turns[0] {
                    Turn::Message { role, text } => {
                        assert_eq!(*role, MessageRole::Assistant);
                        assert_eq!(text, "hello world");
                    }
                    other => panic!("expected Turn::Message, got {other:?}"),
                }
            }
            other => panic!("expected Turns, got {other:?}"),
        }
    }

    // 2. Two content blocks interleaved with a tool call emits 3 turns in order.
    #[test]
    fn two_content_blocks_interleaved_with_tool_call() {
        let mut m = EventMapper::new();

        // Block 0 starts accumulating
        let _ = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "before" }
        }));

        // Tool call arrives
        let tool_out = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "toolcall_end",
                "toolCall": { "id": "tc1", "name": "search", "arguments": { "q": "rust" } }
            }
        }));

        // Block 1 starts accumulating
        let _ = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "text_delta", "contentIndex": 1, "delta": "after" }
        }));

        // Block 0 ends
        let end0 = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "text_end", "contentIndex": 0 }
        }));

        // Block 1 ends
        let end1 = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "text_end", "contentIndex": 1 }
        }));

        // Tool call: 1 turn
        let MapperOutput::Turns(tool_turns) = tool_out else {
            panic!("expected Turns for toolcall_end");
        };
        assert_eq!(tool_turns.len(), 1);
        assert!(matches!(&tool_turns[0], Turn::ToolCall { id, .. } if id == "tc1"));

        // Block 0: 1 message turn
        let MapperOutput::Turns(turns0) = end0 else {
            panic!("expected Turns for text_end block 0");
        };
        assert_eq!(turns0.len(), 1);
        assert!(matches!(&turns0[0], Turn::Message { text, .. } if text == "before"));

        // Block 1: 1 message turn
        let MapperOutput::Turns(turns1) = end1 else {
            panic!("expected Turns for text_end block 1");
        };
        assert_eq!(turns1.len(), 1);
        assert!(matches!(&turns1[0], Turn::Message { text, .. } if text == "after"));
    }

    // 3. A text block with an empty delta followed by text_end emits no turn.
    #[test]
    fn empty_text_block_dropped() {
        let mut m = EventMapper::new();

        let _ = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "" }
        }));

        let out = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "text_end", "contentIndex": 0 }
        }));

        match out {
            MapperOutput::Turns(turns) => assert!(turns.is_empty()),
            other => panic!("expected empty Turns, got {other:?}"),
        }
    }

    // 4. toolcall_end arguments are preserved verbatim.
    #[test]
    fn toolcall_arguments_preserved() {
        let mut m = EventMapper::new();
        let args = json!({"key": "value"});
        let out = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "toolcall_end",
                "toolCall": { "id": "tc2", "name": "fn", "arguments": args }
            }
        }));

        match out {
            MapperOutput::Turns(turns) => match &turns[0] {
                Turn::ToolCall { arguments, .. } => assert_eq!(*arguments, json!({"key": "value"})),
                other => panic!("expected ToolCall, got {other:?}"),
            },
            other => panic!("expected Turns, got {other:?}"),
        }
    }

    // 5. tool_execution_end result is the full object, not just .content.
    #[test]
    fn tool_execution_result_full_object() {
        let mut m = EventMapper::new();
        let result_obj = json!({"content": "text", "metadata": {"size": 10}});
        let out = m.process_event(&json!({
            "type": "tool_execution_end",
            "toolCallId": "tc3",
            "result": result_obj,
            "isError": false
        }));

        match out {
            MapperOutput::Turns(turns) => match &turns[0] {
                Turn::ToolResult {
                    call_id,
                    result,
                    is_error,
                } => {
                    assert_eq!(call_id, "tc3");
                    assert_eq!(
                        *result,
                        json!({"content": "text", "metadata": {"size": 10}})
                    );
                    assert!(!is_error);
                }
                other => panic!("expected ToolResult, got {other:?}"),
            },
            other => panic!("expected Turns, got {other:?}"),
        }
    }

    // 6. Known silent assistantMessageEvent types produce Ignored without panicking.
    #[test]
    fn known_silent_types_no_warn() {
        let mut m = EventMapper::new();
        let out = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "thinking_start" }
        }));
        assert!(matches!(out, MapperOutput::Ignored));
    }

    // 7. Unknown inner type produces Ignored (warn fires but we only check output).
    #[test]
    fn unknown_inner_type_ignored_with_warn() {
        let mut m = EventMapper::new();
        let out = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "future_type" }
        }));
        assert!(matches!(out, MapperOutput::Ignored));
    }

    // 8. Unknown outer type produces Ignored.
    #[test]
    fn unknown_outer_type_ignored_with_warn() {
        let mut m = EventMapper::new();
        let out = m.process_event(&json!({"type": "totally_unknown"}));
        assert!(matches!(out, MapperOutput::Ignored));
    }

    // 9. agent_end with two assistant messages sums usage correctly.
    #[test]
    fn token_usage_sum() {
        let messages = json!([
            { "role": "user", "content": "hi", "usage": { "input": 5, "output": 0 } },
            { "role": "assistant", "content": "hello", "usage": { "input": 10, "output": 20 } },
            { "role": "assistant", "content": "done", "usage": { "input": 5, "output": 15 } }
        ]);
        let usage = extract_token_usage(&messages).expect("usage expected");
        assert_eq!(usage.input, 15);
        assert_eq!(usage.output, 35);
        assert_eq!(usage.total, 50);
    }

    // 10. One message has usage, one doesn't; only the valid one contributes.
    #[test]
    fn token_usage_partial_skip() {
        let messages = json!([
            { "role": "assistant", "content": "a", "usage": { "input": 8, "output": 12 } },
            { "role": "assistant", "content": "b" }
        ]);
        let usage = extract_token_usage(&messages).expect("partial usage expected");
        assert_eq!(usage.input, 8);
        assert_eq!(usage.output, 12);
        assert_eq!(usage.total, 20);
    }

    // 11. No assistant messages with usage returns None.
    #[test]
    fn token_usage_all_none() {
        let messages = json!([
            { "role": "user", "content": "hi" },
            { "role": "assistant", "content": "hello" }
        ]);
        assert!(extract_token_usage(&messages).is_none());
    }

    // 12. auto_retry_end with success=true produces Ignored.
    #[test]
    fn auto_retry_end_success_true() {
        let mut m = EventMapper::new();
        let out = m.process_event(&json!({"type": "auto_retry_end", "success": true}));
        assert!(matches!(out, MapperOutput::Ignored));
    }

    // 13. auto_retry_end with success=false produces RetryFailed.
    #[test]
    fn auto_retry_end_success_false() {
        let mut m = EventMapper::new();
        let out = m.process_event(&json!({
            "type": "auto_retry_end",
            "success": false,
            "finalError": "rate limit exceeded"
        }));
        match out {
            MapperOutput::RetryFailed { final_error } => {
                assert_eq!(final_error, "rate limit exceeded");
            }
            other => panic!("expected RetryFailed, got {other:?}"),
        }
    }

    // 14. message_update error with reason="error" produces AgentError.
    #[test]
    fn agent_error_reason_error() {
        let mut m = EventMapper::new();
        let out = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "error",
                "reason": "error",
                "message": "tool call failed"
            }
        }));
        match out {
            MapperOutput::AgentError { message } => assert_eq!(message, "tool call failed"),
            other => panic!("expected AgentError, got {other:?}"),
        }
    }

    // 15. message_update error with reason="aborted" produces Ignored.
    #[test]
    fn agent_error_reason_aborted() {
        let mut m = EventMapper::new();
        let out = m.process_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "error",
                "reason": "aborted"
            }
        }));
        assert!(matches!(out, MapperOutput::Ignored));
    }
}
