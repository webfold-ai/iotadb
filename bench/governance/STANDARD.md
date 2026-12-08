# The Governance Standard (repo-agnostic)

Source of truth: the webfold repository's PR #3, branch `feat/dod-acceptance-criteria-governance`
(commit `1b07d84`, **open, not merged** as of 2026-09-29). This document extracts the
normative standard from that PR's `AGENTS.md` and generalizes it so any repository in the stack can
adopt and be checked against it. Every rule below cites the exact PR section it was pulled
from. Nothing here is invented — where the PR text itself has a defect (see §7), that
defect is called out rather than silently "fixed" in the extraction.

This document is descriptive of the standard; `bin/governance-check` is the
enforcement. A rule that the checker cannot mechanically verify is marked **(manual)**.

---

## 1 · The Five DoD Pillars

*Source: PR #3 `AGENTS.md` §4 "The Definition of Done (DoD) Standard".*

No task, wave, PR, or milestone may be closed or merged without satisfying all applicable
pillars.

### Pillar 1 — Primary Artifact Grounding (Executable Code)
Real, functional implementation that is actively wired into the build, runtime, or test
pipeline. Disconnected files, uncalled functions, stubs, and mock paths are prohibited.
Layer stratification is respected: downward-only invocation authority between architectural
layers. *(manual — "is this code load-bearing" is not fully mechanizable; the checker's
proxy is Pillar 5's build/test/perimeter gates passing on real source.)*

### Pillar 2 — Non-Vacuous Verified Contracts & Algorithmic Bounds
Explicit admissible domain and partiality (`Option`, `Result`, checked bounds).
Preconditions are independently verified as satisfiable — non-vacuous. Deterministic
complexity guarantees are stated per algorithmic kernel (e.g. webfold's streaming lexer is
$O(N)$ time / $O(D)$ space with $D \le 64$; its SSRF predicate is $O(1)$ time and space).
*(manual — complexity claims are architecture-specific; the checker verifies the DoD
document states pillar-2-shaped claims, not that they are individually true.)*

### Pillar 3 — Formal Verification via Aeneas / Lean 4
Core algebraic kernels must resolve to formal Lean 4 theorems. Rust is translated via
Charon + Aeneas into pure Lean models (`extract_algebra.rs` → `*Math.lean`), then proved in
a sibling proofs file. Proofs must build cleanly (`lake build`) with **0 axioms** and
**0 sorries**. *(mechanical — checker requires `proof/lakefile.lean`, runs `lake build`
when `lake` is on `PATH`, and greps every `.lean` file for `sorry`/`axiom` tokens.)*

### Pillar 4 — Falsifiable Verification Gates & Negative Mutation Controls
Positive tests cover nominal and boundary cases. For every critical invariant, an injected
fault ("mutant") must turn the gate RED; restoring clean source must return it to GREEN.
A test that passes regardless of mutation has zero evidentiary weight and is rejected.
Protocol: **BASELINE GREEN → MUTANT RED → RESTORE GREEN**. *(mechanical — checker requires
`tools/<name>/controls.sh` to contain mutation + restore + red/green evidence; it does not
itself re-run the mutation, since that mutates the target repo's source tree.)*

### Pillar 5 — Clean System Pass & Bounded Trusted Perimeter
Clean pass across `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets
--locked -- -D warnings` (zero warnings; `|| true` forbidden), and `cargo test --workspace
--locked`. Structural bounds: owned source files ≤ 1,500 physical lines (unless listed in
`exempt.txt`); directory fanout ≤ 12 immediate source files per directory (unless listed in
`exempt.txt`). *(mechanical — checker re-implements the perimeter audit; the
fmt/clippy/test triad is verified by requiring `tools/<name>/check.sh` to invoke them, not
by re-running a full workspace build itself.)*

### Pillar 5b — Measured Efficiency / Performance Acceptance
*Note: the PR text numbers this pillar "5" a second time — see §7, Known Defect 1.*
Milestones claiming throughput, latency, or memory improvements must give reproducible
numbers: workload, hardware, repetitions, wall time, CPU time. A number without a baseline
is a hypothesis, not evidence. *(mechanical proxy — checker greps README/docs for
performance-claim shapes (`Nx`, `N%`, "faster") and requires a sibling evidence pointer;
it does not verify the number itself.)*

---

## 2 · Evidence Grades

*Source: PR #3 `AGENTS.md` §3 "Evidence Grades".*

| Grade | Meaning | Rule of evidence |
|---|---|---|
| `tested` | An automated test executed on the real build path; pass output read. | A test that cannot fail has zero evidentiary weight. |
| `measured` | A benchmark or timing command ran on a named machine, metric, scope. | A number from documentation is a hypothesis until re-measured. |
| `anchor` / `model` | A domain mapping or structural assumption; true as a design mapping, not a correctness proof. | A citation to documentation or an external repo is a pointer, NOT evidence. |

**(manual)** — grading an individual claim's evidence tier requires reading the claim in
context; the checker's mechanical proxy is Pillar 5b's claims-discipline grep (§1).

---

## 3 · The Arc Block

*Source: PR #3 `AGENTS.md` §2 "The Engineering Lifecycle → Arc Block".*

Emitted before the first edit, retained in the task plan, and included in the commit
message body for any change touching `src/` or `Cargo.toml`:

```text
SCOPE:      owned files, change and completion condition — one line
REGISTER:   local obligation (security / crawl / parser / perf / cli); exclusions
REFERENCE:  absolute path read, or NONE - inventing
GATE:       command, cwd, observed red output, numeric wall-clock budget
GRADE:      evidence grade (tested | measured | anchor) and before/after result
```

The checker enforces the three most load-bearing lines — `SCOPE:`, `REGISTER:`, `GATE:` —
against recent commit history touching `src/` or `Cargo.toml`. `REFERENCE:` and `GRADE:`
are noted when present but not required to pass, since not every commit changes an
external-fact claim or has a re-measurable grade. **This check is warn-only by default**
(commit history is often inherited/pre-existing and rewriting it is out of scope for a
conformance checker); pass `--strict` to make missing Arc Blocks a hard failure.

---

## 4 · Acceptance Criteria

*Source: PR #3 `AGENTS.md` §5.*

### 4.1 Task Acceptance Criteria
A task is accepted iff: it touches ≤ 3 files; it includes an Arc Block in the commit
message; the focused gate command exits 0; an accompanying negative mutation control
demonstrates falsifiability; all applicable DoD pillars hold. **(manual)** — "touches ≤ 3
files" and "focused gate" are per-task judgments the checker does not evaluate; the
checker validates the repo-wide preconditions (pillars 3–5) that make task-level
acceptance possible.

### 4.2 Pull Request Acceptance Criteria
A PR is accepted iff: `tools/<name>/check.sh` exits 0; `tools/<name>/controls.sh` exits 0;
all unit/integration/stress tests pass; no new unacknowledged exemptions are added to
`exempt.txt`; the PR description includes the Arc Block and DoD checklist. **(mechanical,
partial)** — the checker verifies the two scripts exist and are structurally correct
(§1 Pillars 3–4 checks); it does not execute `controls.sh` itself (that would mutate the
target repo's working tree) and does not read PR descriptions (no PR API access).

### 4.3 Release Acceptance Criteria
A release is accepted iff: all PR criteria pass on the release commit; documentation
reflects current truth; benchmark claims are verified and reproducible; zero unaddressed
security or correctness risks remain open. **(manual)** — "documentation reflects current
truth" and "zero unaddressed risks" are not mechanically decidable; the checker's proxy is
the claims-discipline grep (§1, Pillar 5b) plus the mechanical checks feeding into 4.2.

---

## 5 · What "conformant" means for a repository in the stack

A repo is **conformant** when `governance-check` exits 0 with all seven checks at
`PASS`, `N/A` (structurally inapplicable — e.g. no `src/` tree to audit), or `SKIP`
(explicitly disabled by flag). `WARN` (claims discipline, Arc Block by default) does not
block exit 0 but is never suppressed from output — a claim without a receipt or a missing Arc
Block is surfaced every run, not silently dropped.

| # | Check | Pillar | Default mode |
|---|---|---|---|
| a | `AGENTS.md` has a structured DoD section | 1–5b (existence of the standard) | blocking |
| b | `proof/` + `lakefile.lean`, 0 axioms / 0 sorries, `lake build` if available | 3 | blocking |
| c | `tools/<name>/check.sh` references fmt/clippy -D warnings/test/proof gate | 5 | blocking |
| d | `tools/<name>/controls.sh` implements BASELINE→MUTANT→RESTORE | 4 | blocking |
| e | file-length (≤1500) / dir-fanout (≤12) perimeter audit, `exempt.txt`-aware | 5 | blocking |
| f | performance claims in README/docs have a sibling evidence pointer | 5b | warn (`--strict-claims` to block) |
| g | last N commits touching `src/`/`Cargo.toml` carry SCOPE/REGISTER/GATE | Arc Block | warn (`--strict-arc` to block) |

---

## 6 · Why blocking vs. warn-only

Checks a–e gate on artifacts whose absence means the standard was never adopted at all
(no DoD doc, no proof scaffold, no gate script, no control script, no perimeter budget).
Checks f–g gate on *ongoing discipline* within an already-adopted standard — a repo can
correctly adopt the standard on day one and still accumulate a claim without a receipt or an
under-documented commit without the adoption itself being false. Making f–g blocking by
default would conflate "never adopted this standard" with "slipped once while following
it," which is a different failure and needs a different remediation (fix the claim / amend
the commit message convention going forward) than the first (build the missing scaffold).

---

## 7 · Known defects in the PR #3 source text

Documented here rather than silently corrected, per this standard's own evidence
discipline (§2 — a citation is a pointer, not evidence; a defect in the pointer should be
named, not papered over):

1. **Duplicate pillar numbering.** PR #3 `AGENTS.md` §4 labels both "Clean System Pass &
   Bounded Trusted Perimeter" and "Measured Efficiency / Performance Acceptance" as
   **"Pillar 5."** This extraction calls the second one "Pillar 5b" (§1) to keep them
   distinct without renumbering the source. `governance-check`'s AGENTS.md check
   (a) therefore matches on the five *conceptual* categories, not on literal "Pillar N"
   ordinal text, so it does not penalize a target repo for reproducing this same
   duplicate-5 numbering.
2. **`proof/` predates the PR.** On `webfold`'s `main` branch, `proof/lakefile.lean`,
   `WebfoldMath.lean`, and `WebfoldProofs.lean` already exist — PR #3 adds `AGENTS.md`,
   `tools/webfold/{check.sh,controls.sh}`, and `exempt.txt`, not the proof scaffold itself.
   The DoD document's Pillar 3 language reads as if the whole proof pipeline is new; the
   checker does not assume that, since it evaluates `proof/` independently of whether
   `AGENTS.md` exists (see FIRST-RUN.md — `webfold`@main passes check (b) while failing
   (a), (c), (d)).
