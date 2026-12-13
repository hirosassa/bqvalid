use crate::ast::NodeRef;

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::helpers::one_based_start;
use crate::rules::rule::Rule;

const RULE_ID: &str = "not_in_with_subquery";

/// Flags `x NOT IN (SELECT ...)`.
///
/// If the subquery returns even one NULL, `NOT IN` evaluates to NULL for every
/// row and the filter matches nothing. It also tends to be planned worse than an
/// anti-join. A literal list (`NOT IN (1, 2)`) is left alone.
pub struct NotInWithSubquery;

impl Rule for NotInWithSubquery {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_node(&self, node: NodeRef<'_>, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        if node.kind() == "ASTInExpression" && is_not_in_subquery(&node, sql) {
            let (row, col) = one_based_start(&node);
            diagnostics.push(Diagnostic::new(
                RULE_ID,
                Severity::Warning,
                row,
                col,
                "NOT IN with a subquery returns no rows if the subquery yields a NULL. \
                 Use NOT EXISTS or LEFT JOIN ... IS NULL instead"
                    .to_string(),
            ));
        }
    }
}

/// True when `in_expr` is `<expr> NOT IN (<subquery>)`.
fn is_not_in_subquery(in_expr: &NodeRef<'_>, sql: &str) -> bool {
    let children = in_expr.children();
    let has_subquery = children.iter().any(|c| c.kind() == "ASTQuery");
    let location = children.iter().find(|c| c.kind() == "ASTLocation");
    // `NOT` has no node of its own: it sits between the operand and the `IN`
    // location.
    has_subquery
        && children
            .first()
            .zip(location)
            .is_some_and(|(operand, location)| {
                sql.get(operand.end_byte()..location.start_byte())
                    .is_some_and(|between| between.trim().eq_ignore_ascii_case("not"))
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
    #[case("SELECT 1 FROM t WHERE a NOT IN (SELECT x FROM u)", 1)]
    #[case("SELECT 1 FROM t WHERE a not in (select x from u)", 1)]
    #[case("SELECT 1 FROM t WHERE a NOT\n  IN (SELECT x FROM u)", 1)]
    #[case(
        "SELECT 1 FROM t WHERE a NOT IN (SELECT x FROM u) AND b NOT IN (SELECT y FROM u)",
        2
    )]
    #[case(
        "SELECT 1 FROM t WHERE a IN (SELECT x FROM u WHERE x NOT IN (SELECT z FROM v))",
        1
    )]
    #[case(
        "WITH c AS (SELECT x FROM u) SELECT 1 FROM t WHERE a NOT IN (SELECT x FROM c)",
        1
    )]
    #[case("SELECT 1 FROM t WHERE a NOT IN (1, 2, 3)", 0)]
    #[case("SELECT 1 FROM t WHERE a NOT IN ('x')", 0)]
    #[case("SELECT 1 FROM t WHERE a NOT IN UNNEST([1, 2])", 0)]
    #[case("SELECT 1 FROM t WHERE a IN (SELECT x FROM u)", 0)]
    #[case(
        "SELECT 1 FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.x = t.a)",
        0
    )]
    #[case("SELECT 1 FROM t LEFT JOIN u ON t.a = u.x WHERE u.x IS NULL", 0)]
    fn counts_not_in_subqueries(#[case] sql: &str, #[case] expected: usize) {
        assert_eq!(run_rule(&NotInWithSubquery, sql).len(), expected, "{sql}");
    }

    #[test]
    fn warns_and_recommends_the_alternatives() {
        let sql = "SELECT 1 FROM t WHERE a NOT IN (SELECT x FROM u)";
        let diagnostics = run_rule(&NotInWithSubquery, sql);
        let d = diagnostics.first().expect("one diagnostic");
        assert_eq!(d.severity(), Severity::Warning);
        assert_eq!(d.rule_id(), RULE_ID);
        assert_eq!((d.row(), d.col()), (1, 23));
        assert!(d.message().contains("NOT EXISTS"));
        assert!(d.message().contains("LEFT JOIN"));
        assert!(d.message().contains("IS NULL"));
    }
}
