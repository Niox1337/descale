//! Removal of directory trees that never leaves the directory it was given.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Whether `path` lies strictly inside `root`, which must be canonical. The parent of `path`
/// is canonicalized but `path` itself is not, so a symlink at `path` is judged by where it
/// is and not by where it points.
pub fn is_inside(path: &Path, root: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let Ok(parent) = parent.canonicalize() else {
        return false;
    };
    let full = parent.join(name);
    full != root && full.starts_with(root)
}

/// Removes `path` and everything below it. Symlinks are removed as links and never followed.
/// A path that is already gone counts as removed. A failure names the entry that could not
/// be removed.
pub fn remove_tree(path: &Path) -> Result<(), (PathBuf, io::Error)> {
    let failed = |err| (path.to_path_buf(), err);
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(failed(err)),
    };
    if meta.is_dir() {
        for entry in fs::read_dir(path).map_err(failed)? {
            remove_tree(&entry.map_err(failed)?.path())?;
        }
        ignore_missing(fs::remove_dir(path)).map_err(failed)
    } else if meta.file_type().is_symlink() {
        ignore_missing(fs::remove_file(path).or_else(|_| fs::remove_dir(path))).map_err(failed)
    } else {
        ignore_missing(remove_file(path, &meta)).map_err(failed)
    }
}

/// Removes a regular file. Windows refuses to delete read-only files, so the attribute is
/// cleared on the file itself and the removal is tried again.
fn remove_file(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err)
            if cfg!(windows)
                && err.kind() == io::ErrorKind::PermissionDenied
                && meta.permissions().readonly() =>
        {
            let mut permissions = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(path, permissions)?;
            fs::remove_file(path)
        }
        result => result,
    }
}

/// Whether anything exists at `path`, without following a symlink.
pub fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::is_inside;

    #[test]
    fn judges_containment_by_the_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("target");
        fs::create_dir_all(root.join("debug/incremental")).unwrap();
        assert!(is_inside(&root.join("debug/incremental"), &root));
        assert!(is_inside(&root.join("debug/missing"), &root));
        assert!(!is_inside(&root, &root));
        assert!(!is_inside(&root.join("debug/../../outside"), &root));
        assert!(!is_inside(&dir.path().join("sibling"), &root));
    }

    #[test]
    fn removes_read_only_files() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir_all(tree.join("out")).unwrap();
        let file = tree.join("out/generated.rs");
        fs::write(&file, "x").unwrap();
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions).unwrap();

        super::remove_tree(&tree).unwrap();

        assert!(!super::exists(&tree));
    }

    #[cfg(unix)]
    #[test]
    fn removes_symlinks_without_touching_their_targets() {
        use super::{exists, remove_tree};

        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "data").unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir_all(tree.join("nested")).unwrap();
        fs::write(tree.join("nested/file"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("nested/link")).unwrap();
        std::os::unix::fs::symlink(outside.join("keep"), tree.join("file-link")).unwrap();

        remove_tree(&tree).unwrap();

        assert!(!exists(&tree));
        assert_eq!(fs::read_to_string(outside.join("keep")).unwrap(), "data");
        remove_tree(&tree).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_parent_does_not_count_as_inside() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("target");
        let outside = base.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(outside.join("data")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        assert!(is_inside(&root.join("escape"), &root));
        assert!(!is_inside(&root.join("escape/data"), &root));
    }
}
