//! Pre-commit hook: keep Unity `.meta` files paired with their assets in
//! a staged commit, auto-fixing the cases we can.
//!
//! For every staged add/delete inside `Assets/` or `Packages/<pkg>/`:
//!
//! - **Added asset, no sibling `.meta`** → synthesize one (fresh guid,
//!   importer-for-extension) and stage it. Also walks ancestor folders
//!   and synthesizes folder metas for any new directory along the way.
//! - **Deleted asset, sibling `.meta` still tracked** → `git rm` the
//!   orphan meta. Same for folder metas left behind by an emptied dir.
//! - **Added `.meta` with no target** / **deleted `.meta` with target
//!   still tracked** → reported as manual fixes (can't safely synthesize
//!   the missing asset or restore a lost guid).
//!
//! Ignore rules come from `unity-path-rules`; synthesis primitives come
//! from `unity-assetdb::register`.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};
use unity_assetdb::register::{generate_guid, importer_for_path, render_meta};
use unity_path_rules::{is_opaque_plugin_dir, is_unity_hidden};

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("unity-meta-cop: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<bool> {
    let diff = git_name_status()?;
    let changes = parse_name_status(&diff);
    if changes.is_empty() {
        return Ok(true);
    }

    let index = git_index()?;
    let dirs = build_dirs(&index);
    let plan = build_plan(&changes, &index, &dirs);

    if plan.is_empty() {
        return Ok(true);
    }

    // Apply fixes from the git toplevel — paths in the diff are
    // toplevel-relative, and the hook may run from a subdirectory.
    let toplevel = git_toplevel()?;
    let applied = apply_fixes(&plan, &toplevel)?;

    if !applied.is_empty() {
        eprintln!("unity-meta-cop: auto-fixed {} meta pairing issue(s):", applied.len());
        for msg in &applied {
            eprintln!("  {msg}");
        }
    }

    if plan.manual.is_empty() {
        return Ok(true);
    }

    let mut manual = plan.manual.clone();
    manual.sort();
    manual.dedup();
    if !applied.is_empty() {
        eprintln!();
    }
    eprintln!(
        "unity-meta-cop: {} issue(s) need manual fix:",
        manual.len()
    );
    for line in &manual {
        eprintln!("  {line}");
    }
    Ok(false)
}

// ---------- change model ---------------------------------------------------

#[derive(Debug)]
enum ChangeKind {
    Added,
    Deleted,
}

#[derive(Debug)]
struct Change {
    kind: ChangeKind,
    path: String,
}

// ---------- plan ----------------------------------------------------------

/// All variants operate on `.meta` files; the `Meta` postfix is implicit.
#[derive(Debug)]
enum Fix {
    /// Write `<asset>.meta` next to `asset` and stage it.
    SynthFile(String),
    /// Write `<folder>.meta` next to `folder` (with `folderAsset: yes`) and stage it.
    SynthFolder(String),
    /// `git rm` an orphan `.meta` left behind by a deleted asset/folder.
    RemoveOrphan(String),
}

#[derive(Debug, Default)]
struct Plan {
    fixes: Vec<Fix>,
    manual: Vec<String>,
}

impl Plan {
    fn is_empty(&self) -> bool {
        self.fixes.is_empty() && self.manual.is_empty()
    }
}

