//! Classification of the contents of a Cargo build directory.
//!
//! Cargo has two on-disk layouts. The legacy layout keeps compiled units in
//! `<profile>/deps`, `<profile>/.fingerprint` and `<profile>/build/<name>-<hash>`.
//! Layout v2 keeps one directory per unit at `<profile>/build/<name>/<hash>`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::disk::Walker;

/// Number of hexadecimal digits in the metadata hash Cargo appends to unit names.
const HASH_LEN: usize = 16;

/// Greatest number of directory levels between the scanned root and a profile directory,
/// as in `<root>/<target-dir>/<triple>/<profile>`.
const MAX_PROFILE_DEPTH: usize = 3;

/// Upper bound on dep-info files parsed while looking for a source directory.
const HINT_FILE_LIMIT: usize = 500;

/// Marker entries that identify a profile directory such as `target/debug`.
const PROFILE_MARKERS: [&str; 5] = [".cargo-lock", ".fingerprint", "build", "deps", "incremental"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layout {
    Legacy,
    V2,
}

/// Identity of a compiled unit. Units of registry crates have the same key in every worktree.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnitKey {
    /// Profile directory relative to the scanned root, for example `debug` or `x86_64-unknown-linux-gnu/release`.
    pub profile: String,
    pub name: String,
    pub hash: String,
}

/// Disk usage of one scanned directory.
#[derive(Debug, Default)]
pub struct DirUsage {
    pub total: u64,
    pub units: BTreeMap<UnitKey, u64>,
    pub incremental: u64,
    pub layouts: BTreeSet<Layout>,
    /// A source file of a crate that is not downloaded from a registry, when one could be found.
    pub source_hint: Option<PathBuf>,
}

impl DirUsage {
    /// Adds the usage of another directory that belongs to the same workspace.
    pub fn merge(&mut self, other: DirUsage) {
        self.total += other.total;
        self.incremental += other.incremental;
        for (key, bytes) in other.units {
            *self.units.entry(key).or_default() += bytes;
        }
        self.layouts.extend(other.layouts);
        if self.source_hint.is_none() {
            self.source_hint = other.source_hint;
        }
    }
}

/// Measures everything below `root` and attributes it to units where possible.
pub fn scan(root: &Path, walker: &mut Walker) -> DirUsage {
    let mut scanner = Scanner {
        walker,
        usage: DirUsage::default(),
        root_dep_info: Vec::new(),
        deps_dep_info: Vec::new(),
        v2_units: Vec::new(),
    };
    scanner.root(root);
    scanner.finish()
}

struct Scanner<'a> {
    walker: &'a mut Walker,
    usage: DirUsage,
    root_dep_info: Vec<PathBuf>,
    deps_dep_info: Vec<PathBuf>,
    v2_units: Vec<PathBuf>,
}

#[derive(Default)]
struct LegacyUnit {
    name: Option<String>,
    named_by_directory: bool,
    bytes: u64,
}

