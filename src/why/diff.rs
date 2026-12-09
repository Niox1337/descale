//! Grouping of the units of one build directory and explanation of the differences between
//! units that build the same thing.
//!
//! Units are grouped by profile name, package, fingerprint label, action and source location.
//! A group with more than one unit means that Cargo compiled the same target of the same
//! package several times. The largest unit of a group is the reference and every other unit
//! is compared with it field by field. When only the dependencies differ, the comparison
//! continues with the differing dependency units so that the root cause is named.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::Value;

use super::fingerprint::{Action, Fingerprint, Kind};

/// Name Cargo gives the dependency on a build script in fingerprints.
pub const BUILD_SCRIPT: &str = "build_script_build";

/// Greatest number of dependency levels followed while looking for a root cause.
const MAX_DEPTH: usize = 16;

/// One compiled unit of a build directory.
#[derive(Debug, Clone)]
pub struct Unit {
    pub package: String,
    pub hash: String,
    /// Profile directory relative to the build directory, such as `debug` or `rust-analyzer/debug`.
    pub location: String,
    pub bytes: u64,
    pub action: Action,
    pub fingerprint: Fingerprint,
    pub proc_macro: bool,
}

impl Unit {
    pub fn kind(&self) -> Kind {
        self.fingerprint.kind()
    }

    /// Short description of what produced the unit, such as `check` or `test build`.
    pub fn mode(&self) -> String {
        let clippy = self.action == Action::Clippy;
        match self.kind() {
            Kind::BuildScriptRun if clippy => "build script run for clippy".to_owned(),
            Kind::BuildScriptRun => "build script run".to_owned(),
            Kind::BuildScript if clippy => "build script for clippy".to_owned(),
            Kind::BuildScript => "build script".to_owned(),
            Kind::Doc => "doc".to_owned(),
            Kind::Test => format!("test {}", self.action.name()),
            Kind::Bench => format!("bench {}", self.action.name()),
            Kind::Normal => self.action.name().to_owned(),
        }
    }

    /// Last component of the location, the name of the profile directory.
    fn profile_name(&self) -> &str {
        self.location.rsplit('/').next().unwrap_or(&self.location)
    }
}

/// A fingerprint field, or another property, in which two units differ.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    Features,
    Rustflags,
    Rustc,
    CompileKind,
    Profile,
    /// Profile settings differ because one unit is compiled for build scripts or proc macros.
    BuildOverride,
    /// An environment variable a build script tracks.
    Env(String),
    Config,
    Target,
    Path,
    DeclaredFeatures,
    /// Same unit hash in two profile directories.
    Location,
    /// The named dependency was rebuilt in place after one of the units was compiled.
    RebuiltDependency(String),
    /// The named dependency appears a different number of times.
    Dependencies(String),
    /// A field this version does not know.
    Other(String),
    /// Nothing recorded explains the different hash.
    Unknown,
}

/// The causes that share one suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Cause {
    Features,
    Rustflags,
    Toolchain,
    Platform,
    Profile,
    BuildOverride,
    Environment,
    Config,
    Source,
    SeparateDirectory,
    RebuiltInPlace,
    Unknown,
}

impl Cause {
    pub fn key(self) -> &'static str {
        match self {
            Cause::Features => "features",
            Cause::Rustflags => "rustflags",
            Cause::Toolchain => "toolchain",
            Cause::Platform => "target_platform",
            Cause::Profile => "profile",
            Cause::BuildOverride => "build_override",
            Cause::Environment => "environment",
            Cause::Config => "config",
            Cause::Source => "source",
            Cause::SeparateDirectory => "separate_directory",
            Cause::RebuiltInPlace => "rebuilt_in_place",
            Cause::Unknown => "unknown",
        }
    }
}

impl Field {
    fn from_key(key: &str) -> Field {
        match key {
            "features" => Field::Features,
            "rustflags" => Field::Rustflags,
            "rustc" => Field::Rustc,
            "compile_kind" => Field::CompileKind,
            "profile" => Field::Profile,
            "config" => Field::Config,
            "target" => Field::Target,
            "path" => Field::Path,
            "declared_features" => Field::DeclaredFeatures,
            other => Field::Other(other.to_owned()),
        }
    }

