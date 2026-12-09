//! Text output of the report.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};

use crate::analysis::{Analysis, Measured};
use crate::orphans::{Certainty, Orphan};
use crate::seed::Summary;
use crate::ui::{Styles, display_path, format_bytes, table};

/// Number of cells of the longest usage bar.
const BAR_WIDTH: usize = 24;

/// Bars shorter than this are left out.
const MIN_BAR_WIDTH: usize = 8;

/// Maximum number of crates listed in the duplication table.
const TOP_CRATES: usize = 10;

/// A worktree that was left out of the report.
#[derive(Debug)]
pub struct Skipped {
    pub path: std::path::PathBuf,
    pub reason: String,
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
}

/// A measurement that exceeds its limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub kind: &'static str,
    pub bytes: u64,
    pub limit: u64,
}

/// Rows of the worktree table before the rest is summarized in one line.
const TABLE_ROWS: usize = 12;

/// Duplicated bytes below this share of the total do not trigger the seed hint.
const HINT_MIN_BYTES: u64 = 64_000_000;

/// Renders the report. With `color` the output contains ANSI escape sequences.
pub fn render(report: &Report<'_>, color: bool) -> String {
    let styles = Styles::new(color);
    let mut out = String::new();
    let analysis = report.analysis;
    let orphan_bytes: u64 = report.orphans.iter().map(|orphan| orphan.bytes).sum();

    if report.measured.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            styles.paint(styles.headline, "No Cargo build directories found")
        );
    } else if analysis.total == 0 && report.orphans.is_empty() {
        let count = report.measured.len();
        let _ = writeln!(
            out,
            "{}",
            styles.paint(
                styles.headline,
                &format!(
                    "No builds yet in {count} worktree{}. Run cargo build in one of them first.",
                    if count == 1 { "" } else { "s" }
                )
            )
        );
    } else {
        let count = report.measured.len();
        let share = match (analysis.duplicated, analysis.total) {
            (0, _) | (_, 0) => String::new(),
            (duplicated, total) => match duplicated * 100 / total {
                0 => " (<1%)".to_owned(),
                percent => format!(" ({percent}%)"),
            },
        };
        let skipped = match report.skipped.len() {
            0 => String::new(),
            many => format!(" ({many} skipped)"),
        };
        let lead = format!(
            "{} in {count} worktree{}{skipped}, ",
            format_bytes(analysis.total),
            if count == 1 { "" } else { "s" },
        );
        let duplicated = format!("{} duplicated{share}", format_bytes(analysis.duplicated));
        let duplicated_style = if analysis.duplicated > 0 {
            styles.warn
        } else {
            styles.headline
        };
        let _ = write!(
            out,
            "{}{}",
            styles.paint(styles.headline, &lead),
            styles.paint(duplicated_style, &duplicated)
        );
        if orphan_bytes > 0 {
            let tail = format!(", {} left behind", format_bytes(orphan_bytes));
            let _ = write!(out, "{}", styles.paint(styles.headline, &tail));
        }
        let _ = writeln!(out);
        worktree_table(&mut out, report, &styles);
        crate_table(&mut out, analysis, &styles);
        bloat_line(&mut out, report.bloat, &styles);
        seed_hint(&mut out, report);
    }
    orphan_list(&mut out, report, &styles);
    if !report.skipped.is_empty() {
        let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Skipped"));
        for skipped in report.skipped {
            let _ = writeln!(
                out,
                "  {}  {}",
                display_path(&skipped.path, report.home),
                skipped.reason
            );
        }
    }
    for note in report.notes {
        let _ = writeln!(out, "\n{note}");
    }
    if report.unreadable > 0 {
        let (count, noun) = match report.unreadable {
            1 => ("1".to_owned(), "entry"),
            many => (many.to_string(), "entries"),
        };
        let _ = writeln!(
            out,
            "\n{count} {noun} could not be read, so the numbers above may be too low."
        );
    }
    out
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
                "build_bytes": row.bytes,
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
        .map(|krate| json!({"name": krate.name, "copies": krate.copies, "duplicated_bytes": krate.wasted}))
        .collect();
    let stale: Vec<Value> = report
        .orphans
        .iter()
        .map(|orphan| {
            json!({
                "path": orphan.path.display().to_string(),
                "bytes": orphan.bytes,
                "built_from": orphan.source.display().to_string(),
                "state": match orphan.certainty {
                    Certainty::Removed => "worktree_missing",
                    Certainty::SourcesGone => "sources_deleted",
                },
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
        "findings": report
            .findings
            .iter()
            .map(|finding| json!({"kind": finding.kind, "bytes": finding.bytes, "limit_bytes": finding.limit}))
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

/// Renders the outcome of `descale worktree seed` as a JSON document.
pub fn seed_json(summary: &Summary) -> String {
    let document = json!({
        "command": "worktree seed",
        "schema": 1,
        "source": summary.source.display().to_string(),
        "destination": summary.destination.display().to_string(),
        "dry_run": summary.dry_run,
        "dependency_builds": summary.units,
        "bytes": if summary.dry_run { summary.planned_bytes } else { summary.stats.total() },
        "cloned_bytes": summary.stats.cloned_bytes,
        "copied_bytes": summary.stats.copied_bytes,
        "already_present": summary.present,
        "left_out_local_packages": summary.local_packages,
        "workspace_reused": summary.workspace,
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
    let noun = if units == 1 {
        "dependency build"
    } else {
        "dependency builds"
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
        let _ = writeln!(
            out,
            "  {units} {noun}, {}",
            format_bytes(summary.planned_bytes)
        );
    } else if stats.copied_bytes == 0 {
        let _ = writeln!(
            out,
            "  {units} {noun}, {} cloned with copy-on-write, sharing data blocks with the source",
            format_bytes(stats.cloned_bytes)
        );
    } else if stats.cloned_bytes == 0 {
        let _ = writeln!(
            out,
            "  {units} {noun}, {} copied because copy-on-write is not available between these locations",
            format_bytes(stats.copied_bytes)
        );
        let _ = writeln!(
            out,
            "  The first build is still faster, but disk use grows by the copied size."
        );
    } else {
        let _ = writeln!(
            out,
            "  {units} {noun}, {} cloned and {} copied",
            format_bytes(stats.cloned_bytes),
            format_bytes(stats.copied_bytes)
        );
    }
    if summary.workspace && summary.local_units > 0 {
        let _ = writeln!(
            out,
            "  Reused {} of them from the packages of the worktree. {} identical source files got the modification time of the source worktree, {} changed or new ones were touched, so Cargo rebuilds exactly what changed",
            summary.local_units, summary.dated_files, summary.touched_files
        );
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

fn worktree_table(out: &mut String, report: &Report<'_>, styles: &Styles) {
    let header = [
        "WORKTREE",
        "BRANCH",
        "BUILD DIR",
        "INCREMENTAL",
        "DUPLICATED",
    ];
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
    let shown = if report.all {
        order.len()
    } else {
        order.len().min(TABLE_ROWS)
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
            format_bytes(row.duplicated),
        ]);
    }
    let hidden = &order[shown..];
    if !hidden.is_empty() {
        let bytes: u64 = hidden
            .iter()
            .map(|&index| report.analysis.rows[index].bytes)
            .sum();
        let duplicated: u64 = hidden
            .iter()
            .map(|&index| report.analysis.rows[index].duplicated)
            .sum();
        rows.push(vec![
            format!("and {} more", hidden.len()),
            String::new(),
            format_bytes(bytes),
            String::new(),
            format_bytes(duplicated),
        ]);
    }

    let columns = crate::ui::terminal_columns(100);
    let bar_width = columns
        .saturating_sub(crate::ui::table_width(&header, &rows) + 2)
        .min(BAR_WIDTH);
    let draw_bars = bar_width >= MIN_BAR_WIDTH;
    let mut header: Vec<&str> = header.to_vec();
    let mut right = vec![false, false, true, true, true];
    if draw_bars {
        header.push("");
        right.push(false);
        for (row, &index) in rows.iter_mut().zip(&order[..shown]) {
            let usage = &report.analysis.rows[index];
            row.push(usage_bar(
                usage.bytes,
                usage.duplicated,
                largest,
                bar_width,
                styles,
            ));
        }
    }
    match &parent {
        Some(parent) => {
            let title = format!("Worktrees in {}", display_path(parent, report.home));
            let _ = writeln!(out, "\n{}", styles.paint(styles.section, &title));
        }
        None => {
            let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Worktrees"));
        }
    }
    table(out, &header, &rows, &right, styles);
    if draw_bars && report.analysis.duplicated > 0 {
        let (own, shared) = bar_glyphs();
        let _ = writeln!(
            out,
            "  {own} own data   {shared} duplicated in another worktree"
        );
    }
    for note in footnotes {
        let _ = writeln!(out, "  {note}");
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

fn seed_hint(out: &mut String, report: &Report<'_>) {
    let analysis = report.analysis;
    if analysis.duplicated < HINT_MIN_BYTES.max(analysis.total / 20) {
        return;
    }
    let worst = analysis
        .rows
        .iter()
        .enumerate()
        .max_by_key(|(_, row)| row.duplicated)
        .map(|(index, _)| index);
    let reference = display_path(&report.measured[0].worktree.path, report.home);
    let _ = writeln!(
        out,
        "\nSeed new worktrees instead of rebuilding them, run `descale worktree seed {reference}` inside one."
    );
    if let Some(worst) = worst.filter(|index| *index != 0) {
        let name = display_path(&report.measured[worst].worktree.path, report.home);
        let _ = writeln!(
            out,
            "To reclaim the copies in {name}, run `cargo clean` there and seed it."
        );
    }
}

fn bloat_line(out: &mut String, bloat: Option<&crate::deps::Summary>, styles: &Styles) {
    let Some(bloat) = bloat else {
        return;
    };
    if bloat.crates_with_several_versions == 0 {
        return;
    }
    let count = bloat.crates_with_several_versions;
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Dependencies of this workspace")
    );
    let mut line = format!(
        "  {count} crate{} compiled in several versions",
        if count == 1 { " is" } else { "s are" }
    );
    if let Some(heaviest) = &bloat.heaviest {
        let _ = write!(
            line,
            ". Heaviest dependency is {} {} ({} crates, {} only through it)",
            heaviest.name, heaviest.version, heaviest.transitive_crates, heaviest.exclusive_crates
        );
    }
    let _ = writeln!(out, "{line}. Run `descale deps` for details.");
}

fn crate_table(out: &mut String, analysis: &Analysis, styles: &Styles) {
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
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Most duplicated dependencies")
    );
    table(
        out,
        &["CRATE", "WORKTREES", "DUPLICATED"],
        &rows,
        &[false, true, true],
        styles,
    );
    if analysis.crates.len() > TOP_CRATES {
        let _ = writeln!(out, "  and {} more", analysis.crates.len() - TOP_CRATES);
    }
}

fn orphan_list(out: &mut String, report: &Report<'_>, styles: &Styles) {
    if report.orphans.is_empty() {
        return;
    }
    let rows: Vec<[String; 4]> = report
        .orphans
        .iter()
        .map(|orphan| {
            let state = match orphan.certainty {
                Certainty::Removed => "git lists the worktree as missing",
                Certainty::SourcesGone => "sources deleted",
            };
            [
                format_bytes(orphan.bytes),
                display_path(&orphan.path, report.home),
                display_path(&orphan.source, report.home),
                state.to_owned(),
            ]
        })
        .collect();
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Build directories without sources")
    );
    table(
        out,
        &["SIZE", "BUILD DIR", "BUILT FROM", "STATE"],
        &rows,
        &[true, false, false, false],
        styles,
    );
    if report
        .orphans
        .iter()
        .any(|orphan| orphan.certainty == Certainty::SourcesGone)
    {
        let _ = writeln!(
            out,
            "  Directories marked \"sources deleted\" may belong to other projects that share the location."
        );
    }
    let _ = writeln!(
        out,
        "  `descale cache sweep` removes them, `--include-unmatched` also removes the \"sources deleted\" ones."
    );
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{Report, Skipped, render};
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

    #[test]
    fn leads_with_the_total_and_lists_the_findings() {
        let measured = [
            measured("/home/u/app", "main"),
            measured("/home/u/app-x", "x"),
        ];
        let analysis = Analysis {
            rows: vec![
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
            ],
            total: 38_200_000_000,
            duplicated: 15_000_000_000,
            incremental: 1_500_000_000,
            crates: vec![DuplicatedCrate {
                name: "syn".to_owned(),
                copies: 2,
                wasted: 2_000_000,
            }],
        };
        let orphans = [Orphan {
            path: PathBuf::from("/home/u/targets/old"),
            bytes: 3_000_000_000,
            source: PathBuf::from("/home/u/old"),
            certainty: Certainty::SourcesGone,
        }];
        let skipped = [Skipped {
            path: PathBuf::from("/home/u/gone"),
            reason: "directory is missing".to_owned(),
        }];
        let report = Report {
            measured: &measured,
            analysis: &analysis,
            orphans: &orphans,
            skipped: &skipped,
            unreadable: 0,
            home: Some(Path::new("/home/u")),
            bloat: None,
            notes: &[],
            all: false,
            findings: &[],
        };

        let text = render(&report, false);

        assert!(text.starts_with(
            "38.2 GB in 2 worktrees (1 skipped), 15.0 GB duplicated (39%), 3.0 GB left behind\n"
        ));
        assert!(text.contains("descale worktree seed"));
        assert!(text.contains("Worktrees in ~"));
        assert!(text.contains("app-x"));
        assert!(text.contains("syn"));
        assert!(text.contains("~/targets/old"));
        assert!(text.contains("sources deleted"));
        assert!(text.contains("~/gone  directory is missing"));
        assert!(!text.contains('\u{1b}'));
        assert!(render(&report, true).contains('\u{1b}'));
    }
}
