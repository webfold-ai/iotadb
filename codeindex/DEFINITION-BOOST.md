# Definition boost — why 32, and what it is not

**Question.** A BM25 index over a repository answers *where is this discussed* when the caller asked
*where is this defined*. Term frequency cannot tell the two apart: a test file that asserts on
`WidgetIndex` twelve times out-ranks the one line that declares it.

**Answer taken.** Not a second index and not a field-weighted schema — the engine has one segment
format and adding a "definition" field would change it. The indexed *copy* of a chunk carries the
identifiers of its own definition lines **32 times**, so the declaration's chunk scores like a
document that mentions the symbol densely. The file itself is untouched; `expand_for_index` is the
only place this happens, and it is documented as a ranking signal, not a parse.

Why the whole line-shape and not a parser: `pub struct Foo<T>`, `impl<'a> Foo`, `fn foo`, `const Q`,
`type Row = …`, `mod folder` are eleven keyword shapes. Anything richer (a real AST) belongs to
`difffold`, which already has one, and this crate must stay usable on a tree it cannot fully compile.

**The measurement** (iotadb `762d121`, 482 files → 1,961 chunks of 120 lines with 20-line overlap;
ground truth = the file containing the symbol's definition, found by `rg` on a definition-line
regex):

| boost | precision@1 (8 symbols, one definition site each) |
|---|---|
| 0 | 4/8 |
| 8 | 6/8 |
| 16 | 6/8 |
| **32** | **7/8** |
| 64 | 7/8 |

The sweep was run by rebuilding the index at each value — 839 ms a build, so the whole sweep cost
under a minute. That is the point of the fold being cheap: tuning is measurement, not a training
run.

**Why 32 and not 64.** They measure the same (7/8), so 32 is the smallest value that reaches the
plateau — and the plateau is the finding: past ~32 the remaining miss is ground truth, not ranking.
The corpus and revision are named so the sweep can be re-derived rather than trusted.

**What it costs.** A chunk with a definition has its token count inflated by up to
`32 × (identifiers on its definition lines)`, which raises `avgdl` slightly for the whole segment.
That is a real effect on other queries, and it is why this is a documented constant and not a
tunable buried in the walk config.

**What would replace it.** A definition-site *field* in the segment format, if the format ever grows
one; or the AST that `difffold` already produces, which would make the signal exact instead of
line-shaped. Until then this is the honest 90%: cheap, deterministic, and measured.