fn build_plan(changes: &[Change], index: &HashSet<String>, dirs: &HashSet<String>) -> Plan {
    let mut plan = Plan::default();
    // Dedupe across multiple files in the same new folder, or multiple
    // deletes that all orphan the same folder meta.
    let mut synth_folder_seen: HashSet<String> = HashSet::new();
    let mut remove_folder_seen: HashSet<String> = HashSet::new();

    for c in changes {
        let path = &c.path;
        if !in_scope(path) || is_ignored(path) || is_meta_exempt(path) {
            continue;
        }
        let is_meta = path.ends_with(".meta");

        match c.kind {
            ChangeKind::Added => {
                if is_meta {
                    let target = strip_meta(path);
                    if !index.contains(target) && !dirs.contains(target) {
                        plan.manual.push(format!(
                            "{path} — orphan meta: target `{target}` not staged"
                        ));
                    }
                    continue;
                }
                let meta = format!("{path}.meta");
                if !index.contains(&meta) {
                    plan.fixes.push(Fix::SynthFile(path.clone()));
                }
                // Folder metas for any new ancestor along the way.
                for ancestor in in_scope_ancestors(path) {
                    let folder_meta = format!("{ancestor}.meta");
                    if !index.contains(&folder_meta)
                        && synth_folder_seen.insert(ancestor.to_owned())
                    {
                        plan.fixes
                            .push(Fix::SynthFolder(ancestor.to_owned()));
                    }
                }
            }
            ChangeKind::Deleted => {
                if is_meta {
                    let target = strip_meta(path);
                    if index.contains(target) || dirs.contains(target) {
                        plan.manual.push(format!(
                            "{path} — meta deleted but `{target}` still tracked \
                             (restore the meta manually — guid is lost)"
                        ));
                    }
                    continue;
                }
                let meta = format!("{path}.meta");
                if index.contains(&meta) {
                    plan.fixes.push(Fix::RemoveOrphan(meta));
                }
                // If this delete emptied an ancestor folder, its
                // `<folder>.meta` is now an orphan — clean it up too.
                for ancestor in in_scope_ancestors(path) {
                    let folder_meta = format!("{ancestor}.meta");
                    if index.contains(&folder_meta)
                        && !dirs.contains(&ancestor)
                        && remove_folder_seen.insert(ancestor.clone())
                    {
                        plan.fixes.push(Fix::RemoveOrphan(folder_meta));
                    }
                }
            }
        }
    }
    plan
}

// ---------- fix execution -------------------------------------------------

fn apply_fixes(plan: &Plan, toplevel: &Path) -> Result<Vec<String>> {
    let mut messages: Vec<String> = Vec::new();
    let mut to_add: Vec<String> = Vec::new();
    let mut to_remove: Vec<String> = Vec::new();

    for fix in &plan.fixes {
        match fix {
            Fix::SynthFile(asset) => {
                let meta_rel = format!("{asset}.meta");
                let meta_abs = toplevel.join(&meta_rel);
                write_file_meta(Path::new(asset), &meta_abs)
                    .with_context(|| format!("synthesize {meta_rel}"))?;
                messages.push(format!("+ {meta_rel} (synthesized)"));
                to_add.push(meta_rel);
            }
            Fix::SynthFolder(folder) => {
                let meta_rel = format!("{folder}.meta");
                let meta_abs = toplevel.join(&meta_rel);
                write_folder_meta(&meta_abs)
                    .with_context(|| format!("synthesize {meta_rel}"))?;
                messages.push(format!("+ {meta_rel} (synthesized folder)"));
                to_add.push(meta_rel);
            }
            Fix::RemoveOrphan(meta) => {
                messages.push(format!("- {meta} (orphan removed)"));
                to_remove.push(meta.clone());
            }
        }
    }

    // Bulk-stage in one git invocation each. `git rm` chatters by
    // default; quiet it since we already render our own summary.
    if !to_add.is_empty() {
        git_run(&["add"], &to_add)?;
    }
    if !to_remove.is_empty() {
        git_run(&["rm", "--quiet"], &to_remove)?;
    }
    Ok(messages)
}

fn write_file_meta(asset: &Path, meta_abs: &Path) -> Result<()> {
    let guid = generate_guid().map_err(|e| anyhow::anyhow!("generate guid: {e}"))?;
    let kind = importer_for_path(asset, false);
    let body = render_meta(&format!("{guid:032x}"), kind, false);
    std::fs::write(meta_abs, body)
        .with_context(|| format!("write {}", meta_abs.display()))
}

fn write_folder_meta(meta_abs: &Path) -> Result<()> {
    use unity_assetdb::register::ImporterKind;
    let guid = generate_guid().map_err(|e| anyhow::anyhow!("generate guid: {e}"))?;
    let body = render_meta(&format!("{guid:032x}"), ImporterKind::Default, true);
    std::fs::write(meta_abs, body)
        .with_context(|| format!("write {}", meta_abs.display()))
}

// ---------- git plumbing ---------------------------------------------------

fn git_name_status() -> Result<Vec<u8>> {
    git_capture(&["diff", "--cached", "--name-status", "-z"])
}

