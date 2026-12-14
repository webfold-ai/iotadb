# Release path

iotaDB releases through caretaker, the house release tool that replaced release-plz. There is no
`release-plz.toml` and no `cliff.toml` in this repository, and no release-plz job in
`.github/workflows/`.

## The steps

1. **Plan.** `caretakers-bump plan` (the `caretaker-bump` package) reads the history and the
   registry and prints what the next release would be. It folds the conventional commits since the
   latest reachable tag into a semver bump, reads the version the workspace `Cargo.toml` declares,
   and drafts the `CHANGELOG.md` section. It mutates nothing. When
   `.caretaker/release-targets.toml` names a registry target, `plan` also reads that registry and
   fails closed if a published version is ahead of git history.
2. **Apply, on the owner's word.** `caretakers-bump apply` rewrites the version in `Cargo.toml`,
   refreshes `Cargo.lock`, prepends the `CHANGELOG.md` section, commits and cuts the tag. It does
   the same registry check as `plan` and refuses to cut a tag the registry does not agree with.
   Signing is the default: an unsigned annotated tag (`--no-sign`) must be asked for, never fallen
   back to. Until a post-quantum signing key exists the release is asked for unsigned, the
   terredactal precedent.
3. **Tag what main declares.** `.github/workflows/release-on-main.yml` ("Tag the release main
   declares") reads the version on the default branch and tags that commit `v<version>` when the
   remote does not already carry the tag. It is the tagger of what main declares, not the bump: the
   bump is a reviewed pull request. A tag pushed with the workflow token does not start another
   workflow, and with no `release.yml` in the tree the tag is the release.
4. **Publish.** Every iotadb crate is `publish = false` today and the repository builds no image,
   so nothing is published. Crates start publishing when Orca item 534 flips `publish`.

## Registry targets

`.caretaker/release-targets.toml` is optional. It is absent today because iotadb has no registry
target: no crate is published and no image is pushed. The guard then reads as "no targets
configured" and both `plan` and `apply` proceed on git history alone.

When a target exists (item 534 for crates.io, or an image registry), add one entry per target:

```toml
[[target]]
registry = "crates.io"          # or "docker.io", "ghcr.io"
repository = "<owner>/<name>"
# tag_prefix = "v"              # optional
```

Both `plan` and `apply` then read that registry anonymously and fail closed with a named reason:
`registry-ahead-of-history` (a published semver is ahead of what history earned),
`registry-tag-history-never-earned` (a published `vX.Y.Z` has no matching remote git tag), or
`registry-unverified` (the registry could not be read; `apply` permits that only with an explicit
`--allow-unverified-registry "<reason>"`, recorded in the commit and the signed evidence receipt).
A registry that is ahead of history is healed by deleting the offending registry tag, never by
moving or fabricating a git tag.

## What stays

`.github/workflows/release-on-main.yml` is untouched by the release migration. The bump and the
tag themselves wait on the owner's decision recorded on Orca item 426.
