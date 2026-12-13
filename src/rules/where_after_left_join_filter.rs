use crate::ast::NodeRef;
use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::helpers::{
    find_child_of_kind, find_parent_select, get_node_text, one_based_start,
};
use crate::rules::rule::Rule;

const RULE_ID: &str = "where_after_left_join_filter";

const COMPARISON_OPERATORS: &[&str] = &["=", "!=", "<>", "<", "<=", ">", ">="];

/// Flags a `WHERE` filter on a `LEFT JOIN`ed table's column.
///
/// Such a filter discards the unmatched rows the `LEFT JOIN` exists to keep, so
/// it turns into an `INNER JOIN`. Put the condition in the `ON` clause instead.
///
/// This first version only recognizes a plain `alias.column <op> literal`
/// comparison (`=`, `!=`, `<>`, `<`, `<=`, `>`, `>=`) that is one of the
/// top-level `AND` conditions of the `WHERE` clause, where `alias` is the alias
/// of a `LEFT JOIN`ed table (or its last name segment when it has none). It does
/// not look inside `OR` / `NOT`, does not resolve unqualified columns, and
/// leaves `r.id IS NULL` (the anti-join idiom) and `NULL` comparisons alone.
pub struct WhereAfterLeftJoinFilter;

impl Rule for WhereAfterLeftJoinFilter {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_node(&self, node: NodeRef<'_>, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        if node.kind() != "ASTSelect" {
            return;
        }
        let aliases = left_joined_names(&node, sql);
        let Some(filter) = find_child_of_kind(&node, "ASTWhereClause") else {
            return;
        };
        for condition in and_conditions(&filter) {
            if let Some(alias) = filtered_alias(&condition, sql)
                && aliases.iter().any(|name| name.eq_ignore_ascii_case(alias))
            {
                let (row, col) = one_based_start(&condition);
                diagnostics.push(Diagnostic::new(
                    RULE_ID,
                    Severity::Warning,
                    row,
                    col,
                    format!(
                        "Filtering LEFT JOINed table '{alias}' in WHERE makes the LEFT JOIN behave like an INNER JOIN. Move the condition to the ON clause"
                    ),
                ));
            }
        }
    }
}

/// Names (alias, else last path segment) of the tables on the right of a
/// `LEFT JOIN` in this `SELECT`'s own `FROM` clause, excluding subqueries.
fn left_joined_names<'s>(select: &NodeRef<'_>, sql: &'s str) -> Vec<&'s str> {
    let Some(from) = find_child_of_kind(select, "ASTFromClause") else {
        return Vec::new();
    };
    from.pre_order()
        .into_iter()
        .filter(|node| {
            node.kind() == "ASTJoin"
                && find_parent_select(node).is_some_and(|owner| owner.id() == select.id())
        })
        .filter_map(|join| {
            let operator = find_child_of_kind(&join, "ASTLocation")?;
            let is_left = get_node_text(&operator, sql)
                .get(..4)
                .is_some_and(|head| head.eq_ignore_ascii_case("left"));
            let table = join.children().get(2).copied()?;
            (is_left && table.kind() == "ASTTablePathExpression").then(|| table_name(&table, sql))
        })
        .collect()
}

/// The name a column reference can use for this table: its alias, or the last
/// segment of its path.
fn table_name<'s>(table: &NodeRef<'_>, sql: &'s str) -> &'s str {
    find_child_of_kind(table, "ASTAlias")
        .or_else(|| find_child_of_kind(table, "ASTPathExpression"))
        .and_then(|node| node.children().last().copied())
        .map_or("", |ident| get_node_text(&ident, sql))
}

/// The `AND`-ed top-level conditions of a `WHERE` clause (just the one
/// expression when there is no `AND`).
fn and_conditions<'a>(filter: &NodeRef<'a>) -> Vec<NodeRef<'a>> {
    let mut conditions = Vec::new();
    let mut pending: Vec<NodeRef<'a>> = filter.named_children();
    while let Some(node) = pending.pop() {
        if node.kind() == "ASTAndExpr" {
            pending.extend(node.named_children());
        } else {
            conditions.push(node);
        }
    }
    conditions
}

