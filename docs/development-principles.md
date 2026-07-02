# Development Principles

These principles are the default decision framework for Keydo.

1. Design for the ideal future state.
   Do not preserve known-bad patterns; optimize for the architecture Keydo should become.
2. Prioritize clean, maintainable design over backward compatibility.
   In this phase, pay down design debt immediately instead of encoding it into stable interfaces.
3. Default to generic, composable extension points.
   Avoid one-off paths for specific widgets or plugins; build reusable primitives and plugin seams.
4. Treat developer experience as a core requirement.
   Keep APIs, events, and contracts explicit, consistent, and predictable across core and plugin surfaces.
5. Make constraints and evolution paths explicit.
   Document non-negotiable guarantees, where they are enforced, failure behavior, and how the design can evolve safely.
