//! Byte for byte backups of files that a command edits.
//!
//! A journaled backup also writes the original bytes to a directory inside the git directory,
//! so a run that is killed without a chance to clean up is undone by the next run.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::Error;

/// Name of the journal directory.
const JOURNAL: &str = "descale-trim-backup";
/// First line of a journal file.
const HEADER: &str = "descale trim backup 1";

/// The original bytes of a set of files, written back when the backup is dropped unless
/// [`Backup::keep`] is called first. A missing file is removed again on restore.
#[derive(Debug)]
pub struct Backup {
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
    armed: bool,
    journal: Option<PathBuf>,
}

impl Backup {
    pub fn new(paths: &[PathBuf]) -> Result<Self, Error> {
        let mut files = Vec::new();
        for path in paths {
            if files.iter().any(|(known, _)| known == path) {
                continue;
            }
            let bytes = match fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(source) => {
                    return Err(Error::Io {
                        context: format!("failed to read {}", path.display()),
                        source,
                    });
                }
            };
            files.push((path.clone(), bytes));
        }
        Ok(Self {
            files,
            armed: true,
            journal: None,
        })
    }

    /// A backup whose original bytes are also saved in the journal directory of `root`, for
    /// [`recover`] to restore after a run that could not restore them itself.
    pub fn journaled(paths: &[PathBuf], root: &Path) -> Result<Self, Error> {
        let mut backup = Self::new(paths)?;
        let dir = journal_dir(root);
        let io_error = |source| Error::Io {
            context: format!("failed to write the backup in {}", dir.display()),
            source,
        };
        if dir.join("journal").exists() {
            return Err(Error::Trim(format!(
                "a backup of an earlier run is still in {}",
                dir.display()
            )));
        }
        fs::create_dir_all(&dir).map_err(io_error)?;
        let mut journal = format!("{HEADER}\npid {}\n", std::process::id());
        for (index, (path, bytes)) in backup.files.iter().enumerate() {
            match bytes {
                Some(bytes) => {
                    write_atomic(&dir.join(format!("{index}.orig")), bytes).map_err(io_error)?;
                    journal.push_str(&format!("file {index} {}\n", path.display()));
                }
                None => journal.push_str(&format!("missing {index} {}\n", path.display())),
            }
        }
        write_atomic(&dir.join("journal"), journal.as_bytes()).map_err(io_error)?;
        backup.journal = Some(dir);
        Ok(backup)
    }

    /// The saved bytes of `path`, `None` when the file did not exist or is not part of the backup.
    pub fn original(&self, path: &Path) -> Option<&[u8]> {
        self.files
            .iter()
            .find(|(known, _)| known == path)
            .and_then(|(_, bytes)| bytes.as_deref())
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(|(path, _)| path.as_path())
    }

    /// Writes every saved file back. Files whose content already matches are left untouched.
    pub fn restore(&self) -> Result<(), Error> {
        let mut first_error = None;
        for (path, bytes) in &self.files {
            if let Err(source) = put_back(path, bytes.as_deref()) {
                first_error.get_or_insert(Error::Io {
                    context: format!("failed to restore {}", path.display()),
                    source,
                });
            }
        }
        if first_error.is_none() {
            self.forget();
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Keeps the current contents instead of restoring on drop.
    pub fn keep(mut self) {
        self.armed = false;
        self.forget();
    }

    fn forget(&self) {
        if let Some(dir) = &self.journal {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl Drop for Backup {
    fn drop(&mut self) {
        if self.armed {
            if let Err(err) = self.restore() {
                eprintln!("error: {err}");
            }
        }
    }
}

/// Writes `bytes` to `path` through a temporary file and a rename, so the file is never half
/// written. The permissions of an existing file are kept.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = path.with_file_name(format!(".{name}.descale-tmp"));
    fs::write(&temporary, bytes)?;
    if let Ok(metadata) = fs::metadata(path) {
        let _ = fs::set_permissions(&temporary, metadata.permissions());
    }
    fs::rename(&temporary, path).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

fn put_back(path: &Path, bytes: Option<&[u8]>) -> io::Result<()> {
    if fs::read(path).ok().as_deref() == bytes {
        return Ok(());
    }
    match bytes {
        Some(bytes) => write_atomic(path, bytes),
        None => fs::remove_file(path).or_else(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(err)
            }
        }),
    }
}

/// The journal directory for the workspace at `root`: inside the git directory, which git
/// ignores and keeps, or inside `target` outside a repository.
pub fn journal_dir(root: &Path) -> PathBuf {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--absolute-git-dir"])
        .output();
    match output {
        Ok(output) if output.status.success() => {
            PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()).join(JOURNAL)
        }
        _ => root.join("target").join(JOURNAL),
    }
}

/// Restores the files of a journal left by a run that was killed, and returns what it did.
/// Refuses while the run that wrote the journal is still alive.
pub fn recover(root: &Path) -> Result<Option<String>, Error> {
    let dir = journal_dir(root);
    let Ok(text) = fs::read_to_string(dir.join("journal")) else {
        return Ok(None);
    };
    let mut lines = text.lines();
    if lines.next() != Some(HEADER) {
        return Err(Error::Trim(format!(
            "unreadable backup in {}, restore the files it holds by hand",
            dir.display()
        )));
    }
    let mut restored = Vec::new();
    let mut entries = Vec::new();
    for line in lines {
        let mut parts = line.splitn(3, ' ');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("pid"), Some(pid), None) => {
                let pid: u32 = pid.parse().unwrap_or(0);
                if pid != 0 && pid != std::process::id() && alive(pid) {
                    return Err(Error::Trim(format!(
                        "another descale trim --fix (process {pid}) is editing this workspace, wait for it to finish"
                    )));
                }
            }
            (Some(kind @ ("file" | "missing")), Some(index), Some(path)) => {
                entries.push((kind == "file", index.to_owned(), PathBuf::from(path)))
            }
            _ => {}
        }
    }
    if let Some((_, _, path)) = entries.iter().find(|(_, _, path)| !path.starts_with(root)) {
        return Err(Error::Trim(format!(
            "the backup in {} names {}, which is outside the workspace, delete the backup directory after checking it",
            dir.display(),
            path.display()
        )));
    }
    for (exists, index, path) in entries {
        let bytes = if exists {
            Some(
                fs::read(dir.join(format!("{index}.orig"))).map_err(|source| Error::Io {
                    context: format!("failed to read the backup of {}", path.display()),
                    source,
                })?,
            )
        } else {
            None
        };
        if fs::read(&path).ok() != bytes {
            put_back(&path, bytes.as_deref()).map_err(|source| Error::Io {
                context: format!("failed to restore {}", path.display()),
                source,
            })?;
            restored.push(path.display().to_string());
        }
    }
    fs::remove_dir_all(&dir).map_err(|source| Error::Io {
        context: format!("failed to remove {}", dir.display()),
        source,
    })?;
    Ok(Some(if restored.is_empty() {
        "Removed the backup of an interrupted descale trim --fix, every file already had its original content".to_owned()
    } else {
        format!(
            "Restored {} from the backup of an interrupted descale trim --fix",
            restored.join(", ")
        )
    }))
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks whether the process exists.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

