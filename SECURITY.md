# Security

## Reporting a vulnerability

Report vulnerabilities privately through GitHub: on the repository's Security tab, choose
"Report a vulnerability". Do not open a public issue for one. Include the affected crate and
commit, and a reproduction if you have one.

## Security model

The library runs what the model asks for. A tool call is the model's choice, and every tool acts
with the authority of the process that registered it. Constraining tools is the application's
job: give an agent only the tools it needs, and gate calls with tool middleware where it matters.

- `harness-tools` is not a sandbox. `bash` runs `bash -c` with the host process's authority and
  environment, minus the names the caller removes, and the file tools read and write any path the
  process can reach. Run them in a container or VM when the model or its input is untrusted.
- `harness-codemode` runs model-written JavaScript in a fresh WebAssembly instance per call,
  bounded by `VmLimits`; its crate documentation says what a program can reach. The tools it calls
  act with their own authority, as above. A program that escapes the instance, reaches host
  memory, or exceeds a `VmLimits` bound is a vulnerability; report it as one.
- A provider sends its credential only to the endpoint it is built with, and keeps it out of its
  `Debug` output. A credential that reaches an event, the journal or another endpoint is a
  vulnerability.
- A journal stores every message of every agent's history in plaintext: prompts, model replies,
  file contents the tools read and command output. Treat a journal file or database as being as
  sensitive as the data your tools can read.
