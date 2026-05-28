# unity-meta-cop

> **Related:** [`unity-path-rules`](../unity-assetdb/crates/unity-path-rules) (shared Unity importer predicates) · [`unity-assetdb::register`](../unity-assetdb/src/register.rs) (`.meta` synthesis primitives) · `meow-tower/lefthook.yml` (consumer).

Pre-commit hook that **auto-fixes** Unity `.meta` pairing in a staged commit:
synthesizes missing metas, prunes orphaned ones, and reports anything that
can't be safely auto-fixed. Run with no arguments inside a Unity project's git
working tree.

```sh
cargo install --path .          # → ~/.cargo/bin/unity-meta-cop

# Wire from a lefthook.yml pre-commit step:
#   meta-pairing:
#     run: unity-meta-cop
```

## What it does

For every staged add/delete under `Assets/` or `Packages/<pkg>/` (depth ≥ 2):

**Auto-fixed silently (no commit blocked):**

- **Added asset without `.meta`** → synthesize a fresh `.meta` (random 128-bit
  guid + extension-derived importer kind via `unity-assetdb::register`) and
  `git add` it.
- **Added asset in a new folder** → also synthesize `<folder>.meta`
  (`folderAsset: yes`) for each ancestor dir that doesn't already have one in
  the index. Walks top-down so nested new dirs all get covered in one pass.
- **Deleted asset with leftover `.meta`** → `git rm --quiet` the orphan.
- **Deleted last file in a folder** → if `<folder>.meta` is now an orphan,
  `git rm` it too.

**Reported as manual fixes (exit 1):**

- **Added `.meta` whose target doesn't exist** — can't conjure the asset.
- **Deleted `.meta` whose target is still tracked** — the original guid is
  lost; user must restore the meta manually or also delete the asset.

Renames flatten to delete-of-src + add-of-dst so both ends get the auto-fix
treatment. Modify / type-change are skipped — meta pairing isn't affected by
content edits.

## Performance

Synthesis uses only the pure primitives from `unity-assetdb::register`
(`generate_guid`, `importer_for_path`, `render_meta`) — no asset-db touch, no
lock, no DB round-trip. Per missing meta: one file write + one entry to a
batched `git add`. Even 100 missing metas finish well under 100ms.

## Ignore rules

Sourced from [`unity-path-rules`](../unity-assetdb/crates/unity-path-rules) so
the rules match what Unity's importer itself skips:

- Hidden segments anywhere in the path — `.foo` / `foo~`.
- Contents of opaque plugin folders — `*.androidlib` / `*.androidpack` /
  `*.aar`. The folder itself (and its `.meta`) are still tracked; only its
  contents are skipped (Unity hands them to Gradle untouched).

Tool-specific exclusions stay out of `unity-path-rules` scope — e.g.
unity-assetdb drops `.asmdef` / `.md` from its name pool, but those *do*
carry Unity `.meta` files as far as the importer is concerned.

`META_EXEMPT_EXTS` (`main.rs`): extensions whose metas the project git-ignores
(`.md` / `.tps`). meta-cop neither requires, synthesizes, nor flags their
pairing. `.tpsheet` is intentionally excluded — its TPSheetImporter `_prefix`
is live config, so its meta stays paired.

## Exit codes

- `0` — no issues, or every issue was auto-fixed.
- `1` — manual-fix issues remain (reported on stderr).
- `2` — internal error (git invocation failed, non-UTF-8 path in index, fs
  write failed, …).

## Source of truth

- Staged diff: `git diff --cached --name-status -z`.
- Post-staging snapshot (for "is the sibling in this commit?"): `git ls-files --cached -z`.
- Repo root for relative path resolution: `git rev-parse --show-toplevel`.