    /// Identifier used in JSON output.
    pub fn key(&self) -> String {
        match self {
            Field::Features => "features".to_owned(),
            Field::Rustflags => "rustflags".to_owned(),
            Field::Rustc => "rustc".to_owned(),
            Field::CompileKind => "compile_kind".to_owned(),
            Field::Profile => "profile".to_owned(),
            Field::BuildOverride => "build_override".to_owned(),
            Field::Env(_) => "env".to_owned(),
            Field::Config => "config".to_owned(),
            Field::Target => "target".to_owned(),
            Field::Path => "path".to_owned(),
            Field::DeclaredFeatures => "declared_features".to_owned(),
            Field::Location => "location".to_owned(),
            Field::RebuiltDependency(_) => "rebuilt_dependency".to_owned(),
            Field::Dependencies(_) => "dependencies".to_owned(),
            Field::Other(name) => name.clone(),
            Field::Unknown => "unknown".to_owned(),
        }
    }

    pub fn cause(&self) -> Cause {
        match self {
            Field::Features => Cause::Features,
            Field::Rustflags => Cause::Rustflags,
            Field::Rustc => Cause::Toolchain,
            Field::CompileKind => Cause::Platform,
            Field::Profile => Cause::Profile,
            Field::BuildOverride => Cause::BuildOverride,
            Field::Env(_) => Cause::Environment,
            Field::Config => Cause::Config,
            Field::Target | Field::Path | Field::DeclaredFeatures | Field::Dependencies(_) => Cause::Source,
            Field::Location => Cause::SeparateDirectory,
            Field::RebuiltDependency(_) => Cause::RebuiltInPlace,
            Field::Other(_) | Field::Unknown => Cause::Unknown,
        }
    }
}

/// One difference between a reference unit and another unit.
#[derive(Debug, Clone, PartialEq)]
pub struct Difference {
    pub field: Field,
    /// Value in the reference unit.
    pub old: Value,
    /// Value in the other unit.
    pub new: Value,
    /// Packages followed from the compared units to the units that differ, outermost first.
    /// A step into a build script is named [`BUILD_SCRIPT`].
    pub via: Vec<String>,
    /// Kind of the units that differ, which decides between RUSTFLAGS and RUSTDOCFLAGS.
    pub kind: Kind,
}

impl Difference {
    fn new(field: Field, old: Value, new: Value, kind: Kind) -> Difference {
        Difference {
            field,
            old,
            new,
            via: Vec::new(),
            kind,
        }
    }
}

/// A package compiled more than once in one build directory.
#[derive(Debug, Clone)]
pub struct PackageFinding {
    pub name: String,
    /// Bytes of every unit except the largest of each group.
    pub wasted: u64,
    /// Indices of the units of every group with more than one unit, libraries and binaries
    /// first, then larger units first.
    pub variants: Vec<usize>,
    /// Number of units in the largest group.
    pub most: usize,
    pub differences: Vec<Difference>,
    /// Environment variables tracked by a build script of the package that runs more than once.
    pub tracked_env: Vec<String>,
}

impl PackageFinding {
    pub fn causes(&self) -> BTreeSet<Cause> {
        self.differences.iter().map(|difference| difference.field.cause()).collect()
    }
}

/// Result of analyzing one build directory.
#[derive(Debug, Default)]
pub struct Findings {
    /// Sorted by wasted bytes, largest first.
    pub packages: Vec<PackageFinding>,
    pub wasted: u64,
    /// Bytes per action, such as `build` or `check`, over all units.
    pub modes: BTreeMap<&'static str, u64>,
}

