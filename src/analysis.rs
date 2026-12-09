//! Cross-worktree analysis of build directory usage.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::layout::{DirUsage, Layout};
use crate::worktree::Worktree;

/// The build directories of one worktree after measuring them.
#[derive(Debug)]
pub struct Measured {
    pub worktree: Worktree,
    pub usage: DirUsage,
    /// Workspace package names with `-` replaced by `_`. Cargo rebuilds these in every worktree.
    pub packages: BTreeSet<String>,
    /// Index of an earlier worktree that already accounts for the same build directory.
    pub shared_with: Option<usize>,
    /// Directory Cargo writes intermediate artifacts to.
    pub build_dir: PathBuf,
    /// Directory Cargo writes final artifacts to.
    pub target_dir: PathBuf,
}

/// Per worktree figures, in the order of the measured worktrees.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub bytes: u64,
    pub incremental: u64,
    /// Bytes of units that another worktree also holds and that this worktree would not need to keep.
    pub duplicated: u64,
    pub layouts: BTreeSet<Layout>,
}

/// A crate that is compiled in more than one worktree.
#[derive(Debug, PartialEq, Eq)]
pub struct DuplicatedCrate {
    pub name: String,
    /// Largest number of worktrees holding one build of this crate.
    pub copies: usize,
    pub wasted: u64,
}

#[derive(Debug, Default)]
pub struct Analysis {
    pub rows: Vec<Row>,
    pub total: u64,
    pub duplicated: u64,
    pub incremental: u64,
    /// Sorted by wasted bytes, largest first.
    pub crates: Vec<DuplicatedCrate>,
}

