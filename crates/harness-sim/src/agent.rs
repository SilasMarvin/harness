//! The agents of a plan: their provider, tools, middleware and policies.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::Either;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Delivery;
use harness_core::Delta;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Json;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Result;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::ToolChoice;
use harness_core::ToolError;
use harness_core::ToolResult;
use harness_core::ToolSpec;
use harness_core::ToolUse;
use harness_core::ToolValue;
use harness_core::UnansweredCall;
use harness_core::Usage;
use harness_core::middleware::ContextUpdate;
use harness_core::middleware::ContextUpdateReq;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::middleware::Spawn;
use harness_core::middleware::SpawnReq;
use harness_core::text_content;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::Collaborative;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Service;
use harness_policies::StructuredOutput;
use harness_policies::Turns;
use harness_testing::PreservedThinking;
use serde_json::Value;
use serde_json::json;

use crate::act::Actor;
use crate::act::Halt;
use crate::act::OnDrop;
use crate::act::took;
use crate::plan::Act;
use crate::plan::AgentPlan;
use crate::plan::Call;
use crate::plan::Ending;
use crate::plan::Fault;
use crate::plan::Io;
use crate::plan::Micros;
use crate::plan::PolicyPlan;
use crate::plan::Reply;
use crate::plan::Seed;
use crate::plan::Stop;
use crate::policy::Moves;
use crate::policy::Watched;
use crate::rules;
use crate::sched::quiet;
use crate::world::What;
use crate::world::World;

/// The name that the start seen at `start` gives an agent labelled `label`, which the journal then
/// has: two starts of one agent at once can append the same otherwise.
fn started(label: &str, start: usize) -> String {
    format!("{label}@{start}")
}

/// The label in a name an agent was given, and where the start that gave it was seen.
pub fn start_of(name: &str) -> Option<(&str, usize)> {
    let (label, start) = name.split_once('@')?;
    Some((label, start.parse().ok()?))
}

/// The agent of entry `entry` of the plan, labelled `label`, for the start seen at `start`, with
/// instructions of version `instructions`.
pub fn agent(
    world: &Arc<World>,
    runtime: usize,
    entry: usize,
    label: &str,
    start: usize,
    instructions: Option<u8>,
) -> Agent {
    let plan = &world.plan.agents[entry];
    let provider = SimProvider { world: world.clone(), runtime, entry, label: label.into() };
    let provider: Arc<dyn Provider> = match plan.reasons {
        true => Arc::new(Reasoning {
            world: world.clone(),
            label: label.into(),
            inner: PreservedThinking::new(Arc::new(provider)),
        }),
        false => Arc::new(provider),
    };
    let inner = policy(world, runtime, plan, label);
    let dropped = plan.dropped.clone();
    let policy = Watched { world: world.clone(), runtime, inner, dropped, held: Mutex::default() };
    let layer = Arc::new(Layer { world: world.clone(), runtime, entry });
    let tool = |name, must_finish| {
        let dropped = OnDrop::alone(Actor::client(world.clone(), runtime), &plan.tools_dropped);
        let tool = SimTool::new(world.clone(), runtime, name);
        Arc::new(SimTool { must_finish, _dropped: Some(dropped), ..tool })
    };
    let mut agent = Agent::new(provider, Arc::new(policy))
        .name(started(label, start))
        .tool(tool("act", plan.must_finish.act))
        .tool(tool("finish", plan.must_finish.finish))
        .layer_spawn(Arc::new(FailsAs(plan.spawn_fails)))
        .layer_context(layer.clone())
        .layer_model(layer);
    if plan.keeps_parked {
        agent = agent.keep_parked_calls();
    }
    if let Some(version) = instructions {
        agent = agent.instructions(self::instructions(version).text());
    }
    agent
}

/// An agent for `layers`, which replace it, to start.
pub fn nobody(layers: Vec<Arc<dyn Middleware<Spawn>>>) -> Agent {
    let agent = Agent::new(Arc::new(Nobody), Arc::new(Nobody));
    layers.into_iter().fold(agent, Agent::layer_spawn)
}

struct Nobody;

impl Provider for Nobody {
    fn model(&self) -> &str {
        "nobody"
    }

    fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        unreachable!("it is never started")
    }
}

#[async_trait]
impl Policy for Nobody {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Nobody".into()
    }

    async fn run(&self, _: &mut harness_core::Session) -> Result<Arc<Message>> {
        unreachable!("it is never started")
    }
}

