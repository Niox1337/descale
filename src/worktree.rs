//! Discovery of the git worktrees that belong to a repository.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::Error;

/// A single entry of `git worktree list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    /// Short branch name, absent for a detached HEAD or a bare entry.
    pub branch: Option<String>,
    pub bare: bool,
    pub detached: bool,
    /// The worktree is locked, which git does for worktrees on storage that may be unmounted.
    pub locked: bool,
    /// Git considers the worktree administrative data stale because its directory is gone.
    pub prunable: bool,
}

/// Lists every worktree of the repository that contains `dir`.
pub fn list(dir: &Path) -> Result<Vec<Worktree>, Error> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .map_err(|source| Error::Io {
            context: "failed to run git".to_owned(),
            source,
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Git(stderr.trim().to_owned()));
    }
    Ok(parse_porcelain(&String::from_utf8_lossy(&output.stdout)))
}

/// Parses the output of `git worktree list --porcelain`.
///
/// shortcut: paths with newlines or non-UTF-8 bytes are not handled, upgrade to `-z` parsing when git 2.36 is the minimum.
fn parse_porcelain(text: &str) -> Vec<Worktree> {
    let mut worktrees = Vec::new();
    let mut current: Option<Worktree> = None;
    for line in text.lines() {
        if line.is_empty() {
            worktrees.extend(current.take());
            continue;
        }
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        if key == "worktree" {
            worktrees.extend(current.take());
            current = Some(Worktree {
                path: PathBuf::from(value),
                branch: None,
                bare: false,
                detached: false,
                locked: false,
                prunable: false,
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        match key {
            "branch" => {
                let name = value.strip_prefix("refs/heads/").unwrap_or(value);
                entry.branch = Some(name.to_owned());
            }
            "bare" => entry.bare = true,
            "detached" => entry.detached = true,
            "locked" => entry.locked = true,
            "prunable" => entry.prunable = true,
            _ => {}
        }
    }
    worktrees.extend(current);
    worktrees
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::parse_porcelain;

    #[test]
    fn parses_branch_detached_and_prunable_entries() {
        let text = "\
worktree /work/repo
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /work/feature-x
HEAD 2222222222222222222222222222222222222222
branch refs/heads/feature/x
locked agent is running

worktree /work/review
HEAD 3333333333333333333333333333333333333333
detached

worktree /work/gone
HEAD 4444444444444444444444444444444444444444
branch refs/heads/gone
prunable gitdir file points to non-existent location
";
        let worktrees = parse_porcelain(text);
        assert_eq!(worktrees.len(), 4);
        assert_eq!(worktrees[0].path, PathBuf::from("/work/repo"));
        assert_eq!(worktrees[0].branch.as_deref(), Some("main"));
        assert_eq!(worktrees[1].branch.as_deref(), Some("feature/x"));
        assert!(worktrees[1].locked);
        assert!(!worktrees[0].locked);
        assert!(worktrees[2].detached);
        assert_eq!(worktrees[2].branch, None);
        assert!(worktrees[3].prunable);
        assert!(!worktrees[0].prunable);
    }

    #[test]
    fn parses_bare_repository_and_paths_with_spaces() {
        let text = "\
worktree /srv/my repo.git
bare

worktree /srv/my checkout
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main
";
        let worktrees = parse_porcelain(text);
        assert_eq!(worktrees.len(), 2);
        assert!(worktrees[0].bare);
        assert_eq!(worktrees[1].path, PathBuf::from("/srv/my checkout"));
    }
}
