//! Byte for byte backups of files that a command edits.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::Error;

/// The original bytes of a set of files, written back when the backup is dropped unless
/// [`Backup::keep`] is called first. A missing file is removed again on restore.
#[derive(Debug)]
pub struct Backup {
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
    armed: bool,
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
                    return Err(Error::Io { context: format!("failed to read {}", path.display()), source });
                }
            };
            files.push((path.clone(), bytes));
        }
        Ok(Self { files, armed: true })
    }

    /// The saved bytes of `path`, `None` when the file did not exist or is not part of the backup.
    pub fn original(&self, path: &Path) -> Option<&[u8]> {
        self.files.iter().find(|(known, _)| known == path).and_then(|(_, bytes)| bytes.as_deref())
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(|(path, _)| path.as_path())
    }

    /// Writes every saved file back. Files whose content already matches are left untouched.
    pub fn restore(&self) -> Result<(), Error> {
        let mut first_error = None;
        for (path, bytes) in &self.files {
            let current = fs::read(path).ok();
            if current.as_deref() == bytes.as_deref() {
                continue;
            }
            let result = match bytes {
                Some(bytes) => fs::write(path, bytes),
                None => fs::remove_file(path),
            };
            if let Err(source) = result {
                first_error.get_or_insert(Error::Io { context: format!("failed to restore {}", path.display()), source });
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Keeps the current contents instead of restoring on drop.
    pub fn keep(mut self) {
        self.armed = false;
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

        let backup = Backup::new(&[manifest.clone()]).unwrap();
        fs::write(&manifest, "kept").unwrap();
        backup.keep();
        assert_eq!(fs::read_to_string(&manifest).unwrap(), "kept");
    }
}