fn git_index() -> Result<HashSet<String>> {
    let out = git_capture(&["ls-files", "--cached", "-z"])?;
    let mut set = HashSet::with_capacity(2048);
    for chunk in out.split(|b| *b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let s = std::str::from_utf8(chunk)
            .context("non-UTF-8 path from `git ls-files`")?
            .to_owned();
        set.insert(s);
    }
    Ok(set)
}

fn git_toplevel() -> Result<PathBuf> {
    let out = git_capture(&["rev-parse", "--show-toplevel"])?;
    let s = std::str::from_utf8(&out)
        .context("non-UTF-8 git toplevel")?
        .trim_end_matches('\n');
    Ok(PathBuf::from(s))
}

fn git_capture(args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .args(args)
        .output()
        .with_context(|| format!("spawn `git {}`", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "`git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(out.stdout)
}

/// `git add` / `git rm` with a batched path list (single fork).
fn git_run(args: &[&str], paths: &[String]) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.args(args);
    cmd.args(paths);
    let status = cmd
        .status()
        .with_context(|| format!("spawn `git {}`", args.join(" ")))?;
    if !status.success() {
        bail!("`git {}` failed (paths: {paths:?})", args.join(" "));
    }
    Ok(())
}

// ---------- diff parsing --------------------------------------------------

/// Parse `git diff --cached --name-status -z` output.
///
/// With `-z`, every field — including the status letter — is its own
/// NUL-terminated record. Normal entry: `<status>\0<path>\0`. Rename or
/// copy: `<status>\0<src>\0<dst>\0` (status carries the similarity
/// score, e.g. `R100`). Renames are flattened to delete-of-src +
/// add-of-dst so the pairing checks fire on both ends; copies leave the
/// source in place and emit just the add. Modify / type-change (`M`,
/// `T`) are skipped — meta pairing isn't affected by content edits.
fn parse_name_status(bytes: &[u8]) -> Vec<Change> {
    let mut out: Vec<Change> = Vec::new();
    let mut iter = bytes.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(status) = iter.next() {
        match status[0] {
            b'A' | b'D' => {
                let Some(path_bytes) = iter.next() else { break };
                let Ok(path) = std::str::from_utf8(path_bytes) else {
                    continue;
                };
                let kind = if status[0] == b'A' {
                    ChangeKind::Added
                } else {
                    ChangeKind::Deleted
                };
                out.push(Change {
                    kind,
                    path: path.to_owned(),
                });
            }
            b'R' | b'C' => {
                let Some(src_bytes) = iter.next() else { break };
                let Some(dst_bytes) = iter.next() else { break };
                let Ok(src) = std::str::from_utf8(src_bytes) else {
                    continue;
                };
                let Ok(dst) = std::str::from_utf8(dst_bytes) else {
                    continue;
                };
                if status[0] == b'R' {
                    out.push(Change {
                        kind: ChangeKind::Deleted,
                        path: src.to_owned(),
                    });
                }
                out.push(Change {
                    kind: ChangeKind::Added,
                    path: dst.to_owned(),
                });
            }
            _ => {
                // M / T: ignored (content/type-only change). U/X/?:
                // shouldn't appear from `diff --cached`; skip the path
                // field if any to stay aligned.
                let _ = iter.next();
            }
        }
    }
    out
}

// ---------- scope + ignore -------------------------------------------------

/// In-scope paths: anything under `Assets/`, or under `Packages/<pkg>/`
/// (depth ≥ 2 — `manifest.json` / `packages-lock.json` carry no `.meta`).
fn in_scope(path: &str) -> bool {
    if path.starts_with("Assets/") {
        return true;
    }
    if let Some(rest) = path.strip_prefix("Packages/") {
        return rest.contains('/');
    }
    false
}

/// `true` if the path sits inside a subtree Unity's importer ignores —
/// dotfile/tilde segments anywhere, or any non-final segment that is an
/// opaque plugin folder (`.androidlib` / `.androidpack` / `.aar`). The
/// opaque folder itself (and its sibling `.meta`) is still a normal
/// Unity asset; only its *contents* are skipped.
fn is_ignored(path: &str) -> bool {
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let os = OsStr::new(part);
        if is_unity_hidden(os) {
            return true;
        }
        if parts.peek().is_some() && is_opaque_plugin_dir(os) {
            return true;
        }
    }
    false
}

