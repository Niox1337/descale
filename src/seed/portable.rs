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
    /// The build checks the files of its own worktree but keeps a path of the source in what
    /// was compiled, so reusing it is the choice of the user.
    Embeds {
        reason: String,
        watched: Vec<PathBuf>,
    },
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
    manifest_dir: HashMap<(PathBuf, bool), bool>,
    /// Builds that keep a path of the source are to be reused.
    pub reuse_embedded_paths: bool,
}

impl Checker {
    pub fn new(reuse_embedded_paths: bool) -> Self {
        Checker {
            reuse_embedded_paths,
            ..Checker::default()
        }
    }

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
        // The directory of a package at the root of the worktree is also where the compiler
        // was started, which debug information names. Only the sources can tell there.
        let root_package = own.iter().any(|dir| dir.as_os_str().is_empty());

        // Why the compiled files keep a path of the source, when they do.
        let mut embeds_through = None;
        // The spellings in which the compiler records the sources of this unit.
        let mut recorded: Vec<Vec<u8>> = Vec::new();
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
                let spellings: Vec<PathBuf> = if entry.is_absolute() {
                    vec![entry.clone()]
                } else {
                    tree.roots.iter().map(|root| root.join(&entry)).collect()
                };
                recorded.extend(
                    spellings
                        .into_iter()
                        .chain([absolute.clone()])
                        .map(|path| path.to_string_lossy().into_owned().into_bytes()),
                );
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
                    && self.names_build_path(&absolute, root_package)
                {
                    let reason = format!(
                        "embeds a path of the source worktree through {}",
                        relative.display()
                    );
                    // Below the root this is the path of an executable, which tests would run.
                    if !root_package {
                        return Verdict::Pinned(reason);
                    }
                    embeds_through.get_or_insert(reason);
                }
            }
        }
        if !root_package {
            let needles: Vec<Vec<u8>> = own
                .iter()
                .flat_map(|dir| tree.roots.iter().map(move |root| root.join(dir)))
                .map(|dir| dir.to_string_lossy().into_owned().into_bytes())
                .collect();
            if let Some(artifact) = embedding_artifact(paths, &needles, &recorded) {
                embeds_through.get_or_insert(format!(
                    "embeds the directory of the package in {}, which would be the source worktree's",
                    artifact.file_name().unwrap_or_default().to_string_lossy()
                ));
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
        match embeds_through {
            Some(reason) => Verdict::Embeds { reason, watched },
            None => Verdict::Portable { watched },
        }
    }

    /// Whether the source file takes a path of the build from Cargo at compile time and keeps
    /// it. Only include macros use it for a path that is read right away, and reading it at
    /// run time gives the path of the worktree the program runs in.
    ///
    /// The directory of the package is judged by what the compiler produced when the package
    /// does not sit at the root of the worktree, so this only looks for it in `root_package`.
    fn names_build_path(&mut self, file: &Path, root_package: bool) -> bool {
        *self
            .manifest_dir
            .entry((file.to_path_buf(), root_package))
            .or_insert_with(|| {
                let variables: &[&[u8]] = if root_package {
                    &MANIFEST_VARIABLES
                } else {
                    &BIN_EXE_VARIABLES
                };
                std::fs::read(file).is_ok_and(|text| keeps_build_path(&text, variables))
            })
    }
}

/// The first file the compiler produced for a unit that contains one of the `needles` other
/// than as the start of one of the `recorded` source paths, which metadata lists.
///
/// A value of `env!("CARGO_MANIFEST_DIR")` that the program keeps ends up in the library, the
/// metadata or the executable, while code that is not compiled into this unit, such as test
/// code in a library, leaves nothing behind.
fn embedding_artifact(
    paths: &[PathBuf],
    needles: &[Vec<u8>],
    recorded: &[Vec<u8>],
) -> Option<PathBuf> {
    let mut files = Vec::new();
    for path in paths {
        collect_files(path, 0, &mut files);
    }
    files
        .into_iter()
        .filter(|file| {
            !file
                .extension()
                .is_some_and(|ext| ext == "d" || ext == "json")
        })
        .find(|file| {
            needles
                .iter()
                .any(|needle| file_embeds(file, needle, recorded))
        })
}

/// How deep below a path of a unit the compiled files sit. Since the layout of Cargo 1.100
/// they are in `out` of a directory per unit.
const ARTIFACT_DEPTH: usize = 3;

