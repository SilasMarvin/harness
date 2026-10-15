use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use tokio::sync::watch;

use super::call::ContextUpdateTerminal;
use super::panic_message;
use crate::cancel::CancelScope;
use crate::content::Content;
use crate::content::Message;
use crate::content::Role;
use crate::context::AgentInfo;
use crate::context::Cx;
use crate::error::CancelCause;
use crate::error::Error;
use crate::error::Result;
use crate::event::AgentSpawned;
use crate::event::ContextCheckpoint;
use crate::event::MessageAppended;
use crate::event_bus::Event;
use crate::event_bus::EventBus;
use crate::id::AgentId;
use crate::interrupt::Interrupts;
use crate::mailbox::InboxShared;
use crate::middleware::ContextUpdate;
use crate::middleware::Middleware;
use crate::middleware::ModelCall;
use crate::middleware::Spawn;
use crate::middleware::SpawnReq;
use crate::middleware::Terminal;
use crate::middleware::ToolCall;
use crate::middleware::compose;
use crate::policy::Policy;
use crate::provider::AgentUsage;
use crate::provider::ModelParams;
use crate::provider::Provider;
use crate::provider::UsageMeter;
use crate::router::AGENT_TASK;
use crate::router::Owner;
use crate::router::Router;
use crate::session::HistorySnapshot;
use crate::session::Session;
use crate::spawn::check_unchanged;
use crate::spawn::recovered_results;
use crate::spawn::with_instructions;
use crate::tool::ToolSet;

/// What to spawn: a provider, a policy, instructions, tools, per-agent middleware, and model
/// params.
#[derive(Clone)]
pub struct Agent {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) name: Option<String>,
    pub(crate) instructions: Option<String>,
    pub(crate) tools: Vec<Arc<dyn crate::tool::DynTool>>,
    pub(crate) spawn_mw: Vec<Arc<dyn Middleware<Spawn>>>,
    pub(crate) model_mw: Vec<Arc<dyn Middleware<ModelCall>>>,
    context_mw: Vec<Arc<dyn Middleware<ContextUpdate>>>,
    pub(crate) tool_mw: Vec<Arc<dyn Middleware<ToolCall>>>,
    pub(crate) policy: Arc<dyn Policy>,
    pub(crate) params: ModelParams,
}

impl Agent {
    /// An agent with no tools, no middleware, and default params.
    pub fn new(provider: Arc<dyn Provider>, policy: Arc<dyn Policy>) -> Self {
        Self {
            provider,
            name: None,
            instructions: None,
            tools: Vec::new(),
            spawn_mw: Vec::new(),
            model_mw: Vec::new(),
            context_mw: Vec::new(),
            tool_mw: Vec::new(),
            policy,
            params: ModelParams::default(),
        }
    }

    /// Give the agent a name, journaled on its [`AgentSpawned`] and read with
    /// [`Cx::agent_name`]. Names need not be unique; agents are addressed by id. A resumed agent
    /// takes the name of the `Agent` it is resumed with.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Give the agent instructions, a system message. A spawn puts it at the head of the agent's
    /// history, as a [`Message::system`] journaled with the rest of the seed. A resume whose
    /// restored history does not start with this message replaces its leading system message
    /// with it, or inserts it when there is none, and journals the result as a
    /// [`ContextCheckpoint`](crate::event::ContextCheckpoint) before the seed. An agent resumed
    /// without instructions keeps the history's own.
    pub fn instructions(mut self, text: impl Into<String>) -> Self {
        self.instructions = Some(text.into());
        self
    }

