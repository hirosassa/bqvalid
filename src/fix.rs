//! Autofix primitives: [`Fix`] / [`Edit`] describe a source rewrite and
//! [`apply_fixes`] applies a batch of them to a SQL string.

use googlesql::Module;
use std::ops::Range;

/// Replace `byte_range` of the source with `replacement`. Offsets are absolute
/// byte offsets into the whole input (not relative to a statement).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub byte_range: Range<usize>,
    pub replacement: String,
}

impl Edit {
    /// An edit that deletes `byte_range`.
    pub const fn delete(byte_range: Range<usize>) -> Self {
        Self {
            byte_range,
            replacement: String::new(),
        }
    }

    /// An edit that deletes `byte_range` together with the whitespace right
    /// before it, so removing a clause does not leave a blank gap behind.
    pub fn delete_with_leading_whitespace(sql: &str, byte_range: Range<usize>) -> Self {
        let start = sql
            .get(..byte_range.start)
            .map_or(byte_range.start, |head| {
                let trimmed = head.trim_end_matches(char::is_whitespace);
                let trailing_comment = trimmed
                    .rsplit('\n')
                    .next()
                    .is_some_and(|line| line.contains("--") || line.contains('#'));
                let gap = head.get(trimmed.len()..).unwrap_or_default();
                match gap.find('\n') {
                    // Keep the newline that ends a line comment, or the text after the
                    // deleted clause would be swallowed by the comment.
                    Some(newline) if trailing_comment => {
                        trimmed.len().saturating_add(newline).saturating_add(1)
                    }
                    _ => trimmed.len(),
                }
            });
        Self::delete(start..byte_range.end)
    }

    /// True when the two edits share bytes. A zero-width insertion shares none,
    /// so it never conflicts with an edit that merely starts or ends at its
    /// offset (it goes before the edit starting there); it conflicts only when
    /// strictly inside a non-empty range. Insertions at the same offset do not
    /// conflict either and keep their input order; see [`apply_fixes_counted`].
    const fn overlaps(&self, other: &Self) -> bool {
        let (a, b) = (&self.byte_range, &other.byte_range);
        a.start < b.end && b.start < a.end
    }

    /// True when the range lies inside `sql` on UTF-8 character boundaries.
    const fn is_valid_for(&self, sql: &str) -> bool {
        let Range { start, end } = self.byte_range;
        start <= end && sql.is_char_boundary(start) && sql.is_char_boundary(end)
    }
}

/// A set of edits that must be applied together or not at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    pub edits: Vec<Edit>,
}

impl Fix {
    pub const fn new(edits: Vec<Edit>) -> Self {
        Self { edits }
    }

    fn start(&self) -> usize {
        self.edits
            .iter()
            .map(|e| e.byte_range.start)
            .min()
            .unwrap_or(usize::MAX)
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.edits
            .iter()
            .any(|a| other.edits.iter().any(|b| a.overlaps(b)))
    }

    /// True when no two of this fix's own edits touch the same bytes.
    fn is_self_consistent(&self) -> bool {
        self.edits.iter().enumerate().all(|(i, a)| {
            self.edits
                .iter()
                .skip(i.saturating_add(1))
                .all(|b| !a.overlaps(b))
        })
    }
}

/// Apply `fixes` to `sql` and return the rewritten text.
///
/// Fixes are considered in source order; a fix that overlaps one already
/// accepted, or whose ranges fall outside `sql` or inside a multi-byte
/// character, is skipped. The accepted edits are applied back to front so
/// earlier offsets stay valid.
///
/// At one offset an insertion lands before the edit that starts there, so
/// adjacent fixes both apply whatever order the caller listed them in.
/// Insertions at the same offset appear in the order of their fixes (fixes are
/// ordered by start offset, ties by input order) and then of their edits.
pub fn apply_fixes(sql: &str, fixes: &[Fix]) -> String {
    apply_fixes_counted(sql, fixes).0
}

