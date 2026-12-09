//! Reading of the fingerprint files Cargo writes for every compiled unit.
//!
//! Each unit has a fingerprint directory, `<profile>/build/<package>/<hash>/fingerprint` in
//! layout v2 and `<profile>/.fingerprint/<package>-<hash>` in the legacy layout. Both layouts
//! write the same files into it:
//!
//! - `<label>.json`, where the label names the kind of unit and its target, for example
//!   `lib-serde`, `bin-app`, `test-lib-app`, `doc-lib-serde`,
//!   `build-script-build-script-build` for compiling a build script and
//!   `run-build-script-build-script-build` for running it.
//! - `<label>`, the current fingerprint of the unit as 16 hexadecimal digits that encode a
//!   little endian `u64`. Other units refer to it by this number.
//!
//! These top-level fields of the JSON document are consulted:
//!
//! - `rustc`: hash of the compiler version.
//! - `features`: the enabled features, written as `["default", "std"]` inside a string.
//! - `declared_features`: the features the manifest declares, in the same notation.
//! - `target`: hash of the target definition, such as its kind, edition and source file.
//! - `profile`: hash of the profile settings, the compile mode and `cargo rustc` arguments.
//! - `path`: hash of the package source location, which differs between versions.
//! - `rustflags`: the extra compiler flags as an array of strings, `RUSTDOCFLAGS` for doc units.
//! - `config`: hash of the linker and allowed unstable features.
//! - `compile_kind`: `0` for the host, otherwise a hash of the `--target` platform.
//! - `deps`: one array per dependency whose first element is a hash of the dependency's package
//!   id, whose second element is the dependency's name and whose last element is its fingerprint
//!   number.
//! - `local`: only its `RerunIfEnvChanged` entries, each with the `var` a build script tracks
//!   and the `val` Cargo saw when the build script last ran. Cargo also lists these variables in
//!   the build script output, `run/stdout` in layout v2 and `build/<package>-<hash>/output` in
//!   the legacy layout, but without the value.
//!
//! Every other top-level field is compared verbatim and reported by its name. A document that is
//! missing or cannot be parsed makes the unit differ in an unknown way. Dep-info files (`*.d`)
//! next to the artifacts are read only to recognize units compiled by clippy, whose dep-info
//! lists the `CLIPPY_ARGS` environment variable. A library unit counts as a proc macro when its only
//! library artifact is a dynamic library named after the unit hash, as Cargo names proc macros.
//! A `cdylib` or `dylib` also produces an `rlib` or a dynamic library without the hash. The
//! modification time of the document tells which of several units was built last.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Map, Value};

/// Largest fingerprint document or dep-info file read.
const FILE_LIMIT: u64 = 1024 * 1024;

/// What a unit compiles or runs, taken from the label of its fingerprint document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// A library, binary or example compiled for normal use.
    Normal,
    Test,
    Bench,
    Doc,
    BuildScript,
    BuildScriptRun,
}

impl Kind {
    pub fn from_label(label: &str) -> Kind {
        if label.starts_with("run-build-script-") {
            Kind::BuildScriptRun
        } else if label.starts_with("build-script-") {
            Kind::BuildScript
        } else if label.starts_with("doc-") {
            Kind::Doc
        } else if label.starts_with("test-") {
            Kind::Test
        } else if label.starts_with("bench-") {
            Kind::Bench
        } else {
            Kind::Normal
        }
    }
}

/// How a unit was produced, recognized from its files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Action {
    /// Code generation, as in `cargo build` and `cargo test`.
    Build,
    /// Metadata only, as in `cargo check`.
    Check,
    /// Compiled by clippy-driver.
    Clippy,
    /// Documented by rustdoc.
    Doc,
    /// A build script run.
    Run,
    Unknown,
}

impl Action {
    pub fn name(self) -> &'static str {
        match self {
            Action::Build => "build",
            Action::Check => "check",
            Action::Clippy => "clippy",
            Action::Doc => "doc",
            Action::Run => "build script run",
            Action::Unknown => "unknown",
        }
    }
}

/// The fingerprint document of one unit.
#[derive(Debug, Clone, PartialEq)]
pub struct Fingerprint {
    /// File name of the document without `.json`.
    pub label: String,
    /// Top-level fields, absent when the document is missing or unreadable.
    pub fields: Option<Map<String, Value>>,
    /// Fingerprint number other units use to refer to this one.
    pub number: Option<u64>,
    /// When the document was last written.
    pub modified: Option<SystemTime>,
}

