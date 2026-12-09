//! Detection of build directories that outlived their worktree.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::disk::Walker;
use crate::layout;
use crate::worktree::Worktree;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Certainty {
    /// The sources belong to a worktree that git lists as prunable.
    Removed,
    /// The sources are gone and lay next to the existing worktrees.
    Likely,
}

#[derive(Debug)]
pub struct Orphan {
    pub path: PathBuf,
    pub bytes: u64,
    /// Directory that held the sources the build was made from.
    pub source: PathBuf,
    pub certainty: Certainty,
}

/// Looks for build directories next to the externally configured directories in `configured`
/// whose sources no longer exist.
///
/// Directories inside a worktree are ignored because they disappear together with it.
pub fn find(worktrees: &[Worktree], configured: &[PathBuf], walker: &mut Walker) -> Vec<Orphan> {
    let known: Vec<Known> = worktrees
        .iter()
        .map(|worktree| Known {
            path: lenient_canonical(&worktree.path),
            prunable: worktree.prunable,
        })
        .collect();
    let configured: BTreeSet<PathBuf> = configured.iter().map(|dir| lenient_canonical(dir)).collect();

    let parents: BTreeSet<&Path> = configured
        .iter()
        .filter(|dir| !known.iter().any(|w| dir.starts_with(&w.path)))
        .filter_map(|dir| dir.parent())
        .collect();

    let mut orphans = Vec::new();
    for parent in parents {
        for child in walker.children(parent) {
            let path = lenient_canonical(&child.path);
            let overlaps_worktree = known
                .iter()
                .any(|w| path.starts_with(&w.path) || w.path.starts_with(&path));
            if !child.is_dir
                || configured.contains(&path)
                || overlaps_worktree
                || path.join("Cargo.toml").exists()
                || !layout::looks_like_build_dir(&path)
            {
                continue;
            }
            let usage = layout::scan(&path, walker);
            let Some(hint) = usage.source_hint else {
                continue;
            };
            if let Some((source, certainty)) = classify(&hint, &known) {
                orphans.push(Orphan {
                    path: child.path,
                    bytes: usage.total,
                    source,
                    certainty,
                });
            }
        }
    }
    orphans.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    orphans
}

struct Known {
    path: PathBuf,
    prunable: bool,
}

/// Decides whether a source file recorded in a build directory belongs to a removed worktree.
fn classify(source_file: &Path, worktrees: &[Known]) -> Option<(PathBuf, Certainty)> {
    let source_file = lenient_canonical(source_file);
    for worktree in worktrees {
        if source_file.starts_with(&worktree.path) {
            let removed = worktree.prunable || !worktree.path.exists();
            return removed.then(|| (worktree.path.clone(), Certainty::Removed));
        }
    }
    if source_file.exists() {
        return None;
    }
    let mut dead_root = source_file.as_path();
    loop {
        let parent = dead_root.parent()?;
        if parent.exists() {
            break;
        }
        dead_root = parent;
    }
    let parent = dead_root.parent()?;
    worktrees
        .iter()
        .any(|w| w.path.parent() == Some(parent))
        .then(|| (dead_root.to_path_buf(), Certainty::Likely))
}

/// Canonicalizes the longest existing prefix of `path` and appends the missing remainder.
fn lenient_canonical(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            let mut result = canonical;
            result.extend(missing.iter().rev());
            return result;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{Certainty, Known, classify, find, lenient_canonical};
    use crate::disk::Walker;
    use crate::worktree::Worktree;

    fn worktree(path: &Path, prunable: bool) -> Worktree {
        Worktree {
            path: path.to_path_buf(),
            branch: None,
            bare: false,
            detached: false,
            prunable,
        }
    }

    fn build_dir(root: &Path, source: &Path) {
        fs::create_dir_all(root.join("debug/build/itoa/0123456789abcdef/out")).unwrap();
        fs::write(root.join(".rustc_info.json"), "{}").unwrap();
        fs::write(root.join("debug/.cargo-lock"), "").unwrap();
        fs::write(root.join("debug/build/itoa/0123456789abcdef/out/data"), vec![1u8; 50_000]).unwrap();
        fs::write(
            root.join("debug/libapp.d"),
            format!("{}: {}\n", root.join("debug/libapp.rlib").display(), source.display()),
        )
        .unwrap();
    }

    #[test]
    fn classifies_sources_by_their_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let base = lenient_canonical(dir.path());
        fs::create_dir_all(base.join("repo")).unwrap();
        fs::create_dir_all(base.join("elsewhere")).unwrap();
        let known = [
            Known { path: base.join("repo"), prunable: false },
            Known { path: base.join("stale"), prunable: true },
        ];

        let in_live = classify(&base.join("repo/src/lib.rs"), &known);
        assert_eq!(in_live, None);

        let in_pruned = classify(&base.join("stale/src/lib.rs"), &known);
        assert_eq!(in_pruned, Some((base.join("stale"), Certainty::Removed)));

        let sibling = classify(&base.join("deleted/crates/a/src/lib.rs"), &known);
        assert_eq!(sibling, Some((base.join("deleted"), Certainty::Likely)));

        let elsewhere = classify(&base.join("elsewhere/lib.rs"), &known);
        assert_eq!(elsewhere, None);

        let unrelated = classify(&base.join("x/y/z/lib.rs"), &known);
        assert_eq!(unrelated, None);
    }

    #[test]
    fn finds_leftover_directories_beside_configured_ones() {
        let dir = tempfile::tempdir().unwrap();
        let base = lenient_canonical(dir.path());
        fs::create_dir_all(base.join("repo/src")).unwrap();
        fs::create_dir_all(base.join("other-project/src")).unwrap();
        fs::write(base.join("other-project/src/lib.rs"), "").unwrap();

        build_dir(&base.join("targets/live"), &base.join("repo/src/lib.rs"));
        build_dir(&base.join("targets/old"), &base.join("old-feature/src/lib.rs"));
        build_dir(&base.join("targets/foreign"), &base.join("other-project/src/lib.rs"));

        let orphans = find(
            &[worktree(&base.join("repo"), false)],
            &[base.join("targets/live")],
            &mut Walker::new(),
        );

        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].path, base.join("targets/old"));
        assert_eq!(orphans[0].source, base.join("old-feature"));
        assert_eq!(orphans[0].certainty, Certainty::Likely);
        assert!(orphans[0].bytes >= 50_000);
    }
}
