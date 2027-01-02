//! Recovery from a request that the model refuses for what the history holds.

use std::collections::HashSet;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use harness_core::Block;
use harness_core::Error;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::ProviderErrorKind;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::ToolResult;
use harness_core::without_bound_thinking;

/// What a turn loop does when the model refuses a request for what the history holds.
#[derive(Clone, Debug)]
pub enum OnRefused {
    /// Fail with the model's error. So does every later request, until something else takes the
    /// refused content out of the history.
    Fail,
    /// [Leave content out](leave_out_refused) and call the model again, until it takes the request
    /// or nothing is left to leave out. A refused call is no step of
    /// [`Turns::max_turns`](crate::Turns::max_turns).
    LeaveOut(Notice),
}

impl OnRefused {
    /// The outcome of a step, or `None` if the model refused it and the history now holds less, so
    /// the step is to be made again.
    pub(crate) async fn recover(
        &self,
        session: &mut Session,
        stepped: Result<Outcome>,
    ) -> Result<Option<Outcome>> {
        match (stepped, self) {
            (Err(refused), OnRefused::LeaveOut(notice)) => {
                match leave_out_refused(session, &refused, notice).await? {
                    true => Ok(None),
                    false => Err(refused),
                }
            }
            (stepped, _) => stepped.map(Some),
        }
    }
}

/// Words the text that takes the place of content left out of a history, for the model to read.
#[derive(Clone)]
pub struct Notice(Arc<Word>);

type Word = dyn Fn(&Block, ProviderErrorKind) -> String + Send + Sync;

impl Notice {
    /// A notice worded by `word`. It is given the block left out, which is an image, a document, a
    /// whole tool result, or a text, JSON or custom block of a user message, and why the model
    /// refused the request. The text goes where the block was, so in a user message it should say
    /// that the user did not write it.
    ///
    /// Keep it short: a tool result or a text no longer than its notice is not left out.
    pub fn new(word: impl Fn(&Block, ProviderErrorKind) -> String + Send + Sync + 'static) -> Self {
        Self(Arc::new(word))
    }
}

impl fmt::Debug for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Notice")
    }
}

/// Take out of the history what the model likely `refused` a request for, and put a `notice` in its
/// place, durably, so that no later request holds it either. Returns whether anything was left out.
/// If so, [build another request](Session::build_request) and call the model again, and again after
/// another refusal: each call leaves out more. If not, `refused` is for something else or nothing
/// is left to take out, and the history is unchanged.
///
/// The model has read what comes before its latest reply, and may not have read the rest. On an
/// [`UnreadableMedia`](ProviderErrorKind::UnreadableMedia), the images and documents it may not
/// have read go first, and then all others. On a
/// [`ContextOverflow`](ProviderErrorKind::ContextOverflow), those it has read go first, then the
/// others, and then the longest tool results and texts of user messages: as few as hold a tenth of
/// all that text. Call it after any summary of the program's own, which loses less.
///
/// Instructions and the model's own messages stay as they are, so a history too long for those
/// needs a summary. Messages keep their ids and tool results their calls, and the journal keeps
/// what was left out. Reasoning [bound](without_bound_thinking) to what changed is left out too.
///
/// Fails as [`Session::checkpoint_context`] does.
pub async fn leave_out_refused(
    session: &mut Session,
    refused: &Error,
    notice: &Notice,
) -> Result<bool> {
    let Error::Provider(refused) = refused else { return Ok(false) };
    let Some(left) = left_out(session.history(), refused.kind, notice) else { return Ok(false) };
    session.checkpoint_context(left).await?;
    Ok(true)
}

/// `history` with less in it, or `None` if there is nothing to leave out.
fn left_out(
    history: &[Arc<Message>],
    kind: ProviderErrorKind,
    notice: &Notice,
) -> Option<Vec<Arc<Message>>> {
    let say = |block: &Block| Block::text((notice.0)(block, kind));
    let read = history.iter().rposition(|m| m.role == Role::Assistant).map_or(0, |at| at + 1);
    let without_media = |within| replace(history, within, |_, block| replace_media(block, &say));
    match kind {
        ProviderErrorKind::UnreadableMedia => {
            without_media(read..history.len()).or_else(|| without_media(0..read))
        }
        ProviderErrorKind::ContextOverflow => {
            without_media(0..read).or_else(|| without_media(read..history.len())).or_else(|| {
                let longest = longest(history, &say);
                replace(history, 0..history.len(), |at, block| {
                    longest.contains(&at).then(|| replace_whole(block, &say))
                })
            })
        }
        _ => None,
    }
}

