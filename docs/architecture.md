# How Harness works

A picture-first tour for people new to the codebase. [`spec.md`](./spec.md) is the authority on what the library promises; this page shows how the pieces fit. The diagrams are Mermaid and render on GitHub.

## Vocabulary

| Term | What it is |
|---|---|
| `Harness` | The runtime. Spawns agents and owns the journal, event subscriptions, message routing, and runtime-wide middleware. Everything runs in one process. `live_agents` lists the agents running in it, with their name, lineage, lifetime and whether each waits for input. |
| `Agent` | A recipe for an agent: a provider, a policy, tools, per-agent middleware, and model params. Spawning it starts a running agent with an id. |
| `Policy` | The agent's control loop. It decides when to call the model, when to run tools, when to wait for messages, and when it is done. |
| `Session` | What a policy drives: the agent's history, its model and tool chains, and its inbox. |
| `Cx` | The agent's view of the runtime: its id, lineage, cancel token, messaging, custom events, and spawning of sub-agents. The policy holds the agent's own (`Session::cx`), and each tool call, model call and context update is handed one of its own. |
| `Provider` | A model API (Anthropic, OpenAI, or a scripted test provider). |
| `Tool` | Something the model can call, over Rust types: its input and output schemas are derived from them. A call returns a `ToolValue` (JSON, a content block such as an image, or a list of them), which the model sees as content and a program as JSON; a failed call returns one too, as a `ToolError`. |
| `DynTool` | A tool over JSON values, which agents hold; every `Tool` is one. Implemented directly by tools whose schemas are known only at run time, such as a remote tool. |
| Middleware | A layer around one of four operations: spawning an agent, updating its context before a model call, calling the model, or calling a tool. |
| `Journal` | Durable storage of each agent's durable events: its spawn, every message in its history, every model call that returned, its interrupts, custom events, and its finish. Agents are resumed from it. `harness-journal-jsonl` keeps one file, which one runtime holds at a time. `harness-journal-sqlite` keeps one database that several runtimes can append to, each agent in one runtime at a time, and that [consumers](./journal-consumers.md) can follow. |
| `Endpoint`, `InboxReservation` | An `Endpoint` is an inbox with an id but no agent, for code such as `main` to message agents. A `InboxReservation` reserves an inbox and its id for an agent not yet spawned. |
| `Events` | A subscription to the events emitted after it was made (for logging, UIs, metrics), from `Harness::subscribe`. Can never slow an agent down; one that falls behind misses events and is told how many. |

## The big picture

Core (`harness-core`) is mechanism only: it installs no provider, tool, policy, middleware, or journal. Your program picks those, from the reference crates or its own code, and plugs them in.

```mermaid
flowchart LR
    user["Your program"]

    subgraph harness["Harness (the runtime, harness-core)"]
        direction TB
        spawn["Spawn chain<br/>(middleware)"]
        agents["Running agents<br/>(each: a Policy driving a Session)"]
        chains["Model and tool chains<br/>(middleware)"]
        writer["Per-agent writer"]
        bus["Event bus"]
        spawn -- "starts" --> agents
        agents --> chains
        agents -- "durable events" --> writer
        writer -- "2. emit" --> bus
        agents -. "telemetry" .-> bus
        agents -- "messages, by agent id" --> agents
    end

    provider["Model APIs<br/>harness-anthropic, harness-openai"]
    tools["Tools<br/>harness-tools or your own"]
    journal[("Journal<br/>harness-journal-jsonl,<br/>harness-journal-sqlite, or your own")]
    subscribers["Subscribers<br/>logs, UI, metrics"]

    user -- "spawn(agent)" --> spawn
    user -- "send, join, cancel" --> agents
    chains -- "model calls" --> provider
    chains -- "tool calls" --> tools
    writer -- "1. journal, wait<br/>until durable" --> journal
    journal -. "history, when you<br/>resume(id, agent)" .-> spawn
    bus -- "never blocks agents" --> subscribers
```

What each connection promises:

