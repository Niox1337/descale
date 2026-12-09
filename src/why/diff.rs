//! Grouping of the units of one build directory and explanation of the differences between
//! units that build the same thing.
//!
//! Units are grouped by package, profile name, fingerprint label, action, source location and
//! whether they live in the directory rust-analyzer keeps for itself. A group with more than one
//! unit means that Cargo compiled the same target of the same package several times. The
//! largest unit of a group is the reference and every other unit is compared with it field by
//! field. Only when the fields of the two units are equal does the comparison continue with
//! their dependencies, so that a unit that differs only because a dependency differs names the
//! root cause in that dependency.
//!
//! Environment variables tracked by build scripts never change a unit hash. A change makes
//! Cargo rerun the build script in place. They are therefore reported apart from the causes
//! of copies, and the values Cargo recorded are compared with the current environment.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use serde_json::Value;

use super::fingerprint::{Action, Fingerprint, Kind};

/// Name Cargo gives the dependency on a build script in fingerprints.
pub const BUILD_SCRIPT: &str = "build_script_build";

/// Directory name rust-analyzer uses for its own builds inside the target directory.
pub const ANALYZER_DIR: &str = "rust-analyzer";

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

    /// Whether the unit lives in the directory rust-analyzer keeps for itself.
    pub fn in_analyzer_dir(&self) -> bool {
        self.location.split('/').any(|part| part == ANALYZER_DIR)
    }

    /// A unit with a readable fingerprint and the artifacts its kind produces. Builds that
    /// were interrupted or whose fingerprint was cut short are incomplete.
    pub fn is_complete(&self) -> bool {
        self.fingerprint.fields.is_some() && self.action != Action::Unknown
    }

    /// Name under which the bytes of the unit are counted as kept apart by design.
    fn mode_group(&self) -> &'static str {
        if self.in_analyzer_dir() {
            return "rust-analyzer directory";
        }
        match (self.kind(), self.action) {
            (Kind::Test | Kind::Bench, _) => "test",
            (Kind::Doc, _) | (_, Action::Doc) => "doc",
            (_, Action::Check) => "check",
            (_, Action::Clippy) => "clippy",
            _ => "build",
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
    /// Profile settings differ because one unit is compiled with the build-override profile
    /// for build scripts or proc macros.
    BuildOverride,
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
    Config,
    Source,
    SeparateDirectory,
    RebuiltInPlace,
    Unknown,
    /// A build script reruns because the environment differs from what it last saw.
    Environment,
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
            Cause::Config => "config",
            Cause::Source => "source",
            Cause::SeparateDirectory => "separate_directory",
            Cause::RebuiltInPlace => "rebuilt_in_place",
            Cause::Unknown => "unknown",
            Cause::Environment => "environment",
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
            Field::Config => Cause::Config,
            Field::Target | Field::Path | Field::DeclaredFeatures => Cause::Source,
            Field::Location => Cause::SeparateDirectory,
            Field::RebuiltDependency(_) => Cause::RebuiltInPlace,
            Field::Dependencies(_) | Field::Other(_) | Field::Unknown => Cause::Unknown,
        }
    }

    /// Fields whose hash also changes when the compiler or the package source changes.
    fn follows_compiler_or_source(&self) -> bool {
        matches!(
            self,
            Field::Profile | Field::BuildOverride | Field::Config | Field::Target | Field::Other(_)
        )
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

/// A tracked environment variable whose recorded value differs between two build script runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvChange {
    pub var: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

/// The comparison of one unit with the reference unit of its group.
#[derive(Debug, Clone)]
pub struct Comparison {
    pub reference: usize,
    pub other: usize,
    pub differences: Vec<Difference>,
    pub env: Vec<EnvChange>,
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
    pub comparisons: Vec<Comparison>,
    /// Differences of all comparisons, each once.
    pub differences: Vec<Difference>,
    /// Environment changes of all comparisons, each once.
    pub env: Vec<EnvChange>,
}

impl PackageFinding {
    pub fn causes(&self) -> Vec<Cause> {
        let mut causes: Vec<Cause> = self.differences.iter().map(|d| d.field.cause()).collect();
        causes.sort();
        causes.dedup();
        causes
    }
}

/// A build script whose recorded environment differs from the current one, so that the next
/// build from this environment reruns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rerun {
    pub package: String,
    pub var: String,
    pub recorded: Option<String>,
    pub current: Option<String>,
}

