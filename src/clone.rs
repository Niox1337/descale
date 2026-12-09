//! Copy-on-write cloning of files and directory trees.

use std::fs::{self, File};
use std::io;
use std::path::Path;

/// What happened while cloning.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Bytes that share their data blocks with the source.
    pub cloned_bytes: u64,
    /// Bytes that were copied because the file system cannot share blocks.
    pub copied_bytes: u64,
}

impl Stats {
    pub fn total(&self) -> u64 {
        self.cloned_bytes + self.copied_bytes
    }
}

/// Clones the file, directory or symlink `source` to the path `destination`, which must not exist.
/// Symlinks are not supported on Windows.
///
/// Data blocks are shared when the file system supports it (APFS, btrfs, XFS with reflinks),
/// and copied otherwise. Modification times and permissions are preserved.
pub fn clone_path(source: &Path, destination: &Path, stats: &mut Stats) -> io::Result<()> {
    let meta = fs::symlink_metadata(source)?;
    if meta.is_dir() {
        clone_directory(source, destination, &meta, stats)
    } else if meta.file_type().is_symlink() {
        clone_symlink(source, destination)
    } else if meta.is_file() {
        clone_file(source, destination, &meta, stats)
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{} is not a regular file, directory or symlink",
                source.display()
            ),
        ))
    }
}

/// Whether the file system holding `path` can share data blocks between files, judged from the
/// file system type without writing anything. `None` when the type is not known to either group.
pub fn shares_blocks(path: &Path) -> Option<bool> {
    platform::shares_blocks(path)
}

/// Sum of the file lengths below `path`, without following symlinks.
pub fn tree_len(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| tree_len(&entry.path()))
        .sum()
}

fn clone_directory(
    source: &Path,
    destination: &Path,
    meta: &fs::Metadata,
    stats: &mut Stats,
) -> io::Result<()> {
    if platform::clone_whole(source, destination) {
        stats.cloned_bytes += tree_len(destination);
        return Ok(());
    }
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        clone_path(&entry.path(), &destination.join(entry.file_name()), stats)?;
    }
    fs::set_permissions(destination, meta.permissions())
}

fn clone_file(
    source: &Path,
    destination: &Path,
    meta: &fs::Metadata,
    stats: &mut Stats,
) -> io::Result<()> {
    if platform::clone_whole(source, destination) {
        stats.cloned_bytes += meta.len();
        return Ok(());
    }
    let mut input = File::open(source)?;
    let mut output = File::create_new(destination)?;
    if platform::reflink(&input, &output) {
        stats.cloned_bytes += meta.len();
    } else {
        io::copy(&mut input, &mut output)?;
        stats.copied_bytes += meta.len();
    }
    output.set_modified(meta.modified()?)?;
    drop(output);
    fs::set_permissions(destination, meta.permissions())
}

#[cfg(unix)]
fn clone_symlink(source: &Path, destination: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(source)?, destination)
}

