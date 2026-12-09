//! Decides whether a cloned build of a package of the worktree keeps meaning what it says in
//! another worktree.
//!
//! Cargo stores most paths of such a build relative to the package, so the destination checks
//! its own files. A few things are stored as absolute paths of the source worktree instead,
//! and the destination would then look at the files of the source, or bake them in.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::normalize;
use crate::layout;

/// Where the source worktree lives, with the directories of its packages.
pub(super) struct SourceTree<'a> {
    /// The root as given and as the file system resolves it.
    pub roots: Vec<PathBuf>,
    /// The build directory as given and as the file system resolves it.
    pub builds: Vec<PathBuf>,
    /// Directories of the packages of the worktree, by package name.
    pub packages: &'a BTreeMap<String, Vec<PathBuf>>,
}

/// What a unit needs from the files of the worktree.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// The build can be reused, `watched` are paths relative to the worktree root that Cargo
    /// checks outside of the directory of the package.
    Portable { watched: Vec<PathBuf> },
    /// The build would look at or bake in the files of the source worktree.
    Pinned(String),
}

impl SourceTree<'_> {
    /// The path relative to the root of the worktree, when it lies inside.
    fn relative(&self, path: &Path) -> Option<PathBuf> {
        self.roots
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())
            .map(Path::to_path_buf)
    }
}

/// Reads the sources of units once, many units of a package share them.
#[derive(Default)]
pub(super) struct Checker {
    manifest_dir: HashMap<PathBuf, bool>,
}

impl Checker {
    /// Looks at what the build of `name` recorded in `paths`, which belong to one unit.
    pub fn check(&mut self, name: &str, paths: &[PathBuf], tree: &SourceTree<'_>) -> Verdict {
        let own: Vec<PathBuf> = tree
            .packages
            .get(name)
            .into_iter()
            .flatten()
            .filter_map(|dir| tree.relative(dir))
            .collect();
        let is_own = |relative: &Path| own.iter().any(|dir| relative.starts_with(dir));

        for file in paths.iter().flat_map(|path| super::dep_info_files(path)) {
            for entry in layout::dep_info_entries(&file) {
                let absolute = if entry.is_absolute() {
                    normalize(&entry)
                } else {
                    normalize(&tree.roots[0].join(&entry))
                };
                if tree.builds.iter().any(|build| absolute.starts_with(build)) {
                    continue;
                }
                let Some(relative) = tree.relative(&absolute) else {
                    continue;
                };
                if !is_own(&relative) {
                    return Verdict::Pinned(format!(
                        "reads {} outside of its own directory, which Cargo looks up in the source worktree",
                        relative.display()
                    ));
                }
                if reached_through_symlink(&absolute, &relative) {
                    return Verdict::Pinned(format!(
                        "includes {} through a symbolic link, which Cargo looks up in the source worktree",
                        relative.display()
                    ));
                }
                if absolute.extension().is_some_and(|ext| ext == "rs")
                    && self.names_manifest_dir(&absolute)
                {
                    return Verdict::Pinned(format!(
                        "embeds the directory of the package through {}, which would be the source worktree's",
                        relative.display()
                    ));
                }
            }
        }

        let mut watched = Vec::new();
        for paths in rerun_paths(paths) {
            for path in paths {
                let path = Path::new(&path);
                if path.is_absolute() {
                    if tree.relative(&normalize(path)).is_some() {
                        return Verdict::Pinned(format!(
                            "has a build script that watches {} by an absolute path",
                            path.display()
                        ));
                    }
                    continue;
                }
                if own.is_empty() {
                    return Verdict::Pinned(
                        "has a build script that watches paths of a package outside of the worktree"
                            .to_owned(),
                    );
                }
                for dir in &own {
                    let relative = normalize(&dir.join(path));
                    if !is_own(&relative) {
                        watched.push(relative);
                    }
                }
            }
        }
        Verdict::Portable { watched }
    }

    /// Whether the source file takes `CARGO_MANIFEST_DIR` or another path of the build at
    /// compile time and keeps it. Only include macros use it for a path that is read right away,
    /// and reading it at run time gives the path of the worktree the program runs in.
    fn names_manifest_dir(&mut self, file: &Path) -> bool {
        *self
            .manifest_dir
            .entry(file.to_path_buf())
            .or_insert_with(|| std::fs::read(file).is_ok_and(|text| keeps_build_path(&text)))
    }
}

