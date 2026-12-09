//! Checkouts and workspaces near the worktrees that may use the same build directories, and
//! worktrees that were moved without telling git.
//!
//! The dependency graphs of the worktrees only tell what the worktrees use. A build directory
//! outside of them, such as a global `CARGO_TARGET_DIR`, may also hold builds of a second
//! clone of the repository, and a workspace nested inside a worktree uses the build directory
//! of the worktree when a Cargo configuration file above it says so. Neither shows up in the
//! metadata of the outer workspace, but the `Cargo.lock` next to them lists what they build.
//! A worktree that was moved with plain `mv` is still listed by git under its old path, but
//! its `.git` file leads to the entry git keeps for it.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cargo_dirs::{self, LockedPackage};
use crate::layout;
use crate::orphans::lenient_canonical;
use crate::worktree::Worktree;

/// Directory entries read below one worktree before the search gives up.
const NESTED_LIMIT: usize = 200_000;

/// Directory entries read beside the worktrees before the search gives up.
const SIBLING_LIMIT: usize = 50_000;

/// Levels below the parent of a worktree that are searched for other checkouts.
const SIBLING_DEPTH: usize = 2;

/// A worktree that git lists under a path where it no longer is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    /// The path git lists.
    pub old: PathBuf,
    /// The checkout whose `.git` file leads to the entry git keeps for the worktree.
    pub new: PathBuf,
}

/// The worktrees as git lists them, where a moved worktree is marked locked at its old path so
/// that nothing is judged by the path it left, and the worktrees of the places they moved to.
pub fn relocate(worktrees: &[Worktree], moved: &[Moved]) -> (Vec<Worktree>, Vec<Worktree>) {
    let mut known = worktrees.to_vec();
    let mut relocated = Vec::new();
    for worktree in &mut known {
        if let Some(moved) = moved.iter().find(|moved| moved.old == worktree.path) {
            relocated.push(Worktree {
                path: moved.new.clone(),
                prunable: false,
                ..worktree.clone()
            });
            worktree.locked = true;
        }
    }
    known.extend(relocated.iter().cloned());
    (known, relocated)
}

/// The Cargo workspaces found near the worktrees.
#[derive(Debug, Default)]
pub struct Others {
    /// Everything their `Cargo.lock` files list.
    pub packages: Vec<LockedPackage>,
    /// Directories with a `Cargo.lock`, including those of the worktrees.
    pub roots: BTreeSet<PathBuf>,
    /// Set when the search below a worktree stopped early.
    pub nested_incomplete: Option<String>,
    /// Set when the search beside the worktrees stopped early.
    pub siblings_incomplete: Option<String>,
}

/// Looks for the checkouts of listed worktrees that are gone from the path git lists.
/// The directories beside every worktree and the trees of the present worktrees are searched.
pub fn find_moved(dir: &Path, worktrees: &[Worktree]) -> Vec<Moved> {
    let missing: Vec<&Worktree> = worktrees
        .iter()
        .filter(|worktree| !worktree.bare && !worktree.locked && !worktree.path.is_dir())
        .collect();
    if missing.is_empty() {
        return Vec::new();
    }
    let admin = entries(dir, &missing);
    if admin.is_empty() {
        return Vec::new();
    }
    let listed = listed_paths(worktrees);
    let mut found: Vec<Moved> = Vec::new();
    let mut visit = |checkout: &Path| {
        let Some(target) = gitdir_target(checkout) else {
            return;
        };
        for (entry, old) in &admin {
            if target == *entry && !found.iter().any(|moved| moved.old == *old) {
                found.push(Moved {
                    old: old.clone(),
                    new: checkout.to_path_buf(),
                });
            }
        }
    };
    let mut budget = SIBLING_LIMIT;
    for parent in parents(worktrees) {
        walk(
            &parent,
            &listed,
            SIBLING_DEPTH,
            true,
            &mut budget,
            &mut visit,
        );
    }
    for worktree in worktrees
        .iter()
        .filter(|worktree| !worktree.bare && worktree.path.is_dir())
    {
        let mut budget = NESTED_LIMIT;
        walk(
            &worktree.path,
            &listed,
            usize::MAX,
            false,
            &mut budget,
            &mut visit,
        );
    }
    found.sort_by(|a, b| a.old.cmp(&b.old));
    found
}