impl Scanner<'_> {
    fn root(&mut self, root: &Path) {
        self.directory(root, "", 0);
    }

    /// Looks for profile directories below `dir`, which sits `depth` levels below the root.
    fn directory(&mut self, dir: &Path, relative: &str, depth: usize) {
        self.structural(dir);
        for child in self.walker.children(dir) {
            let name = if relative.is_empty() {
                child.name.clone()
            } else {
                format!("{relative}/{}", child.name)
            };
            if !child.is_dir {
                self.other(&child.path);
            } else if is_profile_root(&child.path) {
                self.profile(&name, &child.path);
            } else if depth + 1 < MAX_PROFILE_DEPTH {
                self.directory(&child.path, &name, depth + 1);
            } else {
                self.other(&child.path);
            }
        }
    }

    fn profile(&mut self, profile: &str, dir: &Path) {
        self.structural(dir);
        let mut legacy: BTreeMap<String, LegacyUnit> = BTreeMap::new();
        for child in self.walker.children(dir) {
            match (child.name.as_str(), child.is_dir) {
                ("incremental", true) => {
                    let bytes = self.walker.size(&child.path);
                    self.usage.incremental += bytes;
                    self.usage.total += bytes;
                }
                (".fingerprint", true) => {
                    self.structural(&child.path);
                    self.usage.layouts.insert(Layout::Legacy);
                    for entry in self.walker.children(&child.path) {
                        self.legacy_directory(&mut legacy, &entry);
                    }
                }
                ("deps", true) => {
                    self.structural(&child.path);
                    self.usage.layouts.insert(Layout::Legacy);
                    for entry in self.walker.children(&child.path) {
                        let bytes = self.walker.size(&entry.path);
                        match split_hash(&entry.name) {
                            Some(parts) => {
                                let unit = legacy.entry(parts.hash.to_owned()).or_default();
                                unit.bytes += bytes;
                                if !unit.named_by_directory && unit.name.is_none() {
                                    unit.name = Some(parts.name.to_owned());
                                }
                                self.usage.total += bytes;
                            }
                            None => self.usage.total += bytes,
                        }
                        if !entry.is_dir && entry.name.ends_with(".d") {
                            self.deps_dep_info.push(entry.path);
                        }
                    }
                }
                ("build", true) => {
                    self.structural(&child.path);
                    for entry in self.walker.children(&child.path) {
                        self.build_entry(profile, &mut legacy, &entry);
                    }
                }
                _ => {
                    if !child.is_dir && child.name.ends_with(".d") {
                        self.root_dep_info.push(child.path.clone());
                    }
                    self.other(&child.path);
                }
            }
        }
        for (hash, unit) in legacy {
            let key = UnitKey {
                profile: profile.to_owned(),
                name: unit.name.unwrap_or_else(|| "unknown".to_owned()),
                hash,
            };
            *self.usage.units.entry(key).or_default() += unit.bytes;
        }
    }

    /// Handles an entry of `.fingerprint`, named `<name>-<hash>`.
    fn legacy_directory(&mut self, legacy: &mut BTreeMap<String, LegacyUnit>, entry: &crate::disk::Child) {
        let bytes = self.walker.size(&entry.path);
        self.usage.total += bytes;
        match split_hash(&entry.name) {
            Some(parts) if entry.is_dir && parts.rest.is_empty() => {
                let unit = legacy.entry(parts.hash.to_owned()).or_default();
                unit.bytes += bytes;
                unit.name = Some(parts.name.to_owned());
                unit.named_by_directory = true;
            }
            _ => {}
        }
    }

    /// Handles an entry of `build`, either `<name>-<hash>` (legacy) or `<name>/<hash>` (v2).
    fn build_entry(
        &mut self,
        profile: &str,
        legacy: &mut BTreeMap<String, LegacyUnit>,
        entry: &crate::disk::Child,
    ) {
        if !entry.is_dir {
            self.other(&entry.path);
            return;
        }
        if let Some(parts) = split_hash(&entry.name) {
            if parts.rest.is_empty() {
                self.usage.layouts.insert(Layout::Legacy);
                self.legacy_directory(legacy, entry);
                return;
            }
        }
        self.structural(&entry.path);
        for unit_dir in self.walker.children(&entry.path) {
            if unit_dir.is_dir && is_hash(&unit_dir.name) {
                self.usage.layouts.insert(Layout::V2);
                let bytes = self.walker.size(&unit_dir.path);
                self.usage.total += bytes;
                let key = UnitKey {
                    profile: profile.to_owned(),
                    name: entry.name.clone(),
                    hash: unit_dir.name.clone(),
                };
                *self.usage.units.entry(key).or_default() += bytes;
                self.v2_units.push(unit_dir.path);
            } else {
                self.other(&unit_dir.path);
            }
        }
    }

    /// Counts the allocation of a directory entry that is not attributed to any unit.
    fn structural(&mut self, dir: &Path) {
        let bytes = self.walker.own(dir);
        self.usage.total += bytes;
    }

    fn other(&mut self, path: &Path) {
        let bytes = self.walker.size(path);
        self.usage.total += bytes;
    }

    fn finish(mut self) -> DirUsage {
        let from_files = self
            .root_dep_info
            .iter()
            .chain(&self.deps_dep_info)
            .take(HINT_FILE_LIMIT)
            .find_map(|path| dep_info_source(path));
        self.usage.source_hint = from_files.or_else(|| {
            let mut parsed = 0;
            for unit in &self.v2_units {
                let Ok(entries) = fs::read_dir(unit.join("out")) else {
                    continue;
                };
                let mut names: Vec<PathBuf> = entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().is_some_and(|ext| ext == "d"))
                    .collect();
                names.sort();
                for path in names {
                    if parsed >= HINT_FILE_LIMIT {
                        return None;
                    }
                    parsed += 1;
                    if let Some(source) = dep_info_source(&path) {
                        return Some(source);
                    }
                }
            }
            None
        });
        self.usage
    }
}

