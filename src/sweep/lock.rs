//! Advisory locks that Cargo and rustc take on build directories.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// Lock files Cargo holds in a profile directory while it builds. Layout v2 splits the lock
/// between the build directory (`.cargo-build-lock`) and the target directory
/// (`.cargo-artifact-lock`), the legacy layout uses `.cargo-lock`.
pub const CARGO_LOCK_FILES: [&str; 3] =
    [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

/// Locks held by this process. Dropping the value releases them.
#[derive(Debug, Default)]
pub struct Held {
    #[cfg_attr(not(unix), allow(dead_code))]
    files: Vec<File>,
}

/// Why a directory or session could not be locked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Busy {
    /// Another process holds the lock file at this path.
    InUse(PathBuf),
    /// A profile directory without any Cargo lock file, so a running build cannot be ruled out.
    NoLockFile,
    /// The lock file at this path could not be locked.
    Failed(PathBuf, String),
}

impl Busy {
    pub fn reason(&self) -> String {
        match self {
            Self::InUse(_) => "in use by Cargo or rustc".to_owned(),
            Self::NoLockFile => "has no Cargo lock file".to_owned(),
            Self::Failed(path, err) => format!("cannot lock {}: {err}", path.display()),
        }
    }
}

/// Takes every Cargo lock file of the profile directory `dir`. A directory without any of
/// them is refused.
pub fn lock_profile(dir: &Path) -> Result<Held, Busy> {
    let present = cargo_lock_files(dir);
    if present.is_empty() {
        return Err(Busy::NoLockFile);
    }
    lock_all(&present)
}

/// Takes the Cargo lock files that exist in any of the profile directories `dirs`.
pub fn lock_existing(dirs: &[PathBuf]) -> Result<Held, Busy> {
    let present: Vec<PathBuf> = dirs.iter().flat_map(|dir| cargo_lock_files(dir)).collect();
    lock_all(&present)
}

fn cargo_lock_files(dir: &Path) -> Vec<PathBuf> {
    CARGO_LOCK_FILES
        .iter()
        .map(|name| dir.join(name))
        .filter(|path| path.is_file())
        .collect()
}

/// Takes a shared lock on the Cargo lock files that exist in any of the profile directories
/// `dirs`. Other shared holders may coexist, a running build excludes it.
pub fn lock_existing_shared(dirs: &[PathBuf]) -> Result<Held, Busy> {
    let present: Vec<PathBuf> = dirs.iter().flat_map(|dir| cargo_lock_files(dir)).collect();
    lock_with(&present, Mode::Shared)
}

/// Takes an exclusive lock on each file in `paths`. Files that do not exist are skipped.
pub fn lock_all(paths: &[PathBuf]) -> Result<Held, Busy> {
    lock_with(paths, Mode::Exclusive)
}

#[derive(Clone, Copy)]
enum Mode {
    Shared,
    Exclusive,
}

fn lock_with(paths: &[PathBuf], mode: Mode) -> Result<Held, Busy> {
    let mut held = Held::default();
    for path in paths {
        match try_lock(path, mode) {
            Ok(Lock::Held(file)) => held.files.push(file),
            Ok(Lock::Free) => {}
            Ok(Lock::Busy) => return Err(Busy::InUse(path.clone())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(Busy::Failed(path.clone(), err.to_string())),
        }
    }
    Ok(held)
}

enum Lock {
    /// The lock is taken and stays taken while the file is open.
    #[cfg_attr(not(unix), allow(dead_code))]
    Held(File),
    /// Nobody holds the lock, but it was not kept.
    #[cfg_attr(unix, allow(dead_code))]
    Free,
    Busy,
}

/// Tries to take an exclusive `flock` without waiting. Cargo and rustc lock with `flock` on
/// Unix, so a build that is running makes this fail.
#[cfg(unix)]
fn try_lock(path: &Path, mode: Mode) -> io::Result<Lock> {
    use std::os::fd::AsRawFd;

    let file = File::open(path)?;
    let operation = match mode {
        Mode::Shared => libc::LOCK_SH,
        Mode::Exclusive => libc::LOCK_EX,
    };
    // SAFETY: the descriptor stays open for the whole call.
    let status = unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) };
    if status == 0 {
        return Ok(Lock::Held(file));
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::WouldBlock {
        Ok(Lock::Busy)
    } else {
        Err(err)
    }
}

/// Opens the file without sharing, which fails while Cargo or rustc has it open.
///
/// shortcut: the check is not held while deleting and an open handle is taken as a lock,
/// upgrade to `LockFileEx` kept for the whole removal when builds on Windows must be protected
/// against a build that starts during a sweep.
#[cfg(windows)]
fn try_lock(path: &Path, _mode: Mode) -> io::Result<Lock> {
    use std::os::windows::fs::OpenOptionsExt;

    /// `ERROR_SHARING_VIOLATION`, returned while another process has the file open.
    const SHARING_VIOLATION: i32 = 32;
    match std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(path)
    {
        Ok(_) => Ok(Lock::Free),
        Err(err) if err.raw_os_error() == Some(SHARING_VIOLATION) => Ok(Lock::Busy),
        Err(err) => Err(err),
    }
}

#[cfg(not(any(unix, windows)))]
fn try_lock(path: &Path, _mode: Mode) -> io::Result<Lock> {
    std::fs::metadata(path).map(|_| Lock::Free)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs::{self, File};
    use std::os::fd::AsRawFd;

    use super::{Busy, lock_existing, lock_existing_shared, lock_profile};

    #[test]
    fn a_profile_locked_by_another_holder_is_busy_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join(".cargo-build-lock");
        fs::write(&lock, "").unwrap();
        let other = File::open(&lock).unwrap();
        // SAFETY: the descriptor is open for the whole call.
        let status = unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
        assert_eq!(status, 0);

        assert_eq!(
            lock_profile(dir.path()).unwrap_err(),
            Busy::InUse(lock.clone())
        );
        drop(other);
        let held = lock_profile(dir.path()).unwrap();
        assert_eq!(lock_profile(dir.path()).unwrap_err(), Busy::InUse(lock));
        drop(held);
        assert!(lock_profile(dir.path()).is_ok());
    }

    #[test]
    fn a_profile_without_lock_files_is_refused_unless_existing_ones_suffice() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(lock_profile(dir.path()).unwrap_err(), Busy::NoLockFile);
        assert!(lock_existing(&[dir.path().to_path_buf()]).is_ok());
    }

    #[test]
    fn shared_holders_coexist_and_exclude_an_exclusive_holder() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join(".cargo-build-lock");
        fs::write(&lock, "").unwrap();
        let dirs = [dir.path().to_path_buf()];

        let first = lock_existing_shared(&dirs).unwrap();
        let second = lock_existing_shared(&dirs).unwrap();
        assert_eq!(lock_existing(&dirs).unwrap_err(), Busy::InUse(lock.clone()));
        drop((first, second));
        assert!(lock_existing(&dirs).is_ok());
    }
}
