use crate::ast::NodeRef;
use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::helpers::{
    find_child_of_kind, find_parent_select, get_node_text, one_based_start,
};
use crate::rules::rule::Rule;

const RULE_ID: &str = "window_function_without_order";

/// Window functions whose result depends on the row order inside the window.
const ORDER_DEPENDENT: &[&str] = &[
    "ROW_NUMBER",
    "RANK",
    "DENSE_RANK",
    "LAG",
    "LEAD",
    "FIRST_VALUE",
    "LAST_VALUE",
    "NTH_VALUE",
    "NTILE",
];

/// Flags order-dependent window functions whose window has no `ORDER BY`.
///
/// For `ROW_NUMBER`, `RANK`, `LAG` and the like, which row gets which result is
/// nondeterministic without one. Aggregate window functions such as `SUM(...) OVER (...)`
/// are order-independent and not flagged.
///
/// A window given by name (`OVER w`) is resolved through the `WINDOW` clause of
/// the same `SELECT`, following windows that extend other named windows. A name
/// that cannot be resolved is not flagged.
pub struct WindowFunctionWithoutOrder;

impl Rule for WindowFunctionWithoutOrder {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_node(&self, node: NodeRef<'_>, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        if node.kind() != "ASTAnalyticFunctionCall" {
            return;
        }
        let Some(name) = order_dependent_function(&node, sql) else {
            return;
        };
        let unordered = find_child_of_kind(&node, "ASTWindowSpecification")
            .is_some_and(|spec| !has_order_by(&spec, &node, sql, &mut Vec::new()));
        if unordered {
            let (row, col) = one_based_start(&node);
            diagnostics.push(Diagnostic::new(
                RULE_ID,
                Severity::Warning,
                row,
                col,
                format!("{name} depends on row order but its window has no ORDER BY"),
            ));
        }
    }
}

/// The function's name when it is an unqualified call of an order-dependent
/// window function.
fn order_dependent_function<'s>(call: &NodeRef<'_>, sql: &'s str) -> Option<&'s str> {
    let path = find_child_of_kind(
        &find_child_of_kind(call, "ASTFunctionCall")?,
        "ASTPathExpression",
    )?;
    let name = get_node_text(&path, sql);
    ORDER_DEPENDENT
        .iter()
        .any(|known| known.eq_ignore_ascii_case(name))
        .then_some(name)
}

/// True when the window specification orders its rows, directly or through the
/// named window it extends. `seen` holds the names already followed so a
/// self-referencing definition ends the walk instead of looping.
fn has_order_by(spec: &NodeRef<'_>, call: &NodeRef<'_>, sql: &str, seen: &mut Vec<String>) -> bool {
    if find_child_of_kind(spec, "ASTOrderBy").is_some() {
        return true;
    }
    let Some(base) = find_child_of_kind(spec, "ASTIdentifier") else {
        return false;
    };
    let name = get_node_text(&base, sql).to_ascii_lowercase();
    if seen.contains(&name) {
        return false;
    }
    seen.push(name.clone());
    named_window(call, &name, sql)
        // An unresolvable name is not evidence of a missing ORDER BY.
        .is_none_or(|definition| has_order_by(&definition, call, sql, seen))
}