    /// Give the agent `tool`.
    pub fn tool(mut self, tool: Arc<dyn crate::tool::DynTool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// Wrap this agent's spawn chain in `m`, inside the runtime's layers.
    pub fn layer_spawn(mut self, m: Arc<dyn Middleware<Spawn>>) -> Self {
        self.spawn_mw.push(m);
        self
    }

    /// Wrap this agent's model-call chain in `m`, inside the runtime's layers.
    pub fn layer_model(mut self, m: Arc<dyn Middleware<ModelCall>>) -> Self {
        self.model_mw.push(m);
        self
    }

    /// Wrap this agent's context chain in `m`, run by `Session::build_request`, inside the
    /// runtime's layers.
    pub fn layer_context(mut self, m: Arc<dyn Middleware<ContextUpdate>>) -> Self {
        self.context_mw.push(m);
        self
    }

    /// Wrap this agent's tool-call chain in `m`, inside the runtime's layers.
    pub fn layer_tool(mut self, m: Arc<dyn Middleware<ToolCall>>) -> Self {
        self.tool_mw.push(m);
        self
    }

    /// Replace the agent's model params.
    pub fn params(mut self, params: ModelParams) -> Self {
        self.params = params;
        self
    }
}

/// A spawned agent. Cheap to clone; clones control the same agent. Dropping every handle leaves
/// the agent running and reachable by its id; stop it with [`close_inbox`](Self::close_inbox) or
/// [`cancel`](Self::cancel).
#[derive(Clone)]
pub struct AgentHandle {
    info: Arc<AgentInfo>,
    scope: CancelScope,
    interrupts: Arc<Interrupts>,
    inbox: Arc<InboxShared>,
    snapshot_rx: watch::Receiver<HistorySnapshot>,
    usage: Arc<UsageMeter>,
    /// The policy's result, once the agent has finished.
    finished: watch::Receiver<Option<Result<Arc<Message>>>>,
}

impl AgentHandle {
    /// The agent's id.
    pub fn id(&self) -> AgentId {
        self.info.id
    }

    /// The agent's [`name`](Agent::name), if it has one.
    pub fn name(&self) -> Option<&str> {
        self.info.name.as_deref()
    }

    /// Cancel the agent and its descendants.
    pub fn cancel(&self) {
        self.scope.cancel();
    }

    /// Interrupt the agent's work in progress without ending the agent, with `note`, a message
    /// for the agent's history. What the agent does then is up to its policy.
    ///
    /// The work it interrupts is the agent's work since it last waited for input
    /// ([`Session::recv`], or [`Cx::wait_for_delivery`] through its own `Cx`) or since a session
    /// call last failed with [`Error::Interrupted`], which may span several model replies
    /// ([`Cx::turn`] counts those). Interrupting cancels the model call,
    /// context update, and tool calls the session is running for the work, as a cancel would:
    /// tool uses without a result are answered with `cancelled` results, and a model call keeps
    /// the text it had streamed as a reply stopped [`StopReason::Interrupted`](crate::StopReason),
    /// appending nothing if it had streamed no text other than whitespace. The session call that
    /// was running then fails with [`Error::Interrupted`]; if none was, the next
    /// [`Session::call`], [`sample`](Session::sample), [`dispatch`](Session::dispatch), or
    /// [`build_request`](Session::build_request) does, after answering any tool uses left
    /// unanswered. A wait for input that comes first drops the interrupt while the agent's inbox
    /// is open, and fails with [`Error::Interrupted`] while it is closed. Journal writes already
    /// started complete.
    ///
    /// The session call that fails with [`Error::Interrupted`] journals the interrupt as an
    /// [`AgentInterrupted`](crate::event::AgentInterrupted) event, after what the interrupt left
    /// and `note`, a user message, if it has one and is not empty. A
    /// [`sample`](Session::sample) cannot append, and a wait for input journals nothing, so the
    /// interrupt they report is journaled by the agent's next session call that appends, or
    /// when the agent finishes, either way only once every tool use in its history is answered:
    /// an agent that finishes with tool uses unanswered never journals it. A resumed agent
    /// reads it with [`Session::is_interrupted`]. Once the work is interrupted, a further
    /// interrupt does nothing, so the first note stays.
    ///
    /// Sub-agents that belong to an interrupted call are cancelled when it ends, and the call
    /// waits for them; ones that belong to the agent or are detached keep running. Does nothing
    /// while the agent waits for input with its inbox open, or once it has finished, and its note
    /// is dropped then, as it is for an interrupt no session call reports.
    pub fn interrupt(&self, note: Option<Content>) {
        self.interrupts.interrupt(note);
    }

