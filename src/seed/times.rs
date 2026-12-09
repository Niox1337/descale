//! Modification times of the files of the worktree being seeded.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::{Summary, canonical, normalize};

/// Prepares the modification times in the destination so that Cargo's own check finds the
/// cloned units of the worktree's packages up to date exactly when their sources are.
///
/// Cargo decides whether a path package is fresh by comparing the modification times of its
/// source files with its build outputs. A file that is byte for byte identical to the same
/// file of the source worktree gets the source's modification time, so it is older than the
/// cloned outputs. Every other file, changed or new, is touched, so it is newer than the cloned
/// outputs and Cargo rebuilds what depends on it.
///
/// `dirs` are walked completely. `extras` are paths relative to the worktree root that units
/// name outside of their own directory, such as the files a build script watches. Returns the
/// reason when the times of some file cannot be trusted, in which case the units of the
/// worktree must not be cloned.
pub(super) fn sync_times(
    source_root: &Path,
    destination_root: &Path,
    dirs: &[PathBuf],
    extras: &[PathBuf],
    skip: &[PathBuf],
    summary: &mut Summary,
) -> Result<(), String> {
    let mut sync = Sync {
        source_root: canonical(source_root),
        destination_root: canonical(destination_root),
        skip: skip.iter().map(|path| canonical(path)).collect(),
        done: BTreeMap::new(),
        now: SystemTime::now(),
        dated: 0,
        touched: 0,
        failure: None,
    };
    for dir in dirs {
        sync.directory(dir);
    }
    for relative in extras {
        sync.extra(relative);
    }
    summary.dated_files += sync.dated;
    summary.touched_files += sync.touched;
    sync.failure.map_or(Ok(()), Err)
}

struct Sync {
    source_root: PathBuf,
    destination_root: PathBuf,
    skip: Vec<PathBuf>,
    /// Paths that were handled, with whether they equal their counterpart in the source.
    /// A directory counts as different while it is still being handled, which ends loops.
    done: BTreeMap<PathBuf, bool>,
    now: SystemTime,
    dated: usize,
    touched: usize,
    failure: Option<String>,
}

impl Sync {
    fn fail(&mut self, reason: String) {
        self.failure.get_or_insert(reason);
    }