// shortcut: a journal is always treated as abandoned on this platform, upgrade with
// OpenProcess when Windows users run two `--fix` runs on one workspace at once.
#[cfg(not(unix))]
fn alive(_pid: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::Backup;

    #[test]
    fn restores_bytes_and_removes_created_files_on_drop() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = temp.path().join("Cargo.toml");
        let lock = temp.path().join("Cargo.lock");
        fs::write(&manifest, b"# comment\r\n[package]\n").unwrap();
        {
            let _backup = Backup::new(&[manifest.clone(), lock.clone()]).unwrap();
            fs::write(&manifest, "changed").unwrap();
            fs::write(&lock, "created").unwrap();
        }
        assert_eq!(fs::read(&manifest).unwrap(), b"# comment\r\n[package]\n");
        assert!(!lock.exists());

        let backup = Backup::new(std::slice::from_ref(&manifest)).unwrap();
        fs::write(&manifest, "kept").unwrap();
        backup.keep();
        assert_eq!(fs::read_to_string(&manifest).unwrap(), "kept");
    }

    #[test]
    fn a_journal_never_restores_files_outside_the_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("work");
        fs::create_dir_all(&workspace).unwrap();
        let outside = temp.path().join("outside.toml");
        fs::write(&outside, "original").unwrap();
        let backup = Backup::journaled(std::slice::from_ref(&outside), &workspace).unwrap();
        fs::write(&outside, "edited").unwrap();
        std::mem::forget(backup);
        assert!(super::recover(&workspace).is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "edited");
    }

    #[test]
    fn a_journal_left_by_a_killed_run_is_restored_by_the_next_run() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = temp.path().join("Cargo.toml");
        let lock = temp.path().join("Cargo.lock");
        fs::write(&manifest, "original").unwrap();
        let backup = Backup::journaled(&[manifest.clone(), lock.clone()], temp.path()).unwrap();
        fs::write(&manifest, "edited").unwrap();
        fs::write(&lock, "created").unwrap();
        // A killed process never runs its destructors.
        std::mem::forget(backup);
        let journal = super::journal_dir(temp.path());
        assert!(journal.join("journal").is_file());

        let message = super::recover(temp.path()).unwrap().unwrap();
        assert!(message.starts_with("Restored"), "{message}");
        assert_eq!(fs::read_to_string(&manifest).unwrap(), "original");
        assert!(!lock.exists());
        assert!(!journal.exists());
        assert_eq!(super::recover(temp.path()).unwrap(), None);
    }
}