/// The system message of version `version`.
pub fn instructions(version: u8) -> Arc<Message> {
    Arc::new(Message::system(format!("instructions {version}")))
}

fn policy(world: &Arc<World>, runtime: usize, plan: &AgentPlan, label: &str) -> Arc<dyn Policy> {
    let at_once = NonZeroUsize::new(plan.tools_at_once).unwrap_or(NonZeroUsize::MIN);
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::MIN,
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: plan.max_turns.and_then(NonZeroU32::new),
        on_refused: OnRefused::Fail,
        max_tool_concurrency: at_once,
    };
    // Notes each delivery as the policy appends it, holding what it holds by default.
    let message = {
        let (world, label) = (world.clone(), label.to_string());
        move |delivery: &Delivery| {
            quiet(|| {
                if let Some(agent) = world.id(&label) {
                    took(&world, agent, delivery, None);
                }
                Message::new(Role::User, delivery.content().clone())
            })
        }
    };
    match &plan.policy {
        PolicyPlan::Chat => Arc::new(Chat::new(turns)),
        PolicyPlan::Structured => Arc::new(StructuredOutput::<u64>::described_by_prompt(
            turns,
            NonZeroU32::new(2).expect("2 is not 0"),
        )),
        PolicyPlan::Service { batch } => {
            let service = Service::new(Arc::new(Chat::new(turns))).delivery_message(message);
            Arc::new(if *batch { service.batch_deliveries() } else { service })
        }
        PolicyPlan::Collaborative { finish } => {
            let policy = Collaborative::new(turns).delivery_message(message);
            Arc::new(if *finish { policy.finish_on_tool("finish") } else { policy })
        }
        PolicyPlan::Moves(moves) => {
            let (world, moves, reasons) = (world.clone(), moves.clone(), plan.reasons);
            Arc::new(Moves { world, runtime, moves, at_once, reasons })
        }
    }
}

/// The messages an agent is spawned with.
pub fn seed(world: &World, seed: Seed) -> Vec<Arc<Message>> {
    let number = world.number();
    let user = || Message::user(format!("prompt {number}"));
    let call = |id: &str| {
        let call = ToolUse { id: id.into(), name: "act".into(), input: json!({}) };
        Message::new(Role::Assistant, vec![call.into()])
    };
    let result = |id: &str| {
        let content = text_content("seeded result");
        Message::tool_results(vec![ToolResult {
            id: id.into(),
            content,
            is_error: false,
            error_kind: None,
        }])
    };
    let messages = match seed {
        Seed::Prompt => vec![user()],
        Seed::Empty => vec![],
        Seed::Exchange => vec![user(), call("seeded"), result("seeded"), user()],
        Seed::OpenCall => vec![call("seeded"), user()],
        Seed::OrphanResult => vec![result("seeded"), user()],
        Seed::TooDeep => vec![deep_message()],
    };
    messages.into_iter().map(Arc::new).collect()
}

/// A user message that nests too deep to be kept.
pub fn deep_message() -> Message {
    Message::new(Role::User, vec![Json { value: rules::too_deep() }.into()])
}

struct SimProvider {
    world: Arc<World>,
    runtime: usize,
    entry: usize,
    label: String,
}

enum Piece {
    Wait(Micros),
    Event(ProviderEvent),
    Never,
}