    /// Handles one directory of the destination and returns whether it holds exactly what the
    /// same directory of the source worktree holds.
    fn directory(&mut self, dir: &Path) -> bool {
        let dir = canonical(dir);
        if let Some(identical) = self.done.get(&dir) {
            return *identical;
        }
        self.done.insert(dir.clone(), false);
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
            if kind.is_dir() && self.is_skipped(&name, &path) {
                continue;
            }
            identical &= self.visit(&path, &source_dir.join(&name));
            names.insert(name);
        }
        if identical {
            let missing = std::fs::read_dir(&source_dir)
                .into_iter()
                .flat_map(|entries| entries.filter_map(Result::ok))
                .any(|entry| {
                    !names.contains(&entry.file_name())
                        && !(entry.file_type().is_ok_and(|kind| kind.is_dir())
                            && self.is_skipped(&entry.file_name(), &entry.path()))
                });
            identical = !missing;
        }
        let time = match std::fs::metadata(&source_dir).and_then(|meta| meta.modified()) {
            Ok(time) if identical => time,
            _ => self.now,
        };
        let _ = set_mtime(&dir, time);
        self.done.insert(dir, identical);
        identical
    }

    /// Handles the entry `path` of the destination, which `counterpart` is in the source.
    fn visit(&mut self, path: &Path, counterpart: &Path) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if meta.is_dir() {
            self.directory(path)
        } else if meta.is_file() {
            self.file(path, Some(counterpart))
        } else if meta.file_type().is_symlink() {
            self.symlink(path, counterpart)
        } else {
            false
        }
    }

    /// Cargo reads through symbolic links, so the modification time of the file a link points
    /// to decides, wherever it lives.
    fn symlink(&mut self, link: &Path, counterpart: &Path) -> bool {
        let same_link = matches!(
            (std::fs::read_link(link), std::fs::read_link(counterpart)),
            (Ok(ours), Ok(theirs)) if ours == theirs
        );
        let Ok(target) = link.canonicalize() else {
            return false;
        };
        let Ok(relative) = target.strip_prefix(&self.destination_root) else {
            // Outside of the worktree both links must reach the very same file.
            if counterpart.canonicalize().ok().as_deref() != Some(target.as_path()) {
                self.fail(format!(
                    "The link {} points outside of the worktree to {}, which the source worktree does not use",
                    link.display(),
                    target.display()
                ));
            }
            return same_link;
        };
        if self.is_inside_skipped(&target) {
            return false;
        }
        let source_target = self.source_root.join(relative);
        let reaches_same =
            counterpart.canonicalize().ok().as_deref() == Some(source_target.as_path());
        let identical = if target.is_dir() {
            self.directory(&target)
        } else {
            self.file(&target, reaches_same.then_some(source_target.as_path()))
        };
        same_link && reaches_same && identical
    }

    fn file(&mut self, destination: &Path, source: Option<&Path>) -> bool {
        if let Some(identical) = self.done.get(destination) {
            return *identical;
        }
        let same = source.is_some_and(|source| files_equal(destination, source));
        let time =
            match source.map(|source| std::fs::metadata(source).and_then(|meta| meta.modified())) {
                Some(Ok(time)) if same => time,
                _ => self.now,
            };
        if let Err(err) = set_mtime(destination, time) {
            // A changed file that keeps an old time would look built, an identical one only
            // costs a rebuild.
            if !same {
                self.fail(format!(
                    "The modification time of {} cannot be changed ({err})",
                    destination.display()
                ));
            }
            self.done.insert(destination.to_path_buf(), same);
            return same;
        }
        if same {
            self.dated += 1;
        } else {
            self.touched += 1;
        }
        self.done.insert(destination.to_path_buf(), same);
        same
    }

    /// Handles a path that units name relative to the worktree root.
    fn extra(&mut self, relative: &Path) {
        let source = normalize(&self.source_root.join(relative));
        let destination = normalize(&self.destination_root.join(relative));
        if source == destination {
            // Both worktrees share the file, so the build of the source saw it as it is.
            return;
        }
        if destination.starts_with(&self.destination_root) {
            self.visit(&destination, &source);
        } else if !(destination.is_file() && files_equal(&destination, &source)) {
            self.fail(format!(
                "The file {} lies outside of the worktree and differs from the source worktree's",
                destination.display()
            ));
        }
    }

    /// Build output, repository data and other repositories nested in the worktree are left alone.
    fn is_skipped(&self, name: &OsStr, path: &Path) -> bool {
        let build_directory = name == "target"
            && (path.join("CACHEDIR.TAG").exists() || path.join(".rustc_info.json").exists());
        name == ".git"
            || build_directory
            || self.skip.iter().any(|skip| canonical(path) == *skip)
            || (path.join(".git").exists() && canonical(path) != self.destination_root)
    }

    fn is_inside_skipped(&self, path: &Path) -> bool {
        self.skip.iter().any(|skip| path.starts_with(skip))
            || path.starts_with(self.destination_root.join(".git"))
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
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use super::super::tests::write;
    use super::{set_mtime, sync_times};
    use crate::seed::Summary;

    fn old() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000)
    }

    fn modified(root: &Path, name: &str) -> SystemTime {
        fs::symlink_metadata(root.join(name))
            .unwrap()
            .modified()
            .unwrap()
    }

    fn is_recent(time: SystemTime) -> bool {
        time > old() + Duration::from_secs(1_000_000)
    }

    /// Writes a file with the given text and an old modification time.
    fn text(root: &Path, name: &str, content: &str) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        set_mtime(&path, old()).unwrap();
    }

    #[test]
    fn dates_identical_files_like_the_source_and_touches_the_others() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        for (root, changed) in [(&source, "old text"), (&destination, "new text")] {
            write(root, "pkg/src/same.rs", 50);
            fs::write(root.join("pkg/src/changed.rs"), changed).unwrap();
            write(root, "pkg/target/debug/artifact", 50);
            write(root, "pkg/target/CACHEDIR.TAG", 5);
            // A module named like the build directory is source code.
            write(root, "pkg/src/target/mod.rs", 20);
        }
        write(&destination, "pkg/src/new.rs", 10);
        for name in [
            "pkg/src/same.rs",
            "pkg/src/changed.rs",
            "pkg/src/target/mod.rs",
        ] {
            set_mtime(&source.join(name), old()).unwrap();
        }
        set_mtime(&destination.join("pkg/target/debug/artifact"), old()).unwrap();

        let mut summary = Summary::default();
        let fine = sync_times(
            &source,
            &destination,
            &[destination.join("pkg")],
            &[],
            &[],
            &mut summary,
        );

        assert_eq!(fine, Ok(()));
        assert_eq!(modified(&destination, "pkg/src/same.rs"), old());
        assert_eq!(modified(&destination, "pkg/src/target/mod.rs"), old());
        assert!(is_recent(modified(&destination, "pkg/src/changed.rs")));
        assert!(is_recent(modified(&destination, "pkg/src/new.rs")));
        assert_eq!(modified(&destination, "pkg/target/debug/artifact"), old());
        assert_eq!((summary.dated_files, summary.touched_files), (2, 2));
    }

    #[cfg(unix)]
    #[test]
    fn follows_symbolic_links_to_files_outside_of_the_package() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        for (root, shared) in [(&source, "one"), (&destination, "two")] {
            text(root, "shared/data.txt", shared);
            text(root, "shared/same.txt", "same");
            fs::create_dir_all(root.join("pkg/src")).unwrap();
            symlink("../../shared/data.txt", root.join("pkg/src/data.txt")).unwrap();
            symlink("../../shared/same.txt", root.join("pkg/src/same.txt")).unwrap();
        }

        let mut summary = Summary::default();
        let result = sync_times(
            &source,
            &destination,
            &[destination.join("pkg")],
            &[],
            &[],
            &mut summary,
        );

        assert_eq!(result, Ok(()));
        assert!(is_recent(modified(&destination, "shared/data.txt")));
        assert_eq!(modified(&destination, "shared/same.txt"), old());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_links_that_leave_the_worktree_for_another_file() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        text(temp.path(), "one.txt", "one");
        text(temp.path(), "two.txt", "two");
        for (root, outside) in [(&source, "one.txt"), (&destination, "two.txt")] {
            fs::create_dir_all(root.join("pkg")).unwrap();
            symlink(temp.path().join(outside), root.join("pkg/link")).unwrap();
        }

        let mut summary = Summary::default();
        let result = sync_times(
            &source,
            &destination,
            &[destination.join("pkg")],
            &[],
            &[],
            &mut summary,
        );

        let reason = result.unwrap_err();
        assert!(
            reason.contains("points outside of the worktree"),
            "{reason}"
        );
    }

    #[test]
    fn dates_the_paths_that_builds_watch_outside_of_their_package() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        for root in [&source, &destination] {
            text(root, "pkg/build.rs", "fn main() {}");
            text(root, "templates/a.txt", "a");
            text(root, "docs/note.md", "note");
        }
        text(&source, "templates/b.txt", "b");
        text(&destination, "docs/note.md", "edited");
        let watched = [
            Path::new("templates").to_path_buf(),
            Path::new("docs/note.md").to_path_buf(),
            // Both worktrees share this one, it is left alone.
            Path::new("../shared.txt").to_path_buf(),
        ];

        let mut summary = Summary::default();
        let result = sync_times(
            &source,
            &destination,
            &[destination.join("pkg")],
            &watched,
            &[],
            &mut summary,
        );

        assert_eq!(result, Ok(()));
        assert_eq!(modified(&destination, "templates/a.txt"), old());
        // The destination lacks b.txt, which a directory that is watched must show.
        assert!(is_recent(modified(&destination, "templates")));
        assert!(is_recent(modified(&destination, "docs/note.md")));
    }

    #[test]
    fn refuses_watched_files_outside_of_the_worktree_that_differ() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("one/source");
        let destination = temp.path().join("two/destination");
        text(&temp.path().join("one"), "shared.txt", "one");
        text(&temp.path().join("two"), "shared.txt", "two");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&destination).unwrap();
        let watched = [Path::new("../shared.txt").to_path_buf()];

        let reason = sync_times(
            &source,
            &destination,
            &[],
            &watched,
            &[],
            &mut Summary::default(),
        )
        .unwrap_err();

        assert!(reason.contains("outside of the worktree"), "{reason}");

        text(&temp.path().join("two"), "shared.txt", "one");
        assert_eq!(
            sync_times(
                &source,
                &destination,
                &[],
                &watched,
                &[],
                &mut Summary::default()
            ),
            Ok(())
        );
    }
}
