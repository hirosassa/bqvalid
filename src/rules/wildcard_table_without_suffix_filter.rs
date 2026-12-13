use crate::ast::NodeRef;

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::helpers::{
    find_child_of_kind, find_parent_select, get_node_text, is_table_suffix_reference,
    one_based_start,
};
use crate::rules::rule::Rule;

const RULE_ID: &str = "wildcard_table_without_suffix_filter";

/// Flags a wildcard table (`` `dataset.events_*` ``) queried without a
/// `_TABLE_SUFFIX` condition in the WHERE clause.
///
/// Without that filter BigQuery scans every table the wildcard matches, so the
/// bytes billed grow with each new shard while the result stays correct.
pub struct WildcardTableWithoutSuffixFilter;

impl Rule for WildcardTableWithoutSuffixFilter {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_node(&self, node: NodeRef<'_>, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        if node.kind() != "ASTTablePathExpression" || !is_wildcard_table(&node, sql) {
            return;
        }
        if find_parent_select(&node).is_some_and(|select| filters_table_suffix(&select, sql)) {
            return;
        }
        let (row, col) = one_based_start(&node);
        diagnostics.push(Diagnostic::new(
            RULE_ID,
            Severity::Warning,
            row,
            col,
            "Full scan will cause! Wildcard table is queried without a _TABLE_SUFFIX condition in WHERE"
                .to_string(),
        ));
    }
}

/// True when the table reference is a wildcard table: its path ends in `*`
/// (googlesql only parses the backticked form, so the `*` is inside the quotes).
fn is_wildcard_table(table: &NodeRef<'_>, sql: &str) -> bool {
    find_child_of_kind(table, "ASTPathExpression").is_some_and(|path| {
        get_node_text(&path, sql)
            .trim_end_matches('`')
            .ends_with('*')
    })
}

/// True when the SELECT's own WHERE clause mentions `_TABLE_SUFFIX`.
fn filters_table_suffix(select: &NodeRef<'_>, sql: &str) -> bool {
    find_child_of_kind(select, "ASTWhereClause").is_some_and(|where_clause| {
        where_clause
            .pre_order()
            .iter()
            .any(|node| is_table_suffix_reference(node, sql))
    })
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
    use crate::rules::helpers::run_rule;
    use rstest::rstest;

    #[rstest]
    #[case("SELECT 1 FROM `p.d.events_*`", 1)]
    #[case("SELECT 1 FROM `p.d.events_*` WHERE a = 1", 1)]
    #[case("SELECT 1 FROM `p`.`d`.`events_*` WHERE a = 1", 1)]
    #[case("SELECT 1 FROM `p.d.events_*` AS e WHERE e.dt > 1", 1)]
    #[case("SELECT 1 FROM `p.d.events_*` JOIN d.t USING (a)", 1)]
    #[case("SELECT 1 FROM `p.d.events_*` WHERE _TABLE_SUFFIX = '20240101'", 0)]
    #[case(
        "SELECT 1 FROM `p.d.events_*` WHERE _table_suffix BETWEEN '1' AND '2'",
        0
    )]
    #[case("SELECT 1 FROM `p.d.events_*` AS e WHERE e._TABLE_SUFFIX > '1'", 0)]
    #[case("SELECT 1 FROM `p.d.events_*` WHERE a = 1 AND _TABLE_SUFFIX = '1'", 0)]
    #[case("SELECT 1 FROM `p.d.events`", 0)]
    #[case("SELECT 1 FROM d.t WHERE a = 1", 0)]
    #[case("SELECT 1 FROM UNNEST([1, 2]) AS n", 0)]
    fn counts_unfiltered_wildcard_tables(#[case] sql: &str, #[case] expected: usize) {
        assert_eq!(
            run_rule(&WildcardTableWithoutSuffixFilter, sql).len(),
            expected,
            "{sql}"
        );
    }

    #[test]
    fn suffix_filter_in_an_outer_query_does_not_cover_an_inner_wildcard() {
        // The wildcard lives in the subquery, whose own WHERE has no filter.
        let sql = "SELECT 1 FROM (SELECT a FROM `p.d.events_*`) WHERE _TABLE_SUFFIX = '1'";
        assert_eq!(run_rule(&WildcardTableWithoutSuffixFilter, sql).len(), 1);
    }

    #[test]
    fn suffix_filter_in_the_subquery_covers_its_wildcard() {
        let sql = "SELECT 1 FROM (SELECT a FROM `p.d.events_*` WHERE _TABLE_SUFFIX = '1')";
        assert!(run_rule(&WildcardTableWithoutSuffixFilter, sql).is_empty());
    }

    #[test]
    fn wildcard_in_a_cte_is_checked_on_its_own_select() {
        let sql = "WITH c AS (SELECT a FROM `p.d.events_*`) SELECT a FROM c";
        assert_eq!(run_rule(&WildcardTableWithoutSuffixFilter, sql).len(), 1);
    }

    #[test]
    fn warns_at_the_wildcard_table() {
        let sql = "SELECT 1 FROM `p.d.events_*`";
        let diagnostics = run_rule(&WildcardTableWithoutSuffixFilter, sql);
        let d = diagnostics.first().expect("one diagnostic");
        assert_eq!(d.severity(), Severity::Warning);
        assert_eq!(d.rule_id(), RULE_ID);
        assert_eq!((d.row(), d.col()), (1, 15));
        assert!(d.message().contains("_TABLE_SUFFIX"));
    }
}
