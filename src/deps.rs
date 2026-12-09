//! The `descale deps` command.
//!
//! Reads the dependency graph of the workspace in the current directory and shows crates that
//! are compiled in several versions, the direct dependencies that bring the most crates with
//! them, and the largest proc macro and build script crates. The graph comes from `cargo tree`,
//! which resolves features the way a build does, and the package details from
//! `cargo metadata`. Sizes come from the build directory when it exists. Cargo runs offline.

mod cfg;
mod graph;
mod output;
mod platform;
mod registry;
mod tree;
mod units;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use self::cfg::TargetCfg;
use self::graph::{Cause, DepKind, Duplicate, Graph, Weight};
use self::platform::{Origin, Platform};
use self::registry::{IndexCache, Release};
use self::tree::Tree;
use self::units::{Selection, Sizes};
use crate::cargo_dirs;
use crate::context::{Context, Outcome};
use crate::error::Error;
use crate::render::to_json_text;
use crate::ui;

/// Command line options of `descale deps`.
#[derive(Debug, Clone)]
pub struct Options {
    /// Rows shown in each section, at least 1.
    pub top: usize,
    /// Target triple whose dependencies count, `all` for every platform, `None` for the
    /// platform Cargo would build for.
    pub target: Option<String>,
    /// Cargo profile whose builds count, `None` for every profile.
    pub profile: Option<String>,
}

/// Dependency bloat in a few numbers, for other commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// Crate names that resolve to more than one version or source.
    pub crates_with_several_versions: usize,
    /// Versions beyond the first of each of those crates, the extra builds that unifying would save.
    pub duplicate_versions: usize,
    /// The normal or build dependency that brings the most crates no other dependency needs.
    pub heaviest: Option<Heaviest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heaviest {
    pub name: String,
    pub version: String,
    /// The dependency and every crate it depends on.
    pub transitive_crates: usize,
    /// Crates that would leave the graph if the dependency was removed.
    pub exclusive_crates: usize,
}

/// A proc macro or build script crate.
#[derive(Debug)]
struct Heavy {
    package: usize,
    /// Bytes of the proc macro and of the build script units.
    bytes: Option<u64>,
    /// Crates compiled before the build script or proc macro can run.
    dependencies: usize,
    /// Only dev dependencies need it, so only test builds compile it.
    dev_only: bool,
}

/// A package that is compiled several times with different features.
#[derive(Debug)]
struct Split {
    package: usize,
    feature_sets: usize,
    /// The most builds of its library found in one profile directory.
    builds: Option<usize>,
    /// Bytes of all builds of its library.
    bytes: Option<u64>,
}

/// Everything the command prints.
struct Analysis {
    graph: Graph,
    platform: Platform,
    /// Whether the graph comes from `cargo tree`.
    from_tree: bool,
    sizes: Option<Sizes>,
    /// Ranked from the largest.
    duplicates: Vec<Duplicate>,
    /// Ranked from the heaviest.
    weights: Vec<Weight>,
    /// Ranked from the largest.
    heavy: Vec<Heavy>,
    /// Ranked from the largest.
    splits: Vec<Split>,
    /// What the index cache knows about newer releases of a package (first) that holds back
    /// an old version (second).
    releases: HashMap<(usize, usize), Release>,
    notes: Vec<String>,
}

pub fn run(ctx: &Context, options: &Options) -> Result<Outcome, Error> {
    let platform = platform::choose(&ctx.dir, options.target.as_deref())?;
    if let (Origin::Option, Some(triple)) = (&platform.origin, platform.triple.as_deref()) {
        // Custom target specifications are JSON files that only Cargo resolves.
        if !triple.ends_with(".json") {
            cargo_dirs::target_cfg(&ctx.dir, triple, &[])?;
        }
    }
    let mut notes = Vec::new();
    let (metadata, complete) = read_metadata(&ctx.dir, &platform, &mut notes)?;
    let (graph, from_tree) = match load_trees(&ctx.dir, options.target.as_deref(), Some(&metadata))
    {
        Ok(graph) => (graph, true),
        Err(err) if tree_unsupported(&err) && complete => {
            notes.push(format!(
                "cargo tree is not available ({err}), so the graph comes from cargo metadata, which merges the features of every platform, build script and dev dependency."
            ));
            (from_metadata(&ctx.dir, &platform, &metadata)?, false)
        }
        Err(err) => return Err(err),
    };
    let dirs = cargo_dirs::build_dirs(&metadata)?;
    let workspace_root = metadata
        .get("workspace_root")
        .and_then(Value::as_str)
        .map_or_else(|| ctx.dir.clone(), PathBuf::from);
    let selection = Selection {
        triple: platform.triple.clone(),
        cross: platform.is_cross(),
        profile: options.profile.as_deref().map(profile_directory),
        host_packages: graph.host_packages(),
    };
    let sizes = units::measure(
        &graph,
        &[dirs.build, dirs.target],
        &workspace_root,
        &selection,
    );
    if let (Some(wanted), Some(sizes)) = (&selection.profile, &sizes) {
        if sizes.profiles.is_empty() {
            let mut found: Vec<&str> = sizes.seen_profiles.iter().map(String::as_str).collect();
            found.dedup();
            let found = if found.is_empty() {
                "none".to_owned()
            } else {
                found.join(", ")
            };
            return Err(Error::Deps(format!(
                "no builds of the profile `{wanted}` found, the build directory holds these profile directories: {found}"
            )));
        }
    }
    let analysis = analyze(
        graph,
        platform,
        from_tree,
        sizes,
        notes,
        &IndexCache::open(),
    );
    let text = if ctx.json {
        to_json_text(&output::document(&analysis))
    } else {
        output::render(&analysis, options.top, true)
    };
    ui::print(&text)?;
    Ok(if analysis.duplicates.is_empty() {
        Outcome::Clean
    } else {
        Outcome::Findings
    })
}

