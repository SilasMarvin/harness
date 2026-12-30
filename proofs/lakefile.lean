import Lake
open Lake DSL

package «harness-proofs» where
  leanOptions := #[⟨`warningAsError, true⟩, ⟨`autoImplicit, false⟩]

-- `mise run prove` links Aeneas's pinned release, which holds its Lean library, here.
require aeneas from ".lake/aeneas/backends/lean"

/-- What Aeneas translates `harness-kernel` to. -/
@[default_target] lean_lib Generated where
  globs := #[.submodules `Generated]

/-- The history rules, and the proofs that the kernel keeps them. -/
@[default_target] lean_lib History where
  globs := #[.submodules `History]
