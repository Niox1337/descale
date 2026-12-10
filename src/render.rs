//! Text output of the report.

use std::fmt::Write as _;
use std::path::Path;

use anstyle::Style;
use serde_json::{Value, json};

use crate::analysis::{Analysis, Measured};
use crate::orphans::{Certainty, Orphan};
use crate::seed::Summary;
use crate::ui::{Col, Styles, display_path, format_bytes, wrap};

/// Number of cells of the longest usage bar.
const BAR_WIDTH: usize = 24;

/// Bars shorter than this are left out.
const MIN_BAR_WIDTH: usize = 8;

/// Maximum number of crates listed in the duplication table.
const TOP_CRATES: usize = 10;

/// Rows of the worktree table before the rest is summarized in one line.
const TABLE_ROWS: usize = 12;

/// Rows of the table of leftover build directories before the rest is summarized.
const STALE_ROWS: usize = 8;

/// Rows of the table of skipped worktrees before the rest is summarized.
const SKIPPED_ROWS: usize = 5;

/// Duplicated bytes below this share of the total do not trigger the seed hint.
const HINT_MIN_BYTES: u64 = 64_000_000;

/// Incremental caches above this size are mentioned in the next steps.
const INCREMENTAL_HINT_BYTES: u64 = 500_000_000;

/// A worktree that was left out of the report.
#[derive(Debug)]
pub struct Skipped {
    pub path: std::path::PathBuf,
    pub reason: String,
}

/// The limits a strict run checks, in bytes.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_duplicated: u64,
    pub max_stale: u64,
}

/// Everything the report prints.
pub struct Report<'a> {
    pub measured: &'a [Measured],
    pub analysis: &'a Analysis,
    pub orphans: &'a [Orphan],
    pub skipped: &'a [Skipped],
    /// Entries that could not be read while measuring.
    pub unreadable: u64,
    /// Replaced by `~` at the start of printed paths.
    pub home: Option<&'a Path>,
    /// Dependency bloat of the workspace the command ran in, when it could be resolved.
    pub bloat: Option<&'a crate::deps::Summary>,
    /// Remarks about the environment that change how the numbers read.
    pub notes: &'a [String],
    /// Show every worktree instead of the largest ones.
    pub all: bool,
    /// Measurements that exceed a limit, which a strict run fails on.
    pub findings: &'a [Finding],
    pub limits: Limits,
    /// Whether the file system of the first worktree shares data blocks, `None` when unknown.
    pub cloning: Option<bool>,
    /// The run fails on findings.
    pub strict: bool,
    /// The text names the limits, because the run is strict or the command line set one.
    pub show_limits: bool,
}

/// A measurement that exceeds its limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub kind: &'static str,
    pub bytes: u64,
    pub limit: u64,
}

/// Renders the report. With `color` the output contains ANSI escape sequences, `width` is the
/// number of columns the lines are fitted to, `None` for no limit.
pub fn render(report: &Report<'_>, color: bool, width: Option<usize>) -> String {
    let styles = Styles::new(color);
    let mut out = String::new();
    let analysis = report.analysis;

    if report.measured.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            styles.paint(styles.headline, "No Cargo build directories found")
        );
    } else if analysis.total == 0 && report.orphans.is_empty() {
        let count = report.measured.len();
        let text = format!(
            "No builds yet in {count} worktree{}. Run cargo build in one of them first.",
            if count == 1 { "" } else { "s" }
        );
        let _ = writeln!(out, "{}", styles.paint(styles.headline, &text));
    } else {
        headline(&mut out, report, &styles, width);
        worktree_table(&mut out, report, &styles, width);
        crate_table(&mut out, analysis, &styles, width);
        bloat_line(&mut out, report.bloat, &styles, width);
    }
    orphan_list(&mut out, report, &styles, width);
    skipped_list(&mut out, report, &styles, width);
    next_steps(&mut out, report, &styles, width);
    for note in report.notes {
        let _ = writeln!(out, "\n{}", wrap(note, prose(width), "", ""));
    }
    if report.unreadable > 0 {
        let (count, noun) = match report.unreadable {
            1 => ("1".to_owned(), "entry"),
            many => (many.to_string(), "entries"),
        };
        let text =
            format!("{count} {noun} could not be read, so the numbers above may be too low.");
        let _ = writeln!(out, "\n{}", wrap(&text, prose(width), "", ""));
    }
    limits_section(&mut out, report, &styles);
    out
}

