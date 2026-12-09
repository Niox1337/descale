//! Text output of the report.

use std::fmt::Write as _;
use std::path::Path;

use anstyle::{AnsiColor, Style};

use crate::analysis::{Analysis, Measured};
use crate::orphans::{Certainty, Orphan};
use crate::seed::Summary;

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
}

/// Formats a byte count with decimal units.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["kB", "MB", "GB", "TB", "PB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 999.95 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Renders the report. With `color` the output contains ANSI escape sequences.
pub fn render(report: &Report<'_>, color: bool) -> String {
    let styles = Styles::new(color);
    let mut out = String::new();
    let analysis = report.analysis;
    let orphan_bytes: u64 = report.orphans.iter().map(|orphan| orphan.bytes).sum();

    if report.measured.is_empty() {
        let _ = writeln!(out, "{}", styles.paint(styles.headline, "No Cargo build directories found"));
    } else {
        let count = report.measured.len();
        let mut headline = format!(
            "{} in {count} worktree{}, {} duplicated",
            format_bytes(analysis.total),
            if count == 1 { "" } else { "s" },
            format_bytes(analysis.duplicated),
        );
        if orphan_bytes > 0 {
            let _ = write!(headline, ", {} left behind", format_bytes(orphan_bytes));
        }
        let _ = writeln!(out, "{}", styles.paint(styles.headline, &headline));
        worktree_table(&mut out, report, &styles);
        crate_table(&mut out, analysis, &styles);
    }
    orphan_list(&mut out, report, &styles);
    if !report.skipped.is_empty() {
        let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Skipped"));
        for skipped in report.skipped {
            let _ = writeln!(out, "  {}  {}", display_path(&skipped.path, report.home), skipped.reason);
        }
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

/// Renders the outcome of `descale worktree seed`.
pub fn seed_summary(summary: &Summary, home: Option<&Path>, color: bool) -> String {
    let styles = Styles::new(color);
    let mut out = String::new();
    let source = display_path(&summary.source, home);
    let destination = display_path(&summary.destination, home);
    let units = summary.units;
    let noun = if units == 1 { "dependency build" } else { "dependency builds" };

    let headline = if summary.dry_run {
        format!("Would seed {destination} from {source}")
    } else {
        format!(
            "Seeded {destination} from {source} in {:.1} s",
            summary.elapsed.as_secs_f64()
        )
    };
    let _ = writeln!(out, "{}", styles.paint(styles.headline, &headline));

    let stats = &summary.stats;
    if units == 0 {
        let _ = writeln!(out, "  Nothing to clone, the destination has every dependency build the source has.");
    } else if summary.dry_run {
        let _ = writeln!(out, "  {units} {noun}, {}", format_bytes(stats.total()));
    } else if stats.copied_bytes == 0 {
        let _ = writeln!(
            out,
            "  {units} {noun}, {} cloned with copy-on-write, no extra disk space used",
            format_bytes(stats.cloned_bytes)
        );
    } else if stats.cloned_bytes == 0 {
        let _ = writeln!(
            out,
            "  {units} {noun}, {} copied because this file system cannot share blocks",
            format_bytes(stats.copied_bytes)
        );
        let _ = writeln!(out, "  The first build is still faster, but disk use grows by the copied size.");
    } else {
        let _ = writeln!(
            out,
            "  {units} {noun}, {} cloned and {} copied",
            format_bytes(stats.cloned_bytes),
            format_bytes(stats.copied_bytes)
        );
    }
    if !summary.workspace_packages.is_empty() {
        let count = summary.workspace_packages.len();
        let _ = writeln!(
            out,
            "  Left out {count} workspace package{}, which Cargo recompiles anyway",
            if count == 1 { "" } else { "s" }
        );
    }
    if summary.present > 0 {
        let _ = writeln!(out, "  Kept {} build(s) the destination already had", summary.present);
    }
    if !summary.dry_run && units > 0 {
        let _ = writeln!(out, "\nRun cargo build in {destination} to compile only the workspace crates.");
    }
    out
}

fn worktree_table(out: &mut String, report: &Report<'_>, styles: &Styles) {
    let header = ["WORKTREE", "BRANCH", "BUILD DIR", "INCREMENTAL", "DUPLICATED"];
    let mut rows: Vec<[String; 5]> = Vec::new();
    for (measured, row) in report.measured.iter().zip(&report.analysis.rows) {
        let worktree = &measured.worktree;
        let branch = match (&worktree.branch, worktree.detached) {
            (Some(name), _) => name.clone(),
            (None, true) => "(detached)".to_owned(),
            (None, false) => "-".to_owned(),
        };
        let mut location = display_path(&worktree.path, report.home);
        if let Some(other) = measured.shared_with {
            let owner = display_path(&report.measured[other].worktree.path, report.home);
            let _ = write!(location, " (shares a directory with {owner})");
        }
        rows.push([
            location,
            branch,
            format_bytes(row.bytes),
            format_bytes(row.incremental),
            format_bytes(row.duplicated),
        ]);
    }
    let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Worktrees"));
    table(out, &header, &rows, &[false, false, true, true, true], styles);
}

fn crate_table(out: &mut String, analysis: &Analysis, styles: &Styles) {
    if analysis.crates.is_empty() {
        return;
    }
    let rows: Vec<[String; 3]> = analysis
        .crates
        .iter()
        .take(TOP_CRATES)
        .map(|krate| [krate.name.clone(), krate.copies.to_string(), format_bytes(krate.wasted)])
        .collect();
    let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Most duplicated dependencies"));
    table(out, &["CRATE", "WORKTREES", "DUPLICATED"], &rows, &[false, true, true], styles);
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
                Certainty::Removed => "worktree removed",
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
    let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Build directories without sources"));
    table(out, &["SIZE", "BUILD DIR", "BUILT FROM", "STATE"], &rows, &[true, false, false, false], styles);
    if report.orphans.iter().any(|orphan| orphan.certainty == Certainty::SourcesGone) {
        let _ = writeln!(
            out,
            "  Directories marked \"sources deleted\" may belong to other projects that share the location."
        );
    }
}

/// Writes a table whose columns are each preceded by two spaces.
fn table<const N: usize>(
    out: &mut String,
    header: &[&str; N],
    rows: &[[String; N]],
    right_aligned: &[bool; N],
    styles: &Styles,
) {
    let mut widths = header.map(|cell| cell.chars().count());
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |cells: [&str; N]| -> String {
        let mut line = String::new();
        for (index, cell) in cells.iter().enumerate() {
            let padding = widths[index] - cell.chars().count();
            line.push_str("  ");
            if right_aligned[index] {
                line.push_str(&" ".repeat(padding));
                line.push_str(cell);
            } else if index + 1 == N {
                line.push_str(cell);
            } else {
                line.push_str(cell);
                line.push_str(&" ".repeat(padding));
            }
        }
        line
    };
    let _ = writeln!(out, "{}", styles.paint(styles.dim, &line(header.map(|cell| cell))));
    for row in rows {
        let _ = writeln!(out, "{}", line(std::array::from_fn(|index| row[index].as_str())));
    }
}

fn display_path(path: &Path, home: Option<&Path>) -> String {
    let text = path.display().to_string();
    let verbatim = text.strip_prefix(r"\\?\");
    let path = verbatim.map_or(path, |plain| Path::new(plain));
    if let Some(home) = home {
        if let Ok(rest) = path.strip_prefix(home) {
            return if rest.as_os_str().is_empty() {
                "~".to_owned()
            } else {
                format!("~/{}", rest.display())
            };
        }
    }
    path.display().to_string()
}

struct Styles {
    headline: Style,
    section: Style,
    dim: Style,
}

impl Styles {
    fn new(color: bool) -> Self {
        if color {
            Self {
                headline: Style::new().bold().fg_color(Some(AnsiColor::Yellow.into())),
                section: Style::new().bold(),
                dim: Style::new().dimmed(),
            }
        } else {
            Self {
                headline: Style::new(),
                section: Style::new(),
                dim: Style::new(),
            }
        }
    }

    fn paint(&self, style: Style, text: &str) -> String {
        format!("{style}{text}{style:#}")
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{Report, Skipped, format_bytes, render};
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
        }
    }

    #[test]
    fn formats_decimal_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_000), "1.0 kB");
        assert_eq!(format_bytes(38_200_000_000), "38.2 GB");
        assert_eq!(format_bytes(999_960_000), "1.0 GB");
    }

    #[test]
    fn leads_with_the_total_and_lists_the_findings() {
        let measured = [measured("/home/u/app", "main"), measured("/home/u/app-x", "x")];
        let analysis = Analysis {
            rows: vec![
                Row { bytes: 20_000_000_000, incremental: 1_000_000_000, duplicated: 0, ..Row::default() },
                Row { bytes: 18_200_000_000, incremental: 500_000_000, duplicated: 15_000_000_000, ..Row::default() },
            ],
            total: 38_200_000_000,
            duplicated: 15_000_000_000,
            incremental: 1_500_000_000,
            crates: vec![DuplicatedCrate { name: "syn".to_owned(), copies: 2, wasted: 2_000_000 }],
        };
        let orphans = [Orphan {
            path: PathBuf::from("/home/u/targets/old"),
            bytes: 3_000_000_000,
            source: PathBuf::from("/home/u/old"),
            certainty: Certainty::SourcesGone,
        }];
        let skipped = [Skipped { path: PathBuf::from("/home/u/gone"), reason: "directory is missing".to_owned() }];
        let report = Report {
            measured: &measured,
            analysis: &analysis,
            orphans: &orphans,
            skipped: &skipped,
            unreadable: 0,
            home: Some(Path::new("/home/u")),
        };

        let text = render(&report, false);

        assert!(text.starts_with("38.2 GB in 2 worktrees, 15.0 GB duplicated, 3.0 GB left behind\n"));
        assert!(text.contains("~/app-x"));
        assert!(text.contains("syn"));
        assert!(text.contains("~/targets/old"));
        assert!(text.contains("sources deleted"));
        assert!(text.contains("~/gone  directory is missing"));
        assert!(!text.contains('\u{1b}'));
        assert!(render(&report, true).contains('\u{1b}'));
    }
}
