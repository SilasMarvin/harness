# Local WASM code-mode spike: canonical Content revision

Base: `0aff1301a61cdf52497176ffed2674ccfc1a3a4b`. The original dual-channel spike is preserved at `0556265d7c3dd69bdc52fe31e4ab1d8e4990fa2a`; this revision is on `spike/wasm-content-types`. The original source checkout, other tasks and deployed Buddy remain untouched. No push, PR, merge, deployment, live model call, credential use or production change occurred.

Read [CANONICAL_CONTENT_REVIEW.md](CANONICAL_CONTENT_REVIEW.md) for the current API, migration, examples, evidence and limitations. The earlier dual-channel experiment and full diagnostic logs remain in the preserved local spike checkout; they are excluded from this clean review branch.

## Reproduce

Rust 1.95, LLVM clang and `wasm32-unknown-unknown` were used locally. Wasmtime 42 requires Rust 1.91; only the new runtime package declares that minimum. The existing workspace remains 1.89. The separate guest workspace has its own lockfile.

```sh
export CARGO_TARGET_DIR=/tmp/harness-wasm-spike-target
export CC_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/clang
./spike/run-content.sh
```

The script uses jobs=2 and locked offline resolution, compiles and copies the guest to `spike/artifacts/harness_content_guest.wasm`, then runs workspace and doc tests. `HARNESS_CODE_GUEST` is an explicit path; there is no absolute temporary-path default. `Vm::from_bytes` also accepts deployment bytes. [artifacts/manifest.json](artifacts/manifest.json) records artifact SHA256, size, imports and build command. This is a local example, not a deployment recipe.

Install `OnlyCode` in both model and tool middleware. It advertises one code tool and rejects direct model native calls. The Agent retains its native registry; the host separately enforces the supplied capability names. Native declarations derive from schemas. Full-chain nested dispatch retains original Cx, unique invocation IDs and parent IDs without reacquiring the outer semaphore or inventing model journal pairs. A context-local inherited guard rejects code re-entry through wrappers and aliases before another Store.

A fresh Store/Instance/QuickJS runtime is owned per execution. There is no WASI linker; imports are exactly `harness.tool_call` and `env.__rquickjs_host_now_us`. No Node/process/require/fs/fetch/timer globals exist. Bash is an explicit native capability through normal middleware; the fixture runs printf in a temporary directory.

One startup `Limits` value controls the VM policy. Defaults: 2-second deadline, 64 MiB QuickJS heap, 128 MiB linear memory, 256 KiB QuickJS stack, 512 KiB Wasmtime stack, 2 billion fuel yielding every 100,000 instructions, 64 KiB source/native arguments, 4 MiB bridge and serialized output, 4 KiB diagnostics (startup minimum 64 bytes), 2 MiB decoded image, 1,024 blocks, 32 calls and 32 images. Encoded image size derives from the decoded limit. Per-call options only lower the configured ceilings; small adversarial fixtures use an explicit small Limits profile. Host checks enforce bounds independently of guest helpers. Fuel yields allow single-worker Tokio cancellation during CPU loops. Cancellation drops the owned host future and Store. Completed native effects survive script errors; partial script output is discarded.

## Hegel correction and current evidence

Earlier reports incorrectly identified the native engine pin as 0.47.4 and called it unavailable. That was our setup mistake: cached frontend `hegeltest` 0.47.4 pins native `hegeltest-c =0.43.7`. With DOCS_RS and HEGEL_C_LIB_DIR unset and nested Cargo inheriting offline/jobs settings, normal engine build and version checks pass. No dependency pin changed. Earlier failed/skipped attempts remain historical evidence.

`evidence/readiness-final/summary.json` records final results; full logs and earlier checkpoints remain in the local handoff. The earlier canonical suite passed 442 tests; the readiness follow-up full workspace suite passed 445 tests across 47 targets, no failures/ignores/filters, including Hegel, localhost provider mocks and the actual WASM guest. Final runtime integration includes 52 main fixture cases, two 2 MiB media-boundary cases, single-worker CPU cancellation and a direct-native gate test. The large media fixture is a PNG-signature byte payload, not a full-decoder test. Linux ARM64 runtime-library compile check passes with checksum-verified official Zig providing Linux headers. No Linux runtime was available. Rust 1.91.0 native library check passes; runtime execution tests used Rust 1.95. Final workspace check and strict Clippy pass; both workspace doc tests (2) and warning-free rustdoc pass, as do guest Clippy and both format checks. Updated Linux ARM64 compile and native Rust 1.91 library checks pass.

## References and limits

Official Pi reference: [commit 28dcce2](https://github.com/earendil-works/pi/tree/28dcce2ba45ce4a9efeb0f5b686f0be830fd89b9), [codemode docs](https://pi.dev/docs/latest/codemode). The [rquickjs 0.14 README](https://raw.githubusercontent.com/DelSkayn/rquickjs/v0.14.0/README.md) supports the target. Returned Promises are rejected; initial bindings are synchronous. No persistent JS store, discovery, observer migration or context-retention feature is included.

Native allocations and independently spawned tasks are outside WASM bounds and remain the native tool's responsibility. Image checks enforce strict base64, MIME, sizes and signatures, not full image decoding. Declaration rendering is conservative and does not type-check JavaScript. Module compilation is synchronous initialization. This is a bounded feasibility spike, not a production sandbox audit; Linux execution and distribution/policy decisions remain acceptance work.