/// Writes the one line summary that opens the report.
fn headline(out: &mut String, report: &Report<'_>, styles: &Styles, width: Option<usize>) {
    let analysis = report.analysis;
    let orphan_bytes: u64 = report.orphans.iter().map(|orphan| orphan.bytes).sum();
    let count = report.measured.len();
    let skipped = match report.skipped.len() {
        0 => String::new(),
        many => format!(" ({many} skipped)"),
    };
    let mut parts: Vec<(String, Style)> = vec![(
        format!(
            "{} in {count} worktree{}{skipped}",
            format_bytes(analysis.total),
            if count == 1 { "" } else { "s" },
        ),
        styles.headline,
    )];
    if analysis.duplicated == 0 {
        parts.push(("nothing duplicated".to_owned(), styles.good));
    } else {
        let share = match analysis.duplicated * 100 / analysis.total.max(1) {
            0 => " (<1%)".to_owned(),
            percent => format!(" ({percent}%)"),
        };
        parts.push((
            format!("{} duplicated{share}", format_bytes(analysis.duplicated)),
            styles.warn,
        ));
    }
    if orphan_bytes > 0 {
        parts.push((
            format!("{} left behind", format_bytes(orphan_bytes)),
            styles.warn,
        ));
    }
    // Parts are joined by commas and only broken between parts, so a narrow terminal gets
    // one fact per line instead of a line cut in the middle of a number.
    let mut used = 0;
    for (index, (text, style)) in parts.iter().enumerate() {
        let last = index + 1 == parts.len();
        let size = display_len(text) + if last { 0 } else { 1 };
        if index > 0 {
            if width.is_some_and(|width| used + 1 + size > width) {
                let _ = writeln!(out);
                used = 0;
            } else {
                let _ = write!(out, " ");
                used += 1;
            }
        }
        let _ = write!(out, "{}", styles.paint(*style, text));
        if !last {
            let _ = write!(out, ",");
        }
        used += size;
    }
    let _ = writeln!(out);
}

/// The width prose is wrapped to, reading wider lines is hard, so it stops at 100 columns.
fn prose(width: Option<usize>) -> Option<usize> {
    Some(width.map_or(100, |width| width.min(100)))
}

fn display_len(text: &str) -> usize {
    crate::ui::display_width(text)
}

fn section(out: &mut String, styles: &Styles, title: &str) {
    let _ = writeln!(out, "\n{}", styles.paint(styles.section, title));
}

/// Renders the report as a JSON document.
pub fn report_json(report: &Report<'_>) -> String {
    let worktrees: Vec<Value> = report
        .measured
        .iter()
        .zip(&report.analysis.rows)
        .map(|(measured, row)| {
            json!({
                "path": measured.worktree.path.display().to_string(),
                "branch": measured.worktree.branch,
                "detached": measured.worktree.detached,
                "locked": measured.worktree.locked,
                "prunable": measured.worktree.prunable,
                "build_dir": measured.build_dir.display().to_string(),
                "target_dir": measured.target_dir.display().to_string(),
                "layouts": row
                    .layouts
                    .iter()
                    .map(|layout| match layout {
                        crate::layout::Layout::Legacy => "legacy",
                        crate::layout::Layout::V2 => "v2",
                    })
                    .collect::<Vec<_>>(),
                "total_bytes": row.bytes,
                "incremental_bytes": row.incremental,
                "duplicated_bytes": row.duplicated,
                "shares_directory_with": measured
                    .shared_with
                    .map(|other| report.measured[other].worktree.path.display().to_string()),
            })
        })
        .collect();
    let crates: Vec<Value> = report
        .analysis
        .crates
        .iter()
        .map(|krate| {
            json!({
                "name": krate.name,
                "worktrees": krate.copies,
                "duplicated_bytes": krate.wasted,
            })
        })
        .collect();
    let stale: Vec<Value> = by_size(report.orphans)
        .into_iter()
        .map(|orphan| {
            json!({
                "path": orphan.path.display().to_string(),
                "total_bytes": orphan.bytes,
                "built_from": orphan.source.display().to_string(),
                "state": state_name(orphan.certainty),
            })
        })
        .collect();
    let skipped: Vec<Value> = report
        .skipped
        .iter()
        .map(
            |skipped| json!({"path": skipped.path.display().to_string(), "reason": skipped.reason}),
        )
        .collect();
    let document = json!({
        "command": "report",
        "schema": 1,
        "total_bytes": report.analysis.total,
        "duplicated_bytes": report.analysis.duplicated,
        "incremental_bytes": report.analysis.incremental,
        "stale_bytes": report.orphans.iter().map(|orphan| orphan.bytes).sum::<u64>(),
        "worktrees": worktrees,
        "duplicated_crates": crates,
        "stale_directories": stale,
        "skipped": skipped,
        "unreadable_entries": report.unreadable,
        "strict": report.strict,
        "limits": {
            "max_duplicated_bytes": report.limits.max_duplicated,
            "max_stale_bytes": report.limits.max_stale,
        },
        "findings": report
            .findings
            .iter()
            .map(|finding| json!({
                "kind": finding.kind,
                "measured_bytes": finding.bytes,
                "limit_bytes": finding.limit,
            }))
            .collect::<Vec<_>>(),
        "notes": report.notes,
        "dependency_bloat": report.bloat.map(|bloat| json!({
            "crates_with_several_versions": bloat.crates_with_several_versions,
            "duplicate_versions": bloat.duplicate_versions,
            "heaviest_dependency": bloat.heaviest.as_ref().map(|heaviest| json!({
                "name": heaviest.name,
                "version": heaviest.version,
                "transitive_crates": heaviest.transitive_crates,
                "exclusive_crates": heaviest.exclusive_crates,
            })),
        })),
    });
    to_json_text(&document)
}

fn state_name(certainty: Certainty) -> &'static str {
    match certainty {
        Certainty::Removed => "worktree_missing",
        Certainty::SourcesGone => "sources_deleted",
    }
}

fn by_size(orphans: &[Orphan]) -> Vec<&Orphan> {
    let mut sorted: Vec<&Orphan> = orphans.iter().collect();
    sorted.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    sorted
}

