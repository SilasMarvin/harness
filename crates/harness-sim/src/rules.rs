//! What a history may hold, as [`check_tool_pairing`] says.

use std::sync::Arc;

use harness_core::Block;
use harness_core::Message;
use harness_core::Role;
use harness_core::ToolResult;
use harness_core::depth::MAX_DEPTH;
use harness_core::depth::fits;
use harness_core::without_bound_thinking;
use harness_testing::check_tool_pairing;
use serde_json::Value;

/// How a message breaks a rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Breach {
    /// Anything but a tool message while calls are open.
    BeforeResults,
    /// A tool use outside an assistant message.
    CallElsewhere,
    /// Two tool uses of one message share an id.
    SameId,
    /// A result outside a tool message.
    ResultElsewhere,
    /// A result that answers no open call.
    Orphan,
    /// A tool message with no result.
    NoResults,
}

impl Breach {
    pub fn name(self) -> &'static str {
        match self {
            Breach::BeforeResults => "message-before-results",
            Breach::CallElsewhere => "call-outside-assistant",
            Breach::SameId => "same-id",
            Breach::ResultElsewhere => "result-outside-tool",
            Breach::Orphan => "orphan-result",
            Breach::NoResults => "no-results",
        }
    }
}

/// The first rule `history` breaks and the message that breaks it, and the number of calls it
/// leaves open, which alone breaks none.
pub fn check(history: &[Arc<Message>]) -> (Option<(usize, Breach)>, usize) {
    let open = open_calls(history).len();
    if is_good(history) {
        return (None, open);
    }
    let at = (0..history.len()).find(|&at| !is_good(&history[..=at])).expect("it is not good");
    (Some((at, breach(&history[..at], &history[at]))), open)
}

/// Whether `history` would be valid with its open calls answered.
fn is_good(history: &[Arc<Message>]) -> bool {
    let open = open_calls(history);
    let mut answered = history.to_vec();
    if !open.is_empty() {
        let result = |id: &&str| ToolResult {
            id: (*id).into(),
            content: Vec::new(),
            is_error: false,
            error_kind: None,
        };
        let results = open.iter().map(|id| Block::from(result(id))).collect();
        answered.push(Arc::new(Message::new(Role::Tool, results)));
    }
    check_tool_pairing(&answered).is_ok()
}

/// How `message` breaks a rule after `before`, given that it does.
fn breach(before: &[Arc<Message>], message: &Message) -> Breach {
    let calls = message.content.iter().any(|b| b.as_tool_use().is_some());
    let results = message.content.iter().any(|b| b.as_tool_result().is_some());
    match message.role {
        Role::Tool if calls => Breach::CallElsewhere,
        Role::Tool if results => Breach::Orphan,
        Role::Tool => Breach::NoResults,
        _ if !open_calls(before).is_empty() => Breach::BeforeResults,
        _ if results => Breach::ResultElsewhere,
        Role::Assistant => Breach::SameId,
        _ => Breach::CallElsewhere,
    }
}

/// A value that nests deeper than any core keeps.
pub fn too_deep() -> Value {
    (0..MAX_DEPTH + 10).fold(Value::Null, |inside, _| Value::Array(vec![inside]))
}

/// Whether `message` holds such a value.
pub fn is_too_deep(message: &Message) -> bool {
    message.content.iter().any(|block| match block {
        Block::Json(json) => !fits(&json.value, MAX_DEPTH),
        Block::ToolUse(call) => !fits(&call.input, MAX_DEPTH),
        _ => false,
    })
}

/// `history` with its older part replaced by a summary, as a context middleware compacts it: cut
/// where no call is open, so that it is as valid as `history` is, and without the reasoning bound
/// to what went. `None` if nothing can go.
pub fn compact(history: &[Arc<Message>]) -> Option<Vec<Arc<Message>>> {
    let system = usize::from(history.first().is_some_and(|m| m.role == Role::System));
    let cut = (system + 1..history.len().saturating_sub(1)).rev().find(|&at| {
        let role = history[at].role;
        role != Role::Tool && open_calls(&history[..at]).is_empty()
    })?;
    let mut kept = history[..system].to_vec();
    kept.push(Arc::new(Message::user("summary")));
    kept.extend(without_bound_thinking(&history[cut..]));
    Some(kept)
}

/// The ids of the calls of `history` that no later message answers. A result answers one call.
fn open_calls(history: &[Arc<Message>]) -> Vec<&str> {
    let mut open: Vec<&str> = Vec::new();
    for block in history.iter().flat_map(|m| &m.content) {
        if let Some(call) = block.as_tool_use() {
            open.push(&call.id);
        } else if let Some(result) = block.as_tool_result()
            && let Some(answered) = open.iter().position(|id| *id == result.id)
        {
            open.remove(answered);
        }
    }
    open
}

#[cfg(test)]
mod tests {
    use harness_core::ToolUse;
    use harness_core::text_content;

    use super::*;

    fn message(role: Role, calls: &[&str], results: &[&str]) -> Arc<Message> {
        let calls = calls.iter().map(|id| {
            let (id, name) = (id.to_string(), "act".into());
            Block::from(ToolUse { id, name, input: serde_json::json!({}) })
        });
        let results = results.iter().map(|id| {
            let (id, content) = (id.to_string(), text_content("ok"));
            Block::from(ToolResult { id, content, is_error: false, error_kind: None })
        });
        Arc::new(Message::new(role, calls.chain(results).collect()))
    }

    #[test]
    fn each_rule_is_checked() {
        use Role::*;
        let user = || message(User, &[], &[]);
        let ab = || message(Assistant, &["a", "b"], &[]);
        let result = |ids: &[&str]| message(Tool, &[], ids);
        assert_eq!(check(&[user(), ab(), result(&["b"]), result(&["a"]), ab()]), (None, 2));
        for (history, breach, open) in [
            (vec![ab(), result(&["a"]), user()], (2, Breach::BeforeResults), 1),
            (vec![message(User, &["a"], &[])], (0, Breach::CallElsewhere), 1),
            (vec![message(Assistant, &["a", "a"], &[]), result(&["a"])], (0, Breach::SameId), 1),
            (vec![user(), result(&["a"])], (1, Breach::Orphan), 0),
            (vec![user(), result(&[])], (1, Breach::NoResults), 0),
            (vec![ab(), message(User, &[], &["a", "b"])], (1, Breach::BeforeResults), 0),
        ] {
            assert_eq!(check(&history), (Some(breach), open), "{history:?}");
        }
    }
}
