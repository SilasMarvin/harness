//! What the kernel asks for, step by step, where an agent could go wrong.

use super::play::assistant;
use super::play::tool;
use super::play::user;
use crate::*;

const DURABLE: Input = Input::Written(Written::Durable);
const DONE: Reply = Ok(Outcome::Completed);

fn feed(state: &mut State, inputs: impl IntoIterator<Item = Input>) {
    for input in inputs {
        step(state, input);
    }
}

/// An agent that runs, with `seed`. Its next ticket is 2.
fn running(keep: bool, seed: Vec<Message>) -> State {
    let mut state = State::new(keep);
    feed(&mut state, [Input::Spawn { op: 1, seed }, DURABLE]);
    assert_eq!(state.phase(), Phase::Running);
    state
}

/// An agent whose dispatch, ticket 2, runs calls 1 and 2.
fn dispatching(keep: bool) -> State {
    let mut state = running(keep, vec![assistant(&[1, 2])]);
    let started = step(&mut state, begin(2, Request::Dispatch { max: 2 }));
    let start = |call| Effect::StartCall { dispatch: 2, call };
    assert_eq!(started, [start(1), start(2)]);
    state
}

fn begin(op: Ticket, request: Request) -> Input {
    Input::Begin { op, request }
}

fn returned(dispatch: Ticket, call: CallId) -> Input {
    Input::CallEnded { dispatch, call, end: CallEnd::Returned }
}

fn stopped(dispatch: Ticket, call: CallId) -> Input {
    Input::CallEnded { dispatch, call, end: CallEnd::Stopped }
}

fn reply(op: Ticket, reply: Reply) -> Effect {
    Effect::Reply { op, reply }
}

fn result(call: CallId, source: Source) -> Item {
    Item { entry: Entry::Message { message: tool(&[call]), reply: false }, source }
}

fn abort(call: CallId, cause: Cause) -> Effect {
    Effect::AbortCall { dispatch: 2, call, cause }
}

fn finish(cause: Option<Cause>) -> Item {
    Item { entry: Entry::Finished { cause }, source: Source::Agent }
}

fn invalid(at: usize, rule: Rule) -> Reply {
    Err(Error::Invalid(Invalid { at, rule }))
}

#[test]
fn a_model_reply_that_breaks_a_rule_fails_the_call_and_is_not_journaled() {
    for (broken, rule) in [(assistant(&[7, 7]), Rule::DuplicateCall), (user(), Rule::NotAssistant)]
    {
        let mut state = running(false, vec![user()]);
        assert_eq!(step(&mut state, begin(2, Request::Call)), [Effect::Run(2)]);
        let ended = Input::ModelEnded { op: 2, reply: Some(broken), text: true };
        assert_eq!(step(&mut state, ended), [reply(2, invalid(0, rule))]);
        assert!(state.history().open().is_empty());
    }
}

#[test]
fn a_call_that_would_overflow_the_turns_is_refused() {
    let messages = vec![user()];
    let turns = u32::MAX;
    let last = Checkpoint { messages, turns, reply: false, interrupted: false };
    let mut state = State::new(false);
    let journal = vec![Entry::Checkpoint(last)];
    feed(&mut state, [Input::Resume { op: 1, journal, seed: vec![] }, DURABLE]);
    let refused = [reply(2, invalid(0, Rule::TurnOverflow))];
    assert_eq!(step(&mut state, begin(2, Request::Call)), refused);
}

#[test]
fn a_seed_that_breaks_a_rule_is_refused_by_its_position() {
    let mut state = State::new(false);
    let seed = vec![assistant(&[1]), tool(&[1]), tool(&[1])];
    let refused = step(&mut state, Input::Spawn { op: 1, seed });
    assert_eq!(refused, [reply(1, invalid(2, Rule::OrphanResult))]);
    assert_eq!(state.phase(), Phase::New);
}

#[test]
fn a_stop_keeps_what_a_call_returned_and_is_what_the_dispatch_reports() {
    let mut state = dispatching(false);
    let cause = Cause::Cancelled;
    let told = [Effect::Stopped(cause), abort(1, cause), abort(2, cause)];
    assert_eq!(step(&mut state, Input::Stop(cause)), told);
    assert_eq!(step(&mut state, Input::Stop(Cause::ShutDown)), []);
    let first = result(1, Source::Returned { dispatch: 2, call: 1 });
    assert_eq!(step(&mut state, returned(2, 1)), [Effect::Write(vec![first])]);
    assert_eq!(step(&mut state, stopped(2, 2)), []);
    let second = result(2, Source::Cancelled);
    assert_eq!(step(&mut state, DURABLE), [Effect::Write(vec![second])]);
    assert_eq!(step(&mut state, DURABLE), [reply(2, Err(Error::Stopped(cause)))]);
}

#[test]
fn a_dispatch_with_nothing_to_answer_is_done_whatever_stopped_the_agent() {
    let mut stopped = running(false, vec![user()]);
    step(&mut stopped, Input::Stop(Cause::Cancelled));
    let mut interrupted = running(false, vec![user()]);
    step(&mut interrupted, Input::Interrupt { op: 2, note: None });
    for mut state in [stopped, interrupted] {
        assert_eq!(step(&mut state, begin(3, Request::Dispatch { max: 1 })), [reply(3, DONE)]);
    }
}