/// Reads `cargo metadata` for every platform. Offline, that needs the packages of every
/// platform on disk, which a build for one platform does not download. Then the metadata of
/// the chosen platform is read, and finally the workspace members alone. Returns whether the
/// metadata covers the whole graph of the platform.
fn read_metadata(
    dir: &Path,
    platform: &Platform,
    notes: &mut Vec<String>,
) -> Result<(Value, bool), Error> {
    let full = match cargo_dirs::resolve_graph(dir, &[]) {
        Ok(metadata) => return Ok((metadata, true)),
        Err(err) => err,
    };
    if let (Some(triple), true) = (platform.triple.as_deref(), platform.more.is_empty()) {
        if let Ok(metadata) = cargo_dirs::resolve_graph(dir, &["--filter-platform", triple]) {
            return Ok((metadata, true));
        }
    }
    match cargo_dirs::resolve_graph(dir, &["--no-deps"]) {
        Ok(metadata) => {
            notes.push(format!(
                "cargo metadata could not read every package offline ({full}), so build scripts of dependencies are not known. Run `cargo fetch` to see them."
            ));
            Ok((metadata, false))
        }
        Err(_) => Err(full),
    }
}

/// Whether `cargo tree` failed because this Cargo does not offer it or its options.
fn tree_unsupported(err: &Error) -> bool {
    let Error::Cargo(message) = err else {
        return false;
    };
    [
        "no such command",
        "unexpected argument",
        "wasn't expected",
        "unrecognized",
    ]
    .iter()
    .any(|sign| message.contains(sign))
}

/// Counts duplicate versions and finds the heaviest dependency for the platform Cargo builds
/// for. Runs `cargo tree -e normal,build` once and reads no build directory. Dev dependencies
/// are ignored, so versions that only tests pull in are not counted, and the heaviest
/// dependency is the one with the most crates only reachable through it.
pub fn summarize(ctx: &Context) -> Result<Summary, Error> {
    let build = Tree::parse(&cargo_dirs::tree(
        &ctx.dir,
        "normal,build",
        tree::FORMAT,
        None,
    )?);
    Ok(summary(&Graph::from_trees(&build, &build, None)?))
}

fn summary(graph: &Graph) -> Summary {
    let duplicates = graph.duplicates();
    let mut weights = graph.weights();
    rank_weights(graph, &mut weights, None);
    Summary {
        crates_with_several_versions: duplicates.len(),
        duplicate_versions: duplicates.iter().map(|d| d.versions.len() - 1).sum(),
        heaviest: weights
            .iter()
            .find(|w| w.kind != DepKind::Dev)
            .map(|weight| {
                let package = &graph.packages[weight.package];
                Heaviest {
                    name: package.name.clone(),
                    version: package.version.clone(),
                    transitive_crates: weight.transitive.len(),
                    exclusive_crates: weight.exclusive.len(),
                }
            }),
    }
}

/// Reads the graph from `cargo tree` with and without dev dependencies.
fn load_trees(dir: &Path, target: Option<&str>, metadata: Option<&Value>) -> Result<Graph, Error> {
    let build = cargo_dirs::tree(dir, "normal,build", tree::FORMAT, target)?;
    let test = cargo_dirs::tree(dir, "normal,build,dev", tree::FORMAT, target)?;
    Graph::from_trees(&Tree::parse(&build), &Tree::parse(&test), metadata)
}

/// Reads the graph from the resolve of `cargo metadata`, for when `cargo tree` fails.
fn from_metadata(dir: &Path, platform: &Platform, metadata: &Value) -> Result<Graph, Error> {
    let cfg = platform.triple.as_deref().and_then(|triple| {
        cargo_dirs::target_cfg(dir, triple, &cfg::rustflags_cfgs())
            .ok()
            .map(|printed| TargetCfg::parse(triple, &printed))
    });
    Graph::parse(metadata, cfg.as_ref())
}

