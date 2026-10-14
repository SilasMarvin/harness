# Skills

`harness-skills` supplies an optional in-memory catalog of `Skill { name, description, prompt }`.
The name is an exact, stable lookup key. Each catalog renders descriptions in lexical name order;
full prompts are loaded on demand through `read_skill({"name":"review"})`.

An agent uses a `Skills` catalog in two places: `instructions(base)` returns `base` followed by
the description index, and the catalog itself is the `read_skill` tool. Give an agent both:

```rust,ignore
let main = main_agent
    .instructions(main_skills.instructions(main_instructions))
    .tool(Arc::new(main_skills.clone()));
let worker = worker_agent
    .instructions(worker_skills.instructions(worker_instructions))
    .tool(Arc::new(worker_skills.clone()));
let main = main.tool(Arc::new(TaskTool::new("review", "Review a change; pass the full diff.", worker)));
```

`Skills` is cheap to clone, and the tool reads the catalog it was cloned from. Main agents and
sub-agents can have different catalogs, including different prompts under the same name. The main
agent does not see the worker's catalog: what it knows of the worker is the `TaskTool`'s name and
description. See the [crate example](../crates/harness-skills/src/lib.rs).

For a policy that rebuilds its role prompt on each request, add only the tool and compose the
prompt inside the existing request builder:

```rust,ignore
let agent = agent.tool(Arc::new(skills.clone()));
let system_prompt = skills.instructions(base_instructions);
```

Use the same catalog for both. The policy owns where its system prompt belongs. Rebuilding that
prompt after resume uses current descriptions while retaining conversation and previously loaded
tool results. This path requires no catalog checkpoint or prompt reconciliation.

An empty catalog, blank names and duplicate names are errors from `Skills::new`, so every
`read_skill` tool has a skill to read; an agent without skills takes no catalog. An agent holding
two tools named `read_skill` fails to spawn with `Error::InvalidTools`. Tool arguments require
exactly one string `name`. Unknown names and invalid arguments become ordinary tool error results;
successful reads return the full prompt unchanged.

The description index and fixed tool schema contain no full prompt bodies. Reordering skills or
changing only a prompt body leaves the initial system prompt and tool schema unchanged. The base
instructions precede the index. Passed to `Agent::instructions`, that text becomes a single system
message at spawn.

Successful reads use normal message journaling. Instructions set with `Agent::instructions` are
also journaled. The reference summarizer retains system messages; custom context policies choose
what to keep. When resuming such an agent, add the same catalog's tool again and pass
`skills.instructions(base_instructions)` to `Agent::instructions`: a resume whose history does not
start with that prompt replaces its leading system message with it, durably and keeping the rest of
the history, so the resumed prompt describes the current catalog.

Instructions held in any other message are the application's to update: have an
application-owned `ContextUpdate` layer replace the message that owns them, retaining the rest of
the history. `Session::build_request` durably checkpoints that change before calling the model, and
`Session::checkpoint_context` supports an explicit policy-driven migration. See
[context checkpoints](context-checkpoints.md). The skills crate does not search the conversation
for them. When such a layer rewrites the leading system message, resume the agent with the
instructions the layer writes, so the resumed head is unchanged and no checkpoint is written.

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
