//! Grouping of the units of one build directory and explanation of the differences between
//! units that build the same thing.
//!
//! Units are grouped by package, profile directory, fingerprint label, action and source
//! location. A `<triple>/<profile>` directory of the host triple is grouped with `<profile>`,
//! because both hold builds for the host. A directory of another triple and the directory
//! rust-analyzer keeps for itself are kept apart by design. A group with more than one unit
//! means that Cargo compiled the same target of the same package several times. The newest
//! unit of a group is the reference and every other unit is compared with it field by field.
//! Only when the fields of the two units are equal does the comparison continue with their
//! dependencies, so that a unit that differs only because a dependency differs names the root
//! cause in that dependency. Dependencies are looked up in the unit's own profile directory and,
//! for a unit below a triple directory, in the host profile directory, where Cargo keeps build
//! scripts, proc macros and their dependencies.
//!
//! Environment variables tracked by build scripts never change a unit hash. A change makes
//! Cargo rerun the build script in place. They are therefore reported apart from the causes
//! of copies, and the values Cargo recorded for the newest run are compared with the current
//! environment.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::time::SystemTime;

use serde_json::Value;

use super::fingerprint::{Action, Dependency, Fingerprint, Kind};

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

    pub fn modified(&self) -> Option<SystemTime> {
        self.fingerprint.modified
    }

    /// Tests, benches and examples, which only `cargo test`, `cargo bench` or `--all-targets`
    /// builds.
    fn is_dev_target(&self) -> bool {
        matches!(self.kind(), Kind::Test | Kind::Bench)
            || self.fingerprint.label.starts_with("example-")
    }
}

/// The target triple directory of a location such as `wasm32-unknown-unknown/debug`.
pub fn triple(location: &str) -> Option<&str> {
    let parts: Vec<&str> = location.split('/').collect();
    let candidate = *parts.get(parts.len().checked_sub(2)?)?;
    (candidate != ANALYZER_DIR && candidate.contains('-')).then_some(candidate)
}

/// The location with its target triple directory left out, where Cargo puts host units.
fn host_location(location: &str) -> Option<String> {
    triple(location)?;
    let parts: Vec<&str> = location.split('/').collect();
    let mut host: Vec<&str> = parts[..parts.len() - 2].to_vec();
    host.push(parts[parts.len() - 1]);
    Some(host.join("/"))
}

/// What the analysis is about and what it compares with.
pub struct Scope<'a> {
    /// Only this package is reported, matching `-` and `_` alike.
    pub package: Option<&'a str>,
    /// Target triple of the host, when known.
    pub host: Option<&'a str>,
    /// The value a build script started now would see for an environment variable.
    pub env: &'a dyn Fn(&str) -> Option<String>,
}

impl Scope<'_> {
    fn is_host(&self, triple: &str) -> bool {
        self.host == Some(triple)
    }

    /// Location under which a unit is grouped. A directory of the host triple holds builds for
    /// the host like the bare profile directory.
    fn group_location(&self, location: &str) -> String {
        match triple(location) {
            Some(triple) if self.is_host(triple) => {
                host_location(location).unwrap_or_else(|| location.to_owned())
            }
            _ => location.to_owned(),
        }
    }

    /// Name under which the bytes of the unit are counted as kept apart by design.
    fn mode_group(&self, unit: &Unit) -> String {
        if unit.in_analyzer_dir() {
            return "rust-analyzer directory".to_owned();
        }
        if let Some(triple) = triple(&unit.location) {
            if !self.is_host(triple) {
                return triple.to_owned();
            }
        }
        let name = match (unit.kind(), unit.action) {
            (Kind::Test | Kind::Bench, _) => "test",
            (Kind::Doc, _) | (_, Action::Doc) => "doc",
            (_, Action::Check) => "check",
            (_, Action::Clippy) => "clippy",
            _ => "build",
        };
        name.to_owned()
    }
}

/// A fingerprint field, or another property, in which two units differ.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    Features,
    /// Features differ and only tests, benches or examples use one of the units.
    DevFeatures,
    Rustflags,
    Rustc,
    CompileKind,
    Profile,
    /// Profile settings differ and the other unit was built before the reference.
    EarlierProfile,
    /// Profile settings differ because one unit is compiled with the build-override profile
    /// for build scripts or proc macros.
    BuildOverride,
    /// Profile settings differ because one unit is a host unit of a `--target` build. The
    /// values are the target triples, or null for a build without `--target`.
    ForTarget,
    Config,
    Target,
    Path,
    DeclaredFeatures,
    /// Same unit hash in two profile directories.
    Location,
    /// The named dependency was rebuilt in place after one of the units was compiled.
    RebuiltDependency(String),
    /// The named dependency of one unit no longer exists in the build directory.
    RemovedDependency(String),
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
    DevFeatures,
    Rustflags,
    Toolchain,
    Platform,
    Profile,
    EarlierProfile,
    BuildOverride,
    Config,
    Source,
    LeftOver,
    SeparateDirectory,
    RebuiltInPlace,
    DependencyList,
    Unknown,
    /// A build script reruns because the environment differs from what it last saw.
    Environment,
}

