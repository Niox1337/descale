//! Allocated disk usage of files and directory trees.

use std::collections::HashSet;
use std::fs::{self, Metadata};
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

    /// Number of entries that could not be inspected so far.
    pub fn unreadable(&self) -> u64 {
        self.unreadable
    }

    /// Lists the entries of a directory sorted by name, or nothing when it cannot be read.
    pub fn children(&mut self, dir: &Path) -> Vec<Child> {
        let Ok(entries) = fs::read_dir(dir) else {
            self.unreadable += 1;
            return Vec::new();
        };
        let mut children = Vec::new();
        for entry in entries {
            match entry.and_then(|entry| Ok((entry.file_name(), entry.path(), entry.file_type()?))) {
                Ok((name, path, file_type)) => children.push(Child {
                    name: name.to_string_lossy().into_owned(),
                    path,
                    is_dir: file_type.is_dir(),
                }),
                Err(_) => self.unreadable += 1,
            }
        }
        children.sort_by(|a, b| a.name.cmp(&b.name));
        children
    }

    /// Bytes allocated by `path` and everything below it, without following symlinks.
    pub fn size(&mut self, path: &Path) -> u64 {
        match fs::symlink_metadata(path) {
            Ok(meta) => self.entry(path, &meta),
            Err(_) => {
                self.unreadable += 1;
                0
            }
        }
    }

    fn entry(&mut self, path: &Path, meta: &Metadata) -> u64 {
        let mut total = self.cost(meta);
        if !meta.is_dir() {
            return total;
        }
        let Ok(entries) = fs::read_dir(path) else {
            self.unreadable += 1;
            return total;
        };
        for entry in entries {
            match entry.and_then(|entry| Ok((entry.path(), entry.metadata()?))) {
                Ok((child, child_meta)) => total += self.entry(&child, &child_meta),
                Err(_) => self.unreadable += 1,
            }
        }
        total
    }

    #[cfg(unix)]
    fn cost(&mut self, meta: &Metadata) -> u64 {
        use std::os::unix::fs::MetadataExt;

        if meta.nlink() > 1 && !meta.is_dir() && !self.linked.insert((meta.dev(), meta.ino())) {
            return 0;
        }
        meta.blocks() * 512
    }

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
    fn missing_path_is_reported_as_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let mut walker = Walker::new();
        assert_eq!(walker.size(&dir.path().join("missing")), 0);
        assert_eq!(walker.unreadable(), 1);
    }
}
