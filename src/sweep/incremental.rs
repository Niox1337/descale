//! Stale data in rustc incremental compilation directories.
//!
//! rustc keeps one directory per crate below `<profile>/incremental`, named `<crate>-<id>`.
//! Each compilation creates a session directory `s-<timestamp>-<random>-working` together with
//! the lock file `s-<timestamp>-<random>.lock` and renames the directory to
//! `s-<timestamp>-<random>-<svh>` when it finishes. rustc holds an exclusive lock on the lock
//! file while a session is in use. Timestamps are microseconds since the Unix epoch in base 36.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const LOCK_EXTENSION: &str = ".lock";

/// One session directory of a crate directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub name: String,
    /// File name of the lock file that guards the session.
    pub lock: String,
    pub timestamp: u128,
    pub finalized: bool,
}

/// Something to remove below an incremental directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// A crate directory whose newest entry is older than the cutoff.
    Stale {
        dir: PathBuf,
        newest: SystemTime,
        /// Session lock files inside the directory.
        locks: Vec<PathBuf>,
    },
    /// A session directory of a crate directory that has a newer finalized session.
    Superseded { dir: PathBuf, lock: PathBuf },
}

/// Parses a session directory name. Lock files and other names yield nothing.
pub fn parse_session(name: &str) -> Option<Session> {
    if !name.starts_with("s-") || name.ends_with(LOCK_EXTENSION) {
        return None;
    }
    let dashes: Vec<usize> = name.match_indices('-').map(|(index, _)| index).collect();
    if dashes.len() != 3 {
        return None;
    }
    let timestamp = decode_base36(&name[dashes[0] + 1..dashes[1]])?;
    Some(Session {
        name: name.to_owned(),
        lock: format!("{}{LOCK_EXTENSION}", &name[..dashes[2]]),
        timestamp,
        finalized: !name.ends_with("-working"),
    })
}

fn decode_base36(text: &str) -> Option<u128> {
    if text.is_empty() {
        return None;
    }
    text.chars().try_fold(0u128, |value, ch| {
        let digit = ch.to_digit(36)?;
        value.checked_mul(36)?.checked_add(u128::from(digit))
    })
}

/// Sessions that are older than the newest finalized session of the same crate directory.
/// The newest finalized session and anything newer, such as a running compilation, are kept.
pub fn superseded(sessions: &[Session]) -> Vec<&Session> {
    let Some(newest) = sessions
        .iter()
        .filter(|session| session.finalized)
        .map(|session| session.timestamp)
        .max()
    else {
        return Vec::new();
    };
    sessions
        .iter()
        .filter(|session| session.timestamp < newest)
        .collect()
}

/// Inspects the crate directories below the incremental directory `dir`.
pub fn inspect(dir: &Path, cutoff: Option<SystemTime>) -> Vec<Finding> {
    let mut findings = Vec::new();
    for crate_dir in sorted_children(dir) {
        if !fs::symlink_metadata(&crate_dir).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let names: Vec<String> = sorted_children(&crate_dir)
            .iter()
            .filter_map(|path| path.file_name()?.to_str().map(str::to_owned))
            .collect();
        let newest = newest_modification(&crate_dir);
        if let (Some(newest), Some(cutoff)) = (newest, cutoff) {
            if newest < cutoff {
                let locks = names
                    .iter()
                    .filter(|name| name.starts_with("s-") && name.ends_with(LOCK_EXTENSION))
                    .map(|name| crate_dir.join(name))
                    .collect();
                findings.push(Finding::Stale {
                    dir: crate_dir,
                    newest,
                    locks,
                });
                continue;
            }
        }
        let sessions: Vec<Session> = names
            .iter()
            .filter(|name| crate_dir.join(name).is_dir())
            .filter_map(|name| parse_session(name))
            .collect();
        for session in superseded(&sessions) {
            findings.push(Finding::Superseded {
                dir: crate_dir.join(&session.name),
                lock: crate_dir.join(&session.lock),
            });
        }
    }
    findings
}

fn sorted_children(dir: &Path) -> Vec<PathBuf> {
    let mut children: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default();
    children.sort();
    children
}

