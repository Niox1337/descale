//! Text and JSON output of `descale cache why`.
//!
//! The JSON document has `"command": "cache why"` and `"schema": 1`. Each worktree lists the
//! packages compiled more than once with their variants and one comparison per variant with the
//! reference variant of its group, the newest one. Each comparison names its `primary_cause`, the
//! cause its bytes are counted under in `advice`. Each difference of a comparison carries
//! `field`, `old` (the value in the reference variant), `new` (the value in the other variant),
//! `via` (the packages followed from the compared units to the units that differ, where
//! `build_script_build` stands for a build script) and `cause`. The types of `old` and `new`
//! depend on `field`:
//!
//! - `features`, `dev_features`, `declared_features`: arrays of feature names, or the string
//!   Cargo wrote when it cannot be parsed.
//! - `rustflags`: arrays of strings.
//! - `rustc`, `profile`, `earlier_profile`, `build_override`, `target`, `path`, `config`:
//!   unsigned integer hashes.
//! - `compile_kind`: an unsigned integer, `0` for the host and a hash for a `--target` platform.
//! - `for_target`: the target triple of the `--target` build a host unit is compiled for, or null
//!   for a build without `--target`.
//! - `location`: profile directories as strings.
//! - `rebuilt_dependency`, `removed_dependency`: fingerprint numbers as unsigned integers, or null
//!   on the side without such a dependency. `name` holds the dependency.
//! - `dependencies`: how often the dependency in `name` appears, as unsigned integers.
//! - `unknown`: null on both sides.
//! - any other name: the raw values of an unknown fingerprint field, null where it is missing.
//!
//! `env_changes` of a comparison and `reruns` of a worktree hold environment values as strings,
//! or null for an unset variable. `other_sources` counts builds of other versions or sources of
//! a package than its newest build, which are not part of `wasted_bytes`. Sizes are integers in
//! bytes.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::diff::{
    BUILD_SCRIPT, Cause, Comparison, Difference, EnvChange, Field, Findings, OtherSource,
    PackageFinding, Rerun, Unit, normalize,
};
use super::fingerprint::{Kind, parse_feature_list};
use crate::render::Skipped;
use crate::ui::{Styles, display_path, format_bytes};
use crate::worktree::Worktree;

/// Packages shown with their own block in each worktree.
const MAX_BLOCKS: usize = 5;
/// Variants listed in one block.
const MAX_VARIANTS: usize = 4;
/// Differences listed in one block.
const MAX_DIFFERENCES: usize = 6;
/// Package names listed in one line.
const MAX_NAMES: usize = 4;
/// Feature changes listed in one line.
const MAX_FEATURES: usize = 8;
/// Build scripts listed as rerunning in one worktree.
const MAX_RERUNS: usize = 5;
/// Characters shown of a value of an unknown field or of compiler flags.
const MAX_VALUE_CHARS: usize = 60;
/// Width text is wrapped to when the terminal width is unknown.
const DEFAULT_WIDTH: usize = 100;
/// Narrowest width text is wrapped to.
const MIN_WIDTH: usize = 40;

/// Start of the line that describes environment changes between build script runs.
const ENV_PREFIX: &str = "Environment of its build script differs between copies";

/// One analyzed worktree.
#[derive(Debug)]
pub struct Entry {
    pub worktree: Worktree,
    pub build_dir: PathBuf,
    /// Index of an earlier entry that uses the same build directory.
    pub shared_with: Option<usize>,
    pub units: Vec<Unit>,
    pub findings: Findings,
}

/// Everything the command prints.
pub struct Why<'a> {
    pub entries: &'a [Entry],
    pub skipped: &'a [Skipped],
    pub package: Option<&'a str>,
    pub home: Option<&'a Path>,
}

/// The width of the terminal from `COLUMNS`, or [`DEFAULT_WIDTH`].
pub fn terminal_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_WIDTH)
        .max(MIN_WIDTH)
}

impl Why<'_> {
    pub fn wasted(&self) -> u64 {
        self.entries.iter().map(|entry| entry.findings.wasted).sum()
    }

    /// Distinct names of the packages compiled more than once.
    fn package_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .entries
            .iter()
            .flat_map(|entry| &entry.findings.packages)
            .map(|finding| normalize(&finding.name))
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Distinct packages whose build script the current environment reruns.
    fn rerun_packages(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .entries
            .iter()
            .flat_map(|entry| &entry.findings.reruns)
            .map(|rerun| rerun.package.clone())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    pub fn has_findings(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| !entry.findings.packages.is_empty() || !entry.findings.reruns.is_empty())
    }

    /// Whether any worktree has a unit of the requested package, true without a package filter.
    pub fn package_found(&self) -> bool {
        self.package.is_none()
            || self
                .entries
                .iter()
                .any(|entry| entry.findings.package_found)
    }

    /// Packages per cause over all worktrees, largest waste first, with the bytes of the
    /// comparisons whose primary cause it is. The bytes of all causes add up to the waste.
    fn advice(&self) -> BTreeMap<Cause, (Vec<String>, u64)> {
        let mut findings: Vec<(&Entry, &PackageFinding)> = self
            .entries
            .iter()
            .flat_map(|entry| {
                entry
                    .findings
                    .packages
                    .iter()
                    .map(move |finding| (entry, finding))
            })
            .collect();
        findings.sort_by(|a, b| {
            b.1.wasted
                .cmp(&a.1.wasted)
                .then_with(|| a.1.name.cmp(&b.1.name))
        });
        let mut advice: BTreeMap<Cause, (Vec<String>, u64)> = BTreeMap::new();
        for (entry, finding) in findings {
            for cause in finding.causes() {
                let (names, _) = advice.entry(cause).or_default();
                if !names.contains(&finding.name) {
                    names.push(finding.name.clone());
                }
            }
            for comparison in &finding.comparisons {
                let (names, bytes) = advice.entry(comparison.primary).or_default();
                *bytes += entry.units[comparison.other].bytes;
                if !names.contains(&finding.name) {
                    names.push(finding.name.clone());
                }
            }
        }
        let reruns = self.rerun_packages();
        if !reruns.is_empty() {
            advice.insert(Cause::Environment, (reruns, 0));
        }
        advice
    }
}

