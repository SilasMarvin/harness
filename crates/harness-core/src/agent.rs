use std::sync::Arc;

use crate::content::Content;
use crate::content::Message;
use crate::driver::Driver;
use crate::driver::Facts;
use crate::error::CancelCause;
use crate::error::Result;
use crate::foreign::Shared;
use crate::id::AgentId;
use crate::interrupt::Interrupting;
use crate::mailbox::DeliveryId;
use crate::middleware::ContextUpdate;
use crate::middleware::Layer;
use crate::middleware::Middleware;
use crate::middleware::ModelCall;
use crate::middleware::Spawn;
use crate::middleware::ToolCall;
use crate::policy::Policy;
use crate::provider::AgentUsage;
use crate::provider::ModelParams;
use crate::provider::Provider;
use crate::session::HistorySnapshot;
use crate::tool::DynTool;

/// What to spawn: a provider, a policy, instructions, tools, per-agent middleware, and model
/// params.
#[derive(Clone)]
pub struct Agent {
    pub(crate) provider: Shared<dyn Provider>,
    pub(crate) name: Option<String>,
    pub(crate) instructions: Option<String>,
    pub(crate) tools: Vec<Shared<dyn DynTool>>,
    pub(crate) spawn_mw: Vec<Layer<Spawn>>,
    pub(crate) model_mw: Vec<Layer<ModelCall>>,
    pub(crate) context_mw: Vec<Layer<ContextUpdate>>,
    pub(crate) tool_mw: Vec<Layer<ToolCall>>,
    pub(crate) policy: Shared<dyn Policy>,
    pub(crate) params: ModelParams,
    pub(crate) keep_parked_calls: bool,
}

impl Agent {
    /// An agent with no tools, no middleware, and default params.
    pub fn new(provider: Arc<dyn Provider>, policy: Arc<dyn Policy>) -> Self {
        Self {
            provider: Shared::new(provider),
            name: None,
            instructions: None,
            tools: Vec::new(),
            spawn_mw: Vec::new(),
            model_mw: Vec::new(),
            context_mw: Vec::new(),
            tool_mw: Vec::new(),
            policy: Shared::new(policy),
            params: ModelParams::default(),
            keep_parked_calls: false,
        }
    }

    /// Give the agent a name, journaled on its
    /// [`AgentSpawned`](crate::event::AgentSpawned) and read with
    /// [`Cx::agent_name`](crate::Cx::agent_name). Names need not be unique; agents are addressed by
    /// id. A resumed agent takes the name of the `Agent` it is resumed with.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Give the agent instructions, a system message. A spawn puts it at the head of the agent's
    /// history, as a [`Message::system`] journaled with the rest of the seed. A resume whose
    /// restored history does not start with this message replaces its leading system message
    /// with it, or inserts it when there is none, takes out the reasoning
    /// [bound](crate::without_bound_thinking) to what was there, and journals the result as a
    /// [`ContextCheckpoint`](crate::event::ContextCheckpoint) before the seed; while calls it left
    /// [parked](crate::Cx::parked) are open, that waits for the first
    /// [`Session::build_request`](crate::Session::build_request) after they are answered. An empty
    /// restored history has nothing to replace: they become its first message, as in a spawn, and
    /// the agent no longer [reads as interrupted](crate::Session::is_interrupted) if it did. An
    /// agent resumed without instructions keeps the history's own.
    pub fn instructions(mut self, text: impl Into<String>) -> Self {
        self.instructions = Some(text.into());
        self
    }

    /// Give the agent `tool`.
    pub fn tool(mut self, tool: Arc<dyn DynTool>) -> Self {
        self.tools.push(Shared::new(tool));
        self
    }

    /// Wrap this agent's spawn chain in `m`, inside the runtime's layers.
    pub fn layer_spawn(mut self, m: Arc<dyn Middleware<Spawn>>) -> Self {
        self.spawn_mw.push(Layer::new(m));
        self
    }

    /// Wrap this agent's model-call chain in `m`, inside the runtime's layers.
    pub fn layer_model(mut self, m: Arc<dyn Middleware<ModelCall>>) -> Self {
        self.model_mw.push(Layer::new(m));
        self
    }

