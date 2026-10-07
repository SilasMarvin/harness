# harness-codemode

`CodeTool` is an ordinary harness tool that runs JavaScript over a supplied set
of native tools. Register several independent code tools, ordinary tools, or
both. Native calls return Promises and use harness's tool middleware and
cancellation. See the [code-mode guide](../../docs/code-mode.md) for composition,
resource limits, and result handling.

## Guest runtime

The Rust host runs a small WebAssembly module containing QuickJS. The maintained
source is in [`guests/codemode`](../../guests/codemode). Its `prelude.js` defines
`tools`, `callTool`, `text`, and `image`, connects native completions to JavaScript
Promises, and protects the helper intrinsics. The guest Rust code drives QuickJS
jobs and the async host bridge. This is runtime source, not a Node application;
there are no npm dependencies or ambient filesystem, network, process, or timer
APIs. Native tools retain their own authority.

`Vm::new(path)` and `Vm::from_bytes(bytes)` load an explicitly supplied guest.
The host crate does not bundle or download a binary. Build the matching guest
from the same repository revision, then distribute that `.wasm` file with your
application. Generated WASM stays under Cargo's target directory and is not checked in.

## Build and test

From the repository root, install Rust 1.95.0 with the `wasm32-unknown-unknown`
target and Clang with WebAssembly support. The guest build task pins the Rust
toolchain and uses its checked-in Cargo.lock. The host requires Rust 1.91 or newer.

```sh
rustup toolchain install 1.95.0 --profile minimal --target wasm32-unknown-unknown
mise run build-guest
export HARNESS_CODE_GUEST="${CARGO_TARGET_DIR:-$PWD/target}/wasm32-unknown-unknown/release/harness_codemode_guest.wasm"
cargo run --locked -p harness-codemode --example composition
mise test
```

On macOS, Apple's Clang lacks the required backend. Install LLVM and set
`CC_wasm32_unknown_unknown` to its `clang` executable before building. For
example, with Homebrew: `export CC_wasm32_unknown_unknown="$(brew --prefix llvm)/bin/clang"`.

`mise test` builds the guest when `HARNESS_CODE_GUEST` is unset. Set that variable
to test an explicitly built artifact, including when running `cargo test`
directly. `CARGO_TARGET_DIR` selects the build cache, `CARGO_BUILD_JOBS` limits
parallel compilation, and `CARGO_NET_OFFLINE=true` supports cached offline builds.
To build without mise, run `bash mise/tasks/build-guest`.