    /// The agent's latest history.
    pub fn snapshot(&self) -> Arc<HistorySnapshot> {
        Arc::new(self.snapshot_rx.borrow().clone())
    }

    /// What the agent's model calls have used since it was spawned or resumed: every call through
    /// its session that returned a reply, appended or sampled, and not its sub-agents' calls, which
    /// [`usage_with_descendants`](Self::usage_with_descendants) adds. Once [`join`](Self::join)
    /// has returned, the total.
    pub fn usage(&self) -> AgentUsage {
        self.usage.own()
    }

    /// What the model calls of this agent and of every sub-agent spawned below it in this run
    /// have used, counted as [`usage`](Self::usage) counts: detached sub-agents included, since
    /// they keep their lineage, and helpers a middleware spawned, such as a summarizer, included.
    /// An agent resumed into this runtime counts toward no ancestor, as it runs under the
    /// runtime. A detached descendant still running after [`join`](Self::join) returns keeps
    /// adding to it.
    pub fn usage_with_descendants(&self) -> AgentUsage {
        self.usage.with_descendants()
    }

    /// Close the agent's inbox, so it takes no more input: the agent still receives the
    /// deliveries already queued, then [`Session::recv`] fails with [`Error::Closed`]; what the
    /// agent does then is up to its policy. Further sends fail with [`Error::Unreachable`];
    /// replies to the agent's in-flight [`Cx::request`]s still arrive. Closing it again does
    /// nothing. It returns at once: [`join`](Self::join) waits for the agent to finish, and
    /// [`Harness::shutdown`](crate::Harness::shutdown) before then cancels it.
    /// [`cancel`](Self::cancel) stops the agent at once.
    pub fn close_inbox(&self) {
        self.inbox.close();
    }

    /// Wait for the agent to finish and return its policy's result. Every call, on this handle
    /// or a clone, returns the same result once the agent has finished. Fails with
    /// [`Error::AgentTaskFailed`] if the agent's task ended without a result, as when the Tokio
    /// runtime running it shut down.
    ///
    /// Cancel-safe: if this future is dropped, as when a timeout around it expires, the handle
    /// still works, so the caller can [`cancel`](Self::cancel) the agent or join again. Another
    /// task may cancel the agent through a clone while this one joins.
    ///
    /// Joining leaves the inbox open, so agents can keep messaging each other while they are
    /// joined. An agent whose policy runs until its inbox closes, such as one serving deliveries,
    /// finishes only after its inbox is closed or it is cancelled.
    ///
    /// To handle whichever of several agents finishes next:
    ///
    /// ```no_run
    /// # async fn next(handles: Vec<harness_core::AgentHandle>) {
    /// use futures::StreamExt;
    /// use futures::stream::FuturesUnordered;
    ///
    /// let mut finished: FuturesUnordered<_> =
    ///     handles.iter().map(|h| async move { (h.id(), h.join().await) }).collect();
    /// while let Some((id, result)) = finished.next().await {
    ///     println!("{id}: {:?}", result.map(|message| message.text()));
    /// }
    /// # }
    /// ```
    pub async fn join(&self) -> Result<Arc<Message>> {
        let mut finished = self.finished.clone();
        let result = finished.wait_for(Option::is_some).await.map(|result| result.clone());
        result.ok().flatten().unwrap_or_else(|| {
            Err(Error::AgentTaskFailed("the agent's task ended without a result".into()))
        })
    }
}

/// Takes a running agent out of the router when dropped: removes its route, then closes its
/// inbox, so a send after the agent finishes consistently fails with [`Error::Unreachable`].
struct Running {
    id: AgentId,
    inbox: Arc<InboxShared>,
    router: Arc<Router>,
    /// Reports deliveries still queued, as when the spawn failed after taking its reserved inbox.
    events: Arc<EventBus>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.router.unregister(self.id);
        for dropped in self.inbox.discard_queued(self.id) {
            self.events.emit(Arc::new(dropped.into()));
        }
        self.inbox.finish();
    }
}