    /// Wrap this agent's context chain in `m`, run by `Session::build_request`, inside the
    /// runtime's layers.
    pub fn layer_context(mut self, m: Arc<dyn Middleware<ContextUpdate>>) -> Self {
        self.context_mw.push(Layer::new(m));
        self
    }

    /// Wrap this agent's tool-call chain in `m`, inside the runtime's layers.
    pub fn layer_tool(mut self, m: Arc<dyn Middleware<ToolCall>>) -> Self {
        self.tool_mw.push(Layer::new(m));
        self
    }

    /// Replace the agent's model params.
    pub fn params(mut self, params: ModelParams) -> Self {
        self.params = params;
        self
    }

    /// Let the agent's tool calls park while they wait for something outside it
    /// ([`Cx::parked`](crate::Cx::parked)), and keep the calls that are parked open when a shutdown
    /// or the end of the process ends its run, or when its policy returns without having dispatched
    /// them. A cancel, an interrupt and a dropped [`dispatch`](crate::Session::dispatch) answer
    /// them `cancelled` like any other call, the last also when the policy returns right after
    /// it. A resume with an agent that keeps them leaves them open too, for its policy to
    /// dispatch again; one with an agent that does not answers them like any other call left
    /// unanswered. A call that runs again must park again before it acts; see
    /// [`Cx::parked`](crate::Cx::parked).
    ///
    /// The policy must start by dispatching the tool uses it finds unanswered
    /// ([`Session::unanswered_tool_uses`](crate::Session::unanswered_tool_uses)), as
    /// `harness_policies::Chat` does. A seed cannot be appended while they are open, so a resume
    /// that brings one fails with [`Error::InvalidSpawn`](crate::Error::InvalidSpawn).
    pub fn keep_parked_calls(mut self) -> Self {
        self.keep_parked_calls = true;
        self
    }
}

/// A spawned agent. Cheap to clone; clones control the same agent. Dropping every handle leaves
/// the agent running and reachable by its id; stop it with [`close_inbox`](Self::close_inbox) or
/// [`cancel`](Self::cancel).
#[derive(Clone)]
pub struct AgentHandle {
    driver: Arc<Driver>,
    facts: Arc<Facts>,
}

impl AgentHandle {
    pub(crate) fn new(driver: Arc<Driver>, facts: Arc<Facts>) -> Self {
        Self { driver, facts }
    }

    /// What stopped the agent, if anything did.
    pub(crate) fn stop_cause(&self) -> Option<CancelCause> {
        self.driver.stop_cause().map(Into::into)
    }

    /// The agent's id.
    pub fn id(&self) -> AgentId {
        self.driver.id
    }

    /// The agent's [`name`](Agent::name), if it has one.
    pub fn name(&self) -> Option<&str> {
        self.facts.name.as_deref()
    }

    /// Cancel the agent and its descendants. When this returns, each of them that was running has
    /// been told, and the [tokens](crate::Cx::cancel_token) of its [`Cx`](crate::Cx) and of its
    /// calls in progress are cancelled, whoever else was stopping it: this waits for the wakers
    /// that another is running to cancel them, so hold no lock here that such a waker takes. Only a
    /// waker that such a token wakes does not wait here for tokens that another is cancelling. An
    /// agent or a call that ends while another is stopping it may be gone by now, and its tokens
    /// are then left to that other.
    ///
    /// The cancel is durable once [`join`](Self::join) has returned anything but
    /// [`Error::Journal`](crate::Error::Journal) or
    /// [`Error::HeldElsewhere`](crate::Error::HeldElsewhere): the agent then reads as finished. It
    /// ends this run of the agent, and says nothing to the policy of one that is resumed later,
    /// which may go on with the work. To stop the work for good,
    /// [`interrupt`](Self::interrupt) it.
    pub fn cancel(&self) {
        self.driver.cancel();
    }

