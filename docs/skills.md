# Skills

`harness-skills` is an in-memory catalog of `Skill { name, description, prompt }`. The agent's
system prompt lists each skill's name and description, and the model loads a skill's full prompt
when it needs it by calling `read_skill({"name": "review"})`. The catalog is supplied by the
application; nothing is discovered from the filesystem.

A `Skills` catalog is used in two places: `instructions(base)` returns `base` followed by the
description index, and the catalog itself is the `read_skill` tool. Give an agent both:

```rust,ignore
let main = main_agent
    .instructions(main_skills.instructions(main_instructions))
    .tool(Arc::new(main_skills.clone()));
let worker = worker_agent
    .instructions(worker_skills.instructions(worker_instructions))
    .tool(Arc::new(worker_skills.clone()));
let main = main.tool(Arc::new(TaskTool::new("review", "Review a change; pass the full diff.", worker)));
```

`Skills` is cheap to clone, and the tool reads the catalog it was cloned from. Agents in one
runtime can have different catalogs, including different prompts under the same name; the main
agent above knows the worker only by the `TaskTool`'s name and description. The
[crate docs](../crates/harness-skills/src/lib.rs) have a complete agent.

`Skills::new` fails on an empty catalog and on blank or duplicate names, and an agent holding two
tools named `read_skill` fails to spawn with `Error::InvalidTools`. `read_skill` takes exactly one
string `name`; an unknown name or invalid arguments fail the call, and a known name returns the full
prompt unchanged. The index lists skills in name order and holds no prompt bodies, so reordering
the catalog or changing only a prompt leaves the system prompt and tool schema byte-for-byte the
same.

On resume, add the catalog's tool again and pass `skills.instructions(base)` to
`Agent::instructions`: a resume whose history starts with a different system message replaces it
with the new one, durably, so the resumed agent sees the current descriptions. Instructions held
in any other message are the application's to migrate, with a `ContextUpdate` layer that replaces
that message (see [context checkpoints](context-checkpoints.md)).
