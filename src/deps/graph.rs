//! The resolved dependency graph of a workspace and the questions `descale deps` asks of it.
//!
//! Packages are identified by their Cargo package id, which covers name, version and source,
//! so equal versions from different sources are different packages. Only the nodes of the
//! resolve count, so optional dependencies that no feature enables are absent.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::cfg::TargetCfg;
use super::tree::{Tree, TreePackage};
use crate::error::Error;

/// Source of the crates.io index in Cargo package ids.
const CRATES_IO: [&str; 2] = [
    "registry+https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub id: String,
    pub name: String,
    pub version: String,
    /// `None` for path packages.
    pub source: Option<String>,
    /// Directory that holds the manifest.
    pub root: PathBuf,
    pub proc_macro: bool,
    pub build_script: bool,
    pub member: bool,
    /// Names of the targets, such as a library named differently from the package.
    pub targets: Vec<String>,
}

impl Package {
    /// Short description of a source other than crates.io, such as `git` or `path`.
    pub fn source_label(&self) -> Option<&'static str> {
        match self.source.as_deref() {
            None => Some("path"),
            Some(source) if CRATES_IO.contains(&source) => None,
            Some(source) if source.starts_with("git+") => Some("git"),
            Some(_) => Some("registry"),
        }
    }
}

/// The ways one package depends on another.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Kinds {
    pub normal: bool,
    pub build: bool,
    pub dev: bool,
    /// A normal or build dependency of a package that is not a workspace member and that
    /// `cargo tree` prints only with dev dependencies. Cargo builds it only for tests, for
    /// instance because the package itself is a dev dependency, so it is not followed without
    /// dev dependencies. `normal` and `build` still say what kind of dependency it is.
    pub test_only: bool,
}

impl Kinds {
    fn follows(self, with_dev: bool) -> bool {
        if self.test_only {
            return with_dev;
        }
        self.normal || self.build || (with_dev && self.dev)
    }
}

/// Sets `normal` and `build` on `kinds` as the manifest declares the edge. An edge without
/// a declaration is a normal dependency.
fn declare(kinds: &mut Kinds, declared: Option<&Kinds>) {
    match declared {
        Some(found) if found.build && !found.normal => kinds.build = true,
        Some(found) if found.build => {
            kinds.build = true;
            kinds.normal = true;
        }
        _ => kinds.normal = true,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Edge {
    pub to: usize,
    pub kinds: Kinds,
}

#[derive(Debug)]
pub struct Graph {
    pub packages: Vec<Package>,
    /// Outgoing edges of each package, sorted by name and version of the dependency.
    pub edges: Vec<Vec<Edge>>,
    /// Workspace members sorted by name.
    pub members: Vec<usize>,
    /// Number of distinct feature sets each package is compiled with, 0 when unknown.
    pub feature_sets: Vec<usize>,
}

/// A crate name that resolves to several packages.
#[derive(Debug)]
pub struct Duplicate {
    pub name: String,
    /// Sorted from the oldest to the newest version.
    pub versions: Vec<DuplicateVersion>,
}

#[derive(Debug)]
pub struct DuplicateVersion {
    pub package: usize,
    /// Shortest chain of dependencies from a workspace member to the package.
    pub path: Vec<usize>,
    /// Packages that depend on this one directly.
    pub dependents: Vec<usize>,
    /// Only reachable through dev dependencies.
    pub dev_only: bool,
    pub cause: Cause,
}

/// Why an older version is in the graph and who could remove it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// The newest version of the crate, nothing to fix.
    Newest,
    /// Every dependent is a workspace member or a direct dependency of one. Raising the
    /// requirement in `members` and upgrading `dependencies` can remove this version.
    Fixable {
        members: Vec<usize>,
        dependencies: Vec<usize>,
    },
    /// Dependents in `through` sit deeper in the tree, or are another version of the crate
    /// that re-exports this one, so no change to the workspace removes this version.
    Deeper { through: Vec<usize> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DepKind {
    Normal,
    Build,
    Dev,
}

impl DepKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Build => "build",
            Self::Dev => "dev",
        }
    }
}

/// What one direct dependency of the workspace brings into the graph.
#[derive(Debug)]
pub struct Weight {
    pub package: usize,
    pub kind: DepKind,
    /// Workspace members that depend on it directly.
    pub members: Vec<usize>,
    /// The dependency and everything it depends on, without workspace members.
    pub transitive: Vec<usize>,
    /// The part of `transitive` that leaves the graph when the dependency is removed.
    pub exclusive: Vec<usize>,
}

fn malformed(what: &str) -> Error {
    Error::Cargo(format!("unexpected cargo metadata output: {what}"))
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, Error> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| malformed(&format!("missing `{key}`")))
}

impl Graph {
    /// Builds the graph from the output of `cargo metadata` without `--no-deps`. With
    /// `platform`, dependencies whose platform condition does not hold are left out.
    pub fn parse(metadata: &Value, platform: Option<&TargetCfg>) -> Result<Self, Error> {
        let listed = metadata
            .get("packages")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("missing `packages`"))?;
        let Listing {
            mut packages,
            index,
            mut members,
            ..
        } = Listing::read(metadata)?;
        for &member in &members {
            packages[member].member = true;
        }
        let order = |a: &usize, b: &usize| by_name_and_version(&packages[*a], &packages[*b]);
        members.sort_by(order);
        members.dedup();

