//! Modification times of the files of the worktree being seeded.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::{Summary, canonical};

/// Prepares the modification times in the destination so that Cargo's own check finds the
/// cloned units of the worktree's packages up to date exactly when their sources are.
///
/// Cargo decides whether a path package is fresh by comparing the modification times of its
/// source files with its build outputs. A file that is byte for byte identical to the same
/// file of the source worktree gets the source's modification time, so it is older than the
/// cloned outputs. Every other file, changed or new, is touched, so it is newer than the cloned
/// outputs and Cargo rebuilds what depends on it. Returns false when a changed file could not
/// be touched, in which case the units of the worktree must not be cloned.
pub(super) fn sync_times(
    source_root: &Path,
    destination_root: &Path,
    dirs: &[PathBuf],
    skip: &[PathBuf],
    summary: &mut Summary,
) -> bool {
    let mut sync = Sync {
        source_root: canonical(source_root),
        destination_root: canonical(destination_root),
        skip: skip.iter().map(|path| canonical(path)).collect(),
        seen: BTreeSet::new(),
        now: SystemTime::now(),
        dated: 0,
        touched: 0,
        failed: false,
    };
    for dir in dirs {
        sync.directory(dir);
    }
    summary.dated_files += sync.dated;
    summary.touched_files += sync.touched;
    !sync.failed
}

struct Sync {
    source_root: PathBuf,
    destination_root: PathBuf,
    skip: Vec<PathBuf>,
    seen: BTreeSet<PathBuf>,
    now: SystemTime,
    dated: usize,
    touched: usize,
    failed: bool,
}

impl Sync {
    /// Handles one directory of the destination and returns whether it holds exactly what the
    /// same directory of the source worktree holds.
    fn directory(&mut self, dir: &Path) -> bool {
        let dir = canonical(dir);
        if !self.seen.insert(dir.clone()) {
            return false;
        }
        let Ok(relative) = dir.strip_prefix(&self.destination_root) else {
            return false;
        };
        let source_dir = self.source_root.join(relative);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return false;
        };
        let mut identical = source_dir.is_dir();
        let mut names = BTreeSet::new();
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                identical = false;
                continue;
            };
            if kind.is_dir() {
                if self.is_skipped(&name, &path) {
                    continue;
                }
                names.insert(name);
                identical &= self.directory(&path);
            } else if kind.is_file() {
                let counterpart = source_dir.join(&name);
                names.insert(name);
                identical &= self.file(&path, &counterpart);
            } else {
                names.insert(name);
                identical = false;
            }
        }
        if identical {
            let missing = std::fs::read_dir(&source_dir)
                .into_iter()
                .flat_map(|entries| entries.filter_map(Result::ok))
                .any(|entry| {
                    !names.contains(&entry.file_name())
                        && !self.is_skipped(&entry.file_name(), &entry.path())
                });
            identical = !missing;
        }
        let time = match std::fs::metadata(&source_dir).and_then(|meta| meta.modified()) {
            Ok(time) if identical => time,
            _ => self.now,
        };
        let _ = set_mtime(&dir, time);
        identical
    }

    fn file(&mut self, destination: &Path, source: &Path) -> bool {
        let same = files_equal(destination, source);
        let time = match std::fs::metadata(source).and_then(|meta| meta.modified()) {
            Ok(time) if same => time,
            _ => self.now,
        };
        if set_mtime(destination, time).is_err() {
            // A changed file that keeps an old time would look built, an identical one only
            // costs a rebuild.
            self.failed |= !same;
            return same;
        }
        if same {
            self.dated += 1;
        } else {
            self.touched += 1;
        }
        same
    }

    /// Build output, repository data and other repositories nested in the worktree are left alone.
    fn is_skipped(&self, name: &std::ffi::OsStr, path: &Path) -> bool {
        name == ".git"
            || name == "target"
            || self.skip.iter().any(|skip| canonical(path) == *skip)
            || (path.join(".git").exists() && canonical(path) != self.destination_root)
    }
}

/// Whether both paths are regular files with the same content.
fn files_equal(first: &Path, second: &Path) -> bool {
    let (Ok(a), Ok(b)) = (std::fs::metadata(first), std::fs::metadata(second)) else {
        return false;
    };
    if !a.is_file() || !b.is_file() || a.len() != b.len() {
        return false;
    }
    let (Ok(mut a), Ok(mut b)) = (std::fs::File::open(first), std::fs::File::open(second)) else {
        return false;
    };
    let (mut left, mut right) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let (Ok(read_left), Ok(read_right)) = (a.read(&mut left), b.read(&mut right)) else {
            return false;
        };
        if read_left != read_right {
            // A short read on one side only, compare what both can deliver by retrying whole.
            return files_equal_slow(first, second);
        }
        if read_left == 0 {
            return true;
        }
        if left[..read_left] != right[..read_right] {
            return false;
        }
    }
}

fn files_equal_slow(first: &Path, second: &Path) -> bool {
    matches!((std::fs::read(first), std::fs::read(second)), (Ok(a), Ok(b)) if a == b)
}

/// Sets the modification time of a file or directory without following symlinks.
#[cfg(unix)]
pub(super) fn set_mtime(path: &Path, time: SystemTime) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let since_epoch = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(std::io::Error::other)?;
    let modified = libc::timespec {
        tv_sec: since_epoch.as_secs() as libc::time_t,
        tv_nsec: since_epoch.subsec_nanos() as _,
    };
    let keep = libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_OMIT as _,
    };
    let times = [keep, modified];
    let path =
        std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    // SAFETY: `path` is a NUL terminated string and `times` holds the two timespecs the call reads.
    let status = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
pub(super) fn set_mtime(path: &Path, time: SystemTime) -> std::io::Result<()> {
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    file.set_modified(time)
}


#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, SystemTime};

    use super::{set_mtime, sync_times};
    use crate::seed::Summary;
    use super::super::tests::write;

    #[test]
    fn dates_identical_files_like_the_source_and_touches_the_others() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        for (root, changed) in [(&source, "old text"), (&destination, "new text")] {
            write(root, "pkg/src/same.rs", 50);
            fs::write(root.join("pkg/src/changed.rs"), changed).unwrap();
            write(root, "pkg/target/debug/artifact", 50);
        }
        write(&destination, "pkg/src/new.rs", 10);
        for name in ["pkg/src/same.rs", "pkg/src/changed.rs"] {
            set_mtime(&source.join(name), old).unwrap();
        }
        set_mtime(&destination.join("pkg/target/debug/artifact"), old).unwrap();

        let mut summary = Summary::default();
        let fine = sync_times(
            &source,
            &destination,
            &[destination.join("pkg")],
            &[],
            &mut summary,
        );

        assert!(fine);
        let modified = |name: &str| {
            fs::metadata(destination.join(name))
                .unwrap()
                .modified()
                .unwrap()
        };
        assert_eq!(modified("pkg/src/same.rs"), old);
        assert!(modified("pkg/src/changed.rs") > old + Duration::from_secs(1_000_000));
        assert!(modified("pkg/src/new.rs") > old + Duration::from_secs(1_000_000));
        assert_eq!(modified("pkg/target/debug/artifact"), old);
        assert_eq!((summary.dated_files, summary.touched_files), (1, 2));
    }
}