/// Whether `dir` looks like the root of a Cargo target or build directory.
pub fn looks_like_build_dir(dir: &Path) -> bool {
    if dir.join(".rustc_info.json").is_file() {
        return true;
    }
    if !dir.join("CACHEDIR.TAG").is_file() {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries
        .filter_map(Result::ok)
        .any(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()) && is_profile_root(&entry.path()))
}

fn is_profile_root(dir: &Path) -> bool {
    PROFILE_MARKERS
        .iter()
        .any(|marker| fs::symlink_metadata(dir.join(marker)).is_ok())
}

fn is_hash(text: &str) -> bool {
    text.len() == HASH_LEN && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A file or directory name split around a unit hash.
#[derive(Debug, PartialEq, Eq)]
struct NameParts<'a> {
    name: &'a str,
    hash: &'a str,
    /// Everything after the hash, empty or starting with a dot.
    rest: &'a str,
}

/// Splits names such as `libserde-0123456789abcdef.rlib` into name, hash and extension.
fn split_hash(file_name: &str) -> Option<NameParts<'_>> {
    let bytes = file_name.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'-' {
            continue;
        }
        let hash_end = index + 1 + HASH_LEN;
        let Some(hash) = file_name.get(index + 1..hash_end).filter(|text| is_hash(text)) else {
            continue;
        };
        if hash_end == bytes.len() || bytes[hash_end] == b'.' {
            return Some(NameParts {
                name: &file_name[..index],
                hash,
                rest: &file_name[hash_end..],
            });
        }
    }
    None
}

/// Returns the first source file listed in a dep-info file, unless it belongs to a registry,
/// a git checkout or the Rust toolchain.
fn dep_info_source(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    let line = text.lines().next()?;
    let (_, sources) = line.split_once(": ")?;
    let mut source = String::new();
    let mut chars = sources.trim_start().chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&' ') => {
                source.push(' ');
                chars.next();
            }
            ' ' => break,
            _ => source.push(ch),
        }
    }
    let source = PathBuf::from(source);
    let external = source.components().any(|component| {
        matches!(
            component.as_os_str().to_str(),
            Some("registry" | "checkouts" | "rustlib")
        )
    });
    (source.is_absolute() && !external).then_some(source)
}

