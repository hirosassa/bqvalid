//! Pure decisions behind the `unused_column_in_cte` autofix: which unused select
//! items may be dropped without changing results, and the disjoint edits that
//! drop them. Nothing here touches the AST.

#![cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into the rule by the next PR in the stack")
)]

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Range;

use crate::fix::Edit;

use super::utils::normalize_name;

/// What the autofix needs to know about one CTE's `SELECT` list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CteSelectFacts {
    /// Byte range of every select-list item in source order. A `*` item counts,
    /// so a list with a star never looks "fully removed".
    pub items: Vec<Range<usize>>,
    /// Normalized names ([`normalize_name`](super::utils::normalize_name)) mentioned by GROUP BY / HAVING /
    /// QUALIFY / ORDER BY / WINDOW / PARTITION BY, or by a subquery elsewhere in
    /// the query. Dropping an item with such a name could change results.
    pub protected_names: HashSet<String>,
    /// The CTE as a whole must keep its columns (DISTINCT, ordinal GROUP BY,
    /// consumers that depend on its shape, ...).
    pub blocked: bool,
}

/// An unused select item that is a candidate for removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Position in [`CteSelectFacts::items`].
    pub index: usize,
    /// Every name the item answers to (output alias and source column).
    pub names: Vec<String>,
}

/// The candidates that can be removed without changing results.
pub fn removable_items(facts: &CteSelectFacts, candidates: &[Candidate]) -> BTreeSet<usize> {
    if facts.blocked {
        return BTreeSet::new();
    }
    let removable: BTreeSet<usize> = candidates
        .iter()
        .filter(|c| c.index < facts.items.len())
        .filter(|c| {
            !c.names
                .iter()
                .any(|n| facts.protected_names.contains(&normalize_name(n)))
        })
        .map(|c| c.index)
        .collect();
    // An empty SELECT list is a syntax error, so never remove every item.
    if removable.len() >= facts.items.len() {
        return BTreeSet::new();
    }
    removable
}

/// One edit per removed item such that any subset of them can be applied alone
/// and still leave a well-formed select list. Empty when `removed` is not a
/// proper subset of the items.
///
/// An item followed by a kept item is deleted together with everything up to
/// the next item's start (its own comma and spacing). Items in the trailing run
/// of removed items have no kept item after them, so each takes the comma
/// before it instead: from the previous item's end to its own end. Both shapes
/// tile the list without overlapping, so adjacent removals neither double nor
/// leave commas.
pub fn removal_edits(facts: &CteSelectFacts, removed: &BTreeSet<usize>) -> BTreeMap<usize, Edit> {
    let items = &facts.items;
    let in_order = items
        .windows(2)
        .all(|w| matches!(w, [a, b] if a.end <= b.start));
    let in_bounds = removed.iter().all(|&i| i < items.len());
    if !in_order || !in_bounds || removed.len() >= items.len() {
        return BTreeMap::new();
    }

    let mut edits = BTreeMap::new();
    for &index in removed {
        let kept_after = (index.saturating_add(1)..items.len()).any(|j| !removed.contains(&j));
        let range = if kept_after {
            let next = index.checked_add(1).and_then(|n| items.get(n));
            items
                .get(index)
                .zip(next)
                .map(|(it, nx)| it.start..nx.start)
        } else {
            let prev = index.checked_sub(1).and_then(|p| items.get(p));
            items.get(index).zip(prev).map(|(it, pv)| pv.end..it.end)
        };
        if let Some(range) = range {
            edits.insert(index, Edit::delete(range));
        }
    }
    edits
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]
mod tests {
    use super::*;
    use crate::fix::{Fix, apply_fixes};

    fn facts(items: usize) -> CteSelectFacts {
        CteSelectFacts {
            items: (0..items).map(|i| i * 10..i * 10 + 5).collect(),
            ..CteSelectFacts::default()
        }
    }

    fn cand(index: usize, name: &str) -> Candidate {
        Candidate {
            index,
            names: vec![name.to_string()],
        }
    }

    fn removable(f: &CteSelectFacts, c: &[Candidate]) -> Vec<usize> {
        removable_items(f, c).into_iter().collect()
    }

    #[test]
    fn plain_unused_item_is_removable() {
        assert_eq!(removable(&facts(2), &[cand(1, "b")]), vec![1]);
    }

    #[test]
    fn blocked_cte_removes_nothing() {
        let mut f = facts(2);
        f.blocked = true;
        assert!(removable(&f, &[cand(1, "b")]).is_empty());
    }