/// Renders the outcome of `descale worktree seed` as a JSON document.
pub fn seed_json(summary: &Summary) -> String {
    let document = json!({
        "command": "worktree seed",
        "schema": 1,
        "source": summary.source.display().to_string(),
        "destination": summary.destination.display().to_string(),
        "dry_run": summary.dry_run,
        "builds": summary.units,
        "dependency_builds": summary.units - summary.local_units,
        "bytes": if summary.dry_run { summary.planned_bytes } else { summary.stats.total() },
        "cloned_bytes": summary.stats.cloned_bytes,
        "copied_bytes": summary.stats.copied_bytes,
        "already_present": summary.present,
        "left_out_local_packages": summary.local_packages,
        "left_out_workspace_packages": summary.pinned,
        "reused_embedded_path_packages": summary.embedded,
        "reusable_with_embedded_paths": summary.embeddable,
        "workspace_reused": summary.workspace,
        "workspace_note": summary.workspace_note,
        "workspace_units": summary.local_units,
        "dated_files": summary.dated_files,
        "touched_files": summary.touched_files,
        "left_out_path_dependent_builds": summary.path_dependent,
        "failed": summary
            .failed
            .iter()
            .map(|(name, reason)| json!({"name": name, "reason": reason}))
            .collect::<Vec<_>>(),
        "seconds": summary.elapsed.as_secs_f64(),
    });
    to_json_text(&document)
}

/// Pretty prints a JSON document followed by a newline.
pub fn to_json_text(document: &Value) -> String {
    let mut text = serde_json::to_string_pretty(document).unwrap_or_default();
    text.push('\n');
    text
}

/// Renders the outcome of `descale worktree seed`.
pub fn seed_summary(summary: &Summary, home: Option<&Path>, color: bool) -> String {
    let styles = Styles::new(color);
    let mut out = String::new();
    let source = display_path(&summary.source, home);
    let destination = display_path(&summary.destination, home);
    let units = summary.units;
    let plural = |count: usize| if count == 1 { "" } else { "s" };
    let own = summary.local_units;
    let dependencies = units - own;
    let dependency_builds = format!("{dependencies} dependency build{}", plural(dependencies));
    let own_builds = format!(
        "{own} build{} of the packages of this worktree",
        plural(own)
    );
    let what = match (dependencies, own) {
        (_, 0) => dependency_builds,
        (0, _) => own_builds,
        _ => format!("{dependency_builds} and {own_builds}"),
    };

    let headline = if summary.dry_run {
        format!("Would seed {destination} from {source}")
    } else if units == 0 {
        format!("Nothing to seed in {destination} from {source}")
    } else {
        format!(
            "Seeded {destination} from {source} in {:.1} s",
            summary.elapsed.as_secs_f64()
        )
    };
    let _ = writeln!(out, "{}", styles.paint(styles.headline, &headline));

    let stats = &summary.stats;
    if units == 0 && summary.present > 0 {
        let _ = writeln!(
            out,
            "  Nothing to clone, the destination has every dependency build the source has."
        );
    } else if units == 0 {
        let _ = writeln!(out, "  The source has no dependency builds to clone.");
    } else if summary.dry_run {
        let _ = writeln!(out, "  {what}, {}", format_bytes(summary.planned_bytes));
    } else if stats.copied_bytes == 0 {
        let _ = writeln!(
            out,
            "  {what}, {} cloned with copy-on-write, sharing data blocks with the source",
            format_bytes(stats.cloned_bytes)
        );
    } else if stats.cloned_bytes == 0 {
        let _ = writeln!(
            out,
            "  {what}, {} copied because copy-on-write is not available between these locations",
            format_bytes(stats.copied_bytes)
        );
        let _ = writeln!(
            out,
            "  The first build is still faster, but disk use grows by the copied size."
        );
    } else {
        let _ = writeln!(
            out,
            "  {what}, {} cloned and {} copied",
            format_bytes(stats.cloned_bytes),
            format_bytes(stats.copied_bytes)
        );
    }
    if summary.workspace && summary.local_units > 0 {
        let _ = writeln!(
            out,
            "  {} files identical to the source worktree's got its modification time and {} that differ or are new were touched, so Cargo rebuilds only what changed.",
            summary.dated_files, summary.touched_files
        );
    }
    if let Some(note) = &summary.workspace_note {
        let _ = writeln!(
            out,
            "  Left out the builds of the packages of this worktree. {note}."
        );
    }
    if !summary.pinned.is_empty() {
        let count = summary.pinned.len();
        let _ = writeln!(
            out,
            "  Left out {count} package{} of this worktree that would use the files of the source worktree, Cargo recompiles {}",
            if count == 1 { "" } else { "s" },
            if count == 1 { "it" } else { "them" },
        );
        for (name, reason) in summary.pinned.iter().take(3) {
            let _ = writeln!(out, "    {name} {reason}");
        }
        if count > 3 {
            let _ = writeln!(out, "    and {} more", count - 3);
        }
    }
    if !summary.local_packages.is_empty() {
        let count = summary.local_packages.len();
        let _ = writeln!(
            out,
            "  Left out {count} package{} built from local sources, Cargo recompiles {} anyway",
            if count == 1 { "" } else { "s" },
            if count == 1 { "it" } else { "them" }
        );
    }
    if summary.path_dependent > 0 {
        let count = summary.path_dependent;
        let _ = writeln!(
            out,
            "  Left out {count} build{} whose output refers to the source directory, Cargo reruns {} on demand",
            if count == 1 { "" } else { "s" },
            if count == 1 { "it" } else { "them" }
        );
    }
    let names = |packages: &std::collections::BTreeSet<String>| {
        let mut listed: Vec<&str> = packages.iter().take(3).map(String::as_str).collect();
        let more = format!("{} more", packages.len().saturating_sub(3));
        if packages.len() > 3 {
            listed.push(&more);
        }
        listed.join(", ")
    };
    if !summary.embedded.is_empty() {
        let _ = writeln!(
            out,
            "  Reused builds of {} that keep the path of the source worktree. Until Cargo rebuilds them they still name {source}.",
            names(&summary.embedded)
        );
    }
    if !summary.embeddable.is_empty() {
        let _ = writeln!(
            out,
            "  To reuse {} too, pass --reuse-embedded-paths. Their builds then name {source} until Cargo rebuilds them.",
            names(&summary.embeddable)
        );
    }
    if summary.present > 0 {
        let count = summary.present;
        let _ = writeln!(
            out,
            "  Kept {count} build{} the destination already had",
            if count == 1 { "" } else { "s" }
        );
    }
    if let Some((name, reason)) = summary.failed.first() {
        let count = summary.failed.len();
        let _ = writeln!(
            out,
            "  Could not clone {count} build{}, the first was {name}: {reason}",
            if count == 1 { "" } else { "s" }
        );
    }
    if !summary.dry_run && units > 0 {
        let _ = writeln!(
            out,
            "\nRun cargo build in {destination}. Builds are reused when its RUSTFLAGS, profile and toolchain match the source."
        );
    }
    out
}