/// Marks build script runs whose build script was compiled by clippy as clippy units, so that
/// they are not compared with the runs of `cargo check` and `cargo build`.
pub fn settle_actions(units: &mut [Unit]) {
    let index = number_index(units);
    let clippy: Vec<bool> = units
        .iter()
        .map(|unit| {
            unit.kind() == Kind::BuildScriptRun
                && unit
                    .fingerprint
                    .deps()
                    .iter()
                    .filter_map(|(_, number)| number.and_then(|number| index.get(&number)))
                    .any(|&dependency| units[dependency].action == Action::Clippy)
        })
        .collect();
    for (unit, clippy) in units.iter_mut().zip(clippy) {
        if clippy {
            unit.action = Action::Clippy;
        }
    }
}

/// Finds the packages that are compiled more than once and explains each difference.
/// With `package`, only that package is reported, matching `-` and `_` alike.
pub fn analyze(units: &[Unit], package: Option<&str>) -> Findings {
    let mut findings = Findings::default();
    for unit in units {
        let mode = match unit.action {
            Action::Run => Action::Build.name(),
            Action::Unknown => continue,
            action => action.name(),
        };
        *findings.modes.entry(mode).or_default() += unit.bytes;
    }

    let wanted = package.map(normalize);
    let mut groups: BTreeMap<(String, String, String, Action, String), Vec<usize>> = BTreeMap::new();
    for (index, unit) in units.iter().enumerate() {
        let name = normalize(&unit.package);
        if wanted.as_ref().is_some_and(|wanted| *wanted != name) {
            continue;
        }
        let source = unit.fingerprint.field("path").map(Value::to_string).unwrap_or_default();
        let key = (
            name,
            unit.profile_name().to_owned(),
            unit.fingerprint.label.clone(),
            unit.action,
            source,
        );
        groups.entry(key).or_default().push(index);
    }

    let mut differ = Differ::new(units);
    let mut packages: BTreeMap<String, PackageFinding> = BTreeMap::new();
    for ((name, ..), mut members) in groups {
        if members.len() < 2 {
            continue;
        }
        members.sort_by(|&a, &b| {
            units[b]
                .bytes
                .cmp(&units[a].bytes)
                .then_with(|| units[a].location.cmp(&units[b].location))
                .then_with(|| units[a].hash.cmp(&units[b].hash))
        });
        let reference = members[0];
        let entry = packages.entry(name).or_insert_with(|| PackageFinding {
            name: units[reference].package.clone(),
            wasted: 0,
            variants: Vec::new(),
            most: 0,
            differences: Vec::new(),
            tracked_env: Vec::new(),
        });
        entry.most = entry.most.max(members.len());
        for &other in &members[1..] {
            entry.wasted += units[other].bytes;
            entry.differences.extend(differ.diff(reference, other, 0));
        }
        if units[reference].kind() == Kind::BuildScriptRun {
            for &member in &members {
                for (var, _) in units[member].fingerprint.tracked_env() {
                    entry.tracked_env.push(var);
                }
            }
        }
        entry.variants.extend(members);
    }

    for finding in packages.values_mut() {
        finding.differences = deduplicate(std::mem::take(&mut finding.differences));
        finding.tracked_env.sort();
        finding.tracked_env.dedup();
        finding.variants.sort_by(|&a, &b| {
            units[a]
                .kind()
                .cmp(&units[b].kind())
                .then(units[b].bytes.cmp(&units[a].bytes))
                .then(a.cmp(&b))
        });
    }
    findings.packages = packages.into_values().collect();
    findings
        .packages
        .sort_by(|a, b| b.wasted.cmp(&a.wasted).then_with(|| a.name.cmp(&b.name)));
    findings.wasted = findings.packages.iter().map(|finding| finding.wasted).sum();
    findings
}

/// Keeps one difference per field and pair of values in either order, the one reached through
/// the fewest dependencies.
fn deduplicate(mut differences: Vec<Difference>) -> Vec<Difference> {
    differences.sort_by(|a, b| a.field.cmp(&b.field).then(a.via.len().cmp(&b.via.len())));
    let mut kept: Vec<Difference> = Vec::new();
    for difference in differences {
        let seen = kept.iter().any(|existing| {
            existing.field == difference.field
                && ((existing.old == difference.old && existing.new == difference.new)
                    || (existing.old == difference.new && existing.new == difference.old))
        });
        if !seen {
            kept.push(difference);
        }
    }
    kept
}

