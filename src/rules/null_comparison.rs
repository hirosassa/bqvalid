use crate::ast::NodeRef;

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::helpers::one_based_start;
use crate::rules::rule::Rule;

const RULE_ID: &str = "null_comparison";

/// Flags `= NULL`, `!= NULL` and `<> NULL` (with NULL on either side).
///
/// Comparing anything to NULL with these operators yields NULL, never TRUE or
/// FALSE, so a filter built on them silently matches no rows. `IS [NOT] NULL`
/// and `IS [NOT] DISTINCT FROM` are the NULL-safe forms and are left alone.
pub struct NullComparison;

impl Rule for NullComparison {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_node(&self, node: NodeRef<'_>, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        if node.kind() == "ASTBinaryExpression"
            && let Some(operator) = null_comparison_operator(&node, sql)
        {
            let (row, col) = one_based_start(&node);
            diagnostics.push(Diagnostic::new(
                RULE_ID,
                Severity::Error,
                row,
                col,
                format!(
                    "Comparison with NULL: `{operator} NULL` is never true. Use IS NULL / IS NOT NULL instead"
                ),
            ));
        }
    }
}

/// The comparison operator when `binary` compares an operand to a NULL literal
/// with `=`, `!=` or `<>`.
fn null_comparison_operator<'s>(binary: &NodeRef<'_>, sql: &'s str) -> Option<&'s str> {
    let children = binary.children();
    let (left, right) = (children.first()?, children.last()?);
    if left.id() == right.id() {
        return None;
    }
    if left.kind() != "ASTNullLiteral" && right.kind() != "ASTNullLiteral" {
        return None;
    }
    // The AST does not expose the operator, so read the text between the
    // operands. `IS`, `IS NOT` and `IS DISTINCT FROM` never match below.
    let operator = sql.get(left.end_byte()..right.start_byte())?.trim();
    matches!(operator, "=" | "!=" | "<>").then_some(operator)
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
    #[case("SELECT 1 FROM t WHERE a = NULL", 1)]
    #[case("SELECT 1 FROM t WHERE a != NULL", 1)]
    #[case("SELECT 1 FROM t WHERE a <> NULL", 1)]
    #[case("SELECT 1 FROM t WHERE NULL = a", 1)]
    #[case("SELECT 1 FROM t WHERE NULL <> a", 1)]
    #[case("SELECT 1 FROM t WHERE a = null", 1)]
    #[case("SELECT 1 FROM t WHERE a = NULL OR b != NULL", 2)]
    #[case("SELECT a = NULL AS flag FROM t", 1)]
    #[case("SELECT 1 FROM t JOIN u ON t.a = NULL", 1)]
    #[case("SELECT 1 FROM t WHERE a IS NULL", 0)]
    #[case("SELECT 1 FROM t WHERE a IS NOT NULL", 0)]
    #[case("SELECT 1 FROM t WHERE a IS DISTINCT FROM NULL", 0)]
    #[case("SELECT 1 FROM t WHERE a IS NOT DISTINCT FROM NULL", 0)]
    #[case("SELECT 1 FROM t WHERE a = b", 0)]
    #[case("SELECT 1 FROM t WHERE a = 'NULL'", 0)]
    #[case("SELECT 1 FROM t WHERE a > NULL", 0)]
    #[case("SELECT 1 FROM t WHERE NULL IS NULL", 0)]
    fn counts_null_comparisons(#[case] sql: &str, #[case] expected: usize) {
        assert_eq!(run_rule(&NullComparison, sql).len(), expected, "{sql}");
    }

    #[test]
    fn reports_an_error_at_the_comparison() {
        let sql = "SELECT 1 FROM t WHERE a = NULL";
        let diagnostics = run_rule(&NullComparison, sql);
        let d = diagnostics.first().expect("one diagnostic");
        assert_eq!(d.severity(), Severity::Error);
        assert_eq!(d.rule_id(), RULE_ID);
        assert_eq!((d.row(), d.col()), (1, 23));
        assert!(d.message().contains("IS NULL"));
    }
}