#[test]
fn a_stop_replaces_an_interrupt_not_yet_journaled() {
    let mut state = dispatching(false);
    step(&mut state, Input::Interrupt { op: 3, note: None });
    let told = step(&mut state, Input::Stop(Cause::ShutDown));
    assert_eq!(told, [Effect::Stopped(Cause::ShutDown), reply(3, Ok(Outcome::Ignored))]);
    feed(&mut state, [stopped(2, 1)]);
    let answers = vec![result(1, Source::Unknown), result(2, Source::Unknown)];
    assert_eq!(step(&mut state, stopped(2, 2)), [Effect::Write(answers)]);
}

#[test]
fn an_interrupt_during_the_last_write_of_a_dispatch_is_the_dispatchs() {
    let mut state = dispatching(false);
    feed(&mut state, [returned(2, 1), returned(2, 2), DURABLE]);
    assert_eq!(step(&mut state, Input::Interrupt { op: 3, note: Some(user()) }), []);
    let source = Source::Interrupt(3);
    let note = Item { entry: Entry::Message { message: user(), reply: false }, source };
    let mark = Item { entry: Entry::Interrupted { note: true }, source };
    assert_eq!(step(&mut state, DURABLE), [Effect::Write(vec![note, mark])]);
    let told = [reply(3, Ok(Outcome::Reported)), reply(2, Err(Error::Interrupted))];
    assert_eq!(step(&mut state, DURABLE), told);
}

#[test]
fn a_dropped_dispatch_stops_its_calls_and_the_next_operation_waits_for_their_results() {
    let mut state = dispatching(false);
    let cause = Cause::Cancelled;
    let told = [reply(2, Err(Error::Dropped)), abort(1, cause), abort(2, cause)];
    assert_eq!(step(&mut state, Input::Drop(2)), told);
    assert_eq!(step(&mut state, begin(3, Request::Call)), []);
    assert_eq!(step(&mut state, stopped(2, 1)), []);
    let answers = vec![result(1, Source::Cancelled), result(2, Source::Cancelled)];
    assert_eq!(step(&mut state, stopped(2, 2)), [Effect::Write(answers)]);
    assert_eq!(step(&mut state, DURABLE), [Effect::Run(3)]);
}

#[test]
fn a_call_to_the_model_dropped_with_its_reply_unseen_answers_the_tool_uses() {
    for seen_durable in [false, true] {
        let mut state = running(false, vec![user()]);
        let ended = Input::ModelEnded { op: 2, reply: Some(assistant(&[1])), text: true };
        feed(&mut state, [begin(2, Request::Call), ended]);
        let last = if seen_durable {
            assert_eq!(step(&mut state, DURABLE), [reply(2, DONE)]);
            Input::Drop(2)
        } else {
            assert_eq!(step(&mut state, Input::Drop(2)), [reply(2, Err(Error::Dropped))]);
            DURABLE
        };
        let answer = Effect::Write(vec![result(1, Source::Cancelled)]);
        assert_eq!(step(&mut state, last), [answer]);
    }
}

#[test]
fn a_late_end_of_a_call_whose_id_is_used_again_answers_nothing() {
    let mut state = running(false, vec![assistant(&[1])]);
    feed(&mut state, [begin(2, Request::Dispatch { max: 1 }), returned(2, 1), DURABLE]);
    feed(&mut state, [begin(3, Request::Push(vec![assistant(&[1])])), DURABLE]);
    feed(&mut state, [begin(4, Request::Dispatch { max: 1 })]);
    assert_eq!(step(&mut state, returned(2, 1)), []);
    let answer = result(1, Source::Returned { dispatch: 4, call: 1 });
    assert_eq!(step(&mut state, returned(4, 1)), [Effect::Write(vec![answer])]);
}

#[test]
fn the_next_call_starts_as_one_ends_and_in_the_order_they_are_open() {
    let mut state = running(false, vec![assistant(&[3, 1, 2])]);
    let start = |call| Effect::StartCall { dispatch: 2, call };
    assert_eq!(step(&mut state, begin(2, Request::Dispatch { max: 1 })), [start(3)]);
    let answer = Effect::Write(vec![result(3, Source::Returned { dispatch: 2, call: 3 })]);
    let effects = step(&mut state, returned(2, 3));
    assert!(effects.contains(&start(1)), "its write is still in progress: {effects:?}");
    assert!(effects.contains(&answer) && effects.len() == 2, "{effects:?}");
    assert_eq!(step(&mut state, DURABLE), []);
    let effects = step(&mut state, returned(2, 1));
    assert!(effects.contains(&start(2)) && effects.len() == 2, "{effects:?}");
}

