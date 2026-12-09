//! Text and JSON output of `descale cache sweep`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};

use super::{Category, Detail, Item, Sweep};
use crate::orphans::Certainty;
use crate::render::to_json_text;
use crate::ui::{Styles, display_path, format_bytes, table};

/// Rows listed per category before the rest is summed up.
const MAX_ROWS: usize = 10;

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn category_label(category: Category) -> &'static str {
    match category {
        Category::Incremental => "incremental",
        Category::Obsolete => "obsolete dependencies",
        Category::Leftover => "removed worktrees",
    }
}

/// Renders what the sweep found, before anything is removed.
pub fn plan_text(sweep: &Sweep, home: Option<&Path>, color: bool) -> String {
    let styles = Styles::new(color);
    let mut out = String::new();
    let worktrees = plural(sweep.worktrees, "worktree", "worktrees");
    let total = sweep.selected_bytes();
    if sweep.selected().next().is_none() {
        let _ = writeln!(out, "{}", styles.paint(styles.headline, &format!("Nothing to sweep in {worktrees}")));
    } else {
        let parts: Vec<String> = Category::ALL
            .iter()
            .map(|category| (category, category_bytes(sweep, *category)))
            .filter(|(_, bytes)| *bytes > 0)
            .map(|(category, bytes)| format!("{} {}", format_bytes(bytes), category_label(*category)))
            .collect();
        let breakdown = if parts.is_empty() {
            String::new()
        } else {
            format!(" ({})", parts.join(", "))
        };
        let headline = format!("Sweep found {} stale in {worktrees}{breakdown}", format_bytes(total));
        let _ = writeln!(out, "{}", styles.paint(styles.headline, &headline));
    }

    incremental_table(&mut out, sweep, home, &styles);
    obsolete_table(&mut out, sweep, home, &styles);
    leftover_table(&mut out, sweep, home, &styles);

    let mut notes = Vec::new();
    if !sweep.items.is_empty() {
        notes.push("Sizes are allocated bytes. Blocks that stay in use elsewhere, such as copy-on-write clones of kept files, are not counted.".to_owned());
    }
    if !sweep.obsolete_disabled.is_empty() {
        notes.push(format!(
            "Obsolete dependency builds were not looked for because {}.",
            sweep.obsolete_disabled.join(" and ")
        ));
    }
    for (dir, reason) in &sweep.obsolete_skipped {
        notes.push(format!(
            "Obsolete dependency builds were not looked for in {}: {reason}.",
            display_path(dir, home)
        ));
    }
    if !notes.is_empty() {
        let _ = writeln!(out);
        for note in notes {
            let _ = writeln!(out, "{note}");
        }
    }
    locked_list(&mut out, sweep, home, &styles);
    if !sweep.skipped.is_empty() {
        let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Skipped"));
        for skipped in &sweep.skipped {
            let _ = writeln!(out, "  {}  {}", display_path(&skipped.path, home), skipped.reason);
        }
    }
    if sweep.unreadable > 0 {
        let _ = writeln!(
            out,
            "\n{} could not be read, so the sizes above may be too low.",
            plural(sweep.unreadable as usize, "entry", "entries")
        );
    }
    out
}

fn locked_list(out: &mut String, sweep: &Sweep, home: Option<&Path>, styles: &Styles) {
    if sweep.locked.is_empty() {
        return;
    }
    let heading = format!(
        "Left alone {} that Cargo may be using",
        plural(sweep.locked.len(), "directory", "directories")
    );
    let _ = writeln!(out, "\n{}", styles.paint(styles.warn, &heading));
    for (path, reason) in &sweep.locked {
        let _ = writeln!(out, "  {}  {reason}", display_path(path, home));
    }
}