fn worktree_table(out: &mut String, report: &Report<'_>, styles: &Styles, width: Option<usize>) {
    let measured = report.measured;
    let parent = common_parent(measured.iter().map(|m| m.worktree.path.as_path()));
    let largest = report
        .analysis
        .rows
        .iter()
        .map(|row| row.bytes)
        .max()
        .unwrap_or(0);

    // The first worktree stays on top, the others follow by size.
    let mut order: Vec<usize> = (0..measured.len()).collect();
    order[1..].sort_by(|a, b| {
        report.analysis.rows[*b]
            .bytes
            .cmp(&report.analysis.rows[*a].bytes)
    });
    // Worktrees without any build only add empty rows, the others keep their place.
    let unbuilt = |index: usize| {
        index != 0
            && report.analysis.rows[index].bytes == 0
            && measured[index].shared_with.is_none()
    };
    let (empty, listed): (Vec<usize>, Vec<usize>) = if report.all {
        (Vec::new(), order.clone())
    } else {
        order.iter().partition(|&&index| unbuilt(index))
    };
    // A summary row takes a line too, so it only replaces two rows or more.
    let shown = if report.all || listed.len() <= TABLE_ROWS + 1 {
        listed.len()
    } else {
        TABLE_ROWS
    };
    let order = listed;

    let dup = |bytes: u64| {
        let text = format_bytes(bytes);
        if bytes > 0 {
            styles.paint(styles.warn, &text)
        } else {
            text
        }
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut footnotes = Vec::new();
    for &index in &order[..shown] {
        let worktree = &measured[index].worktree;
        let row = &report.analysis.rows[index];
        let branch = match (&worktree.branch, worktree.detached) {
            (Some(name), _) => name.clone(),
            (None, true) => "(detached)".to_owned(),
            (None, false) => "-".to_owned(),
        };
        let mut location = match &parent {
            Some(parent) => worktree.path.strip_prefix(parent).map_or_else(
                |_| display_path(&worktree.path, report.home),
                |rest| rest.display().to_string(),
            ),
            None => display_path(&worktree.path, report.home),
        };
        if let Some(other) = measured[index].shared_with {
            location.push_str(" (*)");
            let owner = display_path(&measured[other].worktree.path, report.home);
            let name = worktree.path.file_name().map_or_else(
                || "this worktree".to_owned(),
                |name| name.to_string_lossy().into_owned(),
            );
            footnotes.push(format!("(*) {name} uses the build directory of {owner}"));
        }
        rows.push(vec![
            location,
            branch,
            format_bytes(row.bytes),
            format_bytes(row.incremental),
            dup(row.duplicated),
            String::new(),
        ]);
    }
    let hidden = &order[shown..];
    if !hidden.is_empty() {
        let sum = |pick: fn(&crate::analysis::Row) -> u64| -> u64 {
            hidden
                .iter()
                .map(|&index| pick(&report.analysis.rows[index]))
                .sum()
        };
        rows.push(vec![
            format!("and {} more", hidden.len()),
            String::new(),
            format_bytes(sum(|row| row.bytes)),
            format_bytes(sum(|row| row.incremental)),
            dup(sum(|row| row.duplicated)),
            String::new(),
        ]);
    }

    let cols = [
        Col::new("WORKTREE").cut(12).middle(),
        Col::new("BRANCH").cut(10).rank(1),
        Col::new("BUILD DIR").right(),
        Col::new("INCREMENTAL").right().rank(3),
        Col::new("DUPLICATED").right(),
        Col::new("").rank(2).cut(MIN_BAR_WIDTH).raw(),
    ];
    let mut natural = crate::ui::natural_widths(&cols, &rows);
    natural[5] = BAR_WIDTH;
    let widths = crate::ui::fit_widths(&cols, &natural, width);
    let draw_bars = widths[5] >= MIN_BAR_WIDTH;
    if draw_bars {
        for (row, &index) in rows.iter_mut().zip(&order[..shown]) {
            let usage = &report.analysis.rows[index];
            row[5] = usage_bar(usage.bytes, usage.duplicated, largest, widths[5], styles);
        }
    }

    match &parent {
        Some(parent) => {
            let title = format!("Worktrees in {}", display_path(parent, report.home));
            let title = width.map_or(title.clone(), |width| {
                crate::ui::truncate_middle(&title, width)
            });
            section(out, styles, &title);
        }
        None => section(out, styles, "Worktrees"),
    }
    crate::ui::render_table(out, &cols, &rows, &widths, styles);
    if draw_bars && report.analysis.duplicated > 0 {
        let (own, shared) = bar_glyphs();
        let _ = writeln!(
            out,
            "  {own} own data   {shared} duplicated in another worktree"
        );
    }
    if !empty.is_empty() || !hidden.is_empty() {
        let mut text = String::new();
        if !empty.is_empty() {
            let _ = write!(
                text,
                "{} worktree{} without builds {} not listed. ",
                empty.len(),
                if empty.len() == 1 { "" } else { "s" },
                if empty.len() == 1 { "is" } else { "are" },
            );
        }
        text.push_str("`descale report --all` lists every worktree.");
        let _ = writeln!(out, "{}", wrap(&text, prose(width), "  ", "  "));
    }
    for note in footnotes {
        let _ = writeln!(out, "{}", wrap(&note, prose(width), "  ", "      "));
    }
}

/// The deepest directory that contains every path, when there are at least two paths and it
/// is not the root.
fn common_parent<'a>(paths: impl Iterator<Item = &'a Path>) -> Option<std::path::PathBuf> {
    let mut paths = paths.peekable();
    let first = paths.next()?;
    paths.peek()?;
    let mut common: Vec<_> = first.parent()?.components().collect();
    for path in paths {
        let own: Vec<_> = path.components().collect();
        let shared = common.iter().zip(&own).take_while(|(a, b)| a == b).count();
        common.truncate(shared);
    }
    (common.len() > 1).then(|| common.iter().collect())
}