#[test]
fn a_shutdown_leaves_a_parked_call_open_whatever_it_then_returns() {
    let mut state = dispatching(true);
    let parked = vec![Item { entry: Entry::Parked(1), source: Source::Agent }];
    let park = Input::Park { op: 3, dispatch: 2, call: 1 };
    assert_eq!(step(&mut state, park), [Effect::Write(parked)]);
    assert_eq!(step(&mut state, DURABLE), [reply(3, DONE)]);
    let cause = Cause::ShutDown;
    feed(&mut state, [Input::Stop(cause), returned(2, 1)]);
    let answer = result(2, Source::Unknown);
    assert_eq!(step(&mut state, stopped(2, 2)), [Effect::Write(vec![answer])]);
    assert_eq!(step(&mut state, DURABLE), [reply(2, Err(Error::Stopped(cause)))]);
    assert_eq!(step(&mut state, Input::Returned), [Effect::CloseChildren(cause)]);
    let last = Effect::Write(vec![finish(Some(cause))]);
    assert_eq!(step(&mut state, Input::ChildrenClosed), [last]);
    assert_eq!(state.history().open(), [1]);
}

/// The policy goes on, or it returns before the calls have ended, after that, or without a drop.
/// Only a shutdown recorded before they have keeps the parked call open.
#[test]
fn a_dropped_dispatch_answers_a_parked_call_unless_a_shutdown_comes_first() {
    let shut = Input::Stop(Cause::ShutDown);
    let ends = [stopped(2, 1), stopped(2, 2)];
    let goes_on = begin(4, Request::Push(vec![user()]));
    let orders = [
        (vec![Input::Drop(2), goes_on, ends[0].clone(), ends[1].clone()], false),
        (vec![Input::Drop(2), Input::Returned, ends[0].clone(), ends[1].clone()], false),
        (vec![Input::Drop(2), ends[0].clone(), ends[1].clone(), Input::Returned], false),
        (vec![Input::Returned, ends[0].clone(), ends[1].clone()], false),
        (vec![Input::Drop(2), shut.clone(), ends[0].clone(), ends[1].clone()], true),
        (vec![Input::Drop(2), Input::Returned, shut, ends[0].clone(), ends[1].clone()], true),
    ];
    for (order, kept) in orders {
        let mut state = dispatching(true);
        let park = Input::Park { op: 3, dispatch: 2, call: 1 };
        feed(&mut state, [park, DURABLE]);
        feed(&mut state, order.clone());
        feed(&mut state, [DURABLE, Input::Returned, Input::ChildrenClosed, DURABLE, DURABLE]);
        assert_eq!(state.phase(), Phase::Over);
        let open: &[CallId] = if kept { &[1] } else { &[] };
        assert_eq!(state.history().open(), open, "{order:?}");
    }
}

/// The dispatch still waits for a dropped push when the policy returns. Without it the call stays
/// open.
#[test]
fn a_dropped_dispatch_that_never_began_answers_a_parked_call() {
    let asked = Entry::Message { message: assistant(&[1, 2]), reply: true };
    let answer = begin(2, Request::Push(vec![tool(&[2])]));
    let dispatch = begin(3, Request::Dispatch { max: 1 });
    for (rest, open) in [
        (vec![], vec![1]),
        (vec![dispatch.clone(), Input::Drop(3)], vec![]),
        (vec![dispatch], vec![]),
    ] {
        let mut state = State::new(true);
        let journal = vec![asked.clone(), Entry::Parked(1), Entry::Parked(2)];
        feed(&mut state, [Input::Resume { op: 1, journal, seed: vec![] }, DURABLE]);
        feed(&mut state, [answer.clone(), Input::Drop(2)]);
        feed(&mut state, rest);
        feed(&mut state, [Input::Returned, DURABLE, DURABLE, Input::ChildrenClosed, DURABLE]);
        assert_eq!(state.phase(), Phase::Over);
        assert_eq!(state.history().open(), open);
    }
}

#[test]
fn a_failed_write_stops_the_calls_and_leaves_only_the_finish() {
    let mut state = dispatching(false);
    step(&mut state, returned(2, 1));
    let told = step(&mut state, Input::Written(Written::Failed));
    assert_eq!(told, [abort(2, Cause::Cancelled)]);
    assert_eq!(step(&mut state, returned(2, 2)), [reply(2, Err(Error::Journal))]);
    let push = begin(3, Request::Push(vec![user()]));
    assert_eq!(step(&mut state, push), [reply(3, Err(Error::Journal))]);
    step(&mut state, Input::Returned);
    let last = Effect::Write(vec![finish(None)]);
    assert_eq!(step(&mut state, Input::ChildrenClosed), [last]);
    let over = [Effect::Over { journaled: false }];
    assert_eq!(step(&mut state, Input::Written(Written::Failed)), over);
}

#[test]
fn a_spawn_that_may_be_durable_is_finished_and_a_taken_id_is_not() {
    for (written, error, finishes) in [
        (Written::Failed, Error::Journal, true),
        (Written::Refused, Error::AlreadyJournaled, false),
    ] {
        let mut state = State::new(false);
        step(&mut state, Input::Spawn { op: 1, seed: vec![user()] });
        let last = if finishes {
            Effect::Write(vec![finish(None)])
        } else {
            Effect::Over { journaled: false }
        };
        let told = step(&mut state, Input::Written(written));
        assert_eq!(told, [reply(1, Err(error)), last]);
    }
}

/// Resumes an agent whose model asked for call 1, which its tool is recovering.
fn resuming() -> State {
    let mut state = State::new(false);
    let journal = vec![Entry::Message { message: assistant(&[1]), reply: true }];
    let resume = Input::Resume { op: 1, journal, seed: vec![user()] };
    assert_eq!(step(&mut state, resume), [Effect::Recover(1)]);
    state
}

