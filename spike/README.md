# Local combined async / Writer candidate

Read [ASYNC_WRITER_INTEGRATION.md](ASYNC_WRITER_INTEGRATION.md) and its
[final validation summary](evidence/async-writer-integration/summary.json) for
this checkout's source, guest, provenance, tests and exact limits. This graph
includes the separate Writer commits and the final-serialization rejection fix.
It is a local candidate awaiting final independent review; no push is authorized.

The following notes describe the preserved async input before Writer/P2
integration. Their source hashes, guest hash and counts are historical here.

# Local WASM code-mode spike

The current branch implements genuine Promise bindings and native/TaskTool
overlap. Read [ASYNC_REVIEW.md](ASYNC_REVIEW.md) for its source, examples,
ownership contract, reproduction and evidence. Run `./spike/run-async.sh`.
The text below records the historical synchronous checkpoint only; its test
counts, imports and artifact do not validate the current async revision.

The historical canonical API and synchronous runtime evidence remain in
[CANONICAL_CONTENT_REVIEW.md](CANONICAL_CONTENT_REVIEW.md) and
[evidence/readiness-final](evidence/readiness-final). The original synchronous
artifact and manifest are retained separately; use the async artifact with this
branch's runtime.