/// The directory Cargo builds a profile into.
fn profile_directory(profile: &str) -> String {
    match profile {
        "dev" | "test" => "debug".to_owned(),
        "bench" => "release".to_owned(),
        other => other.to_owned(),
    }
}

fn analyze(
    graph: Graph,
    platform: Platform,
    from_tree: bool,
    sizes: Option<Sizes>,
    notes: Vec<String>,
    index: &IndexCache,
) -> Analysis {
    let mut duplicates = graph.duplicates();
    let total = |duplicate: &Duplicate| -> u64 {
        sizes.as_ref().map_or(0, |sizes| {
            duplicate
                .versions
                .iter()
                .map(|v| sizes.packages[v.package])
                .sum::<u64>()
                + sizes.by_name.get(&duplicate.name).copied().unwrap_or(0)
        })
    };
    duplicates.sort_by(|a, b| {
        total(b)
            .cmp(&total(a))
            .then_with(|| b.versions.len().cmp(&a.versions.len()))
            .then_with(|| a.name.cmp(&b.name))
    });
    let mut weights = graph.weights();
    rank_weights(&graph, &mut weights, sizes.as_ref());

    let mut releases = HashMap::new();
    for version in duplicates.iter().flat_map(|d| &d.versions) {
        if let Cause::Fixable { dependencies, .. } = &version.cause {
            let old = &graph.packages[version.package];
            for &dependency in dependencies {
                let holder = &graph.packages[dependency];
                let release = match holder.source_label() {
                    None => index.check(&holder.name, &holder.version, &old.name, &old.version),
                    Some(_) => Release::NotRegistry,
                };
                releases.insert((dependency, version.package), release);
            }
        }
    }

    let reachable = graph.reachable(true);
    let built = graph.reachable(false);
    let mut heavy: Vec<Heavy> = (0..graph.packages.len())
        .filter(|&p| {
            let package = &graph.packages[p];
            reachable[p] && !package.member && (package.proc_macro || package.build_script)
        })
        .map(|package| Heavy {
            package,
            bytes: sizes.as_ref().map(|sizes| {
                let own = if graph.packages[package].proc_macro {
                    sizes.libraries[package]
                } else {
                    0
                };
                own + sizes.build_scripts[package]
            }),
            dependencies: graph
                .compile_time_dependencies(package, !built[package])
                .len(),
            dev_only: !built[package],
        })
        .collect();
    heavy.sort_by(|a, b| {
        a.dev_only
            .cmp(&b.dev_only)
            .then_with(|| b.bytes.cmp(&a.bytes))
            .then_with(|| b.dependencies.cmp(&a.dependencies))
            .then_with(|| {
                graph.packages[a.package]
                    .name
                    .cmp(&graph.packages[b.package].name)
            })
    });

    let mut splits: Vec<Split> = (0..graph.packages.len())
        .filter(|&p| {
            let builds = sizes.as_ref().map_or(0, |sizes| sizes.library_builds[p]);
            reachable[p] && (graph.feature_sets[p] > 1 || builds > 1)
        })
        .map(|package| Split {
            package,
            feature_sets: graph.feature_sets[package],
            builds: sizes.as_ref().map(|sizes| sizes.library_builds[package]),
            bytes: sizes.as_ref().map(|sizes| sizes.libraries[package]),
        })
        .collect();
    splits.sort_by(|a, b| {
        b.bytes.cmp(&a.bytes).then_with(|| {
            graph.packages[a.package]
                .name
                .cmp(&graph.packages[b.package].name)
        })
    });
    Analysis {
        graph,
        platform,
        from_tree,
        sizes,
        duplicates,
        weights,
        heavy,
        splits,
        releases,
        notes,
    }
}

fn bytes_of(sizes: &Sizes, packages: &[usize]) -> u64 {
    packages
        .iter()
        .map(|&package| sizes.packages[package])
        .sum()
}

/// Sorts by exclusive bytes when sizes are known, then by exclusive and transitive crate counts.
fn rank_weights(graph: &Graph, weights: &mut [Weight], sizes: Option<&Sizes>) {
    let key = |weight: &Weight| {
        (
            sizes.map_or(0, |sizes| bytes_of(sizes, &weight.exclusive)),
            weight.exclusive.len(),
            weight.transitive.len(),
        )
    };
    weights.sort_by(|a, b| {
        key(b).cmp(&key(a)).then_with(|| {
            graph.packages[a.package]
                .name
                .cmp(&graph.packages[b.package].name)
        })
    });
}

#[cfg(test)]
mod tests {
    use super::graph::Graph;
    use super::graph::tests::metadata;
    use super::platform::{Origin, Platform};
    use super::registry::{IndexCache, Release};
    use super::{Heaviest, analyze, output, summary};