#[test]
fn a_resume_is_one_write_and_without_it_the_journal_stays_as_it_was() {
    let seed = Entry::Message { message: user(), reply: false };
    let whole = [
        Item { entry: Entry::Spawned { resumed: true }, source: Source::Agent },
        result(1, Source::Recovered),
        Item { entry: seed, source: Source::Given(1) },
    ];
    for (written, told) in [
        (Written::Durable, vec![reply(1, DONE)]),
        (Written::Refused, vec![reply(1, Err(Error::Stale)), Effect::Over { journaled: false }]),
        (Written::Failed, vec![reply(1, Err(Error::Journal)), Effect::Over { journaled: false }]),
    ] {
        let mut state = resuming();
        assert_eq!(step(&mut state, Input::Recovered(1)), [Effect::Write(whole.to_vec())]);
        assert_eq!(step(&mut state, Input::Written(written)), told);
    }
}

#[test]
fn a_stop_ends_a_resume_that_recovers_and_not_one_being_written() {
    let cause = Cause::ShutDown;
    let mut state = resuming();
    let told = [
        Effect::Stopped(cause),
        Effect::StopRecovery,
        reply(1, Err(Error::Stopped(cause))),
        Effect::Over { journaled: false },
    ];
    assert_eq!(step(&mut state, Input::Stop(cause)), told);
    assert_eq!(step(&mut state, Input::Recovered(1)), []);

    let mut state = resuming();
    step(&mut state, Input::Recovered(1));
    assert_eq!(step(&mut state, Input::Stop(cause)), [Effect::Stopped(cause)]);
    assert_eq!(step(&mut state, DURABLE), [reply(1, DONE)]);
    assert_eq!(step(&mut state, begin(2, Request::Call)), [reply(2, Err(Error::Stopped(cause)))]);
    step(&mut state, Input::Returned);
    let last = Effect::Write(vec![finish(Some(cause))]);
    assert_eq!(step(&mut state, Input::ChildrenClosed), [last]);
}

#[test]
fn a_tools_wait_for_a_delivery_does_not_end_the_work_and_the_policys_does() {
    for (how, outcome) in [(Receive::Peek, None), (Receive::Ready, Some(Outcome::Ignored))] {
        let mut state = running(false, vec![user()]);
        step(&mut state, Input::Deliver);
        step(&mut state, Input::Receive { op: 2, how: Receive::Take });
        step(&mut state, Input::Receive { op: 3, how });
        let told = step(&mut state, Input::InterruptDelivery { op: 4, delivery: 1, note: None });
        let expected: Vec<Effect> = outcome.iter().map(|o| reply(4, Ok(*o))).collect();
        assert_eq!(told, expected);
    }
}

#[test]
fn a_model_call_dropped_after_the_policy_returned_is_answered_by_the_finish_alone() {
    let mut state = running(false, vec![user()]);
    let ended = Input::ModelEnded { op: 2, reply: Some(assistant(&[1])), text: true };
    feed(&mut state, [begin(2, Request::Call), ended, DURABLE, Input::Returned]);
    let last = Effect::Write(vec![result(1, Source::Cancelled), finish(None)]);
    assert_eq!(step(&mut state, Input::ChildrenClosed), [last]);
    let closing = state.clone();
    assert_eq!(step(&mut state, Input::Drop(2)), []);
    assert_eq!(state, closing);
}

#[test]
fn an_agent_whose_last_result_cannot_be_written_still_finishes() {
    let mut state = running(false, vec![user(), assistant(&[1, 2])]);
    let ended = |call| Input::CallEnded { dispatch: 2, call, end: CallEnd::Returned };
    let dispatch = begin(2, Request::Dispatch { max: 2 });
    feed(&mut state, [dispatch, ended(1), ended(2), Input::Returned, Input::ChildrenClosed]);
    state.spoil_queue();
    assert_eq!(step(&mut state, DURABLE), [Effect::Write(vec![finish(None)])]);
    assert_eq!(step(&mut state, DURABLE), [Effect::Over { journaled: true }]);
}

fn interrupt(op: u64) -> Input {
    Input::Interrupt { op, note: None }
}

fn interrupt_delivery(op: u64, delivery: u64) -> Input {
    Input::InterruptDelivery { op, delivery, note: None }
}

fn receive(op: u64, how: Receive) -> Input {
    Input::Receive { op, how }
}

/// The report of the interrupt with this ticket, which left no call open.
fn report(interrupt: u64) -> Effect {
    let source = Source::Interrupt(interrupt);
    Effect::Write(vec![Item { entry: Entry::Interrupted { note: false }, source }])
}

const IGNORED: Reply = Ok(Outcome::Ignored);
const REPORTED: Reply = Ok(Outcome::Reported);
const INTERRUPTED: Reply = Err(Error::Interrupted);
const READY: Reply = Ok(Outcome::Ready);
const CUT_OFF: Effect = Effect::Abort { op: 2, cause: Cause::Cancelled };

