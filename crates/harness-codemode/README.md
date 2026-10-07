# harness-codemode

`CodeTool` is one harness tool that owns a collection of native tools and lets the
model compose them in JavaScript. Pass a `Vec<Arc<dyn Tool>>`; the retained catalog
supplies the model-visible descriptions, input/output declarations, and nested
call lookup. Only the code tool needs to be registered on the agent:

```rust,ignore
let tools: Vec<Arc<dyn Tool>> = vec![lookup_customer, list_orders];
let code = Arc::new(CodeTool::new(vm, tools)?);
let agent = Agent::new(provider, policy).tool(code);
```

Ordinary tools may be registered alongside it. Independent collections can use
separate code tools named with `with_name`. Native names must be unique within
each collection. The [composition example](examples/composition.rs) registers
one code tool containing two native tools, calls both with `Promise.all`, and
prints the advertised catalog and results using an offline scripted provider.

## Execution

Each call gets a fresh Wasmtime Store and QuickJS runtime. `tools.name(args)` and
`callTool(name, args)` return Promises. Top-level `await`, chaining, `Promise.all`
and `Promise.allSettled` are supported. Calls enter the normal runtime and agent
tool middleware using the owned catalog; missing names never fall back to the
agent's other tools. Install `SchemaValidation` and `ValidateOutput` when schema
validation is required. Declarations describe types; they do not type-check JavaScript.

A single canonical `Json` result becomes its JSON value; `Text` stays a string,
including text that looks like JSON. Zero or multiple blocks become an ordered
array. Return a value, emit `text(value)`, or explicitly emit native images with
`image(result)`. Custom blocks need a `Block::to_json` projection.
Returned JSON getters and `toJSON` run once to produce a validated snapshot. The output byte
limit applies to the canonical serialized content array, excluding the guest transport
envelope. A rejected emission leaves the remaining output budget available.

Top-level settlement cancels unfinished native calls and reports discarded
work. Owned child agents are cancelled and awaited, including after outer
cancellation. Completed native effects survive script errors. Nested code-tool
execution is rejected. Durable child failures take precedence over cancellation
during cleanup. `Limits` bounds execution time, memory, fuel, calls and
output; call arguments may lower those limits. Child cleanup can extend beyond
the script deadline. Native futures progress at bridge polling points.

The guest has no Node, filesystem, network, process or timer APIs. Supplied
native tools retain the caller's authority; tool lookup scope is not an OS sandbox.

## Build and test

Install [mise](https://mise.jdx.dev/getting-started.html), then run from the
repository root:

```sh
mise trust
mise install
mise run build-guest
export HARNESS_CODE_GUEST="${CARGO_TARGET_DIR:-$PWD/target}/wasm32-unknown-unknown/release/harness_codemode_guest.wasm"
mise exec -- cargo run --locked -p harness-codemode --example composition
mise test
mise check
mise format -- --check
```

The repository's mise configuration installs Rust 1.95.0, the
`wasm32-unknown-unknown` target, Clang and LLVM archive tools 20.1.3 with WebAssembly
support, and the 2026-09-12 nightly formatter. Mise selects the compiler, including on macOS where
Apple's Clang lacks the required backend. The guest build uses its checked-in
Cargo.lock. The host crate requires Rust 1.91 or newer.

`mise test` builds the guest when `HARNESS_CODE_GUEST` is unset, then runs workspace
tests and doctests. Set that variable to use a matching prebuilt guest.
`CARGO_TARGET_DIR` selects the build cache, `CARGO_BUILD_JOBS` limits compilation
parallelism, and `CARGO_NET_OFFLINE=true` permits builds from cached dependencies.

`Vm::new(path)` and `Vm::from_bytes(bytes)` load an explicitly supplied guest; the
host crate does not bundle or download it. VM construction validates the guest's
imports, exported memory, and function signatures without executing guest code.
The `run_v1` entry point identifies the wire protocol, including its JSON payloads
and envelopes; incompatible artifacts fail during setup. Runtime resource limits
and guest execution are checked on each call. Build and distribute the `.wasm`
from the same repository revision as the host. Its maintained Rust/QuickJS source is
in [`guests/codemode`](../../guests/codemode), with no npm dependencies. Generated
WASM stays under Cargo's target directory.