/// Renders the result as text wrapped to `width` columns. With `color` the output contains ANSI
/// escape sequences.
pub fn render(why: &Why<'_>, color: bool, width: usize) -> String {
    let styles = Styles::new(color);
    let mut out = String::new();
    let _ = writeln!(out, "{}", headline(why, &styles));

    for entry in why.entries {
        let path = display_path(&entry.worktree.path, why.home);
        let heading = match (&entry.worktree.branch, entry.worktree.detached) {
            (Some(branch), _) => format!("{path}  {branch}"),
            (None, true) => format!("{path}  (detached)"),
            (None, false) => path,
        };
        let _ = writeln!(out, "\n{}", styles.paint(styles.section, &heading));
        if let Some(owner) = entry.shared_with {
            let owner = display_path(&why.entries[owner].worktree.path, why.home);
            let _ = writeln!(out, "  Shares its build directory with {owner}, see there.");
            continue;
        }
        let build_dir = display_path(&entry.build_dir, why.home);
        if entry.units.is_empty() {
            let _ = writeln!(out, "  Nothing built yet in {build_dir}.");
            continue;
        }
        let findings = &entry.findings;
        let line = match why.package {
            Some(package) if !findings.package_found => {
                let _ = writeln!(out, "  No package named {package} in {build_dir}.");
                continue;
            }
            Some(package) if findings.packages.is_empty() => {
                format!("{package} has one build per target and mode in {build_dir}.")
            }
            Some(package) => format!(
                "{} of {package} in {build_dir} is not shared",
                format_bytes(findings.wasted)
            ),
            None if findings.packages.is_empty() => {
                format!("Every package has one build per target and mode in {build_dir}.")
            }
            None => format!(
                "{} of {build_dir} is not shared",
                format_bytes(findings.wasted)
            ),
        };
        wrap_into(&mut out, &line, 2, 4, width);
        modes_line(&mut out, findings, why.package, width);
        other_sources_line(&mut out, &findings.other_sources, width);
        if findings.incomplete > 0 {
            let line = format!(
                "{} incomplete, from an interrupted build or with an unreadable fingerprint, {}",
                plural(findings.incomplete, "unit looks", "units look"),
                format_bytes(findings.incomplete_bytes)
            );
            wrap_into(&mut out, &line, 2, 4, width);
        }
        worktree_blocks(&mut out, entry, &styles, width);
        rerun_lines(&mut out, &findings.reruns, width);
    }

    let advice = why.advice();
    if !advice.is_empty() {
        let _ = writeln!(out, "\n{}", styles.paint(styles.section, "What to do"));
        for (cause, (names, bytes)) in &advice {
            let (title, suggestion) = cause_text(*cause);
            let size = if *bytes > 0 {
                format!(", {} not shared", format_bytes(*bytes))
            } else {
                String::new()
            };
            wrap_into(
                &mut out,
                &format!("{title} for {}{size}", name_list(names)),
                2,
                4,
                width,
            );
            wrap_into(&mut out, suggestion, 4, 4, width);
        }
    }
    if !why.skipped.is_empty() {
        let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Skipped"));
        for skipped in why.skipped {
            let line = format!(
                "{}  {}",
                display_path(&skipped.path, why.home),
                skipped.reason
            );
            wrap_into(&mut out, &line, 2, 4, width);
        }
    }
    out
}

/// Appends `text` as lines of at most `width` columns, the first indented by `first` spaces and
/// the others by `rest`. A word longer than a line stays whole.
fn wrap_into(out: &mut String, text: &str, first: usize, rest: usize, width: usize) {
    let mut line = " ".repeat(first);
    let mut empty = true;
    for word in text.split(' ').filter(|word| !word.is_empty()) {
        if !empty && line.chars().count() + 1 + word.chars().count() > width {
            let _ = writeln!(out, "{line}");
            line = " ".repeat(rest);
            empty = true;
        }
        if !empty {
            line.push(' ');
        }
        line.push_str(word);
        empty = false;
    }
    let _ = writeln!(out, "{line}");
}

fn headline(why: &Why<'_>, styles: &Styles) -> String {
    let analyzed: Vec<&Entry> = why
        .entries
        .iter()
        .filter(|entry| entry.shared_with.is_none())
        .collect();
    let worktrees = plural(analyzed.len(), "worktree", "worktrees");
    if analyzed.iter().all(|entry| entry.units.is_empty()) {
        return styles.paint(
            styles.headline,
            &format!("Nothing built yet in {worktrees}"),
        );
    }
    if let Some(package) = why.package {
        if !why.package_found() {
            let text =
                format!("No package named {package} in the build directories of {worktrees}");
            return styles.paint(styles.headline, &text);
        }
    }
    let names = why.package_names();
    let reruns = why.rerun_packages();
    if names.is_empty() && reruns.is_empty() {
        let subject = match why.package {
            Some(package) => format!("Package {package} is not"),
            None => "No package is".to_owned(),
        };
        return styles.paint(
            styles.headline,
            &format!("{subject} compiled more than once in {worktrees}"),
        );
    }
    let mut parts = Vec::new();
    if !names.is_empty() {
        let affected = why
            .entries
            .iter()
            .filter(|entry| !entry.findings.packages.is_empty())
            .count();
        let verb = if names.len() == 1 { "is" } else { "are" };
        parts.push(format!(
            "{} {verb} compiled more than once in {}, {} of builds are not shared",
            plural(names.len(), "package", "packages"),
            plural(affected, "worktree", "worktrees"),
            format_bytes(why.wasted())
        ));
    }
    if !reruns.is_empty() {
        let verb = if reruns.len() == 1 { "reruns" } else { "rerun" };
        parts.push(format!(
            "{} {verb} on the next cargo build in this shell",
            plural(reruns.len(), "build script", "build scripts")
        ));
    }
    styles.paint(styles.warn, &parts.join(", and "))
}

