use crate::ast::{NodeRef, SubqueryModifier};

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::helpers::{find_child_of_kind, find_parent_select, one_based_start};
use crate::rules::rule::Rule;

const RULE_ID: &str = "select_star";

/// Flags `SELECT *` (and `SELECT t.*`), which reads every column of the source.
///
/// BigQuery bills by the columns scanned, so a star over a wide table inflates
/// cost, and the result silently changes whenever the source schema does.
///
/// Not flagged: stars with `EXCEPT` / `REPLACE` (the author is already
/// curating the columns), a star inside `EXISTS (...)` (the columns are never
/// read) and `COUNT(*)`. A CTE whose body only passes a source through with a
/// bare star (`WITH b AS (SELECT * FROM a)`) is tolerated in this first version;
/// the star that finally reads the CTE's result outside it is still reported.
pub struct SelectStar;

impl Rule for SelectStar {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_node(&self, node: NodeRef<'_>, _sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        if node.kind() == "ASTSelectColumn"
            && is_plain_star(&node)
            && !is_inside_exists(&node)
            && !is_cte_relay(&node)
        {
            let (row, col) = one_based_start(&node);
            diagnostics.push(Diagnostic::new(
                RULE_ID,
                Severity::Warning,
                row,
                col,
                "SELECT * reads every column. List the columns you need explicitly".to_string(),
            ));
        }
    }
}

/// True when the select item is a bare `*` or `t.*`. The `EXCEPT` / `REPLACE`
/// forms are separate `...WithModifiers` nodes, and the `*` of `COUNT(*)` sits
/// under a function call rather than directly under the select item.
fn is_plain_star(column: &NodeRef<'_>) -> bool {
    column
        .children()
        .iter()
        .any(|child| matches!(child.kind(), "ASTStar" | "ASTDotStar"))
}

/// True when the select item sits in a CTE body whose whole select list is bare
/// stars, i.e. the CTE only relays its source unchanged.
fn is_cte_relay(column: &NodeRef<'_>) -> bool {
    let Some(select) = find_parent_select(column) else {
        return false;
    };
    let is_cte_body = select
        .parent()
        .and_then(|query| query.parent())
        .is_some_and(|entry| entry.kind() == "ASTAliasedQuery");
    is_cte_body
        && find_child_of_kind(&select, "ASTSelectList").is_some_and(|list| {
            list.named_children()
                .iter()
                .all(|item| item.kind() == "ASTSelectColumn" && is_plain_star(item))
        })
}

/// True when the select item belongs to a query used as `EXISTS (...)`,
/// possibly through set operations such as `UNION ALL`.
fn is_inside_exists(column: &NodeRef<'_>) -> bool {
    let mut current = column.parent();
    while let Some(node) = current {
        match node.kind() {
            "ASTSelectList" | "ASTSelect" | "ASTQuery" | "ASTSetOperation" => {
                current = node.parent();
            }
            "ASTExpressionSubquery" => {
                return matches!(node.subquery_modifier(), Some(SubqueryModifier::Exists));
            }
            _ => return false,
        }
    }
    false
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
    #[case("SELECT * FROM t", 1)]
    #[case("select * from t", 1)]
    #[case("SELECT t.* FROM t", 1)]
    #[case("SELECT *, a FROM t", 1)]
    #[case("SELECT a, t.*, u.* FROM t JOIN u USING (a)", 2)]
    #[case("SELECT a FROM (SELECT * FROM t)", 1)]
    #[case("SELECT * FROM t UNION ALL SELECT * FROM u", 2)]
    #[case("SELECT a FROM t WHERE a IN (SELECT * FROM u)", 1)]
    #[case("WITH c AS (SELECT a FROM t) SELECT * FROM c", 1)]
    #[case(
        "WITH a AS (SELECT * FROM t), b AS (SELECT * FROM a) SELECT x FROM b",
        0
    )]
    #[case("WITH a AS (SELECT * FROM t) SELECT x FROM a", 0)]
    #[case(
        "WITH a AS (SELECT * FROM t), b AS (SELECT * FROM a) SELECT * FROM b",
        1
    )]
    #[case("WITH a AS (SELECT *, 1 AS n FROM t) SELECT x FROM a", 1)]
    #[case("WITH a AS (SELECT t.* FROM t JOIN u USING (k)) SELECT x FROM a", 0)]
    #[case(
        "WITH a AS (SELECT * FROM t UNION ALL SELECT * FROM u) SELECT x FROM a",
        2
    )]
    #[case("SELECT x FROM (SELECT * FROM t)", 1)]
    #[case("SELECT a FROM t", 0)]
    #[case("SELECT * EXCEPT (a) FROM t", 0)]
    #[case("SELECT * REPLACE (1 AS a) FROM t", 0)]
    #[case("SELECT t.* EXCEPT (a) FROM t", 0)]
    #[case("SELECT COUNT(*) FROM t", 0)]
    #[case("SELECT COUNT(*) AS n, a FROM t GROUP BY a", 0)]
    #[case("SELECT a FROM t WHERE EXISTS (SELECT * FROM u WHERE u.a = t.a)", 0)]
    #[case("SELECT a FROM t WHERE NOT EXISTS(SELECT * FROM u WHERE u.a = t.a)", 0)]
    #[case(
        "SELECT a FROM t WHERE EXISTS (SELECT * FROM u UNION ALL SELECT * FROM v)",
        0
    )]
    fn counts_select_stars(#[case] sql: &str, #[case] expected: usize) {
        assert_eq!(run_rule(&SelectStar, sql).len(), expected, "{sql}");
    }

    #[test]
    fn star_outside_exists_is_still_flagged_next_to_one_inside() {
        let sql = "SELECT * FROM t WHERE EXISTS (SELECT * FROM u)";
        let diagnostics = run_rule(&SelectStar, sql);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics.first().map(Diagnostic::col), Some(8));
    }

    #[test]
    fn warns_at_the_star() {
        let sql = "SELECT a,\n  * FROM t";
        let diagnostics = run_rule(&SelectStar, sql);
        let d = diagnostics.first().expect("one diagnostic");
        assert_eq!(d.severity(), Severity::Warning);
        assert_eq!(d.rule_id(), RULE_ID);
        assert_eq!((d.row(), d.col()), (2, 3));
    }
}