/// Result of analyzing one build directory.
#[derive(Debug, Default)]
pub struct Findings {
    /// Sorted by wasted bytes, largest first.
    pub packages: Vec<PackageFinding>,
    pub wasted: u64,
    /// Bytes per mode, such as `build`, `check` or `rust-analyzer directory`.
    pub modes: BTreeMap<&'static str, u64>,
    /// Units left out because their fingerprint is unreadable or their artifacts are missing.
    pub incomplete: usize,
    pub incomplete_bytes: u64,
    pub reruns: Vec<Rerun>,
    /// Whether any unit belongs to the requested package, true without a package filter.
    pub package_found: bool,
}

/// Marks build script runs whose build script was compiled by clippy as clippy units, so that
/// they are not compared with the runs of `cargo check` and `cargo build`.
pub fn settle_actions(units: &mut [Unit]) {
    let clippy: Vec<bool> = {
        let index = number_index(units);
        units
            .iter()
            .map(|unit| {
                unit.kind() == Kind::BuildScriptRun
                    && unit
                        .fingerprint
                        .deps()
                        .iter()
                        .filter_map(|(_, number)| number.and_then(|n| index.get(&(unit.location.as_str(), n))))
                        .any(|&dependency| units[dependency].action == Action::Clippy)
            })
            .collect()
    };
    for (unit, clippy) in units.iter_mut().zip(clippy) {
        if clippy {
            unit.action = Action::Clippy;
        }
    }
}

/// Finds the packages that are compiled more than once and explains each difference.
/// With `package`, only that package is reported, matching `-` and `_` alike. `env` returns the
/// current value of an environment variable.
pub fn analyze(units: &[Unit], package: Option<&str>, env: &dyn Fn(&str) -> Option<String>) -> Findings {
    let mut findings = Findings::default();
    let wanted = package.map(normalize);
    let selected: Vec<usize> = (0..units.len())
        .filter(|&index| match &wanted {
            Some(wanted) => *wanted == normalize(&units[index].package),
            None => true,
        })
        .collect();
    findings.package_found = wanted.is_none() || !selected.is_empty();

    let mut groups: BTreeMap<(String, String, bool, String, Action, String), Vec<usize>> = BTreeMap::new();
    for &index in &selected {
        let unit = &units[index];
        if !unit.is_complete() {
            // Empty unit directories that Cargo creates before compiling hold nothing to report.
            if unit.bytes > 0 {
                findings.incomplete += 1;
                findings.incomplete_bytes += unit.bytes;
            }
            continue;
        }
        *findings.modes.entry(unit.mode_group()).or_default() += unit.bytes;
        if unit.kind() == Kind::BuildScriptRun && !unit.in_analyzer_dir() {
            for rerun in reruns(unit, env) {
                if !findings.reruns.contains(&rerun) {
                    findings.reruns.push(rerun);
                }
            }
        }
        let source = unit.fingerprint.field("path").map(Value::to_string).unwrap_or_default();
        let key = (
            normalize(&unit.package),
            unit.profile_name().to_owned(),
            unit.in_analyzer_dir(),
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
            comparisons: Vec::new(),
            differences: Vec::new(),
            env: Vec::new(),
        });
        for &other in &members[1..] {
            entry.wasted += units[other].bytes;
            let differences = differ.diff(reference, other, 0).as_ref().clone();
            let env = env_changes(&units[reference].fingerprint, &units[other].fingerprint);
            entry.comparisons.push(Comparison {
                reference,
                other,
                differences,
                env,
            });
        }
        entry.variants.extend(members);
    }

    for finding in packages.values_mut() {
        let all: Vec<Difference> = finding
            .comparisons
            .iter()
            .flat_map(|comparison| comparison.differences.iter().cloned())
            .collect();
        finding.differences = deduplicate(all);
        for comparison in &finding.comparisons {
            for change in &comparison.env {
                if !finding.env.contains(change) {
                    finding.env.push(change.clone());
                }
            }
        }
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

/// Tracked variables of a build script run whose recorded value differs from `env`.
/// Variables rustup sets for the Cargo it starts are skipped while the shell leaves them unset.
fn reruns(unit: &Unit, env: &dyn Fn(&str) -> Option<String>) -> Vec<Rerun> {
    unit.fingerprint
        .tracked_env()
        .into_iter()
        .filter_map(|(var, recorded)| {
            let current = env(&var);
            let set_by_rustup = var.starts_with("RUSTUP_") || var == "CARGO_HOME";
            if current == recorded || (set_by_rustup && current.is_none()) {
                return None;
            }
            Some(Rerun {
                package: unit.package.clone(),
                var,
                recorded,
                current,
            })
        })
        .collect()
}

/// Keeps one difference per field and pair of values in either order, the one reached through
/// the fewest dependencies, sorted by field.
fn deduplicate(mut differences: Vec<Difference>) -> Vec<Difference> {
    differences.sort_by(|a, b| a.field.cmp(&b.field).then(a.via.len().cmp(&b.via.len())));
    let mut seen: HashSet<(Field, String, String)> = HashSet::new();
    differences.retain(|difference| {
        let (old, new) = (difference.old.to_string(), difference.new.to_string());
        let reversed = (difference.field.clone(), new.clone(), old.clone());
        if seen.contains(&reversed) {
            return false;
        }
        seen.insert((difference.field.clone(), old, new))
    });
    differences
}

pub fn normalize(name: &str) -> String {
    name.replace('-', "_")
}

/// Units by location and fingerprint number. A unit only refers to units of its own profile
/// directory, and copies in different directories share their numbers.
fn number_index(units: &[Unit]) -> HashMap<(&str, u64), usize> {
    units
        .iter()
        .enumerate()
        .filter_map(|(index, unit)| unit.fingerprint.number.map(|number| ((unit.location.as_str(), number), index)))
        .collect()
}

/// A dependency of a unit: name, fingerprint number and the unit it resolves to.
type Dependency = (String, Option<u64>, Option<usize>);

/// Compares units and remembers the result for every pair.
struct Differ<'a> {
    units: &'a [Unit],
    deps: Vec<Vec<Dependency>>,
    /// Units compiled with the build-override profile, as far as can be told.
    build_override: Vec<bool>,
    memo: HashMap<(usize, usize), Rc<Vec<Difference>>>,
}