#[cfg(not(unix))]
fn clone_symlink(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "symbolic links are not supported on this platform",
    ))
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::CString;
    use std::fs::File;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// Makes `clonefile` copy a symlink itself instead of what it points to.
    const CLONE_NOFOLLOW: u32 = 0x0001;

    /// Clones a whole file or directory tree with one `clonefile` call.
    /// Nothing is created when the call fails.
    pub fn clone_whole(source: &Path, destination: &Path) -> bool {
        let (Ok(source), Ok(destination)) = (
            CString::new(source.as_os_str().as_bytes()),
            CString::new(destination.as_os_str().as_bytes()),
        ) else {
            return false;
        };
        // SAFETY: both pointers refer to NUL terminated strings that outlive the call.
        unsafe { libc::clonefile(source.as_ptr(), destination.as_ptr(), CLONE_NOFOLLOW) == 0 }
    }

    pub fn reflink(_input: &File, _output: &File) -> bool {
        false
    }

    /// APFS clones files, the older HFS+ and the exFAT or FAT volumes do not.
    pub fn shares_blocks(path: &Path) -> Option<bool> {
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `statfs` fills the zeroed struct for a NUL terminated path.
        let name = unsafe {
            let mut stat: libc::statfs = std::mem::zeroed();
            if libc::statfs(path.as_ptr(), &mut stat) != 0 {
                return None;
            }
            std::ffi::CStr::from_ptr(stat.f_fstypename.as_ptr()).to_owned()
        };
        match name.to_str().ok()? {
            "apfs" => Some(true),
            "hfs" | "msdos" | "exfat" | "ntfs" | "smbfs" | "nfs" => Some(false),
            _ => None,
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::path::Path;

    pub fn clone_whole(_source: &Path, _destination: &Path) -> bool {
        false
    }

    /// Shares the data blocks of `input` with the empty file `output`.
    pub fn reflink(input: &File, output: &File) -> bool {
        // SAFETY: both descriptors stay open for the duration of the call.
        unsafe { libc::ioctl(output.as_raw_fd(), libc::FICLONE, input.as_raw_fd()) == 0 }
    }

    /// btrfs, XFS and bcachefs can share blocks (XFS only when made with reflink support, which
    /// is the default today), the common file systems below cannot.
    pub fn shares_blocks(path: &Path) -> Option<bool> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        const BTRFS: i64 = 0x9123_683E;
        const XFS: i64 = 0x5846_5342;
        const BCACHEFS: i64 = 0xCA45_1A4E;
        const EXT: i64 = 0xEF53;
        const TMPFS: i64 = 0x0102_1994;
        const OVERLAYFS: i64 = 0x794C_7630;
        const NFS: i64 = 0x6969;
        const VFAT: i64 = 0x4D44;
        const EXFAT: i64 = 0x2011_BAB0;
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `statfs` fills the zeroed struct for a NUL terminated path.
        let kind = unsafe {
            let mut stat: libc::statfs = std::mem::zeroed();
            if libc::statfs(path.as_ptr(), &mut stat) != 0 {
                return None;
            }
            stat.f_type as i64
        };
        match kind {
            BTRFS | XFS | BCACHEFS => Some(true),
            EXT | TMPFS | OVERLAYFS | NFS | VFAT | EXFAT => Some(false),
            _ => None,
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod platform {
    use std::fs::File;
    use std::path::Path;

    pub fn clone_whole(_source: &Path, _destination: &Path) -> bool {
        false
    }

    pub fn reflink(_input: &File, _output: &File) -> bool {
        false
    }

    pub fn shares_blocks(_path: &Path) -> Option<bool> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::ErrorKind;
    use std::time::{Duration, SystemTime};

    use super::{Stats, clone_path, tree_len};

    fn old_time() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000)
    }

    fn write_with_time(path: &std::path::Path, bytes: usize) {
        fs::write(path, vec![3u8; bytes]).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old_time())
            .unwrap();
    }

    #[test]
    fn clones_a_tree_with_contents_and_modification_times() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        fs::create_dir_all(source.join("nested")).unwrap();
        write_with_time(&source.join("a.rlib"), 200_000);
        write_with_time(&source.join("nested/b.rmeta"), 50_000);

        let destination = dir.path().join("destination");
        let mut stats = Stats::default();
        clone_path(&source, &destination, &mut stats).unwrap();

        assert_eq!(stats.total(), 250_000);
        assert_eq!(tree_len(&destination), 250_000);
        let copied = destination.join("nested/b.rmeta");
        assert_eq!(fs::read(&copied).unwrap(), vec![3u8; 50_000]);
        assert_eq!(
            fs::metadata(&copied).unwrap().modified().unwrap(),
            old_time()
        );
        let top = destination.join("a.rlib");
        assert_eq!(fs::metadata(&top).unwrap().modified().unwrap(), old_time());
    }

    #[cfg(unix)]
    #[test]
    fn keeps_permissions_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        fs::create_dir(&source).unwrap();
        write_with_time(&source.join("tool"), 10);
        fs::set_permissions(source.join("tool"), fs::Permissions::from_mode(0o555)).unwrap();
        std::os::unix::fs::symlink("tool", source.join("link")).unwrap();

        let destination = dir.path().join("destination");
        clone_path(&source, &destination, &mut Stats::default()).unwrap();

        let mode = fs::metadata(destination.join("tool"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o555);
        assert_eq!(
            fs::read_link(destination.join("link")).unwrap(),
            std::path::Path::new("tool")
        );
    }

    #[test]
    fn refuses_to_overwrite_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("file");
        write_with_time(&source, 10);
        let destination = dir.path().join("existing");
        fs::write(&destination, "keep").unwrap();

        let err = clone_path(&source, &destination, &mut Stats::default()).unwrap_err();

        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&destination).unwrap(), "keep");
    }
}