impl SimProvider {
    /// What the model streams for its call number `number`, given what is wrong with it. Its text
    /// holds `answer`.
    fn pieces(&self, number: usize, answer: u64, fault: Option<Fault>) -> Vec<Piece> {
        let plan = &self.world.plan.agents[self.entry];
        let reply = plan.replies.get(number).cloned().unwrap_or_default();
        let mut pieces = Vec::new();
        if let Some(Fault::Error) = fault {
            pieces.push(Piece::Event(ProviderEvent::Error(ProviderError::transport("sim: down"))));
            return pieces;
        }
        let used = Usage { input_tokens: answer, ..Usage::default() };
        pieces.push(Piece::Event(ProviderEvent::Usage(used)));
        for delta in 0..reply.deltas {
            pieces.push(Piece::Wait(reply.wait));
            let text = format!("{answer}.{delta} ");
            pieces.push(Piece::Event(ProviderEvent::Delta(Delta::Text(text))));
        }
        pieces.push(Piece::Wait(reply.wait));
        match fault {
            Some(Fault::CutOff) => {
                let error = ProviderError::stream("sim: cut off");
                pieces.push(Piece::Event(ProviderEvent::Error(error)));
                return pieces;
            }
            Some(Fault::LeftOpen) => {
                let error = ProviderError::stream("sim: cut off");
                pieces.push(Piece::Event(ProviderEvent::Error(error)));
                pieces.push(Piece::Never);
                return pieces;
            }
            Some(Fault::NoReply) => return pieces,
            Some(Fault::Hang) => {
                pieces.push(Piece::Never);
                return pieces;
            }
            _ => {}
        }
        let id = |i| match fault {
            Some(Fault::SameIds) => format!("t{number}"),
            _ if plan.ids_per_reply => format!("t{i}"),
            _ => format!("t{number}.{i}"),
        };
        let (mut content, stop, usage) = answered(&reply, answer, id);
        if let Some(Fault::TooDeep) = fault {
            let input = rules::too_deep();
            content.push(ToolUse { id: "deep".into(), name: "act".into(), input }.into());
        }
        pieces.push(Piece::Event(ProviderEvent::Done { content, stop, usage }));
        pieces
    }
}

/// What a model answers with `reply`: its content, why it stopped and what it used. The text and
/// the usage hold `number`, and the tool uses the ids that `id` gives them.
pub fn answered(
    reply: &Reply,
    number: u64,
    id: impl Fn(usize) -> String,
) -> (Content, StopReason, Usage) {
    let text = match reply.stop {
        Stop::Unusable => format!("not a number: {number}"),
        _ => number.to_string(),
    };
    let mut content = text_content(text);
    for (i, call) in reply.calls.iter().enumerate() {
        let input = serde_json::to_value(call).expect("a call is JSON");
        content.push(ToolUse { id: id(i), name: call.tool.name().into(), input }.into());
    }
    let stop = match reply.stop {
        Stop::MaxTokens => StopReason::MaxTokens,
        Stop::Pause => StopReason::Pause,
        Stop::Refusal => StopReason::Refusal,
        Stop::Usual | Stop::Unusable if !reply.calls.is_empty() => StopReason::ToolUse,
        Stop::Usual | Stop::Unusable => StopReason::EndTurn,
    };
    let usage = Usage { input_tokens: number, output_tokens: 1, ..Usage::default() };
    (content, stop, usage)
}

/// Signs reasoning, and notes when it refuses some.
struct Reasoning {
    world: Arc<World>,
    label: String,
    inner: PreservedThinking,
}

impl Provider for Reasoning {
    fn model(&self) -> &str {
        self.inner.model()
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let (world, agent) = (self.world.clone(), self.world.id(&self.label));
        let events = quiet(|| self.inner.complete(request));
        let events = events.inspect(move |event| {
            if let (Some(agent), ProviderEvent::Error(error)) = (agent, event)
                && error.kind == ProviderErrorKind::InvalidRequest
            {
                world.saw(What::RefusedReasoning { agent, why: error.message.clone() });
            }
        });
        events.boxed()
    }
}

/// The names of the tools that `request` lets the model call.
pub fn offered(request: &ModelRequest) -> Vec<String> {
    let names = request.tools.iter().map(|tool| tool.name.clone());
    match &request.params.tool_choice {
        ToolChoice::None => Vec::new(),
        ToolChoice::Named(name) => names.filter(|tool| tool == name).collect(),
        _ => names.collect(),
    }
}

impl Provider for SimProvider {
    fn model(&self) -> &str {
        "sim"
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let this = Self { world: self.world.clone(), label: self.label.clone(), ..*self };
        let stream = async move {
            let world = this.world.clone();
            let (agent, answer) = (world.id(&this.label), world.number());
            if let Some(agent) = agent {
                let tools = offered(&request);
                world.saw(What::ModelCall { agent, answer, messages: request.messages, tools });
            }
            let number = world.with(|w| w.model_call(&this.label));
            let fault = world.start(Io::Reply, this.runtime, &this.label, agent).await;
            let pieces = quiet(|| this.pieces(number, answer, fault));
            let end = async move {
                this.world.end(fault, this.runtime, agent).await;
                None
            };
            let events = futures::stream::iter(pieces).then(move |piece| {
                let world = world.clone();
                async move {
                    match piece {
                        Piece::Wait(micros) => {
                            world.wait(micros).await;
                            None
                        }
                        Piece::Event(event) => {
                            if let (Some(agent), ProviderEvent::Delta(Delta::Text(text))) =
                                (agent, &event)
                            {
                                world.saw(What::Streamed { agent, text: text.clone() });
                            }
                            if let (Some(agent), ProviderEvent::Error(_)) = (agent, &event) {
                                world.saw(What::StreamFailed { agent });
                            }
                            Some(event)
                        }
                        Piece::Never => std::future::pending().await,
                    }
                }
            });
            events.chain(futures::stream::once(end)).filter_map(std::future::ready)
        };
        futures::stream::once(stream).flatten().boxed()
    }
}