        let nodes = metadata
            .get("resolve")
            .and_then(|resolve| resolve.get("nodes"))
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("no resolved dependency graph"))?;
        let mut edges = vec![Vec::new(); packages.len()];
        for node in nodes {
            let Some(&from) = index.get(text(node, "id")?) else {
                continue;
            };
            let enabled: Option<HashSet<&str>> = node
                .get("features")
                .and_then(Value::as_array)
                .map(|features| features.iter().filter_map(Value::as_str).collect());
            let mut merged: BTreeMap<usize, Kinds> = BTreeMap::new();
            for dep in node
                .get("deps")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(&to) = dep
                    .get("pkg")
                    .and_then(Value::as_str)
                    .and_then(|id| index.get(id))
                else {
                    continue;
                };
                let extern_name = dep.get("name").and_then(Value::as_str).unwrap_or_default();
                let declared: Vec<(Option<&str>, Option<&str>)> =
                    match dep.get("dep_kinds").and_then(Value::as_array) {
                        Some(listed) if !listed.is_empty() => listed
                            .iter()
                            .map(|kind| {
                                (
                                    kind.get("kind").and_then(Value::as_str),
                                    kind.get("target").and_then(Value::as_str),
                                )
                            })
                            .collect(),
                        _ => vec![(None, None)],
                    };
                for (kind, target) in declared {
                    if let (Some(platform), Some(target)) = (platform, target) {
                        if !platform.matches(target) {
                            continue;
                        }
                    }
                    if let Some(enabled) = &enabled {
                        let declaration = Declaration {
                            name: &packages[to].name,
                            extern_name,
                            kind,
                            target,
                        };
                        if !declaration.active(&listed[from], enabled) {
                            continue;
                        }
                    }
                    let kinds = merged.entry(to).or_default();
                    match kind {
                        Some("dev") => kinds.dev = true,
                        Some("build") => kinds.build = true,
                        _ => kinds.normal = true,
                    }
                }
            }
            let member = packages[from].member;
            let mut list: Vec<Edge> = merged
                .into_iter()
                .map(|(to, mut kinds)| {
                    // Cargo builds dev dependencies of workspace members only.
                    kinds.dev &= member;
                    Edge { to, kinds }
                })
                .filter(|edge| edge.kinds.follows(true))
                .collect();
            list.sort_by(|a, b| order(&a.to, &b.to));
            edges[from] = list;
        }
        let feature_sets = vec![0; packages.len()];
        Ok(Self {
            packages,
            edges,
            members,
            feature_sets,
        })
    }

    /// Builds the graph from two runs of `cargo tree --workspace --prefix depth`, one with
    /// `-e normal,build` and one with `-e normal,build,dev`. Edges that only the second run
    /// prints count as dev edges. With `metadata`, packages get their ids, directories,
    /// targets and sources from it, and edges learn whether they are build dependencies.
    pub fn from_trees(build: &Tree, test: &Tree, metadata: Option<&Value>) -> Result<Self, Error> {
        let listing = metadata.map(Listing::read).transpose()?;
        let mut packages: Vec<Package> = Vec::new();
        let mut index: HashMap<&TreePackage, usize> = HashMap::new();
        for tree in [build, test] {
            for (position, named) in tree.packages.iter().enumerate() {
                if index.contains_key(named) {
                    continue;
                }
                let mut package = match &listing {
                    Some(listing) => listing
                        .find(named)
                        .map(|found| listing.packages[found].clone()),
                    None => None,
                }
                .unwrap_or_else(|| package_from_tree(named));
                package.proc_macro |= tree.proc_macros.contains(&position);
                index.insert(named, packages.len());
                packages.push(package);
            }
        }
        let at = |tree: &Tree, position: usize| index[&tree.packages[position]];
        let mut members: Vec<usize> = build.roots.iter().map(|&root| at(build, root)).collect();
        for &member in &members {
            packages[member].member = true;
        }
        let ids: HashMap<&str, usize> = packages
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id.as_str(), i))
            .collect();
        let declared = listing
            .as_ref()
            .map(|listing| listing.declared_kinds(&ids))
            .unwrap_or_default();

        let mut merged: Vec<BTreeMap<usize, Kinds>> = vec![BTreeMap::new(); packages.len()];
        for &(from, to) in &build.edges {
            let (from, to) = (at(build, from), at(build, to));
            declare(
                merged[from].entry(to).or_default(),
                declared.get(&(from, to)),
            );
        }
        for &(from, to) in &test.edges {
            let (from, to) = (at(test, from), at(test, to));
            let kinds = merged[from].entry(to).or_default();
            if kinds.normal || kinds.build {
                continue;
            }
            if packages[from].member {
                kinds.dev = true;
            } else {
                // Dev dependencies of other packages are never built, so this is a normal or
                // build dependency that only a build with dev dependencies has.
                declare(kinds, declared.get(&(from, to)));
                kinds.test_only = true;
            }
        }
        let order = |a: &usize, b: &usize| by_name_and_version(&packages[*a], &packages[*b]);
        members.sort_by(order);
        members.dedup();
        let edges = merged
            .into_iter()
            .map(|targets| {
                let mut list: Vec<Edge> = targets
                    .into_iter()
                    .map(|(to, kinds)| Edge { to, kinds })
                    .collect();
                list.sort_by(|a, b| order(&a.to, &b.to));
                list
            })
            .collect();
        let mut feature_sets = vec![0; packages.len()];
        for (position, features) in test.features.iter().enumerate() {
            feature_sets[at(test, position)] = features.len();
        }
        Ok(Self {
            packages,
            edges,
            members,
            feature_sets,
        })
    }

    /// Crates that must be compiled before the build script or proc macro of `package` can run:
    /// the build dependencies with their dependencies, and for a proc macro its dependencies.
    /// `with_dev` follows the edges that only a build with dev dependencies has, which a package
    /// that only tests need requires.
    pub fn compile_time_dependencies(&self, package: usize, with_dev: bool) -> Vec<usize> {
        let mut roots: Vec<usize> = self.edges[package]
            .iter()
            .filter(|edge| edge.kinds.build && edge.kinds.follows(with_dev))
            .map(|edge| edge.to)
            .collect();
        if self.packages[package].proc_macro {
            roots.extend(
                self.edges[package]
                    .iter()
                    .filter(|edge| edge.kinds.normal && edge.kinds.follows(with_dev))
                    .map(|edge| edge.to),
            );
        }
        if roots.is_empty() {
            return Vec::new();
        }
        let seen = self.reach(&roots, with_dev, None);
        (0..seen.len())
            .filter(|&index| seen[index] && index != package)
            .collect()
    }

    /// Packages that build scripts and proc macros need, with the proc macros themselves.
    /// A cross build compiles them for the host.
    pub fn host_packages(&self) -> BTreeSet<usize> {
        let built = self.reachable(false);
        let mut host = BTreeSet::new();
        for package in 0..self.packages.len() {
            let builds = self.edges[package].iter().any(|edge| edge.kinds.build);
            if self.packages[package].proc_macro {
                host.insert(package);
            }
            if builds || self.packages[package].proc_macro {
                host.extend(self.compile_time_dependencies(package, !built[package]));
            }
        }
        host
    }

    /// Marks the packages reachable from `roots`. Edges from a member to `cut` are not followed.
    fn reach(&self, roots: &[usize], with_dev: bool, cut: Option<usize>) -> Vec<bool> {
        let mut seen = vec![false; self.packages.len()];
        let mut stack: Vec<usize> = roots.to_vec();
        for &root in roots {
            seen[root] = true;
        }
        while let Some(from) = stack.pop() {
            for edge in &self.edges[from] {
                if seen[edge.to] || !edge.kinds.follows(with_dev) {
                    continue;
                }
                if cut == Some(edge.to) && self.packages[from].member {
                    continue;
                }
                seen[edge.to] = true;
                stack.push(edge.to);
            }
        }
        seen
    }

    /// Packages reachable from the workspace members, members included.
    pub fn reachable(&self, with_dev: bool) -> Vec<bool> {
        self.reach(&self.members, with_dev, None)
    }

    /// Parent of each package on a shortest path from a workspace member. Paths without dev
    /// dependencies are preferred, packages only reachable through dev dependencies come second.
    /// Ties go to the member and the dependency that come first by name.
    fn shortest_parents(&self) -> Vec<Option<usize>> {
        let mut parent = vec![None; self.packages.len()];
        let mut seen = vec![false; self.packages.len()];
        for &member in &self.members {
            seen[member] = true;
        }
        for with_dev in [false, true] {
            let mut queue: VecDeque<usize> = self.members.iter().copied().collect();
            while let Some(from) = queue.pop_front() {
                for edge in &self.edges[from] {
                    if !seen[edge.to] && edge.kinds.follows(with_dev) {
                        seen[edge.to] = true;
                        parent[edge.to] = Some(from);
                        queue.push_back(edge.to);
                    }
                }
            }
        }
        parent
    }

    /// Crate names that resolve to more than one package among the packages the workspace uses,
    /// dev dependencies included. Sorted by name.
    pub fn duplicates(&self) -> Vec<Duplicate> {
        let reachable = self.reachable(true);
        let built = self.reachable(false);
        let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (index, package) in self.packages.iter().enumerate() {
            if reachable[index] {
                by_name
                    .entry(package.name.as_str())
                    .or_default()
                    .push(index);
            }
        }
        by_name.retain(|_, packages| packages.len() > 1);
        if by_name.is_empty() {
            return Vec::new();
        }

        let mut dependents = vec![Vec::new(); self.packages.len()];
        for (from, edges) in self.edges.iter().enumerate() {
            if reachable[from] {
                for edge in edges {
                    dependents[edge.to].push(from);
                }
            }
        }
        let mut direct = vec![false; self.packages.len()];
        for &member in &self.members {
            for edge in &self.edges[member] {
                direct[edge.to] = true;
            }
        }
        let parents = self.shortest_parents();

        by_name
            .into_iter()
            .map(|(name, mut indices)| {
                indices.sort_by(|a, b| by_name_and_version(&self.packages[*a], &self.packages[*b]));
                let newest = &self.packages[*indices.last().unwrap_or(&0)].version;
                let versions = indices
                    .iter()
                    .map(|&package| {
                        let mut who = dependents[package].clone();
                        who.sort_by(|a, b| {
                            by_name_and_version(&self.packages[*a], &self.packages[*b])
                        });
                        who.dedup();
                        let reachable_by_workspace =
                            |from: usize| self.packages[from].member || direct[from];
                        let through: Vec<usize> = who
                            .iter()
                            .copied()
                            .filter(|&from| {
                                !reachable_by_workspace(from) || self.packages[from].name == name
                            })
                            .collect();
                        let cause = if compare_versions(&self.packages[package].version, newest)
                            == Ordering::Equal
                        {
                            Cause::Newest
                        } else if who.iter().all(|&from| reachable_by_workspace(from)) {
                            // A dependent with the same name re-exports another version of itself.
                            let (members, dependencies): (Vec<usize>, Vec<usize>) = who
                                .iter()
                                .copied()
                                .filter(|&from| self.packages[from].name != name)
                                .partition(|&from| self.packages[from].member);
                            if members.is_empty() && dependencies.is_empty() {
                                Cause::Deeper { through }
                            } else {
                                Cause::Fixable {
                                    members,
                                    dependencies,
                                }
                            }
                        } else {
                            Cause::Deeper { through }
                        };
                        DuplicateVersion {
                            package,
                            path: path_to(&parents, package),
                            dependents: who,
                            dev_only: !built[package],
                            cause,
                        }
                    })
                    .collect();
                Duplicate {
                    name: name.to_owned(),
                    versions,
                }
            })
            .collect()
    }

    /// The weight of every direct dependency of the workspace members.
    ///
    /// Normal and build dependencies are measured on the graph without dev dependencies.
    /// A dependency that members only use as a dev dependency is measured on the graph with them.
    pub fn weights(&self) -> Vec<Weight> {
        let mut direct: BTreeMap<usize, (Kinds, Vec<usize>)> = BTreeMap::new();
        for &member in &self.members {
            for edge in &self.edges[member] {
                if self.packages[edge.to].member {
                    continue;
                }
                let entry = direct.entry(edge.to).or_default();
                entry.0.normal |= edge.kinds.normal;
                entry.0.build |= edge.kinds.build;
                entry.0.dev |= edge.kinds.dev;
                entry.1.push(member);
            }
        }
        let without_dev = self.reachable(false);
        let with_dev = self.reachable(true);
        direct
            .into_iter()
            .map(|(package, (kinds, members))| {
                let kind = if kinds.normal {
                    DepKind::Normal
                } else if kinds.build {
                    DepKind::Build
                } else {
                    DepKind::Dev
                };
                let dev = kind == DepKind::Dev;
                let base = if dev { &with_dev } else { &without_dev };
                let from_it = self.reach(&[package], dev, None);
                let remaining = self.reach(&self.members, dev, Some(package));
                let keep = |index: &usize| !self.packages[*index].member;
                Weight {
                    package,
                    kind,
                    members,
                    transitive: (0..from_it.len())
                        .filter(|&i| from_it[i])
                        .filter(keep)
                        .collect(),
                    exclusive: (0..base.len())
                        .filter(|&i| base[i] && !remaining[i])
                        .filter(keep)
                        .collect(),
                }
            })
            .collect()
    }
}

