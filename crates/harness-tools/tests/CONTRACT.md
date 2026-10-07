# Pi 0.84.4 compatibility fixtures

Source: earendil-works/pi commit b79e4cc834970cca69daebffab7df1da7d1e52c4,
packages/coding-agent/src/core/tools. MIT attribution: ../LICENSE.pi.

Frozen acceptance contract before running the Rust port:

- Input schemas and names read(path, offset?, limit?), write(path, content),
  edit(path, edits[{oldText,newText}]), bash(command, timeout?). Pi descriptions.
- Read: one-based offsets, plain text, JS split/slice behavior, trailing newline,
  2000 lines/51200 UTF-8 bytes, whole-line head truncation, exact continuation
  notices, oversized first line, beyond-EOF error, no whole-file size rejection.
- Bash: combined streams, independent cwd, optional seconds/no default timeout,
  finite positive timeout <=2147483.647, 2000 lines/51200 bytes tail truncation,
  UTF-8 chunk boundaries, complete spill log, exact empty/nonzero/abort/timeout
  text, Unix process-group cancellation and post-exit idle pipe grace.
- Write: recursive parents, overwrite, JS string-length success count,
  per-canonical-file serialization shared with edit, cancellation settles I/O.
- Edit: original-file matching, reject missing/ambiguous/overlapping/empty/no-op
  edits before mutation; BOM/CRLF preservation, Pi fuzzy normalization with
  untouched lines preserved, exact success/error strings.
- Images: magic-based jpeg/png/gif/webp/bmp, APNG exclusion, 2000-pixel resize,
  <4.5MiB base64, Pi note/coordinate mapping, BMP conversion, invalid-image note.
- Results use existing Content for both model and UI. Pi’s separate UI diff/patch
  and truncation metadata are intentionally omitted; full-output log paths stay
  in the ordinary Bash text. No hidden metadata or core API changes.
- Caller configuration can remove explicit environment variable names; default library behavior inherits the environment.
  cwd is not confinement; absolute paths and same-user privileges remain.

Fixtures generated from Pi's installed 0.84.4 pure helpers are committed as an
oracle. Temporary-file integration tests use synthetic data only. No live Pi,
model, credentials, external network or user files are exercised.

Image decoding and resizing use Rust image codecs rather than Pi’s Photon codec;
encoded bytes may differ while formats, size limits, and coordinate notes follow
the same contract.
