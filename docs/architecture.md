# Architecture

The vocabulary, and how the pieces fit. [`spec.md`](./spec.md) says what the library promises;
each item's rustdoc says exactly how it behaves (`cargo doc --open -p harness-core`).

## Vocabulary

The types first, then the words the docs use for what they do.

| Term | Meaning |
|---|---|
| `Harness` | The runtime: spawns agents and owns the journal, the subscriptions, the inboxes and the runtime-wide middleware, in one process. `live_agents` lists the agents running in it. |
| `Agent` | A recipe for an agent: a provider, a policy, tools, per-agent middleware, and model params. Spawning it starts a running agent with an `AgentId`. |
| `Policy` | The agent's control loop. It decides when to call the model, when to run tools, when to wait for deliveries, and when it is done. |
| `Session` | What a policy drives: the agent's history, its model and tool chains, and its inbox. |
| `Cx` | The agent's view of the runtime: its id, lineage, cancel token, messaging, custom events, and spawning of sub-agents. The policy holds the agent's own (`Session::cx`); each tool call, model call and context update gets one of its own. |
| `Provider` | A model API with one model and one output token limit (Anthropic, OpenAI, Gemini, or a scripted test provider). A different model or limit is a different provider. `harness-provider-http` does the HTTP and streaming for one. |
| `Tool` | Something the model can call, over Rust types from which its input and output schemas are derived. A call returns a `ToolValue` (JSON, a content block such as an image or a document, or a list of them), or a `ToolError`. |
| `DynTool` | A tool over JSON values, which agents hold; every `Tool` is one. Implemented directly by tools whose schemas are known only at run time. |
| Middleware | A layer around one of four operations: spawning an agent, updating its history before a model call, calling the model, or calling a tool. |
| `Journal` | Durable storage of each agent's durable events, from which agents are resumed. `harness-journal-jsonl` keeps one file that one process holds at a time; `harness-journal-sqlite` keeps a database several processes can share and [consumers](./journal-consumers.md) can follow; `harness-journal-postgres` keeps its tables in a PostgreSQL database that processes on several machines can share. |
| `Executor` | What runs the runtime's tasks and times its waits: `TokioExecutor`, unless `HarnessBuilder::executor` chose another. `harness-sim` has one that decides the order of everything and keeps a clock of its own. |
| `Delivery`, inbox | A delivery is what `send`, `request` and `reply` put in an agent's inbox. Inboxes are in memory and not journaled; a policy turns a delivery into a history message. |
| `Endpoint`, `InboxReservation` | An endpoint is an inbox with an id but no agent, for code such as `main`. A reservation holds an inbox and its id for an agent not yet spawned. |
| `Events` | A subscription to the events emitted after it was made, from `Harness::subscribe`. It never slows an agent; one that falls behind misses events and is told how many. |
| `Block`, content | One piece of a message or tool result: text, an image, a document, JSON, a tool use, a tool result, or reasoning. The set is closed; an application's own block (`CustomBlock`) and one of a type this build does not know are `Block::Custom`, a tagged JSON object. Content is an ordered list of blocks. |
| `Source` | Where the bytes of an image or a document are: in the block, at a URL, in a file uploaded to a model API, or wherever a reference of the application says. `ResolveMedia` puts one of the others in the place of a reference in each request; the history and the journal keep the reference. |
| message | A `Message` in an agent's history: a prompt, instructions, a model reply, or tool results. Never an inbox item; that is a delivery. |
| history | The messages the model sees. "Context" in `ContextUpdate` and `checkpoint_context` means the history. |
| instructions, prompt | Instructions are a system message (`Agent::instructions`). A prompt is the user message that starts work (`SpawnBuilder::prompt`). |
| run | One `Policy::run`, from a spawn or resume to the agent's finish. |
| turn | One model reply appended to the history. `Cx::turn` counts them over the agent's life, and `TurnLimit` caps them. |
| step | One model call and the tool calls its reply asks for (`Session::step`). |
| parked | A tool call is parked while it waits, in `Cx::parked`, for something outside its agent, such as a person's approval or a sub-agent it can go on with (`Cx::resume`). An agent with `keep_parked_calls` leaves it unanswered when a shutdown ends the run, and a resumed agent runs it again. |
| loop | One pass of a reference policy's turn loop (`TurnLoop`), stepping until the model answers. `Turns::max_turns` caps the model calls in one pass. |
| answer | A reply with no tool uses, which the model stops with `EndTurn`. Reaching it may take many turns. |
| tool use, tool call | A tool use is the block the model writes to ask for a tool; a tool call is running it. |
| work | Everything an agent has done since it last waited for input. An interrupt stops the current work. |
| cancel, interrupt, shutdown, abandon | Cancel stops an agent and its non-detached sub-agents. Interrupt stops the agent's current work and leaves the agent running. Either stops the tool calls in progress, but an interrupt waits for those that must finish (`Tool::must_finish`). Shutdown stops every agent in the runtime and reports `ShutDown` rather than `Cancelled`. Abandon finishes, in the journal, an agent nobody will resume, without running it. |
| finish | An agent finishes when its policy returns, with its answer or an error (`AgentFinished`). |
| `Lifetime` | What ends a sub-agent: the call that spawned it, the agent that spawned it, or only its own cancel (`Detached`). |
| durable, telemetry | A durable event is journaled before the agent goes on (`Event::is_durable` lists them), and read back as a `Record`; everything else is telemetry, sent to subscriptions best-effort. `Cx::record` and `Cx::emit` send a custom event as one or the other. |