/// The packages of `cargo metadata` output.
struct Listing {
    packages: Vec<Package>,
    index: HashMap<String, usize>,
    members: Vec<usize>,
    /// Raw `resolve.nodes` entries.
    nodes: Vec<Value>,
}

impl Listing {
    fn read(metadata: &Value) -> Result<Self, Error> {
        let listed = metadata
            .get("packages")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("missing `packages`"))?;
        let mut packages = Vec::with_capacity(listed.len());
        let mut index = HashMap::new();
        for package in listed {
            let id = text(package, "id")?.to_owned();
            let manifest = PathBuf::from(text(package, "manifest_path")?);
            let kinds: Vec<&str> = package
                .get("targets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|target| target.get("kind").and_then(Value::as_array))
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let targets = package
                .get("targets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|target| {
                    target
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            index.insert(id.clone(), packages.len());
            packages.push(Package {
                targets,
                name: text(package, "name")?.to_owned(),
                version: text(package, "version")?.to_owned(),
                source: package
                    .get("source")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                root: manifest.parent().map(PathBuf::from).unwrap_or_default(),
                proc_macro: kinds.contains(&"proc-macro"),
                build_script: kinds.contains(&"custom-build"),
                member: false,
                id,
            });
        }
        let members = metadata
            .get("workspace_members")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("missing `workspace_members`"))?
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|id| index.get(id).copied())
            .collect();
        let nodes = metadata
            .get("resolve")
            .and_then(|resolve| resolve.get("nodes"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(Self {
            packages,
            index,
            members,
            nodes,
        })
    }

    /// The package that `cargo tree` prints as `named`.
    fn find(&self, named: &TreePackage) -> Option<usize> {
        let candidates: Vec<usize> = (0..self.packages.len())
            .filter(|&i| {
                self.packages[i].name == named.name && self.packages[i].version == named.version
            })
            .collect();
        if candidates.len() <= 1 {
            return candidates.first().copied();
        }
        let source = named.source.as_str();
        let matches = |package: &Package| match (&package.source, source) {
            (Some(own), "") => CRATES_IO.contains(&own.as_str()),
            (None, path) => plain_path(&package.root) == plain_path(Path::new(path)),
            (Some(own), text) => {
                let bare = own.split_once('+').map_or(own.as_str(), |(_, rest)| rest);
                !text.is_empty()
                    && (bare.starts_with(text) || text.starts_with(bare) || own.contains(text))
            }
        };
        candidates
            .iter()
            .copied()
            .find(|&i| matches(&self.packages[i]))
            .or_else(|| candidates.first().copied())
    }

    /// Normal and build kinds of every resolved edge, keyed by graph indices found through `ids`.
    fn declared_kinds(&self, ids: &HashMap<&str, usize>) -> HashMap<(usize, usize), Kinds> {
        let mut found = HashMap::new();
        for node in &self.nodes {
            let Some(&from) = node
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| ids.get(id))
            else {
                continue;
            };
            for dep in node
                .get("deps")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(&to) = dep
                    .get("pkg")
                    .and_then(Value::as_str)
                    .and_then(|id| ids.get(id))
                else {
                    continue;
                };
                let kinds: &mut Kinds = found.entry((from, to)).or_default();
                for kind in dep
                    .get("dep_kinds")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    match kind.get("kind").and_then(Value::as_str) {
                        Some("build") => kinds.build = true,
                        Some("dev") => kinds.dev = true,
                        _ => kinds.normal = true,
                    }
                }
            }
        }
        found
    }
}