/// Feed inputs one at a time, each with the effects it must have.
fn expect(state: &mut State, script: impl IntoIterator<Item = (Input, Vec<Effect>)>) {
    for (at, (input, effects)) in script.into_iter().enumerate() {
        assert_eq!(step(state, input.clone()), effects, "input {at}, {input:?}");
    }
}

#[test]
fn a_wait_on_a_closed_inbox_ends_the_work_on_the_delivery_before() {
    let mut state = running(false, vec![user()]);
    let script = [
        (Input::Deliver, vec![Effect::Queued(1)]),
        (Input::Deliver, vec![Effect::Queued(2)]),
        (Input::CloseInbox, vec![]),
        (receive(2, Receive::Take), vec![reply(2, Ok(Outcome::Took(1)))]),
        (receive(3, Receive::Ready), vec![reply(3, READY)]),
        (receive(4, Receive::Take), vec![reply(4, Ok(Outcome::Took(2)))]),
        (interrupt_delivery(5, 1), vec![reply(5, IGNORED)]),
        (begin(6, Request::Call), vec![Effect::Run(6)]),
        (interrupt_delivery(7, 2), vec![Effect::Abort { op: 6, cause: Cause::Cancelled }]),
    ];
    expect(&mut state, script);
}

#[test]
fn waits_on_a_closed_inbox_report_an_interrupt_once_a_dropped_push_settles() {
    let mut state = running(false, vec![user()]);
    let push = begin(2, Request::Push(vec![user()]));
    let given = Entry::Message { message: user(), reply: false };
    let pushed = vec![Item { entry: given, source: Source::Given(2) }];
    let told = [reply(4, REPORTED), reply(5, INTERRUPTED), reply(6, INTERRUPTED), Effect::Run(7)];
    let script = [
        (Input::Deliver, vec![Effect::Queued(1)]),
        (push, vec![Effect::Write(pushed)]),
        (Input::Drop(2), vec![reply(2, Err(Error::Dropped))]),
        (Input::CloseInbox, vec![]),
        (interrupt(4), vec![]),
        (receive(5, Receive::Ready), vec![]),
        (receive(6, Receive::Ready), vec![]),
        // Closing it again does not end them.
        (Input::CloseInbox, vec![]),
        (begin(7, Request::Call), vec![]),
        (DURABLE, vec![report(4)]),
        (DURABLE, told.to_vec()),
    ];
    expect(&mut state, script);
}

#[test]
fn an_operation_reports_the_interrupt_that_a_wait_beside_it_finds() {
    let mut state = running(false, vec![user()]);
    let script = [
        (Input::Deliver, vec![Effect::Queued(1)]),
        (Input::CloseInbox, vec![]),
        (begin(2, Request::Call), vec![Effect::Run(2)]),
        (interrupt(3), vec![CUT_OFF]),
        (receive(4, Receive::Ready), vec![reply(4, READY)]),
        (Input::ModelEnded { op: 2, reply: None, text: false }, vec![report(3)]),
        (DURABLE, vec![reply(3, REPORTED), reply(2, INTERRUPTED)]),
    ];
    expect(&mut state, script);
}

#[test]
fn a_stop_during_the_report_of_an_interrupt_leaves_the_reply_as_it_was_decided() {
    let mut state = running(false, vec![user()]);
    let cause = Cause::ShutDown;
    let script = [
        (begin(2, Request::Call), vec![Effect::Run(2)]),
        (interrupt(3), vec![CUT_OFF]),
        (Input::ModelEnded { op: 2, reply: None, text: false }, vec![report(3)]),
        (Input::Stop(cause), vec![Effect::Stopped(cause)]),
        (DURABLE, vec![reply(3, REPORTED), reply(2, INTERRUPTED)]),
    ];
    expect(&mut state, script);
}

#[test]
fn a_stop_while_a_model_reply_waits_to_be_written_leaves_the_call_completed() {
    let mut state = running(false, vec![user()]);
    let cause = Cause::Cancelled;
    let usage = Item { entry: Entry::Record, source: Source::Given(3) };
    let said = Entry::Message { message: assistant(&[]), reply: true };
    let answer = Item { entry: said, source: Source::Given(2) };
    let ended = Input::ModelEnded { op: 2, reply: Some(assistant(&[])), text: true };
    let script = [
        (begin(2, Request::Call), vec![Effect::Run(2)]),
        (Input::Record { op: 3 }, vec![Effect::Write(vec![usage])]),
        (ended, vec![]),
        (Input::Stop(cause), vec![Effect::Stopped(cause)]),
        (DURABLE, vec![reply(3, DONE), Effect::Write(vec![answer])]),
        (DURABLE, vec![reply(2, DONE)]),
    ];
    expect(&mut state, script);
}

#[test]
fn a_push_after_a_stop_is_written_and_completed() {
    let mut state = running(false, vec![user()]);
    let cause = Cause::Cancelled;
    let given = Entry::Message { message: user(), reply: false };
    let pushed = vec![Item { entry: given, source: Source::Given(2) }];
    let script = [
        (Input::Stop(cause), vec![Effect::Stopped(cause)]),
        (begin(2, Request::Push(vec![user()])), vec![Effect::Write(pushed)]),
        (DURABLE, vec![reply(2, DONE)]),
    ];
    expect(&mut state, script);
}

