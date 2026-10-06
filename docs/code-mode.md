# Composable WASM code tool

`CodeTool` implements `Tool` and owns the native tool instances supplied to its
constructor. Register it like any other tool. Registering only the wrapper
advertises only the wrapper; registering ordinary tools alongside it exposes
both entry points. There is no harness mode flag or model-request filter.

```rust,ignore
let data = Arc::new(CodeTool::new(vm.clone(), &[lookup_customer, list_orders])?
    .with_name("data_code")?);
let shell = Arc::new(CodeTool::new(vm, &[bash])?.with_name("shell_code")?);

let agent = Agent::new(provider, policy)
    .tool(data)
    .tool(shell)
    .tool(ping);
```

Each constructor takes `&[Arc<dyn Tool>]` and retains clones of those references.
The default wrapper name is `code`. Names must be nonempty and at most 128 bytes;
capability names must be unique within a wrapper. Independent wrappers may hold
different native tools with the same name. A native tool named `code` is valid.
Generate declarations, argument validation, execution lookup and output
validation from the same supplied collection. Declarations describe Promise
results; they do not compile or type-check the submitted JavaScript.

`Cx::with_tool_scope` selects the wrapper's collection for nested calls without
changing agent registration. `Cx::invoke_tool` still enters the entire runtime
and agent middleware chain. The terminal and schema/output middleware resolve
through that collection, including after middleware rewrites a call name.
Nested native-to-native calls inherit the scope. Unknown names do not fall back
to the agent's registry. The scope preserves the original agent, invocation
extensions, cancellation and shared ownership tracking. Each native invocation
gets a unique host id and parent id; no model tool-use/result pair is invented.
The context must come from a harness tool dispatch to supply the middleware
invoker. Native tools and trusted middleware retain their ordinary authority;
tool lookup scope is not an operating-system sandbox.

Each wrapper call owns a fresh Wasmtime Store and QuickJS runtime; wrappers may
share the compiled `Arc<Vm>`. Native functions return real Promises. Top-level
await, chaining, `Promise.all` and `Promise.allSettled` retain overlapping native
execution. The start/next bridge uses Wasmtime async host imports and owned
`FuturesUnordered` calls, without a new executor or detached tasks. Native Future
continuations progress at bridge polling points; fuel yields during guest CPU
work allow executor scheduling but do not independently poll that collection.

Canonical `Content` remains the result path: a single `Json` projects directly,
`Text` stays a string, and native images need explicit `image(result)` emission.
Approvals, input/output validation and recursion guards apply to nested calls.
The inherited invocation guard rejects nested code-wrapper execution regardless
of wrapper name, including aliases. Independent outer wrappers are allowed.

Top-level settlement cancels unfinished native work and reports discarded
results/continuations. Owned child agents are canceled and awaited, including
after outer dispatch cancellation. Completed side effects survive later script
errors. The outer batch settles before the normal policy requests another model
response. Deadlines, fuel, heap, linear memory, stack and output bounds remain;
owned cleanup can extend beyond the script deadline. No WASI, Node, filesystem,
network, process or timer globals are installed. Bash is a supplied native
capability, not an ambient guest API.

## Migration

Keep `CodeTool::new(vm, &tools)`. Remove `OnlyCode` model/tool middleware: that
type is removed. Native tools no longer need registration merely to work inside
JavaScript. Register them separately only when direct model access is desired.
Use `with_name` for multiple wrappers. Previously names were resolved against
the agent's registry even when a different instance was supplied to the wrapper;
the supplied instance is now authoritative. Historical spike review/evidence
documents describe the earlier gate-based wiring.

## Offline example

`crates/harness-codemode/examples/composition.rs` registers two wrappers containing
different `lookup` tools plus an ordinary echo tool. It uses a scripted provider,
demonstrates Promise results, and prints advertised tools and canonical results.
It makes no live model calls or external writes.

```sh
HARNESS_CODE_GUEST="$PWD/spike/artifacts/harness_async_guest.wasm" \
  cargo run --locked --offline -j2 -p harness-codemode --example composition
```