/// A package known only from `cargo tree` output.
fn package_from_tree(named: &TreePackage) -> Package {
    let text = named.source.as_str();
    let is_path = Path::new(text).is_absolute() || text.starts_with('/');
    let source = if text.is_empty() {
        Some(CRATES_IO[0].to_owned())
    } else if is_path {
        None
    } else if text.contains("://") && !text.starts_with("registry") {
        Some(format!("git+{text}"))
    } else {
        Some(format!("registry+{text}"))
    };
    Package {
        id: format!("{}@{} {}", named.name, named.version, named.source),
        name: named.name.clone(),
        version: named.version.clone(),
        source,
        root: if is_path {
            PathBuf::from(text)
        } else {
            PathBuf::new()
        },
        proc_macro: false,
        build_script: false,
        member: false,
        targets: Vec::new(),
    }
}

/// `path` without the `\\?\` prefix that canonical paths carry on Windows.
pub fn plain_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => PathBuf::from(format!(r"\\{rest}")),
        None => text
            .strip_prefix(r"\\?\")
            .map_or_else(|| path.to_path_buf(), PathBuf::from),
    }
}

/// One way a package depends on another, as listed in the resolve.
struct Declaration<'a> {
    /// Package name of the dependency.
    name: &'a str,
    /// Name the depending package uses for it, after a rename.
    extern_name: &'a str,
    /// `None` for normal dependencies, otherwise `build` or `dev`.
    kind: Option<&'a str>,
    /// Platform condition, `None` for every platform.
    target: Option<&'a str>,
}