impl<'a> Differ<'a> {
    fn new(units: &'a [Unit]) -> Self {
        let index = number_index(units);
        let deps: Vec<Vec<Dependency>> = units
            .iter()
            .map(|unit| {
                unit.fingerprint
                    .deps()
                    .into_iter()
                    .map(|(name, number)| {
                        let resolved = number.and_then(|n| index.get(&(unit.location.as_str(), n)).copied());
                        (name, number, resolved)
                    })
                    .collect()
            })
            .collect();
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); units.len()];
        for (unit, list) in deps.iter().enumerate() {
            for &(_, _, resolved) in list {
                if let Some(dependency) = resolved {
                    dependents[dependency].push(unit);
                }
            }
        }

        // A unit is compiled only for build time when every unit that uses it is a build script,
        // is itself compiled only for build time, or is a check, clippy or doc unit, which can
        // only need a full build of a proc macro or of its dependencies.
        let mut build_time = vec![false; units.len()];
        for _ in 0..=MAX_DEPTH {
            let mut changed = false;
            for unit in 0..units.len() {
                if build_time[unit] || dependents[unit].is_empty() {
                    continue;
                }
                let only_build_time = dependents[unit].iter().all(|&dependent| {
                    units[dependent].kind() == Kind::BuildScript
                        || build_time[dependent]
                        || (units[unit].action == Action::Build
                            && matches!(units[dependent].action, Action::Check | Action::Clippy | Action::Doc))
                });
                if only_build_time {
                    build_time[unit] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let script_profiles: HashSet<(&str, String, String)> = units
            .iter()
            .filter(|unit| unit.kind() == Kind::BuildScript)
            .filter_map(|unit| {
                let rustc = unit.fingerprint.field("rustc")?.to_string();
                let profile = unit.fingerprint.field("profile")?.to_string();
                Some((unit.location.as_str(), rustc, profile))
            })
            .collect();
        let build_override = units
            .iter()
            .enumerate()
            .map(|(index, unit)| {
                let fields = (unit.fingerprint.field("rustc"), unit.fingerprint.field("profile"));
                let same_profile_as_scripts = match fields {
                    (Some(rustc), Some(profile)) => {
                        script_profiles.contains(&(unit.location.as_str(), rustc.to_string(), profile.to_string()))
                    }
                    _ => false,
                };
                unit.kind() != Kind::BuildScript && (build_time[index] || same_profile_as_scripts)
            })
            .collect();
        Differ {
            units,
            deps,
            build_override,
            memo: HashMap::new(),
        }
    }

    /// Compares unit `a` with unit `b`. Another compiler usually comes with another Cargo,
    /// which may hash profiles and configuration differently, and another source changes the
    /// hash of the target definition, so those hashes are left out when the compiler or the
    /// source differs.
    fn diff(&mut self, a: usize, b: usize, depth: usize) -> Rc<Vec<Difference>> {
        if let Some(known) = self.memo.get(&(a, b)) {
            return Rc::clone(known);
        }
        let (first, second) = (&self.units[a], &self.units[b]);
        let kind = first.kind();
        let mut found = Vec::new();
        match (&first.fingerprint.fields, &second.fingerprint.fields) {
            (Some(old), Some(new)) => {
                let mut keys: Vec<&String> = old.keys().chain(new.keys()).collect();
                keys.sort();
                keys.dedup();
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
                let compiler = found.iter().any(|d| d.field == Field::Rustc);
                let source = found.iter().any(|d| d.field == Field::Path);
                if compiler || source {
                    found.retain(|d| {
                        !d.field.follows_compiler_or_source() && !(source && d.field == Field::DeclaredFeatures)
                    });
                }
                let proc_macro = first.proc_macro || second.proc_macro;
                if proc_macro || self.build_override[a] != self.build_override[b] {
                    for difference in &mut found {
                        if difference.field == Field::Profile {
                            difference.field = Field::BuildOverride;
                        }
                    }
                }
                if found.is_empty() && depth < MAX_DEPTH {
                    found = self.dependency_differences(a, b, depth);
                }
            }
            _ => found.push(Difference::new(Field::Unknown, Value::Null, Value::Null, kind)),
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
        let found = Rc::new(deduplicate(found));
        self.memo.insert((a, b), Rc::clone(&found));
        found
    }

    fn dependency_differences(&mut self, a: usize, b: usize, depth: usize) -> Vec<Difference> {
        let kind = self.units[a].kind();
        let mut old: BTreeMap<String, Vec<(Option<u64>, Option<usize>)>> = BTreeMap::new();
        for (name, number, resolved) in &self.deps[a] {
            old.entry(name.clone()).or_default().push((*number, *resolved));
        }
        let mut new: BTreeMap<String, Vec<(Option<u64>, Option<usize>)>> = BTreeMap::new();
        for (name, number, resolved) in &self.deps[b] {
            new.entry(name.clone()).or_default().push((*number, *resolved));
        }
        let mut names: Vec<String> = old.keys().chain(new.keys()).cloned().collect();
        names.sort();
        names.dedup();
        let units = self.units;
        let mut found = Vec::new();
        for name in names {
            let mut before = old.remove(&name).unwrap_or_default();
            let mut after = new.remove(&name).unwrap_or_default();
            before.retain(|entry| match after.iter().position(|other| other.0 == entry.0) {
                Some(position) => {
                    after.remove(position);
                    false
                }
                None => true,
            });
            if before.is_empty() && after.is_empty() {
                continue;
            }
            let mut left_over: Vec<Option<u64>> = Vec::new();
            for (number, left) in before {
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
                        for difference in self.diff(left, right, depth + 1).iter() {
                            let mut difference = difference.clone();
                            difference.via.insert(0, step.clone());
                            found.push(difference);
                        }
                    }
                    None => left_over.push(number),
                }
            }
            match (left_over.first(), after.first()) {
                (None, None) => {}
                (Some(x), Some(y)) => found.push(Difference::new(
                    Field::RebuiltDependency(name.clone()),
                    x.map_or(Value::Null, Value::from),
                    y.0.map_or(Value::Null, Value::from),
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

fn env_changes(old: &Fingerprint, new: &Fingerprint) -> Vec<EnvChange> {
    let before: BTreeMap<String, Option<String>> = old.tracked_env().into_iter().collect();
    let after: BTreeMap<String, Option<String>> = new.tracked_env().into_iter().collect();
    let mut names: Vec<&String> = before.keys().chain(after.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter_map(|name| {
            let (x, y) = (before.get(name).cloned().flatten(), after.get(name).cloned().flatten());
            (x != y).then(|| EnvChange {
                var: name.clone(),
                old: x,
                new: y,
            })
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::Value;

    use super::{Cause, Field, Findings, Rerun, Unit, analyze, settle_actions};
    use crate::why::fingerprint::{Action, Fingerprint};

    /// Documents written by Cargo 1.100 for one workspace built with `-p a`, with `--workspace`
    /// and with `RUSTFLAGS="--cfg foo"`. Package `dep` gains feature `y` from package `b`.
    const DEP_X: &str = r#"{"rustc":13383937098559836816,"features":"[\"default\", \"std\", \"x\"]","declared_features":"[\"default\", \"std\", \"x\", \"y\", \"z\"]","target":11141987858860736541,"profile":5964164100107276443,"path":1700584703366870859,"deps":[[12291222773058448422,"build_script_build",false,2011067934387910055]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/dep/615fedeec1e9b43b/fingerprint/dep-lib-dep","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    const DEP_XY: &str = r#"{"rustc":13383937098559836816,"features":"[\"default\", \"std\", \"x\", \"y\"]","declared_features":"[\"default\", \"std\", \"x\", \"y\", \"z\"]","target":11141987858860736541,"profile":5964164100107276443,"path":1700584703366870859,"deps":[[12291222773058448422,"build_script_build",false,7467314772293351708]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/dep/48b6a0766b8afa1c/fingerprint/dep-lib-dep","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    const DEP_CFG: &str = r#"{"rustc":13383937098559836816,"features":"[\"default\", \"std\", \"x\"]","declared_features":"[\"default\", \"std\", \"x\", \"y\", \"z\"]","target":11141987858860736541,"profile":5964164100107276443,"path":1700584703366870859,"deps":[[12291222773058448422,"build_script_build",false,18018893044663986468]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/dep/b1c563044e0c7f76/fingerprint/dep-lib-dep","fingerprint":"mtime"}}],"rustflags":["--cfg","foo"],"config":9396254390672932401,"compile_kind":0}"#;
    const A_ON_X: &str = r#"{"rustc":13383937098559836816,"features":"[]","declared_features":"[]","target":15100396316069741194,"profile":5964164100107276443,"path":13529640068383431735,"deps":[[12291222773058448422,"dep",false,18137998140886564608]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/a/89ad837227dde72e/fingerprint/dep-lib-a","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    const A_ON_XY: &str = r#"{"rustc":13383937098559836816,"features":"[]","declared_features":"[]","target":15100396316069741194,"profile":5964164100107276443,"path":13529640068383431735,"deps":[[12291222773058448422,"dep",false,862523294445657649]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/a/dabcafd256170f23/fingerprint/dep-lib-a","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    const RUN_UNSET: &str = r#"{"rustc":13383937098559836816,"features":"","declared_features":"","target":0,"profile":0,"path":0,"deps":[[12291222773058448422,"build_script_build",false,6389461414162983365]],"local":[{"RerunIfChanged":{"output":"debug/build/dep/48cea5fa89aa8873/run/stdout","paths":["build.rs"]}},{"RerunIfEnvChanged":{"var":"DEP_MODE","val":null}}],"rustflags":[],"config":0,"compile_kind":0}"#;
    const RUN_SET: &str = r#"{"rustc":13383937098559836816,"features":"","declared_features":"","target":0,"profile":0,"path":0,"deps":[[12291222773058448422,"build_script_build",false,6389461414162983365]],"local":[{"RerunIfChanged":{"output":"debug/build/dep/48cea5fa89aa8873/run/stdout","paths":["build.rs"]}},{"RerunIfEnvChanged":{"var":"DEP_MODE","val":"1"}}],"rustflags":[],"config":0,"compile_kind":0}"#;
    /// Proc macro `m` of a workspace, built once as a dependency of `a` with `cargo build -p a`
    /// and once as a workspace member with `cargo build --workspace`.
    const M_HOST: &str = r#"{"rustc":13383937098559836816,"features":"[]","declared_features":"[]","target":11391914896539534567,"profile":5693692933783534177,"path":3744678051357312336,"deps":[[5664247755077736248,"u",false,17601641153401541177]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/m/9cc4abf82aa4e72a/fingerprint/dep-lib-m","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    const M_MEMBER: &str = r#"{"rustc":13383937098559836816,"features":"[]","declared_features":"[]","target":11391914896539534567,"profile":5964164100107276443,"path":3744678051357312336,"deps":[[5664247755077736248,"u",false,17601641153401541177]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/m/209c37753383518c/fingerprint/dep-lib-m","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    /// Package `itoa` 1.0.10 and 1.0.11, before and after a version bump.
    const ITOA_OLD: &str = r#"{"rustc":13383937098559836816,"features":"[]","declared_features":"[\"no-panic\"]","target":6756807492804381655,"profile":9469513639638652478,"path":7146949948397046298,"deps":[],"local":[{"CheckDepInfo":{"dep_info":"debug/build/itoa/c6eceebde712ab55/fingerprint/dep-lib-itoa","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    const ITOA_NEW: &str = r#"{"rustc":13383937098559836816,"features":"[]","declared_features":"[\"no-panic\"]","target":6756807492804381655,"profile":9469513639638652478,"path":8779532851364826211,"deps":[],"local":[{"CheckDepInfo":{"dep_info":"debug/build/itoa/f0b74617a5b8bcb9/fingerprint/dep-lib-itoa","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;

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

    pub(crate) fn unset(_: &str) -> Option<String> {
        None
    }

    fn run(units: &[Unit], package: Option<&str>) -> Findings {
        analyze(units, package, &unset)
    }

    fn fields(findings: &Findings, package: &str) -> Vec<Field> {
        let finding = findings.packages.iter().find(|f| f.name == package).unwrap();
        finding.differences.iter().map(|d| d.field.clone()).collect()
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
        let findings = run(&workspace(), None);
        assert_eq!(findings.wasted, 580);
        let dep = &findings.packages[0];
        assert_eq!(dep.name, "dep");
        assert_eq!(dep.wasted, 500);
        assert_eq!(dep.variants.len(), 3);
        assert_eq!(fields(&findings, "dep"), [Field::Features, Field::Rustflags]);
        assert_eq!(dep.differences[0].new, Value::from("[\"default\", \"std\", \"x\", \"y\"]"));
        assert_eq!(dep.differences[1].new, serde_json::json!(["--cfg", "foo"]));
        assert_eq!(dep.comparisons.len(), 2);
        assert_eq!(dep.comparisons[0].reference, 0);
    }

    #[test]
    fn follows_dependencies_to_the_root_cause() {
        let findings = run(&workspace(), None);
        let a = findings.packages.iter().find(|finding| finding.name == "a").unwrap();
        assert_eq!(a.wasted, 80);
        assert_eq!(a.differences.len(), 1);
        assert_eq!(a.differences[0].field, Field::Features);
        assert_eq!(a.differences[0].via, ["dep"]);
        assert_eq!(a.causes(), [Cause::Features]);
    }

    #[test]
    fn stops_at_the_first_unit_whose_own_fields_differ() {
        let mut units = workspace();
        let a = units[4].fingerprint.fields.as_mut().unwrap();
        a.insert("rustflags".to_owned(), serde_json::json!(["--cfg", "bar"]));
        let findings = run(&units, Some("a"));
        assert_eq!(fields(&findings, "a"), [Field::Rustflags]);
    }

    #[test]
    fn reports_a_dependency_rebuilt_in_place() {
        let mut units = workspace();
        units.remove(1);
        let findings = run(&units, Some("a"));
        assert_eq!(fields(&findings, "a"), [Field::RebuiltDependency("dep".to_owned())]);
    }

    #[test]
    fn filters_by_package_with_either_spelling() {
        let mut units = workspace();
        for unit in &mut units {
            unit.package = unit.package.replace("dep", "my-dep");
        }
        let findings = run(&units, Some("my_dep"));
        let names: Vec<&str> = findings.packages.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["my-dep"]);
        assert_eq!(findings.modes.get("build"), Some(&900));
        assert!(!run(&units, Some("nothing")).package_found);
    }

    #[test]
    fn separates_modes_and_profiles() {
        let mut units = workspace();
        units[1].action = Action::Check;
        units[2].location = "release".to_owned();
        units[3].fingerprint.label = "test-lib-a".to_owned();
        let findings = run(&units, None);
        assert!(findings.packages.is_empty());
        assert_eq!(findings.modes.get("check"), Some(&300));
        assert_eq!(findings.modes.get("test"), Some(&90));
        assert_eq!(findings.modes.get("build"), Some(&(400 + 200 + 80)));
    }

    #[test]
    fn keeps_the_rust_analyzer_directory_apart() {
        let mut units = workspace();
        units[1].location = "rust-analyzer/debug".to_owned();
        let findings = run(&units, Some("dep"));
        assert_eq!(fields(&findings, "dep"), [Field::Rustflags]);
        assert_eq!(findings.modes.get("rust-analyzer directory"), Some(&300));
    }

    #[test]
    fn resolves_dependencies_within_their_own_directory() {
        // The proc macro and its user exist in `debug` and in `rust-analyzer/debug` with the same
        // fingerprint numbers. Only the copy in `debug` is used by a check unit there.
        let mut units = vec![
            unit("m", "9cc4abf82aa4e72a", "debug", 50, "lib-m", M_HOST, "0100000000000000"),
            unit("m", "209c37753383518c", "debug", 70, "lib-m", M_MEMBER, "0200000000000000"),
            unit("a", "3333333333333333", "debug", 10, "lib-a", r#"{"deps":[[0,"m",false,1]]}"#, "0300000000000000"),
            unit("m", "9cc4abf82aa4e72a", "rust-analyzer/debug", 50, "lib-m", M_HOST, "0100000000000000"),
            unit("a", "4444444444444444", "rust-analyzer/debug", 10, "lib-a", r#"{"deps":[]}"#, "0400000000000000"),
        ];
        units[2].action = Action::Check;
        let findings = run(&units, Some("m"));
        assert_eq!(fields(&findings, "m"), [Field::BuildOverride]);
    }

    #[test]
    fn calls_a_proc_macro_built_for_the_host_build_override() {
        let mut units = vec![
            unit("m", "209c37753383518c", "debug", 70, "lib-m", M_MEMBER, "0200000000000000"),
            unit("m", "9cc4abf82aa4e72a", "debug", 50, "lib-m", M_HOST, "0100000000000000"),
        ];
        for unit in &mut units {
            unit.proc_macro = true;
        }
        assert_eq!(fields(&run(&units, None), "m"), [Field::BuildOverride]);
    }

    #[test]
    fn recognizes_copies_compiled_only_for_build_scripts() {
        let units = vec![
            unit("d", "1111111111111111", "debug", 50, "lib-d", r#"{"profile":5964164100107276443,"deps":[]}"#, "0100000000000000"),
            unit("d", "2222222222222222", "debug", 40, "lib-d", r#"{"profile":5693692933783534177,"deps":[]}"#, "0200000000000000"),
            unit("c", "3333333333333333", "debug", 10, "build-script-build-script-build", r#"{"deps":[[0,"d",false,2]]}"#, "0300000000000000"),
            unit("c", "4444444444444444", "debug", 10, "lib-c", r#"{"deps":[[0,"d",false,1]]}"#, "0400000000000000"),
        ];
        assert_eq!(fields(&run(&units, Some("d")), "d"), [Field::BuildOverride]);
    }

    #[test]
    fn a_version_bump_is_a_source_change_only() {
        let newer_profile = ITOA_NEW.replace("9469513639638652478", "1");
        let units = vec![
            unit("itoa", "c6eceebde712ab55", "debug", 30, "lib-itoa", ITOA_OLD, "0100000000000000"),
            unit("itoa", "f0b74617a5b8bcb9", "debug", 30, "lib-itoa", &newer_profile, "0200000000000000"),
            unit("mid", "5555555555555555", "debug", 10, "lib-mid", r#"{"deps":[[0,"itoa",false,1]]}"#, "0300000000000000"),
            unit("mid", "6666666666666666", "debug", 10, "lib-mid", r#"{"deps":[[0,"itoa",false,2]]}"#, "0400000000000000"),
        ];
        let findings = run(&units, None);
        assert_eq!(fields(&findings, "mid"), [Field::Path]);
        assert_eq!(findings.packages[0].differences[0].via, ["itoa"]);
    }

    #[test]
    fn an_optional_dependency_alone_is_not_a_source_change() {
        let units = vec![
            unit("a", "1111111111111111", "debug", 10, "lib-a", r#"{"deps":[[0,"x",false,7]]}"#, "0100000000000000"),
            unit("a", "2222222222222222", "debug", 10, "lib-a", r#"{"deps":[]}"#, "0200000000000000"),
            unit("b", "3333333333333333", "debug", 10, "lib-b", r#"{"features":"[\"x\"]","deps":[[0,"x",false,7]]}"#, "0300000000000000"),
            unit("b", "4444444444444444", "debug", 10, "lib-b", r#"{"features":"[]","deps":[]}"#, "0400000000000000"),
        ];
        let findings = run(&units, None);
        assert_eq!(findings.packages.iter().find(|f| f.name == "a").unwrap().causes(), [Cause::Unknown]);
        assert_eq!(fields(&findings, "b"), [Field::Features]);
    }

    #[test]
    fn reports_build_scripts_the_current_environment_reruns() {
        let units = vec![
            unit("dep", "48cea5fa89aa8873", "debug", 10, "run-build-script-build-script-build", RUN_SET, "0101010101010101"),
            unit("dep", "48cea5fa89aa8873", "rust-analyzer/debug", 10, "run-build-script-build-script-build", RUN_UNSET, "0101010101010101"),
        ];
        let findings = run(&units, None);
        assert_eq!(
            findings.reruns,
            [Rerun {
                package: "dep".to_owned(),
                var: "DEP_MODE".to_owned(),
                recorded: Some("1".to_owned()),
                current: None,
            }]
        );
        assert!(findings.packages.is_empty());
        let same = analyze(&units[..1], None, &|_: &str| Some("1".to_owned()));
        assert!(same.reruns.is_empty());
    }

    #[test]
    fn notes_environment_changes_between_copies_without_blaming_them() {
        let other_script = RUN_SET.replace("6389461414162983365", "5");
        let units = vec![
            unit("dep", "1111111111111111", "debug", 10, "run-build-script-build-script-build", RUN_UNSET, "0101010101010101"),
            unit("dep", "2222222222222222", "debug", 10, "run-build-script-build-script-build", &other_script, "0202020202020202"),
        ];
        let findings = analyze(&units, None, &|_: &str| Some("1".to_owned()));
        let dep = &findings.packages[0];
        assert_eq!(dep.env[0].var, "DEP_MODE");
        assert_eq!(fields(&findings, "dep"), [Field::RebuiltDependency("build_script_build".to_owned())]);
    }

    #[test]
    fn leaves_incomplete_units_out_and_counts_them() {
        let mut units = vec![
            unit("x", "1111111111111111", "debug", 10, "lib-x", DEP_X, "0101010101010101"),
            unit("x", "2222222222222222", "debug", 20, "lib-x", "{broken", "0202020202020202"),
            unit("x", "3333333333333333", "debug", 30, "lib-x", DEP_X, "0303030303030303"),
        ];
        units[2].action = Action::Unknown;
        let findings = run(&units, None);
        assert!(findings.packages.is_empty());
        assert_eq!((findings.incomplete, findings.incomplete_bytes), (2, 50));
    }

    #[test]
    fn identical_documents_differ_in_an_unknown_way() {
        let mut units = vec![
            unit("x", "1111111111111111", "debug", 10, "lib-x", DEP_X, "0101010101010101"),
            unit("x", "2222222222222222", "debug", 10, "lib-x", DEP_X, "0202020202020202"),
        ];
        units[0].fingerprint.fields.as_mut().unwrap().remove("deps");
        units[1].fingerprint.fields.as_mut().unwrap().remove("deps");
        assert_eq!(fields(&run(&units, None), "x"), [Field::Unknown]);
    }

    #[test]
    fn reports_unknown_fields_by_name() {
        let newer = DEP_X.replacen('{', r#"{"checksum_kind":"sha256","#, 1);
        let units = vec![
            unit("dep", "1111111111111111", "debug", 10, "lib-dep", DEP_X, "0101010101010101"),
            unit("dep", "2222222222222222", "debug", 10, "lib-dep", &newer, "0202020202020202"),
        ];
        let findings = run(&units, None);
        assert_eq!(fields(&findings, "dep"), [Field::Other("checksum_kind".to_owned())]);
        assert_eq!(findings.packages[0].differences[0].old, Value::Null);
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
        assert_eq!(fields(&run(&units, None), "dep"), [Field::Rustc]);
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
