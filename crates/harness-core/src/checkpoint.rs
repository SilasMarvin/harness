use std::collections::HashSet;
use std::sync::Arc;

use crate::Error;
use crate::Message;
use crate::Result;
use crate::Role;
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
        return Err(Error::UnansweredToolUses(pending.into_iter().collect()));
    }
    Ok(())
}

pub(crate) fn validate(current: &[Arc<Message>], replacement: &[Arc<Message>]) -> Result<()> {
    closed_tools(current)?;
    closed_tools(replacement)?;
    let old = serde_json::to_value(current).map_err(|e| invalid(&e.to_string()))?;
    let new = serde_json::to_value(replacement).map_err(|e| invalid(&e.to_string()))?;
    let (old, new) =
        (old.as_array().expect("message array"), new.as_array().expect("message array"));
    let old_system: Vec<_> =
        current.iter().zip(old).filter(|(m, _)| m.role == Role::System).map(|(_, v)| v).collect();
    let new_system: Vec<_> = replacement
        .iter()
        .zip(new)
        .filter(|(m, _)| m.role == Role::System)
        .map(|(_, v)| v)
        .collect();
    if old_system != new_system {
        return Err(invalid("system instructions must remain unchanged and in order"));
    }
    let prefix = current.iter().take_while(|m| m.role == Role::System).count();
    if new.get(..prefix) != Some(&old[..prefix]) {
        return Err(invalid("leading system instructions must remain at the front"));
    }
    if !current.is_empty() {
        let mut start =
            current.iter().rposition(|m| m.role == Role::User).unwrap_or(current.len() - 1);
        if current[start].role == Role::Tool {
            while start > 0 && current[start].role == Role::Tool {
                start -= 1;
            }
        }
        let final_unit = &old[start..];
        if new.len() < final_unit.len() || &new[new.len() - final_unit.len()..] != final_unit {
            return Err(invalid("final conversation unit must remain unchanged"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn newest_user_and_complete_multi_tool_group_are_preserved() {
        let messages = vec![
            Arc::new(Message::system("trusted")),
            Arc::new(Message::user("old")),
            Arc::new(Message::assistant("old answer")),
            Arc::new(Message::user("current question")),
            Arc::new(Message::new(
                Role::Assistant,
                vec![
                    Box::new(crate::ToolUse {
                        id: "a".into(),
                        name: "one".into(),
                        input: serde_json::json!({}),
                    }),
                    Box::new(crate::ToolUse {
                        id: "b".into(),
                        name: "two".into(),
                        input: serde_json::json!({}),
                    }),
                ],
            )),
            Arc::new(Message::tool_results(vec![Box::new(ToolResult {
                id: "a".into(),
                content: crate::text_content("a result"),
                is_error: false,
            })])),
            Arc::new(Message::tool_results(vec![Box::new(ToolResult {
                id: "b".into(),
                content: crate::text_content("b result"),
                is_error: false,
            })])),
        ];
        let mut replacement = vec![messages[0].clone(), Arc::new(Message::user("summary"))];
        replacement.extend_from_slice(&messages[3..]);
        validate(&messages, &replacement).unwrap();
        let mut bad = replacement.clone();
        bad.remove(2);
        assert!(validate(&messages, &bad).is_err(), "current user must survive");
        let mut bad = replacement.clone();
        bad.pop();
        assert!(validate(&messages, &bad).is_err(), "all parallel results must survive");
        let mut bad = replacement;
        bad[3] = Arc::new(Message::assistant("tool calls omitted"));
        assert!(validate(&messages, &bad).is_err());
    }
}