impl Cause {
    pub fn key(self) -> &'static str {
        match self {
            Cause::Features => "features",
            Cause::DevFeatures => "dev_features",
            Cause::Rustflags => "rustflags",
            Cause::Toolchain => "toolchain",
            Cause::Platform => "target_platform",
            Cause::Profile => "profile",
            Cause::EarlierProfile => "earlier_profile",
            Cause::BuildOverride => "build_override",
            Cause::Config => "config",
            Cause::Source => "source",
            Cause::LeftOver => "left_over",
            Cause::SeparateDirectory => "separate_directory",
            Cause::RebuiltInPlace => "rebuilt_in_place",
            Cause::DependencyList => "dependency_list",
            Cause::Unknown => "unknown",
            Cause::Environment => "environment",
        }
    }

    /// Rank when one comparison has several causes, the lowest is the primary cause. Causes that
    /// make every other difference follow come first.
    fn rank(self) -> u8 {
        match self {
            Cause::Toolchain => 0,
            Cause::Source => 1,
            Cause::LeftOver => 2,
            Cause::EarlierProfile => 3,
            Cause::RebuiltInPlace => 4,
            Cause::Platform => 5,
            Cause::Rustflags => 6,
            Cause::Features => 7,
            Cause::DevFeatures => 8,
            Cause::BuildOverride => 9,
            Cause::Profile => 10,
            Cause::Config => 11,
            Cause::DependencyList => 12,
            Cause::SeparateDirectory => 13,
            Cause::Unknown => 14,
            Cause::Environment => 15,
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
            Field::DevFeatures => "dev_features".to_owned(),
            Field::Rustflags => "rustflags".to_owned(),
            Field::Rustc => "rustc".to_owned(),
            Field::CompileKind => "compile_kind".to_owned(),
            Field::Profile => "profile".to_owned(),
            Field::EarlierProfile => "earlier_profile".to_owned(),
            Field::BuildOverride => "build_override".to_owned(),
            Field::ForTarget => "for_target".to_owned(),
            Field::Config => "config".to_owned(),
            Field::Target => "target".to_owned(),
            Field::Path => "path".to_owned(),
            Field::DeclaredFeatures => "declared_features".to_owned(),
            Field::Location => "location".to_owned(),
            Field::RebuiltDependency(_) => "rebuilt_dependency".to_owned(),
            Field::RemovedDependency(_) => "removed_dependency".to_owned(),
            Field::Dependencies(_) => "dependencies".to_owned(),
            Field::Other(name) => name.clone(),
            Field::Unknown => "unknown".to_owned(),
        }
    }

    pub fn cause(&self) -> Cause {
        match self {
            Field::Features => Cause::Features,
            Field::DevFeatures => Cause::DevFeatures,
            Field::Rustflags => Cause::Rustflags,
            Field::Rustc => Cause::Toolchain,
            Field::CompileKind | Field::ForTarget => Cause::Platform,
            Field::Profile => Cause::Profile,
            Field::EarlierProfile => Cause::EarlierProfile,
            Field::BuildOverride => Cause::BuildOverride,
            Field::Config => Cause::Config,
            Field::Target | Field::Path | Field::DeclaredFeatures => Cause::Source,
            Field::Location => Cause::SeparateDirectory,
            Field::RebuiltDependency(_) => Cause::RebuiltInPlace,
            Field::RemovedDependency(_) => Cause::LeftOver,
            Field::Dependencies(_) => Cause::DependencyList,
            Field::Other(_) | Field::Unknown => Cause::Unknown,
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
    /// The cause the bytes of the other unit are counted under.
    pub primary: Cause,
}

/// A package compiled more than once in one build directory.
#[derive(Debug, Clone)]
pub struct PackageFinding {
    pub name: String,
    /// Bytes of every unit except the reference of each group.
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
/// build into its profile directory reruns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rerun {
    pub package: String,
    pub location: String,
    pub var: String,
    pub recorded: Option<String>,
    pub current: Option<String>,
}

/// Builds of a package from another source than its newest build, usually an older version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherSource {
    pub package: String,
    pub units: usize,
    pub bytes: u64,
}

/// Result of analyzing one build directory.
#[derive(Debug, Default)]
pub struct Findings {
    /// Sorted by wasted bytes, largest first.
    pub packages: Vec<PackageFinding>,
    pub wasted: u64,
    /// Bytes per mode, such as `build`, `check`, `rust-analyzer directory` or a target triple.
    pub modes: BTreeMap<String, u64>,
    /// Units left out because their fingerprint is unreadable or their artifacts are missing.
    pub incomplete: usize,
    pub incomplete_bytes: u64,
    pub reruns: Vec<Rerun>,
    pub other_sources: Vec<OtherSource>,
    /// Whether any unit belongs to the requested package, true without a package filter.
    pub package_found: bool,
}

/// Units by profile directory and fingerprint number.
struct Resolver<'a> {
    index: HashMap<&'a str, HashMap<u64, usize>>,
}

impl<'a> Resolver<'a> {
    fn new(units: &'a [Unit]) -> Self {
        let mut index: HashMap<&'a str, HashMap<u64, usize>> = HashMap::new();
        for (position, unit) in units.iter().enumerate() {
            if let Some(number) = unit.fingerprint.number {
                index
                    .entry(unit.location.as_str())
                    .or_default()
                    .insert(number, position);
            }
        }
        Resolver { index }
    }

    /// The unit with fingerprint number `number` that a unit in `location` refers to.
    fn resolve(&self, location: &str, number: u64) -> Option<usize> {
        let find = |location: &str| {
            self.index
                .get(location)
                .and_then(|numbers| numbers.get(&number))
                .copied()
        };
        find(location).or_else(|| find(&host_location(location)?))
    }
}

/// Marks build script runs whose build script was compiled by clippy as clippy units, so that
/// they are not compared with the runs of `cargo check` and `cargo build`.
pub fn settle_actions(units: &mut [Unit]) {
    let clippy: Vec<bool> = {
        let resolver = Resolver::new(units);
        units
            .iter()
            .map(|unit| {
                unit.kind() == Kind::BuildScriptRun
                    && unit
                        .fingerprint
                        .deps()
                        .iter()
                        .filter_map(|dep| {
                            dep.number.and_then(|n| resolver.resolve(&unit.location, n))
                        })
                        .any(|dependency| units[dependency].action == Action::Clippy)
            })
            .collect()
    };
    for (unit, clippy) in units.iter_mut().zip(clippy) {
        if clippy {
            unit.action = Action::Clippy;
        }
    }
}

/// Orders units newest first, then larger first. Units without a modification time come last.
fn newest_first(units: &[Unit], a: usize, b: usize) -> std::cmp::Ordering {
    units[b]
        .modified()
        .cmp(&units[a].modified())
        .then_with(|| units[b].bytes.cmp(&units[a].bytes))
        .then_with(|| units[a].location.cmp(&units[b].location))
        .then_with(|| units[a].hash.cmp(&units[b].hash))
}

type GroupKey = (String, String, String, Action);

