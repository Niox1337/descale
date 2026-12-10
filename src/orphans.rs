//! Detection of build directories that outlived their worktree.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::disk::Walker;
use crate::layout;
use crate::worktree::Worktree;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Certainty {
    /// The sources belong to a worktree that git still lists and whose directory is gone.
    Removed,
    /// The sources are gone and lay next to the existing worktrees.
    /// They may belong to a project that never was a worktree of this repository.
    SourcesGone,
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
/// A directory is judged by the dep-info files next to its final artifacts, so directories that
/// hold only intermediate artifacts are never reported.
///
/// shortcut: only direct siblings of the configured directories are examined, upgrade when
/// sharded layouts such as `{workspace-path-hash}` need cleanup support.
pub fn find(worktrees: &[Worktree], configured: &[PathBuf], walker: &mut Walker) -> Vec<Orphan> {
    let known: Vec<Known> = worktrees
        .iter()
        .map(|worktree| Known {
            path: lenient_canonical(&worktree.path),
            prunable: worktree.prunable,
            locked: worktree.locked,
        })
        .collect();
    let configured: BTreeSet<PathBuf> = configured
        .iter()
        .map(|dir| lenient_canonical(dir))
        .collect();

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
            let Ok(hints) = layout::source_hints(&path) else {
                continue;
            };
            let Some((source, certainty)) = verdict(&hints, &known) else {
                continue;
            };
            orphans.push(Orphan {
                path: child.path,
                bytes: layout::scan(&path, walker).total,
                source,
                certainty,
            });
        }
    }
    orphans.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    orphans
}

struct Known {
    path: PathBuf,
    prunable: bool,
    locked: bool,
}

/// Classifies a build directory from all of its source files. Every file must give the same
/// answer, otherwise the directory is not reported.
fn verdict(hints: &[PathBuf], worktrees: &[Known]) -> Option<(PathBuf, Certainty)> {
    let mut verdicts = hints.iter().map(|hint| classify(hint, worktrees));
    let first = verdicts.next()??;
    verdicts
        .all(|next| next.as_ref() == Some(&first))
        .then_some(first)
}