impl Declaration<'_> {
    /// Whether the manifest entries behind this dependency are active with the `enabled`
    /// features of the depending package.
    ///
    /// The resolve of `cargo metadata` also lists optional dependencies that only a weak
    /// feature such as `dep?/std` mentions. Those are not built, so an optional dependency
    /// counts only when an enabled feature is named after it, refers to it as `dep:name` or
    /// enables one of its features as `name/feature`. Entries that the manifest does not list
    /// are active.
    fn active(&self, manifest: &Value, enabled: &HashSet<&str>) -> bool {
        let normalize = |text: &str| text.replace('-', "_");
        let mut keys = Vec::new();
        for dep in manifest
            .get("dependencies")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let field = |key: &str| dep.get(key).and_then(Value::as_str);
            if field("name") != Some(self.name)
                || field("kind") != self.kind
                || field("target") != self.target
            {
                continue;
            }
            let rename = field("rename");
            if rename.is_some_and(|rename| normalize(rename) != normalize(self.extern_name)) {
                continue;
            }
            if dep.get("optional").and_then(Value::as_bool) != Some(true) {
                return true;
            }
            keys.push(rename.unwrap_or(self.name));
        }
        if keys.is_empty() {
            return true;
        }
        let features = manifest.get("features");
        keys.iter().any(|key| {
            let strong = format!("{key}/");
            let explicit = format!("dep:{key}");
            enabled.contains(key)
                || enabled.iter().any(|feature| {
                    features
                        .and_then(|features| features.get(*feature))
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .any(|value| value == explicit || value.starts_with(&strong))
                })
        })
    }
}

fn path_to(parents: &[Option<usize>], package: usize) -> Vec<usize> {
    let mut path = vec![package];
    let mut current = package;
    while let Some(parent) = parents[current] {
        if path.contains(&parent) {
            break;
        }
        path.push(parent);
        current = parent;
    }
    path.reverse();
    path
}

fn by_name_and_version(a: &Package, b: &Package) -> Ordering {
    a.name
        .cmp(&b.name)
        .then_with(|| compare_versions(&a.version, &b.version))
        .then_with(|| a.id.cmp(&b.id))
}

/// Orders semantic versions. Build metadata is ignored.
///
/// shortcut: pre-release identifiers compare as plain text, upgrade when numeric pre-release
/// parts such as `alpha.10` and `alpha.9` need exact ordering.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    fn split(version: &str) -> ([u64; 3], Option<&str>) {
        let version = version.split('+').next().unwrap_or(version);
        let (core, pre) = match version.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (version, None),
        };
        let mut numbers = [0; 3];
        for (slot, part) in numbers.iter_mut().zip(core.split('.')) {
            *slot = part.parse().unwrap_or(0);
        }
        (numbers, pre)
    }
    let (a_core, a_pre) = split(a);
    let (b_core, b_pre) = split(b);
    a_core.cmp(&b_core).then_with(|| match (a_pre, b_pre) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => a.cmp(b),
    })
}

#[cfg(test)]
pub mod tests {
    use std::cmp::Ordering;

    use serde_json::{Value, json};

    use super::{Cause, DepKind, Graph, compare_versions};
    use crate::deps::cfg::TargetCfg;