pub(super) struct SpawnTerminal;

#[async_trait]
impl Terminal<Spawn> for SpawnTerminal {
    async fn run(&self, req: SpawnReq) -> Result<AgentHandle> {
        let Agent {
            provider,
            name,
            instructions,
            tools,
            spawn_mw: _,
            model_mw,
            context_mw,
            tool_mw,
            policy,
            params,
        } = req.agent;

        let shared = req.runtime;
        if shared.tasks.is_closed() {
            return Err(Error::ShutDown);
        }
        let tools = Arc::new(ToolSet::new(tools)?);
        // Answers the tool uses a resumed agent's history left unanswered.
        let repair = match &req.inbox {
            Some(reservation) if !req.unanswered.is_empty() => {
                recovered_results(&shared, reservation.id(), &tools, req.unanswered).await
            }
            _ => None,
        };

        let is_resumed = req.resumed.is_some();
        let instructions = instructions.map(|i| Arc::new(Message::system(i)));
        // A resumed agent's journaled history, with the repair, and that history with changed
        // instructions applied, which a context checkpoint journals.
        let (restored, reinstructed) = match req.resumed {
            None => (Vec::new(), None),
            Some(mut history) => {
                history.extend(repair.clone());
                let reinstructed = match &instructions {
                    Some(instructions) => with_instructions(&history, instructions)?,
                    None => None,
                };
                (history, reinstructed)
            }
        };
        let mut last_reply = req.last_reply;
        let interrupted = req.resumed_interrupted && req.seed.is_empty();
        if let Some(history) = &reinstructed {
            last_reply
                .take_if(|r| !history.last().is_some_and(|m| Arc::ptr_eq(m, &r.outcome.message)));
        }
        let appended: Vec<Arc<Message>> =
            instructions.filter(|_| !is_resumed).into_iter().chain(req.seed).collect();
        let restored_turn = req.resumed_turn.unwrap_or(0);
        let added_turns =
            u32::try_from(appended.iter().filter(|m| m.role == Role::Assistant).count())
                .map_err(|_| Error::InvalidSpawn("turn counter exhausted".into()))?;
        let turn = restored_turn
            .checked_add(added_turns)
            .ok_or_else(|| Error::InvalidSpawn("turn counter exhausted".into()))?;

        // Spawn middleware and validation run before the reserved inbox is taken, so a spawn they
        // reject leaves the reservation for a retry. Journaling the spawn comes after, and
        // a failure there consumes it.
        let reservation = match req.inbox {
            Some(reservation) => reservation,
            None => shared.reserve_inbox(),
        };
        let (child_id, inbox, router) = reservation.take()?;
        let scope = req.parent_scope.child();
        let events = shared.events.clone();
        let running = Running { id: child_id, inbox: inbox.shared().clone(), router, events };
        let live = req.reservation;
        let scopes = req.scopes;
        let usage = Arc::new(UsageMeter::new(req.parent_usage));
        let info =
            Arc::new(AgentInfo::new(child_id, name.clone(), req.lineage.clone(), req.lifetime));
        let (snap_tx, snap_rx) = watch::channel(HistorySnapshot { history: Vec::new(), turn: 0 });

        let child_cx = Cx::for_agent(
            info.clone(),
            usage.clone(),
            turn,
            scope.clone(),
            shared.clone(),
            inbox.shared().clone(),
            compose(&shared.tool_mw, &tool_mw, shared.tool_terminal.clone()),
        );
        let writer = child_cx.inner.writer.clone();
        let interrupts = child_cx.inner.interrupts.clone();
        let closer = inbox.shared().clone();
        let agent_cx = child_cx.clone();

        let appended_event = |message: &Arc<Message>| {
            let message = message.clone();
            Arc::new(Event::from(MessageAppended {
                agent: child_id,
                message,
                usage: None,
                stop: None,
            }))
        };
        let checkpoint = reinstructed.as_ref().map(|messages| {
            let reply = last_reply.as_ref().map(|r| &r.outcome);
            Arc::new(Event::from(ContextCheckpoint {
                agent: child_id,
                version: 1,
                lineage: req.lineage.clone(),
                messages: messages.clone(),
                turn: restored_turn,
                last_stop: reply.map(|o| o.stop.clone()),
                last_usage: reply.map(|o| o.usage),
                interrupted,
            }))
        });
        let appended_events: Vec<Arc<Event>> = repair
            .iter()
            .map(appended_event)
            .chain(checkpoint)
            .chain(appended.iter().map(appended_event))
            .collect();
        let spawned = Arc::new(Event::from(AgentSpawned {
            agent: child_id,
            lineage: req.lineage,
            policy: policy.name().into_owned(),
            name,
            resumed: is_resumed,
            tool_use: req.tool_use,
            lifetime: Some(req.lifetime),
        }));
        match req.resumed_read {
            None => {
                let events = std::iter::once(spawned).chain(appended_events).collect();
                writer.record(&shared, events).await?;
            }
            // The resume's own messages are journaled only once its read is known to be current,
            // so a stale resume adds nothing to the history but its spawn and finish.
            Some(read) => {
                writer.record(&shared, vec![spawned]).await?;
                let messages = appended_events;
                let journaled = match check_unchanged(&shared, child_id, read).await {
                    Ok(()) if messages.is_empty() => Ok(()),
                    Ok(()) => writer.record(&shared, messages).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = journaled {
                    let _ = writer.finish(&shared, child_id, None, Err(e.clone())).await;
                    return Err(e);
                }
            }
        }

        shared.router.set_owner(child_id, Owner::Agent(child_cx.control()));

        let mut history = reinstructed.unwrap_or(restored);
        let restored = history.len();
        history.extend(appended);
        let _ = snap_tx.send(HistorySnapshot { history: history.clone(), turn });

        let mut session = Session {
            cx: child_cx,
            provider,
            params,
            tools,
            context_chain: compose(
                &shared.context_mw,
                &context_mw,
                Arc::new(ContextUpdateTerminal),
            ),
            model_chain: compose(&shared.model_mw, &model_mw, shared.model_terminal.clone()),
            history,
            restored,
            inbox,
            snapshot_tx: snap_tx,
            last_reply,
            appending: false,
            interrupted,
        };

        let (finished_tx, finished) = watch::channel(None);
        shared.tasks.spawn({
            let shared = shared.clone();
            async move {
                let result = AssertUnwindSafe(AGENT_TASK.scope(child_id, policy.run(&mut session)))
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|panic| {
                        Err(Error::AgentTaskFailed(format!(
                            "policy panicked: {}",
                            panic_message(&panic)
                        )))
                    });
                // Journals what is reported and not journaled, unless tool uses are unanswered. A
                // failed write fails the agent's finish.
                let _ = session.record_interrupts(Vec::new()).await;
                drop(session);
                running.inbox.close();
                // Reported now so the events precede the agent's `AgentFinished`.
                for dropped in running.inbox.discard_queued(child_id) {
                    agent_cx.telemetry(dropped);
                }
                let cause = agent_cx.cancel_cause();
                // Sub-agents never outlive their parent.
                agent_cx.inner.children.close_for(CancelCause::ParentFinished).await;
                let result = match result {
                    Err(Error::Cancelled) if cause == Some(CancelCause::ShutDown) => {
                        Err(Error::ShutDown)
                    }
                    other => other,
                };
                let result = writer.finish(&shared, child_id, cause, result).await;
                // Only now may the id be resumed: its `AgentFinished` precedes a resume's
                // `AgentSpawned`.
                drop(running);
                drop(live);
                drop(scopes);
                finished_tx.send_replace(Some(result));
            }
        });

        Ok(AgentHandle {
            info,
            scope,
            interrupts,
            inbox: closer,
            snapshot_rx: snap_rx,
            usage,
            finished,
        })
    }
}