/// Characters for own and duplicated data in the usage bars.
fn bar_glyphs() -> (&'static str, &'static str) {
    if crate::ui::utf8_locale() {
        ("\u{2588}", "\u{2591}")
    } else {
        ("#", ".")
    }
}

/// Draws a bar as long as `bytes` relative to `largest`, with the duplicated share lighter.
fn usage_bar(bytes: u64, duplicated: u64, largest: u64, width: usize, styles: &Styles) -> String {
    if bytes == 0 || largest == 0 {
        return String::new();
    }
    let cells = ((bytes as f64 / largest as f64) * width as f64)
        .ceil()
        .max(1.0) as usize;
    let shared = ((duplicated as f64 / bytes as f64) * cells as f64).round() as usize;
    let shared = shared.min(cells);
    let (own, dup) = bar_glyphs();
    let mut bar = own.repeat(cells - shared);
    if shared > 0 {
        bar.push_str(&styles.paint(styles.warn, &dup.repeat(shared)));
    }
    bar
}

/// A path as the shell takes it, quoted when it holds anything but plain characters.
fn shell_path(path: &Path, home: Option<&Path>) -> String {
    let shown = display_path(path, home);
    if shown
        .chars()
        .all(|ch| ch.is_alphanumeric() || "/._-~+@:%".contains(ch))
    {
        shown
    } else {
        format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
    }
}