/// Asset extensions whose `.meta` the consuming project git-ignores
/// (`meow-tower/.gitignore`) — regenerable, non-guid-referenced aux files
/// (`.tps`'s ScriptedImporter `_prefix` is legacy). meta-cop neither requires,
/// synthesizes, nor flags-as-orphan their pairing. `.tpsheet` is deliberately
/// absent — its TPSheetImporter `_prefix` is live config, so it stays paired.
/// Project policy, hence local here rather than in `unity-path-rules`.
const META_EXEMPT_EXTS: [&str; 2] = ["md", "tps"];

/// `true` if `path` is an asset (or its `.meta`) whose extension is in
/// [`META_EXEMPT_EXTS`].
fn is_meta_exempt(path: &str) -> bool {
    let asset = path.strip_suffix(".meta").unwrap_or(path);
    Path::new(asset)
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| META_EXEMPT_EXTS.contains(&ext))
}

/// Ancestor dirs of `path` that are themselves in-scope and not ignored.
/// Returned outermost-first so synth fires top-down (and `git add` of a
/// folder meta lands before its file meta — cosmetic, but tidy in the
/// auto-fix report).
fn in_scope_ancestors(path: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = path;
    while let Some(idx) = cur.rfind('/') {
        cur = &cur[..idx];
        if !in_scope(cur) || is_ignored(cur) {
            break;
        }
        out.push(cur.to_owned());
    }
    out.reverse();
    out
}

// ---------- helpers -------------------------------------------------------

fn strip_meta(path: &str) -> &str {
    &path[..path.len() - ".meta".len()]
}

fn build_dirs(index: &HashSet<String>) -> HashSet<String> {
    let mut out: HashSet<String> = HashSet::new();
    for path in index {
        let mut p = path.as_str();
        while let Some(idx) = p.rfind('/') {
            p = &p[..idx];
            if !out.insert(p.to_owned()) {
                break;
            }
        }
    }
    out
}

