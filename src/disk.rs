//! Allocated disk usage of files and directory trees.

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};

/// Files that allocate less than this are not checked for shared data blocks.
#[cfg(unix)]
const SHARED_BLOCKS_MIN_BYTES: u64 = 32 * 1024;

/// A directory entry returned by [`Walker::children`].
#[derive(Debug, Clone)]
pub struct Child {
    pub name: String,
    pub path: PathBuf,
    /// True for real directories only, symlinks are never directories here.
    pub is_dir: bool,
}

/// Measures disk usage. Hard linked files and files that share data blocks through
/// copy-on-write are counted once.
#[derive(Debug, Default)]
pub struct Walker {
    #[cfg_attr(not(unix), allow(dead_code))]
    linked: HashSet<(u64, u64)>,
    #[cfg_attr(not(unix), allow(dead_code))]
    shared: HashSet<(u64, u64)>,
    /// Check every file that allocates a block for shared data, not only large ones.
    #[cfg_attr(not(unix), allow(dead_code))]
    thorough: bool,
    unreadable: u64,
    /// Files left uncounted because their first data block was counted before.
    shared_repeats: u64,
    /// Files counted although the file system marks their first data block as shared with
    /// another file, which may lie outside everything measured.
    counted_shared: u64,
}

impl Walker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of entries that could not be inspected so far. Entries that vanish are not counted.
    pub fn unreadable(&self) -> u64 {
        self.unreadable
    }

    /// Number of files so far that were not counted because they share their first data
    /// block with a file counted before.
    pub fn shared_repeats(&self) -> u64 {
        self.shared_repeats
    }

    /// Number of files so far that were counted although the file system reports their first
    /// data blocks as shared with another file. Only Linux and macOS report this.
    pub fn counted_shared(&self) -> u64 {
        self.counted_shared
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
            match entry.and_then(|entry| Ok((entry.file_name(), entry.path(), entry.file_type()?)))
            {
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
            Ok(meta) => self.cost(path, &meta),
            Err(err) => {
                self.note(&err);
                0
            }
        }
    }

    /// Bytes allocated by the paths of one compiled unit.
    ///
    /// When the largest file of the unit shares its data blocks with a file measured earlier,
    /// the whole unit is a clone and its small files are checked for sharing too.
    pub fn size_unit(&mut self, paths: &[PathBuf]) -> u64 {
        self.thorough = self.largest_file_is_shared(paths);
        let total = paths.iter().map(|path| self.size(path)).sum();
        self.thorough = false;
        total
    }

    #[cfg(unix)]
    fn largest_file_is_shared(&self, paths: &[PathBuf]) -> bool {
        use std::os::unix::fs::MetadataExt;

        fn largest(path: &Path, best: &mut Option<(u64, u64, PathBuf)>) {
            let Ok(meta) = fs::symlink_metadata(path) else {
                return;
            };
            if meta.is_file() {
                let allocated = meta.blocks() * 512;
                if best.as_ref().is_none_or(|(size, _, _)| allocated > *size) {
                    *best = Some((allocated, meta.dev(), path.to_path_buf()));
                }
            } else if meta.is_dir() {
                if let Ok(entries) = fs::read_dir(path) {
                    for entry in entries.filter_map(Result::ok) {
                        largest(&entry.path(), best);
                    }
                }
            }
        }

        let mut best = None;
        for path in paths {
            largest(path, &mut best);
        }
        let Some((allocated, dev, path)) = best else {
            return false;
        };
        allocated >= SHARED_BLOCKS_MIN_BYTES
            && physical::first_shared_block(&path)
                .is_some_and(|block| self.shared.contains(&(dev, block)))
    }

    #[cfg(not(unix))]
    fn largest_file_is_shared(&self, _paths: &[PathBuf]) -> bool {
        false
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
        let mut total = self.cost(path, meta);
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

    /// Allocated bytes of one entry, not counting what an entry seen before already accounts for.
    ///
    /// shortcut: sharing is detected through the first data block of each file only, upgrade
    /// when partially shared files need exact accounting.
    #[cfg(unix)]
    fn cost(&mut self, path: &Path, meta: &Metadata) -> u64 {
        use std::os::unix::fs::MetadataExt;

        let allocated = meta.blocks() * 512;
        if meta.is_dir() {
            return allocated;
        }
        if meta.nlink() > 1 && !self.linked.insert((meta.dev(), meta.ino())) {
            return 0;
        }
        let minimum = if self.thorough {
            1
        } else {
            SHARED_BLOCKS_MIN_BYTES
        };
        if meta.is_file() && allocated >= minimum {
            if let Some(block) = physical::first_shared_block(path) {
                if !self.shared.insert((meta.dev(), block)) {
                    self.shared_repeats += 1;
                    return 0;
                }
                if physical::marked_shared(path) {
                    self.counted_shared += 1;
                }
            }
        }
        allocated
    }

    /// shortcut: reports the logical size and counts every hard link, upgrade when the stable
    /// standard library exposes file identifiers on Windows.
    #[cfg(not(unix))]
    fn cost(&mut self, _path: &Path, meta: &Metadata) -> u64 {
        if meta.is_dir() { 0 } else { meta.len() }
    }
}