fn modes_line(out: &mut String, findings: &Findings, package: Option<&str>, width: usize) {
    let modes: Vec<(&String, &u64)> = findings
        .modes
        .iter()
        .filter(|(_, bytes)| **bytes > 0)
        .collect();
    if modes.len() < 2 {
        return;
    }
    let mut modes = modes;
    modes.sort_by(|a, b| b.1.cmp(a.1));
    let list: Vec<String> = modes
        .iter()
        .map(|(mode, bytes)| format!("{mode} {}", format_bytes(**bytes)))
        .collect();
    let subject = match package {
        Some(package) => format!("Builds of {package} kept apart by design"),
        None => "Kept apart by design".to_owned(),
    };
    wrap_into(
        out,
        &format!("{subject}, each has its own builds: {}", list.join(", ")),
        2,
        4,
        width,
    );
}

fn other_sources_line(out: &mut String, sources: &[OtherSource], width: usize) {
    if sources.is_empty() {
        return;
    }
    let units: usize = sources.iter().map(|source| source.units).sum();
    let bytes: u64 = sources.iter().map(|source| source.bytes).sum();
    let names: Vec<String> = sources
        .iter()
        .map(|source| source.package.clone())
        .collect();
    let line = format!(
        "{} of other versions or sources of {} {} left over from earlier builds, {}, not counted above. `descale cache sweep` removes those of versions no worktree uses anymore.",
        plural(units, "build", "builds"),
        name_list(&names),
        if units == 1 { "is" } else { "are" },
        format_bytes(bytes)
    );
    wrap_into(out, &line, 2, 4, width);
}

fn rerun_lines(out: &mut String, reruns: &[Rerun], width: usize) {
    let mut runs: Vec<(&str, &str, Vec<String>)> = Vec::new();
    for rerun in reruns {
        let change = format!(
            "{} was {}, now {}",
            rerun.var,
            env_text(rerun.recorded.as_deref()),
            env_text(rerun.current.as_deref())
        );
        match runs
            .iter_mut()
            .find(|(name, location, _)| *name == rerun.package && *location == rerun.location)
        {
            Some((_, _, changes)) => changes.push(change),
            None => runs.push((&rerun.package, &rerun.location, vec![change])),
        }
    }
    if runs.is_empty() {
        return;
    }
    let _ = writeln!(out);
    for (name, location, changes) in runs.iter().take(MAX_RERUNS) {
        let line = format!(
            "The next cargo build in this shell reruns the build script of {name} in {location} ({})",
            changes.join(", ")
        );
        wrap_into(out, &line, 2, 4, width);
    }
    if runs.len() > MAX_RERUNS {
        let _ = writeln!(out, "  and {} more build scripts", runs.len() - MAX_RERUNS);
    }
}

/// Writes one block per package. A package whose difference lines equal those of an earlier
/// block is named in that block instead.
fn worktree_blocks(out: &mut String, entry: &Entry, styles: &Styles, width: usize) {
    let mut shown: Vec<(&PackageFinding, Vec<String>, Vec<&PackageFinding>)> = Vec::new();
    let mut rest: Vec<&PackageFinding> = Vec::new();
    for finding in &entry.findings.packages {
        let mut lines = difference_lines(&finding.differences);
        lines.extend(env_lines(&finding.env));
        if let Some((_, _, followers)) =
            shown.iter_mut().find(|(_, existing, _)| *existing == lines)
        {
            followers.push(finding);
        } else if shown.len() < MAX_BLOCKS {
            shown.push((finding, lines, Vec::new()));
        } else {
            rest.push(finding);
        }
    }
    for (finding, lines, followers) in &shown {
        package_block(out, entry, finding, lines, followers, styles, width);
    }
    if !rest.is_empty() {
        let bytes: u64 = rest.iter().map(|finding| finding.wasted).sum();
        let _ = writeln!(
            out,
            "\n  {} more, {} not shared, use --package <name> to see one",
            plural(rest.len(), "package", "packages"),
            format_bytes(bytes)
        );
    }
}

