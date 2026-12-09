//! Allocated disk usage of files and directory trees.

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};

/// A directory entry returned by [`Walker::children`].
#[derive(Debug, Clone)]
pub struct Child {
    pub name: String,
    pub path: PathBuf,
    /// True for real directories only, symlinks are never directories here.
    pub is_dir: bool,
}

/// Measures disk usage and remembers hard linked files so each is counted once.
#[derive(Debug, Default)]
pub struct Walker {
    #[cfg_attr(not(unix), allow(dead_code))]
    linked: HashSet<(u64, u64)>,
    unreadable: u64,
}

impl Walker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of entries that could not be inspected so far. Entries that vanish are not counted.
    pub fn unreadable(&self) -> u64 {
        self.unreadable
    }

    /// Lists the entries of a directory sorted by name, or nothing when it cannot be read.
    pub fn children(&mut self, dir: &Path) -> Vec<Child> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) => {
                self.note(&err);
                return Vec::new();
            }
        };
        let mut children = Vec::new();
        for entry in entries {
            match entry.and_then(|entry| Ok((entry.file_name(), entry.path(), entry.file_type()?))) {
                Ok((name, path, file_type)) => children.push(Child {
                    name: name.to_string_lossy().into_owned(),
                    path,
                    is_dir: file_type.is_dir(),
                }),
                Err(err) => self.note(&err),
            }
        }
        children.sort_by(|a, b| a.name.cmp(&b.name));
        children
    }

    /// Bytes allocated by the entry `path` itself, without anything below it.
    pub fn own(&mut self, path: &Path) -> u64 {
        match fs::symlink_metadata(path) {
            Ok(meta) => self.cost(&meta),
            Err(err) => {
                self.note(&err);
                0
            }
        }
    }

    /// Bytes allocated by `path` and everything below it, without following symlinks.
    pub fn size(&mut self, path: &Path) -> u64 {
        match fs::symlink_metadata(path) {
            Ok(meta) => self.entry(path, &meta),
            Err(err) => {
                self.note(&err);
                0
            }
        }
    }

    fn entry(&mut self, path: &Path, meta: &Metadata) -> u64 {
        let mut total = self.cost(meta);
        if !meta.is_dir() {
            return total;
        }
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(err) => {
                self.note(&err);
                return total;
            }
        };
        for entry in entries {
            match entry.and_then(|entry| Ok((entry.path(), entry.metadata()?))) {
                Ok((child, child_meta)) => total += self.entry(&child, &child_meta),
                Err(err) => self.note(&err),
            }
        }
        total
    }

    /// Counts a failure unless the entry simply no longer exists, which happens while builds run.
    fn note(&mut self, err: &io::Error) {
        if err.kind() != io::ErrorKind::NotFound {
            self.unreadable += 1;
        }
    }

    #[cfg(unix)]
    fn cost(&mut self, meta: &Metadata) -> u64 {
        use std::os::unix::fs::MetadataExt;

        if meta.nlink() > 1 && !meta.is_dir() && !self.linked.insert((meta.dev(), meta.ino())) {
            return 0;
        }
        meta.blocks() * 512
    }

    /// shortcut: reports the logical size and counts every hard link, upgrade when the stable
    /// standard library exposes file identifiers on Windows.
    #[cfg(not(unix))]
    fn cost(&mut self, meta: &Metadata) -> u64 {
        if meta.is_dir() { 0 } else { meta.len() }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::Walker;

    #[test]
    fn sums_nested_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("a")).unwrap();
        fs::write(dir.path().join("a/one"), vec![1u8; 300_000]).unwrap();
        fs::write(dir.path().join("two"), vec![2u8; 300_000]).unwrap();
        let size = Walker::new().size(dir.path());
        assert!(size >= 600_000, "size was {size}");
        assert!(size < 700_000, "size was {size}");
    }

    #[cfg(unix)]
    #[test]
    fn counts_hard_links_once() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        fs::write(&original, vec![7u8; 1_000_000]).unwrap();
        fs::hard_link(&original, dir.path().join("link")).unwrap();
        let size = Walker::new().size(dir.path());
        assert!(size >= 1_000_000, "size was {size}");
        assert!(size < 1_100_000, "size was {size}");
    }

    #[test]
    fn missing_path_measures_zero_without_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let mut walker = Walker::new();
        assert_eq!(walker.size(&dir.path().join("missing")), 0);
        assert!(walker.children(&dir.path().join("missing")).is_empty());
        assert_eq!(walker.unreadable(), 0);
    }
}
