//! The resolved dependency graph from `cargo metadata` and a replay of feature resolution on it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use super::backup::Backup;
use super::features::{FeatureTable, expand};
use super::platform::Host;
use crate::error::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Normal,
    Dev,
    Build,
}

impl Kind {
    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("dev") => Kind::Dev,
            Some("build") => Kind::Build,
            _ => Kind::Normal,
        }
    }
}

/// One dependency declaration of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decl {
    /// Name of the package on its registry or in its manifest.
    pub package: String,
    /// The key in the dependency table, which differs from `package` for a renamed dependency.
    pub key: String,
    pub kind: Kind,
    pub optional: bool,
    pub default_features: bool,
    pub features: Vec<String>,
    /// The platform of a `[target.'...'.dependencies]` declaration.
    pub target: Option<String>,
}

impl Decl {
    pub fn renamed(&self) -> bool {
        self.key != self.package
    }
}

#[derive(Debug, Clone)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub manifest_path: PathBuf,
    pub features: FeatureTable,
    pub decls: Vec<Decl>,
    /// Name and root file of the library target.
    pub lib: Option<(String, PathBuf)>,
    pub build_script: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct NodeDep {
    pub pkg: usize,
    /// The name the depending crate uses for the dependency, with `-` replaced by `_`.
    pub name: String,
    pub kinds: Vec<Kind>,
    /// The platform of every kind, `None` when the edge applies everywhere.
    pub targets: Vec<Option<String>>,
}

#[derive(Debug)]
pub struct Metadata {
    pub root: PathBuf,
    pub packages: Vec<Package>,
    pub members: BTreeSet<usize>,
    pub deps: HashMap<usize, Vec<NodeDep>>,
    pub node_features: HashMap<usize, BTreeSet<String>>,
    /// Cargo worked without network access, so later runs can pass `--offline` too.
    pub offline: bool,
}

impl Metadata {
    pub fn label(&self, pkg: usize) -> String {
        let package = &self.packages[pkg];
        format!("{} {}", package.name, package.version)
    }
}

/// Runs `cargo metadata` for the workspace that contains `dir` and leaves `Cargo.lock` as it was.
pub fn load(dir: &Path) -> Result<Metadata, Error> {
    let root = workspace_root(dir)?;
    let backup = Backup::new(&[root.join("Cargo.lock")])?;
    let mut offline = true;
    let mut output = cargo(dir)
        .args(["metadata", "--format-version", "1", "--offline"])
        .output();
    if !output.as_ref().is_ok_and(|output| output.status.success()) {
        offline = false;
        output = cargo(dir)
            .args(["metadata", "--format-version", "1"])
            .output();
    }
    backup.restore()?;
    let output = output.map_err(|source| Error::Io {
        context: "failed to run cargo".to_owned(),
        source,
    })?;
    if !output.status.success() {
        return Err(cargo_error(&output.stderr, "cargo metadata failed"));
    }
    let mut metadata = parse(&output.stdout)?;
    metadata.offline = offline;
    Ok(metadata)
}

/// A `cargo` command for `dir` that never installs toolchains.
pub fn cargo(dir: &Path) -> Command {
    let mut command = Command::new("cargo");
    command.current_dir(dir).env("RUSTUP_AUTO_INSTALL", "0");
    command
}

/// The first error line of a failed cargo run.
pub fn cargo_error(stderr: &[u8], fallback: &str) -> Error {
    Error::Cargo(first_error(stderr).unwrap_or_else(|| fallback.to_owned()))
}

pub fn first_error(stderr: &[u8]) -> Option<String> {
    let stderr = String::from_utf8_lossy(stderr);
    let lines = || {
        stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
    };
    let line = lines()
        .find(|line| line.starts_with("error"))
        .or_else(|| lines().next_back())?;
    Some(line.strip_prefix("error: ").unwrap_or(line).to_owned())
}

pub fn workspace_root(dir: &Path) -> Result<PathBuf, Error> {
    let output = cargo(dir)
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .output()
        .map_err(|source| Error::Io {
            context: "failed to run cargo".to_owned(),
            source,
        })?;
    if !output.status.success() {
        return Err(cargo_error(
            &output.stderr,
            "cargo could not find a workspace",
        ));
    }
    let manifest = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    Ok(manifest.parent().unwrap_or(dir).to_path_buf())
}