## The big picture

Core (`harness-core`) is mechanism only: it installs no provider, tool, policy, middleware, or
journal. Your program picks those, from the reference crates or its own code, and plugs them in.

```mermaid
flowchart LR
    user["Your program"]
    subgraph harness["Harness (the runtime, harness-core)"]
        direction TB
        spawn["Spawn chain<br/>(middleware)"]
        agents["Running agents<br/>(each: a Policy driving a Session)"]
        chains["Context, model and tool chains<br/>(middleware)"]
        kernel["harness-kernel<br/>(one state machine per agent)"]
        writer["Per-agent writer"]
        subs["Subscriptions"]
        spawn -- "starts" --> agents
        agents --> chains
        agents -- "requests" --> kernel
        kernel -- "what to run, stop<br/>and answer" --> agents
        kernel -- "durable events" --> writer
        writer -- "2. emit" --> subs
        agents -. "telemetry" .-> subs
        agents -- "deliveries, by agent id" --> agents
    end
    provider["Model APIs<br/>harness-anthropic, harness-openai,<br/>harness-gemini"]
    tools["Tools<br/>harness-tools or your own"]
    journal[("Journal<br/>harness-journal-jsonl,<br/>harness-journal-sqlite,<br/>harness-journal-postgres, or your own")]
    subscribers["Subscribers<br/>logs, UI, metrics"]
    user -- "spawn(agent)" --> spawn
    user -- "send, join, cancel" --> agents
    chains -- "model calls" --> provider
    chains -- "tool calls" --> tools
    writer -- "1. journal, wait<br/>until durable" --> journal
    journal -. "history, when you<br/>resume(id, agent)" .-> spawn
    subs -- "never blocks agents" --> subscribers
```

A running agent is a task that runs its policy. The runtime owns the agent's `Session`, and the
policy drives it: `build_request` runs the context update chain and builds a model request from
the history, `step` sends it through the model chain (`call`) and runs the tools the reply asks
for through the tool chain (`dispatch`), `push` appends a message, and `recv` takes a delivery from
the inbox. Tools and the policy reach the rest of the runtime through their `Cx`.

