use std::collections::HashSet;

use crate::ast::NodeRef;

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::helpers::{find_child_of_kind, get_node_text, one_based_start};
use crate::rules::rule::Rule;

const RULE_ID: &str = "duplicate_alias";

/// Flags a SELECT list that assigns the same alias to more than one column.
///
/// BigQuery rejects such a query only when the duplicated name is referenced
/// downstream (e.g. from a subquery or CTE), so the mistake often survives
/// until much later.
pub struct DuplicateAlias;

impl Rule for DuplicateAlias {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_node(&self, node: NodeRef<'_>, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        if node.kind() == "ASTSelect" {
            check_select(&node, sql, diagnostics);
        }
    }
}

fn check_select(select: &NodeRef<'_>, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
    let Some(select_list) = find_child_of_kind(select, "ASTSelectList") else {
        return;
    };

    let mut seen: HashSet<String> = HashSet::new();
    for column in select_list.named_children() {
        if column.kind() != "ASTSelectColumn" {
            continue;
        }
        // Columns without an alias are not compared: BigQuery derives their
        // names implicitly and this rule only judges what the author spelled out.
        let Some(alias) = alias_identifier(&column) else {
            continue;
        };
        let name = normalize_alias(get_node_text(&alias, sql));
        if !seen.insert(name.clone()) {
            let (row, col) = one_based_start(&alias);
            diagnostics.push(Diagnostic::new(
                RULE_ID,
                Severity::Error,
                row,
                col,
                format!(
                    "Duplicate alias: `{name}` is already used by another column in this SELECT"
                ),
            ));
        }
    }
}

/// The identifier node of the alias attached to a select column, if any.
fn alias_identifier<'a>(column: &NodeRef<'a>) -> Option<NodeRef<'a>> {
    find_child_of_kind(column, "ASTAlias")?
        .named_children()
        .into_iter()
        .last()
}

/// Aliases are case-insensitive in BigQuery, and backticks do not change the name.
fn normalize_alias(text: &str) -> String {
    text.trim_matches('`').to_lowercase()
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
    #[case("SELECT a AS x, b AS x FROM t", 1)]
    #[case("SELECT a AS x, b AS X FROM t", 1)]
    #[case("SELECT a x, b x FROM t", 1)]
    #[case("SELECT a AS x, b AS `x` FROM t", 1)]
    #[case("SELECT a AS x, b AS x, c AS x FROM t", 2)]
    #[case("SELECT a AS x, b AS y FROM t", 0)]
    #[case("SELECT a, b FROM t", 0)]
    #[case("SELECT t.id, u.id FROM t JOIN u ON t.id = u.id", 0)]
    #[case("SELECT a AS x, b FROM t", 0)]
    #[case("SELECT * FROM t", 0)]
    fn counts_duplicates(#[case] sql: &str, #[case] expected: usize) {
        assert_eq!(run_rule(&DuplicateAlias, sql).len(), expected, "{sql}");
    }

    #[test]
    fn same_alias_in_separate_selects_is_fine() {
        let sql = "WITH c AS (SELECT a AS x FROM t) SELECT b AS x FROM c";
        assert!(run_rule(&DuplicateAlias, sql).is_empty());
    }

    #[test]
    fn duplicate_in_a_subquery_is_flagged_on_its_own_select() {
        let sql = "SELECT y FROM (SELECT a AS x, b AS x, c AS y FROM t)";
        assert_eq!(run_rule(&DuplicateAlias, sql).len(), 1);
    }

    #[test]
    fn duplicate_in_both_branches_of_a_union_is_flagged_per_select() {
        let sql = "SELECT a AS x, b AS x FROM t UNION ALL SELECT a AS y, b AS y FROM u";
        assert_eq!(run_rule(&DuplicateAlias, sql).len(), 2);
    }

    #[test]
    fn points_at_the_second_alias_as_an_error() {
        let sql = "SELECT a AS x, b AS x FROM t";
        let diagnostics = run_rule(&DuplicateAlias, sql);
        let d = diagnostics.first().expect("one diagnostic");
        assert_eq!(d.severity(), Severity::Error);
        assert_eq!(d.rule_id(), RULE_ID);
        assert_eq!((d.row(), d.col()), (1, 21));
    }
}
