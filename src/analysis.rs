//! Cross-worktree analysis of build directory usage.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::layout::{DirUsage, Layout, UnitKey};
use crate::worktree::Worktree;

/// The build directories of one worktree after measuring them.
#[derive(Debug)]
pub struct Measured {
    pub worktree: Worktree,
    pub usage: DirUsage,
    /// Index of an earlier worktree that already accounts for the same build directory.
    pub shared_with: Option<usize>,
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

/// Finds dependency builds that exist in several worktrees.
///
/// A unit counts as duplicated when two worktrees hold the same crate, hash and profile.
/// The largest copy is kept and every other copy counts as duplicated.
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

    let mut copies: BTreeMap<&UnitKey, Vec<(usize, u64)>> = BTreeMap::new();
    for (index, m) in measured.iter().enumerate() {
        for (key, bytes) in &m.usage.units {
            copies.entry(key).or_default().push((index, *bytes));
        }
    }

    let mut crates: BTreeMap<&str, DuplicatedCrate> = BTreeMap::new();
    for (key, holders) in copies {
        if holders.len() < 2 {
            continue;
        }
        let mut kept = 0;
        for (position, (_, bytes)) in holders.iter().enumerate() {
            if *bytes > holders[kept].1 {
                kept = position;
            }
        }
        let entry = crates.entry(&key.name).or_insert_with(|| DuplicatedCrate {
            name: key.name.clone(),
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
    analysis.crates = crates.into_values().collect();
    analysis
        .crates
        .sort_by(|a, b| b.wasted.cmp(&a.wasted).then_with(|| a.name.cmp(&b.name)));
    analysis
}

#[cfg(test)]
mod tests {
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
                prunable: false,
            },
            usage,
            shared_with: None,
        }
    }

    #[test]
    fn keeps_the_largest_copy_and_counts_the_rest() {
        let serde = key("debug", "serde", "aaaaaaaaaaaaaaaa");
        let all = [
            measured(&[(serde.clone(), 100)], 10),
            measured(&[(serde.clone(), 120)], 10),
            measured(&[(serde.clone(), 100)], 10),
        ];
        let analysis = analyze(&all);
        assert_eq!(analysis.total, 350);
        assert_eq!(analysis.duplicated, 200);
        let per_row: Vec<u64> = analysis.rows.iter().map(|row| row.duplicated).collect();
        assert_eq!(per_row, [100, 0, 100]);
        assert_eq!(analysis.crates[0].name, "serde");
        assert_eq!(analysis.crates[0].copies, 3);
        assert_eq!(analysis.crates[0].wasted, 200);
    }

    #[test]
    fn ignores_units_that_differ_by_hash_or_profile() {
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
                    (key("release", "syn", "1111111111111111"), 50),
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