/// Finds the packages that are compiled more than once and explains each difference.
pub fn analyze(units: &[Unit], scope: &Scope<'_>) -> Findings {
    let mut findings = Findings::default();
    let wanted = scope.package.map(normalize);
    let selected: Vec<usize> = (0..units.len())
        .filter(|&index| match &wanted {
            Some(wanted) => *wanted == normalize(&units[index].package),
            None => true,
        })
        .collect();
    findings.package_found = wanted.is_none() || !selected.is_empty();

    let mut complete = Vec::new();
    for &index in &selected {
        let unit = &units[index];
        if unit.is_complete() {
            complete.push(index);
            *findings.modes.entry(scope.mode_group(unit)).or_default() += unit.bytes;
        } else if unit.bytes > 0 {
            // Empty unit directories that Cargo creates before compiling hold nothing to report.
            findings.incomplete += 1;
            findings.incomplete_bytes += unit.bytes;
        }
    }
    findings.reruns = reruns(units, &complete, scope);

    // Groups by target and directory, then by source.
    let mut groups: BTreeMap<GroupKey, BTreeMap<String, Vec<usize>>> = BTreeMap::new();
    for &index in &complete {
        let unit = &units[index];
        let source = unit
            .fingerprint
            .field("path")
            .map(Value::to_string)
            .unwrap_or_default();
        let key = (
            normalize(&unit.package),
            scope.group_location(&unit.location),
            unit.fingerprint.label.clone(),
            unit.action,
        );
        groups
            .entry(key)
            .or_default()
            .entry(source)
            .or_default()
            .push(index);
    }

    let mut other_sources: BTreeMap<String, OtherSource> = BTreeMap::new();
    let mut differ = Differ::new(units);
    let mut packages: BTreeMap<String, PackageFinding> = BTreeMap::new();
    for ((name, ..), sources) in groups {
        let newest = if sources.len() > 1 {
            sources
                .values()
                .flatten()
                .copied()
                .min_by(|&a, &b| newest_first(units, a, b))
                .map(|index| {
                    units[index]
                        .fingerprint
                        .field("path")
                        .map(Value::to_string)
                        .unwrap_or_default()
                })
        } else {
            None
        };
        if newest.is_some() {
            for (source, members) in &sources {
                if Some(source) == newest.as_ref() {
                    continue;
                }
                let entry = other_sources
                    .entry(name.clone())
                    .or_insert_with(|| OtherSource {
                        package: units[members[0]].package.clone(),
                        units: 0,
                        bytes: 0,
                    });
                entry.units += members.len();
                entry.bytes += members.iter().map(|&index| units[index].bytes).sum::<u64>();
            }
        }
        for (source, mut members) in sources {
            // Builds of an older source are counted in full as left over, so they are not
            // compared with each other and their bytes are not counted a second time.
            let left_over = newest.as_ref().is_some_and(|newest| *newest != source);
            if left_over || members.len() < 2 {
                continue;
            }
            members.sort_by(|&a, &b| newest_first(units, a, b));
            let reference = members[0];
            let mut comparisons = Vec::new();
            for &other in &members[1..] {
                let mut differences = differ.diff(reference, other, 0).as_ref().clone();
                if apart_by_target(&differences, scope) {
                    // A host unit of a build for another platform is kept apart by design.
                    let bytes = units[other].bytes;
                    if let Some(mode) = findings.modes.get_mut(&scope.mode_group(&units[other])) {
                        *mode = mode.saturating_sub(bytes);
                    }
                    let triple = differences
                        .iter()
                        .find_map(|d| d.old.as_str().or(d.new.as_str()).map(str::to_owned))
                        .unwrap_or_default();
                    *findings.modes.entry(triple).or_default() += bytes;
                    continue;
                }
                let older = match (units[other].modified(), units[reference].modified()) {
                    (Some(other), Some(reference)) => other < reference,
                    _ => false,
                };
                if older {
                    for difference in &mut differences {
                        if difference.field == Field::Profile {
                            difference.field = Field::EarlierProfile;
                        }
                    }
                }
                let primary = differences
                    .iter()
                    .map(|d| d.field.cause())
                    .min_by_key(|cause| cause.rank())
                    .unwrap_or(Cause::Unknown);
                let env = env_changes(&units[reference].fingerprint, &units[other].fingerprint);
                comparisons.push(Comparison {
                    reference,
                    other,
                    differences,
                    env,
                    primary,
                });
            }
            if comparisons.is_empty() {
                continue;
            }
            let entry = packages
                .entry(name.clone())
                .or_insert_with(|| PackageFinding {
                    name: units[reference].package.clone(),
                    wasted: 0,
                    variants: Vec::new(),
                    comparisons: Vec::new(),
                    differences: Vec::new(),
                    env: Vec::new(),
                });
            entry.variants.push(reference);
            for comparison in comparisons {
                entry.wasted += units[comparison.other].bytes;
                entry.variants.push(comparison.other);
                entry.comparisons.push(comparison);
            }
        }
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
                .then_with(|| units[a].fingerprint.label.cmp(&units[b].fingerprint.label))
                .then(units[b].bytes.cmp(&units[a].bytes))
                .then(a.cmp(&b))
        });
    }
    findings.packages = packages.into_values().collect();
    findings
        .packages
        .sort_by(|a, b| b.wasted.cmp(&a.wasted).then_with(|| a.name.cmp(&b.name)));
    findings.wasted = findings.packages.iter().map(|finding| finding.wasted).sum();
    findings.other_sources = other_sources.into_values().collect();
    findings
}

/// Whether every difference says that one unit is a host unit of a build for another platform.
fn apart_by_target(differences: &[Difference], scope: &Scope<'_>) -> bool {
    !differences.is_empty()
        && differences.iter().all(|difference| {
            difference.field == Field::ForTarget
                && [&difference.old, &difference.new]
                    .iter()
                    .filter_map(|value| value.as_str())
                    .all(|triple| !scope.is_host(triple))
        })
}

/// Tracked variables of the newest build script run of each package, profile directory and
/// platform whose recorded value differs from the current environment. Runs by another
/// compiler than the newest unit are left out, as the next build replaces them anyway.
fn reruns(units: &[Unit], complete: &[usize], scope: &Scope<'_>) -> Vec<Rerun> {
    let current_rustc = units
        .iter()
        .filter(|unit| unit.is_complete() && unit.fingerprint.field("rustc").is_some())
        .max_by_key(|unit| unit.modified())
        .and_then(|unit| unit.fingerprint.field("rustc"));
    let mut newest: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for &index in complete {
        let unit = &units[index];
        if unit.kind() != Kind::BuildScriptRun || unit.in_analyzer_dir() {
            continue;
        }
        let platform = unit
            .fingerprint
            .field("compile_kind")
            .map(Value::to_string)
            .unwrap_or_default();
        let key = (normalize(&unit.package), unit.location.clone(), platform);
        let entry = newest.entry(key).or_insert(index);
        if newest_first(units, index, *entry).is_lt() {
            *entry = index;
        }
    }
    let toolchains = rustup_toolchains(scope);
    let mut found = Vec::new();
    for index in newest.into_values() {
        let unit = &units[index];
        if current_rustc.is_some() && unit.fingerprint.field("rustc") != current_rustc {
            continue;
        }
        for (var, recorded) in unit.fingerprint.tracked_env() {
            let current = (scope.env)(&var);
            let set_by_rustup = var.starts_with("RUSTUP_") || var == "CARGO_HOME";
            if current == recorded
                || (set_by_rustup && current.is_none())
                || set_by_rustup_proxy(
                    recorded.as_deref(),
                    current.as_deref(),
                    toolchains.as_deref(),
                )
            {
                continue;
            }
            found.push(Rerun {
                package: unit.package.clone(),
                location: unit.location.clone(),
                var,
                recorded,
                current,
            });
        }
    }
    found
}

