# Code Comments

Code comments are meant to do exactly one thing: make the code easier to understand.

If a comment does not make the code easier to understand it should not exist. That includes `TODO`s: open work goes in [`TODO.md`](../TODO.md).

A good comment:
- is directly about the code it is around
- only refers to the present state of the code
- is succinct

A bad comment:
- references plans or non-existent invariants
- reiterates what the code does verbatim
- accrues debt by explicitly listing things that change like callsites, etc...

A litmus test: "If I have never seen this codebase and this comment is the first thing I read, is it easy to skim and does it make sense?"
