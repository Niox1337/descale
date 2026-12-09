//! Text and JSON output of `descale deps`.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde_json::{Value, json};

use super::graph::{Cause, DepKind, Graph, Package};
use super::platform::Origin;
use super::registry::Release;
use super::units::Sizes;
use super::{Analysis, Split, bytes_of};
use crate::ui::{self, Styles, format_bytes};

/// Paths longer than this many characters lose packages in the middle.
const MAX_PATH_CHARS: usize = 56;

/// Notes are wrapped to this many characters.
const NOTE_WIDTH: usize = 100;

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
        count => format!(
            "{} compiled in several versions",
            plural(count, "crate", "crates")
        ),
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
    let style = if analysis.duplicates.is_empty() {
        styles.headline
    } else {
        styles.warn
    };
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
        for line in wrap(&note, NOTE_WIDTH) {
            let _ = writeln!(out, "{}", styles.paint(styles.dim, &line));
        }
    }
    out
}

/// Breaks `text` at spaces into lines of at most `width` characters. A word longer than
/// `width` gets a line of its own.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// The sum of the bytes attributed to packages.
fn attributed(sizes: &Sizes) -> u64 {
    sizes.packages.iter().sum()
}

fn notes(analysis: &Analysis) -> Vec<String> {
    let mut notes = analysis.notes.clone();
    match &analysis.sizes {
        None => notes.push(
            "No build directory found, so sizes are left out. Build the workspace to see them."
                .to_owned(),
        ),
        Some(sizes) => {
            let dirs: Vec<String> = sizes
                .dirs
                .iter()
                .map(|dir| dir.display().to_string())
                .collect();
            let profiles: Vec<&str> = sizes.profiles.iter().map(String::as_str).collect();
            let profiles = if profiles.is_empty() {
                "no profile".to_owned()
            } else {
                profiles.join(", ")
            };
            notes.push(format!(
                "Sizes cover the profiles {profiles} in {}, which holds {} in all, {} of it in builds of the packages above. Incremental caches and the copies of final artifacts belong to no package and only count in the total.",
                dirs.join(" and "),
                format_bytes(sizes.total),
                format_bytes(attributed(sizes)),
            ));
            if sizes.outside_workspace {
                notes.push(
                    "The build directory lies outside the workspace. Other workspaces that build into it add their builds of the same package versions."
                        .to_owned(),
                );
            }
            if analysis.platform.is_cross() {
                notes.push(
                    "Host builds of build scripts, proc macros and the crates they need are included from the profile directories next to the target directories."
                        .to_owned(),
                );
            }
            if sizes.unattributed > 0 {
                notes.push(format!(
                    "{} of builds belong to no package of this graph, such as versions that are no longer locked, removed members or builds of other workspaces.",
                    format_bytes(sizes.unattributed)
                ));
            }
            if sizes.unreadable > 0 {
                notes.push(format!(
                    "{} {} could not be read, so sizes may be too low.",
                    sizes.unreadable,
                    if sizes.unreadable == 1 {
                        "entry"
                    } else {
                        "entries"
                    }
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
    if !analysis.weights.is_empty() {
        notes.push(
            "ONLY IT NEEDS counts the crates only reachable through a dependency. Removing it can drop a few more crates when features it enables pull them in."
                .to_owned(),
        );
    }
    notes.push(analysis.platform.describe());
    notes
}

fn more(out: &mut String, hidden: usize, one: &str, many: &str) {
    if hidden > 0 {
        let _ = writeln!(
            out,
            "  and {hidden} more {}",
            if hidden == 1 { one } else { many }
        );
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
    ui::table(out, &header, &rows, &right, styles);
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
    let duplicated: BTreeSet<&str> = analysis
        .duplicates
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Duplicate versions")
    );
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
                if position == 0 {
                    duplicate.name.clone()
                } else {
                    String::new()
                },
                text,
                sizes.map_or_else(String::new, |sizes| {
                    format_bytes(sizes.packages[version.package])
                }),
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
    more(
        out,
        analysis.duplicates.len().saturating_sub(top),
        "crate",
        "crates",
    );
    for line in unmatched {
        let _ = writeln!(out, "{}", styles.paint(styles.dim, &line));
    }
}

fn split_section(out: &mut String, analysis: &Analysis, top: usize, styles: &Styles) {
    if analysis.splits.is_empty() {
        return;
    }
    let graph = &analysis.graph;
    let (features, twice): (Vec<&Split>, Vec<&Split>) = analysis
        .splits
        .iter()
        .partition(|split| split.feature_sets > 1);
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Compiled several times")
    );
    if !features.is_empty() {
        let rows: Vec<Vec<String>> = features
            .iter()
            .take(top)
            .map(|split| {
                vec![
                    label(&graph.packages[split.package], true),
                    split.feature_sets.to_string(),
                    split
                        .builds
                        .map_or_else(String::new, |builds| builds.to_string()),
                    split.bytes.map_or_else(String::new, format_bytes),
                ]
            })
            .collect();
        let header = ["CRATE", "FEATURE SETS", "BUILDS", "SIZE"];
        let columns = if analysis.sizes.is_none() { 2 } else { 4 };
        ui::table(
            out,
            &header[..columns],
            &rows,
            &[false, true, true, true],
            styles,
        );
        more(out, features.len().saturating_sub(top), "crate", "crates");
    }
    if !twice.is_empty() {
        let bytes: u64 = twice.iter().filter_map(|split| split.bytes).sum();
        let names: Vec<&str> = twice
            .iter()
            .map(|split| graph.packages[split.package].name.as_str())
            .collect();
        let line = format!(
            "{} built more than once with the same features, for build scripts and for the target or with different flags ({} in all builds, `descale cache why` names the cause): {}",
            plural(twice.len(), "crate", "crates"),
            format_bytes(bytes),
            names.join(", ")
        );
        for (index, line) in wrap(&line, NOTE_WIDTH - 2).into_iter().enumerate() {
            let indent = if index == 0 { "  " } else { "    " };
            let _ = writeln!(out, "{indent}{line}");
        }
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
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Heaviest dependencies")
    );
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
                sizes.map_or_else(String::new, |sizes| {
                    format_bytes(bytes_of(sizes, &weight.exclusive))
                }),
                proc_macros(graph, &weight.exclusive).to_string(),
            ]
        })
        .collect();
    table(
        out,
        &[
            "DEPENDENCY",
            "KIND",
            "CRATES",
            "ONLY IT NEEDS",
            "SIZE",
            "PROC MACROS",
        ],
        rows,
        &[false, false, true, true, true, true],
        sizes.is_none().then_some(4),
        styles,
    );
    more(
        out,
        analysis.weights.len().saturating_sub(top),
        "dependency",
        "dependencies",
    );
}

fn heavy_section(out: &mut String, analysis: &Analysis, top: usize, styles: &Styles) {
    if analysis.heavy.is_empty() {
        return;
    }
    let graph = &analysis.graph;
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Heavy proc macros and build scripts")
    );
    let rows = analysis
        .heavy
        .iter()
        .take(top)
        .map(|heavy| {
            let package = &graph.packages[heavy.package];
            vec![
                label(package, true),
                if heavy.dev_only {
                    format!("{}, dev only", heavy_kind(package))
                } else {
                    heavy_kind(package).to_owned()
                },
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
    more(
        out,
        analysis.heavy.len().saturating_sub(top),
        "crate",
        "crates",
    );
}

fn proc_macros(graph: &Graph, packages: &[usize]) -> usize {
    packages
        .iter()
        .filter(|&&p| graph.packages[p].proc_macro)
        .count()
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
        if position + 1 == path.len()
            || (!package.member && duplicated.contains(package.name.as_str()))
        {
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
    let old = &graph.packages[package];
    match cause {
        Cause::Newest => String::new(),
        Cause::Deeper { through } => {
            let mut all: Vec<&str> = through
                .iter()
                .map(|&p| graph.packages[p].name.as_str())
                .collect();
            all.dedup();
            let shown: Vec<&str> = all.iter().take(2).copied().collect();
            let rest = all.len().saturating_sub(shown.len());
            let mut text = format!("also needed by {}", shown.join(", "));
            if rest > 0 {
                let _ = write!(text, " and {rest} more");
            }
            text.push_str(", not direct dependencies");
            text
        }
        Cause::Fixable {
            members,
            dependencies,
        } => {
            let mut parts = Vec::new();
            for &dependency in dependencies {
                let holder = &graph.packages[dependency];
                let name = &holder.name;
                parts.push(match analysis.releases.get(&(dependency, package)) {
                    Some(Release::Update(version)) => format!("`cargo update -p {name}` to {version}"),
                    Some(Release::Upgrade(version)) => format!("upgrade {name} to {version} in Cargo.toml"),
                    Some(Release::StillNeeds { release, requirement }) => {
                        format!("held back by {name}, its newest release {release} still needs {} {requirement}", old.name)
                    }
                    Some(Release::NotRegistry) if holder.source.is_none() => {
                        format!("raise the requirement in {name} (path)")
                    }
                    Some(Release::NotRegistry) => format!(
                        "held back by {name} ({}), check it for a newer release",
                        holder.source_label().unwrap_or("registry")
                    ),
                    Some(Release::Unknown) | None => format!("held back by {name}, check for a newer release"),
                });
            }
            if !members.is_empty() {
                if old.source.is_none() {
                    parts.push(format!("path dependency of {}", names(graph, members)));
                } else {
                    parts.push(format!(
                        "raise the requirement in {}",
                        names(graph, members)
                    ));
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
                        Cause::Deeper { .. } => (json!("deeper"), Vec::new(), Vec::new()),
                        Cause::Fixable { members, dependencies } => {
                            let kind = if dependencies.is_empty() { "workspace" } else { "direct_dependency" };
                            let upgrade = dependencies
                                .iter()
                                .map(|&d| {
                                    let release = analysis.releases.get(&(d, version.package));
                                    let (action, newer, requirement) = match release {
                                        Some(Release::Update(v)) => ("cargo_update", json!(v), Value::Null),
                                        Some(Release::Upgrade(v)) => ("edit_manifest", json!(v), Value::Null),
                                        Some(Release::StillNeeds { release, requirement }) => {
                                            ("held_back", json!(release), json!(requirement))
                                        }
                                        Some(Release::NotRegistry) => ("not_in_index", Value::Null, Value::Null),
                                        Some(Release::Unknown) | None => ("unknown", Value::Null, Value::Null),
                                    };
                                    json!({
                                        "name": graph.packages[d].name,
                                        "version": graph.packages[d].version,
                                        "action": action,
                                        "release": newer,
                                        "still_requires": requirement,
                                        "index_checked": release.is_some_and(Release::checked),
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
                        "needed_deeper_by": match &version.cause {
                            Cause::Deeper { through } => list(through),
                            _ => Vec::new(),
                        },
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
                "dev_only": heavy.dev_only,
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