/// Renders the last lines, which say what was removed.
pub fn final_text(sweep: &Sweep, home: Option<&Path>, color: bool) -> String {
    let styles = Styles::new(color);
    let mut out = String::new();
    let count = sweep.selected().count();
    if count == 0 {
        return out;
    }
    let what = format!("{} ({})", plural(count, "item", "items"), format_bytes(sweep.selected_bytes()));
    if sweep.dry_run {
        let _ = writeln!(out, "\nDry run, nothing was removed. Run without --dry-run to remove {what}.");
        return out;
    }
    if sweep.confirmed == Some(false) {
        let _ = writeln!(out, "Nothing was removed.");
        return out;
    }
    let removed = sweep.removed().count();
    let bytes: u64 = sweep.removed().map(|item| item.bytes).sum();
    let line = format!(
        "Removed {} ({} allocated).",
        plural(removed, "item", "items"),
        format_bytes(bytes)
    );
    let _ = writeln!(out, "\n{}", styles.paint(styles.headline, &line));
    let failed: Vec<&Item> = sweep.selected().filter(|item| item.error.is_some()).collect();
    if !failed.is_empty() {
        let heading = format!("Kept {}", plural(failed.len(), "item", "items"));
        let _ = writeln!(out, "\n{}", styles.paint(styles.warn, &heading));
        for item in failed {
            let path = item.paths.first().map(|path| display_path(path, home)).unwrap_or_default();
            let _ = writeln!(out, "  {path}  {}", item.error.as_deref().unwrap_or_default());
        }
    }
    out
}

fn category_bytes(sweep: &Sweep, category: Category) -> u64 {
    sweep
        .selected()
        .filter(|item| item.category == category)
        .map(|item| item.bytes)
        .sum()
}

fn worktree_cell(item: &Item, home: Option<&Path>) -> String {
    item.worktree
        .as_deref()
        .map(|path| display_path(path, home))
        .unwrap_or_default()
}

/// Writes the rows largest first and sums up the rows beyond [`MAX_ROWS`].
fn limited_table<const N: usize>(
    out: &mut String,
    header: &[&str; N],
    mut rows: Vec<(u64, [String; N])>,
    right_aligned: &[bool; N],
    styles: &Styles,
) {
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let rest: Vec<u64> = rows.iter().skip(MAX_ROWS).map(|(bytes, _)| *bytes).collect();
    let shown: Vec<[String; N]> = rows.into_iter().take(MAX_ROWS).map(|(_, row)| row).collect();
    table(out, header, &shown, right_aligned, styles);
    if !rest.is_empty() {
        let _ = writeln!(
            out,
            "  and {} more, {}",
            rest.len(),
            format_bytes(rest.iter().sum())
        );
    }
}

fn incremental_table(out: &mut String, sweep: &Sweep, home: Option<&Path>, styles: &Styles) {
    let rows: Vec<(u64, [String; 4])> = sweep
        .selected()
        .filter_map(|item| {
            let (krate, state) = match &item.detail {
                Detail::Stale { krate, days } => (krate.clone(), format!("unused for {}", plural(*days as usize, "day", "days"))),
                Detail::Superseded { krate } => (krate.clone(), "superseded session".to_owned()),
                _ => return None,
            };
            Some((
                item.bytes,
                [worktree_cell(item, home), krate, state, format_bytes(item.bytes)],
            ))
        })
        .collect();
    if rows.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Stale incremental data"));
    limited_table(
        out,
        &["WORKTREE", "CRATE", "STATE", "SIZE"],
        rows,
        &[false, false, false, true],
        styles,
    );
}

fn obsolete_table(out: &mut String, sweep: &Sweep, home: Option<&Path>, styles: &Styles) {
    let mut grouped: BTreeMap<(String, String, String), (u64, usize)> = BTreeMap::new();
    for item in sweep.selected() {
        if let Detail::Obsolete { krate, version, .. } = &item.detail {
            let entry = grouped
                .entry((worktree_cell(item, home), krate.clone(), version.clone()))
                .or_default();
            entry.0 += item.bytes;
            entry.1 += 1;
        }
    }
    if grouped.is_empty() {
        return;
    }
    let rows: Vec<(u64, [String; 5])> = grouped
        .into_iter()
        .map(|((worktree, krate, version), (bytes, units))| {
            (bytes, [worktree, krate, version, units.to_string(), format_bytes(bytes)])
        })
        .collect();
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Obsolete dependency builds, versions no worktree resolves to")
    );
    limited_table(
        out,
        &["WORKTREE", "CRATE", "VERSION", "UNITS", "SIZE"],
        rows,
        &[false, false, false, true, true],
        styles,
    );
}