    /// A package of synthetic metadata: `(name, version, source)`, with `None` as a path source.
    pub type Spec<'a> = (&'a str, &'a str, Option<&'a str>);

    pub fn id(name: &str, version: &str) -> String {
        format!("registry+https://github.com/rust-lang/crates.io-index#{name}@{version}")
    }

    /// Synthetic `cargo metadata` output. `deps` lists `(from, to, kind)` by package id where
    /// kind is `normal`, `build` or `dev`. Package ids are built with [`id`] unless the source is a path.
    pub fn metadata(packages: &[Spec<'_>], members: &[&str], deps: &[(&str, &str, &str)]) -> Value {
        let package_id = |name: &str, version: &str, source: Option<&str>| match source {
            Some(_) => id(name, version),
            None => format!("path+file:///work/{name}#{version}"),
        };
        let listed: Vec<Value> = packages
            .iter()
            .map(|&(name, version, source)| {
                let kind = match name {
                    name if name.ends_with("derive") || name.ends_with("macros") => {
                        json!(["proc-macro"])
                    }
                    _ => json!(["lib"]),
                };
                let mut targets = vec![json!({"name": name, "kind": kind})];
                if name.starts_with("sys") {
                    targets.push(json!({"name": "build-script-build", "kind": ["custom-build"]}));
                }
                json!({
                    "id": package_id(name, version, source),
                    "name": name,
                    "version": version,
                    "source": source,
                    "manifest_path": format!("/src/{name}-{version}/Cargo.toml"),
                    "targets": targets,
                })
            })
            .collect();
        let find = |key: &str| -> String {
            let (name, version) = key.split_once('@').unwrap_or((key, ""));
            let &(name, version, source) = packages
                .iter()
                .find(|p| p.0 == name && (version.is_empty() || p.1 == version))
                .unwrap();
            package_id(name, version, source)
        };
        let nodes: Vec<Value> = packages
            .iter()
            .map(|&(name, version, _)| {
                let key = format!("{name}@{version}");
                let edges: Vec<Value> = deps
                    .iter()
                    .filter(|(from, _, _)| find(from) == find(&key))
                    .map(|(_, to, kind)| {
                        let kind = match *kind {
                            "normal" => Value::Null,
                            other => json!(other),
                        };
                        json!({"name": to, "pkg": find(to), "dep_kinds": [{"kind": kind, "target": null}]})
                    })
                    .collect();
                json!({"id": find(&key), "deps": edges})
            })
            .collect();
        json!({
            "packages": listed,
            "workspace_members": members.iter().map(|m| find(m)).collect::<Vec<_>>(),
            "resolve": {"nodes": nodes, "root": null},
            "target_directory": "/work/target",
            "version": 1,
        })
    }

    const CRATES: Option<&str> = Some("registry+https://github.com/rust-lang/crates.io-index");

    fn names(graph: &Graph, indices: &[usize]) -> Vec<String> {
        indices
            .iter()
            .map(|&index| {
                let package = &graph.packages[index];
                format!("{} {}", package.name, package.version)
            })
            .collect()
    }

    /// `app` uses `web` and `old-macros`. `web` pulls `hash 0.15` through `map`, `old-macros`
    /// pulls `syn 1` while `serde_derive` pulls `syn 2`. `tests-util` is a dev dependency.
    fn sample() -> Graph {
        let packages: [Spec<'_>; 10] = [
            ("app", "0.1.0", None),
            ("web", "1.0.0", CRATES),
            ("map", "2.0.0", CRATES),
            ("hash", "0.14.0", CRATES),
            ("hash", "0.15.0", CRATES),
            ("old-macros", "0.3.0", CRATES),
            ("syn", "1.0.109", CRATES),
            ("syn", "2.0.100", CRATES),
            ("serde_derive", "1.0.0", CRATES),
            ("tests-util", "1.0.0", CRATES),
        ];
        let deps = [
            ("app", "web", "normal"),
            ("app", "old-macros", "normal"),
            ("app", "serde_derive", "normal"),
            ("app", "hash@0.14.0", "normal"),
            ("app", "tests-util", "dev"),
            ("web", "map", "normal"),
            ("map", "hash@0.15.0", "normal"),
            ("old-macros", "syn@1.0.109", "normal"),
            ("serde_derive", "syn@2.0.100", "normal"),
            ("tests-util", "syn@2.0.100", "normal"),
            ("tests-util", "map", "normal"),
        ];
        Graph::parse(&metadata(&packages, &["app"], &deps), None).unwrap()
    }

    #[test]
    fn rebuilds_the_graph_from_cargo_tree_output() {
        use crate::deps::tree::Tree;
        let build = "\
0app v0.1.0 (/work/app)|default
1compat v2.0.0|std
2compat v1.0.0|
1fast v1.0.0|
";
        let test = "\
0app v0.1.0 (/work/app)|default
1compat v2.0.0|std
2compat v1.0.0|
1fast v1.0.0|
1bench v1.0.0|
2fast v1.0.0|simd
";
        let graph = Graph::from_trees(&Tree::parse(build), &Tree::parse(test), None).unwrap();
        let find = |name: &str, version: &str| {
            graph
                .packages
                .iter()
                .position(|p| p.name == name && p.version == version)
                .unwrap()
        };
        let weights = graph.weights();
        let bench = weights
            .iter()
            .find(|w| w.package == find("bench", "1.0.0"))
            .unwrap();
        assert_eq!(bench.kind, DepKind::Dev);
        assert_eq!(
            bench.exclusive,
            [find("bench", "1.0.0")],
            "fast is a normal dependency too"
        );
        assert_eq!(graph.feature_sets[find("fast", "1.0.0")], 2);

        let duplicates = graph.duplicates();
        assert_eq!(duplicates.len(), 1);
        let old = duplicates[0]
            .versions
            .iter()
            .find(|v| v.package == find("compat", "1.0.0"))
            .unwrap();
        // compat 2.0.0 depends on compat 1.0.0 to re-export it, so upgrading compat is no fix.
        assert!(matches!(old.cause, Cause::Deeper { .. }), "{:?}", old.cause);
    }

    #[test]
    fn a_proc_macro_that_only_tests_use_still_needs_its_own_dependencies() {
        use crate::deps::tree::Tree;
        let build = "\
0app v0.1.0 (/work/app)|default
1fast v1.0.0|
";
        let test = "\
0app v0.1.0 (/work/app)|default
1fast v1.0.0|simd
2simd v1.0.0|
1macros v1.0.0 (proc-macro)|
2syn v2.0.0|full
3unicode-ident v1.0.0|
2quote v1.0.0|
";
        let graph = Graph::from_trees(&Tree::parse(build), &Tree::parse(test), None).unwrap();
        let find = |name: &str| {
            graph
                .packages
                .iter()
                .position(|p| p.name == name)
                .unwrap()
        };
        let built = graph.reachable(false);
        assert!(!built[find("macros")] && !built[find("syn")]);
        assert!(
            !built[find("simd")],
            "an edge of a built package that only tests have is not built"
        );
        let mut needed = graph.compile_time_dependencies(find("macros"), !built[find("macros")]);
        needed.sort();
        let mut expected = vec![find("syn"), find("unicode-ident"), find("quote")];
        expected.sort();
        assert_eq!(needed, expected);
        assert!(
            graph.host_packages().contains(&find("unicode-ident")),
            "a cross build compiles the dependencies of a proc macro for the host"
        );
    }

    #[test]
    fn finds_duplicates_with_shortest_paths_and_causes() {
        let graph = sample();
        let duplicates = graph.duplicates();
        let found: Vec<&str> = duplicates.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(found, ["hash", "syn"]);

        let hash = &duplicates[0];
        assert_eq!(
            names(&graph, &hash.versions[0].path),
            ["app 0.1.0", "hash 0.14.0"]
        );
        assert_eq!(
            names(&graph, &hash.versions[1].path),
            ["app 0.1.0", "web 1.0.0", "map 2.0.0", "hash 0.15.0"]
        );
        let app = graph.members[0];
        assert_eq!(
            hash.versions[0].cause,
            Cause::Fixable {
                members: vec![app],
                dependencies: vec![]
            }
        );
        assert_eq!(hash.versions[1].cause, Cause::Newest);

        let syn = &duplicates[1];
        assert_eq!(
            names(&graph, &syn.versions[0].path),
            ["app 0.1.0", "old-macros 0.3.0", "syn 1.0.109"]
        );
        let Cause::Fixable {
            members,
            dependencies,
        } = &syn.versions[0].cause
        else {
            panic!("syn 1 should be fixable: {:?}", syn.versions[0].cause);
        };
        assert!(members.is_empty());
        assert_eq!(names(&graph, dependencies), ["old-macros 0.3.0"]);
        assert!(!syn.versions[1].dev_only);
    }

    #[test]
    fn a_version_pulled_in_deeper_is_not_fixable_from_the_workspace() {
        let packages = [
            ("app", "0.1.0", None),
            ("a", "1.0.0", CRATES),
            ("b", "1.0.0", CRATES),
            ("c", "1.0.0", CRATES),
            ("dup", "1.0.0", CRATES),
            ("dup", "2.0.0", CRATES),
        ];
        let deps = [
            ("app", "a", "normal"),
            ("app", "dup@2.0.0", "normal"),
            ("a", "b", "normal"),
            ("b", "c", "normal"),
            ("c", "dup@1.0.0", "normal"),
        ];
        let graph = Graph::parse(&metadata(&packages, &["app"], &deps), None).unwrap();
        let duplicates = graph.duplicates();
        let c = graph.packages.iter().position(|p| p.name == "c").unwrap();
        assert_eq!(
            duplicates[0].versions[0].cause,
            Cause::Deeper { through: vec![c] }
        );
        assert_eq!(
            names(&graph, &duplicates[0].versions[0].path),
            ["app 0.1.0", "a 1.0.0", "b 1.0.0", "c 1.0.0", "dup 1.0.0"]
        );
    }

    #[test]
    fn same_version_from_different_sources_is_a_duplicate() {
        let git = Some("git+https://example.com/dup#abc");
        let packages = [
            ("app", "0.1.0", None),
            ("dup", "1.0.0", CRATES),
            ("dup", "1.0.0", git),
            ("x", "1.0.0", CRATES),
        ];
        let mut value = metadata(&packages, &["app"], &[]);
        // Synthetic ids collide for equal name and version, so the git package gets its own.
        let git_id = "git+https://example.com/dup#dup@1.0.0";
        value["packages"][2]["id"] = Value::from(git_id);
        value["resolve"]["nodes"] = json!([
            {"id": "path+file:///work/app#0.1.0", "deps": [
                {"name": "dup", "pkg": super::tests::id("dup", "1.0.0"), "dep_kinds": [{"kind": null, "target": null}]},
                {"name": "x", "pkg": super::tests::id("x", "1.0.0"), "dep_kinds": [{"kind": null, "target": null}]}
            ]},
            {"id": super::tests::id("x", "1.0.0"), "deps": [
                {"name": "dup2", "pkg": git_id, "dep_kinds": [{"kind": null, "target": null}]}
            ]},
            {"id": super::tests::id("dup", "1.0.0"), "deps": []},
            {"id": git_id, "deps": []}
        ]);
        let graph = Graph::parse(&value, None).unwrap();
        let duplicates = graph.duplicates();
        assert_eq!(duplicates.len(), 1);
        let labels: Vec<Option<&str>> = duplicates[0]
            .versions
            .iter()
            .map(|v| graph.packages[v.package].source_label())
            .collect();
        assert!(
            labels.contains(&Some("git")) && labels.contains(&None),
            "{labels:?}"
        );
        assert!(
            duplicates[0]
                .versions
                .iter()
                .all(|v| v.cause == Cause::Newest)
        );
    }

    #[test]
    fn exclusive_closure_leaves_out_shared_crates() {
        let graph = sample();
        let weights = graph.weights();
        let weight = |name: &str| {
            weights
                .iter()
                .find(|w| graph.packages[w.package].name == name)
                .unwrap()
        };
        let web = weight("web");
        assert_eq!(web.kind, DepKind::Normal);
        assert_eq!(
            names(&graph, &web.transitive),
            ["web 1.0.0", "map 2.0.0", "hash 0.15.0"]
        );
        assert_eq!(
            names(&graph, &web.exclusive),
            ["web 1.0.0", "map 2.0.0", "hash 0.15.0"]
        );

        let serde_derive = weight("serde_derive");
        assert_eq!(
            names(&graph, &serde_derive.transitive),
            ["syn 2.0.100", "serde_derive 1.0.0"]
        );
        assert_eq!(
            names(&graph, &serde_derive.exclusive),
            ["syn 2.0.100", "serde_derive 1.0.0"],
            "the dev dependency on syn 2 must not count against a normal dependency"
        );

        let dev = weight("tests-util");
        assert_eq!(dev.kind, DepKind::Dev);
        assert_eq!(names(&graph, &dev.transitive).len(), 4);
        assert_eq!(names(&graph, &dev.exclusive), ["tests-util 1.0.0"]);
    }

    #[test]
    fn only_dev_edges_of_members_count_and_members_are_left_out_of_weights() {
        let packages = [
            ("app", "0.1.0", None),
            ("core", "0.1.0", None),
            ("lib", "1.0.0", CRATES),
            ("leaf", "1.0.0", CRATES),
            ("bench", "1.0.0", CRATES),
        ];
        let deps = [
            ("app", "core", "normal"),
            ("app", "lib", "normal"),
            ("core", "lib", "normal"),
            ("lib", "leaf", "normal"),
            ("lib", "bench", "dev"),
        ];
        let graph = Graph::parse(&metadata(&packages, &["app", "core"], &deps), None).unwrap();
        let reachable = graph.reachable(true);
        let bench = graph
            .packages
            .iter()
            .position(|p| p.name == "bench")
            .unwrap();
        assert!(
            !reachable[bench],
            "dev dependencies of a non-member are never built"
        );

        let weights = graph.weights();
        assert_eq!(weights.len(), 1, "a workspace member is not a dependency");
        assert_eq!(
            names(&graph, &weights[0].exclusive),
            ["lib 1.0.0", "leaf 1.0.0"]
        );
        assert_eq!(weights[0].members.len(), 2);
    }

    #[test]
    fn leaves_out_weak_optional_and_never_matching_dependencies() {
        let packages = [
            ("app", "0.1.0", None),
            ("lib", "1.0.0", CRATES),
            ("weak", "1.0.0", CRATES),
            ("pinned", "1.0.0", CRATES),
            ("used", "1.0.0", CRATES),
        ];
        let deps = [
            ("app", "lib", "normal"),
            ("lib", "weak", "normal"),
            ("lib", "used", "normal"),
        ];
        let mut value = metadata(&packages, &["app"], &deps);
        value["packages"][1]["features"] =
            json!({"std": ["weak?/std", "dep:used"], "static": ["dep:pinned"]});
        value["packages"][1]["dependencies"] = json!([
            {"name": "weak", "rename": null, "kind": null, "target": null, "optional": true},
            {"name": "used", "rename": null, "kind": null, "target": null, "optional": true},
            {"name": "pinned", "rename": null, "kind": null, "target": null, "optional": true},
            {"name": "pinned", "rename": null, "kind": null, "target": "cfg(any())", "optional": false}
        ]);
        let lib = &mut value["resolve"]["nodes"][1];
        lib["features"] = json!(["std"]);
        lib["deps"].as_array_mut().unwrap().push(json!({
            "name": "pinned",
            "pkg": super::tests::id("pinned", "1.0.0"),
            "dep_kinds": [{"kind": null, "target": null}, {"kind": null, "target": "cfg(any())"}]
        }));
        let linux = TargetCfg::parse("x86_64-unknown-linux-gnu", "unix\ntarget_os=\"linux\"\n");

        let graph = Graph::parse(&value, Some(&linux)).unwrap();
        let reachable = graph.reachable(true);
        let names_reached: Vec<&str> = (0..reachable.len())
            .filter(|&i| reachable[i])
            .map(|i| graph.packages[i].name.as_str())
            .collect();
        assert_eq!(names_reached, ["app", "lib", "used"]);

        let every_platform = Graph::parse(&value, None).unwrap();
        let pinned = every_platform
            .packages
            .iter()
            .position(|p| p.name == "pinned")
            .unwrap();
        assert!(every_platform.reachable(true)[pinned]);
    }

    #[test]
    fn orders_versions_semantically() {
        assert_eq!(compare_versions("0.9.0", "0.10.0"), Ordering::Less);
        assert_eq!(compare_versions("1.0.0-rc.1", "1.0.0"), Ordering::Less);
        assert_eq!(
            compare_versions("0.9.34+deprecated", "0.9.34"),
            Ordering::Equal
        );
        assert_eq!(compare_versions("2.0.0", "1.99.99"), Ordering::Greater);
    }
}