/// The specification of the window called `name` in the `WINDOW` clause of the
/// `SELECT` that contains `call`.
fn named_window<'a>(call: &NodeRef<'a>, name: &str, sql: &str) -> Option<NodeRef<'a>> {
    let clause = find_child_of_kind(&find_parent_select(call)?, "ASTWindowClause")?;
    clause.named_children().into_iter().find_map(|definition| {
        let ident = find_child_of_kind(&definition, "ASTIdentifier")?;
        get_node_text(&ident, sql)
            .eq_ignore_ascii_case(name)
            .then(|| find_child_of_kind(&definition, "ASTWindowSpecification"))?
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
    #[case("SELECT ROW_NUMBER() OVER (PARTITION BY a) FROM t", 1)]
    #[case("SELECT row_number() over () FROM t", 1)]
    #[case("SELECT RANK() OVER (PARTITION BY a) FROM t", 1)]
    #[case("SELECT DENSE_RANK() OVER () FROM t", 1)]
    #[case("SELECT LAG(x) OVER (PARTITION BY a) FROM t", 1)]
    #[case("SELECT LEAD(x, 1) OVER (PARTITION BY a) FROM t", 1)]
    #[case("SELECT FIRST_VALUE(x) OVER (PARTITION BY a) FROM t", 1)]
    #[case("SELECT LAST_VALUE(x) OVER (PARTITION BY a) FROM t", 1)]
    #[case("SELECT NTH_VALUE(x, 2) OVER (PARTITION BY a) FROM t", 1)]
    #[case("SELECT NTILE(4) OVER (PARTITION BY a) FROM t", 1)]
    #[case(
        "SELECT ROW_NUMBER() OVER (PARTITION BY a), RANK() OVER (PARTITION BY a) FROM t",
        2
    )]
    #[case("SELECT ROW_NUMBER() OVER (ORDER BY b) FROM t", 0)]
    #[case("SELECT ROW_NUMBER() OVER (PARTITION BY a ORDER BY b DESC) FROM t", 0)]
    #[case("SELECT SUM(x) OVER (PARTITION BY a) FROM t", 0)]
    #[case("SELECT COUNT(*) OVER () FROM t", 0)]
    #[case("SELECT AVG(x) OVER (PARTITION BY a) FROM t", 0)]
    #[case("SELECT ROW_NUMBER() FROM t", 0)]
    #[case("SELECT x.row_number() OVER () FROM t", 0)]
    #[case("SELECT LAG(x) OVER w FROM t WINDOW w AS (PARTITION BY a)", 1)]
    #[case("SELECT LAG(x) OVER w FROM t WINDOW w AS (ORDER BY b)", 0)]
    #[case(
        "SELECT LAG(x) OVER (w ORDER BY b) FROM t WINDOW w AS (PARTITION BY a)",
        0
    )]
    #[case(
        "SELECT LAG(x) OVER (w2) FROM t WINDOW w1 AS (ORDER BY b), w2 AS (w1)",
        0
    )]
    #[case(
        "SELECT LAG(x) OVER (w2) FROM t WINDOW w1 AS (PARTITION BY a), w2 AS (w1)",
        1
    )]
    #[case("SELECT LAG(x) OVER W FROM t WINDOW w AS (ORDER BY b)", 0)]
    #[case(
        "SELECT LAG(x) OVER w FROM t WINDOW v AS (ORDER BY b), w AS (PARTITION BY a)",
        1
    )]
    #[case("SELECT LAG(x) OVER missing FROM t", 0)]
    #[case("SELECT LAG(x) OVER (w) FROM t WINDOW w AS (w)", 1)]
    #[case(
        "SELECT a FROM (SELECT LAG(x) OVER w AS l FROM t WINDOW w AS (ORDER BY b))",
        0
    )]
    #[case(
        "SELECT LAG(x) OVER w FROM t WINDOW w AS (ORDER BY b) UNION ALL SELECT LAG(x) OVER (PARTITION BY a) FROM u",
        1
    )]
    fn counts_unordered_window_functions(#[case] sql: &str, #[case] expected: usize) {
        assert_eq!(
            run_rule(&WindowFunctionWithoutOrder, sql).len(),
            expected,
            "{sql}"
        );
    }

    #[test]
    fn warns_at_the_window_function_naming_it() {
        let sql = "SELECT a,\n  ROW_NUMBER() OVER (PARTITION BY a) FROM t";
        let diagnostics = run_rule(&WindowFunctionWithoutOrder, sql);
        let d = diagnostics.first().expect("one diagnostic");
        assert_eq!(d.severity(), Severity::Warning);
        assert_eq!(d.rule_id(), RULE_ID);
        assert_eq!((d.row(), d.col()), (2, 3));
        assert!(d.message().contains("ROW_NUMBER"));
    }
}