fn leftover_table(out: &mut String, sweep: &Sweep, home: Option<&Path>, styles: &Styles) {
    let rows: Vec<(u64, [String; 4])> = sweep
        .items
        .iter()
        .filter_map(|item| {
            let Detail::Leftover { source, certainty } = &item.detail else {
                return None;
            };
            let state = match (certainty, item.selected) {
                (Certainty::Removed, _) => "worktree removed",
                (Certainty::SourcesGone, true) => "sources deleted",
                (Certainty::SourcesGone, false) => "sources deleted, kept without --include-unmatched",
            };
            let path = item.paths.first().map(|path| display_path(path, home)).unwrap_or_default();
            Some((
                item.bytes,
                [path, display_path(source, home), state.to_owned(), format_bytes(item.bytes)],
            ))
        })
        .collect();
    if rows.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Build directories of removed worktrees")
    );
    limited_table(
        out,
        &["DIRECTORY", "BUILT FROM", "STATE", "SIZE"],
        rows,
        &[false, false, false, true],
        styles,
    );
}

/// Renders the whole sweep as one JSON document.
pub fn json(sweep: &Sweep) -> String {
    let categories: Vec<Value> = Category::ALL
        .iter()
        .map(|category| {
            let items: Vec<Value> = sweep
                .items
                .iter()
                .filter(|item| item.category == *category)
                .map(item_json)
                .collect();
            let mut value = json!({
                "name": match category {
                    Category::Incremental => "incremental",
                    Category::Obsolete => "obsolete_dependencies",
                    Category::Leftover => "removed_worktrees",
                },
                "bytes": category_bytes(sweep, *category),
                "items": items,
            });
            if *category == Category::Obsolete {
                value["checked"] = json!(sweep.obsolete_disabled.is_empty());
                value["not_checked_because"] = json!(sweep.obsolete_disabled);
                value["skipped_directories"] = sweep
                    .obsolete_skipped
                    .iter()
                    .map(|(path, reason)| json!({"path": path.display().to_string(), "reason": reason}))
                    .collect();
                value["units_of_unknown_version"] = json!(sweep.unknown_versions);
            }
            value
        })
        .collect();
    let path_reasons = |entries: &[(std::path::PathBuf, String)]| -> Vec<Value> {
        entries
            .iter()
            .map(|(path, reason)| json!({"path": path.display().to_string(), "reason": reason}))
            .collect()
    };
    let document = json!({
        "command": "cache sweep",
        "schema": 1,
        "dry_run": sweep.dry_run,
        "max_age_days": sweep.max_age,
        "include_unmatched": sweep.include_unmatched,
        "worktrees": sweep.worktrees,
        "categories": categories,
        "found_bytes": sweep.selected_bytes(),
        "removed_bytes": sweep.removed().map(|item| item.bytes).sum::<u64>(),
        "removed_items": sweep.removed().count(),
        "confirmed": sweep.confirmed,
        "locked": path_reasons(&sweep.locked),
        "skipped": sweep
            .skipped
            .iter()
            .map(|skipped| json!({"path": skipped.path.display().to_string(), "reason": skipped.reason}))
            .collect::<Vec<_>>(),
        "unreadable_entries": sweep.unreadable,
    });
    to_json_text(&document)
}

fn item_json(item: &Item) -> Value {
    let mut value = json!({
        "path": item.paths.first().map(|path| path.display().to_string()),
        "paths": item.paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>(),
        "bytes": item.bytes,
        "selected": item.selected,
        "removed": item.removed,
        "error": item.error,
        "worktree": item.worktree.as_ref().map(|path| path.display().to_string()),
    });
    match &item.detail {
        Detail::Stale { krate, days } => {
            value["crate"] = json!(krate);
            value["state"] = json!("stale");
            value["age_days"] = json!(days);
        }
        Detail::Superseded { krate } => {
            value["crate"] = json!(krate);
            value["state"] = json!("superseded_session");
        }
        Detail::Obsolete { krate, version, profile } => {
            value["crate"] = json!(krate);
            value["version"] = json!(version);
            value["profile"] = json!(profile);
        }
        Detail::Leftover { source, certainty } => {
            value["built_from"] = json!(source.display().to_string());
            value["state"] = json!(match certainty {
                Certainty::Removed => "worktree_removed",
                Certainty::SourcesGone => "sources_deleted",
            });
        }
    }
    value
}
