//! Text and JSON output of `descale cache sweep`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{Category, Detail, Item, Sweep};
use crate::orphans::Certainty;
use crate::render::to_json_text;
use crate::ui::{Styles, display_path, format_bytes, table};

/// Rows listed per category before the rest is summed up.
const MAX_ROWS: usize = 10;

/// Other Cargo workspaces named in a note before the rest is counted.
const MAX_WORKSPACES: usize = 3;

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
    let worktrees = plural(sweep.worktrees.len(), "worktree", "worktrees");
    let total = sweep.selected_bytes();
    if sweep.selected().next().is_none() {
        let _ = writeln!(
            out,
            "{}",
            styles.paint(styles.headline, &format!("Nothing to sweep in {worktrees}"))
        );
    } else {
        let parts: Vec<String> = Category::ALL
            .iter()
            .map(|category| (category, category_bytes(sweep, *category)))
            .filter(|(_, bytes)| *bytes > 0)
            .map(|(category, bytes)| {
                format!("{} {}", format_bytes(bytes), category_label(*category))
            })
            .collect();
        let breakdown = if parts.is_empty() {
            String::new()
        } else {
            format!(" ({})", parts.join(", "))
        };
        let headline = format!(
            "Sweep found {} stale in {worktrees}{breakdown}",
            format_bytes(total)
        );
        let _ = writeln!(out, "{}", styles.paint(styles.headline, &headline));
    }

    if let Some(parent) = common_parent(&sweep.worktrees) {
        if sweep.items.iter().any(|item| item.worktree.is_some()) {
            let _ = writeln!(
                out,
                "Worktrees are shown relative to {}",
                display_path(&parent, home)
            );
        }
    }
    incremental_table(&mut out, sweep, home, &styles);
    obsolete_table(&mut out, sweep, home, &styles);
    leftover_table(&mut out, sweep, home, &styles);

    let mut notes = Vec::new();
    if sweep.sharing_seen && sweep.selected().next().is_some() {
        notes.push("Some files share blocks through copy-on-write. Blocks shared with kept files in the build directories are not counted, blocks shared with files elsewhere, such as clones or snapshots, are, so less space may be freed.".to_owned());
    }
    if !sweep.obsolete_disabled.is_empty() {
        notes.push(format!(
            "Obsolete dependency builds were not looked for because {}.",
            sweep.obsolete_disabled.join(" and ")
        ));
    }
    if !sweep.other_workspaces.is_empty() && sweep.obsolete_disabled.is_empty() {
        let shown: Vec<String> = sweep
            .other_workspaces
            .iter()
            .take(MAX_WORKSPACES)
            .map(|path| display_path(path, home))
            .collect();
        let more = sweep.other_workspaces.len().saturating_sub(MAX_WORKSPACES);
        notes.push(format!(
            "Builds of {} that may share the build directories count as in use: {}{}.",
            plural(
                sweep.other_workspaces.len(),
                "other Cargo workspace",
                "other Cargo workspaces"
            ),
            shown.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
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
            let _ = writeln!(
                out,
                "  {}  {}",
                display_path(&skipped.path, home),
                skipped.reason
            );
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
    let what = format!(
        "{} ({})",
        selection_summary(sweep),
        format_bytes(sweep.selected_bytes())
    );
    if sweep.dry_run {
        let _ = writeln!(
            out,
            "\nDry run, nothing was removed. Run without --dry-run to remove {what}."
        );
        return out;
    }
    if sweep.confirmed == Some(false) {
        let _ = writeln!(out, "Nothing was removed.");
        return out;
    }
    let removed: Vec<&Item> = sweep.removed().collect();
    let bytes: u64 = removed.iter().map(|item| item.freed).sum();
    let line = format!(
        "Removed {} ({} allocated).",
        summary(&removed),
        format_bytes(bytes)
    );
    let _ = writeln!(out, "\n{}", styles.paint(styles.headline, &line));
    let failed: Vec<&Item> = sweep
        .selected()
        .filter(|item| item.error.is_some())
        .collect();
    if !failed.is_empty() {
        let heading = format!("Kept {}", plural(failed.len(), "item", "items"));
        let _ = writeln!(out, "\n{}", styles.paint(styles.warn, &heading));
        for item in failed {
            let path = item
                .paths
                .first()
                .map(|path| display_path(path, home))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  {path}  {}",
                item.error.as_deref().unwrap_or_default()
            );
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

/// Describes the selected items, such as `29 items (27 dependency units, 2 incremental
/// directories)`.
pub fn selection_summary(sweep: &Sweep) -> String {
    let selected: Vec<&Item> = sweep.selected().collect();
    summary(&selected)
}

fn summary(items: &[&Item]) -> String {
    let count = |category| {
        items
            .iter()
            .filter(|item| item.category == category)
            .count()
    };
    let parts: Vec<String> = [
        (
            count(Category::Obsolete),
            "dependency unit",
            "dependency units",
        ),
        (
            count(Category::Incremental),
            "incremental directory",
            "incremental directories",
        ),
        (
            count(Category::Leftover),
            "build directory",
            "build directories",
        ),
    ]
    .into_iter()
    .filter(|(count, _, _)| *count > 0)
    .map(|(count, one, many)| plural(count, one, many))
    .collect();
    let total = plural(items.len(), "item", "items");
    match parts.as_slice() {
        [] => total,
        [only] => only.clone(),
        _ => format!("{total} ({})", parts.join(", ")),
    }
}

/// The deepest directory that holds all `paths`, when there are several.
fn common_parent(paths: &[PathBuf]) -> Option<PathBuf> {
    let first = paths.first()?.parent()?;
    let parent = first
        .ancestors()
        .find(|candidate| paths.iter().all(|path| path.starts_with(candidate)))?;
    (paths.len() > 1 && parent.parent().is_some()).then(|| parent.to_path_buf())
}

/// The worktree of an item relative to the directory that holds all worktrees.
fn worktree_cell(sweep: &Sweep, item: &Item, home: Option<&Path>) -> String {
    let Some(worktree) = item.worktree.as_deref() else {
        return String::new();
    };
    match common_parent(&sweep.worktrees) {
        Some(parent) => match worktree.strip_prefix(&parent) {
            Ok(relative) if !relative.as_os_str().is_empty() => relative.display().to_string(),
            _ => display_path(worktree, home),
        },
        None => worktree
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| display_path(worktree, home)),
    }
}

/// A path as text without the `\\?\` prefix of Windows verbatim paths.
fn plain(path: &Path) -> String {
    let text = path.display().to_string();
    match text.strip_prefix(r"\\?\") {
        Some(rest) => rest.to_owned(),
        None => text,
    }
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
    let rest: Vec<u64> = rows
        .iter()
        .skip(MAX_ROWS)
        .map(|(bytes, _)| *bytes)
        .collect();
    let shown: Vec<[String; N]> = rows
        .into_iter()
        .take(MAX_ROWS)
        .map(|(_, row)| row)
        .collect();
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
    let rows: Vec<(u64, [String; 5])> = sweep
        .selected()
        .filter_map(|item| {
            let (krate, profile, state) = match &item.detail {
                Detail::Stale {
                    krate,
                    days: 0,
                    profile,
                } => (krate, profile, "unused for less than a day".to_owned()),
                Detail::Stale {
                    krate,
                    days,
                    profile,
                } => (
                    krate,
                    profile,
                    format!("unused for {}", plural(*days as usize, "day", "days")),
                ),
                Detail::Superseded { krate, profile } => {
                    (krate, profile, "superseded session".to_owned())
                }
                _ => return None,
            };
            Some((
                item.bytes,
                [
                    worktree_cell(sweep, item, home),
                    profile.clone(),
                    krate.clone(),
                    state,
                    format_bytes(item.bytes),
                ],
            ))
        })
        .collect();
    if rows.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Stale incremental data")
    );
    limited_table(
        out,
        &["WORKTREE", "PROFILE", "CRATE", "STATE", "SIZE"],
        rows,
        &[false, false, false, false, true],
        styles,
    );
}

fn obsolete_table(out: &mut String, sweep: &Sweep, home: Option<&Path>, styles: &Styles) {
    let mut grouped: BTreeMap<(String, String, String, String), (u64, usize)> = BTreeMap::new();
    for item in sweep.selected() {
        if let Detail::Obsolete {
            krate,
            version,
            profile,
        } = &item.detail
        {
            let key = (
                worktree_cell(sweep, item, home),
                profile.clone(),
                krate.clone(),
                version.clone(),
            );
            let entry = grouped.entry(key).or_default();
            entry.0 += item.bytes;
            entry.1 += 1;
        }
    }
    if grouped.is_empty() {
        return;
    }
    let rows: Vec<(u64, [String; 6])> = grouped
        .into_iter()
        .map(|((worktree, profile, krate, version), (bytes, units))| {
            (
                bytes,
                [
                    worktree,
                    profile,
                    krate,
                    version,
                    units.to_string(),
                    format_bytes(bytes),
                ],
            )
        })
        .collect();
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(
            styles.section,
            "Obsolete dependency builds, versions no worktree resolves to"
        )
    );
    limited_table(
        out,
        &["WORKTREE", "PROFILE", "CRATE", "VERSION", "UNITS", "SIZE"],
        rows,
        &[false, false, false, false, true, true],
        styles,
    );
}

fn leftover_table(out: &mut String, sweep: &Sweep, home: Option<&Path>, styles: &Styles) {
    let rows: Vec<(u64, [String; 4])> = sweep
        .items
        .iter()
        .filter_map(|item| {
            let Detail::Leftover {
                source,
                certainty,
                recent,
            } = &item.detail
            else {
                return None;
            };
            let state = match (certainty, recent, item.selected) {
                (Certainty::Removed, false, _) => "git lists the worktree as missing",
                (Certainty::Removed, true, _) => {
                    "git lists the worktree as missing, recently used, kept"
                }
                (Certainty::SourcesGone, true, _) => "sources deleted, recently used, kept",
                (Certainty::SourcesGone, false, true) => "sources deleted",
                (Certainty::SourcesGone, false, false) => {
                    "sources deleted, kept without --include-unmatched"
                }
            };
            let path = item
                .paths
                .first()
                .map(|path| display_path(path, home))
                .unwrap_or_default();
            Some((
                item.bytes,
                [
                    path,
                    display_path(source, home),
                    state.to_owned(),
                    format_bytes(item.bytes),
                ],
            ))
        })
        .collect();
    if rows.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "\n{}",
        styles.paint(styles.section, "Build directories of missing worktrees")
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
                    .map(|(path, reason)| json!({"path": plain(path), "reason": reason}))
                    .collect();
                value["units_of_unknown_version"] = json!(sweep.unknown_versions);
            }
            value
        })
        .collect();
    let path_reasons = |entries: &[(std::path::PathBuf, String)]| -> Vec<Value> {
        entries
            .iter()
            .map(|(path, reason)| json!({"path": plain(path), "reason": reason}))
            .collect()
    };
    let document = json!({
        "command": "cache sweep",
        "schema": 1,
        "dry_run": sweep.dry_run,
        "max_age_days": sweep.max_age,
        "include_unmatched": sweep.include_unmatched,
        "worktrees": sweep.worktrees.iter().map(|path| plain(path)).collect::<Vec<_>>(),
        "other_workspaces": sweep
            .other_workspaces
            .iter()
            .map(|path| plain(path))
            .collect::<Vec<_>>(),
        "categories": categories,
        "found_bytes": sweep.selected_bytes(),
        "removed_bytes": sweep.removed().map(|item| item.freed).sum::<u64>(),
        "blocks_shared_with_other_files": sweep.sharing_seen,
        "removed_items": sweep.removed().count(),
        "confirmed": sweep.confirmed,
        "locked": path_reasons(&sweep.locked),
        "skipped": sweep
            .skipped
            .iter()
            .map(|skipped| json!({"path": plain(&skipped.path), "reason": skipped.reason}))
            .collect::<Vec<_>>(),
        "unreadable_entries": sweep.unreadable,
    });
    to_json_text(&document)
}