/// Lists what to run next, in the order of what saves the most.
fn next_steps(out: &mut String, report: &Report<'_>, styles: &Styles, width: Option<usize>) {
    let analysis = report.analysis;
    let mut steps: Vec<(u64, String)> = Vec::new();

    if !report.measured.is_empty() && analysis.duplicated >= HINT_MIN_BYTES.max(analysis.total / 20)
    {
        let reference = shell_path(&report.measured[0].worktree.path, report.home);
        steps.push((
            analysis.duplicated,
            format!(
                "Start new worktrees from a built one instead of compiling them, run `descale worktree seed {reference}` inside the new worktree."
            ),
        ));
        let worst = analysis
            .rows
            .iter()
            .enumerate()
            .skip(1)
            .max_by_key(|(_, row)| row.duplicated)
            .filter(|(_, row)| row.duplicated >= HINT_MIN_BYTES);
        if let Some((index, row)) = worst {
            let path = shell_path(&report.measured[index].worktree.path, report.home);
            let name = display_name(&report.measured[index].worktree.path);
            let size = format_bytes(row.duplicated);
            let text = if report.cloning == Some(false) {
                // Seeding would copy the builds again, so only removing them gives the space back.
                format!(
                    "This file system cannot share blocks, so seeding saves compile time but not disk. To reclaim the {size} in {name}, run `cd {path} && cargo clean`."
                )
            } else {
                format!(
                    "To reclaim the {size} that {name} duplicates, run `cd {path} && cargo clean && descale worktree seed {reference}`."
                )
            };
            steps.push((row.duplicated, text));
        }
    }

    let removed: Vec<&Orphan> = report
        .orphans
        .iter()
        .filter(|orphan| orphan.certainty == Certainty::Removed)
        .collect();
    let unmatched: Vec<&Orphan> = report
        .orphans
        .iter()
        .filter(|orphan| orphan.certainty == Certainty::SourcesGone)
        .collect();
    if !removed.is_empty() {
        let bytes: u64 = removed.iter().map(|orphan| orphan.bytes).sum();
        steps.push((
            bytes,
            format!(
                "Preview with `descale cache sweep --dry-run`, then run `descale cache sweep` to free the {} of {} deleted worktree{}.",
                format_bytes(bytes),
                removed.len(),
                if removed.len() == 1 { "" } else { "s" },
            ),
        ));
    }
    if !unmatched.is_empty() {
        let bytes: u64 = unmatched.iter().map(|orphan| orphan.bytes).sum();
        let count = unmatched.len();
        steps.push((
            bytes,
            format!(
                "{} sit{} in {count} director{} whose sources are gone. {} may belong to another project, `descale cache sweep --include-unmatched` removes {} too.",
                format_bytes(bytes),
                if count == 1 { "s" } else { "" },
                if count == 1 { "y" } else { "ies" },
                if count == 1 { "It" } else { "They" },
                if count == 1 { "it" } else { "them" },
            ),
        ));
    }

    let missing = report
        .skipped
        .iter()
        .filter(|skipped| skipped.reason == MISSING_DIRECTORY)
        .count();
    if missing > 0 {
        steps.push((
            0,
            format!(
                "`git worktree prune` forgets the {missing} worktree{} whose directory is gone.",
                if missing == 1 { "" } else { "s" },
            ),
        ));
    }

    if analysis.incremental >= INCREMENTAL_HINT_BYTES.max(analysis.total / 5) {
        steps.push((
            analysis.incremental,
            format!(
                "Incremental caches take {}. `descale cache sweep --dry-run` shows how much of it has not been used for two weeks.",
                format_bytes(analysis.incremental)
            ),
        ));
    }

    if steps.is_empty() {
        return;
    }
    // The sort is stable, so equal savings keep their order and the biggest saving comes first.
    steps.sort_by_key(|step| std::cmp::Reverse(step.0));
    section(out, styles, "Next steps");
    for (_, step) in steps {
        let _ = writeln!(out, "{}", wrap(&step, prose(width), "  - ", "    "));
    }
}

/// The reason given for a worktree whose directory does not exist.
pub const MISSING_DIRECTORY: &str = "directory is missing";

fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn bloat_line(
    out: &mut String,
    bloat: Option<&crate::deps::Summary>,
    styles: &Styles,
    width: Option<usize>,
) {
    let Some(bloat) = bloat else {
        return;
    };
    if bloat.crates_with_several_versions == 0 {
        return;
    }
    let count = bloat.crates_with_several_versions;
    section(out, styles, "Dependencies of this workspace");
    let mut line = format!(
        "{count} crate{} compiled in several versions",
        if count == 1 { " is" } else { "s are" }
    );
    if let Some(heaviest) = &bloat.heaviest {
        let _ = write!(
            line,
            ". Heaviest dependency is {} {} ({} crates, {} only through it)",
            heaviest.name, heaviest.version, heaviest.transitive_crates, heaviest.exclusive_crates
        );
    }
    let _ = writeln!(
        out,
        "{}",
        wrap(
            &format!("{line}. Run `descale deps` for details."),
            prose(width),
            "  ",
            "  "
        )
    );
}

fn crate_table(out: &mut String, analysis: &Analysis, styles: &Styles, width: Option<usize>) {
    if analysis.crates.is_empty() {
        return;
    }
    let rows: Vec<[String; 3]> = analysis
        .crates
        .iter()
        .take(TOP_CRATES)
        .map(|krate| {
            [
                krate.name.clone(),
                krate.copies.to_string(),
                format_bytes(krate.wasted),
            ]
        })
        .collect();
    section(out, styles, "Most duplicated dependencies");
    let cols = [
        Col::new("CRATE").cut(10),
        Col::new("WORKTREES").right().rank(1),
        Col::new("DUPLICATED").right(),
    ];
    let widths = crate::ui::fit_widths(&cols, &crate::ui::natural_widths(&cols, &rows), width);
    crate::ui::render_table(out, &cols, &rows, &widths, styles);
    if analysis.crates.len() > TOP_CRATES {
        let rest = &analysis.crates[TOP_CRATES..];
        let bytes: u64 = rest.iter().map(|krate| krate.wasted).sum();
        let _ = writeln!(
            out,
            "  and {} more, {} together",
            rest.len(),
            format_bytes(bytes)
        );
    }
}