/// One entry of the `deps` field of a fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Dependency {
    pub name: String,
    /// Fingerprint number of the unit depended on.
    pub number: Option<u64>,
    /// Hash of the package id, which differs between versions and sources of a package.
    pub package: Option<u64>,
}

impl Fingerprint {
    /// Builds a fingerprint from the text of the document and of the number file.
    pub fn from_text(label: &str, json: Option<&str>, number: Option<&str>) -> Fingerprint {
        let fields = json
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .and_then(|value| match value {
                Value::Object(map) => Some(map),
                _ => None,
            });
        Fingerprint {
            label: label.to_owned(),
            fields,
            number: number.and_then(decode_number),
            modified: None,
        }
    }

    pub fn kind(&self) -> Kind {
        Kind::from_label(&self.label)
    }

    pub fn field(&self, name: &str) -> Option<&Value> {
        self.fields.as_ref().and_then(|fields| fields.get(name))
    }

    /// Name and fingerprint number of each dependency, sorted.
    pub fn deps(&self) -> Vec<Dependency> {
        let mut deps: Vec<Dependency> = self
            .field("deps")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(Value::as_array)
                    .filter_map(|entry| {
                        let name = entry.iter().find_map(Value::as_str)?;
                        let number = entry.last().and_then(Value::as_u64);
                        let package = entry.first().and_then(Value::as_u64);
                        Some(Dependency {
                            name: name.to_owned(),
                            number,
                            package,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        deps.sort();
        deps
    }

    /// Environment variables a build script run depends on, with the value Cargo recorded.
    pub fn tracked_env(&self) -> Vec<(String, Option<String>)> {
        let Some(local) = self.field("local").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut vars: Vec<(String, Option<String>)> = local
            .iter()
            .filter_map(|entry| entry.get("RerunIfEnvChanged"))
            .filter_map(|entry| {
                let var = entry.get("var")?.as_str()?;
                let value = entry.get("val").and_then(Value::as_str).map(str::to_owned);
                Some((var.to_owned(), value))
            })
            .collect();
        vars.sort();
        vars.dedup();
        vars
    }
}

/// Decodes the content of a fingerprint number file.
pub fn decode_number(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.len() != 16 || !text.is_ascii() {
        return None;
    }
    let mut bytes = [0u8; 8];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(u64::from_le_bytes(bytes))
}

/// Parses the string notation Cargo uses for feature lists, such as `["default", "std"]`.
pub fn parse_feature_list(text: &str) -> Option<Vec<String>> {
    let inner = text.trim().strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    inner
        .split(',')
        .map(|item| {
            let item = item.trim();
            item.strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .map(str::to_owned)
        })
        .collect()
}

/// The files of one unit that matter for explaining it.
#[derive(Debug)]
pub struct UnitFiles {
    pub fingerprint: Fingerprint,
    pub action: Action,
    /// The unit is a library that the compiler loads as a dynamic library, as proc macros are.
    pub proc_macro: bool,
}

/// Reads the fingerprint and recognizes the action of the unit with hash `hash` from the paths
/// the layout scanner attributed to it. Returns nothing for a unit without a fingerprint
/// directory.
pub fn read_unit(paths: &[PathBuf], hash: &str) -> Option<UnitFiles> {
    let mut fingerprint_dir = None;
    let mut artifacts = Vec::new();
    for path in paths {
        let in_fingerprint_dir = path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == ".fingerprint");
        if in_fingerprint_dir {
            fingerprint_dir = Some(path.clone());
        } else if path.join("fingerprint").is_dir() {
            fingerprint_dir = Some(path.join("fingerprint"));
            artifacts.extend(files_in(&path.join("out")));
        } else if path.is_dir() {
            artifacts.extend(files_in(path));
        } else {
            artifacts.push(path.clone());
        }
    }
    let fingerprint = read_fingerprint(&fingerprint_dir?)?;
    let action = recognize_action(fingerprint.kind(), &artifacts);
    let extension_is = |path: &PathBuf, names: &[&str]| {
        path.extension()
            .is_some_and(|ext| names.iter().any(|name| ext == *name))
    };
    let suffix = format!("-{hash}");
    let proc_macro = fingerprint.kind() == Kind::Normal
        && fingerprint.label.starts_with("lib-")
        && !artifacts
            .iter()
            .any(|path| extension_is(path, &["rlib", "rmeta"]))
        && artifacts.iter().any(|path| {
            extension_is(path, &["dylib", "so", "dll"])
                && path
                    .file_stem()
                    .is_some_and(|stem| stem.to_string_lossy().ends_with(&suffix))
        });
    Some(UnitFiles {
        fingerprint,
        action,
        proc_macro,
    })
}

fn read_fingerprint(dir: &Path) -> Option<Fingerprint> {
    let mut documents: Vec<PathBuf> = files_in(dir)
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    documents.sort();
    let document = documents.into_iter().next()?;
    let label = document.file_stem()?.to_string_lossy().into_owned();
    let json = read_limited(&document);
    let number = read_limited(&dir.join(&label));
    let mut fingerprint = Fingerprint::from_text(&label, json.as_deref(), number.as_deref());
    fingerprint.modified = fs::metadata(&document)
        .and_then(|meta| meta.modified())
        .ok();
    Some(fingerprint)
}

fn recognize_action(kind: Kind, artifacts: &[PathBuf]) -> Action {
    match kind {
        Kind::Doc => return Action::Doc,
        Kind::BuildScriptRun => return Action::Run,
        _ => {}
    }
    let extension = |path: &PathBuf| {
        path.extension()
            .map(|ext| ext.to_string_lossy().into_owned())
    };
    let clippy = artifacts
        .iter()
        .filter(|path| extension(path).as_deref() == Some("d"))
        .any(|path| read_limited(path).is_some_and(|text| text.contains("CLIPPY_ARGS")));
    if clippy {
        return Action::Clippy;
    }
    let mut metadata = false;
    for path in artifacts {
        match extension(path).as_deref() {
            Some("d" | "json" | "timestamp") => {}
            Some("rmeta") => metadata = true,
            _ => return Action::Build,
        }
    }
    if metadata {
        Action::Check
    } else {
        Action::Unknown
    }
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .collect()
}

fn read_limited(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(FILE_LIMIT).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{
        Action, Dependency, Fingerprint, Kind, decode_number, parse_feature_list, read_unit,
    };

    /// A build script run document written by Cargo 1.100.
    const RUN: &str = r#"{"rustc":13383937098559836816,"features":"","declared_features":"","target":0,"profile":0,"path":0,"deps":[[12291222773058448422,"build_script_build",false,6389461414162983365]],"local":[{"RerunIfChanged":{"output":"debug/build/dep/48cea5fa89aa8873/run/stdout","paths":["build.rs"]}},{"RerunIfEnvChanged":{"var":"DEP_MODE","val":"1"}},{"RerunIfEnvChanged":{"var":"CC","val":null}}],"rustflags":[],"config":0,"compile_kind":0}"#;

    #[test]
    fn decodes_little_endian_fingerprint_numbers() {
        assert_eq!(
            decode_number("003f3dbc351db7fb\n"),
            Some(18_137_998_140_886_564_608)
        );
        assert_eq!(
            decode_number("4b62658e8b95c1c7"),
            Some(14_393_950_310_674_817_611)
        );
        assert_eq!(decode_number("4b62658e"), None);
        assert_eq!(decode_number("zz62658e8b95c1c7"), None);
    }

    #[test]
    fn reads_dependencies_and_tracked_environment() {
        let fingerprint =
            Fingerprint::from_text("run-build-script-build-script-build", Some(RUN), None);
        assert_eq!(fingerprint.kind(), Kind::BuildScriptRun);
        assert_eq!(
            fingerprint.deps(),
            [Dependency {
                name: "build_script_build".to_owned(),
                number: Some(6_389_461_414_162_983_365),
                package: Some(12_291_222_773_058_448_422),
            }]
        );
        assert_eq!(
            fingerprint.tracked_env(),
            [
                ("CC".to_owned(), None),
                ("DEP_MODE".to_owned(), Some("1".to_owned()))
            ]
        );
    }

    #[test]
    fn tolerates_unexpected_documents() {
        let broken = Fingerprint::from_text("lib-x", Some("{not json"), Some("short"));
        assert!(broken.fields.is_none() && broken.number.is_none());
        assert!(broken.deps().is_empty() && broken.tracked_env().is_empty());
        let odd = Fingerprint::from_text(
            "lib-x",
            Some(r#"{"deps":[5,[],["only"],[1,2]],"local":{}}"#),
            None,
        );
        let names: Vec<String> = odd.deps().into_iter().map(|dep| dep.name).collect();
        assert_eq!(names, ["only"]);
        assert!(odd.tracked_env().is_empty());
        let array = Fingerprint::from_text("lib-x", Some("[1,2]"), None);
        assert!(array.fields.is_none());
    }

    #[test]
    fn parses_feature_lists() {
        assert_eq!(
            parse_feature_list(r#"["default", "std", "x"]"#),
            Some(vec!["default".to_owned(), "std".to_owned(), "x".to_owned()])
        );
        assert_eq!(parse_feature_list("[]"), Some(Vec::new()));
        assert_eq!(parse_feature_list(""), None);
        assert_eq!(parse_feature_list("[default]"), None);
    }

    #[test]
    fn names_kinds_from_labels() {
        assert_eq!(Kind::from_label("lib-serde"), Kind::Normal);
        assert_eq!(Kind::from_label("bin-app"), Kind::Normal);
        assert_eq!(Kind::from_label("test-lib-app"), Kind::Test);
        assert_eq!(Kind::from_label("doc-lib-app"), Kind::Doc);
        assert_eq!(
            Kind::from_label("build-script-build-script-build"),
            Kind::BuildScript
        );
        assert_eq!(
            Kind::from_label("run-build-script-build-script-build"),
            Kind::BuildScriptRun
        );
    }

    #[test]
    fn recognizes_check_build_and_clippy_units_in_both_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |relative: &str, text: &str| {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let json = r#"{"features":"[]"}"#;
        write("v2/check/fingerprint/lib-a.json", json);
        write("v2/check/fingerprint/lib-a", "003f3dbc351db7fb");
        write("v2/check/out/liba-1.rmeta", "");
        write("v2/check/out/a-1.d", "a: src/lib.rs\n");
        write("v2/clippy/fingerprint/lib-a.json", json);
        write("v2/clippy/out/liba-2.rmeta", "");
        write(
            "v2/clippy/out/a-2.d",
            "a: src/lib.rs\n# env-dep:CLIPPY_ARGS=\n",
        );
        write("legacy/.fingerprint/a-3/lib-a.json", json);
        write("legacy/deps/liba-3.rlib", "");
        write("legacy/deps/a-3.d", "a: src/lib.rs\n");

        let check = read_unit(&[root.join("v2/check")], "1").unwrap();
        assert_eq!(check.action, Action::Check);
        assert_eq!(check.fingerprint.label, "lib-a");
        assert_eq!(check.fingerprint.number, Some(18_137_998_140_886_564_608));
        assert!(check.fingerprint.modified.is_some());
        assert_eq!(
            read_unit(&[root.join("v2/clippy")], "2").unwrap().action,
            Action::Clippy
        );
        let legacy = read_unit(
            &[
                root.join("legacy/.fingerprint/a-3"),
                root.join("legacy/deps/liba-3.rlib"),
                root.join("legacy/deps/a-3.d"),
            ],
            "3",
        )
        .unwrap();
        assert_eq!(legacy.action, Action::Build);
        assert!(!legacy.proc_macro);
        assert!(read_unit(&[root.join("legacy/deps/liba-3.rlib")], "3").is_none());
    }

    #[test]
    fn tells_proc_macros_from_cdylibs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |relative: &str| {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "{}").unwrap();
        };
        let hash = "9cc4abf82aa4e72a";
        write("m/fingerprint/lib-m.json");
        write(&format!("m/out/libm-{hash}.dylib"));
        write(&format!("m/out/m-{hash}.d"));
        write("c/fingerprint/lib-c.json");
        write("c/out/libc.dylib");
        write(&format!("c/out/c-{hash}.d"));
        write("d/fingerprint/lib-d.json");
        write(&format!("d/out/libd-{hash}.dylib"));
        write(&format!("d/out/libd-{hash}.rlib"));
        assert!(read_unit(&[root.join("m")], hash).unwrap().proc_macro);
        assert!(!read_unit(&[root.join("c")], hash).unwrap().proc_macro);
        assert!(!read_unit(&[root.join("d")], hash).unwrap().proc_macro);
    }
}