// ---------- tests ----------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(paths: &[&str]) -> HashSet<String> {
        paths.iter().map(|s| (*s).to_owned()).collect()
    }

    fn plan_for(changes: Vec<Change>, index_paths: &[&str]) -> Plan {
        let index = idx(index_paths);
        let dirs = build_dirs(&index);
        build_plan(&changes, &index, &dirs)
    }

    #[test]
    fn in_scope_assets_and_packages() {
        assert!(in_scope("Assets/Foo.cs"));
        assert!(in_scope("Packages/com.x.y/Runtime/A.cs"));
        assert!(!in_scope("Packages/manifest.json"));
        assert!(!in_scope("ProjectSettings/EditorSettings.asset"));
        assert!(!in_scope("README.md"));
    }

    #[test]
    fn ignored_dot_and_tilde_segments() {
        assert!(is_ignored("Assets/.editor/Foo.cs"));
        assert!(is_ignored("Assets/Backup~/Bar.cs"));
        assert!(is_ignored("Assets/Foo/.git/index"));
        assert!(!is_ignored("Assets/Foo/Bar.cs"));
    }

    #[test]
    fn ignored_inside_androidlib() {
        assert!(is_ignored(
            "Assets/Plugins/AdMob.androidlib/AndroidManifest.xml"
        ));
        assert!(!is_ignored("Assets/Plugins/AdMob.androidlib.meta"));
        assert!(is_ignored("Assets/Plugins/Levels.androidpack/build.gradle"));
        assert!(is_ignored("Assets/Plugins/foo.aar/classes.jar"));
    }

    #[test]
    fn in_scope_ancestors_walk() {
        // Stops at `Assets` (not in_scope itself).
        assert_eq!(
            in_scope_ancestors("Assets/A/B/C.cs"),
            vec!["Assets/A".to_owned(), "Assets/A/B".to_owned()]
        );
        // Stops at `Packages/<pkg>` (depth-1, not in_scope).
        assert_eq!(
            in_scope_ancestors("Packages/com.x/Runtime/Foo.cs"),
            vec!["Packages/com.x/Runtime".to_owned()]
        );
        // Single-level under Assets: no ancestors.
        assert!(in_scope_ancestors("Assets/Foo.cs").is_empty());
    }

    #[test]
    fn add_file_without_meta_schedules_synth() {
        let plan = plan_for(
            vec![Change {
                kind: ChangeKind::Added,
                path: "Assets/Foo.cs".into(),
            }],
            &["Assets/Foo.cs"],
        );
        assert_eq!(plan.fixes.len(), 1);
        assert!(matches!(&plan.fixes[0], Fix::SynthFile(p) if p == "Assets/Foo.cs"));
        assert!(plan.manual.is_empty());
    }

    #[test]
    fn add_file_with_meta_noop() {
        let plan = plan_for(
            vec![Change {
                kind: ChangeKind::Added,
                path: "Assets/Foo.cs".into(),
            }],
            &["Assets/Foo.cs", "Assets/Foo.cs.meta"],
        );
        assert!(plan.is_empty());
    }

    #[test]
    fn add_file_in_new_folder_synthesizes_folder_meta() {
        // Folder Assets/NewFolder has a new file inside but no folder
        // meta in the index → synthesize Assets/NewFolder.meta.
        let plan = plan_for(
            vec![Change {
                kind: ChangeKind::Added,
                path: "Assets/NewFolder/Foo.cs".into(),
            }],
            &["Assets/NewFolder/Foo.cs"],
        );
        // SynthFolderMeta(Assets/NewFolder) + SynthFileMeta(Assets/NewFolder/Foo.cs).
        assert_eq!(plan.fixes.len(), 2);
        assert!(plan
            .fixes
            .iter()
            .any(|f| matches!(f, Fix::SynthFolder(p) if p == "Assets/NewFolder")));
        assert!(plan
            .fixes
            .iter()
            .any(|f| matches!(f, Fix::SynthFile(p) if p == "Assets/NewFolder/Foo.cs")));
    }

    #[test]
    fn folder_meta_synth_deduped_across_siblings() {
        let plan = plan_for(
            vec![
                Change {
                    kind: ChangeKind::Added,
                    path: "Assets/NewFolder/A.cs".into(),
                },
                Change {
                    kind: ChangeKind::Added,
                    path: "Assets/NewFolder/B.cs".into(),
                },
            ],
            &["Assets/NewFolder/A.cs", "Assets/NewFolder/B.cs"],
        );
        let folder_synths = plan
            .fixes
            .iter()
            .filter(|f| matches!(f, Fix::SynthFolder(_)))
            .count();
        assert_eq!(folder_synths, 1);
    }

    #[test]
    fn add_orphan_meta_is_manual() {
        let plan = plan_for(
            vec![Change {
                kind: ChangeKind::Added,
                path: "Assets/Old.cs.meta".into(),
            }],
            &["Assets/Old.cs.meta"],
        );
        assert!(plan.fixes.is_empty());
        assert_eq!(plan.manual.len(), 1);
        assert!(plan.manual[0].contains("orphan"));
    }

    #[test]
    fn delete_file_leaves_meta_schedules_removal() {
        let plan = plan_for(
            vec![Change {
                kind: ChangeKind::Deleted,
                path: "Assets/Old.cs".into(),
            }],
            &["Assets/Old.cs.meta"],
        );
        assert_eq!(plan.fixes.len(), 1);
        assert!(matches!(&plan.fixes[0], Fix::RemoveOrphan(p) if p == "Assets/Old.cs.meta"));
    }

    #[test]
    fn delete_last_file_in_folder_removes_folder_meta() {
        // Folder Assets/Foo had one file; deleting it leaves
        // Assets/Foo.meta as an orphan that we should clean up.
        let plan = plan_for(
            vec![
                Change {
                    kind: ChangeKind::Deleted,
                    path: "Assets/Foo/Bar.cs".into(),
                },
                Change {
                    kind: ChangeKind::Deleted,
                    path: "Assets/Foo/Bar.cs.meta".into(),
                },
            ],
            // Post-staging: only the orphan folder meta survives.
            &["Assets/Foo.meta"],
        );
        let removes: Vec<&String> = plan
            .fixes
            .iter()
            .filter_map(|f| match f {
                Fix::RemoveOrphan(p) => Some(p),
                _ => None,
            })
            .collect();
        assert!(removes.contains(&&"Assets/Foo.meta".to_owned()));
    }

    #[test]
    fn delete_meta_with_target_still_tracked_is_manual() {
        let plan = plan_for(
            vec![Change {
                kind: ChangeKind::Deleted,
                path: "Assets/Foo.meta".into(),
            }],
            &["Assets/Foo/Bar.cs", "Assets/Foo/Bar.cs.meta"],
        );
        assert!(plan.fixes.is_empty());
        assert_eq!(plan.manual.len(), 1);
        assert!(plan.manual[0].contains("still tracked"));
    }

    #[test]
    fn ignored_paths_dont_trigger() {
        let plan = plan_for(
            vec![
                Change {
                    kind: ChangeKind::Added,
                    path: "Assets/.editor/Foo.cs".into(),
                },
                Change {
                    kind: ChangeKind::Added,
                    path: "Assets/Plugins/Lib.androidlib/AndroidManifest.xml".into(),
                },
            ],
            &[],
        );
        assert!(plan.is_empty());
    }

    #[test]
    fn is_meta_exempt_matches_asset_and_meta() {
        for p in [
            "Assets/Doc.md",
            "Assets/Doc.md.meta",
            "Assets/Foo.prefab.md", // asset-note .md
            "Assets/UI/Atlas.tps",
            "Assets/UI/Atlas.tps.meta",
        ] {
            assert!(is_meta_exempt(p), "{p} should be exempt");
        }
        for p in [
            // .tpsheet stays paired — its TPSheetImporter _prefix is live config.
            "Assets/UI/Atlas.tpsheet",
            "Assets/UI/Atlas.tpsheet.meta",
            "Assets/Foo.prefab",
            "Assets/Foo.png.meta",
            "Assets/Foo.cs",
        ] {
            assert!(!is_meta_exempt(p), "{p} should NOT be exempt");
        }
    }

    #[test]
    fn meta_exempt_delete_meta_with_tracked_target_is_noop() {
        let plan = plan_for(
            vec![Change {
                kind: ChangeKind::Deleted,
                path: "Assets/UI/Atlas.tps.meta".into(),
            }],
            &["Assets/UI/Atlas.tps"],
        );
        assert!(plan.is_empty());
    }

    #[test]
    fn tpsheet_meta_still_enforced() {
        // Deleting a .tpsheet.meta while the .tpsheet stays tracked must remain
        // a manual-fix error (tpsheet is NOT exempt — _prefix is live config).
        let plan = plan_for(
            vec![Change {
                kind: ChangeKind::Deleted,
                path: "Assets/UI/Atlas.tpsheet.meta".into(),
            }],
            &["Assets/UI/Atlas.tpsheet"],
        );
        assert_eq!(plan.manual.len(), 1);
        assert!(plan.manual[0].contains("still tracked"));
    }

    #[test]
    fn parse_simple_diff() {
        let raw = b"A\0Assets/Foo.cs\0D\0Assets/Old.cs\0M\0Assets/Bar.cs\0";
        let out = parse_name_status(raw);
        assert_eq!(out.len(), 2);
        assert!(matches!(out[0].kind, ChangeKind::Added));
        assert_eq!(out[0].path, "Assets/Foo.cs");
        assert!(matches!(out[1].kind, ChangeKind::Deleted));
        assert_eq!(out[1].path, "Assets/Old.cs");
    }

    #[test]
    fn parse_rename() {
        let raw = b"R100\0Assets/Old.cs\0Assets/New.cs\0";
        let out = parse_name_status(raw);
        assert_eq!(out.len(), 2);
        assert!(matches!(out[0].kind, ChangeKind::Deleted));
        assert_eq!(out[0].path, "Assets/Old.cs");
        assert!(matches!(out[1].kind, ChangeKind::Added));
        assert_eq!(out[1].path, "Assets/New.cs");
    }

    #[test]
    fn parse_copy_only_emits_add() {
        let raw = b"C75\0Assets/Src.cs\0Assets/Dst.cs\0";
        let out = parse_name_status(raw);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].kind, ChangeKind::Added));
        assert_eq!(out[0].path, "Assets/Dst.cs");
    }

    #[test]
    fn dirs_built_from_index() {
        let i = idx(&["Assets/Foo/Bar/Baz.cs", "Assets/Foo/Bar.cs"]);
        let d = build_dirs(&i);
        assert!(d.contains("Assets/Foo"));
        assert!(d.contains("Assets/Foo/Bar"));
        assert!(d.contains("Assets"));
        assert!(!d.contains("Assets/Foo/Bar/Baz.cs"));
    }
}