fn orphan_list(out: &mut String, report: &Report<'_>, styles: &Styles, width: Option<usize>) {
    if report.orphans.is_empty() {
        return;
    }
    let sorted = by_size(report.orphans);
    let shown = if report.all || sorted.len() <= STALE_ROWS + 1 {
        sorted.len()
    } else {
        STALE_ROWS
    };
    let rows: Vec<[String; 4]> = sorted[..shown]
        .iter()
        .map(|orphan| {
            let state = match orphan.certainty {
                Certainty::Removed => "worktree gone",
                Certainty::SourcesGone => "sources gone",
            };
            [
                styles.paint(styles.warn, &format_bytes(orphan.bytes)),
                display_path(&orphan.path, report.home),
                display_path(&orphan.source, report.home),
                state.to_owned(),
            ]
        })
        .collect();
    section(out, styles, "Build directories without sources");
    let cols = [
        Col::new("SIZE").right(),
        Col::new("BUILD DIR").cut(24).middle(),
        Col::new("BUILT FROM").cut(24).middle().rank(1),
        Col::new("STATE"),
    ];
    let widths = crate::ui::fit_widths(&cols, &crate::ui::natural_widths(&cols, &rows), width);
    crate::ui::render_table(out, &cols, &rows, &widths, styles);
    if shown < sorted.len() {
        let rest = &sorted[shown..];
        let bytes: u64 = rest.iter().map(|orphan| orphan.bytes).sum();
        let text = format!(
            "and {} more, {} together, `descale report --all` lists them.",
            rest.len(),
            format_bytes(bytes)
        );
        let _ = writeln!(out, "{}", wrap(&text, prose(width), "  ", "  "));
    }
}

fn skipped_list(out: &mut String, report: &Report<'_>, styles: &Styles, width: Option<usize>) {
    if report.skipped.is_empty() {
        return;
    }
    let shown = if report.all || report.skipped.len() <= SKIPPED_ROWS + 1 {
        report.skipped.len()
    } else {
        SKIPPED_ROWS
    };
    // Cargo errors can run over many lines, the first one names the problem.
    let rows: Vec<[String; 2]> = report.skipped[..shown]
        .iter()
        .map(|skipped| {
            [
                display_path(&skipped.path, report.home),
                skipped.reason.lines().next().unwrap_or_default().to_owned(),
            ]
        })
        .collect();
    section(out, styles, "Skipped");
    let cols = [
        Col::new("WORKTREE").cut(16).middle(),
        Col::new("REASON").cut(24),
    ];
    let widths = crate::ui::fit_widths(&cols, &crate::ui::natural_widths(&cols, &rows), width);
    crate::ui::render_table(out, &cols, &rows, &widths, styles);
    if shown < report.skipped.len() {
        let _ = writeln!(
            out,
            "  and {} more, `descale report --all` lists them.",
            report.skipped.len() - shown
        );
    }
}