/// Whether a component of `absolute` below the root of the worktree is a symbolic link.
/// `relative` is the part of `absolute` below that root.
fn reached_through_symlink(absolute: &Path, relative: &Path) -> bool {
    let mut current = absolute
        .ancestors()
        .nth(relative.components().count())
        .map(Path::to_path_buf)
        .unwrap_or_default();
    relative.components().any(|component| {
        current.push(component);
        std::fs::symlink_metadata(&current).is_ok_and(|meta| meta.file_type().is_symlink())
    })
}

/// Variables of Cargo that hold a path of the worktree the crate is compiled in.
const PATH_VARIABLES: [&[u8]; 3] = [
    b"CARGO_MANIFEST_DIR",
    b"CARGO_MANIFEST_PATH",
    b"CARGO_BIN_EXE_",
];

/// Macros that read a file while compiling, so the path they are given is not kept.
const INCLUDE_MACROS: [&[u8]; 3] = [
    b"include_str!(concat!(env!(\"",
    b"include_bytes!(concat!(env!(\"",
    b"include!(concat!(env!(\"",
];

fn keeps_build_path(text: &[u8]) -> bool {
    PATH_VARIABLES.iter().any(|variable| {
        text.windows(variable.len())
            .enumerate()
            .filter(|(_, window)| window == variable)
            .any(|(at, _)| {
                let before: Vec<u8> = text[..at]
                    .iter()
                    .rev()
                    .filter(|byte| !byte.is_ascii_whitespace())
                    .take(40)
                    .copied()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                before.ends_with(b"env!(\"")
                    && !INCLUDE_MACROS
                        .iter()
                        .any(|macro_call| before.ends_with(macro_call))
            })
    })
}