pub fn normalize(name: &str) -> String {
    name.replace('-', "_")
}

fn number_index(units: &[Unit]) -> HashMap<u64, usize> {
    units
        .iter()
        .enumerate()
        .filter_map(|(index, unit)| unit.fingerprint.number.map(|number| (number, index)))
        .collect()
}

/// Compares units and remembers the result for every pair.
struct Differ<'a> {
    units: &'a [Unit],
    index: HashMap<u64, usize>,
    /// Units that only build scripts and proc macros depend on, directly or not.
    for_tools: Vec<bool>,
    memo: HashMap<(usize, usize), Vec<Difference>>,
}

impl<'a> Differ<'a> {
    fn new(units: &'a [Unit]) -> Self {
        let index = number_index(units);
        let is_tool = |unit: usize| units[unit].proc_macro || units[unit].kind() == Kind::BuildScript;
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); units.len()];
        for (unit, entry) in units.iter().enumerate() {
            for (_, number) in entry.fingerprint.deps() {
                if let Some(&dependency) = number.and_then(|number| index.get(&number)) {
                    dependents[dependency].push(unit);
                }
            }
        }
        let mut for_tools = vec![false; units.len()];
        for _ in 0..=MAX_DEPTH {
            let mut changed = false;
            for unit in 0..units.len() {
                let only_tools = !dependents[unit].is_empty()
                    && dependents[unit]
                        .iter()
                        .all(|&dependent| is_tool(dependent) || for_tools[dependent]);
                if only_tools && !for_tools[unit] {
                    for_tools[unit] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        Differ {
            units,
            index,
            for_tools,
            memo: HashMap::new(),
        }
    }

    /// Compares unit `a` with unit `b`. Another compiler usually comes with another Cargo,
    /// which may hash profiles and configuration differently, so those hashes are left out
    /// when the compiler differs.
    fn diff(&mut self, a: usize, b: usize, depth: usize) -> Vec<Difference> {
        if let Some(known) = self.memo.get(&(a, b)) {
            return known.clone();
        }
        let (first, second) = (&self.units[a], &self.units[b]);
        let kind = first.kind();
        let mut found = Vec::new();
        match (&first.fingerprint.fields, &second.fingerprint.fields) {
            (Some(old), Some(new)) => {
                let keys: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
                for key in keys {
                    if key == "deps" || key == "local" {
                        continue;
                    }
                    let (before, after) = (old.get(key.as_str()), new.get(key.as_str()));
                    if before != after {
                        found.push(Difference::new(
                            Field::from_key(key),
                            before.cloned().unwrap_or(Value::Null),
                            after.cloned().unwrap_or(Value::Null),
                            kind,
                        ));
                    }
                }
                if found.iter().any(|difference| difference.field == Field::Rustc) {
                    found.retain(|difference| {
                        !matches!(difference.field, Field::Profile | Field::Config | Field::Target | Field::Other(_))
                    });
                }
                found.extend(env_differences(&first.fingerprint, &second.fingerprint, kind));
                if depth < MAX_DEPTH {
                    let followed = self.dependency_differences(a, b, depth);
                    found.extend(followed);
                }
            }
            _ => found.push(Difference::new(Field::Unknown, Value::Null, Value::Null, kind)),
        }
        if self.for_tools[a] != self.for_tools[b] {
            for difference in &mut found {
                if difference.field == Field::Profile && difference.via.is_empty() {
                    difference.field = Field::BuildOverride;
                }
            }
        }
        let (first, second) = (&self.units[a], &self.units[b]);
        if found.is_empty() {
            if first.hash == second.hash && first.location != second.location {
                found.push(Difference::new(
                    Field::Location,
                    Value::from(first.location.clone()),
                    Value::from(second.location.clone()),
                    kind,
                ));
            } else {
                found.push(Difference::new(Field::Unknown, Value::Null, Value::Null, kind));
            }
        }
        let found = deduplicate(found);
        self.memo.insert((a, b), found.clone());
        found
    }

    fn dependency_differences(&mut self, a: usize, b: usize, depth: usize) -> Vec<Difference> {
        let kind = self.units[a].kind();
        let mut old: BTreeMap<String, Vec<Option<u64>>> = BTreeMap::new();
        for (name, number) in self.units[a].fingerprint.deps() {
            old.entry(name).or_default().push(number);
        }
        let mut new: BTreeMap<String, Vec<Option<u64>>> = BTreeMap::new();
        for (name, number) in self.units[b].fingerprint.deps() {
            new.entry(name).or_default().push(number);
        }
        let names: BTreeSet<String> = old.keys().chain(new.keys()).cloned().collect();
        let mut found = Vec::new();
        for name in names {
            let mut before = old.get(&name).cloned().unwrap_or_default();
            let mut after = new.get(&name).cloned().unwrap_or_default();
            remove_common(&mut before, &mut after);
            if before.is_empty() && after.is_empty() {
                continue;
            }
            let units = self.units;
            let index = &self.index;
            let resolve = |list: Vec<Option<u64>>| -> Vec<(Option<u64>, Option<usize>)> {
                list.into_iter()
                    .map(|number| (number, number.and_then(|number| index.get(&number).copied())))
                    .collect()
            };
            let before = resolve(before);
            let mut after = resolve(after);
            let mut left_over: Vec<Option<u64>> = Vec::new();
            for (x, left) in before {
                let partner = left.and_then(|left| {
                    let label = &units[left].fingerprint.label;
                    after
                        .iter()
                        .position(|(_, right)| right.is_some_and(|right| units[right].fingerprint.label == *label))
                        .map(|position| (left, position))
                });
                match partner {
                    Some((left, position)) => {
                        let right = after.remove(position).1.unwrap_or(left);
                        let step = if name == BUILD_SCRIPT { name.clone() } else { units[left].package.clone() };
                        for mut difference in self.diff(left, right, depth + 1) {
                            difference.via.insert(0, step.clone());
                            found.push(difference);
                        }
                    }
                    None => left_over.push(x),
                }
            }
            let after: Vec<Option<u64>> = after.into_iter().map(|(number, _)| number).collect();
            match (left_over.first(), after.first()) {
                (None, None) => {}
                (Some(x), Some(y)) => found.push(Difference::new(
                    Field::RebuiltDependency(name.clone()),
                    x.map_or(Value::Null, Value::from),
                    y.map_or(Value::Null, Value::from),
                    kind,
                )),
                _ => found.push(Difference::new(
                    Field::Dependencies(name.clone()),
                    Value::from(left_over.len()),
                    Value::from(after.len()),
                    kind,
                )),
            }
        }
        found
    }
}

/// Removes the entries both lists contain, counting duplicates.
fn remove_common(before: &mut Vec<Option<u64>>, after: &mut Vec<Option<u64>>) {
    before.retain(|entry| match after.iter().position(|other| other == entry) {
        Some(position) => {
            after.remove(position);
            false
        }
        None => true,
    });
}

fn env_differences(old: &Fingerprint, new: &Fingerprint, kind: Kind) -> Vec<Difference> {
    let before: BTreeMap<String, Option<String>> = old.tracked_env().into_iter().collect();
    let after: BTreeMap<String, Option<String>> = new.tracked_env().into_iter().collect();
    let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    names
        .into_iter()
        .filter_map(|name| {
            let (x, y) = (before.get(name), after.get(name));
            if x == y {
                return None;
            }
            let value = |entry: Option<&Option<String>>| entry.cloned().flatten().map_or(Value::Null, Value::from);
            Some(Difference::new(Field::Env(name.clone()), value(x), value(y), kind))
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::Value;

    use super::{Cause, Field, Unit, analyze, settle_actions};
    use crate::why::fingerprint::{Action, Fingerprint};

    /// Documents written by Cargo 1.100 for one workspace built with `-p a`, with `--workspace`
    /// and with `RUSTFLAGS="--cfg foo"`. Package `dep` gains feature `y` from package `b`.
    const DEP_X: &str = r#"{"rustc":13383937098559836816,"features":"[\"default\", \"std\", \"x\"]","declared_features":"[\"default\", \"std\", \"x\", \"y\", \"z\"]","target":11141987858860736541,"profile":5964164100107276443,"path":1700584703366870859,"deps":[[12291222773058448422,"build_script_build",false,2011067934387910055]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/dep/615fedeec1e9b43b/fingerprint/dep-lib-dep","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    const DEP_XY: &str = r#"{"rustc":13383937098559836816,"features":"[\"default\", \"std\", \"x\", \"y\"]","declared_features":"[\"default\", \"std\", \"x\", \"y\", \"z\"]","target":11141987858860736541,"profile":5964164100107276443,"path":1700584703366870859,"deps":[[12291222773058448422,"build_script_build",false,7467314772293351708]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/dep/48b6a0766b8afa1c/fingerprint/dep-lib-dep","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    const DEP_CFG: &str = r#"{"rustc":13383937098559836816,"features":"[\"default\", \"std\", \"x\"]","declared_features":"[\"default\", \"std\", \"x\", \"y\", \"z\"]","target":11141987858860736541,"profile":5964164100107276443,"path":1700584703366870859,"deps":[[12291222773058448422,"build_script_build",false,18018893044663986468]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/dep/b1c563044e0c7f76/fingerprint/dep-lib-dep","fingerprint":"mtime"}}],"rustflags":["--cfg","foo"],"config":9396254390672932401,"compile_kind":0}"#;
    const A_ON_X: &str = r#"{"rustc":13383937098559836816,"features":"[]","declared_features":"[]","target":15100396316069741194,"profile":5964164100107276443,"path":13529640068383431735,"deps":[[12291222773058448422,"dep",false,18137998140886564608]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/a/89ad837227dde72e/fingerprint/dep-lib-a","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    const A_ON_XY: &str = r#"{"rustc":13383937098559836816,"features":"[]","declared_features":"[]","target":15100396316069741194,"profile":5964164100107276443,"path":13529640068383431735,"deps":[[12291222773058448422,"dep",false,862523294445657649]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/a/dabcafd256170f23/fingerprint/dep-lib-a","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    const RUN_UNSET: &str = r#"{"rustc":13383937098559836816,"features":"","declared_features":"","target":0,"profile":0,"path":0,"deps":[[12291222773058448422,"build_script_build",false,6389461414162983365]],"local":[{"RerunIfChanged":{"output":"debug/build/dep/48cea5fa89aa8873/run/stdout","paths":["build.rs"]}},{"RerunIfEnvChanged":{"var":"DEP_MODE","val":null}}],"rustflags":[],"config":0,"compile_kind":0}"#;
    const RUN_SET: &str = r#"{"rustc":13383937098559836816,"features":"","declared_features":"","target":0,"profile":0,"path":0,"deps":[[12291222773058448422,"build_script_build",false,6389461414162983365]],"local":[{"RerunIfChanged":{"output":"rust-analyzer/debug/build/dep/48cea5fa89aa8873/run/stdout","paths":["build.rs"]}},{"RerunIfEnvChanged":{"var":"DEP_MODE","val":"1"}}],"rustflags":[],"config":0,"compile_kind":0}"#;

    pub(crate) fn unit(package: &str, hash: &str, location: &str, bytes: u64, label: &str, json: &str, number: &str) -> Unit {
        Unit {
            package: package.to_owned(),
            hash: hash.to_owned(),
            location: location.to_owned(),
            bytes,
            action: Action::Build,
            fingerprint: Fingerprint::from_text(label, Some(json), Some(number)),
            proc_macro: false,
        }
    }

    /// Units of the workspace described above with the fingerprint numbers Cargo wrote.
    /// The build script dependencies of `dep` are left out.
    pub(crate) fn workspace() -> Vec<Unit> {
        let mut units = vec![
            unit("dep", "615fedeec1e9b43b", "debug", 400, "lib-dep", DEP_X, "003f3dbc351db7fb"),
            unit("dep", "48b6a0766b8afa1c", "debug", 300, "lib-dep", DEP_XY, "31deeecf5d4cf80b"),
            unit("dep", "b1c563044e0c7f76", "debug", 200, "lib-dep", DEP_CFG, "b281aca9eaaaad2c"),
            unit("a", "89ad837227dde72e", "debug", 90, "lib-a", A_ON_X, "1111111111111111"),
            unit("a", "dabcafd256170f23", "debug", 80, "lib-a", A_ON_XY, "2222222222222222"),
        ];
        for unit in &mut units[..3] {
            unit.fingerprint.fields.as_mut().unwrap().remove("deps");
        }
        units
    }

    #[test]
    fn names_feature_and_rustflags_differences() {
        let findings = analyze(&workspace(), None);
        assert_eq!(findings.wasted, 580);
        let dep = &findings.packages[0];
        assert_eq!(dep.name, "dep");
        assert_eq!(dep.wasted, 500);
        assert_eq!(dep.most, 3);
        let fields: Vec<&Field> = dep.differences.iter().map(|d| &d.field).collect();
        assert_eq!(fields, [&Field::Features, &Field::Rustflags]);
        assert_eq!(dep.differences[0].new, Value::from("[\"default\", \"std\", \"x\", \"y\"]"));
        assert_eq!(dep.differences[1].new, serde_json::json!(["--cfg", "foo"]));
    }

    #[test]
    fn follows_dependencies_to_the_root_cause() {
        let findings = analyze(&workspace(), None);
        let a = findings.packages.iter().find(|finding| finding.name == "a").unwrap();
        assert_eq!(a.wasted, 80);
        assert_eq!(a.differences.len(), 1);
        assert_eq!(a.differences[0].field, Field::Features);
        assert_eq!(a.differences[0].via, ["dep"]);
        assert_eq!(a.causes().into_iter().collect::<Vec<_>>(), [Cause::Features]);
    }

    #[test]
    fn reports_a_dependency_rebuilt_in_place() {
        let mut units = workspace();
        units.remove(1);
        let findings = analyze(&units, Some("a"));
        assert_eq!(findings.packages.len(), 1);
        assert_eq!(
            findings.packages[0].differences[0].field,
            Field::RebuiltDependency("dep".to_owned())
        );
    }

    #[test]
    fn filters_by_package_with_either_spelling() {
        let mut units = workspace();
        for unit in &mut units {
            unit.package = unit.package.replace("dep", "my-dep");
        }
        let findings = analyze(&units, Some("my_dep"));
        let names: Vec<&str> = findings.packages.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["my-dep"]);
    }

    #[test]
    fn separates_actions_and_profiles() {
        let mut units = workspace();
        units[1].action = Action::Check;
        units[2].location = "release".to_owned();
        let findings = analyze(&units, Some("dep"));
        assert!(findings.packages.is_empty());
        assert_eq!(findings.modes.get("check"), Some(&300));
        assert_eq!(findings.modes.get("build"), Some(&(400 + 200 + 90 + 80)));
    }

    #[test]
    fn compares_profile_directories_of_the_same_profile() {
        let units = vec![
            unit("dep", "48cea5fa89aa8873", "debug", 10, "run-build-script-build-script-build", RUN_UNSET, "0101010101010101"),
            unit("dep", "48cea5fa89aa8873", "rust-analyzer/debug", 10, "run-build-script-build-script-build", RUN_SET, "0202020202020202"),
            unit("dep", "615fedeec1e9b43b", "debug", 400, "lib-dep", DEP_X, "003f3dbc351db7fb"),
            unit("dep", "615fedeec1e9b43b", "rust-analyzer/debug", 300, "lib-dep", DEP_X, "0303030303030303"),
        ];
        let findings = analyze(&units, None);
        let dep = &findings.packages[0];
        assert_eq!(dep.tracked_env, ["DEP_MODE"]);
        let env = dep.differences.iter().find(|d| d.field == Field::Env("DEP_MODE".to_owned())).unwrap();
        assert_eq!((&env.old, &env.new), (&Value::Null, &Value::from("1")));
        let location = dep.differences.iter().find(|d| d.field == Field::Location).unwrap();
        assert_eq!(location.new, Value::from("rust-analyzer/debug"));
    }

    #[test]
    fn unreadable_or_identical_documents_differ_in_an_unknown_way() {
        let mut units = vec![
            unit("x", "1111111111111111", "debug", 10, "lib-x", DEP_X, "0101010101010101"),
            unit("x", "2222222222222222", "debug", 10, "lib-x", DEP_X, "0202020202020202"),
            unit("x", "3333333333333333", "debug", 10, "lib-x", "{broken", "0303030303030303"),
        ];
        units[0].fingerprint.fields.as_mut().unwrap().remove("deps");
        units[1].fingerprint.fields.as_mut().unwrap().remove("deps");
        let findings = analyze(&units, None);
        let fields: Vec<&Field> = findings.packages[0].differences.iter().map(|d| &d.field).collect();
        assert_eq!(fields, [&Field::Unknown]);
    }

    #[test]
    fn reports_unknown_fields_by_name() {
        let newer = DEP_X.replacen('{', r#"{"checksum_kind":"sha256","#, 1);
        let units = vec![
            unit("dep", "1111111111111111", "debug", 10, "lib-dep", DEP_X, "0101010101010101"),
            unit("dep", "2222222222222222", "debug", 10, "lib-dep", &newer, "0202020202020202"),
        ];
        let findings = analyze(&units, None);
        assert_eq!(findings.packages[0].differences[0].field, Field::Other("checksum_kind".to_owned()));
        assert_eq!(findings.packages[0].differences[0].old, Value::Null);
    }

    #[test]
    fn recognizes_copies_compiled_only_for_build_scripts() {
        let units = vec![
            unit("d", "1111111111111111", "debug", 50, "lib-d", r#"{"profile":5964164100107276443,"deps":[]}"#, "0100000000000000"),
            unit("d", "2222222222222222", "debug", 40, "lib-d", r#"{"profile":5693692933783534177,"deps":[]}"#, "0200000000000000"),
            unit("c", "3333333333333333", "debug", 10, "build-script-build-script-build", r#"{"deps":[[0,"d",false,2]]}"#, "0300000000000000"),
            unit("c", "4444444444444444", "debug", 10, "lib-c", r#"{"deps":[[0,"d",false,1]]}"#, "0400000000000000"),
        ];
        let findings = analyze(&units, Some("d"));
        let fields: Vec<&Field> = findings.packages[0].differences.iter().map(|d| &d.field).collect();
        assert_eq!(fields, [&Field::BuildOverride]);
    }

    #[test]
    fn leaves_out_hashes_that_follow_from_another_compiler() {
        let newer = DEP_X
            .replace("13383937098559836816", "13976775244188850736")
            .replace("9396254390672932401", "1");
        let units = vec![
            unit("dep", "1111111111111111", "debug", 10, "lib-dep", DEP_X, "0101010101010101"),
            unit("dep", "2222222222222222", "debug", 10, "lib-dep", &newer, "0202020202020202"),
        ];
        let findings = analyze(&units, None);
        let fields: Vec<&Field> = findings.packages[0].differences.iter().map(|d| &d.field).collect();
        assert_eq!(fields, [&Field::Rustc]);
    }

    #[test]
    fn marks_runs_of_clippy_build_scripts() {
        let mut units = vec![
            unit("dep", "1111111111111111", "debug", 10, "build-script-build-script-build", "{}", "c5e93fa94dedab58"),
            unit("dep", "2222222222222222", "debug", 10, "run-build-script-build-script-build", RUN_UNSET, "0202020202020202"),
        ];
        units[0].action = Action::Clippy;
        units[1].action = Action::Run;
        settle_actions(&mut units);
        assert_eq!(units[1].action, Action::Clippy);
        assert_eq!(units[1].mode(), "build script run for clippy");
    }
}
