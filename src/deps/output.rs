//! Text and JSON output of `descale deps`.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde_json::{Value, json};

use super::graph::{Cause, DepKind, Graph, Package};
use super::platform::Origin;
use super::registry::Release;
use super::{Analysis, bytes_of};
use crate::ui::{self, Styles, format_bytes};

/// Paths longer than this many characters lose packages in the middle.
const MAX_PATH_CHARS: usize = 56;

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

pub(super) fn render(analysis: &Analysis, top: usize, color: bool) -> String {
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
    split_section(&mut out, analysis, top, &styles);
    weight_section(&mut out, analysis, top, &styles);
    heavy_section(&mut out, analysis, top, &styles);

    let _ = writeln!(out);
    for note in notes(analysis) {
        let _ = writeln!(out, "{}", styles.paint(styles.dim, &note));
    }
    out
}

fn notes(analysis: &Analysis) -> Vec<String> {
    let mut notes = analysis.notes.clone();
    match &analysis.sizes {
        None => notes.push("No build directory found, so sizes are left out. Build the workspace to see them.".to_owned()),
        Some(sizes) => {
            let dirs: Vec<String> = sizes.dirs.iter().map(|dir| dir.display().to_string()).collect();
            let profiles: Vec<&str> = sizes.profiles.iter().map(String::as_str).collect();
            let profiles = if profiles.is_empty() { "no profile".to_owned() } else { profiles.join(", ") };
            notes.push(format!(
                "Sizes cover the profiles {profiles} in {}. Other workspaces that share this directory add their builds of the same package versions.",
                dirs.join(" and ")
            ));
            if analysis.platform.is_cross() {
                notes.push(
                    "Host builds of build scripts, proc macros and the crates they need are included from the profile directories next to the target directories."
                        .to_owned(),
                );
            }
            if sizes.unattributed > 0 {
                notes.push(format!(
                    "{} of builds belong to no package of the current Cargo.lock, such as versions that are no longer locked.",
                    format_bytes(sizes.unattributed)
                ));
            }
            if sizes.unreadable > 0 {
                notes.push(format!(
                    "{} {} could not be read, so sizes may be too low.",
                    sizes.unreadable,
                    if sizes.unreadable == 1 { "entry" } else { "entries" }
                ));
            }
        }
    }
    if !analysis.from_tree {
        notes.push(
            "Only version duplicates are shown. Run `descale cache why` to find crates rebuilt with different features."
                .to_owned(),
        );
    }
    notes.push(analysis.platform.describe());
    notes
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

/// `name version`, followed by the source when it is not crates.io.
fn label(package: &Package, with_version: bool) -> String {
    let mut text = package.name.clone();
    if with_version {
        let _ = write!(text, " {}", package.version);
    }
    if let Some(source) = package.source_label() {
        let _ = write!(text, " ({source})");
    }
    text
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
            let mut text = package.version.clone();
            if let Some(source) = package.source_label() {
                let _ = write!(text, " ({source})");
            }
            if version.dev_only {
                text.push_str(" dev");
            }
            rows.push(vec![
                if position == 0 { duplicate.name.clone() } else { String::new() },
                text,
                sizes.map_or_else(String::new, |sizes| format_bytes(sizes.packages[version.package])),
                path_text(graph, &version.path, &duplicated),
                fix_text(analysis, version.package, &version.cause),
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

fn split_section(out: &mut String, analysis: &Analysis, top: usize, styles: &Styles) {
    if analysis.splits.is_empty() {
        return;
    }
    let graph = &analysis.graph;
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Compiled several times with different features")
    );
    let rows = analysis
        .splits
        .iter()
        .take(top)
        .map(|split| {
            vec![
                label(&graph.packages[split.package], true),
                split.feature_sets.to_string(),
                split.builds.map_or_else(String::new, |builds| builds.to_string()),
                split.bytes.map_or_else(String::new, format_bytes),
            ]
        })
        .collect();
    let drop = analysis.sizes.is_none();
    if drop {
        table(out, &["CRATE", "FEATURE SETS"], rows, &[false, true], None, styles);
    } else {
        table(
            out,
            &["CRATE", "FEATURE SETS", "BUILDS", "SIZE"],
            rows,
            &[false, true, true, true],
            None,
            styles,
        );
    }
    more(out, analysis.splits.len().saturating_sub(top), "crate", "crates");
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
            vec![
                label(package, repeated.contains(package.name.as_str())),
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
                label(package, true),
                heavy_kind(package).to_owned(),
                heavy.bytes.map_or_else(String::new, format_bytes),
                heavy.dependencies.to_string(),
            ]
        })
        .collect();
    table(
        out,
        &["CRATE", "KIND", "SIZE", "NEEDS FIRST"],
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
/// packages whose name has several versions. Packages in the middle give way to `...` until
/// the text fits in [`MAX_PATH_CHARS`].
fn path_text(graph: &Graph, path: &[usize], duplicated: &BTreeSet<&str>) -> String {
    let label = |position: usize, package: usize| {
        let package = &graph.packages[package];
        if position + 1 == path.len() || (!package.member && duplicated.contains(package.name.as_str())) {
            format!("{} {}", package.name, package.version)
        } else {
            package.name.clone()
        }
    };
    let parts: Vec<String> = path.iter().enumerate().map(|(i, &p)| label(i, p)).collect();
    let join = |kept: &[&str]| kept.join(" -> ");
    let all: Vec<&str> = parts.iter().map(String::as_str).collect();
    if join(&all).chars().count() <= MAX_PATH_CHARS || parts.len() <= 2 {
        return join(&all);
    }
    // Keeps the first package and drops packages after it until the rest fits.
    for skip in 1..parts.len() - 1 {
        let mut kept = vec![all[0], "..."];
        kept.extend_from_slice(&all[1 + skip..]);
        if join(&kept).chars().count() <= MAX_PATH_CHARS || kept.len() <= 3 {
            return join(&kept);
        }
    }
    join(&all)
}

fn names(graph: &Graph, packages: &[usize]) -> String {
    packages
        .iter()
        .map(|&p| graph.packages[p].name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// How the version `package` could leave the graph.
fn fix_text(analysis: &Analysis, package: usize, cause: &Cause) -> String {
    let graph = &analysis.graph;
    match cause {
        Cause::Newest => String::new(),
        Cause::Deeper => "deeper in the tree".to_owned(),
        Cause::Fixable { members, dependencies } => {
            let mut upgrade = Vec::new();
            let mut latest = Vec::new();
            let mut unknown = Vec::new();
            for &dependency in dependencies {
                match analysis.releases.get(&dependency) {
                    Some(Release::Newer(version)) => {
                        upgrade.push(format!("{} to {version}", graph.packages[dependency].name));
                    }
                    Some(Release::Latest) => latest.push(dependency),
                    _ => unknown.push(dependency),
                }
            }
            let mut parts = Vec::new();
            if !upgrade.is_empty() {
                parts.push(format!("upgrade {}", upgrade.join(", ")));
            }
            if !latest.is_empty() {
                parts.push(format!("held back by {}", names(graph, &latest)));
            }
            if !unknown.is_empty() {
                parts.push(format!("held back by {}, check for a newer release", names(graph, &unknown)));
            }
            if !members.is_empty() {
                if graph.packages[package].source.is_none() {
                    parts.push(format!("path dependency of {}", names(graph, members)));
                } else {
                    parts.push(format!("raise the requirement in {}", names(graph, members)));
                }
            }
            parts.join(" and ")
        }
    }
}

pub(super) fn document(analysis: &Analysis) -> Value {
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
                            let upgrade = dependencies
                                .iter()
                                .map(|&d| {
                                    let release = analysis.releases.get(&d);
                                    json!({
                                        "name": graph.packages[d].name,
                                        "version": graph.packages[d].version,
                                        "newer_release": match release {
                                            Some(Release::Newer(version)) => json!(version),
                                            _ => Value::Null,
                                        },
                                        "index_checked": matches!(release, Some(Release::Newer(_) | Release::Latest)),
                                    })
                                })
                                .collect();
                            (json!(kind), list(members), upgrade)
                        }
                    };
                    let path_dependency = package.source.is_none();
                    json!({
                        "version": package.version,
                        "id": package.id,
                        "source": package.source,
                        "bytes": sizes.map(|sizes| sizes.packages[version.package]),
                        "dev_only": version.dev_only,
                        "path": list(&version.path),
                        "dependents": list(&version.dependents),
                        "fix": fix,
                        "raise_requirement_in": if path_dependency { Vec::new() } else { members.clone() },
                        "path_dependency_of": if path_dependency { members } else { Vec::new() },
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
    let splits: Vec<Value> = analysis
        .splits
        .iter()
        .map(|split| {
            let package = &graph.packages[split.package];
            json!({
                "name": package.name,
                "version": package.version,
                "id": package.id,
                "feature_sets": split.feature_sets,
                "library_builds": split.builds,
                "library_bytes": split.bytes,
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
                "source": package.source,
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
                "compile_time_dependencies": heavy.dependencies,
            })
        })
        .collect();
    let origin = match &analysis.platform.origin {
        Origin::Option => "option",
        Origin::Environment => "environment",
        Origin::Config(_) => "config",
        Origin::Host => "host",
    };
    json!({
        "command": "deps",
        "schema": 1,
        "platform": analysis.platform.triple,
        "platform_origin": origin,
        "graph_source": if analysis.from_tree { "cargo tree" } else { "cargo metadata" },
        "build_directory_found": sizes.is_some(),
        "directories": sizes.map(|sizes| sizes.dirs.iter().map(|dir| dir.display().to_string()).collect::<Vec<_>>()),
        "profiles": sizes.map(|sizes| sizes.profiles.iter().cloned().collect::<Vec<_>>()),
        "duplicate_crates": analysis.duplicates.len(),
        "duplicate_versions": analysis.duplicates.iter().map(|d| d.versions.len() - 1).sum::<usize>(),
        "duplicates": duplicates,
        "feature_splits": splits,
        "dependencies": dependencies,
        "proc_macros_and_build_scripts": heavy,
        "unattributed_bytes": sizes.map(|sizes| sizes.unattributed),
        "unreadable_entries": sizes.map_or(0, |sizes| sizes.unreadable),
        "notes": notes(analysis),
    })
}
