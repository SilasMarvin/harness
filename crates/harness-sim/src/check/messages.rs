//! What a sender and a requester are promised.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use harness_core::AgentId;
use harness_core::DeliveryId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Lifetime;
use harness_policies::Serving;

use super::Append;
use super::Checker;
use super::Life;
use crate::plan::Fault;
use crate::plan::Io;
use crate::plan::Micros;
use crate::policy::TRY;
use crate::sched::End;
use crate::world::Outcome;
use crate::world::Stopping;
use crate::world::What;

/// A send or a request, as its sender saw it.
struct Message<'a> {
    runtime: usize,
    phase: usize,
    from: AgentId,
    to: AgentId,
    begun: usize,
    /// Where the send or the request returned or was dropped.
    ended: Option<usize>,
    /// Whether the recipient's inbox took it, if the sender could tell.
    queued: Option<bool>,
    request: Option<Request<'a>>,
    /// Where it was known to be taken: a service journals that before it appends the message.
    taken: Option<usize>,
    /// Where whoever took it was seen to have it.
    appended: Option<usize>,
    /// What the send returned.
    id: Option<DeliveryId>,
}

struct Request<'a> {
    wait: Option<Micros>,
    blocks: bool,
    result: Option<&'a Outcome<String>>,
}

impl Message<'_> {
    /// Whether it was in the recipient's inbox just before what was seen at `at`, for all its
    /// sender knew.
    ///
    /// A request is queued before time passes, and one that is over may be dropped unread.
    fn waits(&self, at: usize) -> bool {
        let sent = match self.request {
            Some(_) => self.is_open(at) && self.queued != Some(false),
            None => self.queued == Some(true) && self.ended.is_some_and(|ended| ended < at),
        };
        sent && self.taken.is_none_or(|taken| taken >= at)
    }

    /// Whether it is a request that had been made and was not over just before what was seen at
    /// `at`.
    fn is_open(&self, at: usize) -> bool {
        self.request.is_some() && self.begun < at && self.ended.is_none_or(|ended| ended >= at)
    }
}

type Messages<'a> = BTreeMap<&'a str, Message<'a>>;