/// Like [`apply_fixes`], also returning how many fixes were actually applied
/// (skipped overlapping or invalid fixes are not counted).
pub fn apply_fixes_counted<'a>(
    sql: &str,
    fixes: impl IntoIterator<Item = &'a Fix>,
) -> (String, usize) {
    let mut ordered: Vec<&Fix> = fixes.into_iter().collect();
    ordered.sort_by_key(|fix| fix.start());

    let mut accepted: Vec<&Fix> = Vec::new();
    for fix in ordered {
        let valid = !fix.edits.is_empty()
            && fix.edits.iter().all(|e| e.is_valid_for(sql))
            && fix.is_self_consistent();
        if valid && !accepted.iter().any(|a| a.overlaps(fix)) {
            accepted.push(fix);
        }
    }

    // Ascending source order is (start, insertions before non-empty edits); the
    // stable sort keeps fix/edit order between insertions at the same offset.
    // Applying it in reverse (so earlier offsets stay valid) means the edit at
    // an offset is applied first and the insertion then lands ahead of its text.
    let mut edits: Vec<&Edit> = accepted.iter().flat_map(|f| &f.edits).collect();
    edits.sort_by_key(|e| (e.byte_range.start, !e.byte_range.is_empty()));

    let mut result = sql.to_string();
    for edit in edits.into_iter().rev() {
        result.replace_range(edit.byte_range.clone(), &edit.replacement);
    }
    (result, accepted.len())
}

/// Unified diff of `old` -> `new` for `path`; empty when equal. Headers use the
/// `a/<path>` / `b/<path>` form so the output feeds `git apply` and `patch -p1`.
pub fn unified_diff(path: &str, old: &str, new: &str) -> String {
    similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string()
}

