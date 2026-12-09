//! The `descale deps` command.
//!
//! Reads the resolved dependency graph of the workspace in the current directory and shows
//! crates that are compiled in several versions, the direct dependencies that bring the most
//! crates with them, and the largest proc macro and build script crates. Sizes come from the
//! build directory when it exists.

mod cfg;
mod graph;
mod units;

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde_json::{Value, json};

use self::cfg::TargetCfg;
use self::graph::{Cause, DepKind, Duplicate, Graph, Package, Weight};
use self::units::Sizes;
use crate::cargo_dirs;
use crate::context::{Context, Outcome};
use crate::error::Error;
use crate::render::to_json_text;
use crate::ui::{self, Styles, format_bytes};

/// Value of `--target` that keeps the dependencies of every platform.
pub const ALL_TARGETS: &str = "all";

/// Paths with more packages than this are shortened in the middle.
const MAX_PATH_LEN: usize = 5;

/// Command line options of `descale deps`.
#[derive(Debug, Clone)]
pub struct Options {
    /// Rows shown in each section.
    pub top: usize,
    /// Target triple whose dependencies count, `all` for every platform, `None` for the host.
    pub target: Option<String>,
}

/// Dependency bloat in a few numbers, for other commands.
#[allow(dead_code, reason = "read by `descale report` for its dependency summary")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// Crate names that resolve to more than one version or source.
    pub crates_with_several_versions: usize,
    /// Versions beyond the first of each of those crates, the extra builds that unifying would save.
    pub duplicate_versions: usize,
    /// The normal or build dependency that brings the most crates no other dependency needs.
    pub heaviest: Option<Heaviest>,
}

#[allow(dead_code, reason = "read by `descale report` for its dependency summary")]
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
    bytes: Option<u64>,
    /// Crates it depends on through normal and build dependencies.
    dependencies: usize,
}

/// Everything the command prints.
struct Analysis {
    graph: Graph,
    platform: Option<String>,
    sizes: Option<Sizes>,
    duplicates: Vec<Duplicate>,
    /// Ranked from the heaviest.
    weights: Vec<Weight>,
    /// Ranked from the largest.
    heavy: Vec<Heavy>,
}

pub fn run(ctx: &Context, options: &Options) -> Result<Outcome, Error> {
    let (graph, metadata, platform) = load(ctx, options.target.as_deref())?;
    let dirs = cargo_dirs::build_dirs(&metadata)?;
    let sizes = units::measure(&graph, &[dirs.build, dirs.target]);
    let analysis = analyze(graph, platform, sizes);
    let text = if ctx.json {
        to_json_text(&document(&analysis))
    } else {
        render(&analysis, options.top, true)
    };
    ui::print(&text)?;
    Ok(if analysis.duplicates.is_empty() {
        Outcome::Clean
    } else {
        Outcome::Findings
    })
}

/// Counts duplicate versions and finds the heaviest dependency for the host platform.
/// The build directory is not read, so the heaviest dependency is the one with the most
/// exclusive crates.
#[allow(dead_code, reason = "read by `descale report` for its dependency summary")]
pub fn summarize(ctx: &Context) -> Result<Summary, Error> {
    let (graph, _, _) = load(ctx, None)?;
    Ok(summary(&graph))
}