impl Checker<'_> {
    pub(super) fn messages(&mut self) {
        let messages = self.sent();
        let mut found = Vec::new();
        self.takes(&messages, &mut found);
        self.order(&messages, &mut found);
        self.losses(&messages, &mut found);
        self.closed_inboxes(&messages, &mut found);
        self.delays(&messages, &mut found);
        self.closed_early(&messages, &mut found);
        self.looks(&messages, &mut found);
        let found = found.into_iter().map(|(tag, detail)| ("message", tag, detail));
        let mut found: Vec<_> = found.collect();
        for (token, message) in messages.iter().filter(|(_, message)| message.request.is_some()) {
            if let Some((tag, detail)) = self.outcome(token, message) {
                found.push(("requester", tag, format!("{token}: {detail}")));
            }
        }
        self.cycles(&messages, &mut found);
        self.answers(&messages, &mut found);
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// Where the services of the run journaled first that they serve each delivery.
    fn served(&self) -> HashMap<DeliveryId, usize> {
        let mut served = HashMap::new();
        for (at, append) in &self.appends {
            for event in &append.events {
                let Event::Custom(custom) = &**event else { continue };
                let Some(Ok(serving)) = custom.parse::<Serving>() else { continue };
                for id in serving.deliveries {
                    served.entry(id).or_insert(*at);
                }
            }
        }
        served
    }

    fn sent(&self) -> Messages<'_> {
        let mut messages = Messages::new();
        let served = self.served();
        for (i, seen) in self.w.seen.iter().enumerate() {
            let phase = seen.phase;
            match &seen.what {
                What::Sending { runtime, token, to, from }
                | What::Requesting { runtime, token, to, from, .. } => {
                    // No policy receives what a test agent is sent.
                    if self.is_test_agent(*to) {
                        continue;
                    }
                    let request = match &seen.what {
                        What::Requesting { wait, blocks, .. } => {
                            Some(Request { wait: *wait, blocks: *blocks, result: None })
                        }
                        _ => None,
                    };
                    let message = Message {
                        runtime: *runtime,
                        phase,
                        from: *from,
                        to: *to,
                        begun: i,
                        ended: None,
                        queued: None,
                        request,
                        taken: None,
                        appended: None,
                        id: None,
                    };
                    messages.insert(token, message);
                }
                What::Sent { token, id } => {
                    if let Some(message) = messages.get_mut(token.as_str()) {
                        (message.ended, message.queued) = (Some(i), Some(id.is_some()));
                        message.id = *id;
                    }
                }
                What::Answered { token, result } => {
                    let Some(message) = messages.get_mut(token.as_str()) else { continue };
                    message.ended = Some(i);
                    message.queued = match result {
                        Outcome::Dropped | Outcome::Err(Error::Closed) => None,
                        Outcome::Err(
                            Error::Unreachable(_) | Error::RequestToSelf | Error::RequestCycle(_),
                        ) => Some(false),
                        _ => Some(true),
                    };
                    if let Some(request) = &mut message.request {
                        request.result = Some(result);
                    }
                }
                What::Took { token, id, .. } => {
                    if let Some(message) = messages.get_mut(token.as_str()) {
                        message.taken.get_or_insert(served.get(id).map_or(i, |at| i.min(*at)));
                        message.appended.get_or_insert(i);
                    }
                }
                _ => {}
            }
        }
        messages
    }

    /// A delivery is one that was sent to whoever takes it, says who sent it and whether it is a
    /// request someone still waits for, and is taken once.
    fn takes(&self, messages: &Messages<'_>, found: &mut Vec<(String, String)>) {
        let mut taken = BTreeSet::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::Took { agent, token, from, request, withdrawn, id } = &seen.what else {
                continue;
            };
            let name = self.name(*agent);
            let mut wrong = |tag: &str, detail: String| found.push((tag.into(), detail));
            let Some(message) = messages.get(token.as_str()) else {
                wrong("unknown", format!("{name} received `{token}`, which nobody sent it"));
                continue;
            };
            if !taken.insert(token) {
                wrong("twice", format!("{name} received {token} twice"));
            }
            if message.to != *agent || message.queued == Some(false) {
                wrong("unsent", format!("{name} received {token}, which was not accepted for it"));
            }
            if message.id.is_some_and(|sent| sent != *id) {
                let detail = format!("{name} received {token} as {}", self.w.token(*id));
                wrong("id", detail);
            }
            if message.from != *from || message.request.is_some() != *request {
                let detail = format!(
                    "{name} received {token} from {}, a request: {request}; it is from {}",
                    self.name(*from),
                    self.name(message.from)
                );
                wrong("sender", detail);
            }
            let Some(ended) = message.ended.filter(|_| *request) else { continue };
            let over = self.at(ended) < seen.at;
            let open = self.at(ended) > seen.at && !self.polled_late(message.begun, Some(ended));
            if over && ended < i && !withdrawn || open && *withdrawn {
                let detail =
                    format!("{name} received {token}, over at #{ended}, withdrawn: {withdrawn}");
                wrong("withdrawn", detail);
            }
        }
    }

    /// What one sender sends one recipient is received in the order it was sent.
    fn order(&self, messages: &Messages<'_>, found: &mut Vec<(String, String)>) {
        let mut taken: Vec<_> = messages.iter().filter(|(_, m)| m.taken.is_some()).collect();
        taken.sort_by_key(|(_, message)| message.appended);
        for (n, (first, a)) in taken.iter().enumerate() {
            let before = |b: &Message<'_>| {
                (b.from, b.to, b.runtime) == (a.from, a.to, a.runtime)
                    && b.ended.is_some_and(|ended| ended < a.begun)
            };
            if let Some((second, _)) = taken[n + 1..].iter().find(|(_, b)| before(b)) {
                let detail = format!("{} received {first} before {second}", self.name(a.to));
                found.push(("order".into(), detail));
            }
        }
    }

    /// A message its recipient's inbox took is received, or the recipient is reported to have
    /// dropped one of that sender's.
    fn losses(&self, messages: &Messages<'_>, found: &mut Vec<(String, String)>) {
        let mut left: BTreeMap<_, (Vec<&str>, usize, usize)> = BTreeMap::new();
        for (token, message) in messages {
            if message.taken.is_none() && message.queued != Some(false) {
                // Once the runtime has shut down, there is no subscription to report to.
                let shut_down = self.shut_down(message.runtime, message.phase);
                // An inbox reserved for a spawn or a resume is let go when that fails.
                let starts = self
                    .lives
                    .iter()
                    .any(|life| life.agent == message.to && life.phase == message.phase);
                let down = self.shutting_down(message.runtime, message.phase);
                let shut_down = if starts { shut_down } else { down };
                let starting = self.between(0, message.begun).any(|(i, what)| {
                    let reserves = match what {
                        What::Spawning { .. } => !starts,
                        What::Resuming { agent, .. } => *agent == message.to,
                        _ => false,
                    };
                    reserves
                        && self.returned(i).is_none_or(|(at, how)| {
                            how != "returned" && at > message.begun && Some(at) > down
                        })
                });
                let reported = (!starting || down.is_none())
                    && shut_down.is_none_or(|down| message.ended.is_some_and(|ended| ended < down));
                let (sure, unsure, _) =
                    left.entry((message.phase, message.to, message.from)).or_default();
                match message.queued.filter(|_| reported) {
                    Some(_) => sure.push(token),
                    None => *unsure += 1,
                }
            }
        }
        for seen in &self.w.seen {
            if let What::Telemetry { event, .. } = &seen.what
                && let Event::DeliveryDropped(dropped) = &**event
            {
                left.entry((seen.phase, dropped.agent, dropped.from)).or_default().2 += 1;
            }
        }
        for ((phase, to, from), (sure, unsure, dropped)) in left {
            if self.ends.get(phase) != Some(&End::Done) || self.shared.contains(&to) {
                continue;
            }
            // A policy's own discard reports the delivery it took.
            let discarded = |(_, what): &(usize, &What)| {
                let What::Discarded { agent, token } = what else { return false };
                *agent == to
                    && messages
                        .get(token.as_str())
                        .is_some_and(|m| (m.phase, m.from) == (phase, from))
            };
            let discarded = self.between(0, self.w.seen.len()).filter(discarded).count();
            let (name, sender) = (self.name(to), self.name(from));
            // A policy of `harness-policies` fails with what it took and did not append, if it
            // could not append.
            let failed = |life: &&Life| {
                life.agent == to
                    && life.phase == phase
                    && (life.failure.is_some()
                        || life.ended.is_some_and(|at| {
                            matches!(
                                &self.w.seen[at].what,
                                What::PolicyEnded { result: Err(Error::UnansweredToolUses(_)), .. }
                            )
                        }))
            };
            let most = sure.len() + discarded + unsure;
            // One sent before another that the same life took was not among the last it took.
            let passed = |token: &&str| {
                let message = &messages[token];
                let took = |life: &Life, m: &Message<'_>| {
                    (m.phase, m.to, m.from) == (phase, to, from)
                        && Some(m.begun) > message.ended
                        && m.taken.is_some_and(|taken| Some(taken) < life.ended)
                };
                let mut lives = self.lives.iter().filter(failed);
                lives.all(|life| {
                    life.ended < Some(message.begun) || messages.values().any(|m| took(life, m))
                })
            };
            let sure: Vec<_> = match self.is_moves(to) {
                true => sure,
                false => sure.into_iter().filter(passed).collect(),
            };
            if sure.len() + discarded > dropped {
                let detail = format!(
                    "{name} neither received {sure:?} from {sender} nor reported each as dropped: \
                     {dropped} were"
                );
                // They were sent to a start that failed, whose finish is journaled.
                let failed = |spawned: &Append, finish: &Append| {
                    let spawns = |e: &Arc<Event>| matches!(**e, Event::AgentSpawned(_));
                    let by = finish.done.map_or(0, |(done, _)| self.at(done));
                    (spawned.agent, spawned.phase) == (to, phase)
                        && (finish.agent, finish.phase) == (to, phase)
                        && spawned.failed()
                        && spawned.events.iter().any(spawns)
                        && finish.finishes()
                        && sure.iter().any(|token| self.at(messages[token].begun) <= by)
                };
                let mut appends = self.appends.values();
                let tag = match appends.any(|a| self.appends.values().any(|b| failed(a, b))) {
                    true => "lost-by-failed-start",
                    false => "lost",
                };
                found.push((tag.into(), detail));
            }
            if dropped > most {
                let detail = format!(
                    "{name} reported {dropped} deliveries from {sender} as dropped, and left \
                     at most {most}"
                );
                found.push(("dropped-unsent".into(), detail));
            }
        }
    }

    /// Nothing is accepted once the inbox is closed, and nothing refused before.
    fn closed_inboxes(&self, messages: &Messages<'_>, found: &mut Vec<(String, String)>) {
        for (token, message) in messages {
            let (Some(ended), Some(queued)) = (message.ended, message.queued) else { continue };
            if self.shared.contains(&message.to) || message.from == message.to {
                continue;
            }
            let name = self.name(message.to);
            if queued {
                let closed =
                    self.closes(message.to, (message.phase, message.runtime), message.begun);
                let mut closed = closed.filter_map(|(begun, done)| Some((begun, done?)));
                if let Some((begun, closed)) = closed.rfind(|(_, done)| *done < message.begun)
                    && !self.registers(message.to, begun, ended)
                {
                    let detail =
                        format!("{name} accepted {token}, and its inbox was closed at #{closed}");
                    found.push(("after-close".into(), detail));
                }
                continue;
            }
            let refused = match message.request.as_ref().and_then(|r| r.result) {
                Some(Outcome::Err(Error::Unreachable(_))) | None => true,
                Some(_) => false,
            };
            if !refused
                || self.closes(message.to, (message.phase, message.runtime), ended).next().is_some()
            {
                continue;
            }
            let up = self.lives.iter().any(|life| {
                life.agent == message.to
                    && (life.phase, life.runtime) == (message.phase, message.runtime)
                    && life
                        .started_by
                        .is_some_and(|(at, how)| how == "returned" && at < message.begun)
                    && life.started.is_some()
                    && life.ended.is_none_or(|over| over > ended)
            });
            let is_endpoint = name == "clients";
            let down = self.between(0, ended).any(|(i, what)| {
                self.w.seen[i].phase == message.phase
                    && matches!(
                        what,
                        What::Stopping { stop: Stopping::Shutdown | Stopping::DropHarness, .. }
                    )
            });
            if up || is_endpoint && !down {
                found.push(("refused".into(), format!("{name} ran, and refused {token}")));
            }
        }
    }

    /// Whoever receives is told that the inbox is closed once it has taken all that is in it.
    fn closed_early(&self, messages: &Messages<'_>, found: &mut Vec<(String, String)>) {
        for (i, seen) in self.w.seen.iter().enumerate() {
            let left = |to: &dyn Fn(&Message<'_>) -> bool| {
                messages.iter().find(|(_, message)| {
                    // A request is queued some time after it is made.
                    let sent = message.request.is_none() || self.at(message.begun) < seen.at;
                    message.phase == seen.phase && to(message) && sent && message.waits(i)
                })
            };
            let left = match &seen.what {
                What::EndpointClosed { runtime } => left(&|message| {
                    message.runtime == *runtime && self.name(message.to) == "clients"
                }),
                What::SessionEnded {
                    agent,
                    call: "recv" | TRY,
                    error: Some(Error::Closed),
                    ..
                }
                | What::Awaited { agent, result: Outcome::Err(Error::Closed), .. } => {
                    let life = self.life_of(*agent, i).filter(|life| {
                        self.is_sound(life) && life.ended.is_none_or(|ended| ended > i)
                    });
                    let Some(life) = life else { continue };
                    if matches!(&seen.what, What::Awaited { run, .. } if Some(*run) != life.started)
                    {
                        continue;
                    }
                    // What a `recv` took is seen to be taken a little later.
                    let taking = |message: &Message<'_>| {
                        message.taken.is_some_and(|taken| {
                            if !self.is_moves(*agent) {
                                return self.at(taken) == self.at(i);
                            }
                            let ends = |what: &What| {
                                matches!(what, What::SessionEnded { agent: a, call: "recv", .. }
                                    if a == agent)
                            };
                            let returned =
                                self.between(life.from, taken).filter(|(_, what)| ends(what));
                            returned.last().is_some_and(|(returned, _)| {
                                self.at(returned) == self.at(taken)
                                    && self.at(returned) <= self.at(i)
                                    && self.begun(returned, &["recv"]).is_some_and(|from| from < i)
                            })
                        })
                    };
                    left(&|message| {
                        (message.to, message.runtime) == (*agent, life.runtime)
                            && message.begun > self.has_inbox_from(life)
                            && !taking(message)
                    })
                }
                _ => continue,
            };
            if let Some((token, message)) = left {
                let detail = format!(
                    "{} was told at #{i} that its inbox is closed, with {token} in it",
                    self.name(message.to)
                );
                found.push(("closed-early".into(), detail));
            }
        }
    }

    /// Whoever waits for a delivery is told of one only when there is one, and whoever tries to
    /// take one is not told that there is none when there is.
    fn looks(&self, messages: &Messages<'_>, found: &mut Vec<(String, String)>) {
        for (i, seen) in self.w.seen.iter().enumerate() {
            let (agent, begun) = match &seen.what {
                What::Awaited { agent, wait, result: Outcome::Ok(()), .. } => {
                    let begun = self.between(0, i).find_map(|(at, what)| {
                        matches!(what, What::Awaiting { wait: w, .. } if w == wait).then_some(at)
                    });
                    (*agent, begun)
                }
                What::Tried { agent, took: false } => (*agent, None),
                _ => continue,
            };
            // One that is over may be seen to be only once the agent runs again.
            let life = self.life_of(agent, begun.unwrap_or(i));
            let Some(life) = life.filter(|life| self.is_sound(life)) else { continue };
            let mut mine = messages.values().filter(|message| {
                (message.to, message.runtime, message.phase) == (agent, life.runtime, life.phase)
                    && message.begun < i
            });
            let detail = match begun {
                Some(begun) => {
                    let there = mine.any(|message| {
                        message.queued != Some(false)
                            && message.taken.is_none_or(|taken| taken > begun)
                    });
                    if there {
                        continue;
                    }
                    format!("{} was told at #{i} of a delivery nobody sent", self.name(agent))
                }
                None => {
                    let asked = self.w.seen[..i].iter().rposition(|seen| {
                        matches!(&seen.what, What::Session { agent: a, call: TRY, .. }
                            if *a == agent)
                    });
                    let missed = mine.find(|message| {
                        let sent = match message.request {
                            Some(_) => self.at(message.begun) < seen.at,
                            None => message.ended < asked,
                        };
                        sent && message.waits(i) && message.begun > self.has_inbox_from(life)
                    });
                    let Some(missed) = missed else { continue };
                    format!(
                        "{} was told at #{i} that nothing is there, and #{} was",
                        self.name(agent),
                        missed.begun
                    )
                }
            };
            found.push(("looks".into(), detail));
        }
    }

    /// The closes of the inbox `agent` has in `runtime` that began in `phase` and before `before`:
    /// where each began and where it returned.
    pub(super) fn closes(
        &self,
        agent: AgentId,
        (phase, runtime): (usize, usize),
        before: usize,
    ) -> impl DoubleEndedIterator<Item = (usize, Option<usize>)> {
        let mut closes = Vec::new();
        for (i, what) in self.between(0, before) {
            if matches!(what, What::Stopping { runtime: r, stop: Stopping::CloseInbox(a) }
                if (*r, *a) == (runtime, agent))
                && self.w.seen[i].phase == phase
            {
                closes.push((i, self.stopped_at(i)));
            }
        }
        closes.into_iter()
    }

    /// Where `runtime` was first told to shut down in `phase`.
    pub(super) fn shutting_down(&self, runtime: usize, phase: usize) -> Option<usize> {
        let stops = |(i, what): &(usize, &What)| {
            matches!(what, What::Stopping { runtime: r, stop: Stopping::Shutdown | Stopping::DropHarness }
                if *r == runtime)
                && self.w.seen[*i].phase == phase
        };
        self.between(0, self.w.seen.len()).find(stops).map(|(i, _)| i)
    }

    /// Where the first shutdown of `runtime` in `phase` returned.
    pub(super) fn shut_down(&self, runtime: usize, phase: usize) -> Option<usize> {
        let stops = self.between(0, self.w.seen.len()).filter(|(i, what)| {
            matches!(what, What::Stopping { runtime: r, stop: Stopping::Shutdown } if *r == runtime)
                && self.w.seen[*i].phase == phase
        });
        stops.filter_map(|(i, _)| self.stopped_at(i)).min()
    }

    /// Where the operation seen at `stop` returned that it did it.
    pub(super) fn stopped_at(&self, stop: usize) -> Option<usize> {
        self.between(stop, self.w.seen.len()).find_map(|(i, what)| match what {
            What::Stopped { stop: s, ok: true } if *s == stop => Some(i),
            _ => None,
        })
    }

    /// Whether `agent` may have got a new inbox, if only while it is abandoned, between `from` and
    /// `to`.
    fn registers(&self, agent: AgentId, from: usize, to: usize) -> bool {
        self.between(0, to).any(|(i, what)| {
            matches!(what, What::Resuming { agent: a, .. } | What::Abandoning { agent: a, .. }
                if *a == agent)
                && self.returned(i).is_none_or(|(returned, _)| returned > from)
        })
    }

    /// Time passes only once nothing can run, so an agent with a delivery to take does not wait
    /// for input when it does.
    fn delays(&self, messages: &Messages<'_>, found: &mut Vec<(String, String)>) {
        for (token, message) in messages {
            let queued = match message.request {
                Some(_) => Some(message.begun),
                None => message.ended,
            };
            let to_clients = message.queued == Some(true) && self.name(message.to) == "clients";
            let Some(queued) = queued.filter(|_| to_clients) else { continue };
            // The clients always wait at their endpoint.
            let over = message.taken.map_or(Micros::MAX, |taken| self.at(taken));
            if over > self.at(queued)
                && message.phase == self.w.seen[queued].phase
                && self.ends.get(message.phase) == Some(&End::Done)
            {
                let detail =
                    format!("the clients wait at their endpoint with {token} in its inbox");
                found.push(("late".into(), detail));
            }
        }
        for life in self.sound() {
            let (Some(started), Some(ended)) = (life.started, life.ended) else { continue };
            let slow_load = self.fired(life.agent, Io::Load, &[], started..ended);
            let reads_inbox = self.serves(life.agent);
            if !self.is_moves(life.agent) && (slow_load || !reads_inbox) {
                continue;
            }
            let (mut receiving, mut waiting, mut peeking) = (0, BTreeMap::new(), BTreeMap::new());
            let mut busy = Busy::default();
            for (i, what) in self.between(started, ended) {
                if self.at(i) > self.at(i - 1) {
                    let polled = |begun: &usize| !self.polled_late(*begun, Some(i));
                    let receives = match self.is_moves(life.agent) {
                        // It may first journal an interrupt it reports.
                        true => {
                            (receiving > 0 || waiting.values().any(polled)) && busy.has_no_append()
                        }
                        false => busy.is_idle() && !self.has_children(life, i),
                    };
                    // A policy of harness-policies journals what it took before that is seen.
                    let peeks = self.is_moves(life.agent) || busy.has_no_append();
                    let waits = receives || peeks && peeking.values().any(polled);
                    let left = messages.iter().find(|(_, message)| {
                        (message.to, message.runtime) == (life.agent, life.runtime)
                            && message.begun > self.has_inbox_from(life)
                            && message.waits(i)
                    });
                    if let Some((token, _)) = left.filter(|_| waits) {
                        let detail = format!(
                            "{} waits for input at #{i} with {token} in its inbox",
                            self.name(life.agent)
                        );
                        found.push(("late".into(), detail));
                        break;
                    }
                }
                match what {
                    What::Awaiting { run, own, wait, .. } if *run == started => {
                        let waits = if *own { &mut waiting } else { &mut peeking };
                        waits.insert(*wait, i);
                    }
                    What::Awaited { run, wait, .. } if *run == started => {
                        waiting.remove(wait);
                        peeking.remove(wait);
                    }
                    What::Session { agent, call: "recv", .. } if *agent == life.agent => {
                        receiving += 1
                    }
                    What::SessionEnded { agent, call: "recv", .. }
                    | What::SessionDropped { agent, call: "recv", .. }
                        if *agent == life.agent =>
                    {
                        receiving -= 1;
                    }
                    _ => busy.see(life.agent, i, what),
                }
            }
        }
    }

    /// Whether a sub-agent that belongs to a call of `life`, or the spawn of one, is under way just
    /// before what was seen at `at`.
    pub(super) fn has_children(&self, life: &Life, at: usize) -> bool {
        self.spawns(life.agent).any(|(asked, over)| {
            asked < at && asked > life.from && over.is_none_or(|over| over >= at)
        })
    }

    /// The spawns by `agent` of sub-agents that belong to a call of it: where each was
    /// asked for, and where it failed or the sub-agent finished.
    fn spawns(&self, agent: AgentId) -> impl Iterator<Item = (usize, Option<usize>)> {
        self.between(0, self.w.seen.len()).filter_map(move |(i, what)| {
            let What::Spawning { label, parent, lifetime, .. } = what else { return None };
            if *parent != Some(agent) || *lifetime != Lifetime::Call {
                return None;
            }
            let life = self.lives.iter().find(|life| life.asked == i);
            let over = match life {
                Some(life) => life.finish.and_then(|at| self.appends[&at].done).map(|(at, _)| at),
                None => {
                    let returned = self.returned(i).map(|(at, _)| at);
                    let mine = self.appends.values().filter(|a| self.name(a.agent) == *label);
                    let done = mine.map(|append| append.done.map(|(done, _)| done));
                    // One that never ends comes first, as nothing does.
                    done.chain([returned])
                        .min_by_key(|over| std::cmp::Reverse(over.unwrap_or(usize::MAX)))?
                }
            };
            Some((i, over))
        })
    }

    /// Whether a start of the recipient of `message` that was not over at `finished`, where the
    /// recipient had finished, may have got it: it was still on its way then.
    fn started_again(&self, message: &Message<'_>, finished: usize) -> bool {
        let begun = self.at(message.begun);
        self.between(0, self.w.seen.len()).any(|(asked, what)| {
            let (What::Resuming { runtime, agent, .. } | What::Abandoning { runtime, agent, .. }) =
                what
            else {
                return false;
            };
            (*agent, *runtime) == (message.to, message.runtime)
                && self.w.seen[asked].phase == message.phase
                && self.at(asked) <= begun
                && self
                    .returned(asked)
                    .is_none_or(|(returned, _)| returned > finished && self.at(returned) >= begun)
        })
    }

    /// A request ends as its outcome says, and no later than its timeout and its recipient do.
    fn outcome(&self, token: &str, message: &Message<'_>) -> Option<(String, String)> {
        let request = message.request.as_ref()?;
        let wrong = |tag: &str, detail: String| Some((tag.to_string(), detail));
        let begun = self.at(message.begun);
        let over = message.ended.map_or(Micros::MAX, |ended| self.at(ended));
        let good = self.ends.get(message.phase) == Some(&End::Done);
        let polled = !self.polled_late(message.begun, message.ended);
        if let Some(wait) = request.wait
            && over > begun + wait
            && polled
            && (message.ended.is_some() || good)
        {
            return wrong("late", format!("it could wait {wait}µs and was over at {over}µs"));
        }
        let requester = self.lives.iter().rfind(|life| {
            life.agent == message.from && life.phase == message.phase && life.from < message.begun
        });
        // The recipient's life that the request reached, if it surely did.
        let life = self.lives.iter().find(|life| {
            life.agent == message.to
                && (life.phase, life.runtime) == (message.phase, message.runtime)
                && life.started_by.is_some_and(|(at, _)| at < message.begun)
                && life.ended.or(life.finish).is_none_or(|ended| ended > message.begun)
                && !self.shared.contains(&life.agent)
        });
        if let Some(finish) = life.and_then(|life| life.finish)
            && let Some((finished, _)) = self.appends[&finish].done
            && self.at(finished) < over
            && message.taken.is_none_or(|taken| taken < finished)
            && !self.started_again(message, finished)
            && polled
            && message.queued != Some(false)
            && (message.ended.is_some() || good)
        {
            return wrong("outlasts", format!("its recipient finished at #{finished}"));
        }
        // The `Cx` it is made through may outlive its agent.
        if let Some(finish) = requester.and_then(|life| life.finish)
            && let Some((finished, true)) = self.appends[&finish].done
            && self.at(finished) < over
            && begun <= self.at(finished)
            && !self.shared.contains(&message.from)
            && polled
            && (message.ended.is_some() || good)
        {
            return wrong("outlasts-requester", format!("its sender finished at #{finished}"));
        }
        let ended = message.ended?;
        let gone = requester.and_then(|life| life.finish).is_some_and(|finish| {
            let done = self.appends[&finish].done;
            done.is_some_and(|(finished, ok)| ok && self.at(finished) < begun)
        });
        if gone && message.to != message.from && !self.shared.contains(&message.from) {
            let refused =
                matches!(request.result, Some(Outcome::Err(Error::Closed) | Outcome::Dropped));
            if !refused || message.taken.is_some() {
                let detail = format!(
                    "its sender had finished, it got {:?}, and it was taken at {:?}",
                    request.result, message.taken
                );
                return wrong("of-finished", detail);
            }
        }
        let error = match request.result? {
            Outcome::Err(error) => error,
            Outcome::Ok(_) if message.to == message.from && requester.is_some() => {
                return wrong("self", "an agent answered itself".into());
            }
            _ => return None,
        };
        let is_agent = requester.is_some();
        let explained = match error {
            Error::TimedOut => request.wait.is_some_and(|wait| match polled {
                true => over == begun + wait,
                false => over >= begun + wait,
            }),
            Error::NoReply(to) => {
                // Only the policies of the simulator show when they drop what they received.
                let dropped = match self.is_moves(message.to) {
                    true => self.let_go(token).is_some_and(|dropped| dropped < ended),
                    // One that ends drops what it took and had not begun to serve.
                    false => {
                        message.taken.is_some_and(|taken| taken < ended)
                            || life.and_then(|life| life.ended).is_some_and(|policy_ended| {
                                // It is seen to end once it has dropped that.
                                self.at(policy_ended) <= self.at(ended)
                            })
                    }
                };
                *to == message.to
                    && (dropped
                        || life.is_none_or(|life| {
                            life.finish.is_some_and(|finish| finish < ended) || life.ended.is_none()
                        }))
            }
            Error::Cancelled => {
                self.is_test_agent(message.from)
                    || requester.is_some_and(|life| {
                        !self.is_sound(life) || self.unexplained(life, ended, error).is_none()
                    })
            }
            // Maybe one that an earlier life of the agent left in the background made it.
            Error::Closed => {
                self.shared.contains(&message.from)
                    || self.is_test_agent(message.from)
                        && self.is_going_down(message.runtime, message.phase, ended)
                    || self.lives.iter().any(|life| {
                        (life.agent, life.phase) == (message.from, message.phase)
                            && life.ended.is_some_and(|policy_ended| policy_ended < ended)
                    })
            }
            Error::RequestToSelf => is_agent && message.to == message.from,
            Error::RequestCycle(_) => is_agent && request.blocks,
            Error::Unreachable(to) => *to == message.to,
            Error::ErrorReply(error) => {
                !matches!(**error, Error::Discarded)
                    || self.between(message.begun, ended).any(|(_, what)| {
                        matches!(what, What::Took { agent, .. } if *agent == message.to)
                            || self.is_moves(message.to)
                    })
            }
            _ => false,
        };
        if explained && (message.to != message.from || !is_agent) {
            return None;
        }
        if explained && matches!(error, Error::RequestToSelf) {
            return None;
        }
        wrong(tag_of(error), format!("nothing explains that it failed with `{error}`"))
    }

    /// Agents that wait on each other are told so, and only they are.
    fn cycles(&self, messages: &Messages<'_>, found: &mut Vec<(&'static str, String, String)>) {
        let blocking = |at: usize| {
            messages.values().filter(move |message| {
                message.is_open(at)
                    && message.phase == self.w.seen[at].phase
                    && !self.polled_late(message.begun, message.ended)
                    && message.request.as_ref().is_some_and(|r| r.blocks)
            })
        };
        for (token, message) in messages {
            let Some(Request { result: Some(Outcome::Err(error)), .. }) = &message.request else {
                continue;
            };
            let (Error::RequestCycle(agents), Some(ended)) = (error, message.ended) else {
                continue;
            };
            let next = agents.iter().cycle().skip(1);
            let mut pairs = agents.iter().zip(next).skip(1);
            let is_waiting = |(from, to): (&AgentId, &AgentId)| {
                messages.values().any(|other| {
                    (other.from, other.to) == (*from, *to)
                        && other.request.as_ref().is_some_and(|r| r.blocks)
                        && other.begun < ended
                        && other.ended.is_none_or(|ended| ended > message.begun)
                })
            };
            if agents.first() != Some(&message.from)
                || agents.get(1) != Some(&message.to)
                || !pairs.all(is_waiting)
            {
                let names: Vec<_> = agents.iter().map(|agent| self.name(*agent)).collect();
                let detail = format!("{token}: no cycle of waiting agents {names:?}");
                found.push(("requester", "cycle".into(), detail));
            }
        }
        for i in 1..self.w.seen.len() {
            if self.at(i) == self.at(i - 1) || self.w.seen[i].phase != self.w.seen[i - 1].phase {
                continue;
            }
            let open: Vec<_> = blocking(i).collect();
            for first in &open {
                let mut reached = BTreeSet::from([first.to]);
                while let Some(more) =
                    open.iter().find(|m| reached.contains(&m.from) && !reached.contains(&m.to))
                {
                    reached.insert(more.to);
                }
                if reached.contains(&first.from) && !self.shared.contains(&first.from) {
                    let detail = format!("{} waits on itself at #{i}", self.name(first.from));
                    found.push(("requester", "cycle-missed".into(), detail));
                    return;
                }
            }
        }
    }

    /// A reply to a request someone waits for is accepted, and dropping such a request answers it
    /// at once.
    fn answers(&self, messages: &Messages<'_>, found: &mut Vec<(&'static str, String, String)>) {
        for (i, seen) in self.w.seen.iter().enumerate() {
            let (token, agent) = match &seen.what {
                What::Replied { token, ok: false } => (token, None),
                What::Discarded { token, agent } => (token, Some(self.name(*agent))),
                What::LetGo { token } => (token, Some("whoever received it".into())),
                _ => continue,
            };
            let Some(message) = messages.get(token.as_str()) else { continue };
            let Some(request) = &message.request else { continue };
            let waits = message.ended.map_or(Micros::MAX, |ended| self.at(ended)) > seen.at;
            if !waits || !self.passes(i) || self.polled_late(message.begun, message.ended) {
                continue;
            }
            match agent {
                None => {
                    let detail = format!("the reply to {token} at #{i} was refused");
                    found.push(("reply-refused", String::new(), detail));
                }
                Some(agent) => {
                    let detail = format!(
                        "{agent} dropped {token} at #{i}, and its sender got {:?}",
                        request.result
                    );
                    let discarded = matches!(seen.what, What::Discarded { .. });
                    let tag = if discarded { "discarded" } else { "let-go" };
                    found.push(("requester", tag.into(), detail));
                }
            }
        }
    }

    /// Where whoever received the request `token` dropped it, unanswered.
    fn let_go(&self, token: &str) -> Option<usize> {
        let mut seen = self.w.seen.iter();
        seen.position(|seen| matches!(&seen.what, What::LetGo { token: t } if t == token))
    }

    /// Whether time passes after `at` before its process ends.
    pub(super) fn passes(&self, at: usize) -> bool {
        let phase = self.w.seen[at].phase;
        let later = self.w.seen[at..].iter().take_while(|seen| seen.phase == phase);
        later.last().is_some_and(|last| last.at > self.at(at))
    }

    /// Whether one of `faults`, or any if there are none, happened to an operation of kind `io` of
    /// `agent` seen in `range`.
    pub(super) fn fired(
        &self,
        agent: AgentId,
        io: Io,
        faults: &[Fault],
        range: Range<usize>,
    ) -> bool {
        self.count_of(agent, io, faults, range) > 0
    }

    /// How many operations of kind `io` of `agent` seen in `range` one of `faults` happened to.
    pub(super) fn count_of(
        &self,
        agent: AgentId,
        io: Io,
        faults: &[Fault],
        range: Range<usize>,
    ) -> usize {
        let name = self.w.name(agent);
        let went_wrong = self.between(range.start, range.end).filter(|(_, what)| match what {
            What::Io { key, fault: Some(fault) } => {
                key.split(' ').nth(1) == Some(&name)
                    && Io::of(key) == io
                    && (faults.is_empty() || faults.contains(fault))
            }
            _ => false,
        });
        went_wrong.count()
    }
}

