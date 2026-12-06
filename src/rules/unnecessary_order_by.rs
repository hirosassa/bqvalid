use crate::ast::NodeRef;

use crate::diagnostic::{Diagnostic, Severity};
use crate::fix::{Edit, Fix};
use crate::rules::helpers::{
    find_child_of_kind, get_node_text, has_child_of_kind, one_based_start,
};
use crate::rules::rule::Rule;

const RULE_ID: &str = "unnecessary_order_by";

/// Flags `ORDER BY` in a CTE or subquery without `LIMIT`, where the sort has no
/// effect and only wastes work.
pub struct UnnecessaryOrderBy;

impl Rule for UnnecessaryOrderBy {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_node(&self, node: NodeRef<'_>, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        if node.kind() == "ASTQuery"
            && let Some(diagnostic) = check_unnecessary_order_by_in_scope(&node, sql)
        {
            diagnostics.push(diagnostic);
        }
    }
}

/// The query body to inspect for an unnecessary ORDER BY, plus the kind names of
/// its ORDER BY and LIMIT children.
///
/// On googlesql the scope is an `ASTQuery` (nested inside a CTE entry or a
/// subquery) whose direct children are the `ASTOrderBy` / `ASTLimitOffset`; the
/// top-level query is not a scope, so its trailing ORDER BY (which does have an
/// effect) is left alone.
fn scope_query_body<'a>(
    scope: &NodeRef<'a>,
    sql: &str,
) -> Option<(NodeRef<'a>, &'static str, &'static str)> {
    match scope.kind() {
        "ASTQuery" if is_nested_query(scope) && order_by_is_ignored(scope, sql) => {
            Some((*scope, "ASTOrderBy", "ASTLimitOffset"))
        }
        _ => None,
    }
}

/// True when an `ASTQuery` is nested inside a CTE entry or a subquery rather than
/// being the statement's top-level query.
fn is_nested_query(query: &NodeRef<'_>) -> bool {
    query.parent().is_some_and(|parent| {
        matches!(
            parent.kind(),
            "ASTAliasedQuery" | "ASTTableSubquery" | "ASTExpressionSubquery"
        )
    })
}

/// True when an `ORDER BY` in this query is meaningless, as opposed to the body
/// of an `ARRAY(SELECT ...)` expression, where the sort fixes the array's order.
///
/// googlesql's `AstNode` does not expose the `ASTExpressionSubquery` modifier,
/// so it is read from the node's first token instead. Node ranges start at the
/// first token, so comments and whitespace between `ARRAY` and `(` cannot hide
/// it. Only a plain scalar subquery (`(SELECT ...)`) and `EXISTS` are known to
/// ignore ordering; any other modifier is treated as order-sensitive.
fn order_by_is_ignored(query: &NodeRef<'_>, sql: &str) -> bool {
    let Some(parent) = query
        .parent()
        .filter(|parent| parent.kind() == "ASTExpressionSubquery")
    else {
        return true;
    };
    let text = get_node_text(&parent, sql).trim_start();
    text.starts_with('(')
        || text
            .split(|c: char| !c.is_ascii_alphabetic())
            .next()
            .is_some_and(|keyword| keyword.eq_ignore_ascii_case("exists"))
}

fn check_unnecessary_order_by_in_scope(scope_node: &NodeRef<'_>, sql: &str) -> Option<Diagnostic> {
    let (query_body, order_by_kind, limit_kind) = scope_query_body(scope_node, sql)?;

    if !has_child_of_kind(&query_body, limit_kind)
        && let Some(order_by_node) = find_child_of_kind(&query_body, order_by_kind)
    {
        let (row, col) = one_based_start(&order_by_node);
        let fix = Fix::new(vec![Edit::delete_with_leading_whitespace(
            sql,
            order_by_node.byte_range(),
        )]);
        return Some(Diagnostic::new(
            RULE_ID,
            Severity::Warning,
            row,
            col,
            "Unnecessary ORDER BY: This ORDER BY clause has no effect without LIMIT/OFFSET or in aggregate functions".to_string(),
        )
        .with_fix(fix));
    }

    None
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
    use crate::fix::apply_fixes;
    use crate::rules::helpers::run_rule;
    use rstest::rstest;

    /// Run the rule and apply every fix it offers.
    fn fixed(sql: &str) -> String {
        let fixes: Vec<Fix> = run_rule(&UnnecessaryOrderBy, sql)
            .iter()
            .filter_map(|d| d.fix().cloned())
            .collect();
        apply_fixes(sql, &fixes)
    }

    #[rstest]
    #[case(
        "\
-- Unnecessary ORDER BY in CTE
with sorted_data as (
  select
    id,
    name
  from
    table1
  order by id  -- This ORDER BY is ignored
)
select
  *
from
  sorted_data
",
        1
    )]
    #[case(
        "\
-- Unnecessary ORDER BY in subquery
select
  *