    #[test]
    fn protected_name_is_kept_case_insensitively() {
        let mut f = facts(3);
        f.protected_names.insert("b".to_string());
        let c = [cand(1, "B"), cand(2, "c")];
        assert_eq!(removable(&f, &c), vec![2]);
    }

    #[test]
    fn protected_source_name_keeps_an_aliased_item() {
        let mut f = facts(2);
        f.protected_names.insert("raw".to_string());
        let aliased = Candidate {
            index: 1,
            names: vec!["alias".to_string(), "`Raw`".to_string()],
        };
        assert!(removable(&f, &[aliased]).is_empty());
    }

    #[test]
    fn removing_every_item_is_refused() {
        let c = [cand(0, "a"), cand(1, "b")];
        assert!(removable(&facts(2), &c).is_empty());
    }

    #[test]
    fn a_star_item_keeps_the_select_list_non_empty() {
        // item 1 is a `*`, which is never a candidate
        assert_eq!(removable(&facts(2), &[cand(0, "a")]), vec![0]);
    }

    #[test]
    fn candidate_outside_the_list_is_ignored() {
        assert!(removable(&facts(2), &[cand(7, "x")]).is_empty());
    }

    /// Select list `a, b, c, d` laid out on one line starting at byte 0.
    fn line() -> (String, CteSelectFacts) {
        let sql = "a, b, c, d";
        let f = CteSelectFacts {
            items: vec![0..1, 3..4, 6..7, 9..10],
            ..CteSelectFacts::default()
        };
        (sql.to_string(), f)
    }

    fn apply(sql: &str, f: &CteSelectFacts, removed: &[usize]) -> String {
        let set: BTreeSet<usize> = removed.iter().copied().collect();
        let fixes: Vec<Fix> = removal_edits(f, &set)
            .into_values()
            .map(|e| Fix::new(vec![e]))
            .collect();
        apply_fixes(sql, &fixes)
    }

    #[test]
    fn removes_first_middle_and_last_item() {
        let (sql, f) = line();
        assert_eq!(apply(&sql, &f, &[0]), "b, c, d");
        assert_eq!(apply(&sql, &f, &[1]), "a, c, d");
        assert_eq!(apply(&sql, &f, &[3]), "a, b, c");
    }

    #[test]
    fn adjacent_removals_neither_double_nor_leave_commas() {
        let (sql, f) = line();
        assert_eq!(apply(&sql, &f, &[0, 1]), "c, d");
        assert_eq!(apply(&sql, &f, &[1, 2]), "a, d");
        assert_eq!(apply(&sql, &f, &[2, 3]), "a, b");
        assert_eq!(apply(&sql, &f, &[0, 3]), "b, c");
        assert_eq!(apply(&sql, &f, &[0, 1, 2]), "d");
        assert_eq!(apply(&sql, &f, &[1, 2, 3]), "a");
    }

    #[test]
    fn trailing_run_edits_are_valid_when_applied_one_by_one() {
        // If an overlapping fix elsewhere makes `apply_fixes` skip one of the
        // edits, the rest must still leave a well-formed list.
        let (sql, f) = line();
        let removed: BTreeSet<usize> = [2, 3].into_iter().collect();
        let edits = removal_edits(&f, &removed);
        for (_, edit) in edits {
            let out = apply_fixes(&sql, &[Fix::new(vec![edit])]);
            assert!(out == "a, b, d" || out == "a, b, c", "{out}");
        }
    }

    #[test]
    fn multiline_list_keeps_indentation() {
        let sql = "select\n  a,\n  b,\n  c\nfrom t";
        let f = CteSelectFacts {
            items: vec![9..10, 14..15, 19..20],
            ..CteSelectFacts::default()
        };
        assert_eq!(apply(sql, &f, &[0]), "select\n  b,\n  c\nfrom t");
        assert_eq!(apply(sql, &f, &[1]), "select\n  a,\n  c\nfrom t");
        assert_eq!(apply(sql, &f, &[2]), "select\n  a,\n  b\nfrom t");
        assert_eq!(apply(sql, &f, &[1, 2]), "select\n  a\nfrom t");
    }

    #[test]
    fn removing_everything_yields_no_edits() {
        let (_, f) = line();
        let all: BTreeSet<usize> = (0..4).collect();
        assert!(removal_edits(&f, &all).is_empty());
    }

    #[test]
    fn out_of_order_items_yield_no_edits() {
        let f = CteSelectFacts {
            items: vec![5..6, 0..1],
            ..CteSelectFacts::default()
        };
        let removed: BTreeSet<usize> = std::iter::once(0).collect();
        assert!(removal_edits(&f, &removed).is_empty());
    }
}
