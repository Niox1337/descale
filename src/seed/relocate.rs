//! Rewrites the paths of the source worktree in the text files of a cloned unit.
//!
//! Generated code and recorded build script output can name the worktree they were made in.
//! A later compile reads them, so they have to name the new worktree. Compiled artifacts are
//! left as they are.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;

/// Pairs of a path of the source and the path that replaces it.
pub(super) struct Relocation {
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Relocation {
    pub fn new(pairs: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>) -> Self {
        let mut pairs: Vec<_> = pairs
            .into_iter()
            .filter(|(from, _)| !from.is_empty())
            .collect();
        // A build directory inside the worktree must match before the worktree itself.
        pairs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
        Relocation { pairs }
    }

    /// Rewrites the generated sources, dep-info files and build script output below `path`,
    /// which will be renamed to `name`. Modification times stay as they were.
    pub fn apply(&self, path: &Path, name: &Path) -> io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                let entry = entry?.path();
                self.apply(&entry, &entry)?;
            }
        } else if meta.is_file() && is_text(name) {
            if let Some(rewritten) = self.rewrite(&fs::read(path)?) {
                let modified = meta.modified()?;
                fs::write(path, rewritten)?;
                fs::File::options()
                    .write(true)
                    .open(path)?
                    .set_modified(modified)?;
            }
        }
        Ok(())
    }

    /// The content with every path replaced, or nothing when it names none.
    fn rewrite(&self, content: &[u8]) -> Option<Vec<u8>> {
        let mut result = Vec::with_capacity(content.len());
        let mut changed = false;
        let mut at = 0;
        while at < content.len() {
            let rest = &content[at..];
            let found = self.pairs.iter().find(|(from, _)| {
                rest.starts_with(from) && rest.get(from.len()).is_none_or(|next| ends_path(*next))
            });
            match found {
                Some((from, to)) => {
                    result.extend_from_slice(to);
                    at += from.len();
                    changed = true;
                }
                None => {
                    result.push(content[at]);
                    at += 1;
                }
            }
        }
        changed.then_some(result)
    }
}

/// Whether a byte after a path shows that the last name is complete, so that `/work/repo` is
/// not found in `/work/repo-feature`.
fn ends_path(next: u8) -> bool {
    !(next.is_ascii_alphanumeric() || matches!(next, b'-' | b'_' | b'.'))
}

/// Generated Rust sources, dep-info files and the output of build scripts in both layouts.
fn is_text(name: &Path) -> bool {
    name.extension()
        .is_some_and(|ext| ext == "rs" || ext == "d")
        || matches!(
            name.file_name().and_then(OsStr::to_str),
            Some("stdout" | "output")
        )
}

#[cfg(test)]
mod tests {
    use super::Relocation;

    fn relocation() -> Relocation {
        Relocation::new([
            (b"/work/repo".to_vec(), b"/work/new".to_vec()),
            (b"/work/repo/target".to_vec(), b"/cache/new".to_vec()),
        ])
    }

    #[test]
    fn replaces_whole_paths_and_prefers_the_longer_one() {
        let rewritten = relocation().rewrite(
            b"include_str!(\"/work/repo/docs/a\") /work/repo/target/out \"/work/repo\"\n/work/repo",
        );
        assert_eq!(
            rewritten.as_deref(),
            Some(
                &b"include_str!(\"/work/new/docs/a\") /cache/new/out \"/work/new\"\n/work/new"[..]
            )
        );
    }

    #[test]
    fn leaves_directories_that_only_start_alike() {
        assert_eq!(
            relocation().rewrite(b"/work/repo-feature/a /work/repository /work/repo.old"),
            None
        );
    }
}