/// Directory rustup installs toolchains into.
fn rustup_toolchains(scope: &Scope<'_>) -> Option<String> {
    let home = (scope.env)("RUSTUP_HOME").or_else(|| {
        let home = (scope.env)("HOME").or_else(|| (scope.env)("USERPROFILE"))?;
        Some(format!("{home}/.rustup"))
    })?;
    Some(format!(
        "{}/toolchains/",
        home.trim_end_matches(['/', '\\'])
    ))
}

/// Whether `recorded` is a library search path the rustup proxy put in front of `current`,
/// as it does for `DYLD_FALLBACK_LIBRARY_PATH`, `LD_LIBRARY_PATH` or `PATH`.
fn set_by_rustup_proxy(
    recorded: Option<&str>,
    current: Option<&str>,
    toolchains: Option<&str>,
) -> bool {
    let (Some(recorded), Some(toolchains)) = (recorded, toolchains) else {
        return false;
    };
    let normalized = recorded.replace('\\', "/");
    if !normalized.starts_with(toolchains) {
        return false;
    }
    let separator = if cfg!(windows) { ';' } else { ':' };
    let rest = recorded.split_once(separator).map(|(_, rest)| rest);
    current.is_none() || current == rest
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

/// A dependency of a unit and the unit it resolves to.
type Resolved = (Dependency, Option<usize>);

/// Repeats `step` until it reports no change.
fn fixpoint(mut step: impl FnMut() -> bool) {
    while step() {}
}

/// Compares units and remembers the result for every pair.
struct Differ<'a> {
    units: &'a [Unit],
    deps: Vec<Vec<Resolved>>,
    /// Units compiled with the build-override profile, as far as can be told.
    build_override: Vec<bool>,
    /// Target triple of the `--target` build a host unit is compiled for.
    for_target: Vec<Option<String>>,
    /// Units that only tests, benches or examples use.
    dev_only: Vec<bool>,
    memo: HashMap<(usize, usize), Rc<Vec<Difference>>>,
}