#[allow(dead_code, reason = "read by `descale report` for its dependency summary")]
fn summary(graph: &Graph) -> Summary {
    let duplicates = graph.duplicates();
    let mut weights = graph.weights();
    rank_weights(graph, &mut weights, None);
    Summary {
        crates_with_several_versions: duplicates.len(),
        duplicate_versions: duplicates.iter().map(|d| d.versions.len() - 1).sum(),
        heaviest: weights.iter().find(|w| w.kind != DepKind::Dev).map(|weight| {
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

fn load(ctx: &Context, target: Option<&str>) -> Result<(Graph, Value, Option<String>), Error> {
    let platform = match target {
        Some(ALL_TARGETS) => None,
        Some(triple) => Some(triple.to_owned()),
        None => Some(cargo_dirs::host_triple(&ctx.dir)?),
    };
    let metadata = cargo_dirs::resolve_graph(&ctx.dir, platform.as_deref())?;
    let cfg = platform.as_deref().and_then(|triple| {
        cargo_dirs::target_cfg(&ctx.dir, triple).map(|printed| TargetCfg::parse(triple, &printed))
    });
    let graph = Graph::parse(&metadata, cfg.as_ref())?;
    Ok((graph, metadata, platform))
}

fn analyze(graph: Graph, platform: Option<String>, sizes: Option<Sizes>) -> Analysis {
    let duplicates = graph.duplicates();
    let mut weights = graph.weights();
    rank_weights(&graph, &mut weights, sizes.as_ref());

    let reachable = graph.reachable(true);
    let mut heavy: Vec<Heavy> = graph
        .packages
        .iter()
        .enumerate()
        .filter(|(index, package)| {
            reachable[*index] && !package.member && (package.proc_macro || package.build_script)
        })
        .map(|(package, _)| Heavy {
            package,
            bytes: sizes.as_ref().map(|sizes| sizes.packages[package]),
            dependencies: graph.dependencies_of(package).len(),
        })
        .collect();
    heavy.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| b.dependencies.cmp(&a.dependencies))
            .then_with(|| graph.packages[a.package].name.cmp(&graph.packages[b.package].name))
    });
    Analysis {
        graph,
        platform,
        sizes,
        duplicates,
        weights,
        heavy,
    }
}

fn bytes_of(sizes: &Sizes, packages: &[usize]) -> u64 {
    packages.iter().map(|&package| sizes.packages[package]).sum()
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
        key(b)
            .cmp(&key(a))
            .then_with(|| graph.packages[a.package].name.cmp(&graph.packages[b.package].name))
    });
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn render(analysis: &Analysis, top: usize, color: bool) -> String {
    let styles = Styles::new(color);
    let graph = &analysis.graph;
    let sizes = analysis.sizes.as_ref();
    let mut out = String::new();

    let duplicates = match analysis.duplicates.len() {
        0 => "No crate compiled in several versions".to_owned(),
        count => format!("{} compiled in several versions", plural(count, "crate", "crates")),
    };
    let heaviest = match analysis.weights.iter().find(|w| w.kind != DepKind::Dev) {
        None => ", no dependencies".to_owned(),
        Some(weight) => {
            let only = match sizes {
                Some(sizes) => format_bytes(bytes_of(sizes, &weight.exclusive)),
                None => weight.exclusive.len().to_string(),
            };
            format!(
                ", heaviest dependency: {} ({}, {only} only it needs)",
                graph.packages[weight.package].name,
                plural(weight.transitive.len(), "crate", "crates"),
            )
        }
    };
    let style = if analysis.duplicates.is_empty() { styles.headline } else { styles.warn };
    let _ = writeln!(
        out,
        "{}{}",
        styles.paint(style, &duplicates),
        styles.paint(styles.headline, &heaviest)
    );

    duplicate_section(&mut out, analysis, top, &styles);
    weight_section(&mut out, analysis, top, &styles);
    heavy_section(&mut out, analysis, top, &styles);

    let mut notes = Vec::new();
    match sizes {
        None => notes.push("No build directory found, so sizes are left out. Build the workspace to see them.".to_owned()),
        Some(sizes) if sizes.unreadable > 0 => notes.push(format!(
            "{} could not be read, so sizes may be too low.",
            plural(sizes.unreadable as usize, "entry", "entries")
        )),
        Some(_) => {}
    }
    if let Some(platform) = &analysis.platform {
        notes.push(format!(
            "Only dependencies used on {platform} are counted, pass `--target {ALL_TARGETS}` to count every platform."
        ));
    }
    if !notes.is_empty() {
        let _ = writeln!(out);
    }
    for note in notes {
        let _ = writeln!(out, "{}", styles.paint(styles.dim, &note));
    }
    out
}

fn more(out: &mut String, hidden: usize, one: &str, many: &str) {
    if hidden > 0 {
        let _ = writeln!(out, "  and {hidden} more {}", if hidden == 1 { one } else { many });
    }
}

