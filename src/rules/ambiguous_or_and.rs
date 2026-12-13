use crate::ast::NodeRef;
use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::helpers::one_based_start;
use crate::rules::rule::Rule;

const RULE_ID: &str = "ambiguous_or_and";

/// Flags an `OR` whose operand is an unparenthesized `AND` (`a AND b OR c`).
///
/// `AND` binds tighter than `OR`, so the expression means `(a AND b) OR c`, but
/// readers routinely get this wrong. Wrapping the `AND` in parentheses makes
/// the intent explicit and is not flagged.
pub struct AmbiguousOrAnd;

impl Rule for AmbiguousOrAnd {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_node(&self, node: NodeRef<'_>, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        if node.kind() == "ASTOrExpr"
            && node
                .children()
                .iter()
                .any(|operand| operand.kind() == "ASTAndExpr" && !is_parenthesized(operand, sql))
        {
            let (row, col) = one_based_start(&node);
            diagnostics.push(Diagnostic::new(
                RULE_ID,
                Severity::Warning,
                row,
                col,
                "AND and OR are mixed without parentheses. Add parentheses to make the precedence explicit"
                    .to_string(),
            ));
        }
    }
}

/// True when the node is wrapped in its own pair of parentheses. The parser
/// does not keep a node for them, so the source around the node is inspected.
fn is_parenthesized(node: &NodeRef<'_>, sql: &str) -> bool {
    let before = sql.get(..node.start_byte()).unwrap_or_default();
    let after = sql.get(node.end_byte()..).unwrap_or_default();
    before.trim_end().ends_with('(') && after.trim_start().starts_with(')')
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
    #[case("SELECT a FROM t WHERE a = 1 AND b = 2 OR c = 3", 1)]
    #[case("SELECT a FROM t WHERE a = 1 OR b = 2 AND c = 3", 1)]
    #[case("select a from t where a = 1 and b = 2 or c = 3", 1)]
    #[case("SELECT a FROM t WHERE (a = 1 AND b = 2 OR c = 3)", 1)]
    #[case("SELECT a FROM t WHERE (a = 1 OR b = 2) AND c = 3 OR d = 4", 1)]
    #[case("SELECT a FROM t WHERE a = 1 AND b = 2 OR c = 3 AND d = 4", 1)]
    #[case("SELECT a FROM t WHERE a = 1 AND b = 2 OR c = 3 OR d = 4 AND e = 5", 1)]
    #[case("SELECT a FROM t WHERE x = 1 OR (a = 1 AND b = 2 OR c = 3)", 1)]
    #[case("SELECT a FROM t WHERE (a = 1 AND b = 2) OR c = 3", 0)]
    #[case("SELECT a FROM t WHERE a = 1 OR ( b = 2 AND c = 3 )", 0)]
    #[case("SELECT a FROM t WHERE (a = 1 AND b = 2) OR (c = 3 AND d = 4)", 0)]
    #[case("SELECT a FROM t WHERE a = 1 AND b = 2 AND c = 3", 0)]
    #[case("SELECT a FROM t WHERE a = 1 OR b = 2 OR c = 3", 0)]
    #[case("SELECT a FROM t WHERE a = 1 AND (b = 2 OR c = 3)", 0)]
    #[case("SELECT a FROM t WHERE a = 1", 0)]
    #[case("SELECT a FROM t WHERE x IN (SELECT y FROM u WHERE a AND b OR c)", 1)]
    fn counts_ambiguous_expressions(#[case] sql: &str, #[case] expected: usize) {
        assert_eq!(run_rule(&AmbiguousOrAnd, sql).len(), expected, "{sql}");
    }

    #[test]
    fn warns_at_the_or_expression() {
        let sql = "SELECT a FROM t\nWHERE a = 1 AND b = 2 OR c = 3";
        let diagnostics = run_rule(&AmbiguousOrAnd, sql);
        let d = diagnostics.first().expect("one diagnostic");
        assert_eq!(d.severity(), Severity::Warning);
        assert_eq!(d.rule_id(), RULE_ID);
        assert_eq!((d.row(), d.col()), (2, 7));
    }
}
