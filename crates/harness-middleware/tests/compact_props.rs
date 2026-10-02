//! Property tests for `Compact` over generated histories.

mod support;

use std::ops::Range;
use std::sync::Arc;

use harness_core::Harness;
use harness_core::Message;
use harness_core::Role;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_middleware::Compact;
use harness_testing::check_tool_pairing;
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::json;
use support::Recorder;
use support::request;

/// One unit of history after the task prompt.
#[derive(Debug, Clone, hegel::PrettyPrintable)]
enum Turn {
    User,
    Assistant,
    /// An assistant message with `uses` tool uses, answered across `replies` tool messages.
    Tools {
        uses: usize,
        replies: usize,
    },
}

#[hegel::composite]
fn turn(tc: &TestCase) -> Turn {
    tc.draw(hegel::one_of!(
        gs::just(Turn::User),
        gs::just(Turn::Assistant),
        hegel::compose!(|tc| {
            let uses = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));
            let replies = tc.draw(gs::integers::<usize>().min_value(1).max_value(uses));
            Turn::Tools { uses, replies }
        }),
    ))
}

/// A generated history and the index range of each unit `Compact` must keep or drop whole.
struct History {
    messages: Vec<Arc<Message>>,
    units: Vec<Range<usize>>,
    /// Number of units in the head: the leading system messages and the task prompt.
    head_units: usize,
}

fn history(systems: usize, turns: &[Turn]) -> History {
    let mut messages = Vec::new();
    let mut units = Vec::new();
    let mut push = |unit: Vec<Message>| {
        let start = messages.len();
        messages.extend(unit.into_iter().map(Arc::new));
        units.push(start..messages.len());
    };
    for i in 0..systems {
        push(vec![Message::system(format!("sys {i}"))]);
    }
    push(vec![Message::user("task")]);
    for (t, turn) in turns.iter().enumerate() {
        push(match *turn {
            Turn::User => vec![Message::user(format!("u{t}"))],
            Turn::Assistant => vec![Message::assistant(format!("a{t}"))],
            Turn::Tools { uses, replies } => {
                let ids: Vec<String> = (0..uses).map(|u| format!("t{t}.{u}")).collect();
                let call = ids.iter().map(|id| {
                    Box::new(ToolUse { id: id.clone(), name: "t".into(), input: json!({}) }) as _
                });
                let mut unit = vec![Message { role: Role::Assistant, content: call.collect() }];
                for chunk in ids.chunks(uses.div_ceil(replies)) {
                    let results = chunk.iter().map(|id| {
                        Box::new(ToolResult {
                            id: id.clone(),
                            content: Vec::new(),
                            is_error: false,
                        }) as _
                    });
                    unit.push(Message::tool_results(results.collect()));
                }
                unit
            }
        });
    }
    History { messages, units, head_units: systems + 1 }
}

/// Indices into `input` of each message in `output`, matched by pointer, if `output` is a
/// subsequence of `input`.
fn subsequence_indices(input: &[Arc<Message>], output: &[Arc<Message>]) -> Option<Vec<usize>> {
    let mut next = 0;
    output
        .iter()
        .map(|m| {
            let found = input[next..].iter().position(|x| Arc::ptr_eq(x, m))? + next;
            next = found + 1;
            Some(found)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[hegel::test(test_cases = 500)]
async fn compact_keeps_the_head_and_the_longest_run_of_whole_recent_units(tc: TestCase) {
    let systems = tc.draw(gs::integers::<usize>().max_value(2));
    let turns = tc.draw(gs::vecs(turn()).max_size(10));
    let History { messages, units, head_units } = history(systems, &turns);
    let max = tc.draw(gs::integers::<usize>().min_value(1).max_value(messages.len() + 2));

    let terminal = Arc::new(Recorder::default());
    let harness = Harness::builder().build();
    support::call(
        &harness,
        Arc::new(Compact::new(max)),
        terminal.clone(),
        request(messages.clone()),
    )
    .await
    .unwrap();
    let out = support::strip_marker(&messages, terminal.requests().remove(0).messages);

    let kept = subsequence_indices(&messages, &out).expect("output is a subsequence of the input");
    let is_kept = |unit: &Range<usize>| unit.clone().all(|i| kept.contains(&i));
    for unit in &units {
        let any = unit.clone().any(|i| kept.contains(&i));
        assert_eq!(any, is_kept(unit), "unit {unit:?} is split: kept {kept:?}");
    }
    check_tool_pairing(&out).expect("output is valid provider input");

    let (head, rest) = units.split_at(head_units);
    let head_len = head.iter().map(Range::len).sum::<usize>();
    assert!(head.iter().all(is_kept), "head dropped: kept {kept:?}");
    assert!(is_kept(units.last().unwrap()), "last unit dropped: kept {kept:?}");
    if let Some(first_after_head) = out.get(head_len) {
        assert_ne!(first_after_head.role, Role::Tool);
    }

    // Whole units only, so the retained run after the head is a suffix `rest[tail_start..]`.
    let tail_start = rest.iter().position(is_kept).unwrap_or(rest.len());
    assert!(rest[tail_start..].iter().all(is_kept), "retained run has a gap: kept {kept:?}");
    let tail_len = |from: usize| rest[from..].iter().map(Range::len).sum::<usize>();

    let last_len = rest.last().map_or(0, Range::len);
    if messages.len() <= max {
        assert_eq!(kept.len(), messages.len(), "a request within the limit is left alone");
    } else if head_len + last_len > max {
        let only_last = rest.len().saturating_sub(1);
        assert_eq!(tail_start, only_last, "over the limit, only the last unit follows the head");
    } else {
        assert!(out.len() <= max, "kept {} of max {max}", out.len());
    }
    if tail_start > 0 {
        assert!(
            head_len + tail_len(tail_start - 1) > max,
            "the unit before the retained run also fits: kept {kept:?}"
        );
    }
}