/// An agent whose policy waits for a delivery beside `request`, ticket 2, which has replied with
/// call 1 open.
fn landed(request: Request) -> State {
    let mut state = running(false, vec![user()]);
    let asked = Input::ModelEnded { op: 2, reply: Some(assistant(&[1])), text: false };
    feed(&mut state, [begin(2, request), receive(3, Receive::Ready), asked]);
    assert_eq!(step(&mut state, DURABLE), [reply(2, DONE)]);
    state
}

#[test]
fn a_policy_is_at_work_between_a_steps_reply_and_its_dispatch() {
    let mut state = landed(Request::Step);
    assert!(!state.is_waiting());
    let source = Source::Interrupt(4);
    let mark = Item { entry: Entry::Interrupted { note: false }, source };
    let script = [
        (interrupt(4), vec![]),
        (
            begin(5, Request::Dispatch { max: 1 }),
            vec![Effect::Write(vec![result(1, Source::Cancelled), mark])],
        ),
        (DURABLE, vec![reply(4, REPORTED), reply(5, INTERRUPTED)]),
    ];
    expect(&mut state, script);
    assert!(state.is_waiting());
}

#[test]
fn a_policy_that_waits_after_a_call_rests_though_its_reply_left_calls_open() {
    let mut state = landed(Request::Call);
    assert!(state.is_waiting());
    expect(&mut state, [(interrupt(4), vec![reply(4, IGNORED)])]);
}

#[test]
fn a_step_dropped_with_its_reply_unseen_is_work_no_more() {
    let mut state = landed(Request::Step);
    let answer = result(1, Source::Cancelled);
    let script = [
        (Input::Drop(2), vec![Effect::Write(vec![answer])]),
        (interrupt(4), vec![reply(4, IGNORED)]),
    ];
    expect(&mut state, script);
    assert!(state.is_waiting());
}

/// The report of interrupt 4 is being written for call 2, which was interrupted while it served
/// delivery 1. Two more are queued.
fn reporting() -> State {
    let mut state = running(false, vec![user()]);
    feed(&mut state, [Input::Deliver, Input::Deliver, Input::Deliver]);
    let script = [
        (receive(2, Receive::Take), vec![reply(2, Ok(Outcome::Took(1)))]),
        (begin(3, Request::Call), vec![Effect::Run(3)]),
        (interrupt(4), vec![Effect::Abort { op: 3, cause: Cause::Cancelled }]),
        (interrupt_delivery(5, 1), vec![reply(5, IGNORED)]),
        (Input::ModelEnded { op: 3, reply: None, text: false }, vec![report(4)]),
        (interrupt_delivery(6, 1), vec![reply(6, IGNORED)]),
        (interrupt(7), vec![reply(7, IGNORED)]),
    ];
    expect(&mut state, script);
    state
}

#[test]
fn a_wait_beside_a_push_is_told_that_the_inbox_is_closed_and_the_return_ignores_the_interrupt() {
    let mut state = running(false, vec![user()]);
    let given = Entry::Message { message: user(), reply: false };
    let pushed = vec![Item { entry: given, source: Source::Given(2) }];
    let script = [
        (Input::CloseInbox, vec![]),
        (begin(2, Request::Push(vec![user()])), vec![Effect::Write(pushed)]),
        (interrupt(3), vec![]),
        (receive(4, Receive::Ready), vec![reply(4, Err(Error::Closed))]),
        (DURABLE, vec![reply(2, DONE)]),
        (Input::Returned, vec![reply(3, IGNORED), Effect::CloseChildren(Cause::ParentFinished)]),
    ];
    expect(&mut state, script);
}

#[test]
fn a_wait_beside_a_call_told_of_one_interrupt_leaves_the_next_to_the_wait_after_it() {
    let mut state = reporting();
    let script = [
        (receive(8, Receive::Take), vec![reply(8, Ok(Outcome::Took(2)))]),
        (receive(9, Receive::Take), vec![reply(9, Ok(Outcome::Took(3)))]),
        (Input::CloseInbox, vec![]),
        (interrupt_delivery(10, 3), vec![]),
        (receive(11, Receive::Ready), vec![reply(11, Err(Error::Closed))]),
        (DURABLE, vec![reply(4, REPORTED), reply(3, INTERRUPTED)]),
        (receive(12, Receive::Ready), vec![report(10)]),
        (DURABLE, vec![reply(10, REPORTED), reply(12, INTERRUPTED)]),
    ];
    expect(&mut state, script);
}

#[test]
fn an_interrupt_ends_the_work_it_found_once_and_the_next_belongs_to_what_follows() {
    let mut state = reporting();
    let script = [
        (DURABLE, vec![reply(4, REPORTED), reply(3, INTERRUPTED)]),
        (interrupt_delivery(8, 1), vec![reply(8, IGNORED)]),
        (interrupt(9), vec![]),
        (begin(10, Request::Call), vec![report(9)]),
        (DURABLE, vec![reply(9, REPORTED), reply(10, INTERRUPTED)]),
    ];
    expect(&mut state, script);
}