/// Writes a table whose columns are each preceded by two spaces. Each column is a header, a
/// flag for right alignment and its cells.
#[allow(
    clippy::needless_range_loop,
    reason = "the cell of every column at one row index is needed"
)]
fn columns_table(
    out: &mut String,
    columns: &[(&str, bool, Vec<String>)],
    indent: &str,
    styles: &Styles,
) {
    let rows = columns.first().map_or(0, |column| column.2.len());
    let widths: Vec<usize> = columns
        .iter()
        .map(|(header, _, cells)| {
            cells
                .iter()
                .chain(std::iter::once(&(*header).to_owned()))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cell: &dyn Fn(usize) -> String| {
        let mut line = String::from(indent);
        for (index, (_, right, _)) in columns.iter().enumerate() {
            let text = cell(index);
            let padding = " ".repeat(widths[index] - text.chars().count());
            line.push_str("  ");
            if *right {
                line.push_str(&padding);
                line.push_str(&text);
            } else if index + 1 == columns.len() {
                line.push_str(&text);
            } else {
                line.push_str(&text);
                line.push_str(&padding);
            }
        }
        line
    };
    let header = line(&|index| columns[index].0.to_owned());
    let _ = writeln!(out, "{}", styles.paint(styles.dim, &header));
    for row in 0..rows {
        let _ = writeln!(out, "{}", line(&|index| columns[index].2[row].clone()));
    }
}

fn package_block(
    out: &mut String,
    entry: &Entry,
    finding: &PackageFinding,
    lines: &[String],
    followers: &[&PackageFinding],
    styles: &Styles,
    width: usize,
) {
    let units = &entry.units;
    let is_script = |index: &usize| {
        matches!(
            units[*index].kind(),
            Kind::BuildScript | Kind::BuildScriptRun
        )
    };
    let primary: Vec<usize> = finding
        .variants
        .iter()
        .copied()
        .filter(|index| !is_script(index))
        .collect();
    let (rows, scripts): (Vec<usize>, Vec<usize>) = if primary.is_empty() {
        (finding.variants.clone(), Vec::new())
    } else {
        (
            primary,
            finding.variants.iter().copied().filter(is_script).collect(),
        )
    };
    let mut targets: Vec<&str> = rows
        .iter()
        .map(|&index| units[index].fingerprint.label.as_str())
        .collect();
    targets.sort();
    targets.dedup();
    let builds = if targets.len() > 1 {
        format!(
            "{} of {} targets",
            plural(rows.len(), "build", "builds"),
            targets.len()
        )
    } else {
        plural(rows.len(), "build", "builds")
    };
    let heading = format!(
        "{}  {builds}, {} not shared",
        finding.name,
        format_bytes(finding.wasted)
    );
    let _ = writeln!(out, "\n  {}", styles.paint(styles.headline, &heading));

    let shown = &rows[..rows.len().min(MAX_VARIANTS)];
    let mut columns: Vec<(&str, bool, Vec<String>)> = Vec::new();
    columns.push((
        "SIZE",
        true,
        shown
            .iter()
            .map(|&index| format_bytes(units[index].bytes))
            .collect(),
    ));
    if targets.len() > 1 {
        let cells = shown
            .iter()
            .map(|&index| target_name(&units[index].fingerprint.label))
            .collect();
        columns.push(("TARGET", false, cells));
    }
    let first_location = &units[shown[0]].location;
    if !shown
        .iter()
        .all(|&index| units[index].location == *first_location)
    {
        columns.push((
            "WHERE",
            false,
            shown
                .iter()
                .map(|&index| units[index].location.clone())
                .collect(),
        ));
    }
    columns.push((
        "MODE",
        false,
        shown.iter().map(|&index| units[index].mode()).collect(),
    ));
    columns_table(out, &columns, "  ", styles);
    if rows.len() > MAX_VARIANTS {
        let _ = writeln!(out, "    and {} more", rows.len() - MAX_VARIANTS);
    }
    if !scripts.is_empty() {
        let compiled = scripts
            .iter()
            .filter(|&&index| units[index].kind() == Kind::BuildScript)
            .count();
        let runs = scripts.len() - compiled;
        let bytes: u64 = scripts.iter().map(|&index| units[index].bytes).sum();
        let mut counts = Vec::new();
        if compiled > 0 {
            counts.push(format!("compiled {}", times(compiled)));
        }
        if runs > 0 {
            counts.push(format!("run {}", times(runs)));
        }
        let _ = writeln!(
            out,
            "    Its build script is {}, {} in all",
            counts.join(" and "),
            format_bytes(bytes)
        );
    }

    let (differences, env): (Vec<&String>, Vec<&String>) =
        lines.iter().partition(|line| !line.starts_with(ENV_PREFIX));
    let _ = writeln!(out, "    Differs in");
    for line in differences.iter().take(MAX_DIFFERENCES) {
        wrap_into(out, line, 6, 8, width);
    }
    if differences.len() > MAX_DIFFERENCES {
        let _ = writeln!(
            out,
            "      and {} more",
            differences.len() - MAX_DIFFERENCES
        );
    }
    for line in env {
        wrap_into(out, line, 4, 6, width);
    }
    if !followers.is_empty() {
        let names: Vec<String> = followers
            .iter()
            .map(|follower| follower.name.clone())
            .collect();
        let bytes: u64 = followers.iter().map(|follower| follower.wasted).sum();
        let line = format!(
            "Same differences for {}, {} not shared",
            name_list(&names),
            format_bytes(bytes)
        );
        wrap_into(out, &line, 4, 6, width);
    }
}

/// The target a fingerprint label names, such as `lib` or `bin server`.
fn target_name(label: &str) -> String {
    match label.split_once('-') {
        Some(("lib", _)) => "lib".to_owned(),
        Some((kind, name)) => format!("{kind} {name}"),
        None => label.to_owned(),
    }
}

fn env_lines(changes: &[EnvChange]) -> Vec<String> {
    if changes.is_empty() {
        return Vec::new();
    }
    let list: Vec<String> = changes
        .iter()
        .map(|change| {
            format!(
                "{} {} vs {}",
                change.var,
                env_text(change.old.as_deref()),
                env_text(change.new.as_deref())
            )
        })
        .collect();
    vec![format!(
        "{ENV_PREFIX}, which alone does not make a copy: {}",
        list.join(", ")
    )]
}

/// Lines for the differences of one package. Differences that only differ in the dependency
/// they were found in share one line that names every such dependency.
fn difference_lines(differences: &[Difference]) -> Vec<String> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for difference in differences {
        let difference = &in_display_order(difference);
        let groupable = !matches!(
            difference.field,
            Field::RebuiltDependency(_) | Field::RemovedDependency(_) | Field::Dependencies(_)
        );
        let (text, owner) = match owner(&difference.via) {
            Some(owner) if groupable => {
                let direct = Difference {
                    via: Vec::new(),
                    ..difference.clone()
                };
                (describe(&direct), Some(owner))
            }
            _ => (describe(difference), None),
        };
        let key = if owner.is_some() {
            format!("1{text}")
        } else {
            format!("0{text}")
        };
        match groups.iter_mut().find(|(existing, _)| *existing == key) {
            Some((_, owners)) => owners.extend(owner.filter(|owner| !owners.contains(owner))),
            None => groups.push((key, owner.into_iter().collect())),
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for (key, owners) in groups {
        let text = &key[1..];
        let line = if owners.is_empty() {
            text.to_owned()
        } else {
            let owners = name_list(&owners);
            match text.split_once(": ") {
                Some((name, detail)) => format!("{name} of {owners}: {detail}"),
                None => format!("{owners}: {text}"),
            }
        };
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines
}

/// The difference with the shorter value first, so that the same pair of values reads the same
/// whichever variant is the reference. Counts, numbers and directories keep their order.
fn in_display_order(difference: &Difference) -> Difference {
    let mut difference = difference.clone();
    if matches!(
        difference.field,
        Field::RebuiltDependency(_)
            | Field::RemovedDependency(_)
            | Field::Dependencies(_)
            | Field::Location
            | Field::ForTarget
    ) {
        return difference;
    }
    let (old, new) = (difference.old.to_string(), difference.new.to_string());
    if (old.len(), &old) > (new.len(), &new) {
        std::mem::swap(&mut difference.old, &mut difference.new);
    }
    difference
}

/// One line that names a difference. Feature lists are shown as the features added and removed.
pub fn describe(difference: &Difference) -> String {
    let owner = owner(&difference.via);
    let subject = |name: &str| match &owner {
        Some(owner) => format!("{name} of {owner}"),
        None => name.to_owned(),
    };
    let (old, new) = (&difference.old, &difference.new);
    match &difference.field {
        Field::Features => format!("{}: {}", subject("features"), feature_change(old, new)),
        Field::DevFeatures => format!(
            "{}: {}, one copy is used only by tests, examples or benches",
            subject("features"),
            feature_change(old, new)
        ),
        Field::DeclaredFeatures => format!(
            "{}: {}",
            subject("declared features"),
            feature_change(old, new)
        ),
        Field::Rustflags => {
            let name = if difference.kind == Kind::Doc {
                "RUSTDOCFLAGS"
            } else {
                "RUSTFLAGS"
            };
            format!("{}: {} vs {}", subject(name), flags(old), flags(new))
        }
        Field::Rustc => format!("{}: built by two different compilers", subject("toolchain")),
        Field::CompileKind => format!(
            "{}: {} vs {}",
            subject("target platform"),
            platform(old),
            platform(new)
        ),
        Field::Profile => format!(
            "{}: opt-level, debug info, panic strategy or cargo rustc arguments differ",
            subject("profile settings")
        ),
        Field::EarlierProfile => format!(
            "{}: the older copy was built with other opt-level, debug info, panic strategy or cargo rustc arguments",
            subject("profile settings")
        ),
        Field::BuildOverride => format!(
            "{}: one copy is compiled with the build-override profile Cargo uses for build scripts and proc macros",
            subject("profile settings")
        ),
        Field::ForTarget => format!(
            "{}: compiled for {} vs for {}",
            subject("profile settings"),
            target_build(old),
            target_build(new)
        ),
        Field::Config => format!("{}: differ", subject("linker or -Zallow-features")),
        Field::Target => format!(
            "{}: edition, crate type or source file changed",
            subject("target definition")
        ),
        Field::Path => format!(
            "{}: another version or location of the package",
            subject("source")
        ),
        Field::Location => format!(
            "{}: the same build is kept in {} and in {}",
            subject("directory"),
            old.as_str().unwrap_or("?"),
            new.as_str().unwrap_or("?")
        ),
        Field::RebuiltDependency(name) => format!(
            "{} was rebuilt in place after one of these builds",
            dependency_name(name, &difference.via)
        ),
        Field::RemovedDependency(name) => format!(
            "{} that one copy was built against no longer exists, that copy is left over",
            dependency_name(name, &difference.via)
        ),
        Field::Dependencies(name) => match (old.as_u64(), new.as_u64()) {
            (Some(0), _) | (_, Some(0)) => format!(
                "{} is a dependency of only one of the builds",
                dependency_name(name, &difference.via)
            ),
            _ => format!(
                "{} is used {} vs {} times",
                dependency_name(name, &difference.via),
                compact(old),
                compact(new)
            ),
        },
        Field::Other(name) => format!("{}: {} vs {}", subject(name), compact(old), compact(new)),
        Field::Unknown => match &owner {
            Some(owner) => format!("{owner}: differs in an unknown way (hash differs)"),
            None => "differs in an unknown way (hash differs)".to_owned(),
        },
    }
}

fn target_build(value: &Value) -> String {
    match value.as_str() {
        Some(triple) => format!("a --target {triple} build"),
        None => "builds without --target".to_owned(),
    }
}

/// Name of the unit at the end of a dependency path. Cargo names the dependency on a build
/// script `build_script_build`, which is replaced by the package that owns the build script.
fn owner(via: &[String]) -> Option<String> {
    let last = via.last()?;
    if last != BUILD_SCRIPT {
        return Some(last.clone());
    }
    match via.iter().rev().find(|name| *name != BUILD_SCRIPT) {
        Some(package) => Some(format!("the build script of {package}")),
        None => Some("its build script".to_owned()),
    }
}

/// Describes the dependency `name` of the unit at the end of `via`.
fn dependency_name(name: &str, via: &[String]) -> String {
    if name == BUILD_SCRIPT {
        let mut path = via.to_vec();
        path.push(name.to_owned());
        return owner(&path).unwrap_or_default();
    }
    match owner(via) {
        Some(owner) => format!("dependency {name} of {owner}"),
        None => format!("dependency {name}"),
    }
}

/// The features added (`+`) and removed (`-`) from `old` to `new`, at most [`MAX_FEATURES`].
fn feature_change(old: &Value, new: &Value) -> String {
    let parse = |value: &Value| value.as_str().and_then(parse_feature_list);
    let (Some(before), Some(after)) = (parse(old), parse(new)) else {
        return format!("{} vs {}", compact(old), compact(new));
    };
    let mut changes: Vec<String> = after
        .iter()
        .filter(|feature| !before.contains(feature))
        .map(|feature| format!("+{feature}"))
        .collect();
    changes.extend(
        before
            .iter()
            .filter(|feature| !after.contains(feature))
            .map(|feature| format!("-{feature}")),
    );
    if changes.is_empty() {
        return "the same features in another order".to_owned();
    }
    let more = changes.len().saturating_sub(MAX_FEATURES);
    changes.truncate(MAX_FEATURES);
    let mut text = changes.join(" ");
    if more > 0 {
        let _ = write!(text, " ({more} more)");
    }
    text
}

fn flags(value: &Value) -> String {
    match value.as_array() {
        Some(items) if items.is_empty() => "(none)".to_owned(),
        Some(items) => {
            let words: Vec<String> = items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map_or_else(|| item.to_string(), str::to_owned)
                })
                .collect();
            format!("\"{}\"", shorten(&words.join(" ")))
        }
        None if value.is_null() => "(none)".to_owned(),
        None => compact(value),
    }
}

/// `text` cut to [`MAX_VALUE_CHARS`] characters, with `...` where it was cut.
fn shorten(text: &str) -> String {
    if text.chars().count() > MAX_VALUE_CHARS {
        let short: String = text.chars().take(MAX_VALUE_CHARS).collect();
        format!("{short}...")
    } else {
        text.to_owned()
    }
}

fn platform(value: &Value) -> &'static str {
    match value.as_u64() {
        Some(0) => "host",
        _ => "another --target",
    }
}

fn env_text(value: Option<&str>) -> String {
    match value {
        Some(text) => format!("\"{text}\""),
        None => "unset".to_owned(),
    }
}

fn compact(value: &Value) -> String {
    match value {
        Value::Null => "(missing)".to_owned(),
        other => shorten(&other.to_string()),
    }
}

/// Short title and suggestion for a cause.
fn cause_text(cause: Cause) -> (&'static str, &'static str) {
    match cause {
        Cause::Features => (
            "Feature sets differ",
            "Cargo unifies features over everything one invocation builds, so -p versus --workspace, --all-targets and dev-dependencies change them. Run cargo build, check, clippy, test and rust-analyzer with the same package selection and --all-targets choice, or enable the features where the dependency is declared so every selection agrees. Do not do that for features only tests need, such as tokio test-util from dev-dependencies, as normal builds would then ship test code.",
        ),
        Cause::DevFeatures => (
            "Features differ because only tests, examples or benches enable them",
            "Dev-dependencies of tests, examples and benches enable these features, so cargo test and cargo build need different copies. Enabling them in normal dependencies would ship test code such as tokio test-util in every build. Keep these copies, or pass --all-targets to every invocation if one copy matters more.",
        ),
        Cause::Rustflags => (
            "RUSTFLAGS differ",
            "Set the flags in one place, build.rustflags in .cargo/config.toml, instead of in the environment of one shell or editor. For rust-analyzer set the same RUSTFLAGS through rust-analyzer.cargo.extraEnv.",
        ),
        Cause::Toolchain => (
            "Different toolchains share the build directory",
            "Use one toolchain for the terminal, the editor and scripts, pinned in rust-toolchain.toml, or give the other toolchain its own target directory.",
        ),
        Cause::Platform => (
            "Some builds pass --target with the host triple and some do not",
            "Cargo compiles build scripts, proc macros and their dependencies again for a build with --target, and --target with the host triple still builds a separate copy of everything. Set build.target in .cargo/config.toml so every tool agrees, or leave it out everywhere.",
        ),
        Cause::Profile => (
            "Profile settings differ",
            "Compare [profile] sections such as profile.test, CARGO_PROFILE_* environment variables and cargo rustc arguments between the invocations.",
        ),
        Cause::EarlierProfile => (
            "Older copies were built with other profile settings",
            "If [profile] sections or CARGO_PROFILE_* variables changed since, the older copies are left over. cargo clean -p <package> removes every build of that package and the next build recompiles the current one. If both settings are still in use, use the same settings for every invocation.",
        ),
        Cause::BuildOverride => (
            "Crates are compiled once more for build scripts and proc macros",
            "Cargo compiles what only build scripts and proc macros use with its build-override profile, which leaves out debug info even without any profile configuration. cargo check together with cargo build, or a proc macro that is also built as a workspace member, therefore keeps a second copy. Setting debug = true under [profile.dev.build-override] shares them, but it adds debug info to every build script and proc macro and their dependencies, which can take more disk than these copies.",
        ),
        Cause::Config => (
            "Linker or unstable feature settings differ",
            "Keep target.<triple>.linker and -Zallow-features the same for every invocation.",
        ),
        Cause::Source => (
            "Copies were built against another version or source of a dependency",
            "Cargo keeps the builds of every package built against an earlier version after Cargo.lock or a manifest changes. cargo clean -p <package> removes every build of that package and the next build recompiles the current one.",
        ),
        Cause::LeftOver => (
            "Copies are left over after a dependency they were built against was removed",
            "No build can use these copies again. cargo clean -p <package> removes every build of that package and the next build recompiles the current one.",
        ),
        Cause::SeparateDirectory => (
            "The same build is kept in two profile directories",
            "Each profile directory keeps its own copy. Build into one of them if the other is not needed.",
        ),
        Cause::RebuiltInPlace => (
            "A dependency was rebuilt in place",
            "These builds are out of date and the next build that uses them recompiles. A build script that reruns because an environment variable or file differs between tools is the usual reason.",
        ),
        Cause::DependencyList => (
            "The dependency list differs",
            "One copy uses a dependency the other does not, usually an optional dependency that a feature enables or a dependency for another platform. Align the package selection and features between invocations.",
        ),
        Cause::Unknown => (
            "The hash differs in a way descale cannot explain",
            "Cargo also hashes values the fingerprints do not record, such as the package version, RUSTC_WORKSPACE_WRAPPER and __CARGO_DEFAULT_LIB_METADATA. Compare how the invocations are started.",
        ),
        Cause::Environment => (
            "Build scripts saw other environment values than this shell has",
            "A build script that reruns makes everything depending on it recompile. Run every tool with the same values, set them in the [env] table of .cargo/config.toml or export them in your shell profile, and pass them to rust-analyzer through rust-analyzer.cargo.extraEnv.",
        ),
    }
}

fn name_list(names: &[String]) -> String {
    match names.len() {
        0 => String::new(),
        1 => names[0].clone(),
        count if count <= MAX_NAMES => {
            format!("{} and {}", names[..count - 1].join(", "), names[count - 1])
        }
        count => format!(
            "{} and {} more",
            names[..MAX_NAMES].join(", "),
            count - MAX_NAMES
        ),
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn times(count: usize) -> String {
    match count {
        1 => "once".to_owned(),
        2 => "twice".to_owned(),
        many => format!("{many} times"),
    }
}

/// Renders the result as a JSON document.
pub fn to_json(why: &Why<'_>) -> String {
    let worktrees: Vec<Value> = why
        .entries
        .iter()
        .map(|entry| {
            let findings = &entry.findings;
            let packages: Vec<Value> = findings
                .packages
                .iter()
                .map(|finding| package_json(entry, finding))
                .collect();
            let reruns: Vec<Value> = findings
                .reruns
                .iter()
                .map(|rerun| {
                    json!({
                        "package": rerun.package,
                        "location": rerun.location,
                        "variable": rerun.var,
                        "recorded": rerun.recorded,
                        "current": rerun.current,
                    })
                })
                .collect();
            let other_sources: Vec<Value> = findings
                .other_sources
                .iter()
                .map(|source| json!({"package": source.package, "units": source.units, "bytes": source.bytes}))
                .collect();
            json!({
                "path": entry.worktree.path.display().to_string(),
                "branch": entry.worktree.branch,
                "build_directory": entry.build_dir.display().to_string(),
                "shared_with": entry
                    .shared_with
                    .map(|owner| why.entries[owner].worktree.path.display().to_string()),
                "package_found": findings.package_found,
                "wasted_bytes": findings.wasted,
                "bytes_by_mode": findings.modes,
                "incomplete_units": findings.incomplete,
                "incomplete_bytes": findings.incomplete_bytes,
                "other_sources": other_sources,
                "reruns": reruns,
                "packages": packages,
            })
        })
        .collect();
    let advice: Vec<Value> = why
        .advice()
        .into_iter()
        .map(|(cause, (names, bytes))| {
            let (title, suggestion) = cause_text(cause);
            json!({
                "cause": cause.key(),
                "title": title,
                "suggestion": suggestion,
                "packages": names,
                "wasted_bytes": bytes,
            })
        })
        .collect();
    let skipped: Vec<Value> = why
        .skipped
        .iter()
        .map(
            |skipped| json!({"path": skipped.path.display().to_string(), "reason": skipped.reason}),
        )
        .collect();
    let document = json!({
        "command": "cache why",
        "schema": 1,
        "package": why.package,
        "wasted_bytes": why.wasted(),
        "packages_compiled_more_than_once": why.package_names().len(),
        "build_scripts_rerun": why.rerun_packages().len(),
        "worktrees": worktrees,
        "advice": advice,
        "skipped": skipped,
    });
    crate::render::to_json_text(&document)
}

fn variant_json(unit: &Unit) -> Value {
    json!({
        "hash": unit.hash,
        "bytes": unit.bytes,
        "location": unit.location,
        "mode": unit.mode(),
        "unit": unit.fingerprint.label,
    })
}

fn package_json(entry: &Entry, finding: &PackageFinding) -> Value {
    let units = &entry.units;
    let variants: Vec<Value> = finding
        .variants
        .iter()
        .map(|&index| variant_json(&units[index]))
        .collect();
    let comparisons: Vec<Value> = finding
        .comparisons
        .iter()
        .map(|comparison| comparison_json(units, comparison))
        .collect();
    json!({
        "name": finding.name,
        "wasted_bytes": finding.wasted,
        "variants": variants,
        "comparisons": comparisons,
    })
}

fn comparison_json(units: &[Unit], comparison: &Comparison) -> Value {
    let differences: Vec<Value> = comparison
        .differences
        .iter()
        .map(|difference| {
            let name = match &difference.field {
                Field::RebuiltDependency(name)
                | Field::RemovedDependency(name)
                | Field::Dependencies(name) => Some(name.clone()),
                _ => None,
            };
            json!({
                "field": difference.field.key(),
                "name": name,
                "old": json_value(&difference.field, &difference.old),
                "new": json_value(&difference.field, &difference.new),
                "via": difference.via,
                "cause": difference.field.cause().key(),
                "description": describe(difference),
            })
        })
        .collect();
    let env: Vec<Value> = comparison
        .env
        .iter()
        .map(|change| json!({"variable": change.var, "old": change.old, "new": change.new}))
        .collect();
    json!({
        "reference": variant_json(&units[comparison.reference]),
        "variant": variant_json(&units[comparison.other]),
        "primary_cause": comparison.primary.key(),
        "differences": differences,
        "env_changes": env,
    })
}

/// Feature lists become arrays, every other value is kept as Cargo wrote it.
fn json_value(field: &Field, value: &Value) -> Value {
    match field {
        Field::Features | Field::DevFeatures | Field::DeclaredFeatures => value
            .as_str()
            .and_then(parse_feature_list)
            .map_or_else(|| value.clone(), Value::from),
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::{Value, json};

    use super::{Entry, Why, describe, render, to_json, wrap_into};
    use crate::why::diff::tests::{scope, unset, workspace};
    use crate::why::diff::{Difference, Field, analyze};
    use crate::why::fingerprint::Kind;
    use crate::worktree::Worktree;

    fn entry() -> Entry {
        let units = workspace();
        let findings = analyze(&units, &scope(None, &unset));
        Entry {
            worktree: Worktree {
                path: PathBuf::from("/w/app"),
                branch: Some("main".to_owned()),
                bare: false,
                detached: false,
                locked: false,
                prunable: false,
            },
            build_dir: PathBuf::from("/w/app/target"),
            shared_with: None,
            units,
            findings,
        }
    }

    fn difference(field: Field, old: Value, new: Value, via: &[&str], kind: Kind) -> Difference {
        Difference {
            field,
            old,
            new,
            via: via.iter().map(|name| (*name).to_owned()).collect(),
            kind,
        }
    }

    fn text(entries: &[Entry]) -> String {
        let why = Why {
            entries,
            skipped: &[],
            package: None,
            home: None,
        };
        render(&why, false, 200)
    }

    #[test]
    fn describes_differences_in_plain_words() {
        let features = difference(
            Field::Features,
            Value::from(r#"["default", "std"]"#),
            Value::from(r#"["std", "x"]"#),
            &["dep"],
            Kind::Normal,
        );
        assert_eq!(describe(&features), "features of dep: +x -default");
        let flags = difference(
            Field::Rustflags,
            json!(["-C", "target-cpu=native"]),
            json!([]),
            &[],
            Kind::Doc,
        );
        assert_eq!(
            describe(&flags),
            "RUSTDOCFLAGS: \"-C target-cpu=native\" vs (none)"
        );
        let long: Vec<String> = (0..30).map(|n| format!("-Cflag{n}")).collect();
        let flags = difference(Field::Rustflags, json!(long), json!([]), &[], Kind::Normal);
        assert!(describe(&flags).len() < 100, "{}", describe(&flags));
        let unknown = difference(Field::Unknown, Value::Null, Value::Null, &[], Kind::Normal);
        assert_eq!(
            describe(&unknown),
            "differs in an unknown way (hash differs)"
        );
    }

    #[test]
    fn shortens_long_feature_changes() {
        let many: Vec<String> = (0..20).map(|n| format!("\"f{n}\"")).collect();
        let features = difference(
            Field::Features,
            Value::from("[]"),
            Value::from(format!("[{}]", many.join(", "))),
            &[],
            Kind::Normal,
        );
        assert_eq!(
            describe(&features),
            "features: +f0 +f1 +f2 +f3 +f4 +f5 +f6 +f7 (12 more)"
        );
    }

    #[test]
    fn wraps_long_lines_at_word_boundaries() {
        let mut out = String::new();
        wrap_into(&mut out, "one two three four five six", 2, 4, 14);
        assert_eq!(out, "  one two\n    three four\n    five six\n");
    }

    #[test]
    fn text_leads_with_the_headline_and_counts_each_byte_under_one_cause() {
        let text = text(&[entry()]);
        assert!(text.starts_with("2 packages are compiled more than once in 1 worktree, 580 B of builds are not shared\n"), "{text}");
        assert!(
            text.contains("\n  dep  3 builds, 500 B not shared\n"),
            "{text}"
        );
        assert!(text.contains("      features: +y\n"), "{text}");
        assert!(
            text.contains("RUSTFLAGS: (none) vs \"--cfg foo\""),
            "{text}"
        );
        assert!(text.contains("features of dep: +y"), "{text}");
        assert!(
            !text.contains("WHERE")
                && !text.contains("TARGET")
                && !text.contains("615fedeec1e9b43b"),
            "{text}"
        );
        assert_eq!(
            text.matches("Feature sets differ for dep and a, 380 B not shared")
                .count(),
            1,
            "{text}"
        );
        assert_eq!(
            text.matches("RUSTFLAGS differ for dep, 200 B not shared\n")
                .count(),
            1,
            "{text}"
        );
    }

    #[test]
    fn counts_builds_per_target() {
        let mut units = workspace();
        units.truncate(2);
        let mut bins = workspace();
        bins.truncate(2);
        for unit in &mut bins {
            unit.fingerprint.label = "bin-server".to_owned();
        }
        units.extend(bins);
        let mut entry = entry();
        entry.findings = analyze(&units, &scope(None, &unset));
        entry.units = units;
        let text = text(&[entry]);
        assert!(text.contains("\n  dep  4 builds of 2 targets"), "{text}");
        assert!(
            text.contains("TARGET") && text.contains("bin server"),
            "{text}"
        );
    }

    #[test]
    fn folds_only_packages_with_identical_lines() {
        let mut units = workspace();
        units.truncate(3);
        let mut same = workspace();
        same.truncate(2);
        for unit in &mut same {
            unit.package = "same".to_owned();
        }
        units.extend(same);
        let mut entry = entry();
        entry.findings = analyze(&units, &scope(None, &unset));
        entry.units = units;
        let text = text(&[entry]);
        assert!(text.contains("\n  same  2 builds"), "{text}");
        assert!(!text.contains("Same differences for"), "{text}");
    }

    #[test]
    fn says_when_nothing_is_built() {
        let mut entry = entry();
        entry.units.clear();
        entry.findings = analyze(&[], &scope(None, &unset));
        let text = text(&[entry]);
        assert!(
            text.starts_with("Nothing built yet in 1 worktree\n"),
            "{text}"
        );
    }

    #[test]
    fn json_ties_differences_to_variant_pairs() {
        let entries = [entry()];
        let why = Why {
            entries: &entries,
            skipped: &[],
            package: None,
            home: None,
        };
        let document: Value = serde_json::from_str(&to_json(&why)).unwrap();
        assert_eq!(document["command"], "cache why");
        assert_eq!(document["schema"], 1);
        assert_eq!(document["wasted_bytes"], 580);
        let dep = &document["worktrees"][0]["packages"][0];
        assert_eq!(dep["name"], "dep");
        assert_eq!(dep["variants"].as_array().unwrap().len(), 3);
        let comparison = &dep["comparisons"][0];
        assert_eq!(comparison["reference"]["hash"], "615fedeec1e9b43b");
        assert_eq!(comparison["variant"]["hash"], "48b6a0766b8afa1c");
        assert_eq!(comparison["primary_cause"], "features");
        assert_eq!(comparison["differences"][0]["field"], "features");
        assert_eq!(
            comparison["differences"][0]["new"],
            json!(["default", "std", "x", "y"])
        );
        let advice = document["advice"].as_array().unwrap();
        let total: u64 = advice
            .iter()
            .map(|item| item["wasted_bytes"].as_u64().unwrap())
            .sum();
        assert_eq!(total, 580);
    }
}