/// The paths that build script runs of a unit asked Cargo to watch, as recorded by Cargo.
fn rerun_paths(paths: &[PathBuf]) -> Vec<Vec<String>> {
    paths
        .iter()
        .flat_map(|path| [path.join("fingerprint"), path.clone()])
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.filter_map(Result::ok))
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|text| serde_json::from_slice::<Value>(&text).ok())
        .map(|document| {
            document
                .get("local")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|local| local.get("RerunIfChanged")?.get("paths")?.as_array())
                .flatten()
                .filter_map(|path| path.as_str().map(str::to_owned))
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    use super::{Checker, SourceTree, Verdict, keeps_build_path};

    /// A source worktree with the package `pkg` at `crates/pkg`, whose unit directory
    /// `unit` holds a dep-info file listing `sources` and a fingerprint that watches `watched`.
    fn check(sources: &[&str], watched: &[&str]) -> Verdict {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("repo");
        let unit = root.join("target/debug/.fingerprint/pkg-0123456789abcdef");
        fs::create_dir_all(&unit).unwrap();
        fs::create_dir_all(root.join("crates/pkg/src")).unwrap();
        let sources: Vec<String> = sources
            .iter()
            .map(|source| source.replace("{root}", &root.display().to_string()))
            .collect();
        let dep_info = root.join("target/debug/deps/pkg-0123456789abcdef.d");
        fs::create_dir_all(dep_info.parent().unwrap()).unwrap();
        fs::write(&dep_info, format!("pkg.d: {}\n", sources.join(" "))).unwrap();
        let paths: Vec<String> = watched
            .iter()
            .map(|path| {
                format!(
                    "\"{}\"",
                    path.replace("{root}", &root.display().to_string())
                )
            })
            .collect();
        fs::write(
            unit.join("run-build-script-build-script-build.json"),
            format!(
                "{{\"local\":[{{\"RerunIfChanged\":{{\"output\":\"o\",\"paths\":[{}]}}}}]}}",
                paths.join(",")
            ),
        )
        .unwrap();
        let packages = BTreeMap::from([("pkg".to_owned(), vec![root.join("crates/pkg")])]);
        let tree = SourceTree {
            roots: vec![root.clone()],
            builds: vec![root.join("target")],
            packages: &packages,
        };
        Checker::default().check("pkg", &[dep_info, unit], &tree)
    }

    #[test]
    fn sources_of_the_package_and_generated_files_are_portable() {
        let verdict = check(
            &[
                "crates/pkg/src/lib.rs",
                "{root}/target/debug/build/pkg-0123456789abcdef/out/gen.rs",
                "/home/user/.cargo/registry/src/index/dep-1.0.0/src/lib.rs",
                "/elsewhere/shared/lib.rs",
            ],
            &[],
        );
        assert_eq!(
            verdict,
            Verdict::Portable {
                watched: Vec::new()
            }
        );
    }

    // Dep-info files and the paths in them are written the Unix way here.
    #[cfg(unix)]
    #[test]
    fn a_source_outside_of_the_package_is_looked_up_in_the_source_worktree() {
        let verdict = check(&["crates/pkg/src/../../../docs/note.md"], &[]);
        let Verdict::Pinned(reason) = verdict else {
            panic!("{verdict:?}");
        };
        assert!(reason.contains("docs/note.md"), "{reason}");
    }

    #[test]
    fn watched_paths_of_a_build_script_are_collected_relative_to_the_root() {
        let verdict = check(&[], &["build.rs", "../../templates", "data/in.txt"]);
        assert_eq!(
            verdict,
            Verdict::Portable {
                watched: vec![PathBuf::from("templates")]
            }
        );
    }

    // Dep-info files and the paths in them are written the Unix way here.
    #[cfg(unix)]
    #[test]
    fn an_absolute_watched_path_in_the_worktree_is_pinned_and_outside_of_it_is_not() {
        let pinned = check(&[], &["{root}/crates/pkg/data.txt"]);
        assert!(matches!(pinned, Verdict::Pinned(_)), "{pinned:?}");
        let shared = check(&[], &["/usr/share/data.txt"]);
        assert!(matches!(shared, Verdict::Portable { .. }), "{shared:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_source_reached_through_a_symbolic_link_is_pinned() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("shared")).unwrap();
        fs::write(root.join("shared/data.txt"), "x").unwrap();
        fs::create_dir_all(root.join("crates/pkg/src")).unwrap();
        std::os::unix::fs::symlink(
            "../../../shared/data.txt",
            root.join("crates/pkg/src/data.txt"),
        )
        .unwrap();
        let dep_info = root.join("pkg.d");
        fs::write(
            &dep_info,
            "pkg.d: crates/pkg/src/lib.rs crates/pkg/src/data.txt\n",
        )
        .unwrap();
        let packages = BTreeMap::from([("pkg".to_owned(), vec![root.join("crates/pkg")])]);
        let tree = SourceTree {
            roots: vec![root.clone()],
            builds: vec![root.join("target")],
            packages: &packages,
        };

        let verdict = Checker::default().check("pkg", &[dep_info], &tree);

        let Verdict::Pinned(reason) = verdict else {
            panic!("{verdict:?}");
        };
        assert!(reason.contains("symbolic link"), "{reason}");
    }

    #[test]
    fn include_macros_may_use_the_manifest_directory() {
        let included =
            br#"const A: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/data.txt"));"#;
        let wrapped = b"include_bytes!(\n    concat!(\n        env!(\"CARGO_MANIFEST_DIR\"),\n        \"/x\"))";
        assert!(!keeps_build_path(included));
        assert!(!keeps_build_path(wrapped));
    }

    #[test]
    fn other_uses_of_build_paths_are_kept_in_the_binary() {
        assert!(keeps_build_path(
            br#"const ROOT: &str = env!("CARGO_MANIFEST_DIR");"#
        ));
        assert!(keeps_build_path(
            br#"let tool = env!("CARGO_BIN_EXE_mytool");"#
        ));
        assert!(keeps_build_path(
            b"include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/a\")); let p = option_env!(\"CARGO_MANIFEST_DIR\");"
        ));
        assert!(!keeps_build_path(b"fn main() { println!(\"hello\") }"));
        // Read when the program runs, so it names the worktree the program runs in.
        assert!(!keeps_build_path(
            br#"let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();"#
        ));
    }
}
