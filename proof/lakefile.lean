import Lake
open Lake DSL

package s3chaosProof where
  leanOptions := #[
    { name := `autoImplicit, value := false },
    { name := `warningAsError, value := true }
  ]

-- Aeneas's Lean backend is not vendored. It is symlinked into `target/aeneas/`
-- (the layout the pinned aeneas release unpacks to) so this fixed relative
-- `require` resolves. To use a different installation: `AENEAS_HOME=/path/to/aeneas proof/regen.sh`.
require aeneas from "../target/aeneas/backends/lean"

@[default_target]
lean_lib S3Chaos where
  roots := #[`S3Chaos, `S3ChaosProofs]