/// Copies of one unit keyed by normalized name and hash, with the display name and the worktrees
/// that hold a copy together with its size.
type Copies<'a> = BTreeMap<(String, &'a str), (&'a str, Vec<(usize, u64)>)>;

/// Finds dependency builds that exist in several worktrees.
///
/// A unit counts as duplicated when two worktrees hold the same crate and hash.
/// The hash already encodes the profile and the target.
/// The copy in the earliest listed worktree is kept and every other copy counts as duplicated.
/// Units of workspace packages are ignored because sharing them saves no compilation.
pub fn analyze(measured: &[Measured]) -> Analysis {
    let mut analysis = Analysis {
        rows: measured
            .iter()
            .map(|m| Row {
                bytes: m.usage.total,
                incremental: m.usage.incremental,
                duplicated: 0,
                layouts: m.usage.layouts.clone(),
            })
            .collect(),
        ..Analysis::default()
    };
    analysis.total = analysis.rows.iter().map(|row| row.bytes).sum();
    analysis.incremental = analysis.rows.iter().map(|row| row.incremental).sum();

    let workspace: BTreeSet<&String> = measured.iter().flat_map(|m| &m.packages).collect();
    let mut copies: Copies<'_> = BTreeMap::new();
    for (index, m) in measured.iter().enumerate() {
        for (key, bytes) in &m.usage.units {
            let name = key.name.replace('-', "_");
            if workspace.contains(&name) {
                continue;
            }
            let entry = copies
                .entry((name, &key.hash))
                .or_insert((&key.name, Vec::new()));
            entry.1.push((index, *bytes));
        }
    }

    let mut crates: BTreeMap<String, DuplicatedCrate> = BTreeMap::new();
    for ((name, _), (display, holders)) in copies {
        if holders.len() < 2 {
            continue;
        }
        // The earliest listed worktree keeps its copy so the blame does not move when sizes
        // differ by a few blocks between runs.
        let kept = 0;
        let entry = crates.entry(name).or_insert_with(|| DuplicatedCrate {
            name: display.to_owned(),
            copies: 0,
            wasted: 0,
        });
        entry.copies = entry.copies.max(holders.len());
        for (position, (index, bytes)) in holders.iter().enumerate() {
            if position != kept {
                analysis.rows[*index].duplicated += bytes;
                analysis.duplicated += bytes;
                entry.wasted += bytes;
            }
        }
    }
    analysis.crates = crates
        .into_values()
        .filter(|krate| krate.wasted > 0)
        .collect();
    analysis
        .crates
        .sort_by(|a, b| b.wasted.cmp(&a.wasted).then_with(|| a.name.cmp(&b.name)));
    analysis
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::{Measured, analyze};
    use crate::layout::{DirUsage, UnitKey};
    use crate::worktree::Worktree;

    fn key(profile: &str, name: &str, hash: &str) -> UnitKey {
        UnitKey {
            profile: profile.to_owned(),
            name: name.to_owned(),
            hash: hash.to_owned(),
        }
    }

    fn measured(units: &[(UnitKey, u64)], extra: u64) -> Measured {
        let mut usage = DirUsage::default();
        for (unit, bytes) in units {
            usage.units.insert(unit.clone(), *bytes);
            usage.total += bytes;
        }
        usage.total += extra;
        Measured {
            worktree: Worktree {
                path: PathBuf::from("/w"),
                branch: None,
                bare: false,
                detached: false,
                locked: false,
                prunable: false,
            },
            usage,
            packages: BTreeSet::new(),
            shared_with: None,
            build_dir: PathBuf::new(),
            target_dir: PathBuf::new(),
        }
    }

    #[test]
    fn keeps_the_first_copy_and_counts_the_rest() {
        let serde = key("debug", "serde", "aaaaaaaaaaaaaaaa");
        let all = [
            measured(&[(serde.clone(), 100)], 10),
            measured(&[(serde.clone(), 120)], 10),
            measured(&[(serde.clone(), 100)], 10),
        ];
        let analysis = analyze(&all);
        assert_eq!(analysis.total, 350);
        assert_eq!(analysis.duplicated, 220);
        let per_row: Vec<u64> = analysis.rows.iter().map(|row| row.duplicated).collect();
        assert_eq!(per_row, [0, 120, 100]);
        assert_eq!(analysis.crates[0].name, "serde");
        assert_eq!(analysis.crates[0].copies, 3);
        assert_eq!(analysis.crates[0].wasted, 220);
    }

    #[test]
    fn ignores_units_that_differ_by_hash() {
        let all = [
            measured(
                &[
                    (key("debug", "syn", "1111111111111111"), 50),
                    (key("debug", "app", "2222222222222222"), 70),
                ],
                0,
            ),
            measured(
                &[
                    (key("release", "syn", "4444444444444444"), 50),
                    (key("debug", "app", "3333333333333333"), 70),
                ],
                0,
            ),
        ];
        let analysis = analyze(&all);
        assert_eq!(analysis.duplicated, 0);
        assert!(analysis.crates.is_empty());
    }

    #[test]
    fn matches_units_found_under_different_profile_paths() {
        let all = [
            measured(&[(key("debug", "syn", "1111111111111111"), 50)], 0),
            measured(&[(key("cache/debug", "syn", "1111111111111111"), 50)], 0),
        ];
        assert_eq!(analyze(&all).duplicated, 50);
    }

    #[test]
    fn ignores_workspace_packages_and_matches_names_across_spellings() {
        let mut first = measured(
            &[
                (key("debug", "my-app", "1111111111111111"), 900),
                (key("debug", "proc-macro2", "2222222222222222"), 40),
            ],
            0,
        );
        first.packages.insert("my_app".to_owned());
        let mut second = measured(
            &[
                (key("debug", "my-app", "1111111111111111"), 900),
                (key("debug", "proc_macro2", "2222222222222222"), 40),
            ],
            0,
        );
        second.packages.insert("my_app".to_owned());
        let analysis = analyze(&[first, second]);
        assert_eq!(analysis.duplicated, 40);
        assert_eq!(analysis.crates.len(), 1);
        assert_eq!(analysis.crates[0].name, "proc-macro2");
    }

    #[test]
    fn leaves_out_crates_whose_copies_take_no_space() {
        let all = [
            measured(&[(key("debug", "syn", "1111111111111111"), 50)], 0),
            measured(&[(key("debug", "syn", "1111111111111111"), 0)], 0),
        ];
        let analysis = analyze(&all);
        assert_eq!(analysis.duplicated, 0);
        assert!(analysis.crates.is_empty());
    }

    #[test]
    fn ranks_crates_by_wasted_bytes() {
        let small = key("debug", "small", "1111111111111111");
        let large = key("debug", "large", "2222222222222222");
        let all = [
            measured(&[(small.clone(), 10), (large.clone(), 500)], 0),
            measured(&[(small, 10), (large, 500)], 0),
        ];
        let analysis = analyze(&all);
        let names: Vec<&str> = analysis.crates.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["large", "small"]);
        assert_eq!(analysis.duplicated, 510);
    }
}
