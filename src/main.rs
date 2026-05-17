//! Pre-commit hook: verify Unity `.meta` files stay paired with their
//! assets in a staged commit.
//!
//! Reads the staged diff and the post-staging index from git, then checks
//! that every staged add/delete inside `Assets/` or `Packages/<pkg>/`
//! comes with the matching `.meta` (or asset) staged in the same commit.
//! Ignore rules are sourced from `unity-path-rules` — see that crate for
//! the universal Unity filesystem predicates we honor.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};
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

    let mut issues: Vec<String> = Vec::new();
    for change in &changes {
        check_change(change, &index, &dirs, &mut issues);
    }

    if issues.is_empty() {
        return Ok(true);
    }

    issues.sort();
    issues.dedup();
    eprintln!("unity-meta-cop: {} meta pairing issue(s):", issues.len());
    for line in &issues {
        eprintln!("  {line}");
    }
    eprintln!();
    eprintln!("Stage the missing .meta (or asset) — or delete both — and retry.");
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

// ---------- git plumbing ---------------------------------------------------

fn git_name_status() -> Result<Vec<u8>> {
    let out = Command::new("git")
        .args(["diff", "--cached", "--name-status", "-z"])
        .output()
        .context("spawn `git diff --cached --name-status -z`")?;
    if !out.status.success() {
        bail!(
            "`git diff --cached` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(out.stdout)
}

fn git_index() -> Result<HashSet<String>> {
    let out = Command::new("git")
        .args(["ls-files", "--cached", "-z"])
        .output()
        .context("spawn `git ls-files --cached -z`")?;
    if !out.status.success() {
        bail!(
            "`git ls-files --cached -z` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let mut set = HashSet::with_capacity(2048);
    for chunk in out.stdout.split(|b| *b == 0) {
        if chunk.is_empty() {
            continue;
        }
        // Git paths from `ls-files` are byte-for-byte the working-tree
        // path. We need UTF-8 to slot into `String`; if a tracked path
        // is non-UTF-8 (vanishingly rare on the Unity side), fail loudly
        // rather than silently letting a meta-pairing check pass.
        let s = std::str::from_utf8(chunk)
            .context("non-UTF-8 path from `git ls-files`")?
            .to_owned();
        set.insert(s);
    }
    Ok(set)
}

/// Parse `git diff --cached --name-status -z` output.
///
/// With `-z`, every field — including the status letter — is its own
/// NUL-terminated record. Normal entry: `<status>\0<path>\0`. Rename
/// or copy: `<status>\0<src>\0<dst>\0` (status carries the similarity
/// score, e.g. `R100`). Renames are flattened to delete-of-src +
/// add-of-dst so the pairing checks fire on both ends; copies leave
/// the source in place and emit just the add. Modify/type-change (`M`,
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
            // M / T (content or type change) leave the file in place —
            // meta pairing isn't affected. Anything else (U/X/?) shouldn't
            // appear from `diff --cached`; if it does, skip the path field
            // to stay aligned.
            _ => {
                let _ = iter.next();
            }
        }
    }
    out
}

// ---------- scope + ignore -------------------------------------------------

/// In-scope paths: anything under `Assets/`, or under
/// `Packages/<pkg>/` (depth ≥ 2). Direct children of `Packages/`
/// (`manifest.json`, `packages-lock.json`) carry no Unity `.meta`.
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
/// dotfile/tilde segments anywhere, or any non-final segment that is
/// an opaque plugin folder (`.androidlib` / `.androidpack` / `.aar`).
/// The opaque folder itself (and its sibling `.meta`) is still a
/// normal Unity asset; only its *contents* are skipped.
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

// ---------- pairing checks -------------------------------------------------

fn build_dirs(index: &HashSet<String>) -> HashSet<String> {
    let mut out: HashSet<String> = HashSet::with_capacity(index.len());
    for path in index {
        let mut p = path.as_str();
        while let Some(idx) = p.rfind('/') {
            p = &p[..idx];
            // First insert hits the rest of the chain too on a later
            // path with the same prefix — short-circuit when we collide.
            if !out.insert(p.to_owned()) {
                break;
            }
        }
    }
    out
}

fn check_change(c: &Change, index: &HashSet<String>, dirs: &HashSet<String>, issues: &mut Vec<String>) {
    let path = &c.path;
    if !in_scope(path) || is_ignored(path) {
        return;
    }
    let is_meta = path.ends_with(".meta");

    match c.kind {
        ChangeKind::Added => {
            if is_meta {
                let target = &path[..path.len() - ".meta".len()];
                // Target is either a tracked file (asset .meta) or a
                // tracked directory (folder .meta).
                if !index.contains(target) && !dirs.contains(target) {
                    issues.push(format!(
                        "{path} — added without a matching asset (`{target}` not staged)"
                    ));
                }
            } else {
                let meta = format!("{path}.meta");
                if !index.contains(&meta) {
                    issues.push(format!("{path} — added without sibling `{meta}`"));
                }
            }
        }
        ChangeKind::Deleted => {
            if is_meta {
                let target = &path[..path.len() - ".meta".len()];
                if index.contains(target) || dirs.contains(target) {
                    issues.push(format!(
                        "{path} — meta deleted but `{target}` still tracked"
                    ));
                }
            } else {
                let meta = format!("{path}.meta");
                if index.contains(&meta) {
                    issues.push(format!("{path} — deleted but `{meta}` still tracked"));
                }
            }
        }
    }
}

// ---------- tests ----------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(paths: &[&str]) -> HashSet<String> {
        paths.iter().map(|s| (*s).to_owned()).collect()
    }

    fn run_check(changes: Vec<Change>, index_paths: &[&str]) -> Vec<String> {
        let index = idx(index_paths);
        let dirs = build_dirs(&index);
        let mut issues = Vec::new();
        for c in &changes {
            check_change(c, &index, &dirs, &mut issues);
        }
        issues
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
        // Contents of `.androidlib` are Gradle's; no metas inside.
        assert!(is_ignored(
            "Assets/Plugins/AdMob.androidlib/AndroidManifest.xml"
        ));
        // The plugin folder's own .meta is a normal Unity asset.
        assert!(!is_ignored("Assets/Plugins/AdMob.androidlib.meta"));
        // Also covers .androidpack and .aar folders.
        assert!(is_ignored("Assets/Plugins/Levels.androidpack/build.gradle"));
        assert!(is_ignored("Assets/Plugins/foo.aar/classes.jar"));
    }

    #[test]
    fn add_file_without_meta_errors() {
        let issues = run_check(
            vec![Change {
                kind: ChangeKind::Added,
                path: "Assets/Foo.cs".into(),
            }],
            &["Assets/Foo.cs"],
        );
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("Assets/Foo.cs.meta"));
    }

    #[test]
    fn add_file_with_meta_ok() {
        let issues = run_check(
            vec![Change {
                kind: ChangeKind::Added,
                path: "Assets/Foo.cs".into(),
            }],
            &["Assets/Foo.cs", "Assets/Foo.cs.meta"],
        );
        assert!(issues.is_empty());
    }

    #[test]
    fn add_orphan_meta_errors() {
        let issues = run_check(
            vec![Change {
                kind: ChangeKind::Added,
                path: "Assets/Old.cs.meta".into(),
            }],
            &["Assets/Old.cs.meta"],
        );
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("Old.cs"));
    }

    #[test]
    fn add_folder_meta_ok_when_dir_has_files() {
        // `Assets/NewFolder.meta` added; folder is "tracked" because
        // there's a file under it in the index.
        let issues = run_check(
            vec![
                Change {
                    kind: ChangeKind::Added,
                    path: "Assets/NewFolder.meta".into(),
                },
                Change {
                    kind: ChangeKind::Added,
                    path: "Assets/NewFolder/Foo.cs".into(),
                },
            ],
            &[
                "Assets/NewFolder.meta",
                "Assets/NewFolder/Foo.cs",
                "Assets/NewFolder/Foo.cs.meta",
            ],
        );
        assert!(issues.is_empty(), "{issues:?}");
    }

    #[test]
    fn delete_file_leaves_meta_orphan() {
        let issues = run_check(
            vec![Change {
                kind: ChangeKind::Deleted,
                path: "Assets/Old.cs".into(),
            }],
            &["Assets/Old.cs.meta"],
        );
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("Old.cs.meta"));
    }

    #[test]
    fn delete_file_and_meta_ok() {
        let issues = run_check(
            vec![
                Change {
                    kind: ChangeKind::Deleted,
                    path: "Assets/Old.cs".into(),
                },
                Change {
                    kind: ChangeKind::Deleted,
                    path: "Assets/Old.cs.meta".into(),
                },
            ],
            &[],
        );
        assert!(issues.is_empty());
    }

    #[test]
    fn delete_folder_meta_with_remaining_files_errors() {
        // Meta says the folder is gone, but a file still lives there.
        let issues = run_check(
            vec![Change {
                kind: ChangeKind::Deleted,
                path: "Assets/Foo.meta".into(),
            }],
            &["Assets/Foo/Bar.cs", "Assets/Foo/Bar.cs.meta"],
        );
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("Assets/Foo"));
    }

    #[test]
    fn ignored_paths_dont_trigger() {
        let issues = run_check(
            vec![
                Change {
                    kind: ChangeKind::Added,
                    path: "Assets/.editor/Foo.cs".into(),
                },
                Change {
                    kind: ChangeKind::Added,
                    path: "Assets/Backup~/Bar.cs".into(),
                },
                Change {
                    kind: ChangeKind::Added,
                    path: "Assets/Plugins/Lib.androidlib/AndroidManifest.xml".into(),
                },
            ],
            &[],
        );
        assert!(issues.is_empty(), "{issues:?}");
    }

    #[test]
    fn parse_simple_diff() {
        // `A\0…\0D\0…\0M\0…\0` — modify is dropped since meta pairing
        // is unaffected by content edits.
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
        // `R100\0src\0dst\0`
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