- **Journal.** Your program passes the journal to `Harness::builder`; `NoopJournal` keeps nothing, so nothing can be resumed. Each durable event is journaled before it is emitted, and a message is journaled before the agent takes its next step. A failed write fails the agent. A journaled event whose tag this build does not know loads as `Event::Unknown` and saves back unchanged. Resuming is explicit: after a crash or shutdown, your program starts the agent again with `Harness::resume(id, agent)`, and the runtime rebuilds its history from the journal.
- **Subscriptions.** `Harness::subscribe(capacity)` returns an `Events`, which receives every event emitted after it was created through a queue of that capacity. Each is an `Arc<Event>`, an enum with one variant per kind of event. A slow subscriber misses events, telemetry before durable events, and is told how many it missed; the agent never waits for it. Every subscription ends once `shutdown` has emitted the last event; shutdown does not wait for subscribers to handle them.
- **Messages.** Agents reach each other by id, in memory. Harness runs in a single process; agents in other processes are out of scope.

## Crates

```mermaid
flowchart LR
    examples["examples/*, showcase/*"]

    subgraph reference["Reference crates (optional; use only core's public API)"]
        direction TB
        providers["harness-anthropic, harness-openai<br/>Providers"]
        policies["harness-policies<br/>Chat, StructuredOutput,<br/>Service, Collaborative"]
        tools["harness-tools<br/>read_file, write_file, edit, bash, TaskTool"]
        codemode["harness-codemode<br/>CodeTool: model-written JavaScript over tools"]
        skills["harness-skills<br/>skill descriptions and read_skill"]
        mw["harness-middleware<br/>Budget, TurnLimit, Retry, Summarize,<br/>LowerBlocks, SchemaValidation"]
        journals["harness-journal-jsonl, harness-journal-sqlite<br/>Journals"]
    end

    testing["harness-testing<br/>scripted provider, memory journal,<br/>test tools and helpers"]
    core["harness-core<br/>runtime, traits, guarantees"]

    examples --> reference
    reference --> core
    testing --> core
```

## Inside one agent

A running agent is a task that runs its policy. The runtime owns the agent's `Session`, and the policy drives it: `build_request` builds a request for the history, `step` sends it to the model and runs the tools the reply asked for, `push` appends a message, and `recv` reads the inbox. `step` is `call`, which goes to the model, then `dispatch`, which runs the tools; a policy calls the two itself when it needs to look at the reply before its tools run. `sample` calls the model without appending the reply. Tools and policies reach the rest of the system through `Cx`.

```mermaid
flowchart LR
    subgraph agent["A running agent (one task)"]
        direction TB
        policy["Policy"]
        session["Session<br/>(history)"]
        cx["Cx<br/>(used by the policy and tools)"]
        writer["Writer<br/>(one per agent)"]
        inbox["Inbox<br/>(messages from other agents)"]
        policy -- "drives" --> session
        inbox -- "recv()" --> session
        session -- "every appended message:<br/>replies, tool results, push()" --> writer
        cx -- "record()" --> writer
    end

    subgraph chains["Middleware chains"]
        direction TB
        subgraph contextchain["Context (before each model call)"]
            direction LR
            c1["runtime<br/>layers"] --> c2["agent<br/>layers"] --> ct["terminal"]
        end
        subgraph modelchain["Model call"]
            direction LR
            m1["runtime<br/>layers"] --> m2["agent<br/>layers"] --> mt["terminal"]
        end
        subgraph toolchain["Tool call (one per tool use, concurrent)"]
            direction LR
            t1["runtime<br/>layers"] --> t2["agent<br/>layers"] --> tt["terminal"]
        end
        subgraph spawnchain["Spawn (of the new sub-agent)"]
            direction LR
            s1["runtime<br/>layers"] --> s2["sub-agent's<br/>layers"] --> st["terminal"]
        end
    end

    provider["Provider"]
    tool["Tool"]
    journal[("Journal")]
    bus["Event bus → subscriptions"]
    peers["Other agents' inboxes"]

    session -- "build_request()" --> c1
    session -- "step(): call()" --> m1
    mt --> provider
    session -- "step(): dispatch()" --> t1
    tt --> tool
    cx -- "cx.spawn()" --> s1
    writer -- "1. append, wait<br/>until durable" --> journal
    writer -- "2. emit" --> bus
    session -. "telemetry: model-call and<br/>tool-call markers" .-> bus
    mt -. "telemetry: deltas" .-> bus
    cx -- "cx.send(), request(), reply()" --> peers
```