/// True when `sql` parses as a complete script without a syntax error. Used to
/// confirm that fixed output is still valid before it replaces the original.
pub fn parses_cleanly(module: &mut Module, sql: &str) -> bool {
    module
        .parse_statements(sql)
        .is_ok_and(|parsed| parsed.error().is_none())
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

    fn replace(range: Range<usize>, with: &str) -> Fix {
        Fix::new(vec![Edit {
            byte_range: range,
            replacement: with.to_string(),
        }])
    }

    #[test]
    fn applies_edits_back_to_front() {
        let fixes = [replace(0..1, "XX"), replace(4..5, "")];
        assert_eq!(apply_fixes("abcde", &fixes), "XXbcd");
    }

    #[test]
    fn input_order_does_not_matter() {
        let fixes = [replace(4..5, ""), replace(0..1, "XX")];
        assert_eq!(apply_fixes("abcde", &fixes), "XXbcd");
    }

    #[test]
    fn overlapping_fix_is_skipped_keeping_the_first() {
        let fixes = [replace(2..5, "Y"), replace(0..3, "X")];
        assert_eq!(apply_fixes("abcdef", &fixes), "Xdef");
    }

    #[test]
    fn adjacent_fixes_both_apply() {
        let fixes = [replace(0..2, ""), replace(2..4, "")];
        assert_eq!(apply_fixes("abcdef", &fixes), "ef");
    }

    #[test]
    fn multi_edit_fix_is_atomic_when_one_edit_overlaps() {
        let two_edits = Fix::new(vec![Edit::delete(0..1), Edit::delete(4..5)]);
        let blocker = replace(3..6, "");
        // `blocker` starts at 3, `two_edits` at 0, so two_edits wins and the
        // blocker (overlapping its second edit) is dropped entirely.
        assert_eq!(apply_fixes("abcdefg", &[blocker, two_edits]), "bcdfg");
    }

    #[test]
    fn insertion_goes_before_an_edit_starting_at_the_same_offset() {
        let sql = "abcdefghij";
        let (insert, edit) = (replace(5..5, "X"), replace(5..8, "Y"));
        let expected = ("abcdeXYij".to_string(), 2);
        assert_eq!(
            apply_fixes_counted(sql, [&insert, &edit]),
            expected,
            "insertion listed first"
        );
        assert_eq!(
            apply_fixes_counted(sql, [&edit, &insert]),
            expected,
            "insertion listed last"
        );
    }

    #[test]
    fn insertion_stays_after_an_edit_ending_at_the_same_offset() {
        let sql = "abcdefghij";
        let (insert, delete) = (replace(8..8, "X"), replace(3..8, ""));
        let expected = ("abcXij".to_string(), 2);
        assert_eq!(apply_fixes_counted(sql, [&insert, &delete]), expected);
        assert_eq!(apply_fixes_counted(sql, [&delete, &insert]), expected);
    }

    #[test]
    fn insertions_at_the_same_offset_keep_input_order() {
        let sql = "abcdefghij";
        let (first, second) = (replace(5..5, "A"), replace(5..5, "B"));
        assert_eq!(
            apply_fixes_counted(sql, [&first, &second]),
            ("abcdeABfghij".to_string(), 2)
        );
        assert_eq!(
            apply_fixes_counted(sql, [&second, &first]),
            ("abcdeBAfghij".to_string(), 2)
        );
    }

    #[test]
    fn multi_edit_fix_with_boundary_insertion_composes_with_neighbours() {
        let sql = "abcdefghijk";
        let with_insert = Fix::new(vec![Edit::delete(0..2), replace(8..8, "Z").edits.remove(0)]);
        let (middle, tail) = (replace(3..8, ""), replace(8..10, ""));
        let expected = ("cZk".to_string(), 3);
        assert_eq!(
            apply_fixes_counted(sql, [&with_insert, &middle, &tail]),
            expected
        );
        assert_eq!(
            apply_fixes_counted(sql, [&tail, &middle, &with_insert]),
            expected
        );
    }

    #[test]
    fn insertion_inside_an_edit_is_still_a_conflict() {
        let sql = "abcdefghij";
        let fixes = [replace(3..8, ""), replace(5..5, "X")];
        assert_eq!(apply_fixes_counted(sql, &fixes), ("abcij".to_string(), 1));
    }

    #[test]
    fn out_of_range_fix_is_ignored() {
        assert_eq!(apply_fixes("abc", &[replace(2..9, "")]), "abc");
    }

    #[test]
    fn inverted_range_is_ignored() {
        #[allow(clippy::reversed_empty_ranges, reason = "deliberately invalid")]
        let fix = replace(2..1, "");
        assert_eq!(apply_fixes("abc", &[fix]), "abc");
    }

    #[test]
    fn range_inside_a_multibyte_char_is_ignored() {
        // "日" is 3 bytes; offset 1 is not a character boundary.
        assert_eq!(apply_fixes("日本", &[replace(1..3, "")]), "日本");
    }

    #[test]
    fn multibyte_text_is_edited_on_boundaries() {
        assert_eq!(apply_fixes("日本語", &[replace(3..6, "")]), "日語");
    }

    #[test]
    fn delete_with_leading_whitespace_swallows_preceding_blanks() {
        let sql = "from t\n  order by x\n)";
        let start = sql.find("order").unwrap();
        let edit = Edit::delete_with_leading_whitespace(sql, start..start + "order by x".len());
        assert_eq!(apply_fixes(sql, &[Fix::new(vec![edit])]), "from t\n)");
    }

    #[test]
    fn counted_reports_only_applied_fixes() {
        let fixes = [replace(0..3, ""), replace(2..4, ""), replace(5..6, "")];
        assert_eq!(
            apply_fixes_counted("abcdefg", &fixes),
            ("deg".to_string(), 2)
        );
    }

    #[test]
    fn unified_diff_shows_changes_and_is_empty_when_equal() {
        let diff = unified_diff("a.sql", "x\ny\n", "x\nz\n");
        assert!(diff.contains("--- a/a.sql") && diff.contains("+++ b/a.sql"));
        assert!(diff.contains("-y") && diff.contains("+z"));
        assert!(unified_diff("a.sql", "x\n", "x\n").is_empty());
    }

    #[test]
    fn fix_with_self_overlapping_edits_is_ignored() {
        let fix = Fix::new(vec![Edit::delete(0..5), Edit::delete(2..4)]);
        assert_eq!(apply_fixes("abcdefg", &[fix]), "abcdefg");
    }

    #[test]
    fn delete_keeps_the_newline_ending_a_line_comment() {
        let sql = "(SELECT a FROM t -- note\n ORDER BY a) UNION ALL SELECT b";
        let start = sql.find("ORDER").unwrap();
        let edit = Edit::delete_with_leading_whitespace(sql, start..start + "ORDER BY a".len());
        assert_eq!(
            apply_fixes(sql, &[Fix::new(vec![edit])]),
            "(SELECT a FROM t -- note\n) UNION ALL SELECT b"
        );
    }

    #[test]
    fn fix_without_edits_is_not_counted_as_applied() {
        let empty = Fix::new(Vec::new());
        assert_eq!(apply_fixes_counted("abc", [&empty]), ("abc".to_string(), 0));
    }

    #[test]
    fn no_fixes_returns_input_unchanged() {
        assert_eq!(apply_fixes("select 1", &[]), "select 1");
    }

    #[test]
    fn parses_cleanly_distinguishes_valid_and_broken_sql() {
        let mut module = crate::build_module().expect("googlesql module builds");
        assert!(parses_cleanly(&mut module, "SELECT 1; SELECT 2"));
        assert!(!parses_cleanly(&mut module, "SELECT FROM WHERE"));
        assert!(!parses_cleanly(&mut module, "SELECT 1; SELECT FROM"));
    }
}