Behind each `Session` and `Cx` is the agent's kernel state, in one mutex. Every operation, tool
result, delivery, stop and finished write is an input to it, and its effects say what to journal, run,
stop and answer, in order. Core carries them out and keeps what the kernel does not know: message
bodies, middleware, IO, inbox contents, requests between agents and the tree of agents. The
[kernel's README](../crates/harness-kernel/README.md) states the contract between the two.

Every durable event goes through the agent's single writer, one at a time: journaled, then
emitted. So the journal and every subscription see an agent's events in the same order.
Deliveries go straight to the recipient's inbox, and telemetry straight to the subscriptions.

## Crates

```mermaid
flowchart LR
    examples["examples/*, showcase/*,<br/>each crate's examples/"]
    subgraph reference["Reference crates (optional; use only core's public API)"]
        direction TB
        providers["harness-anthropic, harness-openai,<br/>harness-gemini<br/>Providers"]
        providerhttp["harness-provider-http<br/>The HTTP half of a provider:<br/>requests, streams, errors"]
        policies["harness-policies<br/>Chat, StructuredOutput,<br/>Service, Collaborative"]
        tools["harness-tools<br/>ReadFileTool, WriteFileTool,<br/>EditTool, BashTool, TaskTool"]
        codemode["harness-codemode<br/>CodeTool; embeds guest.wasm,<br/>built from its guest/"]
        skills["harness-skills<br/>Skills: read_skill"]
        follow["harness-follow<br/>Follow: one agent, for a UI"]
        mw["harness-middleware<br/>Budget, TurnLimit, TurnWarning, Retry,<br/>Summarize, LowerBlocks, ResolveMedia,<br/>SchemaValidation"]
        journals["harness-journal-jsonl, harness-journal-sqlite,<br/>harness-journal-postgres<br/>Journals"]
    end
    testing["harness-testing<br/>scripted provider, memory journal,<br/>test tools and helpers"]
    sim["harness-sim<br/>simulated executor, journal and<br/>faults; checks the guarantees"]
    core["harness-core<br/>runtime, traits, guarantees"]
    kernel["harness-kernel<br/>one agent's rules, without IO;<br/>internal to core"]
    providers --> providerhttp
    examples --> reference
    reference --> core
    testing --> core
    sim --> policies
    sim --> core
    core --> kernel
```

## One prompt, step by step

The `Chat` policy handling one prompt where the model uses one tool and then answers. Every
journal write finishes before the agent moves on, and is emitted to subscriptions right after.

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
    U->>SC: harness.spawn(agent).prompt("...").execute()
    SC->>J: AgentSpawned + prompt message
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
    MC-->>S: final assistant reply (EndTurn)
    S->>J: MessageAppended(reply)
    P->>J: AgentFinished(reply)
    U->>P: handle.join()
    P-->>U: reply
```

## Where middleware is applied

Each chain is the runtime-wide layers (`HarnessBuilder::layer_*`), then the agent's own
(`Agent::layer_*`), then a terminal that core owns; earlier layers run outside later ones. A
middleware can rewrite the input, answer without calling `next` (a cache hit, a refused tool call),
rewrite the result, or call `next` again to retry. The
[`middleware` module docs](../crates/harness-core/src/middleware.rs) show a tool gate, and the
[`harness-middleware` crate docs](../crates/harness-middleware/src/lib.rs) wire middleware onto a
runtime and an agent.

| Chain | Runs when | Terminal does | Reference middleware |
|---|---|---|---|
| Spawn | `Harness::spawn` or `Cx::spawn` executes | Journals `AgentSpawned`, starts the policy task | `Budget` (depth and live agents) |
| Context update | `Session::build_request` | Returns the history unchanged; the session checkpoints a changed result | `Summarize`, `TurnWarning` |
| Model call | `Session::call`, and so `step` | Streams the request through the provider | `Budget` (tokens), `TurnLimit`, `Retry`, `LowerBlocks`, `ResolveMedia` |
| Tool call | `Session::dispatch`, once per tool use, and `Cx::invoke_tool` | Looks the tool up and calls it | `SchemaValidation` |

Middleware sits in front of the journal. The session journals the reply and tool results a chain
returns, but never a rewritten model request. `dispatch` runs only tools the policy's request
offered, so removing a tool from the request in model middleware only stops offering it; to forbid
a tool, refuse its calls in tool middleware. Deltas are the provider's raw stream, emitted before
any model middleware sees the reply; after a retry, the reply's `MessageAppended` is authoritative.

## Agents spawning and talking to agents

A tool or policy spawns a sub-agent with `Cx::spawn` and a `Lifetime`. A tool call runs one to its
end with `Cx::call_agent`, as `TaskTool` does, and finds it again after a restart. A sub-agent
records its parent in its lineage and gets a cancel token derived from its parent's, so
cancelling an agent cancels its subtree, detached sub-agents aside. An agent resumed with
`Harness::resume` runs under the runtime, whatever its lineage. `Cx::resume` resumes an agent's own
sub-agent under it again, with a `Lifetime`, as `Cx::spawn` spawns one.

Agents address each other by `AgentId`; code outside any agent uses an `Endpoint` from
`Harness::endpoint`. The verbs are on `Cx`, `Endpoint` and `AgentHandle`, whose rustdoc is the
contract. `send` puts a delivery in an inbox. `request` sends and waits, up to a stated timeout,
for the recipient's `reply`. `close_inbox` makes an inbox take no more input. `cancel` stops an
agent and its non-detached descendants. `interrupt` stops the agent's current work, and its policy
decides what happens next (`AgentHandle::interrupt` and each reference policy's rustdoc). Inboxes
are unbounded, so every verb but `request` takes effect at once, and can be called from code that
cannot await. Awaiting an `interrupt` says when the stop is durable. To hand out an agent's id
before it exists, spawn it into an `InboxReservation`.

## After a crash

The program resumes each agent it wants back with `Harness::resume(id, agent)`, and its policy runs
again on its journaled history. The JSONL and SQLite journals' locks die with the process; the
PostgreSQL journal has none, and lets the newest resume take the agent. A resume is journaled only
if the agent has no record newer than the ones it read; otherwise it fails with `StaleResume` and
journals nothing, and resuming again reads the newer ones. So of several programs sharing a journal
that resume one agent from the same records, one does. A resume whose write fails otherwise may
leave the agent open, and can be made again. `ResumeBuilder::or_spawn` starts an agent that the
journal does not hold, for a program that gives an agent an id of its own and cannot tell whether it
ever started. Then:

- **A tool call may have run.** A call whose result was not journaled, and that its tool cannot
  recover (`Tool::recover`), is answered on resume with `unknown outcome: the process stopped while
  this call ran; it may or may not have taken effect`. The model may call the tool again, so a tool
  whose effect must not repeat needs its own idempotency key. Shutdown writes the same result for
  calls it stops, and `Harness::shutdown_with_grace` lets those that must finish do so first; an
  interrupted call reads `cancelled`. A call that was parked has done nothing it
  guards, and runs again if the agent keeps parked calls.
- **Deliveries are lost.** Queued deliveries and pending requests are gone. A program whose input
  must survive keeps it in a store of its own, and gives each message an id (`Message::with_id`)
  before it appends it. After a crash it looks for each id it has not marked as taken among the
  agent's journaled messages, and appends those that are missing. The journal's records show every
  message; the history leaves out those a checkpoint replaced.
- **No sub-agent is resumed with its parent.** A tool call run again can go on with its own: a tool
  that runs its sub-agent with `Cx::call_agent`, as `TaskTool` does, finds it again, and whatever
  stops the call stops both. The program then resumes only the parent, whose agent must keep parked
  calls. Otherwise resume the sub-agent first, let it finish, then resume the parent; `TaskTool`
  answers its call from how the sub-agent ended.
- **An outage of the journal looks the same.** A failed write fails the agent, and a sub-agent that
  a call runs with `Cx::call_agent` fails its parent with it, so the call stays unanswered. The
  program resumes the root once the journal works again. `AgentFinished::end` tells such a run
  (`RunEnd::Lost`) from one that failed for good.
- **The journal says what to resume.** An agent the crash stopped stays open in the journal until
  the program resumes it or abandons it with `Harness::abandon(id)`, and a new spawn at its id fails
  with `AlreadyJournaled`. `Journal::agents_with_work_left` lists the agents a program resumes as it
  starts: those that run under no other agent, and whose last run is open, was stopped, or was lost
  to an outage. `Journal::last_run` says how one agent stands. Neither knows which agents run now.
- **Policy state outside the history is lost**, unless the policy recorded it with `Cx::record`; a
  resumed policy reads it back with `Session::records`, or with `Session::records_since_checkpoint`
  if it needs nothing from before the newest context checkpoint.