/// An agent's context and model middleware.
struct Layer {
    world: Arc<World>,
    runtime: usize,
    entry: usize,
}

impl Layer {
    async fn act(&self, acts: &[Act], cx: &Cx, call: &LayerCall<'_>) -> Result<()> {
        let actor = Actor::holding(self.world.clone(), self.runtime, cx.clone());
        let actor = Actor { call: Some(call.number), ..actor };
        actor.all(acts).await.map_err(|halt| match halt {
            Halt::Failed => Error::Failed("sim: middleware failed".into()),
            Halt::With(error) => error,
        })
    }

    fn call(&self, agent: AgentId) -> LayerCall<'_> {
        let number = self.world.number();
        self.world.saw(What::LayerStarted { agent, call: number });
        LayerCall { world: &self.world, number, returned: false }
    }
}

/// Notes how a call of a [`Layer`] ended.
struct LayerCall<'a> {
    world: &'a World,
    number: u64,
    returned: bool,
}

impl LayerCall<'_> {
    fn returns<T>(mut self, result: T) -> T {
        self.returned = true;
        result
    }
}

impl Drop for LayerCall<'_> {
    fn drop(&mut self) {
        let returned = self.returned || std::thread::panicking();
        self.world.saw(What::LayerEnded { call: self.number, returned });
    }
}

#[async_trait]
impl Middleware<ContextUpdate> for Layer {
    async fn handle(
        &self,
        input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        let plan = &self.world.plan.agents[self.entry];
        let agent = input.cx.agent_id();
        self.world.saw(What::ContextUpdate { agent });
        let call = self.call(agent);
        let update = async {
            self.act(&plan.in_context, &input.cx, &call).await?;
            let history = next.run(input).await?;
            Ok(match plan.compact_over {
                Some(most) if history.len() > most => rules::compact(&history).unwrap_or(history),
                _ => history,
            })
        };
        let result = update.await;
        call.returns(result)
    }
}

#[async_trait]
impl Middleware<ModelCall> for Layer {
    async fn handle(&self, input: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let (world, runtime) = (&self.world, self.runtime);
        let agent = input.cx.agent_id();
        let call = self.call(agent);
        let model_call = async {
            self.act(&world.plan.agents[self.entry].in_model, &input.cx, &call).await?;
            let fault = world.start(Io::Model, runtime, &world.name(agent), Some(agent)).await;
            let mut outcome = next.run(input).await?;
            if let Some(Fault::OtherRole) = fault {
                let content = outcome.message.content.clone();
                outcome.message = Arc::new(Message::new(Role::User, content));
            }
            world.end(fault, runtime, Some(agent)).await;
            Ok(outcome)
        };
        let result = model_call.await;
        call.returns(result)
    }
}

/// Fails a spawn with the error of another agent.
struct FailsAs(Option<Ending>);

#[async_trait]
impl Middleware<Spawn> for FailsAs {
    async fn handle(&self, input: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        match self.0 {
            Some(ending) => Err(ending.error()),
            None => next.run(input).await,
        }
    }
}

/// Notes how many agents a spawn is told are live.
pub struct Counting {
    pub world: Arc<World>,
    pub runtime: usize,
}

#[async_trait]
impl Middleware<Spawn> for Counting {
    async fn handle(&self, input: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        let (runtime, live) = (self.runtime, input.live_agent_count());
        self.world.saw(What::Counted { runtime, live });
        next.run(input).await
    }
}

/// A tool whose input is the acts to do.
pub struct SimTool {
    world: Arc<World>,
    runtime: usize,
    name: &'static str,
    /// See [`Actor::apart`]: a call through `Cx::invoke_tool` runs on its caller's task.
    apart: bool,
    must_finish: bool,
    _dropped: Option<OnDrop>,
}

impl SimTool {
    pub fn new(world: Arc<World>, runtime: usize, name: &'static str) -> Self {
        Self { world, runtime, name, apart: false, must_finish: false, _dropped: None }
    }