    const CRATES: Option<&str> = Some("registry+https://github.com/rust-lang/crates.io-index");

    fn graph() -> Graph {
        let packages = [
            ("app", "0.1.0", None),
            ("big", "1.0.0", CRATES),
            ("leaf", "1.0.0", CRATES),
            ("leaf", "2.0.0", CRATES),
            ("small", "1.0.0", CRATES),
            ("derive_macros", "1.0.0", CRATES),
        ];
        let deps = [
            ("app", "big", "normal"),
            ("app", "small", "normal"),
            ("app", "leaf@2.0.0", "normal"),
            ("big", "leaf@1.0.0", "normal"),
            ("big", "derive_macros", "normal"),
        ];
        Graph::parse(&metadata(&packages, &["app"], &deps), None).unwrap()
    }

    #[test]
    fn summary_counts_duplicates_and_names_the_heaviest_dependency() {
        let summary = summary(&graph());
        assert_eq!(summary.crates_with_several_versions, 1);
        assert_eq!(summary.duplicate_versions, 1);
        assert_eq!(
            summary.heaviest,
            Some(Heaviest {
                name: "big".to_owned(),
                version: "1.0.0".to_owned(),
                transitive_crates: 3,
                exclusive_crates: 3,
            })
        );
    }

    #[test]
    fn text_leads_with_the_headline_and_limits_rows() {
        let platform = Platform {
            triple: Some("aarch64-apple-darwin".to_owned()),
            origin: Origin::Host,
            more: Vec::new(),
        };
        let analysis = analyze(
            graph(),
            platform,
            true,
            None,
            Vec::new(),
            &IndexCache::default(),
        );
        let text = output::render(&analysis, 1, false);
        assert_eq!(
            text.lines().next(),
            Some(
                "1 crate compiled in several versions, heaviest dependency: big (3 crates, 3 only it needs)"
            )
        );
        assert!(text.contains("app -> big -> leaf 1.0.0"), "{text}");
        assert!(
            text.contains("held back by big, check for a newer release"),
            "{text}"
        );
        assert!(text.contains("and 2 more dependencies"), "{text}");
        assert!(text.contains("derive_macros 1.0.0  proc macro"), "{text}");
        assert!(
            text.contains("aarch64-apple-darwin are counted (the host"),
            "{text}"
        );
        assert!(!text.contains("SIZE"), "{text}");

        for line in text.lines() {
            assert!(line.chars().count() <= 100, "{line}");
        }

        let json = output::document(&analysis);
        assert_eq!(json["command"], "deps");
        assert_eq!(
            json["duplicates"][0]["versions"][0]["fix"],
            "direct_dependency"
        );
        assert_eq!(
            json["duplicates"][0]["versions"][0]["upgrade"][0]["index_checked"],
            false
        );
        assert!(json["dependencies"][0]["exclusive_bytes"].is_null());
    }

    #[test]
    fn shows_feature_splits_without_sizes_and_the_fix_the_index_supports() {
        let mut graph = graph();
        let leaf = graph
            .packages
            .iter()
            .position(|p| p.name == "leaf" && p.version == "2.0.0")
            .unwrap();
        graph.feature_sets[leaf] = 2;
        let platform = Platform {
            triple: None,
            origin: Origin::Option,
            more: Vec::new(),
        };
        let mut analysis = analyze(
            graph,
            platform,
            true,
            None,
            Vec::new(),
            &IndexCache::default(),
        );
        let old = analysis
            .graph
            .packages
            .iter()
            .position(|p| p.name == "leaf" && p.version == "1.0.0")
            .unwrap();
        let big = analysis
            .graph
            .packages
            .iter()
            .position(|p| p.name == "big")
            .unwrap();
        let mut fix = |release: Release| {
            analysis.releases.insert((big, old), release);
            output::render(&analysis, 10, false)
        };
        let text = fix(Release::Update("1.4.0".to_owned()));
        assert!(text.contains("leaf 2.0.0             2"), "{text}");
        assert!(text.contains("`cargo update -p big` to 1.4.0"), "{text}");
        let text = fix(Release::Upgrade("2.1.0".to_owned()));
        assert!(
            text.contains("upgrade big to 2.1.0 in Cargo.toml"),
            "{text}"
        );
        let text = fix(Release::StillNeeds {
            release: "1.9.0".to_owned(),
            requirement: "^1".to_owned(),
        });
        assert!(
            text.contains("held back by big, its newest release 1.9.0 still needs leaf ^1"),
            "{text}"
        );
        let json = output::document(&analysis);
        let upgrade = &json["duplicates"][0]["versions"][0]["upgrade"][0];
        assert_eq!(upgrade["action"], "held_back");
        assert_eq!(upgrade["index_checked"], true);
    }
}