/// The entries below `<git common dir>/worktrees` of the missing worktrees, with the path of
/// the worktree each belongs to.
fn entries(dir: &Path, missing: &[&Worktree]) -> Vec<(PathBuf, PathBuf)> {
    let Some(common) = git_common_dir(dir) else {
        return Vec::new();
    };
    let Ok(children) = fs::read_dir(common.join("worktrees")) else {
        return Vec::new();
    };
    let wanted: Vec<(PathBuf, &Path)> = missing
        .iter()
        .map(|worktree| (lenient_canonical(&worktree.path), worktree.path.as_path()))
        .collect();
    let mut found = Vec::new();
    for child in children.filter_map(Result::ok) {
        let admin = child.path();
        let Ok(text) = fs::read_to_string(admin.join("gitdir")) else {
            continue;
        };
        let target = resolve(&admin, text.trim());
        let Some(listed) = target.parent().map(lenient_canonical) else {
            continue;
        };
        if let Some((_, old)) = wanted.iter().find(|(path, _)| *path == listed) {
            found.push((lenient_canonical(&admin), old.to_path_buf()));
        }
    }
    found
}

fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Some(lenient_canonical(&resolve(dir, text.trim())))
}

/// `text` as a path, relative paths taken from `base`.
fn resolve(base: &Path, text: &str) -> PathBuf {
    let path = Path::new(text);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// The directory a `.git` file of `checkout` points to.
fn gitdir_target(checkout: &Path) -> Option<PathBuf> {
    let file = checkout.join(".git");
    if !fs::symlink_metadata(&file).ok()?.is_file() {
        return None;
    }
    let text = fs::read_to_string(&file).ok()?;
    let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    Some(lenient_canonical(&resolve(checkout, target)))
}

fn listed_paths(worktrees: &[Worktree]) -> Vec<PathBuf> {
    worktrees
        .iter()
        .map(|worktree| lenient_canonical(&worktree.path))
        .collect()
}

/// The distinct parents of the worktrees.
fn parents(worktrees: &[Worktree]) -> BTreeSet<PathBuf> {
    worktrees
        .iter()
        .filter_map(|worktree| {
            lenient_canonical(&worktree.path)
                .parent()
                .map(Path::to_path_buf)
        })
        .collect()
}

/// Reads the `Cargo.lock` files below the present worktrees, and beside the worktrees when
/// `siblings` is set. `worktrees` lists every worktree git knows, `present` the paths of
/// those that exist.
pub fn find_others(worktrees: &[Worktree], present: &[PathBuf], siblings: bool) -> Others {
    let listed = listed_paths(worktrees);
    let mut others = Others::default();
    let mut seen = BTreeSet::new();
    let mut visit = |dir: &Path| {
        let lock = dir.join("Cargo.lock");
        if lock.is_file() && seen.insert(dir.to_path_buf()) {
            others.packages.extend(cargo_dirs::read_lock_file(&lock));
            others.roots.insert(dir.to_path_buf());
        }
    };
    let mut nested = None;
    for path in present {
        let mut budget = NESTED_LIMIT;
        if !walk(path, &listed, usize::MAX, false, &mut budget, &mut visit) {
            nested = Some(format!(
                "{} holds too many directories to look for other Cargo workspaces in",
                path.display()
            ));
        }
    }
    let mut incomplete = None;
    if siblings {
        let mut budget = SIBLING_LIMIT;
        for parent in parents(worktrees) {
            if !walk(
                &parent,
                &listed,
                SIBLING_DEPTH,
                true,
                &mut budget,
                &mut visit,
            ) {
                incomplete = Some(format!(
                    "there are too many directories beside the worktrees to look for other Cargo workspaces in {}",
                    parent.display()
                ));
            }
        }
    }
    others.nested_incomplete = nested;
    others.siblings_incomplete = incomplete;
    others
}

/// Calls `visit` for `start` and the directories below it, down to `depth` levels. Symlinks
/// are not followed, nor are other worktrees, Cargo build directories and `.git` directories.
/// Returns false when more than `budget` directory entries were read.
fn walk(
    start: &Path,
    listed: &[PathBuf],
    depth: usize,
    skip_hidden: bool,
    budget: &mut usize,
    visit: &mut dyn FnMut(&Path),
) -> bool {
    let start = lenient_canonical(start);
    let mut pending = vec![(start.clone(), 0usize)];
    while let Some((dir, level)) = pending.pop() {
        visit(&dir);
        if level >= depth {
            continue;
        }
        let Ok(children) = fs::read_dir(&dir) else {
            continue;
        };
        for child in children.filter_map(Result::ok) {
            if *budget == 0 {
                return false;
            }
            *budget -= 1;
            if !child.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let name = child.file_name();
            let name = name.to_string_lossy();
            if matches!(&*name, ".git" | "node_modules" | "target")
                || (skip_hidden && name.starts_with('.'))
            {
                continue;
            }
            let path = child.path();
            if listed.contains(&path) || layout::looks_like_build_dir(&path) {
                continue;
            }
            pending.push((path, level + 1));
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{Others, find_others, gitdir_target, walk};
    use crate::orphans::lenient_canonical;
    use crate::worktree::Worktree;

    fn worktree(path: &std::path::Path) -> Worktree {
        Worktree {
            path: path.to_path_buf(),
            branch: None,
            bare: false,
            detached: false,
            locked: false,
            prunable: false,
        }
    }

    fn lock(dir: &std::path::Path, package: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("Cargo.lock"),
            format!(
                "[[package]]\nname = \"{package}\"\nversion = \"1.0.0\"\nsource = \"registry+x\"\n"
            ),
        )
        .unwrap();
    }

    fn names(others: &Others) -> Vec<&str> {
        let mut names: Vec<&str> = others
            .packages
            .iter()
            .map(|package| package.name.as_str())
            .collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn reads_nested_workspaces_and_clones_beside_the_worktrees_only_when_asked() {
        let temp = tempfile::tempdir().unwrap();
        let base = lenient_canonical(temp.path());
        let main = base.join("code/repo");
        lock(&main, "own");
        lock(&main.join("tools/gen"), "nested");
        lock(&main.join("target/debug"), "inside_target");
        lock(&main.join("node_modules/pkg"), "inside_node_modules");
        lock(&base.join("code/clone"), "clone");
        lock(&base.join("code/group/deep/clone"), "too_deep");
        lock(&base.join("code/.hidden/clone"), "hidden");
        let worktrees = [worktree(&main)];
        let present = [main.clone()];

        let private = find_others(&worktrees, &present, false);
        assert_eq!(names(&private), ["nested", "own"]);

        let shared = find_others(&worktrees, &present, true);
        assert_eq!(names(&shared), ["clone", "nested", "own"]);
        assert!(shared.roots.contains(&base.join("code/clone")));
        assert!(shared.nested_incomplete.is_none() && shared.siblings_incomplete.is_none());
    }

    #[test]
    fn other_worktrees_are_not_searched_twice() {
        let temp = tempfile::tempdir().unwrap();
        let base = lenient_canonical(temp.path());
        let main = base.join("repo");
        lock(&main, "own");
        lock(&main.join(".worktrees/feature"), "feature");
        let worktrees = [worktree(&main), worktree(&main.join(".worktrees/feature"))];

        let others = find_others(&worktrees, std::slice::from_ref(&main), false);

        assert_eq!(names(&others), ["own"]);
    }

    #[test]
    fn an_exhausted_budget_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let base = lenient_canonical(temp.path());
        for index in 0..5 {
            fs::create_dir_all(base.join(format!("dir{index}"))).unwrap();
        }
        let mut visited = 0;
        let mut budget = 3;
        let complete = walk(&base, &[], 2, false, &mut budget, &mut |_| visited += 1);
        assert!(!complete);
        assert!(visited < 6);
        let mut budget = 100;
        assert!(walk(&base, &[], 2, false, &mut budget, &mut |_| {}));
    }

    #[test]
    fn reads_the_git_file_of_a_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let base = lenient_canonical(temp.path());
        let checkout = base.join("checkout");
        fs::create_dir_all(&checkout).unwrap();
        fs::create_dir_all(base.join("repo/.git/worktrees/x")).unwrap();
        assert_eq!(gitdir_target(&checkout), None);
        fs::write(checkout.join(".git"), "gitdir: ../repo/.git/worktrees/x\n").unwrap();
        assert_eq!(
            gitdir_target(&checkout),
            Some(lenient_canonical(&base.join("repo/.git/worktrees/x")))
        );
    }
}