/// The table qualifier of `alias.column <op> literal`, when the condition has
/// exactly that shape.
fn filtered_alias<'s>(condition: &NodeRef<'_>, sql: &'s str) -> Option<&'s str> {
    let operands = condition.children();
    let (column, value) = match operands.as_slice() {
        [column, value] if condition.kind() == "ASTBinaryExpression" => (column, value),
        _ => return None,
    };
    let operator = sql.get(column.end_byte()..value.start_byte())?.trim();
    let qualified = column.kind() == "ASTPathExpression" && column.children().len() > 1;
    let is_value = value.kind().ends_with("Literal") && value.kind() != "ASTNullLiteral";
    (qualified && is_value && COMPARISON_OPERATORS.contains(&operator))
        .then(|| column.child(0).map(|alias| get_node_text(&alias, sql)))?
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

    const LEFT: &str = "SELECT a.id FROM a LEFT JOIN b AS r ON a.id = r.id";

    #[rstest]
    #[case("WHERE r.x = 1", 1)]
    #[case("WHERE r.x != 1", 1)]
    #[case("WHERE r.x <> 'a'", 1)]
    #[case("WHERE r.x < 1.5", 1)]
    #[case("WHERE r.x <= 1", 1)]
    #[case("WHERE r.x > 1", 1)]
    #[case("WHERE r.x >= 1", 1)]
    #[case("WHERE R.x = 1", 1)]
    #[case("WHERE r.s.f = 1", 1)]
    #[case("WHERE a.id = 1 AND r.x = 1", 1)]
    #[case("WHERE r.x = 1 AND r.y = 2", 2)]
    #[case("WHERE (r.x = 1 AND a.id = 2) AND r.y > 3", 2)]
    #[case("WHERE a.id = 1", 0)]
    #[case("WHERE r.id IS NULL", 0)]
    #[case("WHERE r.id IS NOT NULL", 0)]
    #[case("WHERE r.x = NULL", 0)]
    #[case("WHERE r.x = 1 OR a.id = 2", 0)]
    #[case("WHERE NOT r.x = 1", 0)]
    #[case("WHERE r.x BETWEEN 1 AND 2", 0)]
    #[case("WHERE r.x IN (1, 2)", 0)]
    #[case("WHERE r.x LIKE 'a%'", 0)]
    #[case("WHERE r.x = a.y", 0)]
    #[case("WHERE r.x = @p", 0)]
    #[case("WHERE x = 1", 0)]
    #[case("WHERE 1 = r.x", 0)]
    #[case("WHERE other.x = 1", 0)]
    #[case("", 0)]
    fn counts_filters_on_the_right_table(#[case] filter: &str, #[case] expected: usize) {
        let sql = format!("{LEFT} {filter}");
        assert_eq!(
            run_rule(&WhereAfterLeftJoinFilter, &sql).len(),
            expected,
            "{sql}"
        );
    }

    #[rstest]
    #[case(
        "SELECT 1 FROM a LEFT OUTER JOIN b AS r ON a.id = r.id WHERE r.x = 1",
        1
    )]
    #[case("select 1 from a left join b as r on a.id = r.id where r.x = 1", 1)]
    #[case("SELECT 1 FROM a LEFT JOIN ds.b ON a.id = b.id WHERE b.x = 1", 1)]
    #[case("SELECT 1 FROM a LEFT JOIN b r ON a.id = r.id WHERE r.x = 1", 1)]
    #[case(
        "SELECT 1 FROM a LEFT JOIN b AS r ON a.id = r.id LEFT JOIN c AS s ON a.id = s.id WHERE s.x = 1",
        1
    )]
    #[case(
        "SELECT 1 FROM a JOIN b AS i ON a.id = i.id LEFT JOIN c AS s ON a.id = s.id WHERE i.x = 1 AND s.x = 1",
        1
    )]
    #[case("SELECT 1 FROM a JOIN b AS r ON a.id = r.id WHERE r.x = 1", 0)]
    #[case("SELECT 1 FROM a RIGHT JOIN b AS r ON a.id = r.id WHERE r.x = 1", 0)]
    #[case("SELECT 1 FROM a FULL JOIN b AS r ON a.id = r.id WHERE r.x = 1", 0)]
    #[case("SELECT 1 FROM a, b AS r WHERE r.x = 1", 0)]
    #[case("SELECT 1 FROM a LEFT JOIN UNNEST(a.arr) AS r WHERE r.x = 1", 1)]
    #[case("SELECT 1 FROM a WHERE a.x = 1", 0)]
    #[case("SELECT 1", 0)]
    #[case(
        "SELECT 1 FROM a LEFT JOIN b AS r ON a.id = r.id WHERE a.id IN (SELECT r.x FROM u AS r WHERE r.x = 1)",
        0
    )]
    #[case(
        "SELECT 1 FROM (SELECT 1 FROM a LEFT JOIN b AS r ON a.id = r.id) WHERE r.x = 1",
        0
    )]
    #[case(
        "SELECT 1 FROM (SELECT 1 FROM a LEFT JOIN b AS r ON a.id = r.id WHERE r.x = 1)",
        1
    )]
    fn resolves_the_join_side(#[case] sql: &str, #[case] expected: usize) {
        assert_eq!(
            run_rule(&WhereAfterLeftJoinFilter, sql).len(),
            expected,
            "{sql}"
        );
    }

    #[test]
    fn warns_at_the_condition_naming_the_alias() {
        let sql = format!("{LEFT}\nWHERE a.id = 1\n  AND r.x = 1");
        let diagnostics = run_rule(&WhereAfterLeftJoinFilter, &sql);
        let d = diagnostics.first().expect("one diagnostic");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(d.severity(), Severity::Warning);
        assert_eq!(d.rule_id(), RULE_ID);
        assert_eq!((d.row(), d.col()), (3, 7));
        assert!(d.message().contains("'r'"));
    }
}