/// Where a block is: its message's place in the history, and its own in the message.
type At = (usize, usize);

/// The blocks that the user and the tools put in `history`.
fn given(history: &[Arc<Message>], within: Range<usize>) -> impl Iterator<Item = (At, &Block)> {
    let messages = history.iter().enumerate().take(within.end).skip(within.start);
    let given = messages.filter(|(_, m)| matches!(m.role, Role::User | Role::Tool));
    given.flat_map(|(m, message)| {
        message.content.iter().enumerate().map(move |(b, block)| ((m, b), block))
    })
}

/// `history` with what `with` returns in the place of each block given in `within`, or `None` if it
/// returns nothing for any.
fn replace(
    history: &[Arc<Message>],
    within: Range<usize>,
    with: impl Fn(At, &Block) -> Option<Block>,
) -> Option<Vec<Arc<Message>>> {
    let mut replaced = history.to_vec();
    let mut first = None;
    for ((m, b), block) in given(history, within) {
        if let Some(new) = with((m, b), block) {
            let mut content = replaced[m].content.clone();
            content[b] = new;
            replaced[m] = Arc::new(history[m].with_content(content));
            first.get_or_insert(m);
        }
    }
    let after = replaced.split_off(first? + 1);
    replaced.extend(without_bound_thinking(&after));
    Some(replaced)
}

/// `block` with a notice in the place of every image and document it is or holds, if any.
fn replace_media(block: &Block, say: &impl Fn(&Block) -> Block) -> Option<Block> {
    let is_media = |block: &Block| matches!(block, Block::Image(_) | Block::Document(_));
    match block {
        Block::ToolResult(result) if result.content.iter().any(is_media) => {
            let part = |part: &Block| if is_media(part) { say(part) } else { part.clone() };
            let content = result.content.iter().map(part).collect();
            Some(Block::ToolResult(ToolResult { content, ..result.clone() }))
        }
        media if is_media(media) => Some(say(media)),
        _ => None,
    }
}

/// A notice in the place of `block`, still the result of its call if it is one.
fn replace_whole(block: &Block, say: &impl Fn(&Block) -> Block) -> Block {
    match block {
        Block::ToolResult(result) => {
            Block::ToolResult(ToolResult { content: vec![say(block)], ..result.clone() })
        }
        _ => say(block),
    }
}

/// The longest of the blocks longer than their notices, as few as hold a tenth of all the text, so
/// that a history much too long is not refused once for each of its blocks.
fn longest(history: &[Arc<Message>], say: &impl Fn(&Block) -> Block) -> HashSet<At> {
    let blocks = || given(history, 0..history.len()).map(|(at, block)| (at, block, len(block)));
    let enough = blocks().map(|(.., len)| len).sum::<usize>().div_ceil(10);
    let mut longer: Vec<_> =
        blocks().filter(|(_, block, size)| len(&replace_whole(block, say)) < *size).collect();
    longer.sort_by_key(|(.., len)| std::cmp::Reverse(*len));
    let mut gone = 0;
    let few = longer.into_iter().take_while(|(.., len)| {
        let more = gone < enough;
        gone += len;
        more
    });
    few.map(|(at, ..)| at).collect()
}

/// How long the text of `block` is, in bytes.
fn len(block: &Block) -> usize {
    match block {
        Block::Text(text) => text.text.len(),
        Block::Json(json) => json.value.to_string().len(),
        Block::ToolResult(result) => result.content.iter().map(len).sum(),
        Block::Custom(_) => serde_json::to_string(block).map_or(0, |json| json.len()),
        Block::Image(_)
        | Block::Document(_)
        | Block::ToolUse(_)
        | Block::Thinking(_)
        | Block::RedactedThinking(_) => 0,
    }
}