/// Identification of data blocks that several files share.
#[cfg(target_os = "macos")]
mod physical {
    use std::ffi::CString;
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// Extended flag of a file that may share blocks with another file.
    const EF_MAY_SHARE_BLOCKS: u64 = 0x1;

    /// Whether the file system marks the file as possibly sharing blocks with another file.
    pub fn marked_shared(path: &Path) -> bool {
        #[repr(C, packed(4))]
        struct Reply {
            length: u32,
            flags: u64,
        }
        let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        let mut request = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: 0,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: libc::ATTR_CMNEXT_EXT_FLAGS,
        };
        let mut reply = Reply {
            length: 0,
            flags: 0,
        };
        // SAFETY: `path` is a valid C string, `request` and `reply` are valid for the whole
        // call and the size passed is the size of `reply`.
        let status = unsafe {
            libc::getattrlist(
                path.as_ptr(),
                (&mut request as *mut libc::attrlist).cast(),
                (&mut reply as *mut Reply).cast(),
                std::mem::size_of::<Reply>(),
                libc::FSOPT_NOFOLLOW | libc::FSOPT_ATTR_CMN_EXTENDED,
            )
        };
        let flags = reply.flags;
        status == 0 && flags & EF_MAY_SHARE_BLOCKS != 0
    }

    /// Device address of the first data block of the file. Clones return the same address.
    /// Files that start with a hole report a negative address and are not identified.
    pub fn first_shared_block(path: &Path) -> Option<u64> {
        let file = File::open(path).ok()?;
        let mut info = libc::log2phys {
            l2p_flags: 0,
            l2p_contigbytes: 0,
            l2p_devoffset: 0,
        };
        // SAFETY: the descriptor is open and `info` is a valid `log2phys` for the whole call.
        let status = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_LOG2PHYS, &mut info) };
        (status != -1 && info.l2p_devoffset >= 0).then_some(info.l2p_devoffset as u64)
    }
}

/// Identification of data blocks that several files share.
#[cfg(target_os = "linux")]
mod physical {
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::path::Path;

    /// [`first_shared_block`] only reports extents flagged as shared, so every file it
    /// reports is marked.
    pub fn marked_shared(_path: &Path) -> bool {
        true
    }

    /// Request number of `FS_IOC_FIEMAP`.
    const FS_IOC_FIEMAP: u32 = 0xC020_660B;
    /// Flag of an extent whose blocks belong to several files.
    const FIEMAP_EXTENT_SHARED: u32 = 0x2000;

    #[repr(C)]
    struct Extent {
        logical: u64,
        physical: u64,
        length: u64,
        reserved64: [u64; 2],
        flags: u32,
        reserved: [u32; 3],
    }

    #[repr(C)]
    struct Request {
        start: u64,
        length: u64,
        flags: u32,
        mapped_extents: u32,
        extent_count: u32,
        reserved: u32,
        extents: [Extent; 1],
    }

    /// Physical address of the first extent of the file when that extent is shared with other files.
    pub fn first_shared_block(path: &Path) -> Option<u64> {
        let file = File::open(path).ok()?;
        let mut request = Request {
            start: 0,
            length: u64::MAX,
            flags: 0,
            mapped_extents: 0,
            extent_count: 1,
            reserved: 0,
            extents: [Extent {
                logical: 0,
                physical: 0,
                length: 0,
                reserved64: [0; 2],
                flags: 0,
                reserved: [0; 3],
            }],
        };
        // SAFETY: the descriptor is open and `request` matches the layout of `struct fiemap`
        // followed by room for the one extent it announces.
        let status = unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                FS_IOC_FIEMAP as libc::Ioctl,
                &mut request as *mut Request,
            )
        };
        let extent = &request.extents[0];
        (status == 0 && request.mapped_extents > 0 && extent.flags & FIEMAP_EXTENT_SHARED != 0)
            .then_some(extent.physical)
    }
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
mod physical {
    use std::path::Path;

    pub fn marked_shared(_path: &Path) -> bool {
        false
    }

    pub fn first_shared_block(_path: &Path) -> Option<u64> {
        None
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
    fn counts_cloned_files_once_and_plain_copies_twice() {
        use crate::clone::{Stats, clone_path};

        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        fs::create_dir(&original).unwrap();
        fs::write(original.join("data"), vec![7u8; 2_000_000]).unwrap();
        let copy = dir.path().join("copy");
        let mut stats = Stats::default();
        clone_path(&original, &copy, &mut stats).unwrap();

        let mut walker = Walker::new();
        let first = walker.size(&original);
        let second = walker.size(&copy);

        assert!(first >= 2_000_000, "first was {first}");
        if stats.cloned_bytes > 0 {
            assert!(second < 1_000_000, "second was {second}");
            assert_eq!(walker.shared_repeats(), 1);
            if cfg!(any(target_os = "macos", target_os = "linux")) {
                assert_eq!(walker.counted_shared(), 1);
            }
        } else {
            assert!(second >= 2_000_000, "second was {second}");
        }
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