    /// The same tool, for calls that whoever makes them makes `apart` or not.
    pub fn apart(self, apart: bool) -> Self {
        Self { apart, ..self }
    }

    /// The same tool, whose calls must finish or not.
    pub fn must_finish(self, must_finish: bool) -> Self {
        Self { must_finish, ..self }
    }
}

/// Notes how a call of a tool ended.
struct Calling<'a> {
    world: &'a World,
    agent: AgentId,
    call: u64,
    cx: Cx,
    result: Option<Result<String, String>>,
}

impl Drop for Calling<'_> {
    fn drop(&mut self) {
        let (agent, call) = (self.agent, self.call);
        let panicked = std::thread::panicking().then(|| Err("panicked".to_string()));
        let result = self.result.take().or(panicked);
        let stopped = quiet(|| self.cx.cancel_token().is_cancelled());
        self.world.saw(What::ToolEnded { agent, call, result, stopped });
    }
}

#[async_trait]
impl DynTool for SimTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "Does the acts in its input.".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    fn must_finish(&self) -> bool {
        self.must_finish
    }

    async fn invoke(&self, input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let (world, runtime) = (&self.world, self.runtime);
        let agent = cx.agent_id();
        let call = world.number();
        let tool_use = cx.tool_use_id().map(str::to_string);
        let invoked = cx.tool_depth() > 0 || tool_use.is_none();
        let given = Arc::new(input.clone());
        let must_finish = self.must_finish;
        world.saw(What::ToolStarted { agent, call, tool_use, invoked, must_finish, input: given });
        let mut calling = Calling { world, agent, call, cx: cx.clone(), result: None };
        let fault = world.start(Io::Tool, runtime, &world.name(agent), Some(agent)).await;
        let acts = serde_json::from_value::<Call>(input).unwrap_or_default().acts;
        let actor = Actor::holding(world.clone(), runtime, cx);
        let actor = Actor { call: Some(call), apart: self.apart, ..actor };
        let done = match fault {
            Some(Fault::Panic) => panic!("sim: the tool panicked"),
            Some(Fault::Hang) => std::future::pending().await,
            Some(Fault::Error) => false,
            _ => match actor.all(&acts).await {
                Ok(()) => true,
                Err(Halt::With(Error::Failed(_)) | Halt::Failed) => false,
                Err(Halt::With(error)) => {
                    let error = ToolError::from(error);
                    calling.result = Some(Err(error.to_string()));
                    return Err(error);
                }
            },
        };
        world.end(fault, runtime, Some(agent)).await;
        if let Some(Fault::TooDeep) = fault {
            calling.result = Some(Err("the tool's result nests more than 127 levels deep".into()));
            return Ok(ToolValue::Json(rules::too_deep()));
        }
        let text = format!("result {call}");
        if done {
            calling.result = Some(Ok(text.clone()));
            Ok(ToolValue::text(text))
        } else {
            calling.result = Some(Err(text.clone()));
            Err(ToolError::message(text))
        }
    }

    async fn recover(&self, call: UnansweredCall) -> Option<Result<ToolValue, ToolError>> {
        let world = &self.world;
        let agent = call.agent();
        world.saw(What::Recovering { agent });
        let fault = world.start(Io::Recover, self.runtime, &world.name(agent), Some(agent)).await;
        match fault {
            Some(Fault::Panic) => panic!("sim: the tool panicked while recovering"),
            Some(Fault::Hang) => std::future::pending().await,
            _ => {}
        }
        world.end(fault, self.runtime, Some(agent)).await;
        world.saw(What::Recovered { agent });
        let input = call.tool_use().input.clone();
        let recovers = serde_json::from_value::<Call>(input).is_ok_and(|call| call.recovers);
        recovers.then(|| Ok(ToolValue::text("recovered")))
    }
}

/// A user message holding `text`, as the simulator's own policies append.
pub fn user(text: String) -> Message {
    Message::new(Role::User, vec![Block::text(text)])
}

/// The first of `future` and `patience`, `None` if the latter.
pub async fn race<T>(
    future: impl std::future::Future<Output = T>,
    patience: impl std::future::Future<Output = ()>,
) -> Option<T> {
    match futures::future::select(Box::pin(future), Box::pin(patience)).await {
        Either::Left((output, _)) => Some(output),
        Either::Right(((), _)) => None,
    }
}