fn item_json(item: &Item) -> Value {
    let mut value = json!({
        "path": item.paths.first().map(|path| plain(path)),
        "paths": item.paths.iter().map(|path| plain(path)).collect::<Vec<_>>(),
        "bytes": item.bytes,
        "may_share_blocks_with_other_files": item.shares_blocks,
        "selected": item.selected,
        "removed": item.removed,
        "freed_bytes": item.freed,
        "error": item.error,
        "worktree": item.worktree.as_ref().map(|path| plain(path)),
    });
    match &item.detail {
        Detail::Stale {
            krate,
            days,
            profile,
        } => {
            value["crate"] = json!(krate);
            value["profile"] = json!(profile);
            value["state"] = json!("stale");
            value["age_days"] = json!(days);
        }
        Detail::Superseded { krate, profile } => {
            value["crate"] = json!(krate);
            value["profile"] = json!(profile);
            value["state"] = json!("superseded_session");
        }
        Detail::Obsolete {
            krate,
            version,
            profile,
        } => {
            value["crate"] = json!(krate);
            value["version"] = json!(version);
            value["profile"] = json!(profile);
        }
        Detail::Leftover {
            source,
            certainty,
            recent,
        } => {
            value["built_from"] = json!(plain(source));
            value["state"] = json!(match certainty {
                Certainty::Removed => "worktree_missing",
                Certainty::SourcesGone => "sources_deleted",
            });
            value["recently_used"] = json!(recent);
        }
    }
    value
}
