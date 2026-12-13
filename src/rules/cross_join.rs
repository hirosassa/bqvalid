use crate::ast::NodeRef;
use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::helpers::{find_child_of_kind, get_node_text, one_based_start};
use crate::rules::rule::Rule;

const RULE_ID: &str = "cross_join";

/// Flags a `CROSS JOIN` and a comma join, which pair every row of one side with
/// every row of the other.
///
/// An accidental Cartesian product multiplies the rows scanned and returned. A
/// comma join is flagged even when `WHERE` later relates the two sides; write an
/// explicit `JOIN ... ON` instead.
///
/// Not flagged: joins against an array of the left-hand row, which are
/// correlated and cannot blow up, i.e. `UNNEST(t.arr)` (with `,` or
/// `CROSS JOIN`) and a path into a left-hand alias such as `FROM t, t.arr`.
pub struct CrossJoin;

impl Rule for CrossJoin {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_node(&self, node: NodeRef<'_>, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        if node.kind() != "ASTJoin" {
            return;
        }
        let children = node.children();
        let operator = find_child_of_kind(&node, "ASTLocation");
        if let (Some(lhs), Some(operator), Some(rhs)) =
            (children.first(), operator, children.get(2))
            && is_unconditional(&operator, sql)
            && !is_correlated(lhs, rhs, sql)
        {
            let (row, col) = one_based_start(&operator);
            diagnostics.push(Diagnostic::new(
                RULE_ID,
                Severity::Warning,
                row,
                col,
                "Join without a join condition produces a Cartesian product. Use JOIN ... ON, or UNNEST for an array of the left-hand row"
                    .to_string(),
            ));
        }
    }
}

/// True for the join operators that take no condition: `,` and `CROSS JOIN`.
fn is_unconditional(operator: &NodeRef<'_>, sql: &str) -> bool {
    let text = get_node_text(operator, sql);
    text == ","
        || text
            .get(..5)
            .is_some_and(|head| head.eq_ignore_ascii_case("cross"))
}

/// True when the right-hand side reads an array out of the left-hand side
/// instead of pairing it with another table.
fn is_correlated(lhs: &NodeRef<'_>, rhs: &NodeRef<'_>, sql: &str) -> bool {
    find_child_of_kind(rhs, "ASTUnnestExpression").is_some()
        || path_start(rhs, sql).is_some_and(|start| {
            lhs.pre_order()
                .iter()
                .filter(|node| node.kind() == "ASTTablePathExpression")
                .any(|table| table_name(table, sql).eq_ignore_ascii_case(start))
        })
}

/// The first segment of a table path with at least two segments (`t` in
/// `t.arr`). A single segment (`t`) is a plain table, not a field access.
fn path_start<'s>(table: &NodeRef<'_>, sql: &'s str) -> Option<&'s str> {
    let idents = find_child_of_kind(table, "ASTPathExpression")?.children();
    let first = idents.first().filter(|_| idents.len() > 1)?;
    Some(get_node_text(first, sql))
}

/// The name a later join item can use for this table: its alias, or the last
/// segment of its path.
fn table_name<'s>(table: &NodeRef<'_>, sql: &'s str) -> &'s str {
    let named = find_child_of_kind(table, "ASTAlias")
        .or_else(|| find_child_of_kind(table, "ASTPathExpression"))
        .and_then(|node| node.children().last().copied());
    named.map_or("", |ident| get_node_text(&ident, sql))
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
    #[case("SELECT 1 FROM a CROSS JOIN b", 1)]
    #[case("select 1 from a cross join b", 1)]
    #[case("SELECT 1 FROM a, b", 1)]
    #[case("SELECT 1 FROM a, b WHERE a.x = b.x", 1)]
    #[case("SELECT 1 FROM a, b, c", 2)]
    #[case("SELECT 1 FROM a CROSS JOIN b CROSS JOIN c", 2)]
    #[case("SELECT 1 FROM a, (SELECT 1 AS y) AS s", 1)]
    #[case("SELECT 1 FROM a, ds.b", 1)]
    #[case("SELECT 1 FROM a AS x, ds.b AS y", 1)]
    #[case("SELECT 1 FROM a, other.arr", 1)]
    #[case("SELECT 1 FROM (SELECT 1 FROM a, b)", 1)]
    #[case("SELECT 1 FROM a JOIN b ON a.x = b.x", 0)]
    #[case("SELECT 1 FROM a INNER JOIN b USING (x)", 0)]
    #[case("SELECT 1 FROM a LEFT JOIN b ON a.x = b.x", 0)]
    #[case("SELECT 1 FROM a", 0)]
    #[case("SELECT 1 FROM a, UNNEST(a.arr) AS e", 0)]
    #[case("SELECT 1 FROM a CROSS JOIN UNNEST(a.arr) AS e", 0)]
    #[case("SELECT 1 FROM a, UNNEST(a.arr) AS e WITH OFFSET AS i", 0)]
    #[case("SELECT 1 FROM a, UNNEST([1, 2]) AS n", 0)]
    #[case("SELECT 1 FROM a, a.arr", 0)]
    #[case("SELECT 1 FROM a AS x, x.arr AS e", 0)]
    #[case("SELECT 1 FROM a AS X, x.arr AS e", 0)]
    #[case("SELECT 1 FROM ds.a, a.arr AS e", 0)]
    #[case("SELECT 1 FROM a JOIN b ON a.x = b.x, b.arr AS e", 0)]
    #[case("SELECT 1 FROM a, UNNEST(a.arr) AS e CROSS JOIN b", 1)]
    fn counts_unconditional_joins(#[case] sql: &str, #[case] expected: usize) {
        assert_eq!(run_rule(&CrossJoin, sql).len(), expected, "{sql}");
    }

    #[test]
    fn warns_at_the_join_operator() {
        let sql = "SELECT 1 FROM a\n  CROSS JOIN b";
        let diagnostics = run_rule(&CrossJoin, sql);
        let d = diagnostics.first().expect("one diagnostic");
        assert_eq!(d.severity(), Severity::Warning);
        assert_eq!(d.rule_id(), RULE_ID);
        assert_eq!((d.row(), d.col()), (2, 3));
    }
}
