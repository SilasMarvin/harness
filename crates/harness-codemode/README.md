# harness-codemode

`CodeTool` is a tool that runs a JavaScript program the model writes. The tools it was built with
are async functions in that program, so one call can run many tools, concurrently, and combine
their results before any of it reaches the model.

```rust,ignore
let vm = Arc::new(Vm::new(VmLimits::default())?); // compile once, during setup
let code = Arc::new(CodeTool::builder(vm).tool(lookup_customer).tool(list_orders).build()?);
let agent = Agent::new(provider, policy).tool(code);
```

Only the code tool needs registering; the tools it holds are described to the model in its
description, after the limits of a run, one section each, titled as the program calls the tool
(`tools.name`), with the tool's description and a TypeScript declaration of its input and output
schemas. Property descriptions and constraints such as bounds become `//` comments above the
properties, and the descriptions of a union's members, such as an enum's variants, comments above
the members. For a typed tool, those descriptions are the doc comments on its input and output
types' fields and variants, so write them for the model. Register ordinary tools beside it, or
several code tools over different tools with `name`.

`tool` adds any tool, as `Agent::tool` does. A code tool runs only when the model calls it: one
given to `tool` is declared like any other, but a program that calls it gets an error. The
[composition example](examples/composition.rs) runs offline:
`cargo run -p harness-codemode --example composition`.

## Debug builds

`Vm::new` compiles the guest with Cranelift. Debug builds and tests compile Cranelift
unoptimized by default, and then `Vm::new` takes about 15 s; with Cranelift optimized, about
1.6 s. Cargo reads profile settings only from the workspace root, so a crate that builds a `Vm` in
debug builds should copy this repository's overrides into its own root `Cargo.toml`:

```toml
[profile.dev.package.cranelift-codegen]
opt-level = 3

[profile.dev.package.regalloc2]
opt-level = 3

[profile.dev.package.wasmtime-internal-cranelift]
opt-level = 3
```

## Running a program

The program is the body of an async function, so its own declarations, even of `tools` or
`text`, shadow the globals. `tools.name(args)` and `callTool(name, args)` return Promises;
top-level `await`, `Promise.all` and `Promise.allSettled` work. A call without arguments passes
`{}`, and a tool whose input schema takes `{}` declares its arguments optional. Each call runs
through the agent's tool chain with `Cx::invoke_tool`, so tool middleware such as
`SchemaValidation` or a gate that refuses calls applies, and it is not added to the history.
Subscribers see each call's `ToolCallStarted` and `ToolCallCompleted`, with origin
`ToolCallOrigin::Invoked` naming the `code` call as its parent. Each runs as its own task, so it progresses while the program computes. A tool's error, including a cancelled
sub-agent's, rejects that call's Promise with an `Error` made where the program made the call, so
its stack points at the program's line. Its message is `tools.name failed: ` and why, its `tool`
the tool's name, and its `value` the tool's failure value when there is room for it; the program
decides what to do with it. A thrown value that is not an `Error` is described as `text()` would
add it: a string as itself, anything else as JSON.

A tool's result reaches the program as the value its output schema describes
(`ToolValue::to_json`): JSON as itself, an image as `{type: "image", media_type, data}`, and a
list as an array.

The program adds output with `text(value)`, `image(image)`, `console.log(...)` and its return
value, and can end early with `exit()`. Strings are added as they are and other values as JSON,
except that a returned image (`{type: "image", media_type, data}`, as tools return one) is added
as an image. A return value holding an image anywhere else fails the program, telling it to use
`image()`, since the image would otherwise reach the model as base64 text. The code tool's result
says whether the program completed and how long it ran, then shows the items in order, numbered
when there are several, and the `console` lines in one block after them. A returned object's
getters and `toJSON` run once. A program that throws or runs out of time keeps its output: the
call fails with that output, images included, ending with the error's type, message and stack,
cut to `VmLimits::max_diagnostic_bytes`.

A program that calls `text("2 orders")` and `console.log("checked", 2)`, then returns
`{total: 42}`, gives this result, as one text block:

```text
Script completed
Wall time 0.0 seconds
Output:
==> text 1/2 <==
2 orders
==> text 2/2 <==
{"total":42}
<console_output>
checked 2
</console_output>
```

An image is a block of its own, between the text before and after it.

When the program returns, calls still running are cancelled and calls still waiting never start,
and the result says how many of each; sub-agents the cancelled calls spawned are cancelled and
waited for before the result is appended. Calls that finished keep their effects even if the
program then fails.

## Bounds

Each call runs in a fresh WebAssembly instance, so runs share nothing. `VmLimits` bounds its time,
memory, fuel, stack, tool calls and output; the model can only ask for a shorter timeout. The
description tells the model the timeout and how many calls a run makes and runs at once, and each
refusal names the limit it hit. A call beyond `max_in_flight`, or one whose arguments would take the
calls in flight past `max_in_flight_bytes`, waits and starts, in the order the calls were made, as
earlier ones finish; a call beyond `max_calls`, or whose arguments alone exceed `max_in_flight_bytes`,
is refused. So `Promise.all` over more calls than `max_in_flight` runs them all, but over more than
`max_calls` fails at the first call past it, when the calls before it may already have started.
Waiting calls keep their arguments in the guest's memory, so `max_in_flight_bytes` still bounds the
arguments the host holds; many large waiting arguments can exhaust the guest's memory and fail the
run. The program has no filesystem, network, timers or process, but the tools it calls act with
their own authority: this is not an OS sandbox.

## The guest

The QuickJS runtime is a Rust crate in
[`guest`](https://github.com/SilasMarvin/harness/tree/main/crates/harness-codemode/guest), compiled to
WebAssembly and checked in as `guest.wasm`, which `Vm::new` embeds. Building this crate needs no
WebAssembly toolchain. After changing the guest, rebuild it with `mise run build-guest`, which
fetches the Clang it needs. The checked-in `guest.wasm` is built on x86_64 Linux; a rebuild
on another host gives different bytes. `Vm::from_guest` loads another build, after checking
its imports, exports and memory.

`guest.wasm` contains QuickJS-NG, rquickjs, wasi-libc and other third-party code, whose notices
are in `THIRD_PARTY_NOTICES`.

## License

Licensed under either of the [Apache License, Version 2.0][apache] or the [MIT license][mit], at
your option.

[apache]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-APACHE
[mit]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-MIT