- **Middleware chains.** Every spawn, context update, model call, and tool call goes through its chain.
- **Writer.** Every durable event goes through the agent's single writer, one at a time: spawn, every appended message, every completed model call (a reply's in the same append as the reply), interrupts, custom events from `Cx::record`, and finish. That is why the journal and every subscription see an agent's events in the same order.
- **Messages and telemetry.** Messages go straight to the recipient's inbox. Telemetry goes straight to the event bus, best-effort and never journaled.

## One prompt, step by step

This is the `Chat` policy handling one prompt where the model uses one tool and then answers.

```mermaid
sequenceDiagram
    autonumber
    participant U as Your program
    participant SC as Spawn chain
    participant P as Agent task (Policy: Chat)
    participant S as Session
    participant MC as Model chain
    participant TC as Tool chain
    participant J as Journal
    participant O as Subscriptions

    U->>SC: harness.spawn(agent).prompt("...").execute()
    Note over SC: spawn middleware, then the terminal,<br/>which does the next three steps
    SC->>J: AgentSpawned + prompt message
    SC-->>O: same events
    SC->>P: start run(session) on its own task
    SC-->>U: AgentHandle

    P->>S: step()
    S->>MC: call(request)
    MC-->>S: assistant reply with a tool use
    S->>J: MessageAppended(reply)
    S->>TC: dispatch(tool use)
    TC-->>S: tool result
    S->>J: MessageAppended(tool results)

    P->>S: step()
    S->>MC: call(request with the tool result)
    MC-->>S: final assistant reply (end turn)
    S->>J: MessageAppended(reply)
    Note over P: the policy returns the reply
    P->>J: AgentFinished(reply)
    U->>P: handle.join()
    P-->>U: reply
```

Every journal write here finishes before the agent moves on, and each is emitted to subscriptions right after it is journaled; the diagram shows that only for the first. Because the spawn terminal journals and starts the agent, code in a spawn middleware that runs after `next` sees an agent that is already live.

## Where middleware is applied

There are four chains. Each is built from runtime-wide layers (`HarnessBuilder::layer_*`) followed by the agent's own layers (`Agent::layer_*`), ending in a terminal that core owns. Earlier layers run outside later ones, and runtime layers run outside agent layers.

```mermaid
flowchart LR
    caller(["caller"]) --> r1["runtime layer 1"] --> r2["runtime layer 2"] --> a1["agent layer 1"] --> a2["agent layer 2"] --> term["terminal<br/>(core)"]
    term -. "result flows back out<br/>through each layer" .-> caller
```

A middleware receives the operation's input and a `Next`. It can rewrite the input and call `next`, answer without calling `next` (a cache hit, a refused tool call), or rewrite the result on the way out. Model and tool middleware can also call `next` more than once, to retry.

| Chain | Runs when | Input | Terminal does | Reference middleware |
|---|---|---|---|---|
| Spawn | `Harness::spawn` or `Cx::spawn` executes | `SpawnReq`: the agent, lineage, live-agent count | Journals `AgentSpawned`, starts the policy task | `Budget` (depth and live-agent limits) |
| Model call | `Session::call` (and so `step`) | `ModelCallReq`: request, provider, `Cx` | Streams the request through the provider, to the provider's model | `Budget` (tokens), `TurnLimit`, `Retry`, `LowerBlocks` |
| Context | `Session::build_request`, before each model step | `ContextUpdateReq`: the history, `Cx` | Returns the history unchanged; the session checkpoints a changed result | `Summarize` |
| Tool call | `Session::dispatch`, once per tool use, and `Cx::invoke_tool`; each sends `ToolCallStarted` and `ToolCallCompleted` with the call's origin | `ToolCallReq`: tool name, input, the tools it may name, `Cx` | Looks the tool up and calls it | `SchemaValidation` |

Middleware sits in front of the journal, not behind it:

- **Results are journaled.** The session journals what the chain returns. A model middleware that rewrites the reply changes what is persisted, and the tool results journaled are the ones the tool chain returned.
- **Requests are not.** A rewritten request, such as one `TurnLimit::warn_within` extended or `LowerBlocks` rewrote, is sent to the model but never journaled; the agent's history is unchanged.
- **The policy's request binds the tools.** `dispatch` runs a reply's tool uses against the agent's tools that the policy's request offered (its `tools`, narrowed by `tool_choice`), so a policy narrows what the model may call by narrowing the request. A model middleware that removes a tool from the request only stops offering it; to forbid a tool, refuse its calls in tool middleware.
- **Deltas are the raw stream.** Text, thinking and tool-input deltas are what the provider streams: the model terminal emits them as they arrive, before any model middleware sees the reply. A middleware that rewrites the reply changes what is appended, not what was streamed, and after a retry the earlier attempt's deltas are void (a new `ModelAttemptStarted` says so). The reply's `MessageAppended` is authoritative. An interrupted call's cut-off reply is built from the latest attempt's text deltas, and no model middleware sees it.