pub fn parse(json: &[u8]) -> Result<Metadata, Error> {
    let value: Value = serde_json::from_slice(json)
        .map_err(|err| Error::Cargo(format!("unreadable cargo metadata output: {err}")))?;
    let text = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let mut packages = Vec::new();
    let mut index = HashMap::new();
    for package in value
        .get("packages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let features = package
            .get("features")
            .and_then(Value::as_object)
            .map(|table| {
                table
                    .iter()
                    .map(|(name, entries)| (name.clone(), strings(entries)))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        let decls = package
            .get("dependencies")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|dep| {
                let name = text(dep, "name");
                let key = dep
                    .get("rename")
                    .and_then(Value::as_str)
                    .map_or_else(|| name.clone(), str::to_owned);
                Decl {
                    package: name,
                    key,
                    kind: Kind::parse(dep.get("kind").and_then(Value::as_str)),
                    optional: dep
                        .get("optional")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    default_features: dep
                        .get("uses_default_features")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    features: dep.get("features").map(strings).unwrap_or_default(),
                    target: dep.get("target").and_then(Value::as_str).map(str::to_owned),
                }
            })
            .collect();
        let mut lib = None;
        let mut build_script = None;
        for target in package
            .get("targets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let kinds = target.get("kind").map(strings).unwrap_or_default();
            let path = PathBuf::from(text(target, "src_path"));
            if kinds.iter().any(|kind| kind == "custom-build") {
                build_script = Some(path);
            } else if lib.is_none()
                && kinds.iter().any(|kind| {
                    matches!(
                        kind.as_str(),
                        "lib" | "rlib" | "proc-macro" | "dylib" | "cdylib" | "staticlib"
                    )
                })
            {
                lib = Some((text(target, "name").replace('-', "_"), path));
            }
        }
        let id = text(package, "id");
        index.insert(id.clone(), packages.len());
        packages.push(Package {
            name: text(package, "name"),
            version: text(package, "version"),
            manifest_path: PathBuf::from(text(package, "manifest_path")),
            features,
            decls,
            lib,
            build_script,
        });
    }
    let members = value
        .get("workspace_members")
        .map(strings)
        .unwrap_or_default()
        .iter()
        .filter_map(|id| index.get(id).copied())
        .collect();
    let mut deps = HashMap::new();
    let mut node_features = HashMap::new();
    let nodes = value
        .get("resolve")
        .and_then(|resolve| resolve.get("nodes"))
        .and_then(Value::as_array);
    for node in nodes.into_iter().flatten() {
        let Some(&pkg) = index.get(&text(node, "id")) else {
            continue;
        };
        node_features.insert(
            pkg,
            node.get("features")
                .map(strings)
                .unwrap_or_default()
                .into_iter()
                .collect(),
        );
        let list = node
            .get("deps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|dep| {
                let target = *index.get(&text(dep, "pkg"))?;
                let entries = dep
                    .get("dep_kinds")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let (kinds, targets) = if entries.is_empty() {
                    (vec![Kind::Normal], vec![None])
                } else {
                    entries
                        .iter()
                        .map(|kind| {
                            (
                                Kind::parse(kind.get("kind").and_then(Value::as_str)),
                                kind.get("target")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                            )
                        })
                        .unzip()
                };
                Some(NodeDep {
                    pkg: target,
                    name: text(dep, "name"),
                    kinds,
                    targets,
                })
            })
            .collect();
        deps.insert(pkg, list);
    }
    if nodes.is_none() {
        return Err(Error::Cargo(
            "cargo metadata reported no dependency graph".to_owned(),
        ));
    }
    Ok(Metadata {
        root: PathBuf::from(text(&value, "workspace_root")),
        packages,
        members,
        deps,
        node_features,
        offline: false,
    })
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// Whether `decl` of package `from` is the declaration behind the resolved edge `dep`.
pub fn matches(meta: &Metadata, decl: &Decl, dep: &NodeDep) -> bool {
    let target = &meta.packages[dep.pkg];
    decl.package == target.name
        && dep.kinds.contains(&decl.kind)
        && (!decl.renamed() || decl.key.replace('-', "_") == dep.name)
}

/// The outcome of replaying feature resolution.
#[derive(Debug, Default)]
pub struct Simulation {
    pub active: BTreeSet<usize>,
    pub features: HashMap<usize, BTreeSet<String>>,
    /// For every package, the features each depending package asks for.
    pub requests: HashMap<usize, Vec<(usize, BTreeSet<String>)>>,
}

/// Replays feature resolution over the resolved graph with the declarations of workspace
/// members replaced by `member_decls`. Edges can only disappear, never appear, so the result
/// shows what a smaller feature request removes. With `host`, edges and declarations for other
/// platforms are left out.
// shortcut: features are unified across build kinds like resolver 1 does, upgrade to separate
// build and normal resolution if estimates prove too high for resolver 2 workspaces.
pub fn simulate(
    meta: &Metadata,
    member_decls: &HashMap<usize, Vec<Decl>>,
    host: Option<&Host>,
) -> Simulation {
    let on_host = |target: &Option<String>| match (target, host) {
        (Some(platform), Some(host)) => host.matches(platform),
        _ => true,
    };
    let decls_of = |pkg: usize| -> &[Decl] {
        member_decls
            .get(&pkg)
            .map_or(meta.packages[pkg].decls.as_slice(), Vec::as_slice)
    };
    let mut requested: HashMap<usize, BTreeSet<String>> = meta
        .members
        .iter()
        .map(|&member| {
            (
                member,
                meta.node_features.get(&member).cloned().unwrap_or_default(),
            )
        })
        .collect();
    let mut active: BTreeSet<usize> = meta.members.clone();
    let edges = |pkg: usize,
                 requested: &HashMap<usize, BTreeSet<String>>|
     -> Vec<(usize, BTreeSet<String>)> {
        let empty = BTreeSet::new();
        let own = requested.get(&pkg).unwrap_or(&empty);
        let expansion = expand(&meta.packages[pkg].features, own.iter().map(String::as_str));
        let member = meta.members.contains(&pkg);
        let mut out = Vec::new();
        for dep in meta.deps.get(&pkg).into_iter().flatten() {
            if !dep.targets.iter().any(on_host) {
                continue;
            }
            let mut on = false;
            let mut request = BTreeSet::new();
            for decl in decls_of(pkg)
                .iter()
                .filter(|decl| matches(meta, decl, dep) && on_host(&decl.target))
            {
                if decl.kind == Kind::Dev && !member {
                    continue;
                }
                if decl.optional && !expansion.deps.contains(&decl.key) {
                    continue;
                }
                on = true;
                request.extend(decl.features.iter().cloned());
                if decl.default_features {
                    request.insert("default".to_owned());
                }
                for (key, feature, _) in &expansion.dep_features {
                    if *key == decl.key {
                        request.insert(feature.clone());
                    }
                }
            }
            if on {
                out.push((dep.pkg, request));
            }
        }
        out
    };
    loop {
        let mut changed = false;
        for pkg in active.clone() {
            for (target, request) in edges(pkg, &requested) {
                changed |= active.insert(target);
                let entry = requested.entry(target).or_default();
                let before = entry.len();
                entry.extend(request);
                changed |= entry.len() != before;
            }
        }
        if !changed {
            break;
        }
    }
    let mut simulation = Simulation::default();
    for &pkg in &active {
        for (target, request) in edges(pkg, &requested) {
            simulation
                .requests
                .entry(target)
                .or_default()
                .push((pkg, request));
        }
        let own = requested.get(&pkg).cloned().unwrap_or_default();
        let features =
            expand(&meta.packages[pkg].features, own.iter().map(String::as_str)).features;
        simulation.features.insert(pkg, features);
    }
    simulation.active = active;
    simulation
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};

    use super::{Decl, Kind, parse, simulate};

    /// A member that depends on `big` with its `full` preset. `full` turns on the optional
    /// dependency `extra`, which depends on `leaf`. `other` also depends on `big` with `rt`.
    const METADATA: &str = r#"{
      "packages": [
        {"id": "app", "name": "app", "version": "0.1.0", "manifest_path": "/w/Cargo.toml", "features": {},
         "dependencies": [
           {"name": "big", "rename": null, "kind": null, "optional": false, "uses_default_features": true, "features": ["full"]},
           {"name": "other", "rename": null, "kind": null, "optional": false, "uses_default_features": true, "features": []}
         ],
         "targets": [{"kind": ["bin"], "name": "app", "src_path": "/w/src/main.rs"}]},
        {"id": "big", "name": "big", "version": "1.0.0", "manifest_path": "/r/big/Cargo.toml",
         "features": {"default": [], "full": ["rt", "fs"], "rt": [], "fs": ["dep:extra"], "extra": ["dep:extra"]},
         "dependencies": [
           {"name": "extra", "rename": null, "kind": null, "optional": true, "uses_default_features": true, "features": []}
         ],
         "targets": [{"kind": ["lib"], "name": "big", "src_path": "/r/big/src/lib.rs"}]},
        {"id": "extra", "name": "extra", "version": "1.0.0", "manifest_path": "/r/extra/Cargo.toml", "features": {},
         "dependencies": [{"name": "leaf", "rename": null, "kind": null, "optional": false, "uses_default_features": true, "features": []}],
         "targets": [{"kind": ["lib"], "name": "extra", "src_path": "/r/extra/src/lib.rs"}]},
        {"id": "leaf", "name": "leaf", "version": "1.0.0", "manifest_path": "/r/leaf/Cargo.toml", "features": {},
         "dependencies": [], "targets": [{"kind": ["lib"], "name": "leaf", "src_path": "/r/leaf/src/lib.rs"}]},
        {"id": "other", "name": "other", "version": "1.0.0", "manifest_path": "/r/other/Cargo.toml", "features": {},
         "dependencies": [{"name": "big", "rename": null, "kind": null, "optional": false, "uses_default_features": false, "features": ["rt"]}],
         "targets": [{"kind": ["lib"], "name": "other", "src_path": "/r/other/src/lib.rs"}]}
      ],
      "workspace_members": ["app"],
      "resolve": {"nodes": [
        {"id": "app", "features": [], "deps": [
          {"name": "big", "pkg": "big", "dep_kinds": [{"kind": null, "target": null}]},
          {"name": "other", "pkg": "other", "dep_kinds": [{"kind": null, "target": "cfg(windows)"}]}]},
        {"id": "big", "features": ["default", "extra", "fs", "full", "rt"], "deps": [
          {"name": "extra", "pkg": "extra", "dep_kinds": [{"kind": null, "target": null}]}]},
        {"id": "extra", "features": [], "deps": [{"name": "leaf", "pkg": "leaf", "dep_kinds": [{"kind": null, "target": null}]}]},
        {"id": "leaf", "features": [], "deps": []},
        {"id": "other", "features": [], "deps": [{"name": "big", "pkg": "big", "dep_kinds": [{"kind": null, "target": null}]}]}
      ]},
      "workspace_root": "/w"
    }"#;

    fn decl(package: &str, features: &[&str]) -> Decl {
        Decl {
            package: package.into(),
            key: package.into(),
            kind: Kind::Normal,
            optional: false,
            default_features: true,
            features: features.iter().map(|f| (*f).to_owned()).collect(),
            target: None,
        }
    }

    #[test]
    fn replays_the_resolved_graph_and_drops_unreachable_crates() {
        let meta = parse(METADATA.as_bytes()).unwrap();
        let app = 0;
        let baseline = simulate(&meta, &HashMap::new(), None);
        assert_eq!(baseline.active.len(), 5);
        assert!(baseline.features[&1].contains("fs"));

        let trimmed = HashMap::from([(app, vec![decl("big", &["rt"]), decl("other", &[])])]);
        let after = simulate(&meta, &trimmed, None);
        let dropped: BTreeSet<String> = baseline
            .active
            .difference(&after.active)
            .map(|&pkg| meta.label(pkg))
            .collect();
        assert_eq!(
            dropped,
            BTreeSet::from(["extra 1.0.0".to_owned(), "leaf 1.0.0".to_owned()])
        );
        let requesters: Vec<usize> = after.requests[&1].iter().map(|(from, _)| *from).collect();
        assert_eq!(requesters, [0, 4]);

        let unix = crate::trim::platform::Host {
            triple: "aarch64-apple-darwin".into(),
            cfg: vec![("unix".into(), None)],
        };
        let on_unix = simulate(&meta, &HashMap::new(), Some(&unix));
        assert!(
            !on_unix.active.contains(&4),
            "the edge to `other` only exists on windows"
        );
    }
}