from (
  select
    id,
    name
  from
    table1
  order by id  -- This ORDER BY is ignored
)
where
  name = 'test'
",
        1
    )]
    fn test_unnecessary_order_by_exists(#[case] sql: &str, #[case] expected_count: usize) {
        let diagnostics = run_rule(&UnnecessaryOrderBy, sql);
        assert_eq!(diagnostics.len(), expected_count);
    }

    #[test]
    fn test_valid_order_by_with_limit() {
        // ORDER BY + LIMIT in a CTE, ORDER BY + LIMIT in a subquery, and a
        // trailing ORDER BY in the final SELECT are all valid. googlesql requires
        // `;` between the three statements.
        let sql = "\
-- Valid: ORDER BY with LIMIT in CTE
with top_users as (
  select
    id,
    name
  from
    table1
  order by id
  limit 10
)
select
  *
from
  top_users;

-- Valid: ORDER BY with LIMIT in subquery
select
  *
from (
  select
    id,
    name
  from
    table1
  order by id
  limit 10
);

-- Valid: ORDER BY in final SELECT
select
  id,
  name
from
  table1
order by id;
";
        // parse_sql handles a single statement; drive each of the three here.
        for statement in sql.split(';').filter(|s| !s.trim().is_empty()) {
            let diagnostics = run_rule(&UnnecessaryOrderBy, statement);
            assert!(
                diagnostics.is_empty(),
                "unexpected diagnostics for: {statement}"
            );
        }
    }

    #[rstest]
    #[case("SELECT (SELECT x FROM t ORDER BY x) AS v")]
    #[case("SELECT /* c */ (SELECT x FROM t ORDER BY x) AS v")]
    #[case("SELECT EXISTS(SELECT x FROM t ORDER BY x) AS v")]
    #[case("SELECT exists /* c */ (SELECT x FROM t ORDER BY x) AS v")]
    fn scalar_and_exists_subquery_order_by_is_flagged(#[case] sql: &str) {
        assert_eq!(run_rule(&UnnecessaryOrderBy, sql).len(), 1);
    }

    #[test]
    fn limit_or_final_order_by_is_not_flagged() {
        // Adding LIMIT to a CTE ORDER BY, or a top-level trailing ORDER BY, is not
        // flagged.
        let cte_with_limit = "WITH s AS (SELECT id FROM t ORDER BY id LIMIT 10) SELECT * FROM s";
        let final_order_by = "SELECT id FROM t ORDER BY id";
        assert!(run_rule(&UnnecessaryOrderBy, cte_with_limit).is_empty());
        assert!(run_rule(&UnnecessaryOrderBy, final_order_by).is_empty());
    }

    #[rstest]
    #[case("SELECT ARRAY(SELECT x FROM t ORDER BY x) AS xs")]
    #[case("SELECT ARRAY(SELECT x FROM t ORDER BY x) AS xs FROM u")]
    #[case("SELECT ARRAY /* c */ (SELECT x FROM t ORDER BY x) AS xs")]
    #[case("SELECT ARRAY -- c\n (SELECT x FROM t ORDER BY x) AS xs")]
    #[case("SELECT ARRAY\n(SELECT x FROM t ORDER BY x) AS xs")]
    #[case("SELECT array(SELECT x FROM t ORDER BY x) AS xs")]
    #[case("SELECT Array (SELECT x FROM t ORDER BY x) AS xs")]
    fn array_subquery_order_by_is_not_flagged(#[case] sql: &str) {
        // ARRAY(subquery) preserves the subquery's row order, so its ORDER BY has
        // an effect even without LIMIT.
        assert!(run_rule(&UnnecessaryOrderBy, sql).is_empty());
    }

    #[test]
    fn points_at_the_order_by_position() {
        let sql = "WITH s AS (SELECT id FROM t ORDER BY id) SELECT * FROM s";
        let order_col = sql.find("ORDER").expect("query contains ORDER BY");
        let diagnostics = run_rule(&UnnecessaryOrderBy, sql);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].row(), 1);
        assert_eq!(diagnostics[0].col(), order_col + 1);
    }

    #[rstest]
    #[case(
        "WITH s AS (SELECT id FROM t ORDER BY id) SELECT * FROM s",
        "WITH s AS (SELECT id FROM t) SELECT * FROM s"
    )]
    #[case(
        "SELECT * FROM (SELECT id FROM t ORDER BY id DESC, name) WHERE id > 1",
        "SELECT * FROM (SELECT id FROM t) WHERE id > 1"
    )]
    #[case(
        "WITH s AS (\n  SELECT id\n  FROM t\n  ORDER BY id\n)\nSELECT * FROM s",
        "WITH s AS (\n  SELECT id\n  FROM t\n)\nSELECT * FROM s"
    )]
    fn fix_removes_the_order_by_and_leading_whitespace(#[case] sql: &str, #[case] expected: &str) {
        assert_eq!(fixed(sql), expected);
    }

    #[test]
    fn fix_is_idempotent() {
        let sql = "WITH a AS (SELECT id FROM t ORDER BY id), b AS (SELECT id FROM a ORDER BY id) SELECT * FROM b";
        let once = fixed(sql);
        assert!(run_rule(&UnnecessaryOrderBy, &once).is_empty());
        assert_eq!(fixed(&once), once);
    }

    #[test]
    fn fix_uses_absolute_offsets_in_multi_statement_scripts() {
        let sql = "SELECT 1;\nSELECT * FROM (SELECT id FROM t ORDER BY id);\nSELECT * FROM (SELECT id FROM u ORDER BY id)";
        let mut module = crate::build_module().unwrap();
        let parsed = module.parse_statements(sql).unwrap();
        let fixes: Vec<Fix> = parsed
            .statements()
            .iter()
            .flat_map(|st| {
                let ast = crate::ast::Ast::from_googlesql_root(st.root(), sql);
                crate::rules::run_rules_ignoring(&ast, sql, &std::collections::HashSet::new())
            })
            .filter_map(|d| d.fix().cloned())
            .collect();
        assert_eq!(fixes.len(), 2);
        assert_eq!(
            apply_fixes(sql, &fixes),
            "SELECT 1;\nSELECT * FROM (SELECT id FROM t);\nSELECT * FROM (SELECT id FROM u)"
        );
    }

    #[test]
    fn fix_is_correct_after_multibyte_text() {
        let sql = "SELECT '日本語' AS c FROM (SELECT '日本語' AS c FROM t ORDER BY c)";
        assert_eq!(
            fixed(sql),
            "SELECT '日本語' AS c FROM (SELECT '日本語' AS c FROM t)"
        );
    }

    #[test]
    fn fixed_sql_still_parses() {
        let sql = "WITH s AS (SELECT id FROM t ORDER BY id) SELECT * FROM s";
        let mut module = crate::build_module().unwrap();
        assert!(crate::fix::parses_cleanly(&mut module, &fixed(sql)));
    }

    #[rstest]
    #[case("SELECT ARRAY(SELECT x FROM t ORDER BY x) AS xs")]
    #[case("SELECT ARRAY /* c */ (SELECT x FROM t ORDER BY x) AS xs")]
    #[case("SELECT ARRAY -- c\n (SELECT x FROM t ORDER BY x) AS xs")]
    #[case("SELECT ARRAY\n(SELECT x FROM t ORDER BY x) AS xs")]
    #[case("SELECT array (SELECT x FROM t ORDER BY x) AS xs")]
    fn fix_never_removes_an_array_subquery_order_by(#[case] sql: &str) {
        // The result would still parse, so the post-fix parse check cannot catch
        // this: removing it silently changes the array's element order.
        assert_eq!(fixed(sql), sql);
    }

    #[test]
    fn fix_still_removes_scalar_subquery_order_by() {
        assert_eq!(
            fixed("SELECT (SELECT x FROM t ORDER BY x) AS v"),
            "SELECT (SELECT x FROM t) AS v"
        );
    }
}