A gate, such as an approval step or a confinement rule, is a tool middleware that returns an error instead of calling `next`. The model sees the error as the tool's result:

```rust
struct NoBash;

#[async_trait]
impl Middleware<ToolCall> for NoBash {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        if req.name == "bash" {
            return Err(ToolError::message("bash is not allowed here"));
        }
        next.run(req).await
    }
}
```

The spawn chain belongs to the agent being spawned: it is the runtime's spawn layers followed by that new agent's own spawn layers. An agent's spawn layers do not wrap the sub-agents it spawns.

A spawn middleware may add layers to the agent it spawns, as in `req.agent = req.agent.layer_model(m)`. Those layers run innermost, inside the runtime's layers and the agent's own, in the order they were added. A runtime-wide layer that must see what every other layer did, such as a redaction or a cache behind request-rewriting layers, is installed this way; `SpawnReq::agent` documents the ordering.

Wiring it up:

```rust
let budget = Arc::new(Budget::new().max_depth(3).max_total_tokens(500_000, 0)); // nothing spent yet

let harness = Harness::builder(journal)    // durable history
    .layer_spawn(budget.clone())            // every spawn in this runtime
    .layer_model(budget)                    // every model call in this runtime
    .build();
let events = harness.subscribe(NonZeroUsize::new(1024).unwrap()); // every event from now on

let chat = Chat::new(Turns {
    on_max_tokens: OnMaxTokens::Fail,                       // a cut-off reply fails the agent
    max_turns: NonZeroU32::new(32),                         // at most 32 model calls per prompt
    max_tool_concurrency: NonZeroUsize::new(16).unwrap(),   // up to 16 tool calls at once
});
let agent = Agent::new(provider, Arc::new(chat))
    .tool(Arc::new(ReadFileTool::new(std::env::current_dir()?, ReadFileOptions::default())?))
    .layer_model(Arc::new(TurnLimit::new(16)))              // only this agent's model calls
    .layer_tool(Arc::new(NoBash));                          // only this agent's tool calls

let handle = harness.spawn(agent).prompt("...").execute().await?;
let reply = handle.join().await?;
```

## Agents spawning agents