#[test]
fn a_delivery_taken_after_everyone_to_be_told_was_dropped_is_not_served() {
    let mut state = reporting();
    let script = [
        (Input::Drop(3), vec![reply(3, Err(Error::Dropped))]),
        (receive(8, Receive::Take), vec![reply(8, Ok(Outcome::Took(2)))]),
        (DURABLE, vec![reply(4, REPORTED)]),
        (interrupt_delivery(9, 1), vec![reply(9, IGNORED)]),
        (interrupt_delivery(10, 2), vec![]),
        (begin(11, Request::Call), vec![report(10)]),
    ];
    expect(&mut state, script);
}

#[test]
fn a_delivery_taken_during_a_report_is_interrupted_by_name_for_the_work_that_follows() {
    for marked in [false, true] {
        let mut state = reporting();
        let took = reply(9, Ok(Outcome::Took(2)));
        let by_name = (interrupt_delivery(if marked { 8 } else { 10 }, 2), vec![]);
        let take = (receive(9, Receive::Take), vec![took]);
        let (first, second) = if marked { (by_name, take) } else { (take, by_name) };
        let pending = if marked { 8 } else { 10 };
        let script = [
            first,
            second,
            (interrupt(11), vec![reply(11, IGNORED)]),
            (interrupt_delivery(12, 2), vec![reply(12, IGNORED)]),
            (DURABLE, vec![reply(4, REPORTED), reply(3, INTERRUPTED)]),
            (interrupt(13), vec![reply(13, IGNORED)]),
            (begin(14, Request::Call), vec![report(pending)]),
        ];
        expect(&mut state, script);
    }
}

#[test]
fn a_further_interrupt_finds_the_one_that_stopped_its_work() {
    let mut state = reporting();
    // The work that served the first delivery ended as its report was queued.
    let found = |state: &State| {
        let of = [None, Some(1), Some(2)].map(|delivery| state.interrupt_of(delivery));
        (of, state.reporting())
    };
    assert_eq!(found(&state), ([Some(4), None, None], Some(4)));
    expect(&mut state, [(interrupt_delivery(8, 2), vec![])]);
    assert_eq!(found(&state), ([Some(4), None, Some(8)], Some(4)));
    let took = reply(9, Ok(Outcome::Took(2)));
    expect(&mut state, [(receive(9, Receive::Take), vec![took])]);
    assert_eq!(found(&state), ([Some(8), None, Some(8)], Some(4)));
    expect(&mut state, [(DURABLE, vec![reply(4, REPORTED), reply(3, INTERRUPTED)])]);
    assert_eq!(found(&state), ([Some(8), None, Some(8)], None));
}

/// Samples 2 and 3, which interrupt 4 cut. The first has ended, and its report is being written.
fn sampling() -> State {
    let mut state = running(false, vec![user()]);
    let cut = |op| Effect::Abort { op, cause: Cause::Cancelled };
    let script = [
        (begin(2, Request::Sample), vec![Effect::Run(2)]),
        (begin(3, Request::Sample), vec![Effect::Run(3)]),
        (interrupt(4), vec![cut(2), cut(3)]),
        (ended(2), vec![report(4)]),
    ];
    expect(&mut state, script);
    state
}

fn ended(op: u64) -> Input {
    Input::ModelEnded { op, reply: None, text: false }
}

#[test]
fn a_cut_sample_is_to_be_told_until_it_ends() {
    let dropped = || (Input::Drop(2), vec![reply(2, Err(Error::Dropped))]);
    let again = |op| (interrupt(op), vec![reply(op, IGNORED)]);
    let durable = |told: &[Effect]| {
        let mut effects = vec![reply(4, REPORTED)];
        effects.extend_from_slice(told);
        (DURABLE, effects)
    };
    let last = reply(3, INTERRUPTED);
    let before =
        [dropped(), again(5), (ended(3), vec![]), again(6), durable(std::slice::from_ref(&last))];
    let after = [dropped(), durable(&[]), again(5), (ended(3), vec![last]), (interrupt(6), vec![])];
    expect(&mut sampling(), before);
    expect(&mut sampling(), after);
    let gone = (Input::Drop(3), vec![reply(3, Err(Error::Dropped))]);
    expect(&mut sampling(), [dropped(), gone, (interrupt(5), vec![])]);
}

#[test]
fn a_cut_sample_learns_of_the_interrupt_that_cut_it_alone() {
    let mut state = sampling();
    let cut = Effect::Abort { op: 5, cause: Cause::Cancelled };
    let script = [
        (DURABLE, vec![reply(4, REPORTED), reply(2, INTERRUPTED)]),
        (begin(5, Request::Sample), vec![Effect::Run(5)]),
        (interrupt(6), vec![cut]),
        (ended(5), vec![report(6)]),
        (ended(3), vec![reply(3, INTERRUPTED)]),
        (interrupt(7), vec![reply(7, IGNORED)]),
        (DURABLE, vec![reply(6, REPORTED), reply(5, INTERRUPTED)]),
    ];
    expect(&mut state, script);

    // As it does while the later one is pending.
    let mut state = sampling();
    let script = [
        (DURABLE, vec![reply(4, REPORTED), reply(2, INTERRUPTED)]),
        (interrupt(5), vec![]),
        (ended(3), vec![reply(3, INTERRUPTED)]),
        (begin(6, Request::Call), vec![report(5)]),
    ];
    expect(&mut state, script);
}