    /// Interrupt the agent's work in progress without ending the agent, with `note`, a message
    /// for the agent's history. What the agent does then is up to its policy.
    ///
    /// The work is told to stop before this returns. Await what it returns to learn what became of
    /// the work; dropping that takes nothing back.
    ///
    /// - [`Interrupt::Stopped`](crate::Interrupt::Stopped): the work has stopped for good. That
    ///   outlives the process.
    /// - [`Interrupt::AlreadyOver`](crate::Interrupt::AlreadyOver): there was no work to stop any
    ///   more.
    /// - An error: the stop is not known to hold. The agent ended first, with this error, which is
    ///   what [`join`](Self::join) fails with: [`Error::ShutDown`](crate::Error::ShutDown) or
    ///   [`Error::Cancelled`](crate::Error::Cancelled) for a stop that came before the interrupt
    ///   was journaled, [`Error::Journal`](crate::Error::Journal) if a write failed, or any other
    ///   the policy returned. If the agent is resumed, its work goes on, so interrupt it again
    ///   then. Only after a failed write may the journal hold the interrupt nevertheless.
    ///
    /// That takes as long as the work takes to stop: a call that must finish is waited for, and so
    /// is a policy that is busy with something other than a session call. So whatever the work
    /// itself waits for must not await it, such as the agent's policy, its middleware, or a call
    /// of its own that must finish: each would wait for the other.
    ///
    /// The work it interrupts is the agent's work since it last waited for input
    /// ([`Session::recv`](crate::Session::recv), or
    /// [`Cx::wait_for_delivery`](crate::Cx::wait_for_delivery) through its own `Cx`) or since a
    /// session call last failed with [`Error::Interrupted`](crate::Error::Interrupted), which may
    /// span several model replies ([`Cx::turn`](crate::Cx::turn) counts those). Interrupting
    /// cancels the model call, context update, and tool calls the session is running for the work,
    /// as a cancel would: tool uses without a result are answered with `cancelled` results, and a
    /// model call keeps the text it had streamed as a reply stopped
    /// [`StopReason::Interrupted`](crate::StopReason::Interrupted), appending nothing if it had
    /// streamed no text other than whitespace. The session call that was running then fails with
    /// `Error::Interrupted`; if none was, the next [`Session::call`](crate::Session::call),
    /// [`append_reply`](crate::Session::append_reply), [`sample`](crate::Session::sample),
    /// [`dispatch`](crate::Session::dispatch) of open tool uses, or
    /// [`build_request`](crate::Session::build_request) does, after answering any tool uses left
    /// unanswered. A wait for input that comes first drops the interrupt while the agent's inbox
    /// is open, and fails with `Error::Interrupted` while it is closed. Journal writes already
    /// started complete.
    ///
    /// Before anything fails with `Error::Interrupted`, the interrupt is journaled as an
    /// [`AgentInterrupted`](crate::event::AgentInterrupted) event, in one write after what the
    /// interrupt left and `note`, a user message, if it has one and is not empty. A resumed agent
    /// reads it with [`Session::is_interrupted`](crate::Session::is_interrupted), and core leaves
    /// it to the policy to heed that. If the process dies before that write, a resumed agent goes
    /// on as if it had not been interrupted. Once the work is interrupted, a further interrupt does
    /// nothing but wait for the first, whose answer it gets and whose note stays, until a session
    /// call has failed with the first or each that was to has been dropped. One after that is for
    /// the work that follows.
    ///
    /// Sub-agents that belong to an interrupted call are cancelled when it ends, and the call
    /// waits for them; ones that belong to the agent or are detached keep running.
    ///
    /// A call that must finish ([`Tool::must_finish`](crate::Tool::must_finish)) is not stopped,
    /// nor is one in a sub-agent that is cancelled so. The interrupt is journaled and reported once
    /// it has returned, after its result.
    ///
    /// Does nothing while the agent rests, or once it is cancelled or has finished, and its note is
    /// dropped then, as it is for an interrupt no session call reports, or whose write fails. A
    /// resting agent's work is over whatever its history ends with: if that is a message the model
    /// has yet to answer, as after a model call that failed, a resumed agent may call it again. The
    /// agent rests from when it waits for input until it takes a delivery or begins a session call.
    /// It also stops resting when its inbox closes while it waits, and when the policy drops its
    /// wait, or the last of several, before taking a delivery. An interrupt that comes after either
    /// is for whatever the policy does next: a session call reports it, and another wait for input
    /// drops it unless the inbox is closed.
    ///
    /// Fails with [`Error::Failed`](crate::Error::Failed), interrupting nothing, for a note that
    /// holds a tool use or a tool result, or nests more than 127 levels deep.
    pub fn interrupt(&self, note: Option<Content>) -> Interrupting {
        self.driver.interrupt(None, note)
    }