/// Writes a table, leaving out the column at `drop`.
fn table(
    out: &mut String,
    header: &[&str],
    rows: Vec<Vec<String>>,
    right: &[bool],
    drop: Option<usize>,
    styles: &Styles,
) {
    fn emit<const N: usize>(
        out: &mut String,
        header: &[&str],
        rows: Vec<Vec<String>>,
        right: &[bool],
        styles: &Styles,
    ) {
        let header: [&str; N] = std::array::from_fn(|i| header[i]);
        let right: [bool; N] = std::array::from_fn(|i| right[i]);
        let rows: Vec<[String; N]> = rows
            .into_iter()
            .map(|mut row| std::array::from_fn(|i| std::mem::take(&mut row[i])))
            .collect();
        ui::table(out, &header, &rows, &right, styles);
    }
    let keep = |index: &usize| Some(*index) != drop;
    let header: Vec<&str> = (0..header.len()).filter(keep).map(|i| header[i]).collect();
    let right: Vec<bool> = (0..right.len()).filter(keep).map(|i| right[i]).collect();
    let rows: Vec<Vec<String>> = rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .enumerate()
                .filter(|(i, _)| keep(i))
                .map(|(_, cell)| cell)
                .collect()
        })
        .collect();
    match header.len() {
        3 => emit::<3>(out, &header, rows, &right, styles),
        4 => emit::<4>(out, &header, rows, &right, styles),
        5 => emit::<5>(out, &header, rows, &right, styles),
        _ => emit::<6>(out, &header, rows, &right, styles),
    }
}

fn duplicate_section(out: &mut String, analysis: &Analysis, top: usize, styles: &Styles) {
    if analysis.duplicates.is_empty() {
        return;
    }
    let graph = &analysis.graph;
    let sizes = analysis.sizes.as_ref();
    let duplicated: BTreeSet<&str> = analysis.duplicates.iter().map(|d| d.name.as_str()).collect();
    let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Duplicate versions"));
    let mut rows = Vec::new();
    let mut unmatched = Vec::new();
    for duplicate in analysis.duplicates.iter().take(top) {
        for (position, version) in duplicate.versions.iter().enumerate() {
            let package = &graph.packages[version.package];
            let mut label = package.version.clone();
            if let Some(source) = package.source_label() {
                let _ = write!(label, " ({source})");
            }
            if version.dev_only {
                label.push_str(" dev");
            }
            rows.push(vec![
                if position == 0 { duplicate.name.clone() } else { String::new() },
                label,
                sizes.map_or_else(String::new, |sizes| format_bytes(sizes.packages[version.package])),
                path_text(graph, &version.path, &duplicated),
                fix_text(graph, &version.cause),
            ]);
        }
        if let Some(bytes) = sizes.and_then(|sizes| sizes.by_name.get(&duplicate.name)) {
            unmatched.push(format!(
                "  {} of {} builds could not be matched to a version and are not in the sizes above.",
                format_bytes(*bytes),
                duplicate.name
            ));
        }
    }
    table(
        out,
        &["CRATE", "VERSION", "SIZE", "PULLED IN BY", "FIX"],
        rows,
        &[false, false, true, false, false],
        sizes.is_none().then_some(2),
        styles,
    );
    more(out, analysis.duplicates.len().saturating_sub(top), "crate", "crates");
    for line in unmatched {
        let _ = writeln!(out, "{}", styles.paint(styles.dim, &line));
    }
}