fn tag_of(error: &Error) -> &'static str {
    match error {
        Error::TimedOut => "timed-out",
        Error::NoReply(_) => "no-reply",
        Error::Cancelled => "cancelled",
        Error::Closed => "closed",
        Error::RequestToSelf => "self",
        Error::RequestCycle(_) => "cycle",
        Error::Unreachable(_) => "unreachable",
        Error::ErrorReply(_) => "discarded",
        _ => "unexplained",
    }
}

/// What an agent has under way that keeps its policy from waiting for input.
#[derive(Default)]
pub(super) struct Busy {
    appends: BTreeSet<usize>,
    calls: BTreeSet<u64>,
}

impl Busy {
    pub(super) fn is_idle(&self) -> bool {
        self.appends.is_empty() && self.calls.is_empty()
    }

    pub(super) fn has_no_append(&self) -> bool {
        self.appends.is_empty()
    }

    pub(super) fn see(&mut self, agent: AgentId, at: usize, what: &What) {
        match what {
            What::Append { agent: a, .. } if *a == agent => {
                self.appends.insert(at);
            }
            What::Appended { append, .. } => {
                self.appends.remove(append);
            }
            What::LayerStarted { agent: a, call } | What::ToolStarted { agent: a, call, .. }
                if *a == agent =>
            {
                self.calls.insert(*call);
            }
            What::LayerEnded { call, .. } | What::ToolEnded { call, .. } => {
                self.calls.remove(call);
            }
            _ => {}
        }
    }
}