/// The latest modification time of the files below `dir`, without following symlinks.
/// A directory without files reports its own modification time.
pub fn newest_modification(dir: &Path) -> Option<SystemTime> {
    newest_file(dir).or_else(|| fs::symlink_metadata(dir).ok()?.modified().ok())
}

fn newest_file(dir: &Path) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    for child in sorted_children(dir) {
        let Ok(meta) = fs::symlink_metadata(&child) else {
            continue;
        };
        let time = if meta.is_dir() {
            newest_file(&child)
        } else {
            meta.modified().ok()
        };
        if let Some(time) = time {
            newest = Some(newest.map_or(time, |current| current.max(time)));
        }
    }
    newest
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use super::{Finding, inspect, parse_session, superseded};

    const DAY: Duration = Duration::from_secs(86_400);

    /// Moves the modification time of every file below `path` back by `by`.
    fn age(path: &Path, by: Duration) {
        let time = SystemTime::now() - by;
        if path.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                age(&entry.unwrap().path(), by);
            }
        } else {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(time)
                .unwrap();
        }
    }

    fn session(root: &Path, krate: &str, name: &str, lock: &str) {
        fs::create_dir_all(root.join(krate).join(name)).unwrap();
        fs::write(root.join(krate).join(name).join("dep-graph.bin"), "graph").unwrap();
        fs::write(root.join(krate).join(lock), "").unwrap();
    }

    #[test]
    fn parses_session_names_like_rustc() {
        let finalized = parse_session("s-howyll8qxn-0x4iv6a-4kiv1ka0ao9e7daebzke8tgli").unwrap();
        assert_eq!(finalized.lock, "s-howyll8qxn-0x4iv6a.lock");
        assert!(finalized.finalized);
        let working = parse_session("s-howyll8qxo-1abc-working").unwrap();
        assert!(!working.finalized);
        assert!(working.timestamp > finalized.timestamp);
        assert_eq!(parse_session("s-howyll8qxn-0x4iv6a.lock"), None);
        assert_eq!(parse_session("s-howyll8qxn-0x4iv6a"), None);
        assert_eq!(parse_session("s-h!w-0x4-abc"), None);
        assert_eq!(parse_session("query-cache.bin"), None);
    }

    #[test]
    fn keeps_the_newest_finalized_session_and_newer_work() {
        let names = [
            "s-a0-1-svh1",
            "s-a1-2-working",
            "s-a2-3-svh3",
            "s-a3-4-working",
        ];
        let sessions: Vec<_> = names
            .iter()
            .map(|name| parse_session(name).unwrap())
            .collect();
        let old: Vec<&str> = superseded(&sessions)
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(old, ["s-a0-1-svh1", "s-a1-2-working"]);

        let only_working = [parse_session("s-a0-1-working").unwrap()];
        assert!(superseded(&only_working).is_empty());
    }

    #[test]
    fn finds_stale_crate_directories_and_superseded_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        session(root, "old-1abc", "s-a0-1-svh1", "s-a0-1.lock");
        age(&root.join("old-1abc"), 30 * DAY);
        session(root, "app-2def", "s-a0-1-svh1", "s-a0-1.lock");
        session(root, "app-2def", "s-a2-3-svh3", "s-a2-3.lock");
        session(root, "app-2def", "s-a3-4-working", "s-a3-4.lock");

        let findings = inspect(root, Some(SystemTime::now() - 14 * DAY));

        assert_eq!(findings.len(), 2, "{findings:?}");
        assert!(findings.contains(&Finding::Superseded {
            dir: root.join("app-2def/s-a0-1-svh1"),
            lock: root.join("app-2def/s-a0-1.lock"),
        }));
        let stale = findings.iter().find_map(|finding| match finding {
            Finding::Stale { dir, locks, .. } => Some((dir.clone(), locks.clone())),
            Finding::Superseded { .. } => None,
        });
        assert_eq!(
            stale,
            Some((
                root.join("old-1abc"),
                vec![root.join("old-1abc/s-a0-1.lock")]
            ))
        );

        assert!(
            inspect(root, None)
                .iter()
                .all(|finding| matches!(finding, Finding::Superseded { .. }))
        );
    }
}