fn weight_section(out: &mut String, analysis: &Analysis, top: usize, styles: &Styles) {
    if analysis.weights.is_empty() {
        return;
    }
    let graph = &analysis.graph;
    let sizes = analysis.sizes.as_ref();
    let mut seen = BTreeSet::new();
    let repeated: BTreeSet<&str> = analysis
        .weights
        .iter()
        .map(|w| graph.packages[w.package].name.as_str())
        .filter(|name| !seen.insert(*name))
        .collect();
    let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Heaviest dependencies"));
    let rows = analysis
        .weights
        .iter()
        .take(top)
        .map(|weight| {
            let package = &graph.packages[weight.package];
            let name = if repeated.contains(package.name.as_str()) {
                format!("{} {}", package.name, package.version)
            } else {
                package.name.clone()
            };
            vec![
                name,
                weight.kind.label().to_owned(),
                weight.transitive.len().to_string(),
                weight.exclusive.len().to_string(),
                sizes.map_or_else(String::new, |sizes| format_bytes(bytes_of(sizes, &weight.exclusive))),
                proc_macros(graph, &weight.exclusive).to_string(),
            ]
        })
        .collect();
    table(
        out,
        &["DEPENDENCY", "KIND", "CRATES", "ONLY IT NEEDS", "SIZE", "PROC MACROS"],
        rows,
        &[false, false, true, true, true, true],
        sizes.is_none().then_some(4),
        styles,
    );
    more(out, analysis.weights.len().saturating_sub(top), "dependency", "dependencies");
}

fn heavy_section(out: &mut String, analysis: &Analysis, top: usize, styles: &Styles) {
    if analysis.heavy.is_empty() {
        return;
    }
    let graph = &analysis.graph;
    let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Heavy proc macros and build scripts"));
    let rows = analysis
        .heavy
        .iter()
        .take(top)
        .map(|heavy| {
            let package = &graph.packages[heavy.package];
            vec![
                format!("{} {}", package.name, package.version),
                heavy_kind(package).to_owned(),
                heavy.bytes.map_or_else(String::new, format_bytes),
                heavy.dependencies.to_string(),
            ]
        })
        .collect();
    table(
        out,
        &["CRATE", "KIND", "SIZE", "DEPENDENCIES"],
        rows,
        &[false, false, true, true],
        analysis.sizes.is_none().then_some(2),
        styles,
    );
    more(out, analysis.heavy.len().saturating_sub(top), "crate", "crates");
}

fn proc_macros(graph: &Graph, packages: &[usize]) -> usize {
    packages.iter().filter(|&&p| graph.packages[p].proc_macro).count()
}

fn heavy_kind(package: &Package) -> &'static str {
    match (package.proc_macro, package.build_script) {
        (true, true) => "proc macro, build script",
        (true, false) => "proc macro",
        _ => "build script",
    }
}

/// `app -> reqwest -> ... -> h2 -> indexmap 1.9.3`, with versions on the last package and on
/// packages whose name has several versions.
fn path_text(graph: &Graph, path: &[usize], duplicated: &BTreeSet<&str>) -> String {
    let label = |position: usize, package: usize| {
        let package = &graph.packages[package];
        if position + 1 == path.len() || (!package.member && duplicated.contains(package.name.as_str())) {
            format!("{} {}", package.name, package.version)
        } else {
            package.name.clone()
        }
    };
    let mut parts: Vec<String> = path.iter().enumerate().map(|(i, &p)| label(i, p)).collect();
    if parts.len() > MAX_PATH_LEN {
        let tail = parts.split_off(parts.len() - 2);
        parts.truncate(2);
        parts.push("...".to_owned());
        parts.extend(tail);
    }
    parts.join(" -> ")
}