/// Decides whether a source file recorded in a build directory belongs to a removed worktree.
fn classify(source_file: &Path, worktrees: &[Known]) -> Option<(PathBuf, Certainty)> {
    let source_file = lenient_canonical(source_file);
    let owner = worktrees
        .iter()
        .filter(|worktree| source_file.starts_with(&worktree.path))
        .max_by_key(|worktree| worktree.path.components().count());
    if let Some(worktree) = owner {
        let removed = !worktree.locked && (worktree.prunable || !worktree.path.exists());
        return removed.then(|| (worktree.path.clone(), Certainty::Removed));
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
        .then(|| (dead_root.to_path_buf(), Certainty::SourcesGone))
}

/// Canonicalizes the longest existing prefix of `path` and appends the missing remainder.
pub fn lenient_canonical(path: &Path) -> PathBuf {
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

    use super::{Certainty, Known, classify, find, lenient_canonical, verdict};
    use crate::disk::Walker;
    use crate::worktree::Worktree;

    fn worktree(path: &Path, prunable: bool) -> Worktree {
        Worktree {
            path: path.to_path_buf(),
            branch: None,
            bare: false,
            detached: false,
            locked: false,
            prunable,
        }
    }

    fn build_dir(root: &Path, source: &Path) {
        fs::create_dir_all(root.join("debug/build/itoa/0123456789abcdef/out")).unwrap();
        fs::write(root.join(".rustc_info.json"), "{}").unwrap();
        fs::write(root.join("debug/.cargo-lock"), "").unwrap();
        fs::write(
            root.join("debug/build/itoa/0123456789abcdef/out/data"),
            vec![1u8; 50_000],
        )
        .unwrap();
        fs::write(
            root.join("debug/libapp.d"),
            format!(
                "{}: {}\n",
                root.join("debug/libapp.rlib").display(),
                source.display()
            ),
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
            Known {
                path: base.join("repo"),
                prunable: false,
                locked: false,
            },
            Known {
                path: base.join("stale"),
                prunable: true,
                locked: false,
            },
            Known {
                path: base.join("repo/.worktrees/old"),
                prunable: true,
                locked: false,
            },
            Known {
                path: base.join("usb"),
                prunable: false,
                locked: true,
            },
        ];

        let in_live = classify(&base.join("repo/src/lib.rs"), &known);
        assert_eq!(in_live, None);

        let nested = classify(&base.join("repo/.worktrees/old/src/lib.rs"), &known);
        assert_eq!(
            nested,
            Some((base.join("repo/.worktrees/old"), Certainty::Removed))
        );

        let in_pruned = classify(&base.join("stale/src/lib.rs"), &known);
        assert_eq!(in_pruned, Some((base.join("stale"), Certainty::Removed)));

        let locked = classify(&base.join("usb/src/lib.rs"), &known);
        assert_eq!(locked, None);

        let sibling = classify(&base.join("deleted/crates/a/src/lib.rs"), &known);
        assert_eq!(
            sibling,
            Some((base.join("deleted"), Certainty::SourcesGone))
        );

        let elsewhere = classify(&base.join("elsewhere/lib.rs"), &known);
        assert_eq!(elsewhere, None);

        fs::create_dir_all(base.join("elsewhere/x")).unwrap();
        let unrelated = classify(&base.join("elsewhere/x/y/lib.rs"), &known);
        assert_eq!(unrelated, None);
    }

    #[test]
    fn requires_every_source_to_agree() {
        let dir = tempfile::tempdir().unwrap();
        let base = lenient_canonical(dir.path());
        fs::create_dir_all(base.join("repo")).unwrap();
        let known = [Known {
            path: base.join("repo"),
            prunable: false,
            locked: false,
        }];

        let both_gone = [
            base.join("gone/a/src/lib.rs"),
            base.join("gone/b/src/lib.rs"),
        ];
        assert_eq!(
            verdict(&both_gone, &known),
            Some((base.join("gone"), Certainty::SourcesGone))
        );

        let mixed = [base.join("gone/a/src/lib.rs"), base.join("repo/src/lib.rs")];
        assert_eq!(verdict(&mixed, &known), None);

        let different_roots = [base.join("gone/src/lib.rs"), base.join("other/src/lib.rs")];
        assert_eq!(verdict(&different_roots, &known), None);

        assert_eq!(verdict(&[], &known), None);
    }

    #[test]
    fn keeps_a_directory_unless_every_source_in_it_was_read() {
        let dir = tempfile::tempdir().unwrap();
        let base = lenient_canonical(dir.path());
        fs::create_dir_all(base.join("repo")).unwrap();
        fs::create_dir_all(base.join("live/src")).unwrap();
        fs::write(base.join("live/src/lib.rs"), "").unwrap();
        let shared = base.join("targets/shared");
        build_dir(&shared, &base.join("old/src/lib.rs"));
        // Far more sources than fit in 64 KiB, all of them gone.
        let gone: Vec<String> = (0..3000)
            .map(|index| {
                base.join(format!("old/src/m{index}.rs"))
                    .display()
                    .to_string()
            })
            .collect();
        let gone = gone.join(" ");
        let live = base.join("live/src/lib.rs").display().to_string();
        let found = || {
            find(
                &[worktree(&base.join("repo"), false)],
                &[base.join("targets/main")],
                &mut Walker::new(),
            )
            .len()
        };
        let artifact = shared.join("debug/libapp.d");

        fs::write(&artifact, format!("out: {gone}\n")).unwrap();
        assert_eq!(found(), 1);

        fs::write(&artifact, format!("out: {gone} {live}\n")).unwrap();
        assert_eq!(found(), 0, "a source at the end of a long line");

        fs::write(&artifact, format!("out: {gone}\n")).unwrap();
        fs::write(shared.join("debug/libz.d"), format!("out: {live}\n")).unwrap();
        assert_eq!(found(), 0, "a source in a later file");

        fs::write(shared.join("debug/libz.d"), [0xff, 0xfe]).unwrap();
        assert_eq!(found(), 0, "a file that cannot be read");
    }

    #[test]
    fn finds_leftover_directories_beside_configured_ones() {
        let dir = tempfile::tempdir().unwrap();
        let base = lenient_canonical(dir.path());
        fs::create_dir_all(base.join("repo/src")).unwrap();
        fs::create_dir_all(base.join("other-project/src")).unwrap();
        fs::write(base.join("other-project/src/lib.rs"), "").unwrap();

        build_dir(&base.join("targets/live"), &base.join("repo/src/lib.rs"));
        build_dir(
            &base.join("targets/old"),
            &base.join("old-feature/src/lib.rs"),
        );
        // A build script generated a file into the directory, which exists as long as it does.
        let old = base.join("targets/old");
        fs::write(
            old.join("debug/libapp.d"),
            format!(
                "{}: {} {}\n",
                old.join("debug/libapp.rlib").display(),
                base.join("old-feature/src/lib.rs").display(),
                old.join("debug/build/app-0123/out/shadow.rs").display()
            ),
        )
        .unwrap();
        build_dir(
            &base.join("targets/foreign"),
            &base.join("other-project/src/lib.rs"),
        );
        let intermediate_only = base.join("targets/intermediate");
        fs::create_dir_all(intermediate_only.join("debug/build/itoa/0123456789abcdef/out"))
            .unwrap();
        fs::write(intermediate_only.join(".rustc_info.json"), "{}").unwrap();
        fs::write(
            intermediate_only.join("debug/build/itoa/0123456789abcdef/out/itoa.d"),
            "out.rlib: src/lib.rs\n",
        )
        .unwrap();

        let orphans = find(
            &[worktree(&base.join("repo"), false)],
            &[base.join("targets/live")],
            &mut Walker::new(),
        );

        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].path, base.join("targets/old"));
        assert_eq!(orphans[0].source, base.join("old-feature"));
        assert_eq!(orphans[0].certainty, Certainty::SourcesGone);
        assert!(orphans[0].bytes >= 50_000);
    }
}