fn collect_files(path: &Path, depth: usize, files: &mut Vec<PathBuf>) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_file() {
        files.push(path.to_path_buf());
    } else if meta.is_dir() && depth < ARTIFACT_DEPTH {
        for entry in std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
        {
            collect_files(&entry.path(), depth + 1, files);
        }
    }
}

/// Reads a file in pieces, executables of the worktree can take hundreds of megabytes.
fn file_embeds(file: &Path, needle: &[u8], recorded: &[Vec<u8>]) -> bool {
    use std::io::Read;

    const CHUNK: usize = 8 * 1024 * 1024;
    let overlap = needle.len() + recorded.iter().map(Vec::len).max().unwrap_or(0);
    let Ok(mut input) = std::fs::File::open(file) else {
        return false;
    };
    let mut buffer: Vec<u8> = Vec::with_capacity(CHUNK + overlap);
    loop {
        let kept = buffer.len();
        buffer.resize(kept + CHUNK, 0);
        let mut filled = kept;
        let ended = loop {
            match input.read(&mut buffer[filled..]) {
                Ok(0) => break true,
                Ok(count) => {
                    filled += count;
                    if filled == buffer.len() {
                        break false;
                    }
                }
                Err(_) => return false,
            }
        };
        buffer.truncate(filled);
        // Matches that start in the last `overlap` bytes are looked at again with more context.
        let limit = if ended {
            buffer.len()
        } else {
            buffer.len().saturating_sub(overlap)
        };
        if embeds(&buffer, needle, recorded, limit) {
            return true;
        }
        if ended {
            return false;
        }
        let tail = buffer.len() - overlap.min(buffer.len());
        buffer.drain(..tail);
    }
}

/// Whether `needle` occurs before `limit` somewhere that does not start a recorded path.
fn embeds(haystack: &[u8], needle: &[u8], recorded: &[Vec<u8>], limit: usize) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return false;
    };
    let mut from = 0;
    while from < limit {
        let Some(at) = haystack[from..limit].iter().position(|byte| *byte == first) else {
            return false;
        };
        let start = from + at;
        if haystack[start + 1..].starts_with(rest)
            && !recorded
                .iter()
                .any(|path| haystack[start..].starts_with(path))
        {
            return true;
        }
        from = start + 1;
    }
    false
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
const MANIFEST_VARIABLES: [&[u8]; 2] = [b"CARGO_MANIFEST_DIR", b"CARGO_MANIFEST_PATH"];

/// Integration tests get the path of the executables of the package from this one.
const BIN_EXE_VARIABLES: [&[u8]; 1] = [b"CARGO_BIN_EXE_"];

/// Macros that read a file while compiling, so the path they are given is not kept.
const INCLUDE_MACROS: [&[u8]; 3] = [
    b"include_str!(concat!(env!(\"",
    b"include_bytes!(concat!(env!(\"",
    b"include!(concat!(env!(\"",
];

