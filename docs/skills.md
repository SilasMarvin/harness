# Skills

`harness-skills` supplies an optional in-memory catalog of `Skill { name, description, prompt }`.
The name is an exact, stable lookup key. Each catalog renders descriptions in lexical name order;
full prompts are loaded on demand through `read_skill({"name":"review"})`.

```rust,ignore
let main = main_skills.attach(main_agent, main_instructions)?;
let worker = worker_skills.attach(worker_agent, worker_instructions)?;
let main = main.tool(Arc::new(TaskTool::new("review", "Review a change; pass the full diff.", worker)));
```

`Skills::attach` takes the base instructions explicitly and replaces the agent's configured
instructions with that text followed by the description index. It registers a reader bound to
that catalog, preserving existing tools and middleware. Main agents and sub-agents can have
different catalogs, including different prompts under the same name. The main agent does not see
the worker's catalog: what it knows of the worker is the `TaskTool`'s name and description.
Runtime extensions and model middleware are unnecessary. See the
[crate example](../crates/harness-skills/src/lib.rs).

For a policy that rebuilds its role prompt on each request, register only the reader and compose
the prompt inside the existing request builder:

```rust,ignore
let agent = skills.register_reader(agent)?;
let system_prompt = skills.instructions(base_instructions);
```

Bind both operations to the same catalog. `register_reader` leaves instructions and middleware
unchanged; the policy owns where its system prompt belongs. Rebuilding that prompt after resume
uses current descriptions while retaining conversation and previously loaded tool results.
This path requires no catalog checkpoint or prompt reconciliation.

An empty catalog adds no index or reader. Blank and duplicate names are errors, and attaching a
catalog to an agent already holding `read_skill` is an error. Tool arguments require
exactly one string `name`. Unknown names and invalid arguments become ordinary tool error results;
successful reads return the full prompt unchanged.

The description index and fixed tool schema contain no full prompt bodies. Reordering skills or
changing only a prompt body leaves the initial system prompt and tool schema unchanged. The base
instructions precede the index. With `attach`, that text becomes a single system message at spawn.

Successful reads use normal message journaling. With `attach`, the composed instructions are also
journaled. The reference summarizer retains system messages; custom context policies choose what
to keep. When resuming an agent configured with `attach`, reattach the same catalog: core keeps the
journaled system instructions rather than reapplying construction-time instructions. Catalog
changes do not automatically update that resumed prompt.

To update a conversation whose primary instructions are journaled, obtain the desired prompt with
`skills.instructions(base_instructions)` and have an application-owned `ContextUpdate` layer replace
its known system instruction message, retaining the rest of the history. `Session::build_request`
durably checkpoints that change before calling the model. Replacing that message is a one-time
migration, not a reason to discard history or start a fresh agent. `Session::checkpoint_context`
also supports an explicit policy-driven migration. See [context checkpoints](context-checkpoints.md).
The application must define which message owns its base instructions; the skills crate does not
search the conversation or refresh resumed prompts automatically.

Applications can include a stable catalog revision label in the base instructions when an upgrade
must also invalidate previously loaded skill bodies. Comparing the desired composed text with the
stored instruction message makes the migration repeatable: unchanged text writes no checkpoint
and leaves the cache prefix unchanged. When the revision changes, the same context update can add
one user notice immediately before the incoming user request, telling the agent to reload relevant
skills. This preserves old tool results as conversation history while identifying the upgrade
boundary. Apply that notice only when the instruction text changes; subsequent calls and resumes
then make no further changes. Rebuild the agent with the new immutable catalog to update its reader.
Revision labels and migration policy belong to the application, not to individual `Skill` values.
The [restart tests](../crates/harness-skills/tests/skills.rs) demonstrate both migration paths.
