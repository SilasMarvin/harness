# harness-codemode

`CodeTool` is a tool that runs a JavaScript program the model writes. The tools it was built with
are async functions in that program, so one call can run many tools, concurrently, and combine
their results before any of it reaches the model.

```rust,ignore
let vm = Arc::new(Vm::new()?); // compile once, during setup
let code = Arc::new(CodeTool::new(vm, vec![lookup_customer, list_orders])?);
let agent = Agent::new(provider, policy).tool(code);
```

Only the code tool needs registering; the tools it holds are described to the model in its
description, one section each, with the tool's description and a TypeScript declaration of its
input and output schemas. Property descriptions and constraints such as bounds become `//`
comments above the properties. For a typed tool, those descriptions are the doc comments on its
input and output types' fields, so write them for the model. Register ordinary tools beside it,
or several code tools over different tools with `with_name`. The
[composition example](examples/composition.rs) runs offline:
`mise exec -- cargo run -p harness-codemode --example composition`.

## Running a program

`tools.name(args)` and `callTool(name, args)` return Promises; top-level `await`,
`Promise.all` and `Promise.allSettled` work. Each call runs through the agent's tool chain with
`Cx::invoke_tool`, so tool middleware such as `SchemaValidation` or `Approval` applies, and it
is not added to the history. Each runs as its own task, so it progresses while the program
computes. A tool's error, including a cancelled sub-agent's, rejects that call's Promise; the
program decides what to do with it.

A tool with an output schema resolves to its result as a value: a `Json` block as its JSON
value, text as a string, an image as `{type: "image", media_type, data}`, and several blocks as an
array. A tool without one resolves to its text, with JSON blocks as JSON text; an image from it
rejects the call.

The program adds output with `text(value)`, `image(image)`, `console.log(...)` and its return
value, and can end early with `exit()`. The code tool's result says whether the program completed
and how long it ran, then shows the items in order, numbered when there are several, and the
`console` lines in one block after them. A returned object's getters and `toJSON` run once. A
program that throws or runs out of time keeps its output: the tool fails with that output as
text, ending with the error's type, message and stack, cut to `Limits::diagnostic_bytes`.

When the program returns, calls still running are cancelled and the result says how many, and
sub-agents those calls spawned are cancelled and waited for before the result is appended. Calls
that finished keep their effects even if the program then fails.

## Bounds

Each call runs in a fresh WebAssembly instance, so runs share nothing. `Limits` bounds its time,
memory, fuel, stack, tool calls and output; the model can only ask for a shorter timeout. The
program has no filesystem, network, timers or process, but the tools it calls act with their own
authority: this is not an OS sandbox.

## The guest

The QuickJS runtime is a Rust crate in
[`guests/codemode`](https://github.com/SilasMarvin/harness/tree/main/guests/codemode), compiled to
WebAssembly and checked in as `guest.wasm`, which `Vm::new` embeds. Building this crate needs no
WebAssembly toolchain. After changing the guest, rebuild it with `mise run build-guest`, which
fetches the Clang it needs. `Vm::from_guest` loads another build, after checking its imports,
exports and memory.
