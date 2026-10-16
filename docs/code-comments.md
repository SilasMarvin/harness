# Code comments

A comment exists only to make the code easier to understand. If it does not, delete it.

- It is about the code next to it: what that code does that is not obvious, and its contract.
- It describes the code as it is now. No plans, history, or `TODO`s; open work goes in
  [`TODO.md`](../TODO.md).
- It does not restate the code.
- It does not list things that change elsewhere, such as callers or callsites.
- It does not claim an invariant the code does not enforce.

Doc comments on a tool's input and output types are different: they become the descriptions in
the schema the model reads. Write them for the model, and put notes for developers in `//`
comments.

The test: a reader who has never seen this codebase reads the comment first. Is it quick to skim,
and does it make sense?