A tool or policy can spawn a sub-agent with `Cx::spawn`, as the reference `TaskTool` does. The sub-agent runs through the spawn chain (the runtime's layers, then its own), records its parent in its lineage, and gets a cancel token derived from its parent's. Cancelling an agent therefore cancels its whole subtree at once, detached sub-agents aside, and so does an agent finishing: only a detached sub-agent outlives its parent. Every `Cx::spawn` names the sub-agent's `Lifetime`. `Lifetime::Call` ties it to the tool call, model call or context update whose `Cx` spawned it: it is cancelled when the call ends, and the call's result waits for it. A policy, whose own `Cx` belongs to no call, and a tool that starts a helper the agent keeps working with, spawn with `Lifetime::Agent`, so the sub-agent belongs to the agent. A tool that starts background work spawns with `Lifetime::Detached`: the sub-agent keeps its lineage, and the tool use that spawned it, but runs under the runtime. The lineage is journaled, so a sub-agent resumed after a restart keeps its depth and depth limits still apply, and so is the lifetime, as `AgentSpawned::lifetime`. A resume starts from `Harness`, under the runtime rather than the parent, so cancelling the parent no longer reaches it, and its `AgentSpawned` reports `Lifetime::Detached`, as a root agent's does.

```mermaid
flowchart LR
    cancel(["handle.cancel()"])
    root["root agent<br/>depth 1"]
    sub["sub-agent<br/>depth 2<br/>lineage = [root]"]
    subsub["sub-sub-agent<br/>depth 3<br/>lineage = [sub, root]"]

    cancel -. "cancels root, and<br/>through the tokens,<br/>everything below" .-> root
    root -- "task tool: cx.spawn(agent, Lifetime::Call)<br/>child of root's token" --> sub
    sub -- "cx.spawn(agent, lifetime)<br/>child of sub's token" --> subsub
```

After a cancel, the history is still valid model input: any tool use that was running gets a `cancelled` result. Shutdown also stops agents but is not a cancel: an agent stopped by `Harness::shutdown` finishes with `ShutDown` instead of `Cancelled`, its running tool uses get an `unknown outcome` result, and that difference is journaled. A sub-agent stopped because its parent finished reports `CancelCause::ParentFinished` as its cancel cause and finishes with `Cancelled`.

## Talking between agents

Agents address each other by `AgentId`: `send`, `request`, `close_inbox`, `cancel`, and `interrupt` take the recipient's id. Code outside any agent, such as `main`, takes part through an `Endpoint` from `Harness::endpoint`: an inbox with an id but no policy, which can receive, send, request, reply, close, cancel, and interrupt. `Harness::shutdown` closes every endpoint's inbox once the agents have stopped, so `Endpoint::recv` returns what they sent and then fails with `Closed`.

- **`send`** is fire-and-forget. The message lands in the recipient's inbox. One still queued there when the recipient finishes is discarded, and subscribers see a `DeliveryDropped` event for it.
- **`request`** waits for the recipient to call `reply`. The reply goes straight back to the waiting call without entering the requester's inbox. Every request states a timeout. It fails with `ErrorReply` holding the recipient's error if the recipient answers with `reply_error`, `NoReply` if the recipient stops without replying, and `TimedOut` when the timeout expires; a reply that arrives after that is refused, and the replier is told with `RequestWithdrawn`. A request an agent makes that would close a cycle of agents each waiting on a request to the next fails at once with `RequestCycle`; that error's documentation says which requests count as waits, and the others fall back to their timeouts.
- **`close_inbox`** closes the recipient's inbox: it takes no more input. What is already queued is still received and handled, then receiving fails with `Closed`, and later sends fail. `Service` ends once it has served what was queued; `Collaborative` ends at the first drain after the model has replied to what was queued. To finish an inbox-driven agent now, close its inbox, then interrupt it: `Service` and `Collaborative` end when an interrupt lands while their inbox is closed, without handling what is still queued. Interrupting first lets them take queued input before they see the close. `AgentHandle::cancel` is the immediate stop. Closing an inbox that is already closed succeeds; closing an id where nothing is registered fails with `Unreachable`. `AgentHandle::close_inbox` does the same for the agent it holds.
- **`cancel`** cancels the agent at that id and its descendants, as `AgentHandle::cancel` does; an agent cancels itself with `cx.cancel(cx.agent_id())`. Cancelling an id where no agent is running, an endpoint's included, fails with `Unreachable`.
- **`interrupt`** interrupts the agent's work in progress without ending the agent. The work it interrupts is everything the agent has done since it last waited for input (`Session::recv`, `Cx::wait_for_delivery`), which may span several model replies, so an interrupt while the agent waits with its inbox open does nothing. The model call, context update, and tool calls the session is running for that work are cancelled as a cancel would: tool uses without a result get `cancelled` results, and a model call keeps the text it had streamed as a reply stopped `Interrupted`, unless that text is empty or only whitespace. The session call that was running fails with `Interrupted`, or, between calls, the next one does; a wait for input that comes first drops the interrupt while the inbox is open, and fails with `Interrupted` without taking a delivery while it is closed. `call`, `dispatch` and `build_request` journal the interrupt they report before they return: what it left in the history, then the interrupt's note, a user message, if it carries one, then an `AgentInterrupted` event, all in one append. `sample` cannot append, and the waits journal nothing so that they stay cancel-safe: the interrupt they report is journaled by the next session call that appends, or when the agent finishes, either way only once every tool use in the history is answered; a crash first loses it, and so does finishing with tool uses unanswered. A resumed agent reads the interrupt with `Session::is_interrupted` until something is appended. Sub-agents that belong to an interrupted call are cancelled with it; those that belong to the agent or are detached keep running. `Service` answers the request it was serving with an error reply holding `Interrupted` and waits for the next delivery, `Collaborative` goes back to waiting, and `Chat` and `StructuredOutput` fail with `Interrupted`. Resumed after an interrupt with no new input, `Chat` and `StructuredOutput` fail with `Interrupted` again without calling the model, and `Service` and `Collaborative` wait for a delivery. `AgentHandle::interrupt` does the same for the agent it holds.

Inboxes are unbounded, so `send`, `reply`, and `close_inbox` are synchronous, as are `cancel` and `interrupt`: they return at once, and can be called from code that cannot await, such as a GUI's event handler. `request` waits for its reply.

To give peers an agent's id before the agent exists, reserve an `InboxReservation` with `Harness::reserve_inbox` or `Cx::reserve_inbox`, hand out its id, and spawn into it with `SpawnBuilder::inbox(&reservation)`; what is sent meanwhile waits in it. A spawn rejected before the agent takes the reservation, by spawn middleware or tool validation, leaves it reserved for a retry.

`Harness::reserve_inbox_at(id)` and `Cx::reserve_inbox_at(id)` reserve a chosen id instead, such as a v5 UUID derived from a document's path. Every new agent's `AgentSpawned` fails with `AlreadyJournaled` when the journal already holds a record of its id, and the journal makes that check and the append one step, so of several runtimes spawning at one id, one succeeds. Only the SQLite journal gives that across processes; a JSONL file is open in one process at a time, and `NoopJournal` never refuses.

What an agent does with inbox messages is its policy's choice. `Service` serves each one by running an inner policy, such as `Chat`, and replies to requests with its answer; `Collaborative` folds them into its history as it works.

```mermaid
sequenceDiagram
    participant A as Agent A (policy or tool)
    participant R as Runtime
    participant B as Agent B (your policy or tool)

    A->>R: cx.request(B, content, timeout)
    R->>B: into B's inbox
    B->>B: recv(), handle it
    B->>R: cx.reply(delivery, answer)
    R-->>A: answer returned from request()
```

## After a crash

Resuming is explicit and per agent: the program starts each agent it wants back with `Harness::resume(id, agent)`, and the agent's policy runs again from its journaled history. The [`service-chat`](../examples/service-chat) example resumes its chat agent this way. The JSONL journal's file lock and the SQLite journal's per-agent locks are released by the OS when a process dies, so a restarted process can resume at once. What a crash loses:

- **A tool call may run twice.** A call whose result was not journaled when the process stopped, and that its tool does not recover from the journal, is answered on resume with an error result reading `unknown outcome: the process stopped while this call ran; it may or may not have taken effect`. The model may call the tool again, with a new tool-use id, so a tool whose effect must not repeat needs an idempotency key of its own; `Cx::tool_use_id` is not one.
- **`unknown outcome` means unknown.** The call may have finished, failed, or not started its effect. Shutdown writes the same result for calls it stops.
- **Messages in flight are lost.** Inboxes are not journaled, so queued deliveries are gone, and so are pending requests: their requesters were in the same process. A resumed `Service` does not serve a restored request: its requester is gone. It still serves a restored send.
- **Sub-agents are not resumed with their parent.** `resume` resumes one agent. A tool can answer a call the journal left unanswered from the journal (`Tool::recover`); `TaskTool` answers from its sub-agent's `AgentFinished`. Other calls that were waiting on sub-agents read `unknown outcome`, and the model may start the work again. To keep a crashed sub-agent's work, resume it first, let it finish, then resume the parent. Each sub-agent's `AgentSpawned` records its lineage and the tool use that spawned it.
- **Orphans stay open until abandoned.** An agent the process stopped has an `AgentSpawned` and no `AgentFinished`. Sub-agents nobody resumes, and helpers such as `Summarize`'s summarizer, stay open in the journal until the program resumes them or abandons them with `Harness::abandon(id)`, which journals an `AgentFinished` with an error without running the agent. `Journal::agents` lists every agent, and `is_open` on an agent's records from `Journal::load` says whether it is open: its last `AgentSpawned` has no `AgentFinished` after it. `SqliteJournal::remove_agent` removes an abandoned or finished agent that nothing will resume.
- **A claimed id stays claimed.** An agent spawned at a chosen id that a crash stopped is open in the journal, and a new spawn at that id fails with `AlreadyJournaled`. To take it over, read `Journal::load(id)`, and if `is_open` holds, `Harness::resume(id, agent)`; with the SQLite journal that resume fails with `Journal` while the claimer's process is still running it.
- **Policy state outside the history is lost** unless the policy recorded it as a custom event with `Cx::record`; a resumed policy reads such records back with `Session::records` and `Record::custom`, and the program with `Journal::load`.
