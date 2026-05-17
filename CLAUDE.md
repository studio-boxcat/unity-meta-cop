# unity-meta-cop

> **Related:** [`unity-path-rules`](../unity-assetdb/crates/unity-path-rules) (shared Unity importer predicates) · `meow-tower/lefthook.yml` (consumer).

Pre-commit hook that verifies Unity `.meta` files stay paired with their assets
in a staged commit. Run with no arguments inside a Unity project's git working
tree.

```sh
cargo install --path .          # → ~/.cargo/bin/unity-meta-cop

# Wire from a lefthook.yml pre-commit step:
#   meta-pairing:
#     run: unity-meta-cop
```

## What it checks

For every staged add/delete under `Assets/` or `Packages/<pkg>/` (depth ≥ 2):

- **Added asset** must have its sibling `<path>.meta` staged in the same commit.
- **Added `.meta`** must have its asset (file *or* folder with tracked content)
  staged in the same commit.
- **Deleted asset** must drop its sibling `.meta` (no orphan metas left tracked).
- **Deleted `.meta`** must have its target also gone from the index.

Renames are flattened to delete-of-src + add-of-dst so the checks fire on both
ends; copies emit just the add. Modify / type-change are ignored — meta pairing
isn't affected by content edits.

## Ignore rules

Sourced from [`unity-path-rules`](../unity-assetdb/crates/unity-path-rules) so
the rules match what Unity's importer itself skips:

- Hidden segments anywhere in the path — `.foo` / `foo~`.
- Contents of opaque plugin folders — `*.androidlib` / `*.androidpack` / `*.aar`.
  The folder itself (and its `.meta`) are still checked; only its contents are
  skipped (Unity hands them to Gradle untouched).

Tool-specific exclusions stay out of scope — e.g. unity-assetdb drops `.asmdef`
/ `.md` from its name pool, but those *do* carry Unity `.meta` files, so the
pairing check honors them.

## Exit codes

- `0` — no pairing issues (or no staged changes in scope).
- `1` — pairing issues found; offending paths printed to stderr.
- `2` — internal error (git invocation failed, non-UTF-8 path in index, …).

## Source of truth

- Staged diff: `git diff --cached --name-status -z`.
- Post-staging snapshot (for "is the sibling in this commit?"): `git ls-files --cached -z`.