    /// Interrupt the work that serves `delivery`, as [`interrupt`](Self::interrupt) does with
    /// `note`. Work serves the deliveries the policy received since it last waited for input. If
    /// the agent has yet to receive the delivery, it is interrupted as soon as it does, before it
    /// does anything for it. If the work that served it has ended, or was interrupted already, this
    /// does nothing, so it never reaches work for a later delivery. What this returns waits until
    /// then for a delivery the agent has yet to receive.
    ///
    /// A policy that selects over a [`Session::step`](crate::Session::step) for the delivery and a
    /// wait for the next must poll the step first, as with `biased` in `tokio::select!`: a wait
    /// polled before the step begins ends the work on the delivery, and this then does nothing.
    ///
    /// Fails as `interrupt` does, and with [`Error::Failed`](crate::Error::Failed) when the
    /// agent's inbox accepted no such delivery in this run, as when `delivery` was sent to another
    /// agent, or before the agent was resumed.
    pub fn interrupt_delivery(&self, delivery: DeliveryId, note: Option<Content>) -> Interrupting {
        self.driver.interrupt(Some(delivery), note)
    }

    /// The agent's latest history.
    pub fn snapshot(&self) -> Arc<HistorySnapshot> {
        Arc::new(self.driver.snapshot())
    }

    /// What the agent's model calls have used since it was spawned or resumed: every call through
    /// its session that returned a reply, appended or sampled, once, every attempt that was
    /// [discarded](crate::event::ModelAttemptDiscarded), and every reply made elsewhere that
    /// [`append_reply`](crate::Session::append_reply) counts. Not its sub-agents' calls, which
    /// [`usage_with_descendants`](Self::usage_with_descendants) adds. Once [`join`](Self::join)
    /// has returned, the total.
    pub fn usage(&self) -> AgentUsage {
        self.facts.usage.own()
    }

    /// What the model calls of this agent and of every sub-agent spawned below it in this run
    /// have used, counted as [`usage`](Self::usage) counts: detached sub-agents included, since
    /// they keep their lineage, and helpers a middleware spawned, such as a summarizer, included.
    /// An agent that [`Harness::resume`](crate::Harness::resume) resumed counts toward no ancestor,
    /// as it runs under the runtime. A detached descendant still running after [`join`](Self::join)
    /// returns keeps adding to it.
    pub fn usage_with_descendants(&self) -> AgentUsage {
        self.facts.usage.with_descendants()
    }

    /// Close the agent's inbox, so it takes no more input: the agent still receives the
    /// deliveries already queued, then [`Session::recv`](crate::Session::recv) fails with
    /// [`Error::Closed`](crate::Error::Closed); what the
    /// agent does then is up to its policy. Further sends fail with
    /// [`Error::Unreachable`](crate::Error::Unreachable);
    /// replies to the agent's in-flight [`Cx::request`](crate::Cx::request)s still arrive. Closing
    /// it again does nothing. It returns at once: [`join`](Self::join) waits for the agent to
    /// finish, and [`Harness::shutdown`](crate::Harness::shutdown) before then cancels it.
    /// [`cancel`](Self::cancel) stops the agent at once.
    pub fn close_inbox(&self) {
        self.driver.close_inbox();
    }

    /// Wait for the agent to finish and return its policy's result. Every call, on this handle
    /// or a clone, returns the same result once the agent has finished. Fails with
    /// [`Error::AgentTaskFailed`](crate::Error::AgentTaskFailed) if the agent's task ended without
    /// a result, as when the Tokio runtime running it shut down.
    ///
    /// Cancel-safe: if this future is dropped, as when a timeout around it expires, the handle
    /// still works, so the caller can [`cancel`](Self::cancel) the agent or join again. Another
    /// task may cancel the agent through a clone while this one joins.
    ///
    /// Joining leaves the inbox open, so agents can keep messaging each other while they are
    /// joined. An agent whose policy runs until its inbox closes, such as one serving deliveries,
    /// finishes only after its inbox is closed or it is cancelled. An agent never finishes while
    /// its own policy, or a tool or middleware of its own, awaits its join.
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
        self.driver.finished().await
    }
}