fn keeps_build_path(text: &[u8], variables: &[&[u8]]) -> bool {
    variables.iter().any(|variable| {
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

    use super::{
        BIN_EXE_VARIABLES, Checker, MANIFEST_VARIABLES, SourceTree, Verdict, keeps_build_path,
    };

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
        assert!(!keeps_build_path(included, &MANIFEST_VARIABLES));
        assert!(!keeps_build_path(wrapped, &MANIFEST_VARIABLES));
    }

    #[test]
    fn finds_a_path_that_straddles_the_pieces_a_large_file_is_read_in() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("big");
        let needle = b"/work/repo/crates/pkg";
        let mut bytes = vec![0u8; 20 * 1024 * 1024];
        let at = 8 * 1024 * 1024 - 5;
        bytes[at..at + needle.len()].copy_from_slice(needle);
        fs::write(&file, &bytes).unwrap();
        assert!(super::file_embeds(&file, needle, &[]));
        // The same bytes followed by what a recorded source path continues with.
        let recorded = vec![b"/work/repo/crates/pkg/src/lib.rs".to_vec()];
        bytes[at + needle.len()..at + recorded[0].len()]
            .copy_from_slice(&recorded[0][needle.len()..]);
        fs::write(&file, &bytes).unwrap();
        assert!(!super::file_embeds(&file, needle, &recorded));
    }

    #[test]
    fn other_uses_of_build_paths_are_kept_in_the_binary() {
        let keeps = |text: &[u8]| keeps_build_path(text, &MANIFEST_VARIABLES);
        assert!(keeps(br#"const ROOT: &str = env!("CARGO_MANIFEST_DIR");"#));
        assert!(keeps(
            b"include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/a\")); let p = option_env!(\"CARGO_MANIFEST_DIR\");"
        ));
        assert!(!keeps(b"fn main() { println!(\"hello\") }"));
        // Read when the program runs, so it names the worktree the program runs in.
        assert!(!keeps(
            br#"let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();"#
        ));
        assert!(keeps_build_path(
            br#"let tool = env!("CARGO_BIN_EXE_mytool");"#,
            &BIN_EXE_VARIABLES
        ));
    }

    // These write the paths of the compiled files the Unix way.
    #[cfg(unix)]
    /// A worktree with the package `pkg` at `dir` (relative to the root), whose unit holds the
    /// library `artifact` and the source `source`.
    fn check_artifact(dir: &str, artifact: &[u8], source: &str) -> Verdict {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("repo");
        let package = root.join(dir);
        fs::create_dir_all(package.join("src")).unwrap();
        fs::write(package.join("src/lib.rs"), source).unwrap();
        let deps = root.join("target/debug/deps");
        fs::create_dir_all(&deps).unwrap();
        let text = String::from_utf8_lossy(artifact).replace("{root}", &root.display().to_string());
        fs::write(
            deps.join("libpkg-0123456789abcdef.rlib"),
            text.replace("{pkg}", &package.display().to_string()),
        )
        .unwrap();
        let dep_info = deps.join("pkg-0123456789abcdef.d");
        let relative = package.join("src/lib.rs");
        let relative = relative.strip_prefix(&root).unwrap();
        fs::write(&dep_info, format!("pkg.d: {}\n", relative.display())).unwrap();
        let packages = BTreeMap::from([("pkg".to_owned(), vec![package.clone()])]);
        let tree = SourceTree {
            roots: vec![root.clone()],
            builds: vec![root.join("target")],
            packages: &packages,
        };
        Checker::default().check(
            "pkg",
            &[dep_info, deps.join("libpkg-0123456789abcdef.rlib")],
            &tree,
        )
    }

    #[cfg(unix)]
    #[test]
    fn the_package_directory_in_the_compiled_unit_decides_for_packages_below_the_root() {
        // Debug information names the root, code that is not compiled leaves nothing behind.
        let test_only =
            "#[cfg(test)]\nmod tests { const ROOT: &str = env!(\"CARGO_MANIFEST_DIR\"); }\n";
        let verdict = check_artifact("crates/pkg", b"debug info {root} end", test_only);
        assert_eq!(
            verdict,
            Verdict::Portable {
                watched: Vec::new()
            }
        );

        // Metadata lists the source files with their absolute paths, a baked path may continue.
        let verdict = check_artifact("crates/pkg", b"meta {pkg}/src/lib.rs end", test_only);
        assert_eq!(
            verdict,
            Verdict::Portable {
                watched: Vec::new()
            }
        );
        let verdict = check_artifact("crates/pkg", b"meta {pkg}/fixtures end", test_only);
        assert!(matches!(verdict, Verdict::Embeds { .. }), "{verdict:?}");

        let kept = "pub const ROOT: &str = env!(\"CARGO_MANIFEST_DIR\");\n";
        let verdict = check_artifact("crates/pkg", b"const {pkg}\0", kept);
        let Verdict::Embeds { reason, .. } = verdict else {
            panic!("{verdict:?}");
        };
        assert!(reason.contains("libpkg-0123456789abcdef.rlib"), "{reason}");
    }

    #[cfg(unix)]
    #[test]
    fn a_package_at_the_root_is_judged_by_its_sources() {
        let test_only =
            "#[cfg(test)]\nmod tests { const ROOT: &str = env!(\"CARGO_MANIFEST_DIR\"); }\n";
        let verdict = check_artifact(".", b"debug info {root} end", test_only);
        assert!(matches!(verdict, Verdict::Embeds { .. }), "{verdict:?}");
        let clean = "pub fn f() {}\n";
        let verdict = check_artifact(".", b"debug info {root} end", clean);
        assert_eq!(
            verdict,
            Verdict::Portable {
                watched: Vec::new()
            }
        );
    }
}