#[test]
fn the_first_cut_sample_told_ends_the_telling() {
    let mut state = running(false, vec![user()]);
    let start = [2, 3, 4].map(|op| begin(op, Request::Sample));
    feed(&mut state, start);
    feed(&mut state, [interrupt(5), ended(2), Input::Drop(2), DURABLE]);
    let script = [
        (interrupt(6), vec![reply(6, IGNORED)]),
        (ended(3), vec![reply(3, INTERRUPTED)]),
        (interrupt(7), vec![]),
        (ended(4), vec![reply(4, INTERRUPTED)]),
        (begin(8, Request::Call), vec![report(7)]),
    ];
    expect(&mut state, script);
}

/// Sample 2, cut by the first interrupt, still runs when all who were to be told of the second are
/// dropped.
#[test]
fn a_sample_an_earlier_interrupt_cut_is_not_to_be_told_of_a_later_one() {
    let mut state = running(false, vec![user()]);
    let again = |op| Input::Interrupt { op, note: None };
    let sample = |op| begin(op, Request::Sample);
    feed(&mut state, [sample(2), again(3), sample(4), DURABLE]);
    feed(&mut state, [again(5), sample(6), Input::Drop(6)]);
    assert_eq!(step(&mut state, DURABLE), [reply(5, Ok(Outcome::Reported))]);
    assert_eq!(step(&mut state, again(7)), []);
}

#[test]
fn an_interrupt_counts_once_the_wait_for_input_is_over() {
    let waits = || (receive(2, Receive::Ready), vec![]);
    let dropped = || (Input::Drop(2), vec![reply(2, Err(Error::Dropped))]);
    let early = || (interrupt(3), vec![reply(3, IGNORED)]);
    let delivered = || (Input::Deliver, vec![Effect::Queued(1), reply(2, READY)]);
    let closed = |told: Vec<Effect>| (Input::CloseInbox, told);
    let ways = [
        vec![waits(), early(), dropped()],
        vec![waits(), delivered(), early(), (Input::Drop(2), vec![])],
        vec![waits(), early(), closed(vec![reply(2, Err(Error::Closed))])],
        vec![closed(vec![]), (receive(2, Receive::Ready), vec![reply(2, Err(Error::Closed))])],
    ];
    for way in ways {
        let mut state = running(false, vec![user()]);
        expect(&mut state, way);
        let script = [(interrupt(4), vec![]), (begin(5, Request::Call), vec![report(4)])];
        expect(&mut state, script);
    }
}

#[test]
fn the_agent_rests_while_a_wait_is_left() {
    let mut state = running(false, vec![user()]);
    let script = [
        (receive(2, Receive::Ready), vec![]),
        (receive(3, Receive::Ready), vec![]),
        (Input::Drop(2), vec![reply(2, Err(Error::Dropped))]),
        (interrupt(4), vec![reply(4, IGNORED)]),
        (receive(5, Receive::Ready), vec![]),
        (Input::Deliver, vec![Effect::Queued(1), reply(3, READY), reply(5, READY)]),
        (Input::Drop(3), vec![]),
        (interrupt(6), vec![reply(6, IGNORED)]),
        (Input::Drop(5), vec![]),
        (interrupt(7), vec![]),
        // A new wait drops it, as the inbox is open.
        (receive(8, Receive::Ready), vec![reply(7, IGNORED), reply(8, READY)]),
    ];
    expect(&mut state, script);
}

#[test]
fn a_policy_that_waits_again_and_again_rests_with_its_last_wait() {
    let mut state = running(false, vec![user()]);
    step(&mut state, Input::Deliver);
    for op in 2..10 {
        assert_eq!(step(&mut state, receive(op, Receive::Ready)), [reply(op, READY)]);
    }
    let script = [
        (Input::Drop(2), vec![]),
        (interrupt(10), vec![reply(10, IGNORED)]),
        (Input::Drop(9), vec![]),
        (interrupt(11), vec![]),
        (begin(12, Request::Call), vec![report(11)]),
    ];
    expect(&mut state, script);
}

#[test]
fn a_wait_that_is_to_report_an_interrupt_closes_with_the_return_of_the_policy() {
    let mut state = running(false, vec![user()]);
    feed(&mut state, [interrupt(2), Input::CloseInbox]);
    let script = [
        (receive(3, Receive::Ready), vec![report(2)]),
        (
            Input::Returned,
            vec![reply(3, Err(Error::Closed)), Effect::CloseChildren(Cause::ParentFinished)],
        ),
        (DURABLE, vec![reply(2, REPORTED)]),
    ];
    expect(&mut state, script);
}

#[test]
fn an_interrupt_is_ignored_when_a_write_fails_before_it_is_reported() {
    let failed = || Input::Written(Written::Failed);
    let told = vec![reply(4, IGNORED), reply(3, Err(Error::Journal))];
    expect(&mut reporting(), [(failed(), told)]);
    let mut state = running(false, vec![user()]);
    let push = begin(2, Request::Push(vec![user()]));
    feed(&mut state, [push, interrupt(3)]);
    expect(&mut state, [(failed(), vec![reply(2, Err(Error::Journal)), reply(3, IGNORED)])]);
}