impl<'a> Differ<'a> {
    fn new(units: &'a [Unit]) -> Self {
        let resolver = Resolver::new(units);
        let deps: Vec<Vec<Resolved>> = units
            .iter()
            .map(|unit| {
                unit.fingerprint
                    .deps()
                    .into_iter()
                    .map(|dep| {
                        let resolved = dep.number.and_then(|n| resolver.resolve(&unit.location, n));
                        (dep, resolved)
                    })
                    .collect()
            })
            .collect();
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); units.len()];
        for (unit, list) in deps.iter().enumerate() {
            for &(_, resolved) in list {
                if let Some(dependency) = resolved {
                    dependents[dependency].push(unit);
                }
            }
        }

        // A unit is compiled only for build time when every unit that uses it is a build script,
        // is itself compiled only for build time, or is a check, clippy or doc unit, which can
        // only need a full build of a proc macro or of its dependencies.
        let mut build_time = vec![false; units.len()];
        fixpoint(|| {
            let mut changed = false;
            for unit in 0..units.len() {
                if build_time[unit] || dependents[unit].is_empty() {
                    continue;
                }
                let only_build_time = dependents[unit].iter().all(|&dependent| {
                    units[dependent].kind() == Kind::BuildScript
                        || build_time[dependent]
                        || (units[unit].action == Action::Build
                            && matches!(
                                units[dependent].action,
                                Action::Check | Action::Clippy | Action::Doc
                            ))
                });
                if only_build_time {
                    build_time[unit] = true;
                    changed = true;
                }
            }
            changed
        });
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
                let fields = (
                    unit.fingerprint.field("rustc"),
                    unit.fingerprint.field("profile"),
                );
                let same_profile_as_scripts = match fields {
                    (Some(rustc), Some(profile)) => script_profiles.contains(&(
                        unit.location.as_str(),
                        rustc.to_string(),
                        profile.to_string(),
                    )),
                    _ => false,
                };
                unit.kind() != Kind::BuildScript && (build_time[index] || same_profile_as_scripts)
            })
            .collect();

        // A host unit used from a triple directory, directly or through other host units, is
        // compiled for that `--target` build.
        let mut for_target: Vec<Option<String>> = units
            .iter()
            .enumerate()
            .map(|(index, unit)| {
                if triple(&unit.location).is_some() {
                    return None;
                }
                dependents[index]
                    .iter()
                    .find_map(|&dependent| triple(&units[dependent].location).map(str::to_owned))
            })
            .collect();
        fixpoint(|| {
            let mut changed = false;
            for unit in 0..units.len() {
                if for_target[unit].is_some() || triple(&units[unit].location).is_some() {
                    continue;
                }
                let inherited = dependents[unit]
                    .iter()
                    .filter(|&&dependent| units[dependent].location == units[unit].location)
                    .find_map(|&dependent| for_target[dependent].clone());
                if inherited.is_some() {
                    for_target[unit] = inherited;
                    changed = true;
                }
            }
            changed
        });

        let mut dev_only: Vec<bool> = units.iter().map(Unit::is_dev_target).collect();
        fixpoint(|| {
            let mut changed = false;
            for unit in 0..units.len() {
                if dev_only[unit] || dependents[unit].is_empty() {
                    continue;
                }
                if dependents[unit]
                    .iter()
                    .all(|&dependent| dev_only[dependent])
                {
                    dev_only[unit] = true;
                    changed = true;
                }
            }
            changed
        });

        Differ {
            units,
            deps,
            build_override,
            for_target,
            dev_only,
            memo: HashMap::new(),
        }
    }

    /// Compares unit `a` with unit `b`. Another compiler usually comes with another Cargo,
    /// which may hash profiles and configuration differently, and another source changes the
    /// hash of the target definition, so those hashes are left out when the compiler or the
    /// source differs. Another platform changes the profile of every unit, so profile
    /// differences are left out when the platform differs.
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
                let has =
                    |found: &[Difference], field: Field| found.iter().any(|d| d.field == field);
                let compiler = has(&found, Field::Rustc);
                let source = has(&found, Field::Path);
                if compiler || source {
                    found.retain(|d| {
                        !d.field.follows_compiler_or_source()
                            && !(source && d.field == Field::DeclaredFeatures)
                    });
                }
                if has(&found, Field::CompileKind) {
                    found.retain(|d| !matches!(d.field, Field::Profile | Field::BuildOverride));
                }
                let target = (self.for_target[a].clone(), self.for_target[b].clone());
                let proc_macro = first.proc_macro || second.proc_macro;
                let build_override = self.build_override[a] != self.build_override[b];
                for difference in &mut found {
                    if difference.field == Field::Profile {
                        if target.0 != target.1 {
                            difference.field = Field::ForTarget;
                            difference.old = target.0.clone().map_or(Value::Null, Value::from);
                            difference.new = target.1.clone().map_or(Value::Null, Value::from);
                        } else if proc_macro || build_override {
                            difference.field = Field::BuildOverride;
                        }
                    } else if difference.field == Field::Features
                        && self.dev_only[a] != self.dev_only[b]
                    {
                        difference.field = Field::DevFeatures;
                    }
                }
                if found.is_empty() && depth < MAX_DEPTH {
                    found = self.dependency_differences(a, b, depth);
                }
            }
            _ => found.push(Difference::new(
                Field::Unknown,
                Value::Null,
                Value::Null,
                kind,
            )),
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
                found.push(Difference::new(
                    Field::Unknown,
                    Value::Null,
                    Value::Null,
                    kind,
                ));
            }
        }
        let found = Rc::new(deduplicate(found));
        self.memo.insert((a, b), Rc::clone(&found));
        found
    }

    fn dependency_differences(&mut self, a: usize, b: usize, depth: usize) -> Vec<Difference> {
        let kind = self.units[a].kind();
        let by_name = |list: &[Resolved]| {
            let mut map: BTreeMap<String, Vec<Resolved>> = BTreeMap::new();
            for entry in list {
                map.entry(entry.0.name.clone())
                    .or_default()
                    .push(entry.clone());
            }
            map
        };
        let mut old = by_name(&self.deps[a]);
        let mut new = by_name(&self.deps[b]);
        let mut names: Vec<String> = old.keys().chain(new.keys()).cloned().collect();
        names.sort();
        names.dedup();
        let units = self.units;
        let mut found = Vec::new();
        for name in names {
            let mut before = old.remove(&name).unwrap_or_default();
            let mut after = new.remove(&name).unwrap_or_default();
            before.retain(|entry| {
                match after
                    .iter()
                    .position(|other| other.0.number == entry.0.number)
                {
                    Some(position) => {
                        after.remove(position);
                        false
                    }
                    None => true,
                }
            });
            if before.is_empty() && after.is_empty() {
                continue;
            }
            let mut left_over: Vec<Resolved> = Vec::new();
            for entry in before {
                let partner = entry.1.and_then(|left| {
                    let label = &units[left].fingerprint.label;
                    after
                        .iter()
                        .position(|(_, right)| {
                            right.is_some_and(|right| units[right].fingerprint.label == *label)
                        })
                        .map(|position| (left, position))
                });
                match partner {
                    Some((left, position)) => {
                        let right = after.remove(position).1.unwrap_or(left);
                        let step = if name == BUILD_SCRIPT {
                            name.clone()
                        } else {
                            units[left].package.clone()
                        };
                        for difference in self.diff(left, right, depth + 1).iter() {
                            let mut difference = difference.clone();
                            difference.via.insert(0, step.clone());
                            found.push(difference);
                        }
                    }
                    None => left_over.push(entry),
                }
            }
            if left_over.is_empty() && after.is_empty() {
                continue;
            }
            let number = |entries: &[Resolved], unresolved: bool| {
                entries
                    .iter()
                    .find(|entry| !unresolved || entry.1.is_none())
                    .and_then(|entry| entry.0.number)
                    .map_or(Value::Null, Value::from)
            };
            let unresolved = left_over
                .iter()
                .chain(&after)
                .any(|entry| entry.1.is_none());
            let same_package = left_over
                .iter()
                .any(|x| x.0.package.is_some() && after.iter().any(|y| y.0.package == x.0.package));
            let field = if unresolved && same_package {
                Field::RebuiltDependency(name.clone())
            } else if unresolved {
                Field::RemovedDependency(name.clone())
            } else {
                found.push(Difference::new(
                    Field::Dependencies(name.clone()),
                    Value::from(left_over.len()),
                    Value::from(after.len()),
                    kind,
                ));
                continue;
            };
            let only_unresolved = matches!(field, Field::RemovedDependency(_));
            found.push(Difference::new(
                field,
                number(&left_over, only_unresolved),
                number(&after, only_unresolved),
                kind,
            ));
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
            let (x, y) = (
                before.get(name).cloned().flatten(),
                after.get(name).cloned().flatten(),
            );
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
    use std::time::{Duration, SystemTime};

    use serde_json::Value;

    use super::{Cause, Field, Findings, Rerun, Scope, Unit, analyze, settle_actions};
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
    const HOST: &str = "aarch64-apple-darwin";

    pub(crate) fn unit(
        package: &str,
        hash: &str,
        location: &str,
        bytes: u64,
        label: &str,
        json: &str,
        number: &str,
    ) -> Unit {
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

    fn at(mut unit: Unit, seconds: u64) -> Unit {
        unit.fingerprint.modified = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds));
        unit
    }

    pub(crate) fn unset(_: &str) -> Option<String> {
        None
    }

    pub(crate) fn scope<'a>(
        package: Option<&'a str>,
        env: &'a dyn Fn(&str) -> Option<String>,
    ) -> Scope<'a> {
        Scope {
            package,
            host: Some(HOST),
            env,
        }
    }

    fn run(units: &[Unit], package: Option<&str>) -> Findings {
        analyze(units, &scope(package, &unset))
    }

    fn fields(findings: &Findings, package: &str) -> Vec<Field> {
        let finding = findings
            .packages
            .iter()
            .find(|f| f.name == package)
            .unwrap();
        finding
            .differences
            .iter()
            .map(|d| d.field.clone())
            .collect()
    }

    /// Units of the workspace described above with the fingerprint numbers Cargo wrote.
    /// The build script dependencies of `dep` are left out.
    pub(crate) fn workspace() -> Vec<Unit> {
        let mut units = vec![
            unit(
                "dep",
                "615fedeec1e9b43b",
                "debug",
                400,
                "lib-dep",
                DEP_X,
                "003f3dbc351db7fb",
            ),
            unit(
                "dep",
                "48b6a0766b8afa1c",
                "debug",
                300,
                "lib-dep",
                DEP_XY,
                "31deeecf5d4cf80b",
            ),
            unit(
                "dep",
                "b1c563044e0c7f76",
                "debug",
                200,
                "lib-dep",
                DEP_CFG,
                "b281aca9eaaaad2c",
            ),
            unit(
                "a",
                "89ad837227dde72e",
                "debug",
                90,
                "lib-a",
                A_ON_X,
                "1111111111111111",
            ),
            unit(
                "a",
                "dabcafd256170f23",
                "debug",
                80,
                "lib-a",
                A_ON_XY,
                "2222222222222222",
            ),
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
        assert_eq!(
            fields(&findings, "dep"),
            [Field::Features, Field::Rustflags]
        );
        assert_eq!(
            dep.differences[0].new,
            Value::from("[\"default\", \"std\", \"x\", \"y\"]")
        );
        assert_eq!(dep.differences[1].new, serde_json::json!(["--cfg", "foo"]));
        assert_eq!(dep.comparisons.len(), 2);
        assert_eq!(dep.comparisons[0].reference, 0);
        assert_eq!(dep.comparisons[1].primary, Cause::Rustflags);
    }

    #[test]
    fn follows_dependencies_to_the_root_cause() {
        let findings = run(&workspace(), None);
        let a = findings
            .packages
            .iter()
            .find(|finding| finding.name == "a")
            .unwrap();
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
        assert_eq!(
            fields(&findings, "a"),
            [Field::RebuiltDependency("dep".to_owned())]
        );
    }

    #[test]
    fn reports_builds_whose_dependency_was_removed_as_left_over() {
        // The copy of `mid` built against itoa 1.0.10 remains after that itoa build was removed.
        let units = vec![
            unit(
                "itoa",
                "f0b74617a5b8bcb9",
                "debug",
                30,
                "lib-itoa",
                ITOA_NEW,
                "0200000000000000",
            ),
            unit(
                "mid",
                "5555555555555555",
                "debug",
                10,
                "lib-mid",
                r#"{"deps":[[1,"itoa",false,1]]}"#,
                "0300000000000000",
            ),
            unit(
                "mid",
                "6666666666666666",
                "debug",
                10,
                "lib-mid",
                r#"{"deps":[[2,"itoa",false,2]]}"#,
                "0400000000000000",
            ),
        ];
        let findings = run(&units, None);
        assert_eq!(
            fields(&findings, "mid"),
            [Field::RemovedDependency("itoa".to_owned())]
        );
        assert_eq!(findings.packages[0].comparisons[0].primary, Cause::LeftOver);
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
    fn keeps_builds_for_another_platform_apart_and_merges_the_host_triple() {
        let mut units = workspace();
        units[1].location = "wasm32-unknown-unknown/debug".to_owned();
        units[2].location = format!("{HOST}/debug");
        let findings = run(&units, Some("dep"));
        assert_eq!(fields(&findings, "dep"), [Field::Rustflags]);
        assert_eq!(findings.modes.get("wasm32-unknown-unknown"), Some(&300));
        assert_eq!(findings.modes.get("build"), Some(&600));
    }

    #[test]
    fn resolves_dependencies_within_their_own_directory() {
        // The proc macro and its user exist in `debug` and in `rust-analyzer/debug` with the same
        // fingerprint numbers. Only the copy in `debug` is used by a check unit there.
        let mut units = vec![
            unit(
                "m",
                "9cc4abf82aa4e72a",
                "debug",
                50,
                "lib-m",
                M_HOST,
                "0100000000000000",
            ),
            unit(
                "m",
                "209c37753383518c",
                "debug",
                70,
                "lib-m",
                M_MEMBER,
                "0200000000000000",
            ),
            unit(
                "a",
                "3333333333333333",
                "debug",
                10,
                "lib-a",
                r#"{"deps":[[0,"m",false,1]]}"#,
                "0300000000000000",
            ),
            unit(
                "m",
                "9cc4abf82aa4e72a",
                "rust-analyzer/debug",
                50,
                "lib-m",
                M_HOST,
                "0100000000000000",
            ),
            unit(
                "a",
                "4444444444444444",
                "rust-analyzer/debug",
                10,
                "lib-a",
                r#"{"deps":[]}"#,
                "0400000000000000",
            ),
        ];
        units[2].action = Action::Check;
        let findings = run(&units, Some("m"));
        assert_eq!(fields(&findings, "m"), [Field::BuildOverride]);
    }

    #[test]
    fn host_units_of_a_build_for_another_platform_are_kept_apart() {
        // `cargo check` and `cargo check --target wasm32-unknown-unknown` both compile the proc
        // macro `m` for the host, in `debug`, with other profile settings. Its user `a` of the
        // second build refers to it from the triple directory.
        let checked = r#"{"profile":1,"deps":[[0,"m",false,1]]}"#;
        let crossed = r#"{"profile":1,"compile_kind":7,"deps":[[0,"m",false,2]]}"#;
        let mut units = vec![
            unit(
                "m",
                "1111111111111111",
                "debug",
                50,
                "lib-m",
                r#"{"profile":5,"deps":[]}"#,
                "0100000000000000",
            ),
            unit(
                "m",
                "2222222222222222",
                "debug",
                40,
                "lib-m",
                r#"{"profile":6,"deps":[]}"#,
                "0200000000000000",
            ),
            unit(
                "a",
                "3333333333333333",
                "debug",
                10,
                "lib-a",
                checked,
                "0300000000000000",
            ),
            unit(
                "a",
                "4444444444444444",
                "wasm32-unknown-unknown/debug",
                10,
                "lib-a",
                crossed,
                "0400000000000000",
            ),
        ];
        for unit in &mut units[..2] {
            unit.proc_macro = true;
        }
        for unit in &mut units[2..] {
            unit.action = Action::Check;
        }
        let findings = run(&units, None);
        assert!(findings.packages.is_empty(), "{:?}", findings.packages);
        assert_eq!(
            findings.modes.get("wasm32-unknown-unknown"),
            Some(&(40 + 10))
        );

        // With the host triple the second copy is a real duplicate of the platform choice.
        units[3].location = format!("{HOST}/debug");
        let findings = run(&units, None);
        assert_eq!(fields(&findings, "m"), [Field::ForTarget]);
        assert_eq!(fields(&findings, "a"), [Field::CompileKind]);
    }

    #[test]
    fn calls_a_proc_macro_built_for_the_host_build_override() {
        let mut units = vec![
            unit(
                "m",
                "209c37753383518c",
                "debug",
                70,
                "lib-m",
                M_MEMBER,
                "0200000000000000",
            ),
            unit(
                "m",
                "9cc4abf82aa4e72a",
                "debug",
                50,
                "lib-m",
                M_HOST,
                "0100000000000000",
            ),
        ];
        for unit in &mut units {
            unit.proc_macro = true;
        }
        assert_eq!(fields(&run(&units, None), "m"), [Field::BuildOverride]);
    }

    #[test]
    fn recognizes_copies_compiled_only_for_build_scripts() {
        let units = vec![
            unit(
                "d",
                "1111111111111111",
                "debug",
                50,
                "lib-d",
                r#"{"profile":5964164100107276443,"deps":[]}"#,
                "0100000000000000",
            ),
            unit(
                "d",
                "2222222222222222",
                "debug",
                40,
                "lib-d",
                r#"{"profile":5693692933783534177,"deps":[]}"#,
                "0200000000000000",
            ),
            unit(
                "c",
                "3333333333333333",
                "debug",
                10,
                "build-script-build-script-build",
                r#"{"deps":[[0,"d",false,2]]}"#,
                "0300000000000000",
            ),
            unit(
                "c",
                "4444444444444444",
                "debug",
                10,
                "lib-c",
                r#"{"deps":[[0,"d",false,1]]}"#,
                "0400000000000000",
            ),
        ];
        assert_eq!(fields(&run(&units, Some("d")), "d"), [Field::BuildOverride]);
    }

    #[test]
    fn blames_older_copies_on_earlier_profile_settings() {
        let units = vec![
            at(
                unit(
                    "x",
                    "1111111111111111",
                    "debug",
                    10,
                    "lib-x",
                    r#"{"profile":1}"#,
                    "0100000000000000",
                ),
                100,
            ),
            at(
                unit(
                    "x",
                    "2222222222222222",
                    "debug",
                    20,
                    "lib-x",
                    r#"{"profile":2}"#,
                    "0200000000000000",
                ),
                200,
            ),
        ];
        let findings = run(&units, None);
        let x = &findings.packages[0];
        assert_eq!(x.comparisons[0].reference, 1);
        assert_eq!(fields(&findings, "x"), [Field::EarlierProfile]);
        assert_eq!(x.wasted, 10);
    }

    #[test]
    fn tells_features_only_tests_need() {
        let units = vec![
            unit(
                "t",
                "1111111111111111",
                "debug",
                50,
                "lib-t",
                r#"{"features":"[]"}"#,
                "0100000000000000",
            ),
            unit(
                "t",
                "2222222222222222",
                "debug",
                40,
                "lib-t",
                r#"{"features":"[\"test-util\"]"}"#,
                "0200000000000000",
            ),
            unit(
                "app",
                "3333333333333333",
                "debug",
                10,
                "bin-app",
                r#"{"deps":[[0,"t",false,1]]}"#,
                "0300000000000000",
            ),
            unit(
                "app",
                "4444444444444444",
                "debug",
                10,
                "test-bin-app",
                r#"{"deps":[[0,"t",false,2]]}"#,
                "0400000000000000",
            ),
        ];
        assert_eq!(fields(&run(&units, Some("t")), "t"), [Field::DevFeatures]);
    }

    #[test]
    fn a_version_bump_is_a_source_change_only() {
        let newer_profile = ITOA_NEW.replace("9469513639638652478", "1");
        let units = vec![
            unit(
                "itoa",
                "c6eceebde712ab55",
                "debug",
                30,
                "lib-itoa",
                ITOA_OLD,
                "0100000000000000",
            ),
            unit(
                "itoa",
                "f0b74617a5b8bcb9",
                "debug",
                35,
                "lib-itoa",
                &newer_profile,
                "0200000000000000",
            ),
            unit(
                "mid",
                "5555555555555555",
                "debug",
                10,
                "lib-mid",
                r#"{"deps":[[0,"itoa",false,1]]}"#,
                "0300000000000000",
            ),
            unit(
                "mid",
                "6666666666666666",
                "debug",
                10,
                "lib-mid",
                r#"{"deps":[[0,"itoa",false,2]]}"#,
                "0400000000000000",
            ),
        ];
        let findings = run(&units, None);
        assert_eq!(fields(&findings, "mid"), [Field::Path]);
        assert_eq!(findings.packages[0].differences[0].via, ["itoa"]);
        assert_eq!(findings.other_sources.len(), 1);
        assert_eq!(
            (
                findings.other_sources[0].units,
                findings.other_sources[0].bytes
            ),
            (1, 30)
        );
    }

    #[test]
    fn builds_of_an_older_source_are_counted_once_as_left_over() {
        let other_profile = ITOA_OLD.replace("9469513639638652478", "1");
        let newer_profile = ITOA_NEW.replace("9469513639638652478", "1");
        let units = vec![
            at(
                unit(
                    "itoa",
                    "c6eceebde712ab55",
                    "debug",
                    30,
                    "lib-itoa",
                    ITOA_OLD,
                    "0100000000000000",
                ),
                10,
            ),
            at(
                unit(
                    "itoa",
                    "a1a1a1a1a1a1a1a1",
                    "debug",
                    20,
                    "lib-itoa",
                    &other_profile,
                    "0200000000000000",
                ),
                20,
            ),
            at(
                unit(
                    "itoa",
                    "f0b74617a5b8bcb9",
                    "debug",
                    40,
                    "lib-itoa",
                    ITOA_NEW,
                    "0300000000000000",
                ),
                30,
            ),
            at(
                unit(
                    "itoa",
                    "b2b2b2b2b2b2b2b2",
                    "debug",
                    15,
                    "lib-itoa",
                    &newer_profile,
                    "0400000000000000",
                ),
                25,
            ),
        ];
        let findings = run(&units, None);
        assert_eq!(
            findings.wasted, 15,
            "only the older copy of the newest source is reclaimable as a duplicate"
        );
        assert_eq!(
            (
                findings.other_sources[0].units,
                findings.other_sources[0].bytes
            ),
            (2, 50),
            "both builds of the older source are left over, the newer of them included"
        );
    }

    #[test]
    fn an_optional_dependency_alone_changes_the_dependency_list() {
        let units = vec![
            unit(
                "x",
                "0000000000000000",
                "debug",
                10,
                "lib-x",
                r#"{"deps":[]}"#,
                "0700000000000000",
            ),
            unit(
                "a",
                "1111111111111111",
                "debug",
                10,
                "lib-a",
                r#"{"deps":[[0,"x",false,7]]}"#,
                "0100000000000000",
            ),
            unit(
                "a",
                "2222222222222222",
                "debug",
                10,
                "lib-a",
                r#"{"deps":[]}"#,
                "0200000000000000",
            ),
            unit(
                "b",
                "3333333333333333",
                "debug",
                10,
                "lib-b",
                r#"{"features":"[\"x\"]","deps":[[0,"x",false,7]]}"#,
                "0300000000000000",
            ),
            unit(
                "b",
                "4444444444444444",
                "debug",
                10,
                "lib-b",
                r#"{"features":"[]","deps":[]}"#,
                "0400000000000000",
            ),
        ];
        let findings = run(&units, None);
        assert_eq!(
            findings
                .packages
                .iter()
                .find(|f| f.name == "a")
                .unwrap()
                .causes(),
            [Cause::DependencyList]
        );
        assert_eq!(fields(&findings, "b"), [Field::Features]);
    }

    #[test]
    fn reports_build_scripts_the_current_environment_reruns() {
        let units = vec![
            unit(
                "dep",
                "48cea5fa89aa8873",
                "debug",
                10,
                "run-build-script-build-script-build",
                RUN_SET,
                "0101010101010101",
            ),
            unit(
                "dep",
                "48cea5fa89aa8873",
                "rust-analyzer/debug",
                10,
                "run-build-script-build-script-build",
                RUN_UNSET,
                "0101010101010101",
            ),
        ];
        let findings = run(&units, None);
        assert_eq!(
            findings.reruns,
            [Rerun {
                package: "dep".to_owned(),
                location: "debug".to_owned(),
                var: "DEP_MODE".to_owned(),
                recorded: Some("1".to_owned()),
                current: None,
            }]
        );
        assert!(findings.packages.is_empty());
        let same = analyze(&units[..1], &scope(None, &|_: &str| Some("1".to_owned())));
        assert!(same.reruns.is_empty());
    }

    #[test]
    fn checks_only_the_newest_run_by_the_current_compiler() {
        let older_compiler = RUN_SET.replace("13383937098559836816", "5");
        let units = vec![
            at(
                unit(
                    "dep",
                    "1111111111111111",
                    "debug",
                    10,
                    "run-build-script-build-script-build",
                    RUN_SET,
                    "0101010101010101",
                ),
                100,
            ),
            at(
                unit(
                    "dep",
                    "2222222222222222",
                    "debug",
                    10,
                    "run-build-script-build-script-build",
                    RUN_UNSET,
                    "0202020202020202",
                ),
                200,
            ),
            at(
                unit(
                    "old",
                    "3333333333333333",
                    "debug",
                    10,
                    "run-build-script-build-script-build",
                    &older_compiler,
                    "0303030303030303",
                ),
                50,
            ),
        ];
        assert!(run(&units, None).reruns.is_empty());
    }

    #[test]
    fn ignores_library_paths_the_rustup_proxy_adds() {
        let recorded = r#"{"rustc":1,"deps":[],"local":[{"RerunIfEnvChanged":{"var":"DYLD_FALLBACK_LIBRARY_PATH","val":"/h/.rustup/toolchains/stable/lib:/usr/lib"}}]}"#;
        let units = vec![unit(
            "dep",
            "1111111111111111",
            "debug",
            10,
            "run-build-script-build-script-build",
            recorded,
            "0101010101010101",
        )];
        let home = |var: &str| (var == "HOME").then(|| "/h".to_owned());
        assert!(analyze(&units, &scope(None, &home)).reruns.is_empty());
        let other = |var: &str| match var {
            "HOME" => Some("/h".to_owned()),
            _ => Some("/opt/lib".to_owned()),
        };
        assert_eq!(analyze(&units, &scope(None, &other)).reruns.len(), 1);
    }

    #[test]
    fn notes_environment_changes_between_copies_without_blaming_them() {
        let other_script = RUN_SET.replace("6389461414162983365", "5");
        let units = vec![
            unit(
                "dep",
                "1111111111111111",
                "debug",
                10,
                "run-build-script-build-script-build",
                RUN_UNSET,
                "0101010101010101",
            ),
            unit(
                "dep",
                "2222222222222222",
                "debug",
                10,
                "run-build-script-build-script-build",
                &other_script,
                "0202020202020202",
            ),
        ];
        let findings = analyze(&units, &scope(None, &|_: &str| Some("1".to_owned())));
        let dep = &findings.packages[0];
        assert_eq!(dep.env[0].var, "DEP_MODE");
        assert_eq!(
            fields(&findings, "dep"),
            [Field::RebuiltDependency("build_script_build".to_owned())]
        );
    }

    #[test]
    fn leaves_incomplete_units_out_and_counts_them() {
        let mut units = vec![
            unit(
                "x",
                "1111111111111111",
                "debug",
                10,
                "lib-x",
                DEP_X,
                "0101010101010101",
            ),
            unit(
                "x",
                "2222222222222222",
                "debug",
                20,
                "lib-x",
                "{broken",
                "0202020202020202",
            ),
            unit(
                "x",
                "3333333333333333",
                "debug",
                30,
                "lib-x",
                DEP_X,
                "0303030303030303",
            ),
            unit(
                "x",
                "4444444444444444",
                "debug",
                0,
                "lib-x",
                "{broken",
                "0404040404040404",
            ),
        ];
        units[2].action = Action::Unknown;
        let findings = run(&units, None);
        assert!(findings.packages.is_empty());
        assert_eq!((findings.incomplete, findings.incomplete_bytes), (2, 50));
    }

    #[test]
    fn identical_documents_differ_in_an_unknown_way() {
        let mut units = vec![
            unit(
                "x",
                "1111111111111111",
                "debug",
                10,
                "lib-x",
                DEP_X,
                "0101010101010101",
            ),
            unit(
                "x",
                "2222222222222222",
                "debug",
                10,
                "lib-x",
                DEP_X,
                "0202020202020202",
            ),
        ];
        units[0].fingerprint.fields.as_mut().unwrap().remove("deps");
        units[1].fingerprint.fields.as_mut().unwrap().remove("deps");
        assert_eq!(fields(&run(&units, None), "x"), [Field::Unknown]);
    }

    #[test]
    fn reports_unknown_fields_by_name() {
        let newer = DEP_X.replacen('{', r#"{"checksum_kind":"sha256","#, 1);
        let units = vec![
            unit(
                "dep",
                "1111111111111111",
                "debug",
                10,
                "lib-dep",
                DEP_X,
                "0101010101010101",
            ),
            unit(
                "dep",
                "2222222222222222",
                "debug",
                10,
                "lib-dep",
                &newer,
                "0202020202020202",
            ),
        ];
        let findings = run(&units, None);
        let field = Field::Other("checksum_kind".to_owned());
        assert_eq!(fields(&findings, "dep"), [field]);
    }

    #[test]
    fn leaves_out_hashes_that_follow_from_another_compiler() {
        let newer = DEP_X
            .replace("13383937098559836816", "13976775244188850736")
            .replace("9396254390672932401", "1");
        let units = vec![
            unit(
                "dep",
                "1111111111111111",
                "debug",
                10,
                "lib-dep",
                DEP_X,
                "0101010101010101",
            ),
            unit(
                "dep",
                "2222222222222222",
                "debug",
                10,
                "lib-dep",
                &newer,
                "0202020202020202",
            ),
        ];
        assert_eq!(fields(&run(&units, None), "dep"), [Field::Rustc]);
    }

    #[test]
    fn marks_runs_of_clippy_build_scripts() {
        let mut units = vec![
            unit(
                "dep",
                "1111111111111111",
                "debug",
                10,
                "build-script-build-script-build",
                "{}",
                "c5e93fa94dedab58",
            ),
            unit(
                "dep",
                "2222222222222222",
                "wasm32-unknown-unknown/debug",
                10,
                "run-build-script-build-script-build",
                RUN_UNSET,
                "0202020202020202",
            ),
        ];
        units[0].action = Action::Clippy;
        units[1].action = Action::Run;
        settle_actions(&mut units);
        assert_eq!(units[1].action, Action::Clippy);
        assert_eq!(units[1].mode(), "build script run for clippy");
    }
}