/// States which limit the run checked and whether it stayed within them.
fn limits_section(out: &mut String, report: &Report<'_>, styles: &Styles) {
    if !report.show_limits {
        return;
    }
    let stale: u64 = report
        .orphans
        .iter()
        .filter(|orphan| orphan.certainty == Certainty::Removed)
        .map(|orphan| orphan.bytes)
        .sum();
    let title = if report.strict {
        "Limits (--strict)"
    } else {
        "Limits (add --strict to fail on them)"
    };
    section(out, styles, title);
    let checks = [
        (
            "duplicated",
            report.analysis.duplicated,
            report.limits.max_duplicated,
            "--max-duplicated",
        ),
        ("stale", stale, report.limits.max_stale, "--max-stale"),
    ];
    for (kind, bytes, limit, flag) in checks {
        let over = report.findings.iter().any(|finding| finding.kind == kind);
        let _ = writeln!(
            out,
            "  {kind:<10}  {}  {} of {}",
            if over {
                styles.paint(styles.warn, "over")
            } else {
                styles.paint(styles.good, "ok  ")
            },
            format_bytes(bytes),
            format_bytes(limit),
        );
        if over {
            let _ = writeln!(out, "    raise it with {flag}");
        }
    }
    if report.strict && !report.findings.is_empty() {
        let _ = writeln!(out, "  The exit status is 2.");
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{Finding, Limits, Report, Skipped, render};
    use crate::analysis::{Analysis, DuplicatedCrate, Measured, Row};
    use crate::layout::DirUsage;
    use crate::orphans::{Certainty, Orphan};
    use crate::worktree::Worktree;

    fn measured(path: &str, branch: &str) -> Measured {
        Measured {
            worktree: Worktree {
                path: PathBuf::from(path),
                branch: Some(branch.to_owned()),
                bare: false,
                detached: false,
                locked: false,
                prunable: false,
            },
            usage: DirUsage::default(),
            packages: Default::default(),
            shared_with: None,
            build_dir: PathBuf::new(),
            target_dir: PathBuf::new(),
        }
    }

    struct Sample {
        measured: Vec<Measured>,
        analysis: Analysis,
        orphans: Vec<Orphan>,
        skipped: Vec<Skipped>,
        findings: Vec<Finding>,
    }

    impl Sample {
        fn report(&self, strict: bool) -> Report<'_> {
            Report {
                measured: &self.measured,
                analysis: &self.analysis,
                orphans: &self.orphans,
                skipped: &self.skipped,
                unreadable: 0,
                home: Some(Path::new("/home/u")),
                bloat: None,
                notes: &[],
                all: false,
                findings: &self.findings,
                limits: Limits {
                    max_duplicated: 100_000_000,
                    max_stale: 100_000_000,
                },
                cloning: Some(true),
                strict,
                show_limits: strict,
            }
        }
    }

    fn sample(extra_worktrees: usize) -> Sample {
        let mut measured = vec![
            measured("/home/u/code/app", "main"),
            measured(
                "/home/u/code/app-feature-with-a-long-name",
                "feature/long-branch",
            ),
        ];
        let mut rows = vec![
            Row {
                bytes: 20_000_000_000,
                incremental: 1_000_000_000,
                duplicated: 0,
                ..Row::default()
            },
            Row {
                bytes: 18_200_000_000,
                incremental: 500_000_000,
                duplicated: 15_000_000_000,
                ..Row::default()
            },
        ];
        for index in 0..extra_worktrees {
            measured.push(measured_extra(index));
            rows.push(Row {
                bytes: 1_000_000 * (index as u64 + 1),
                ..Row::default()
            });
        }
        Sample {
            analysis: Analysis {
                rows,
                total: 38_200_000_000,
                duplicated: 15_000_000_000,
                incremental: 1_500_000_000,
                crates: vec![DuplicatedCrate {
                    name: "syn".to_owned(),
                    copies: 2,
                    wasted: 2_000_000,
                }],
            },
            measured,
            orphans: vec![
                Orphan {
                    path: PathBuf::from("/home/u/targets/old"),
                    bytes: 3_000_000_000,
                    source: PathBuf::from("/home/u/code/old"),
                    certainty: Certainty::SourcesGone,
                },
                Orphan {
                    path: PathBuf::from("/home/u/targets/gone"),
                    bytes: 1_000_000_000,
                    source: PathBuf::from("/home/u/code/gone"),
                    certainty: Certainty::Removed,
                },
            ],
            skipped: vec![Skipped {
                path: PathBuf::from("/home/u/code/missing"),
                reason: super::MISSING_DIRECTORY.to_owned(),
            }],
            findings: vec![Finding {
                kind: "duplicated",
                bytes: 15_000_000_000,
                limit: 100_000_000,
            }],
        }
    }

    fn measured_extra(index: usize) -> Measured {
        measured(
            &format!("/home/u/code/extra-{index}"),
            &format!("extra-{index}"),
        )
    }

    #[test]
    fn leads_with_the_total_and_names_the_next_steps() {
        let sample = sample(0);
        let report = sample.report(false);

        let text = render(&report, false, None);

        assert!(text.starts_with(
            "38.2 GB in 2 worktrees (1 skipped), 15.0 GB duplicated (39%), 4.0 GB left behind\n"
        ));
        assert!(text.contains("Worktrees in ~/code"));
        assert!(text.contains("~/targets/old"));
        assert!(text.contains("worktree gone"));
        assert!(text.contains("sources gone"));
        assert!(text.contains("~/code/missing  directory is missing"));
        assert!(text.contains("`descale worktree seed ~/code/app`"));
        assert!(text.contains("`descale cache sweep`"));
        assert!(text.contains("`descale cache sweep --include-unmatched`"));
        assert!(text.contains("`git worktree prune`"));
        assert!(!text.contains("Limits"));
        assert!(!text.contains('\u{1b}'));
        assert!(render(&report, true, None).contains('\u{1b}'));
    }

    #[test]
    fn says_so_when_the_file_system_cannot_share_blocks() {
        let sample = sample(0);
        let mut report = sample.report(false);
        report.cloning = Some(false);

        let text = render(&report, false, None);

        assert!(text.contains("cannot share blocks"));
        assert!(!text.contains("cargo clean && descale worktree seed"));
    }

    #[test]
    fn fits_every_line_into_a_narrow_terminal() {
        let sample = sample(0);
        let report = sample.report(true);

        for width in [40, 60, 80] {
            let text = render(&report, false, Some(width));
            for line in text.lines() {
                // A command stays on one line so it can be copied, the others obey the width.
                if !line.contains('`') {
                    assert!(
                        crate::ui::display_width(line) <= width,
                        "{width} columns, line was: {line}"
                    );
                }
            }
            assert!(
                text.contains("app-feature") || text.contains("long"),
                "{text}"
            );
        }
    }

    #[test]
    fn sums_up_hidden_rows_and_collapses_worktrees_without_builds() {
        let mut sample = sample(20);
        for row in sample.analysis.rows.iter_mut().skip(14) {
            row.bytes = 0;
        }
        let report = sample.report(false);

        let text = render(&report, false, None);

        let rows = text.lines().filter(|line| line.contains("extra-")).count();
        assert_eq!(rows, 10, "{text}");
        assert!(text.contains("and 2 more"), "{text}");
        assert!(
            text.contains("8 worktrees without builds are not listed"),
            "{text}"
        );
        assert!(text.contains("`descale report --all`"));
    }

    #[test]
    fn states_the_limits_of_a_strict_run() {
        let sample = sample(0);

        let strict = render(&sample.report(true), false, None);
        let loose = render(&sample.report(false), false, None);

        assert!(strict.contains("Limits (--strict)"));
        assert!(strict.contains("duplicated  over  15.0 GB of 100.0 MB\n"));
        assert!(strict.contains("raise it with --max-duplicated"));
        assert!(
            strict.contains("stale       ok    1.0 GB of 100.0 MB\n"),
            "{strict}"
        );
        assert!(strict.contains("The exit status is 2."));
        assert!(!loose.contains("Limits"));
    }
}
