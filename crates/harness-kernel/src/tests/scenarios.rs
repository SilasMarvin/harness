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