fn names(graph: &Graph, packages: &[usize]) -> String {
    packages
        .iter()
        .map(|&p| graph.packages[p].name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn fix_text(graph: &Graph, cause: &Cause) -> String {
    match cause {
        Cause::Newest => String::new(),
        Cause::Deeper => "deeper in the tree".to_owned(),
        Cause::Fixable { members, dependencies } => {
            let mut parts = Vec::new();
            if !dependencies.is_empty() {
                parts.push(format!("upgrade {}", names(graph, dependencies)));
            }
            if !members.is_empty() {
                parts.push(format!("raise the requirement in {}", names(graph, members)));
            }
            parts.join(" and ")
        }
    }
}

fn document(analysis: &Analysis) -> Value {
    let graph = &analysis.graph;
    let sizes = analysis.sizes.as_ref();
    let list = |packages: &[usize]| -> Vec<Value> {
        packages
            .iter()
            .map(|&p| json!({"name": graph.packages[p].name, "version": graph.packages[p].version}))
            .collect()
    };
    let set_bytes = |packages: &[usize]| sizes.map(|sizes| bytes_of(sizes, packages));

    let duplicates: Vec<Value> = analysis
        .duplicates
        .iter()
        .map(|duplicate| {
            let versions: Vec<Value> = duplicate
                .versions
                .iter()
                .map(|version| {
                    let package = &graph.packages[version.package];
                    let (fix, members, dependencies) = match &version.cause {
                        Cause::Newest => (Value::Null, Vec::new(), Vec::new()),
                        Cause::Deeper => (json!("deeper"), Vec::new(), Vec::new()),
                        Cause::Fixable { members, dependencies } => {
                            let kind = if dependencies.is_empty() { "workspace" } else { "direct_dependency" };
                            (json!(kind), list(members), list(dependencies))
                        }
                    };
                    json!({
                        "version": package.version,
                        "id": package.id,
                        "source": package.source,
                        "bytes": sizes.map(|sizes| sizes.packages[version.package]),
                        "dev_only": version.dev_only,
                        "path": list(&version.path),
                        "dependents": list(&version.dependents),
                        "fix": fix,
                        "raise_requirement_in": members,
                        "upgrade": dependencies,
                    })
                })
                .collect();
            json!({
                "name": duplicate.name,
                "versions": versions,
                "unmatched_bytes": sizes.map(|sizes| sizes.by_name.get(&duplicate.name).copied().unwrap_or(0)),
            })
        })
        .collect();
    let dependencies: Vec<Value> = analysis
        .weights
        .iter()
        .map(|weight| {
            let package = &graph.packages[weight.package];
            json!({
                "name": package.name,
                "version": package.version,
                "id": package.id,
                "kind": weight.kind.label(),
                "used_by": list(&weight.members),
                "transitive_crates": weight.transitive.len(),
                "exclusive_crates": weight.exclusive.len(),
                "transitive_bytes": set_bytes(&weight.transitive),
                "exclusive_bytes": set_bytes(&weight.exclusive),
                "transitive_proc_macros": proc_macros(graph, &weight.transitive),
                "exclusive_proc_macros": proc_macros(graph, &weight.exclusive),
            })
        })
        .collect();
    let heavy: Vec<Value> = analysis
        .heavy
        .iter()
        .map(|heavy| {
            let package = &graph.packages[heavy.package];
            json!({
                "name": package.name,
                "version": package.version,
                "id": package.id,
                "proc_macro": package.proc_macro,
                "build_script": package.build_script,
                "bytes": heavy.bytes,
                "dependencies": heavy.dependencies,
            })
        })
        .collect();
    json!({
        "command": "deps",
        "schema": 1,
        "platform": analysis.platform,
        "build_directory_found": sizes.is_some(),
        "duplicate_crates": analysis.duplicates.len(),
        "duplicate_versions": analysis.duplicates.iter().map(|d| d.versions.len() - 1).sum::<usize>(),
        "duplicates": duplicates,
        "dependencies": dependencies,
        "proc_macros_and_build_scripts": heavy,
        "unreadable_entries": sizes.map_or(0, |sizes| sizes.unreadable),
    })
}

#[cfg(test)]
mod tests {
    use super::graph::Graph;
    use super::graph::tests::metadata;
    use super::{Heaviest, analyze, document, render, summary};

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
        let analysis = analyze(graph(), Some("aarch64-apple-darwin".to_owned()), None);
        let text = render(&analysis, 1, false);
        assert_eq!(
            text.lines().next(),
            Some("1 crate compiled in several versions, heaviest dependency: big (3 crates, 3 only it needs)")
        );
        assert!(text.contains("app -> big -> leaf 1.0.0"), "{text}");
        assert!(text.contains("upgrade big"), "{text}");
        assert!(text.contains("and 2 more dependencies"), "{text}");
        assert!(text.contains("derive_macros 1.0.0  proc macro"), "{text}");
        assert!(!text.contains("SIZE"), "{text}");

        let json = document(&analysis);
        assert_eq!(json["command"], "deps");
        assert_eq!(json["duplicates"][0]["versions"][0]["fix"], "direct_dependency");
        assert!(json["dependencies"][0]["exclusive_bytes"].is_null());
    }
}