/// Distinct (profile, name) pairs of the units in `usage`.
#[cfg(test)]
fn unit_names(usage: &DirUsage) -> Vec<(String, String)> {
    let names: BTreeSet<_> = usage
        .units
        .keys()
        .map(|key| (key.profile.clone(), key.name.clone()))
        .collect();
    names.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{Layout, NameParts, dep_info_source, scan, split_hash, unit_names};
    use crate::disk::Walker;

    const HASH_A: &str = "06a19cdac396b6d9";
    const HASH_B: &str = "827f2bc63d18a115";
    /// Room for the directory blocks that some file systems allocate.
    const SLACK: u64 = 64 * 1024;

    fn write(root: &Path, relative: &str, bytes: usize) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![9u8; bytes]).unwrap();
    }

    #[test]
    fn splits_names_around_the_hash() {
        assert_eq!(
            split_hash("libproc-macro2-06a19cdac396b6d9.rlib"),
            Some(NameParts {
                name: "libproc-macro2",
                hash: HASH_A,
                rest: ".rlib",
            })
        );
        assert_eq!(
            split_hash("itoa-06a19cdac396b6d9.itoa.89660c9935304b11-cgu.0.rcgu.o").map(|p| p.hash),
            Some(HASH_A)
        );
        assert_eq!(split_hash("itoa-06a19cdac396b6d9").map(|p| p.rest), Some(""));
        assert_eq!(split_hash("libitoa.rlib"), None);
        assert_eq!(split_hash("itoa-06a19cdac396b6dX.rlib"), None);
        assert_eq!(split_hash("itoa-06a19cdac396b6d9x"), None);
        assert_eq!(split_hash("a-0123456789abcde\u{e9}x"), None);
    }

    #[test]
    fn scans_layout_v2_units_and_incremental_data() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "debug/.cargo-lock", 0);
        write(root, &format!("debug/build/itoa/{HASH_A}/out/libitoa.rlib"), 40_000);
        write(root, &format!("debug/build/itoa/{HASH_A}/fingerprint/lib-itoa"), 10_000);
        write(root, &format!("debug/build/app/{HASH_B}/out/libapp.rlib"), 20_000);
        write(root, "debug/incremental/app-1abc/query-cache.bin", 100_000);
        write(root, "debug/app", 80_000);
        write(root, "doc/app/index.html", 30_000);

        let usage = scan(root, &mut Walker::new());

        assert_eq!(usage.layouts.iter().copied().collect::<Vec<_>>(), [Layout::V2]);
        assert_eq!(
            unit_names(&usage),
            [
                ("debug".to_owned(), "app".to_owned()),
                ("debug".to_owned(), "itoa".to_owned())
            ]
        );
        let itoa = usage
            .units
            .iter()
            .find(|(key, _)| key.name == "itoa")
            .map(|(_, bytes)| *bytes)
            .unwrap();
        assert!(itoa >= 50_000 && itoa < 50_000 + SLACK, "itoa was {itoa}");
        assert!(usage.incremental >= 100_000 && usage.incremental < 100_000 + SLACK);
        assert!(usage.total >= 280_000, "total was {}", usage.total);
    }

    #[test]
    fn scans_legacy_units_across_deps_fingerprint_and_build() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, &format!("release/.fingerprint/proc-macro2-{HASH_A}/lib-proc_macro2"), 5_000);
        write(root, &format!("release/deps/libproc_macro2-{HASH_A}.rlib"), 60_000);
        write(root, &format!("release/deps/proc_macro2-{HASH_A}.d"), 1_000);
        write(root, &format!("release/build/proc-macro2-{HASH_B}/out/generated.rs"), 7_000);
        write(root, "release/deps/not-a-unit.txt", 3_000);

        let usage = scan(root, &mut Walker::new());

        assert_eq!(usage.layouts.iter().copied().collect::<Vec<_>>(), [Layout::Legacy]);
        assert_eq!(usage.units.len(), 2);
        let compiled = usage
            .units
            .iter()
            .find(|(key, _)| key.hash == HASH_A)
            .map(|(key, bytes)| (key.name.clone(), *bytes))
            .unwrap();
        assert_eq!(compiled.0, "proc-macro2");
        assert!(compiled.1 >= 66_000 && compiled.1 < 66_000 + SLACK, "bytes were {}", compiled.1);
        assert!(usage.total >= 76_000);
    }

    #[test]
    fn finds_profiles_below_a_target_triple_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, &format!("aarch64-apple-darwin/debug/build/itoa/{HASH_A}/out/x"), 4_096);
        let usage = scan(root, &mut Walker::new());
        let key = usage.units.keys().next().unwrap();
        assert_eq!(key.profile, "aarch64-apple-darwin/debug");
    }

    #[test]
    fn finds_profiles_three_levels_below_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, &format!("analyzer/aarch64-apple-darwin/debug/build/itoa/{HASH_A}/out/x"), 4_096);
        write(root, "analyzer/aarch64-apple-darwin/debug/incremental/app-1/data", 20_000);
        write(root, "analyzer/aarch64-apple-darwin/a/b/ignored", 1_000);
        let usage = scan(root, &mut Walker::new());
        let key = usage.units.keys().next().unwrap();
        assert_eq!(key.profile, "analyzer/aarch64-apple-darwin/debug");
        assert!(usage.incremental >= 20_000);
    }

    #[test]
    fn reads_source_from_dep_info_and_skips_registry_crates() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("registry.d");
        fs::write(
            &registry,
            "/t/out.rlib: /home/u/.cargo/registry/src/index/itoa-1.0.0/src/lib.rs\n",
        )
        .unwrap();
        assert_eq!(dep_info_source(&registry), None);

        let local = dir.path().join("local.d");
        fs::write(&local, "/t/out.rlib: /work/my\\ app/src/lib.rs /work/my\\ app/src/a.rs\n").unwrap();
        assert_eq!(
            dep_info_source(&local),
            Some(Path::new("/work/my app/src/lib.rs").to_path_buf())
        );
    }
}
