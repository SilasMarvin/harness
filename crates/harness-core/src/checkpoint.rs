use std::collections::HashSet;
use std::sync::Arc;

use crate::Error;
use crate::Message;
use crate::Result;
use crate::Role;
use crate::StopReason;
use crate::ToolResult;

fn invalid(message: &str) -> Error {
    Error::Policy(format!("invalid context checkpoint: {message}"))
}

/// Validate a closed sequence of tool calls and results, including their roles.
fn closed_tools(messages: &[Arc<Message>]) -> Result<()> {
    let mut pending = HashSet::new();
    for message in messages {
        if !pending.is_empty() && message.role != Role::Tool {
            return Err(invalid("unanswered tool calls before a non-tool message"));
        }
        let mut results = 0;
        for block in &message.content {
            if let Some(call) = block.as_any().downcast_ref::<crate::ToolUse>()
                && (message.role != Role::Assistant || !pending.insert(call.id.clone()))
            {
                return Err(invalid("misplaced or duplicate tool call"));
            }
            if let Some(result) = block.as_any().downcast_ref::<ToolResult>() {
                if message.role != Role::Tool || !pending.remove(&result.id) {
                    return Err(invalid("orphaned, duplicate, or misplaced tool result"));
                }
                results += 1;
            }
        }
        if message.role == Role::Tool && results == 0 {
            return Err(invalid("tool message has no tool results"));
        }
    }
    if !pending.is_empty() {
        let mut pending: Vec<_> = pending.into_iter().collect();
        pending.sort();
        return Err(invalid(&format!("it ends with tool calls {pending:?} that have no results")));
    }
    Ok(())
}

/// The structural checks core applies to a replacement context: tool calls and results stay
/// paired, a non-empty context is not emptied, and a recorded stop reason still describes an
/// assistant reply at the end. What a replacement keeps is up to the middleware that builds it.
pub(crate) fn validate(
    current: &[Arc<Message>],
    replacement: &[Arc<Message>],
    last_stop: Option<&StopReason>,
) -> Result<()> {
    closed_tools(replacement)?;
    if replacement.is_empty() && !current.is_empty() {
        return Err(invalid("the replacement is empty"));
    }
    if last_stop.is_some() && replacement.last().is_none_or(|m| m.role != Role::Assistant) {
        return Err(invalid("the last message has a stop reason but is not an assistant reply"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str) -> Arc<Message> {
        Arc::new(Message::new(
            Role::Assistant,
            vec![Box::new(crate::ToolUse {
                id: id.into(),
                name: "tool".into(),
                input: serde_json::json!({}),
            })],
        ))
    }

    fn result(id: &str) -> Arc<Message> {
        Arc::new(Message::tool_results(vec![Box::new(ToolResult {
            id: id.into(),
            content: crate::text_content("result"),
            is_error: false,
        })]))
    }

    #[test]
    fn replacements_must_keep_tool_pairs_and_stop_state() {
        let current = vec![Arc::new(Message::user("task")), call("a"), result("a")];
        validate(&current, &[Arc::new(Message::user("rewritten"))], None).unwrap();
        assert!(validate(&current, &[], None).is_err(), "emptied");
        let unanswered = validate(&current, &[call("a")], None).unwrap_err();
        assert!(
            matches!(&unanswered, Error::Policy(m) if m.starts_with("invalid context checkpoint")),
            "an unanswered call is the replacement's fault: {unanswered:?}"
        );
        assert!(validate(&current, &[result("a")], None).is_err(), "orphaned result");
        let stop = StopReason::EndTurn;
        assert!(validate(&current, &[Arc::new(Message::user("q"))], Some(&stop)).is_err());
        validate(&current, &[Arc::new(Message::assistant("a"))], Some(&stop)).unwrap();
    }
}
